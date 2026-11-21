use crate::source::{LineRanges, Pin, ProofLinks, digest};
use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use serde_json::{Map, Value, json, value::RawValue};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::ops::RangeInclusive;
use std::path::{Component, Path};

const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const WITNESS_CACHE_BYTES: usize = 64 * 1024;
const INLINE_SETUP_BYTES: usize = 768;
const SOURCE_PAGE_RESERVE_BYTES: usize = 512;
// The cursor instruction includes the fixed call text and at most 20 decimal digits.
const SOURCE_CURSOR_RESERVE_BYTES: usize = 96;

#[derive(Clone, Copy)]
pub(crate) enum View<'a> {
    Structured,
    Claims {
        source_lines: bool,
        max_bytes: usize,
    },
    Proof {
        max_bytes: usize,
        compact: bool,
        literal: bool,
    },
    Witness {
        max_bytes: usize,
    },
    Primary,
    Original {
        citations: &'a [String],
        max_bytes: usize,
        context: bool,
    },
}

#[derive(Clone, Default)]
pub(crate) struct WitnessSnapshot {
    source: Option<(String, String)>,
    lines: BTreeMap<String, BTreeMap<usize, ShownLine>>,
    pins: BTreeMap<String, String>,
    cache_bytes: usize,
    proof_ranges: Option<LineRanges>,
    reuse_visible_proof: bool,
}

#[derive(Clone)]
struct ShownLine {
    text: String,
    verified: bool,
}

impl WitnessSnapshot {
    pub(crate) fn identity(&self) -> Option<(&str, &str)> {
        self.source
            .as_ref()
            .map(|(root, finding)| (root.as_str(), finding.as_str()))
    }

    pub(crate) fn bind(&mut self, source: (String, String)) {
        if self.source.as_ref() != Some(&source) {
            self.lines.clear();
            self.pins.clear();
            self.cache_bytes = 0;
            self.proof_ranges = None;
            self.source = Some(source);
        }
    }

    pub(crate) fn record_proof_span(&mut self, path: &str, first: usize, last: usize) {
        self.proof_ranges
            .get_or_insert_with(BTreeMap::new)
            .entry(path.to_owned())
            .or_default()
            .push((first, last));
    }

    pub(crate) fn proof_ranges(&self) -> Option<&LineRanges> {
        self.proof_ranges.as_ref()
    }

    pub(crate) fn start_proof_replay(&mut self) {
        self.proof_ranges = None;
        self.reuse_visible_proof = true;
    }

    pub(crate) fn finish_proof_replay(&mut self) {
        self.reuse_visible_proof = false;
    }

    pub(crate) fn record_proof_line(
        &mut self,
        path: &str,
        number: usize,
        text: &str,
        verified: bool,
    ) -> bool {
        let repeated = self.seen_or_remember_line(path, number, text, verified);
        self.reuse_visible_proof && verified && repeated
    }

    pub(crate) fn seen_or_remember_line(
        &mut self,
        path: &str,
        number: usize,
        text: &str,
        verified: bool,
    ) -> bool {
        let previous = self.lines.get(path).and_then(|lines| lines.get(&number));
        if previous.is_some_and(|previous| previous.text == text && previous.verified == verified) {
            return true;
        }
        let previous_cost = previous
            .map(|previous| line_value_cost(&previous.text))
            .unwrap_or(0);
        let new_path = !self.lines.contains_key(path);
        let added_cost = line_value_cost(text) + if new_path { line_path_cost(path) } else { 0 };
        let next_bytes = self
            .cache_bytes
            .saturating_sub(previous_cost)
            .saturating_add(added_cost);
        if next_bytes > WITNESS_CACHE_BYTES {
            return false;
        }
        self.lines.entry(path.to_owned()).or_default().insert(
            number,
            ShownLine {
                text: text.to_owned(),
                verified,
            },
        );
        self.cache_bytes = next_bytes;
        false
    }

    pub(crate) fn line_was_shown(
        &self,
        path: &str,
        number: usize,
        text: &str,
        verified: bool,
    ) -> bool {
        self.lines
            .get(path)
            .and_then(|lines| lines.get(&number))
            .is_some_and(|previous| previous.text == text && previous.verified == verified)
    }

    pub(crate) fn seen_or_remember_pin(&mut self, locator: &str, digest: &str) -> bool {
        if self
            .pins
            .get(locator)
            .is_some_and(|previous| previous.as_str() == digest)
        {
            return true;
        }
        let previous_cost = self
            .pins
            .get(locator)
            .map(|previous| pin_cost(locator, previous))
            .unwrap_or(0);
        let next_bytes = self
            .cache_bytes
            .saturating_sub(previous_cost)
            .saturating_add(pin_cost(locator, digest));
        if next_bytes > WITNESS_CACHE_BYTES {
            return false;
        }
        self.pins.insert(locator.to_owned(), digest.to_owned());
        self.cache_bytes = next_bytes;
        false
    }
}

fn btree_entry_overhead() -> usize {
    3 * std::mem::size_of::<usize>()
}

fn line_value_cost(text: &str) -> usize {
    std::mem::size_of::<(usize, ShownLine)>() + btree_entry_overhead() + text.len()
}

fn line_path_cost(path: &str) -> usize {
    std::mem::size_of::<(String, BTreeMap<usize, ShownLine>)>()
        + btree_entry_overhead()
        + path.len()
}

fn pin_cost(locator: &str, digest: &str) -> usize {
    std::mem::size_of::<(String, String)>() + btree_entry_overhead() + locator.len() + digest.len()
}

pub(crate) enum Replay<'a> {
    All,
    Record(&'a mut WitnessSnapshot),
    VerifiedDelta(&'a mut WitnessSnapshot, SourceRead<'a>),
    Citations {
        compact: bool,
        proof: Option<&'a WitnessSnapshot>,
    },
    Find(crate::source_search::Query<'a>),
}

pub(crate) fn write_proof_replay_note(output: &mut String, repeated: usize) -> std::fmt::Result {
    use std::fmt::Write;
    if repeated > 0 {
        writeln!(
            output,
            "\n{repeated} verified proof rows already shown in this connection. Use reuse=false to see all original rows."
        )?;
    }
    Ok(())
}

pub(crate) struct SourceRead<'a> {
    pub(crate) context: bool,
    pub(crate) reuse: bool,
    pub(crate) page: Option<SourcePage<'a>>,
}

pub(crate) struct SourcePage<'a> {
    pub(crate) offset: usize,
    pub(crate) next: &'a mut Option<usize>,
    pub(crate) preferred_bytes: Option<usize>,
    pub(crate) proof_ranges: Option<&'a LineRanges>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum SourceGroup {
    Cited,
    Setup,
    Cases,
    Decision,
    Scope,
}

impl SourceGroup {
    fn named(selector: &str) -> Option<Self> {
        match selector {
            "cited" => Some(Self::Cited),
            "setup" => Some(Self::Setup),
            "cases" => Some(Self::Cases),
            "decision" => Some(Self::Decision),
            "scope" => Some(Self::Scope),
            _ => None,
        }
    }
}

/// Verify a structured archived comparison against its original source files.
///
/// Numeric JSON values are read from their raw source tokens so decimal
/// precision and the original source line bindings survive parsing.
pub(crate) fn evaluate(
    root: &Path,
    finding: &str,
    spec: &Value,
    refs: &[Pin],
    view: View<'_>,
    replay: Replay<'_>,
) -> Result<String> {
    let root = root
        .canonicalize()
        .context("canonicalize comparison source root")?;
    ensure!(root.is_dir(), "comparison source root is not a directory");

    let source_specs = object(spec.get("sources"), "comparison sources must be an object")?;
    let mut files = BTreeMap::<String, String>::new();
    let mut aliases_by_path = BTreeMap::<String, String>::new();
    let mut snapshots = BTreeMap::<String, Vec<u8>>::new();
    let mut digests = BTreeMap::<String, String>::new();
    let mut remaining = MAX_SOURCE_BYTES;

    for (alias, item) in source_specs {
        ensure!(
            alias.len() == 1 && alias.as_bytes()[0].is_ascii_uppercase(),
            "invalid comparison source alias: {alias}"
        );
        let item = item
            .as_object()
            .with_context(|| format!("invalid comparison source: {alias}"))?;
        let path = string(item.get("path"), "comparison source path must be a string")?;
        let expected = string(
            item.get("sha256"),
            "comparison source SHA-256 must be a string",
        )?;
        ensure!(
            is_sha256(expected),
            "invalid comparison source SHA-256: {alias}"
        );
        ensure!(
            !aliases_by_path.contains_key(path),
            "duplicate comparison source: {path}"
        );

        let bytes = read_source(&root, path, remaining)
            .with_context(|| format!("read comparison source: {path}"))?;
        remaining -= bytes.len();
        let actual = digest(&bytes);
        ensure!(actual == expected, "comparison source changed: {path}");

        files.insert(alias.clone(), path.to_owned());
        aliases_by_path.insert(path.to_owned(), alias.clone());
        digests.insert(alias.clone(), actual);
        snapshots.insert(alias.clone(), bytes);
    }

    let (floor_value, floor_source) = fact(
        string(spec.get("floor"), "comparison floor must be a source field")?,
        &snapshots,
    )?;
    let floor = floor_value
        .number()
        .context("comparison floor must be a finite number")?;

    let mut controls = Map::new();
    let matched_controls = object(
        spec.get("matched_controls"),
        "comparison matched_controls must be an object",
    )?;
    for (label, pair_spec) in matched_controls {
        let pair = pair_refs(pair_spec, "matched control requires two source fields")?;
        let (left, left_source) = fact(pair[0], &snapshots)?;
        let (right, right_source) = fact(pair[1], &snapshots)?;
        ensure!(
            left.same_value(&right),
            "comparison controls differ: {label} ({left_source} vs {right_source})"
        );
        controls.insert(
            label.clone(),
            json!([left.bound_value()?, [left_source, right_source]]),
        );
    }

    for (label, reference) in optional_object(spec, "controls")? {
        let (value, source) = fact(
            string(Some(reference), "comparison control must be a source field")?,
            &snapshots,
        )?;
        controls.insert(label.clone(), json!([value.bound_value()?, [source]]));
    }

    let mut verified_inputs = Map::new();
    for (label, pair_spec) in optional_object(spec, "matched_input_digests")? {
        let pair = pair_refs(pair_spec, "matched input digest requires two source fields")?;
        let (left, left_source) = fact(pair[0], &snapshots)?;
        let (right, right_source) = fact(pair[1], &snapshots)?;
        ensure!(
            left.same_value(&right),
            "comparison input digests differ: {label} ({left_source} vs {right_source})"
        );
        let value = left
            .as_string()
            .context("comparison input digest must be a string")?;
        ensure!(
            is_sha256(value),
            "comparison input is not a SHA-256 digest: {label}"
        );
        verified_inputs.insert(label.clone(), json!([left_source, right_source]));
    }

    for (reference, alias_value) in optional_object(spec, "input_links")? {
        let alias = string(
            Some(alias_value),
            "input link source alias must be a string",
        )?;
        let expected = digests
            .get(alias)
            .with_context(|| format!("input link names an unknown source alias: {alias}"))?;
        let (value, source) = fact(reference, &snapshots)?;
        ensure!(
            value.as_string() == Some(expected.as_str()),
            "recorded input does not match its archive: {reference}"
        );
        verified_inputs.insert(format!("archived input {alias}"), json!([source]));
    }

    let case_specs = object(spec.get("cases"), "comparison cases must be an object")?;
    let mut cases = Vec::with_capacity(case_specs.len());
    let mut brackets = BTreeMap::<String, (ExactNumber, ExactNumber)>::new();
    for (label, case_value) in case_specs {
        let case = case_value
            .as_object()
            .with_context(|| format!("invalid comparison case: {label}"))?;
        let (response, control_source) = fact(
            string(
                case.get("response"),
                "comparison case response must be a source field",
            )?,
            &snapshots,
        )?;
        let response = response
            .number()
            .with_context(|| format!("comparison response must be a finite number: {label}"))?;
        let passes = response.cmp_number(&floor) != Ordering::Less;
        let mut row = Map::new();
        row.insert("case".to_owned(), Value::String(label.clone()));
        row.insert(
            "control_response".to_owned(),
            Value::String(response.python_string()?),
        );
        row.insert("passes".to_owned(), Value::Bool(passes));
        row.insert("control_source".to_owned(), Value::String(control_source));

        if let Some(recorded_ref) = case.get("recorded_pass") {
            let (recorded, source) = fact(
                string(Some(recorded_ref), "recorded pass must be a source field")?,
                &snapshots,
            )?;
            ensure!(
                recorded.as_bool() == Some(passes),
                "computed and recorded result disagree: {label}"
            );
            row.insert("recorded_pass_source".to_owned(), Value::String(source));
        }

        let mut details = Map::new();
        for (detail_name, reference) in optional_object(case_value, "details")? {
            let (value, source) = fact(
                string(Some(reference), "comparison detail must be a source field")?,
                &snapshots,
            )?;
            details.insert(
                detail_name.clone(),
                json!({"value": value.bound_value()?, "source": source}),
            );
        }
        if !details.is_empty() {
            row.insert("details".to_owned(), Value::Object(details));
        }

        if let Some(bracket_value) = case.get("bracket") {
            let bracket = bracket_value
                .as_object()
                .with_context(|| format!("invalid comparison bracket: {label}"))?;
            let bracket_label = string(
                bracket.get("label"),
                "comparison bracket label must be a string",
            )?;
            let parameters_ref = string(
                bracket.get("parameters"),
                "comparison bracket parameters must be a source field",
            )?;
            let responses_ref = string(
                bracket.get("responses"),
                "comparison bracket responses must be a source field",
            )?;
            let (parameters, _) = fact(parameters_ref, &snapshots)?;
            let (endpoint_responses, endpoint_source) = fact(responses_ref, &snapshots)?;
            let endpoints = number_pair(&parameters).with_context(|| {
                format!("comparison bracket needs two numeric endpoints: {label}")
            })?;
            let endpoint_values = number_pair(&endpoint_responses).with_context(|| {
                format!("comparison bracket needs two numeric responses: {label}")
            })?;
            ensure!(
                endpoints[0].cmp_number(&endpoints[1]) == Ordering::Less
                    && endpoint_values[0].cmp_number(&floor) != Ordering::Less
                    && endpoint_values[1].cmp_number(&floor) == Ordering::Less,
                "comparison bracket does not straddle the floor in pass/fail order: {label}"
            );
            brackets.insert(label.clone(), (endpoints[0].clone(), endpoints[1].clone()));

            row.insert(
                "last_pass".to_owned(),
                Value::String(endpoints[0].python_string()?),
            );
            row.insert(
                "first_fail".to_owned(),
                Value::String(endpoints[1].python_string()?),
            );
            row.insert(
                "bracket".to_owned(),
                Value::String(bracket_label.to_owned()),
            );
            row.insert("endpoint_source".to_owned(), Value::String(endpoint_source));

            let last_pass_ref = indexed_ref(parameters_ref, 0)?;
            let first_fail_ref = indexed_ref(parameters_ref, 1)?;
            let (_, last_pass_source) = fact(&last_pass_ref, &snapshots)?;
            let (_, first_fail_source) = fact(&first_fail_ref, &snapshots)?;
            row.insert(
                "last_pass_source".to_owned(),
                Value::String(last_pass_source),
            );
            row.insert(
                "first_fail_source".to_owned(),
                Value::String(first_fail_source),
            );
        }
        cases.push(Value::Object(row));
    }

    let discrimination = match spec.get("discrimination") {
        None => None,
        Some(check_value) => {
            let check = check_value
                .as_object()
                .context("comparison discrimination must be an object")?;
            let label = string(check.get("label"), "discrimination label must be a string")?;
            let (parameter_value, parameter_source) = fact(
                string(
                    check.get("parameter"),
                    "discrimination parameter must be a source field",
                )?,
                &snapshots,
            )?;
            let parameter = parameter_value
                .number()
                .context("discrimination parameter must be a finite number")?;
            let responses = object(
                check.get("responses"),
                "discrimination responses must be an object",
            )?;
            let mut outcomes = Vec::with_capacity(responses.len());
            let mut response_rows = Map::new();
            for (case_label, reference) in responses {
                let (value, source) = fact(
                    string(
                        Some(reference),
                        "discrimination response must be a source field",
                    )?,
                    &snapshots,
                )?;
                let value = value.number().with_context(|| {
                    format!("discrimination response must be a finite number: {case_label}")
                })?;
                let passes = value.cmp_number(&floor) != Ordering::Less;
                let (low, high) = brackets.get(case_label).with_context(|| {
                    format!("discrimination case has no comparison bracket: {case_label}")
                })?;
                ensure!(
                    if passes {
                        parameter.cmp_number(low) != Ordering::Greater
                    } else {
                        parameter.cmp_number(high) != Ordering::Less
                    },
                    "discrimination point disagrees with the bracket: {case_label}"
                );
                outcomes.push(passes);
                response_rows.insert(
                    case_label.clone(),
                    json!([value.python_string()?, passes, source]),
                );
            }
            ensure!(
                outcomes.iter().any(|&outcome| outcome) && outcomes.iter().any(|&outcome| !outcome),
                "comparison point does not discriminate"
            );
            Some(json!({
                "parameter": [label, parameter.python_string()?, parameter_source],
                "cases": response_rows,
            }))
        }
    };

    let mut notes = Map::new();
    let mut decision_pins = BTreeMap::new();
    let mut pin_ranges = BTreeMap::<String, Vec<RangeInclusive<usize>>>::new();
    let use_snapshots = matches!(
        view,
        View::Primary
            | View::Original { .. }
            | View::Witness { .. }
            | View::Proof { literal: true, .. }
    );
    for pin in refs {
        let Some(role) = pin.role.as_deref() else {
            continue;
        };
        if role != "decision" && role != "scope" {
            continue;
        }
        let (locator, selector) = pin
            .locator
            .rsplit_once('#')
            .context("comparison evidence reference needs a selector")?;
        let alias = if let Some(alias) = aliases_by_path.get(locator) {
            alias.clone()
        } else {
            let alias = format!("S{}", files.len() + 1);
            aliases_by_path.insert(locator.to_owned(), alias.clone());
            files.insert(alias.clone(), locator.to_owned());
            alias
        };
        if use_snapshots && !snapshots.contains_key(&alias) {
            let bytes = read_source(&root, locator, remaining)?;
            remaining -= bytes.len();
            snapshots.insert(alias.clone(), bytes);
        }
        let excerpt = if use_snapshots {
            pin.verify_snapshot(&snapshots[&alias], selector)
        } else {
            pin.verify(&root)
        }
        .with_context(|| format!("verify comparison {role} reference: {}", pin.locator))?;
        let text = std::str::from_utf8(&excerpt.bytes).with_context(|| {
            format!("comparison {role} reference is not UTF-8: {}", pin.locator)
        })?;
        let note = if let Some(focus) = pin.focus.as_deref() {
            ensure!(
                text.contains(focus),
                "focused excerpt does not match original: {}",
                pin.locator
            );
            focus.to_owned()
        } else if selector.starts_with('/') {
            match serde_json::from_str::<Value>(text) {
                Ok(Value::String(value)) => value,
                _ => text.trim().to_owned(),
            }
        } else {
            text.trim().to_owned()
        };
        let source = citation(&alias, excerpt.first, excerpt.last);
        if matches!(
            view,
            View::Claims { .. } | View::Witness { .. } | View::Proof { .. }
        ) && role == "decision"
        {
            decision_pins.insert(pin.locator.as_str(), (note.clone(), source.clone()));
        }
        if matches!(
            view,
            View::Original { .. } | View::Witness { .. } | View::Proof { literal: true, .. }
        ) && !source_specs.contains_key(&alias)
        {
            let ranges = pin_ranges.entry(alias).or_default();
            if selector.starts_with('L') {
                ranges.push(excerpt.first..=excerpt.last);
            }
        }
        notes
            .entry(role.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("comparison notes are arrays")
            .push(json!([note, source]));
    }

    let mut result = Map::new();
    result.insert("finding".to_owned(), Value::String(finding.to_owned()));
    result.insert(
        "root".to_owned(),
        Value::String(root.to_string_lossy().into_owned()),
    );
    result.insert(
        "files".to_owned(),
        Value::Object(
            files
                .into_iter()
                .map(|(alias, path)| (alias, Value::String(path)))
                .collect(),
        ),
    );
    result.insert(
        "floor".to_owned(),
        json!([floor.python_string()?, floor_source]),
    );
    result.insert("controls".to_owned(), Value::Object(controls));
    result.insert("verified_inputs".to_owned(), Value::Object(verified_inputs));
    result.insert("cases".to_owned(), Value::Array(cases));
    for (role, values) in notes {
        result.insert(role, values);
    }
    if let Some(discrimination) = discrimination {
        result.insert("discrimination".to_owned(), discrimination);
    }

    match view {
        View::Structured => {
            result.insert("original_source_read".into(), json!({
                "cli": "Append --original for the cited primary lines or add ranges like B:22 for a smaller read.",
                "mcp": {"mode":"original"}
            }));
            Ok(Value::Object(result).to_string())
        }
        View::Claims {
            source_lines,
            max_bytes,
        } => {
            let result = Value::Object(result);
            let mut out = render_claims(&result, spec, &decision_pins)?;
            if source_lines {
                let mut citations =
                    comparison_citations(&result, case_specs, &snapshots, SourceGroup::Cited)?;
                citations.retain(|item| {
                    item.split_once(':')
                        .is_some_and(|(alias, _)| source_specs.contains_key(alias))
                });
                out.push_str("\nVerified original report lines\n");
                let remaining = max_bytes.saturating_sub(out.len());
                out.push_str(&render_original(
                    &result,
                    &snapshots,
                    &pin_ranges,
                    &citations,
                    remaining,
                    false,
                    Replay::All,
                )?);
            }
            Ok(out)
        }
        View::Proof {
            max_bytes,
            compact,
            literal: true,
        } => {
            let result = Value::Object(result);
            let setup = comparison_citations(&result, case_specs, &snapshots, SourceGroup::Setup)?;
            render_literal_proof(
                &result,
                spec,
                &decision_pins,
                &snapshots,
                &pin_ranges,
                &setup,
                max_bytes,
                compact,
                replay,
            )
        }
        View::Proof {
            max_bytes,
            compact,
            literal: false,
        } => render_proof(
            &Value::Object(result),
            spec,
            &decision_pins,
            &snapshots,
            max_bytes,
            compact,
            replay,
        ),
        View::Witness { max_bytes } => {
            let result = Value::Object(result);
            let citations =
                comparison_citations(&result, case_specs, &snapshots, SourceGroup::Cited)?;
            let mut context = false;
            for citation in &citations {
                let (alias, first, last) = parse_citation(citation)?;
                context |= !pinned_range(&pin_ranges, alias, first, last);
            }
            let original = render_original(
                &result,
                &snapshots,
                &pin_ranges,
                &citations,
                max_bytes,
                context,
                replay,
            )?;
            render_witness(&result, spec, &decision_pins, refs, &original)
        }
        View::Primary => render_primary(&Value::Object(result), &snapshots),
        View::Original {
            citations,
            max_bytes,
            context,
        } => {
            use std::fmt::Write;

            let result = Value::Object(result);
            let mut sources = Vec::new();
            let mut groups = std::collections::BTreeSet::new();
            for selector in citations {
                if let Some(group) = SourceGroup::named(selector) {
                    if groups.insert(group) {
                        sources.extend(comparison_citations(
                            &result, case_specs, &snapshots, group,
                        )?);
                    }
                } else {
                    let (file, first, last) = parse_citation(selector)?;
                    let alias = aliases_by_path.get(file).map_or(file, String::as_str);
                    sources.push(format!("{alias}:{first}-{last}"));
                }
            }
            ensure!(
                !sources.is_empty() || matches!(&replay, Replay::Find(_)),
                "no cited source lines for the requested groups"
            );
            let cite_groups = matches!(replay, Replay::VerifiedDelta(..));
            let mut out = render_original(
                &result,
                &snapshots,
                &pin_ranges,
                &sources,
                max_bytes,
                context,
                replay,
            )?;
            if cite_groups
                && (groups.contains(&SourceGroup::Setup) || groups.contains(&SourceGroup::Cited))
            {
                let setup =
                    comparison_citations(&result, case_specs, &snapshots, SourceGroup::Setup)?;
                writeln!(
                    out,
                    "\nVerified setup{}",
                    proof_references(&result, setup.iter().map(String::as_str))?
                )?;
            }
            if cite_groups
                && (groups.contains(&SourceGroup::Scope) || groups.contains(&SourceGroup::Cited))
            {
                write_proof_scope(&mut out, &result, &mut ProofLinks::new(false))?;
            }
            ensure!(out.len() < max_bytes, "comparison exceeds --max-bytes");
            Ok(out)
        }
    }
}

fn selection_claims<'a>(
    result: &Value,
    spec: &'a Value,
    decisions: &'a BTreeMap<&str, (String, String)>,
) -> Result<(&'a str, &'a (String, String), &'a (String, String))> {
    let selection = object(spec.get("selection"), "comparison needs a selection claim")?;
    let case = string(selection.get("case"), "selection needs a case")?;
    let cases = result["cases"]
        .as_array()
        .context("missing comparison cases")?;
    ensure!(
        cases.iter().any(|row| row["case"] == case),
        "unknown selection case: {case}"
    );
    let decision = |key| -> Result<_> {
        let loc = string(selection.get(key), "selection needs a decision pin")?;
        decisions
            .get(loc)
            .with_context(|| format!("selection {key} is not a verified decision pin: {loc}"))
    };
    Ok((case, decision("criterion")?, decision("measurement")?))
}

fn render_claims(
    result: &Value,
    spec: &Value,
    decisions: &BTreeMap<&str, (String, String)>,
) -> Result<String> {
    use std::fmt::Write;

    let (case, (criterion, criterion_source), (measurement, measurement_source)) =
        selection_claims(result, spec, decisions)?;
    let cases = result["cases"]
        .as_array()
        .context("missing comparison cases")?;
    let mut used = BTreeMap::<String, Vec<(usize, usize)>>::new();
    let mut cite = |source: &str, link: bool| -> Result<String> {
        let (alias, first, last) = parse_citation(source)?;
        used.entry(alias.to_owned())
            .or_default()
            .push((first, last));
        if link {
            let file = result["files"][alias]
                .as_str()
                .context("missing citation path")?;
            Ok(format!("[{source}](<{file}:{first}>)"))
        } else {
            Ok(format!("[{source}]"))
        }
    };
    let mut out = format!(
        "{} | Verified original evidence\nSource root: {}\n",
        string(result.get("finding"), "missing finding ID")?,
        string(result.get("root"), "missing source root")?,
    );
    writeln!(
        out,
        "\nMeasured selection criterion for {case} {}\n{criterion}",
        cite(criterion_source, true)?
    )?;
    writeln!(
        out,
        "\nNext fixture measurement {}\n{measurement}",
        cite(measurement_source, true)?
    )?;

    writeln!(out, "\nModeled conditions")?;
    let controls = result["controls"]
        .as_object()
        .context("missing model controls")?;
    let floor_citation = result["floor"][1]
        .as_str()
        .context("missing floor citation")?;
    let mut printed_floor = false;
    for (label, row) in controls {
        let sources = row[1].as_array().context("missing control citations")?;
        let value = row[0]
            .as_str()
            .map_or_else(|| row[0].to_string(), str::to_owned);
        write!(out, "{label} {value}")?;
        for source in sources {
            let source = source.as_str().context("invalid control citation")?;
            printed_floor |= source == floor_citation;
            write!(out, " {}", cite(source, false)?)?;
        }
        writeln!(out)?;
    }
    if !printed_floor {
        let floor = string(result["floor"].get(0), "missing modeled floor")?;
        writeln!(
            out,
            "Modeled floor {floor} {}",
            cite(floor_citation, false)?
        )?;
    }

    writeln!(out, "\nModeled results")?;
    for row in cases {
        let name = string(row.get("case"), "missing case label")?;
        let response = string(row.get("control_response"), "missing case response")?;
        let source = string(row.get("control_source"), "missing case citation")?;
        let passes = row["passes"].as_bool().context("missing modeled outcome")?;
        write!(
            out,
            "{name} {response} {} {}",
            cite(source, true)?,
            if passes { "pass" } else { "fail" }
        )?;
        if let Some(reference) = row["recorded_pass_source"].as_str() {
            write!(out, " {}", cite(reference, false)?)?;
        }
        writeln!(out)?;
        if let Some(bracket) = row["bracket"].as_str() {
            let pass = string(row.get("last_pass"), "missing last pass")?;
            let fail = string(row.get("first_fail"), "missing first fail")?;
            let pass_source = string(row.get("last_pass_source"), "missing pass citation")?;
            let fail_source = string(row.get("first_fail_source"), "missing fail citation")?;
            writeln!(
                out,
                "  {bracket} {pass} last pass {}, {fail} first fail {}",
                cite(pass_source, true)?,
                cite(fail_source, true)?
            )?;
        }
        if let Some(details) = row["details"].as_object() {
            for (label, item) in details {
                let reference = string(item.get("source"), "missing detail citation")?;
                let value = item["value"]
                    .as_str()
                    .map_or_else(|| item["value"].to_string(), str::to_owned);
                writeln!(out, "  {label} {value} {}", cite(reference, false)?)?;
            }
        }
    }
    if let Some(point) = result["discrimination"]["parameter"].as_array() {
        let label = string(point.first(), "missing discrimination label")?;
        let value = string(point.get(1), "missing discrimination value")?;
        let reference = string(point.get(2), "missing discrimination citation")?;
        writeln!(out, "\n{label} {value} {}", cite(reference, false)?)?;
        if let Some(cases) = result["discrimination"]["cases"].as_object() {
            for (case, row) in cases {
                let value = row[0].as_str().context("missing discrimination response")?;
                let passes = row[1].as_bool().context("missing discrimination outcome")?;
                let reference = row[2].as_str().context("missing discrimination source")?;
                writeln!(
                    out,
                    "{case} {value} {} {}",
                    cite(reference, false)?,
                    if passes { "pass" } else { "fail" }
                )?;
            }
        }
    }
    if let Some(notes) = result["scope"].as_array() {
        writeln!(out, "\nModel scope")?;
        for note in notes {
            let text = note[0].as_str().context("missing scope text")?;
            let source = note[1].as_str().context("missing scope citation")?;
            writeln!(out, "{text} {}", cite(source, true)?)?;
        }
    }
    writeln!(out, "\nOriginal citations (file:lines)")?;
    for (alias, mut ranges) in used {
        let path = result["files"][&alias]
            .as_str()
            .context("missing citation path")?;
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (first, last) in ranges {
            if let Some(tail) = merged
                .last_mut()
                .filter(|tail| first <= tail.1.saturating_add(1))
            {
                tail.1 = tail.1.max(last);
            } else {
                merged.push((first, last));
            }
        }
        let locations = merged
            .into_iter()
            .map(|(first, last)| {
                if first == last {
                    first.to_string()
                } else {
                    format!("{first}-{last}")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        writeln!(out, "{alias} {path}:{locations}")?;
    }
    writeln!(
        out,
        "Append --original to open cited lines. Select a source range and add --context for nearby unpinned lines."
    )?;
    Ok(out)
}

fn proof_references<'a>(
    result: &Value,
    sources: impl IntoIterator<Item = &'a str>,
) -> Result<String> {
    proof_references_inner(result, sources, None, None, &mut ProofLinks::new(false))
}

fn recorded_control_references<'a>(
    result: &Value,
    sources: impl IntoIterator<Item = &'a str>,
    control_source: &str,
    recorded_outcome_source: &str,
    links: &mut ProofLinks,
) -> Result<String> {
    let (alias, first, last) = parse_citation(control_source)?;
    let (outcome_alias, outcome_first, outcome_last) = parse_citation(recorded_outcome_source)?;
    proof_references_inner(
        result,
        sources,
        Some((alias, first, last)),
        Some((outcome_alias, outcome_first, outcome_last)),
        links,
    )
}

pub(crate) fn merge_line_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (first, last) in ranges {
        if let Some(previous) = merged
            .last_mut()
            .filter(|range| first <= range.1.saturating_add(1))
        {
            previous.1 = previous.1.max(last);
        } else {
            merged.push((first, last));
        }
    }
    merged
}

fn proof_references_inner<'a>(
    result: &Value,
    sources: impl IntoIterator<Item = &'a str>,
    landmark: Option<(&str, usize, usize)>,
    outcome: Option<(&str, usize, usize)>,
    links: &mut ProofLinks,
) -> Result<String> {
    use std::fmt::Write;

    let mut files = BTreeMap::<&str, Vec<(usize, usize)>>::new();
    for source in sources {
        let (alias, first, last) = parse_citation(source)?;
        files.entry(alias).or_default().push((first, last));
    }
    let mut out = String::new();
    let root = Path::new(string(result.get("root"), "missing source root")?);
    for (alias, ranges) in files {
        let merged = merge_line_ranges(ranges);
        let path = string(result["files"].get(alias), "missing proof source path")?;
        links.record_proof_ranges(path, &merged);
        let label_owner = if !links.is_compact() && (path.contains('!') || path.ends_with(".gz")) {
            path
        } else {
            alias
        };
        if landmark.is_some() || links.is_compact() {
            for (first, last) in merged {
                links.record_citation_span(alias, path, first, last);
                let location = if first == last {
                    first.to_string()
                } else {
                    format!("{first}–{last}")
                };
                let is_landmark =
                    landmark.is_some_and(|(source_alias, source_first, source_last)| {
                        source_alias == alias && first <= source_first && last >= source_last
                    });
                let label = if is_landmark {
                    format!("Recorded setup and result ({label_owner}:{first}-{last})")
                } else if links.is_compact() {
                    citation(label_owner, first, last)
                } else if first == last {
                    format!("{label_owner}:{location}")
                } else {
                    format!("{label_owner} lines {location}")
                };
                write!(out, " {}", links.link(root, alias, path, &label, first))?;
                if is_landmark && let Some((outcome_alias, outcome_first, outcome_last)) = outcome {
                    let outcome_path = string(
                        result["files"].get(outcome_alias),
                        "missing recorded outcome source path",
                    )?;
                    links.record_proof_ranges(outcome_path, &[(outcome_first, outcome_last)]);
                    links.record_citation_span(
                        outcome_alias,
                        outcome_path,
                        outcome_first,
                        outcome_last,
                    );
                    let outcome_label_owner = if !links.is_compact()
                        && (outcome_path.contains('!') || outcome_path.ends_with(".gz"))
                    {
                        outcome_path
                    } else {
                        outcome_alias
                    };
                    let outcome_label = if links.is_compact() {
                        format!(
                            "Recorded outcome ({})",
                            citation(outcome_label_owner, outcome_first, outcome_last)
                        )
                    } else if outcome_first == outcome_last {
                        format!("Recorded outcome ({outcome_label_owner}:{outcome_first})")
                    } else {
                        format!(
                            "Recorded outcome ({outcome_label_owner} lines {outcome_first}–{outcome_last})"
                        )
                    };
                    write!(
                        out,
                        " {}",
                        links.link(
                            root,
                            outcome_alias,
                            outcome_path,
                            &outcome_label,
                            outcome_first
                        )
                    )?;
                }
            }
        } else {
            let locations = merged
                .iter()
                .map(|(first, last)| {
                    if first == last {
                        first.to_string()
                    } else {
                        format!("{first}–{last}")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let anchor = merged
                .iter()
                .find(|(first, last)| first < last)
                .unwrap_or(&merged[0])
                .0;
            let label = if merged.len() == 1 && merged[0].0 == merged[0].1 {
                format!("{label_owner}:{locations}")
            } else {
                format!("{label_owner} lines {locations}")
            };
            write!(out, " {}", links.link(root, alias, path, &label, anchor))?;
        }
    }
    Ok(out)
}

fn render_compact_case_table(
    result: &Value,
    cases: &[Value],
    links: &mut ProofLinks,
) -> Result<Option<String>> {
    use std::fmt::Write;

    let cases = cases
        .iter()
        .filter(|case| case.get("recorded_pass_source").is_none())
        .collect::<Vec<_>>();
    if cases.len() < 2
        || cases.iter().any(|case| {
            case.get("details")
                .and_then(Value::as_object)
                .is_some_and(|details| !details.is_empty())
        })
    {
        return Ok(None);
    }

    let has_table_delimiter = |value: &str| {
        value
            .chars()
            .any(|character| matches!(character, '\n' | '\r' | '|'))
    };
    let mut bracket_label: Option<&str> = None;
    let mut rows = Vec::with_capacity(cases.len());
    for case in cases {
        let name = string(case.get("case"), "missing case label")?;
        if name.is_empty() || has_table_delimiter(name) {
            return Ok(None);
        }
        let Some(bracket) = case.get("bracket").and_then(Value::as_str) else {
            return Ok(None);
        };
        if bracket.trim().is_empty() || bracket.contains('\n') || bracket.contains('\r') {
            return Ok(None);
        }
        if bracket_label.is_some_and(|existing| existing != bracket) {
            return Ok(None);
        }
        bracket_label = Some(bracket);

        let response = string(case.get("control_response"), "missing case response")?;
        let passes = case["passes"]
            .as_bool()
            .context("missing modeled outcome")?;
        let last_pass = string(case.get("last_pass"), "missing last pass")?;
        let first_fail = string(case.get("first_fail"), "missing first fail")?;
        if [response, last_pass, first_fail]
            .iter()
            .any(|value| has_table_delimiter(value))
        {
            return Ok(None);
        }

        let citations = case_result_citations(case)
            .map(|source| string(Some(source), "invalid case citation"))
            .collect::<Result<Vec<_>>>()?;
        if citations.is_empty() {
            return Ok(None);
        }
        rows.push((name, response, passes, last_pass, first_fail, citations));
    }

    let mut out = String::new();
    writeln!(
        out,
        "\n{}",
        bracket_label.context("missing common bracket")?
    )?;
    writeln!(
        out,
        "| Case | Modeled response | Result | Last pass | First fail | Original references |"
    )?;
    writeln!(out, "| --- | ---: | --- | ---: | ---: | --- |")?;
    for (name, response, passes, last_pass, first_fail, citations) in rows {
        let references = proof_references_inner(result, citations, None, None, links)?;
        writeln!(
            out,
            "| {name} | {response} | {} | {last_pass} | {first_fail} |{references} |",
            if passes { "pass" } else { "fail" }
        )?;
    }
    Ok(Some(out))
}

fn render_proof(
    result: &Value,
    spec: &Value,
    decisions: &BTreeMap<&str, (String, String)>,
    snapshots: &BTreeMap<String, Vec<u8>>,
    max_bytes: usize,
    compact: bool,
    mut replay: Replay<'_>,
) -> Result<String> {
    use std::fmt::Write;

    let root = string(result.get("root"), "missing source root")?;
    if let Replay::Record(snapshot) = &mut replay {
        let finding = string(result.get("finding"), "missing finding ID")?;
        snapshot.bind((root.to_owned(), finding.to_owned()));
    }
    let controls = object(result.get("controls"), "missing model controls")?;
    let floor = string(result["floor"].get(0), "missing modeled floor")?;
    let floor_source = string(result["floor"].get(1), "missing floor citation")?;
    let mut links = ProofLinks::new(compact);
    if matches!(&replay, Replay::Record(_)) {
        links.track_proof_ranges();
    }
    let mut fixture = Vec::new();
    for (label, row) in controls {
        let value = row[0]
            .as_str()
            .map_or_else(|| row[0].to_string(), str::to_owned);
        let sources = row[1]
            .as_array()
            .context("missing control citations")?
            .iter()
            .map(|source| source.as_str().context("invalid control citation"))
            .collect::<Result<Vec<_>>>()?;
        fixture.push((format!("{label} {value}"), sources));
    }
    if !fixture
        .iter()
        .any(|(_, sources)| sources.contains(&floor_source))
    {
        fixture.push((format!("Modeled floor {floor}"), vec![floor_source]));
    }
    let fixture_line = render_fixture(result, &fixture, None, &mut links)?;
    let mut out = format!(
        "Original files verified against recorded digests. Citation labels cover the listed lines.\nSource root {root}\n"
    );
    let fixture_start = out.len();
    out.push_str(&fixture_line);
    write_proof_scope(&mut out, result, &mut links)?;
    let mut setup_excerpts = Vec::new();

    let cases = result["cases"]
        .as_array()
        .context("missing comparison cases")?;
    let table = if compact {
        render_compact_case_table(result, cases, &mut links)?
    } else {
        None
    };
    for row in cases
        .iter()
        .filter(|row| row.get("recorded_pass_source").is_some())
        .chain(
            cases
                .iter()
                .filter(|row| row.get("recorded_pass_source").is_none()),
        )
    {
        if table.is_some() && row.get("recorded_pass_source").is_none() {
            continue;
        }
        let name = string(row.get("case"), "missing case label")?;
        let response = string(row.get("control_response"), "missing case response")?;
        let source = string(row.get("control_source"), "missing case citation")?;
        let (alias, _, _) = parse_citation(source)?;
        let passes = row["passes"].as_bool().context("missing modeled outcome")?;
        let mut sources = vec![source];
        if row["recorded_pass_source"].as_str().is_some() {
            sources.extend(
                fixture
                    .iter()
                    .flat_map(|(_, sources)| sources.iter().copied())
                    .filter(|reference| {
                        reference
                            .split_once(':')
                            .is_some_and(|(file, _)| file == alias)
                    }),
            );
        }
        write!(
            out,
            "\n{name} {response} ({})",
            if passes { "pass" } else { "fail" }
        )?;
        if let Some(details) = row["details"].as_object() {
            for (label, item) in details {
                let value = item["value"]
                    .as_str()
                    .map_or_else(|| item["value"].to_string(), str::to_owned);
                write!(out, ", {label} {value}")?;
                sources.push(string(item.get("source"), "missing detail citation")?);
            }
        }
        if let Some(recorded) = row["recorded_pass_source"].as_str() {
            let references = recorded_control_references(
                result,
                sources.iter().copied(),
                source,
                recorded,
                &mut links,
            )?;
            writeln!(out, "{references}")?;
            if let Some(excerpt) = inline_setup(result, snapshots, source, &sources)? {
                setup_excerpts.push((out.len(), excerpt));
            }
        } else {
            writeln!(
                out,
                "{}",
                proof_references_inner(result, sources, None, None, &mut links)?
            )?;
        }
        if let Some(bracket) = row["bracket"].as_str() {
            let pass = string(row.get("last_pass"), "missing last pass")?;
            let fail = string(row.get("first_fail"), "missing first fail")?;
            let pass_source = string(row.get("last_pass_source"), "missing pass citation")?;
            let fail_source = string(row.get("first_fail_source"), "missing fail citation")?;
            let (pass_file, first_pass_line, last_pass_line) = parse_citation(pass_source)?;
            let (fail_file, first_fail_line, _) = parse_citation(fail_source)?;
            if compact
                && pass_file == fail_file
                && (first_pass_line..=last_pass_line.saturating_add(1)).contains(&first_fail_line)
            {
                writeln!(
                    out,
                    "{bracket}. Last pass {pass}, first fail {fail}{}",
                    proof_references_inner(
                        result,
                        [pass_source, fail_source],
                        None,
                        None,
                        &mut links,
                    )?
                )?;
            } else {
                writeln!(
                    out,
                    "{bracket}. Last pass {pass}{}, first fail {fail}{}",
                    proof_references_inner(result, [pass_source], None, None, &mut links)?,
                    proof_references_inner(result, [fail_source], None, None, &mut links)?
                )?;
            }
        }
    }
    if let Some(table) = table {
        out.push_str(&table);
    }
    if spec.get("selection").is_some() {
        let (case, (criterion, criterion_source), (measurement, measurement_source)) =
            selection_claims(result, spec, decisions)?;
        writeln!(
            out,
            "\nSelection for {case}. {criterion}{}",
            proof_references_inner(result, [criterion_source.as_str()], None, None, &mut links)?
        )?;
        writeln!(
            out,
            "Next measurement. {measurement}{}",
            proof_references_inner(
                result,
                [measurement_source.as_str()],
                None,
                None,
                &mut links
            )?
        )?;
    }
    if !compact {
        writeln!(
            out,
            "\nRead original lines with relay_read_source and citations [\"cited\"] or exact file ranges. In relay_evidence original mode, reuse=true rechecks lines without repeating verified replay."
        )?;
    }
    let setup_bytes = setup_excerpts
        .iter()
        .map(|(_, excerpt)| excerpt.rendered.len())
        .sum::<usize>();
    let linked_map = links.literal_source_map(Path::new(root));
    let source_map =
        if out.len() + linked_map.len() + setup_bytes < max_bytes && !linked_map.is_empty() {
            linked_map
        } else {
            links.source_map()
        };
    let base_len = out.len() + source_map.len();
    let compact_fixture = if let [(position, excerpt)] = setup_excerpts.as_slice() {
        let remaining = render_fixture(result, &fixture, Some(excerpt), &mut links)?;
        (base_len - fixture_line.len() + remaining.len() + excerpt.rendered.len() < max_bytes)
            .then_some((position + excerpt.rendered.len(), remaining))
    } else {
        None
    };
    for (position, excerpt) in setup_excerpts.into_iter().rev() {
        if compact_fixture.is_some()
            || out.len() + source_map.len() + excerpt.rendered.len() < max_bytes
        {
            out.insert_str(position, &excerpt.rendered);
            if let Replay::Record(snapshot) = &mut replay {
                for (offset, line) in excerpt.lines.into_iter().enumerate() {
                    snapshot.seen_or_remember_line(
                        excerpt.path,
                        excerpt.first + offset,
                        line,
                        true,
                    );
                }
            }
        }
    }
    if let Some((end, remaining)) = compact_fixture {
        // Keep the recorded setup together, followed by controls from other ranges.
        out.replace_range(fixture_start..fixture_start + fixture_line.len(), "");
        out.insert_str(end - fixture_line.len(), &remaining);
    }
    out.insert_str(fixture_start, &source_map);
    if let Replay::Record(snapshot) = &mut replay {
        snapshot.proof_ranges = links.take_proof_ranges();
    }
    Ok(out)
}

fn render_literal_proof(
    result: &Value,
    spec: &Value,
    decisions: &BTreeMap<&str, (String, String)>,
    snapshots: &BTreeMap<String, Vec<u8>>,
    pin_ranges: &BTreeMap<String, Vec<RangeInclusive<usize>>>,
    setup: &[String],
    max_bytes: usize,
    compact: bool,
    mut replay: Replay<'_>,
) -> Result<String> {
    use std::collections::BTreeSet;
    use std::fmt::Write;

    let root = string(result.get("root"), "missing source root")?;
    let finding = string(result.get("finding"), "missing finding ID")?;
    if let Replay::Record(witness) = &mut replay {
        witness.bind((root.to_owned(), finding.to_owned()));
    }
    let mut output =
        format!("Original source excerpts. | marks verified lines.\nSource root {root}\n");
    let map_position = output.len();
    let mut links = ProofLinks::new(compact);
    let mut shown = BTreeSet::new();
    let mut has_context = false;
    let mut repeated = 0;
    let compact_decision_excerpts = compact
        && spec
            .get("compact_decision_excerpts")
            .map(|value| {
                value
                    .as_bool()
                    .context("compact_decision_excerpts must be a boolean")
            })
            .transpose()?
            .unwrap_or(false);
    let mut write_section =
        |label: &str, citations: Vec<&str>, focus: Option<&str>| -> Result<()> {
            let section_start = output.len();
            let repeated_before = repeated;
            let mut displayed_rows = false;
            let mut sources: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
            for entry in citations {
                let (alias, first, last) = parse_citation(entry)?;
                sources.entry(alias).or_default().push((first, last));
            }
            writeln!(output, "\n{label}")?;
            let links_position = output.len();
            let mut section_links = ProofLinks::new(true);
            let section_spans = if compact {
                &mut links
            } else {
                &mut section_links
            };
            for (alias, ranges) in sources {
                let path = string(result["files"].get(alias), "missing source file")?;
                let raw =
                    std::str::from_utf8(snapshots.get(alias).context("missing source bytes")?)?;
                let mut lines = raw.lines();
                let mut previous = 0;
                for (first, last) in merge_line_ranges(ranges) {
                    writeln!(
                        output,
                        "{}",
                        section_spans.literal_span(Path::new(root), alias, path, first, last)
                    )?;
                    let rows = lines
                        .by_ref()
                        .skip(first - 1 - previous)
                        .take(last - first + 1);
                    let mut rendered_end = previous;
                    for (number, line) in (first..=last).zip(rows) {
                        rendered_end = number;
                        if !shown.insert((path, number)) {
                            continue;
                        }
                        let verified = pinned_range(pin_ranges, alias, number, number);
                        if let Some(excerpt) = focus.filter(|excerpt| {
                            verified
                                && first == last
                                && line.trim() != *excerpt
                                && line.contains(*excerpt)
                        }) {
                            ensure!(
                                output.len() + excerpt.len() + 32 < max_bytes,
                                "literal proof exceeds --max-bytes"
                            );
                            writeln!(output, "Line {number} excerpt | {excerpt}")?;
                            displayed_rows = true;
                            continue;
                        }
                        if let Replay::Record(witness) = &mut replay
                            && witness.record_proof_line(path, number, line, verified)
                        {
                            repeated += 1;
                            continue;
                        }
                        let marker = if verified { '|' } else { '~' };
                        has_context |= !verified;
                        ensure!(
                            output.len() + line.len() + 27 < max_bytes,
                            "literal proof exceeds --max-bytes"
                        );
                        writeln!(output, "{number} {marker} {line}")?;
                        displayed_rows = true;
                    }
                    ensure!(rendered_end == last, "citation exceeds original source");
                    if let Replay::Record(witness) = &mut replay {
                        witness.record_proof_span(path, first, last);
                    }
                    previous = last;
                }
            }
            if compact && !displayed_rows && repeated > repeated_before {
                output.truncate(section_start);
            }
            if !compact {
                output.insert_str(
                    links_position,
                    &section_links.literal_links(Path::new(root)),
                );
            }
            Ok(())
        };

    let cases = result["cases"]
        .as_array()
        .context("missing comparison cases")?;
    let recorded = cases
        .iter()
        .filter(|row| row.get("recorded_pass_source").is_some())
        .filter_map(|row| row["case"].as_str())
        .collect::<Vec<_>>();
    let setup_label = if recorded.is_empty() {
        "Fixture setup".to_owned()
    } else {
        format!("Fixture setup and recorded result. {}", recorded.join(", "))
    };
    write_section(
        &setup_label,
        setup.iter().map(String::as_str).collect(),
        None,
    )?;
    for case in cases
        .iter()
        .filter(|row| row.get("recorded_pass_source").is_none())
    {
        let name = string(case.get("case"), "missing case label")?;
        let passes = case["passes"]
            .as_bool()
            .context("missing modeled outcome")?;
        let mut label = format!("{name} ({})", if passes { "pass" } else { "fail" });
        if let Some(bracket) = case["bracket"].as_str() {
            write!(label, ". {bracket}, last pass then first fail")?;
        }
        let sources = case_result_citations(case)
            .filter_map(Value::as_str)
            .collect();
        write_section(&label, sources, None)?;
    }
    if spec.get("selection").is_some() {
        let (case, (criterion_text, criterion), (measurement_text, measurement)) =
            selection_claims(result, spec, decisions)?;
        write_section(
            &format!("Selection criterion for {case}"),
            vec![criterion],
            compact_decision_excerpts.then_some(criterion_text.as_str()),
        )?;
        write_section(
            "Next fixture measurement",
            vec![measurement],
            compact_decision_excerpts.then_some(measurement_text.as_str()),
        )?;
    }
    if let Some(scope) = result["scope"].as_array() {
        let heading = spec
            .get("scope_heading")
            .map(|value| string(Some(value), "scope_heading must be a string"))
            .transpose()?
            .unwrap_or("Model scope");
        write_section(
            heading,
            scope.iter().filter_map(|note| note[1].as_str()).collect(),
            None,
        )?;
    }
    if has_context {
        output.push_str("\n| verified line  ~ original line outside verified pin\n");
    }
    let source_root = Path::new(root);
    write_proof_replay_note(&mut output, repeated)?;
    let grouped = links.literal_source_map(source_root);
    let map = if output.len() + grouped.len() < max_bytes {
        grouped
    } else {
        links.source_map()
    };
    output.insert_str(map_position, &map);
    ensure!(
        output.len() < max_bytes,
        "literal proof exceeds --max-bytes"
    );
    Ok(output)
}

fn render_fixture(
    result: &Value,
    fixture: &[(String, Vec<&str>)],
    setup: Option<&InlineSetup<'_>>,
    links: &mut ProofLinks,
) -> Result<String> {
    let mut values = Vec::new();
    let mut sources = Vec::new();
    for (value, citations) in fixture {
        let before = sources.len();
        for &citation in citations {
            if let Some(setup) = setup {
                let (alias, first, last) = parse_citation(citation)?;
                if alias == setup.alias
                    && first >= setup.first
                    && last < setup.first + setup.lines.len()
                {
                    continue;
                }
            }
            sources.push(citation);
        }
        if sources.len() - before == citations.len() {
            values.push(value.as_str());
        }
    }
    if values.is_empty() && sources.is_empty() {
        return Ok(String::new());
    }
    let references = proof_references_inner(result, sources, None, None, links)?;
    if values.is_empty() {
        Ok(format!("\nMatched fixture sources.{references}\n"))
    } else {
        Ok(format!(
            "\nFixture conditions. {}{references}\n",
            values.join(", ")
        ))
    }
}

struct InlineSetup<'a> {
    alias: &'a str,
    path: &'a str,
    first: usize,
    lines: Vec<&'a str>,
    rendered: String,
}

fn inline_setup<'a>(
    result: &'a Value,
    snapshots: &'a BTreeMap<String, Vec<u8>>,
    control_source: &'a str,
    sources: &[&str],
) -> Result<Option<InlineSetup<'a>>> {
    use std::fmt::Write;

    let (alias, control_first, control_last) = parse_citation(control_source)?;
    let mut ranges = Vec::new();
    for source in sources {
        let (file, first, last) = parse_citation(source)?;
        if file == alias {
            ranges.push((first, last));
        }
    }
    let Some((first, last)) = merge_line_ranges(ranges)
        .into_iter()
        .find(|&(first, last)| first <= control_first && last >= control_last)
        .filter(|&(first, last)| first < control_first || last > control_last)
    else {
        return Ok(None);
    };
    let raw = std::str::from_utf8(&snapshots[alias])?;
    let mut lines = Vec::new();
    let mut rendered = format!("Original setup lines {alias}\n");
    for (number, line) in (first..=last).zip(raw.lines().skip(first - 1)) {
        writeln!(rendered, "{number} | {line}")?;
        if rendered.len() > INLINE_SETUP_BYTES {
            return Ok(None);
        }
        lines.push(line);
    }
    ensure!(
        lines.len() == last - first + 1,
        "setup exceeds original source lines"
    );
    let path = string(result["files"].get(alias), "missing setup source path")?;
    Ok(Some(InlineSetup {
        alias,
        path,
        first,
        lines,
        rendered,
    }))
}

fn write_proof_scope(out: &mut String, result: &Value, links: &mut ProofLinks) -> Result<()> {
    use std::fmt::Write;

    if let Some(scope) = result["scope"].as_array() {
        for note in scope {
            let text = string(note.get(0), "missing scope text")?;
            let source = string(note.get(1), "missing scope citation")?;
            writeln!(
                out,
                "\nModel scope. {text}{}",
                proof_references_inner(result, [source], None, None, links)?
            )?;
        }
    }
    Ok(())
}

fn render_witness(
    result: &Value,
    spec: &Value,
    decisions: &BTreeMap<&str, (String, String)>,
    pins: &[Pin],
    original: &str,
) -> Result<String> {
    use std::fmt::Write;

    let mut out = format!(
        "Read directly from original project files. | marks SHA-256 verified lines.\n{original}"
    );
    writeln!(out, "\nModeled results (source alias and line)")?;
    for row in result["cases"]
        .as_array()
        .context("missing comparison cases")?
    {
        let case = string(row.get("case"), "missing case label")?;
        let source = string(row.get("control_source"), "missing case citation")?;
        let passes = row["passes"].as_bool().context("missing modeled outcome")?;
        let outcome = if passes { "pass" } else { "fail" };
        write!(out, "{case} {source} {outcome}")?;
        if let Some(bracket) = row["bracket"].as_str() {
            let pass = string(row.get("last_pass_source"), "missing pass citation")?;
            let fail = string(row.get("first_fail_source"), "missing fail citation")?;
            write!(out, " | {bracket}: last pass {pass}, first fail {fail}")?;
            let (pass_alias, pass_line, _) = parse_citation(pass)?;
            let (fail_alias, fail_line, _) = parse_citation(fail)?;
            if pass_alias == fail_alias {
                let path = string(result["files"].get(pass_alias), "missing bracket path")?;
                let first = pass_line.min(fail_line);
                let last = pass_line.max(fail_line);
                if first == last {
                    write!(out, " [line {first}](<{path}:{first}>)")?;
                } else {
                    write!(out, " [lines {first}–{last}](<{path}:{first}>)")?;
                }
            }
        }
        writeln!(out)?;
    }
    if let Some(selection) = spec.get("selection") {
        let (case, (criterion_text, criterion), (_, measurement)) =
            selection_claims(result, spec, decisions)?;
        writeln!(out, "\nMeasured selection criterion for {case} {criterion}")?;
        if pins.iter().any(|pin| {
            pin.role.as_deref() == Some("decision")
                && selection["criterion"].as_str() == Some(pin.locator.as_str())
                && pin.focus.is_some()
        }) {
            writeln!(out, "{criterion_text}")?;
        }
        writeln!(out, "Next fixture measurement {measurement}")?;
    }
    if let Some(scope) = result["scope"].as_array() {
        for note in scope {
            let source = string(note.get(1), "missing scope citation")?;
            writeln!(out, "Model scope {source}")?;
        }
    }
    Ok(out)
}

fn parse_citation(citation: &str) -> Result<(&str, usize, usize)> {
    let (alias, span) = citation
        .rsplit_once(':')
        .context("use FILE:LINE or FILE:LINE-LINE")?;
    let (first, last) = span.split_once('-').unwrap_or((span, span));
    let first: usize = first.parse().context("invalid first source line")?;
    let last: usize = last.parse().context("invalid last source line")?;
    ensure!(first > 0 && first <= last, "invalid source line range");
    Ok((alias, first, last))
}

pub(crate) fn order_source_ranges<'a>(
    files: &Value,
    selected: BTreeMap<&'a str, Vec<(usize, usize)>>,
    preferred: &LineRanges,
) -> Result<Vec<(&'a str, Vec<(usize, usize)>)>> {
    let mut preferred_groups = Vec::new();
    let mut remaining_groups = Vec::new();

    for (alias, ranges) in selected {
        let path = files
            .get(alias)
            .and_then(Value::as_str)
            .with_context(|| format!("missing source path for alias {alias}"))?;
        let selected_ranges = merge_line_ranges(ranges);
        let preferred_ranges = merge_line_ranges(preferred.get(path).cloned().unwrap_or_default());
        let mut preferred_for_file = Vec::new();
        let mut remaining_for_file = Vec::new();

        for (first, last) in selected_ranges {
            let mut next = Some(first);
            for &(preferred_first, preferred_last) in &preferred_ranges {
                let Some(cursor) = next else {
                    break;
                };
                if preferred_last < cursor {
                    continue;
                }
                if preferred_first > last {
                    break;
                }

                let intersection_first = cursor.max(preferred_first);
                let intersection_last = last.min(preferred_last);
                if intersection_first > intersection_last {
                    continue;
                }
                if cursor < intersection_first {
                    remaining_for_file.push((cursor, intersection_first - 1));
                }
                preferred_for_file.push((intersection_first, intersection_last));
                next = if intersection_last == last {
                    None
                } else {
                    Some(intersection_last + 1)
                };
            }
            if let Some(cursor) = next.filter(|&cursor| cursor <= last) {
                remaining_for_file.push((cursor, last));
            }
        }

        if !preferred_for_file.is_empty() {
            preferred_groups.push((alias, preferred_for_file));
        }
        if !remaining_for_file.is_empty() {
            remaining_groups.push((alias, remaining_for_file));
        }
    }

    preferred_groups.extend(remaining_groups);
    Ok(preferred_groups)
}

fn comparison_citations(
    result: &Value,
    case_specs: &Map<String, Value>,
    snapshots: &BTreeMap<String, Vec<u8>>,
    group: SourceGroup,
) -> Result<Vec<String>> {
    let mut citations = Vec::new();
    if matches!(group, SourceGroup::Cited | SourceGroup::Setup) {
        citations.push(&result["floor"][1]);
        if let Some(controls) = result["controls"].as_object() {
            for value in controls.values() {
                if let Some(sources) = value[1].as_array() {
                    citations.extend(sources);
                }
            }
        }
    }
    if group == SourceGroup::Setup {
        if let Some(cases) = result["cases"].as_array() {
            for case in cases
                .iter()
                .filter(|row| row.get("recorded_pass_source").is_some())
            {
                citations.extend(case_citations(case));
            }
        }
    }
    if matches!(group, SourceGroup::Cited | SourceGroup::Cases) {
        if let Some(cases) = result["cases"].as_array() {
            for case in cases {
                citations.extend(case_citations(case));
            }
        }
        if let Some(cases) = result["discrimination"]["cases"].as_object() {
            citations.push(&result["discrimination"]["parameter"][2]);
            citations.extend(cases.values().map(|row| &row[2]));
        }
    }
    for (role, role_group) in [
        ("decision", SourceGroup::Decision),
        ("scope", SourceGroup::Scope),
    ] {
        if (group == SourceGroup::Cited || group == role_group)
            && let Some(notes) = result[role].as_array()
        {
            citations.extend(notes.iter().map(|note| &note[1]));
        }
    }
    let mut lines: Vec<_> = citations
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if !matches!(group, SourceGroup::Cited | SourceGroup::Cases) {
        return Ok(lines);
    }
    for case in case_specs.values() {
        let response = case["response"]
            .as_str()
            .context("missing response field")?;
        let bracket = case["bracket"]["parameters"].as_str();
        for field in std::iter::once(response).chain(bracket) {
            let (alias, pointer) = field.split_once('#').context("invalid case field")?;
            if let Some((parent, _)) = pointer
                .rsplit_once('/')
                .filter(|(parent, _)| !parent.is_empty())
            {
                let (_, line, _) = pointer_value(&snapshots[alias], parent)?;
                lines.push(citation(alias, line, line));
            }
            if Some(field) == bracket {
                let (_, line, _) = pointer_value(&snapshots[alias], pointer)?;
                lines.push(citation(alias, line, line));
            }
        }
    }
    Ok(lines)
}

fn case_citations(case: &Value) -> impl Iterator<Item = &Value> {
    case_result_citations(case).chain(case.get("endpoint_source"))
}

fn case_result_citations(case: &Value) -> impl Iterator<Item = &Value> {
    [
        "control_source",
        "last_pass_source",
        "first_fail_source",
        "recorded_pass_source",
    ]
    .into_iter()
    .filter_map(|key| case.get(key))
    .chain(
        case["details"]
            .as_object()
            .into_iter()
            .flat_map(|details| details.values().map(|value| &value["source"])),
    )
}

fn pinned_range(
    pin_ranges: &BTreeMap<String, Vec<RangeInclusive<usize>>>,
    alias: &str,
    first: usize,
    last: usize,
) -> bool {
    pin_ranges.get(alias).is_none_or(|pins| {
        pins.iter()
            .any(|pin| pin.contains(&first) && pin.contains(&last))
    })
}

pub(crate) fn render_pin_ranges(
    root: &Path,
    finding: &str,
    pins: &[Pin],
    citations: &[String],
    max_bytes: usize,
    context: bool,
    replay: Replay<'_>,
) -> Result<String> {
    let root = root.canonicalize().context("canonicalize source root")?;
    ensure!(root.is_dir(), "source root is not a directory");

    let registered_files = pins
        .iter()
        .filter_map(|pin| {
            pin.locator
                .rsplit_once('#')
                .map(|(file, _)| file.to_owned())
        })
        .collect::<std::collections::BTreeSet<_>>();
    let mut requested_files = if citations.is_empty() && matches!(&replay, Replay::Find(_)) {
        registered_files.clone()
    } else {
        std::collections::BTreeSet::new()
    };
    for citation in citations {
        let (file, _, _) = parse_citation(citation)?;
        ensure!(
            registered_files.contains(file),
            "source file is not registered by a pin: {file}"
        );
        requested_files.insert(file.to_owned());
    }
    ensure!(!requested_files.is_empty(), "no source ranges requested");

    let mut snapshots = BTreeMap::<String, Vec<u8>>::new();
    let mut pin_ranges = BTreeMap::<String, Vec<RangeInclusive<usize>>>::new();
    let mut remaining = MAX_SOURCE_BYTES;
    for file in &requested_files {
        let bytes = read_source(&root, file, remaining)
            .with_context(|| format!("read pinned source file: {file}"))?;
        remaining -= bytes.len();
        snapshots.insert(file.clone(), bytes);
        pin_ranges.insert(file.clone(), Vec::new());
    }

    for pin in pins {
        let Some((file, selector)) = pin.locator.rsplit_once('#') else {
            continue;
        };
        let Some(snapshot) = snapshots.get(file) else {
            continue;
        };
        let excerpt = pin
            .verify_snapshot(snapshot, selector)
            .with_context(|| format!("verify comparison pin {}", pin.locator))?;
        if selector.starts_with('L') {
            pin_ranges
                .get_mut(file)
                .expect("requested file has a pin range entry")
                .push(excerpt.first..=excerpt.last);
        }
    }

    for ranges in pin_ranges.values_mut() {
        ranges.sort_by_key(|range| *range.start());
        let mut merged = Vec::<RangeInclusive<usize>>::with_capacity(ranges.len());
        for range in std::mem::take(ranges) {
            if let Some(previous) = merged.last_mut() {
                let start = *previous.start();
                let end = *previous.end();
                if *range.start() <= end.saturating_add(1) {
                    *previous = start..=end.max(*range.end());
                    continue;
                }
            }
            merged.push(range);
        }
        *ranges = merged;
    }

    let mut files = Map::new();
    for file in &requested_files {
        files.insert(file.clone(), Value::String(file.clone()));
    }
    let result = json!({
        "root": root.display().to_string(),
        "finding": finding,
        "files": Value::Object(files),
    });
    render_original(
        &result,
        &snapshots,
        &pin_ranges,
        citations,
        max_bytes,
        context,
        replay,
    )
}

fn render_original(
    result: &Value,
    snapshots: &BTreeMap<String, Vec<u8>>,
    pin_ranges: &BTreeMap<String, Vec<RangeInclusive<usize>>>,
    citations: &[String],
    max_bytes: usize,
    context: bool,
    mut replay: Replay<'_>,
) -> Result<String> {
    use std::fmt::Write;

    let (offset, include_context, reuse, paged, preferred_bytes, proof_ranges) = match &mut replay {
        Replay::VerifiedDelta(_, source_read) => {
            let offset = source_read.page.as_mut().map(|page| {
                *page.next = None;
                page.offset
            });
            (
                offset,
                source_read.context,
                source_read.reuse,
                source_read.page.is_some(),
                source_read
                    .page
                    .as_ref()
                    .and_then(|page| page.preferred_bytes),
                source_read.page.as_ref().and_then(|page| page.proof_ranges),
            )
        }
        _ => (None, context, false, false, None, None),
    };
    let mut selected = BTreeMap::<&str, Vec<(usize, usize)>>::new();
    for citation in citations {
        let (alias, first, last) = parse_citation(citation)?;
        ensure!(
            snapshots.contains_key(alias),
            "unknown source alias: {alias}"
        );
        ensure!(
            context
                || matches!(&replay, Replay::Find(_))
                || pinned_range(pin_ranges, alias, first, last),
            "citation {citation} exceeds its verified source pin"
        );
        selected.entry(alias).or_default().push((first, last));
    }
    if let Replay::Citations { compact, proof } = replay {
        return render_citation_checks(
            result, snapshots, pin_ranges, selected, max_bytes, compact, proof,
        );
    }
    let root = result["root"].as_str().context("missing source root")?;
    if let Replay::Find(mut query) = replay {
        if let Some(witness) = query.witness.as_deref_mut() {
            let finding = result["finding"].as_str().context("missing finding ID")?;
            witness.bind((root.to_owned(), finding.to_owned()));
        }
        return crate::source_search::render(
            Path::new(root),
            &result["files"],
            snapshots,
            pin_ranges,
            selected,
            query,
            context,
            max_bytes,
        );
    }
    let finding = result["finding"].as_str().context("missing finding ID")?;
    let witness_source = (root.to_owned(), finding.to_owned());
    match &mut replay {
        Replay::Record(snapshot) => {
            snapshot.bind(witness_source.clone());
        }
        Replay::VerifiedDelta(snapshot, ..) => {
            snapshot.bind(witness_source.clone());
        }
        Replay::All | Replay::Citations { .. } | Replay::Find(_) => {}
    }
    let mut output = format!("Source root: {root}\n");
    let mut already_shown = 0;
    let mut context_shown = 0;
    let mut outside_pins = 0;
    if offset.is_some() {
        for (alias, ranges) in &selected {
            let end = ranges.iter().map(|&(_, last)| last).max().unwrap_or(0);
            let line_count = std::str::from_utf8(&snapshots[*alias])?.lines().count();
            ensure!(end <= line_count, "{alias}:{end} exceeds end of source");
        }
    }
    let verified_only = !include_context;
    let mut position = 0;
    let mut next_page = None;
    let mut emitted_line = false;
    let mut repeated_ranges = BTreeMap::<&str, Vec<(usize, usize)>>::new();
    let mut returned_verified = BTreeMap::<&str, Vec<(usize, usize)>>::new();
    let link_returned_lines = paged && reuse && proof_ranges.is_some();
    if include_context && !verified_only {
        writeln!(
            output,
            "| verified source line   ~ neighboring original line outside the verified pins"
        )?;
    }
    let gaps = if let Replay::VerifiedDelta(snapshot, _) = &replay
        && reuse
        && offset == Some(0)
        && snapshot.proof_ranges().is_some_and(|ranges| {
            !ranges.is_empty()
                && ranges.keys().all(|path| {
                    selected
                        .keys()
                        .any(|alias| result["files"][*alias].as_str() == Some(path.as_str()))
                })
        }) {
        proof_citation_gaps(result, &selected, snapshot)?
    } else {
        String::new()
    };
    let ordered = if let Some(proof_ranges) = proof_ranges {
        order_source_ranges(&result["files"], selected, proof_ranges)?
    } else {
        selected.into_iter().collect()
    };
    'files: for (alias, mut ranges) in ordered {
        ranges.sort_unstable();
        let path = result["files"][alias]
            .as_str()
            .context("missing source file")?;
        let mut print_heading = true;
        let mut next_line = 1;
        let mut lines = std::str::from_utf8(&snapshots[alias])?.lines();
        for (first, last) in ranges {
            if first > next_line {
                lines.by_ref().take(first - next_line).for_each(drop);
                next_line = first;
            }
            while next_line <= last {
                let line = lines
                    .next()
                    .with_context(|| format!("{alias}:{next_line} exceeds end of source"))?;
                let line_position = position;
                position += 1;
                if offset.is_some_and(|offset| line_position < offset) {
                    next_line += 1;
                    continue;
                }
                let verified = pinned_range(pin_ranges, alias, next_line, next_line);
                if verified_only && !verified {
                    outside_pins += 1;
                    next_line += 1;
                    continue;
                }
                let marker = if verified { '|' } else { '~' };
                let is_repeat = reuse
                    && matches!(&replay, Replay::VerifiedDelta(snapshot, ..)
                    if snapshot.line_was_shown(path, next_line, line, verified));
                if is_repeat {
                    if verified {
                        already_shown += 1;
                        if link_returned_lines {
                            returned_verified
                                .entry(alias)
                                .or_default()
                                .push((next_line, next_line));
                        }
                        if paged {
                            let previous = repeated_ranges.entry(alias).or_default();
                            if let Some(range) =
                                previous.last_mut().filter(|range| range.1 + 1 == next_line)
                            {
                                range.1 = next_line;
                            } else {
                                previous.push((next_line, next_line));
                            }
                        }
                    } else {
                        context_shown += 1;
                    }
                    next_line += 1;
                    continue;
                }
                let heading = if !print_heading {
                    String::new()
                } else if alias == path {
                    format!("\n{path}\n")
                } else {
                    format!("\n{alias} {path}\n")
                };
                let row = format!("{next_line} {marker} {line}\n");
                // A single long original line still gets the regular page budget.
                let page_bytes = if emitted_line {
                    preferred_bytes.unwrap_or(max_bytes)
                } else {
                    max_bytes
                };
                if paged
                    && output.len() + heading.len() + row.len() + SOURCE_PAGE_RESERVE_BYTES
                        >= page_bytes
                {
                    ensure!(emitted_line, "{alias}:{next_line} exceeds the page size");
                    next_page = Some(line_position);
                    break 'files;
                }
                ensure!(
                    output.len() + heading.len() + row.len() < max_bytes,
                    "comparison exceeds --max-bytes"
                );
                if let Replay::Record(snapshot)
                | Replay::VerifiedDelta(snapshot, SourceRead { reuse: true, .. }) = &mut replay
                {
                    snapshot.seen_or_remember_line(path, next_line, line, verified);
                }
                if link_returned_lines && verified {
                    returned_verified
                        .entry(alias)
                        .or_default()
                        .push((next_line, next_line));
                }
                output.push_str(&heading);
                output.push_str(&row);
                print_heading = false;
                emitted_line = true;
                next_line += 1;
            }
        }
    }
    if already_shown > 0 {
        let noun = if already_shown == 1 { "line" } else { "lines" };
        writeln!(
            output,
            "\n{already_shown} identical verified {noun} already shown by this source lookup."
        )?;
    }
    if context_shown > 0 {
        let noun = if context_shown == 1 { "line" } else { "lines" };
        writeln!(
            output,
            "\n{context_shown} unchanged neighboring {noun} already shown."
        )?;
    }
    if outside_pins > 0 {
        let noun = if outside_pins == 1 { "line" } else { "lines" };
        writeln!(
            output,
            "\n{outside_pins} {noun} outside the verified pins. Use relay_read_source with context=true for neighboring lines."
        )?;
    }
    ensure!(
        offset.is_none_or(|start| start <= position),
        "page offset exceeds selected ranges"
    );
    if !repeated_ranges.is_empty() {
        let mut locations = String::new();
        for (alias, ranges) in repeated_ranges {
            write!(locations, " {alias}:")?;
            for (index, (first, last)) in merge_line_ranges(ranges).into_iter().enumerate() {
                if index > 0 {
                    locations.push(',');
                }
                write!(locations, "{first}")?;
                if last != first {
                    write!(locations, "-{last}")?;
                }
            }
        }
        let cursor_reserve = if next_page.is_some() {
            SOURCE_CURSOR_RESERVE_BYTES
        } else {
            0
        };
        if output.len() + locations.len() + "Rechecked locations:\n".len() + cursor_reserve
            < preferred_bytes.unwrap_or(max_bytes)
        {
            writeln!(output, "Rechecked locations:{locations}")?;
        }
    }
    let gap_note = if next_page.is_none() && !gaps.is_empty() {
        format!("\nProof ranges outside this request\n{gaps}")
    } else {
        String::new()
    };
    let mut returned_links = ProofLinks::new(true);
    for (alias, ranges) in returned_verified {
        let path = string(result["files"].get(alias), "missing source path")?;
        for (first, last) in merge_line_ranges(ranges) {
            returned_links.record_citation_span(alias, path, first, last);
        }
    }
    let page_limit = preferred_bytes.unwrap_or(max_bytes);
    let cursor_reserve = if next_page.is_some() {
        SOURCE_CURSOR_RESERVE_BYTES
    } else {
        0
    };
    let mut citation_heading = "\nSource citations\n";
    let returned_links = returned_links.literal_links(Path::new(root));
    for link in returned_links.lines() {
        if output.len() + citation_heading.len() + link.len() + 1 + gap_note.len() + cursor_reserve
            < page_limit
        {
            output.push_str(citation_heading);
            writeln!(output, "{link}")?;
            citation_heading = "";
        }
    }
    if output.len() + gap_note.len() < page_limit {
        output.push_str(&gap_note);
    }
    ensure!(output.len() < max_bytes, "comparison exceeds --max-bytes");
    if let Replay::VerifiedDelta(_, source_read) = &mut replay {
        if let Some(page) = source_read.page.as_mut() {
            *page.next = next_page;
        }
    }
    Ok(output)
}

fn render_citation_checks(
    result: &Value,
    snapshots: &BTreeMap<String, Vec<u8>>,
    pin_ranges: &BTreeMap<String, Vec<RangeInclusive<usize>>>,
    selected: BTreeMap<&str, Vec<(usize, usize)>>,
    max_bytes: usize,
    compact: bool,
    proof: Option<&WitnessSnapshot>,
) -> Result<String> {
    use std::fmt::Write;

    let coverage = proof
        .map(|proof| render_proof_coverage(result, &selected, proof))
        .transpose()?;
    let mut verified = Vec::new();
    let mut context = Vec::new();
    for (alias, mut ranges) in selected {
        ranges.sort_unstable();
        let line_count = std::str::from_utf8(&snapshots[alias])?.lines().count();
        let mut previous = 0;
        for (first, last) in ranges {
            ensure!(last <= line_count, "{alias}:{last} exceeds end of source");
            let mut start = first.max(previous + 1);
            while start <= last {
                let pinned = pinned_range(pin_ranges, alias, start, start);
                let mut end = start;
                while end < last && pinned_range(pin_ranges, alias, end + 1, end + 1) == pinned {
                    end += 1;
                }
                let group = if pinned { &mut verified } else { &mut context };
                group.push(citation(alias, start, end));
                start = end + 1;
            }
            previous = previous.max(last);
        }
    }
    let mut output = String::new();
    let mut links = ProofLinks::new(compact);
    for (label, ranges) in [
        ("Verified source", verified),
        ("Neighboring context read", context),
    ] {
        if !ranges.is_empty() {
            writeln!(
                output,
                "{label}{}",
                proof_references_inner(
                    result,
                    ranges.iter().map(String::as_str),
                    None,
                    None,
                    &mut links,
                )?
            )?;
        }
    }
    output.push_str(&links.source_map());
    if let Some(coverage) = coverage {
        writeln!(output, "\n{coverage}")?;
    }
    ensure!(
        output.len() < max_bytes,
        "citation check exceeds --max-bytes"
    );
    Ok(output)
}

fn render_proof_coverage(
    result: &Value,
    selected: &BTreeMap<&str, Vec<(usize, usize)>>,
    proof: &WitnessSnapshot,
) -> Result<String> {
    let links = proof_citation_gaps(result, selected, proof)?;
    if links.is_empty() {
        Ok("Citations cover the preceding proof.".into())
    } else {
        Ok(format!(
            "Proof ranges missing from these citations\n{}",
            links.trim_end()
        ))
    }
}

fn proof_citation_gaps(
    result: &Value,
    selected: &BTreeMap<&str, Vec<(usize, usize)>>,
    proof: &WitnessSnapshot,
) -> Result<String> {
    let root = string(result.get("root"), "missing source root")?;
    let finding = string(result.get("finding"), "missing finding ID")?;
    ensure!(
        proof.identity() == Some((root, finding)),
        "open a proof for this topic in the same connection to check citation coverage"
    );
    let expected = proof
        .proof_ranges
        .as_ref()
        .filter(|ranges| !ranges.is_empty())
        .context("the preceding proof has no line ranges to check")?;
    let mut cited = LineRanges::new();
    for (alias, ranges) in selected {
        let path = string(result["files"].get(*alias), "missing citation source path")?;
        cited
            .entry(path.to_owned())
            .or_default()
            .extend_from_slice(ranges);
    }
    let root = Path::new(root);
    let mut missing = ProofLinks::new(true);
    for (path, ranges) in expected {
        let covered = merge_line_ranges(cited.remove(path).unwrap_or_default());
        for (first, last) in merge_line_ranges(ranges.clone()) {
            let mut next = first;
            for &(start, end) in &covered {
                if end < next {
                    continue;
                }
                if start > last {
                    break;
                }
                if start > next {
                    missing.literal_span(root, path, path, next, start - 1);
                }
                next = end.saturating_add(1);
                if next > last {
                    break;
                }
            }
            if next <= last {
                missing.literal_span(root, path, path, next, last);
            }
        }
    }
    Ok(missing.literal_links(root))
}

fn render_primary(result: &Value, snapshots: &BTreeMap<String, Vec<u8>>) -> Result<String> {
    use std::collections::BTreeSet;
    use std::fmt::Write;

    let mut output = format!(
        "{} | Original source excerpts, SHA-256 verified\nSource root: {}\n",
        result["finding"].as_str().context("missing finding ID")?,
        result["root"].as_str().context("missing source root")?,
    );
    let mut write_section = |heading: &str, sources: Vec<&str>| -> Result<()> {
        let mut selected = BTreeMap::<&str, BTreeSet<usize>>::new();
        for citation in sources {
            let (alias, first, last) = parse_citation(citation)?;
            selected.entry(alias).or_default().extend(first..=last);
        }
        writeln!(output, "\n{heading}")?;
        for (alias, lines) in selected {
            let path = result["files"][alias]
                .as_str()
                .context("missing source file")?;
            writeln!(output, "{alias} {path}")?;
            let snapshot = snapshots.get(alias).context("missing primary snapshot")?;
            for (index, line) in std::str::from_utf8(snapshot)?.lines().enumerate() {
                if lines.contains(&(index + 1)) {
                    writeln!(output, "{} | {}", index + 1, line.trim_start())?;
                }
            }
        }
        Ok(())
    };
    let controls = result["controls"]
        .as_object()
        .context("missing fixture controls")?;
    let floor_source = result["floor"][1]
        .as_str()
        .context("missing floor citation")?;
    write_section(
        "Fixture controls",
        controls
            .values()
            .filter_map(|value| value[1].as_array()?.last()?.as_str())
            .chain([floor_source])
            .collect(),
    )?;
    for case in result["cases"]
        .as_array()
        .context("missing comparison cases")?
    {
        let sources = case_citations(case).filter_map(Value::as_str).collect();
        let name = case["case"]
            .as_str()
            .context("missing comparison case label")?;
        let title = if let Some(bracket) = case["bracket"].as_str() {
            format!("{name} | {bracket}, last pass then first fail")
        } else {
            name.to_owned()
        };
        write_section(&title, sources)?;
    }
    for (key, label) in [
        ("decision", "Next fixture decision"),
        ("scope", "Model scope"),
    ] {
        if let Some(notes) = result[key].as_array() {
            write_section(
                label,
                notes.iter().filter_map(|note| note[1].as_str()).collect(),
            )?;
        }
    }
    writeln!(
        output,
        "\nOpen nearby original lines with --original FILE:LINE-LINE (MCP mode original)."
    )?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_literal_decision_excerpts_leave_full_lines_available() {
        let full_decision = "Setup details. Use the candidate after measurement. Additional notes.";
        let result = json!({
            "finding":"reference",
            "root":"/project",
            "files":{"A":"result.json","D":"decision.txt"},
            "cases":[{"case":"Candidate","control_source":"A:1","passes":true}],
        });
        let spec = json!({
            "compact_decision_excerpts":true,
            "selection":{"case":"Candidate","criterion":"criterion","measurement":"measurement"},
        });
        let decisions = BTreeMap::from([
            (
                "criterion",
                ("Use the candidate after measurement.".into(), "D:2".into()),
            ),
            ("measurement", ("Measure valley.".into(), "D:3".into())),
        ]);
        let snapshots = BTreeMap::from([
            ("A".into(), b"104.25\n".to_vec()),
            (
                "D".into(),
                format!("Decision\n{full_decision}\nMeasure valley.\n").into_bytes(),
            ),
        ]);
        let pins = BTreeMap::from([("A".into(), vec![1..=1]), ("D".into(), vec![2..=3])]);
        let mut snapshot = WitnessSnapshot::default();
        let compact = render_literal_proof(
            &result,
            &spec,
            &decisions,
            &snapshots,
            &pins,
            &[],
            8192,
            true,
            Replay::Record(&mut snapshot),
        )
        .unwrap();
        assert!(compact.contains("Line 2 excerpt | Use the candidate after measurement."));
        assert!(!compact.contains(full_decision));
        assert!(!snapshot.line_was_shown("decision.txt", 2, full_decision, true));
        assert!(snapshot.line_was_shown("decision.txt", 3, "Measure valley.", true));
        let full = render_literal_proof(
            &result,
            &spec,
            &decisions,
            &snapshots,
            &pins,
            &[],
            8192,
            false,
            Replay::All,
        )
        .unwrap();
        assert!(full.contains(full_decision));
    }

    #[test]
    fn compact_table_groups_exact_case_values_with_their_own_source_ranges() {
        let result = json!({
            "root": "/project",
            "files": {"A": "result.json"},
        });
        let mut cases = [
            json!({
                "case":"Fallback", "control_response":"104.2500", "passes":true,
                "bracket":"Fine bracket (Ω)", "last_pass":"19.2", "first_fail":"19.3",
                "control_source":"A:3", "last_pass_source":"A:4", "first_fail_source":"A:5",
            }),
            json!({
                "case":"Next candidate", "control_response":"103.5001", "passes":false,
                "bracket":"Fine bracket (Ω)", "last_pass":"20.2", "first_fail":"20.3",
                "control_source":"A:7", "last_pass_source":"A:8", "first_fail_source":"A:9",
            }),
        ];
        let mut links = ProofLinks::new(true);
        let table = render_compact_case_table(&result, &cases, &mut links)
            .unwrap()
            .unwrap();
        assert!(table.contains("| Fallback | 104.2500 | pass | 19.2 | 19.3 | [A:3-5] |"));
        assert!(table.contains("| Next candidate | 103.5001 | fail | 20.2 | 20.3 | [A:7-9] |"));
        let map = links.literal_source_map(Path::new("/project"));
        assert!(map.contains("A [result.json lines 3-5, 7-9](</project/result.json:3>)"));

        cases[1].as_object_mut().unwrap().remove("bracket");
        let mut links = ProofLinks::new(true);
        assert!(
            render_compact_case_table(&result, &cases, &mut links)
                .unwrap()
                .is_none()
        );
        assert!(links.source_map().is_empty());
    }

    #[test]
    fn primary_render_reads_original_numeric_tokens_and_citations() {
        let result = json!({
            "finding":"archived",
            "root":"/project",
            "files":{"A":"result.json","S2":"decision.json"},
            "controls":{"Floor":["103.5",["A:2"]]},
            "floor":["103.5","A:2"],
            "cases":[{
                "case":"Candidate",
                "control_source":"A:3",
                "passes":true,
                "last_pass_source":"A:4",
                "first_fail_source":"A:5",
                "bracket":"Fine bracket",
            }],
            "decision":[["select after measurement","S2:2-3"]],
        });
        let snapshots = BTreeMap::from([
            (
                "A".to_owned(),
                b"{\n  \"floor\": 103.500,\n  \"valley\": 104.00000000000002,\n  19.2,\n  19.3\n}"
                    .to_vec(),
            ),
            (
                "S2".to_owned(),
                b"{\n  \"criterion\":\n    \"select after measurement\"\n}".to_vec(),
            ),
        ]);
        let view = render_primary(&result, &snapshots).unwrap();
        assert_eq!(view.matches("2 | \"floor\": 103.500,").count(), 1);
        assert!(view.contains("3 | \"valley\": 104.00000000000002,\n4 | 19.2,\n5 | 19.3"));
        assert!(
            view.contains("decision.json\n2 | \"criterion\":\n3 | \"select after measurement\"")
        );
        let witness = render_witness(&result, &json!({}), &BTreeMap::new(), &[], &view).unwrap();
        assert!(
            witness.contains(
                "Fine bracket: last pass A:4, first fail A:5 [lines 4–5](<result.json:4>)"
            )
        );
    }

    #[test]
    fn default_replay_includes_case_and_bracket_headers() {
        let case = json!({
            "response":"A#/candidate/a/valley",
            "bracket":{"parameters":"A#/candidate/a/intervals/4096"},
        });
        let cases = Map::from_iter([("A".to_owned(), case)]);
        let snapshots = BTreeMap::from([(
            "A".to_owned(),
            b"{\n  \"candidate\": {\n    \"a\": {\n      \"valley\": 104.25,\n      \"intervals\": {\n        \"4096\": [19, 20]\n      }\n    }\n  }\n}".to_vec(),
        )]);
        let result = json!({"cases":[{"control_source":"A:4"}]});
        let citations =
            comparison_citations(&result, &cases, &snapshots, SourceGroup::Cited).unwrap();
        assert_eq!(citations, ["A:4", "A:3", "A:5", "A:6"]);
    }
}

fn optional_object<'a>(value: &'a Value, key: &str) -> Result<&'a Map<String, Value>> {
    match value.get(key) {
        None => Ok(empty_object()),
        Some(value) => value
            .as_object()
            .with_context(|| format!("comparison {key} must be an object")),
    }
}

fn empty_object() -> &'static Map<String, Value> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(Map::new)
}

fn object<'a>(value: Option<&'a Value>, message: &str) -> Result<&'a Map<String, Value>> {
    value
        .and_then(Value::as_object)
        .with_context(|| message.to_owned())
}

fn string<'a>(value: Option<&'a Value>, message: &str) -> Result<&'a str> {
    value
        .and_then(Value::as_str)
        .with_context(|| message.to_owned())
}

fn pair_refs<'a>(value: &'a Value, message: &str) -> Result<[&'a str; 2]> {
    let values = value.as_array().with_context(|| message.to_owned())?;
    ensure!(values.len() == 2, "{message}");
    Ok([
        string(values.first(), message)?,
        string(values.get(1), message)?,
    ])
}

fn fact(reference: &str, snapshots: &BTreeMap<String, Vec<u8>>) -> Result<(ExactValue, String)> {
    let (alias, pointer) = reference
        .split_once('#')
        .context("invalid comparison field reference")?;
    ensure!(
        pointer.starts_with('/'),
        "invalid comparison field: {reference}"
    );
    let bytes = snapshots
        .get(alias)
        .with_context(|| format!("invalid comparison field: {reference}"))?;
    let (raw, first, last) = pointer_value(bytes, pointer)
        .with_context(|| format!("read comparison field: {reference}"))?;
    Ok((ExactValue::from_raw(raw)?, citation(alias, first, last)))
}

fn pointer_value<'a>(bytes: &'a [u8], selector: &str) -> Result<(&'a RawValue, usize, usize)> {
    let document = std::str::from_utf8(bytes).context("JSON source is not UTF-8")?;
    let document = document.strip_prefix('\u{feff}').unwrap_or(document);
    let mut raw: &RawValue = serde_json::from_str(document).context("invalid JSON source")?;
    for part in selector[1..].split('/') {
        let token = decode_pointer_token(part)?;
        raw = match raw.get().as_bytes().first() {
            Some(b'{') => serde_json::from_str::<BTreeMap<String, &RawValue>>(raw.get())?
                .remove(&token)
                .with_context(|| format!("unknown JSON key: {token}"))?,
            Some(b'[') => {
                ensure!(
                    token == "0"
                        || token
                            .as_bytes()
                            .first()
                            .is_some_and(|byte| (b'1'..=b'9').contains(byte)),
                    "invalid JSON array index"
                );
                let index: usize = token.parse().context("invalid JSON array index")?;
                *serde_json::from_str::<Vec<&RawValue>>(raw.get())?
                    .get(index)
                    .context("JSON array index out of range")?
            }
            _ => bail!("JSON pointer traverses a scalar"),
        };
    }

    let offset = raw.get().as_ptr() as usize - document.as_ptr() as usize;
    let first = document.as_bytes()[..offset]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        + 1;
    let last = first + raw.get().bytes().filter(|&byte| byte == b'\n').count();
    Ok((raw, first, last))
}

fn decode_pointer_token(part: &str) -> Result<String> {
    let mut token = String::with_capacity(part.len());
    let mut chars = part.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.next() {
                Some('0') => token.push('~'),
                Some('1') => token.push('/'),
                _ => bail!("invalid JSON pointer escape"),
            }
        } else {
            token.push(ch);
        }
    }
    Ok(token)
}

fn citation(alias: &str, first: usize, last: usize) -> String {
    if first == last {
        format!("{alias}:{first}")
    } else {
        format!("{alias}:{first}-{last}")
    }
}

fn indexed_ref(reference: &str, index: usize) -> Result<String> {
    let (alias, pointer) = reference
        .split_once('#')
        .context("invalid comparison field reference")?;
    ensure!(
        pointer.starts_with('/'),
        "invalid comparison field: {reference}"
    );
    Ok(format!("{alias}#{pointer}/{index}"))
}

fn number_pair(value: &ExactValue) -> Result<[ExactNumber; 2]> {
    let ExactValue::Array(items) = value else {
        bail!("expected a pair of numeric values")
    };
    ensure!(items.len() == 2, "expected a pair of numeric values");
    let first = items[0]
        .number()
        .context("pair value must be a finite number")?
        .clone();
    let second = items[1]
        .number()
        .context("pair value must be a finite number")?
        .clone();
    Ok([first, second])
}

enum ExactValue {
    Number(ExactNumber),
    String(String),
    Bool(bool),
    Null,
    Array(Vec<ExactValue>),
    Object(BTreeMap<String, ExactValue>),
}

impl ExactValue {
    fn from_raw(raw: &RawValue) -> Result<Self> {
        match raw.get().as_bytes().first() {
            Some(b'"') => Ok(Self::String(serde_json::from_str(raw.get())?)),
            Some(b't' | b'f') => Ok(Self::Bool(serde_json::from_str(raw.get())?)),
            Some(b'n') => Ok(Self::Null),
            Some(b'[') => {
                let values = serde_json::from_str::<Vec<&RawValue>>(raw.get())?;
                Ok(Self::Array(
                    values
                        .into_iter()
                        .map(Self::from_raw)
                        .collect::<Result<Vec<_>>>()?,
                ))
            }
            Some(b'{') => {
                let values = serde_json::from_str::<BTreeMap<String, &RawValue>>(raw.get())?;
                Ok(Self::Object(
                    values
                        .into_iter()
                        .map(|(key, value)| Ok((key, Self::from_raw(value)?)))
                        .collect::<Result<BTreeMap<_, _>>>()?,
                ))
            }
            Some(b'-' | b'0'..=b'9') => Ok(Self::Number(ExactNumber::parse(raw.get())?)),
            _ => bail!("invalid JSON value in comparison source"),
        }
    }

    fn number(&self) -> Option<&ExactNumber> {
        match self {
            Self::Number(number) => Some(number),
            _ => None,
        }
    }

    fn as_string(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn same_value(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Number(left), Self::Number(right)) => left.cmp_number(right) == Ordering::Equal,
            (Self::String(left), Self::String(right)) => left == right,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Null, Self::Null) => true,
            (Self::Array(left), Self::Array(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| left.same_value(right))
            }
            (Self::Object(left), Self::Object(right)) => {
                left.len() == right.len()
                    && left.iter().all(|(key, value)| {
                        right.get(key).is_some_and(|other| value.same_value(other))
                    })
            }
            _ => false,
        }
    }

    fn bound_value(&self) -> Result<Value> {
        match self {
            Self::Number(number) => Ok(Value::String(number.python_string()?)),
            Self::String(value) => Ok(Value::String(value.clone())),
            Self::Bool(value) => Ok(Value::Bool(*value)),
            _ => bail!("comparison detail must be a scalar"),
        }
    }
}

#[derive(Clone)]
struct ExactNumber {
    digits: String,
    exponent: i64,
    adjusted: i64,
    negative: bool,
    decimal: bool,
}

impl ExactNumber {
    fn parse(raw: &str) -> Result<Self> {
        let (negative, unsigned) = raw
            .strip_prefix('-')
            .map_or((false, raw), |value| (true, value));
        let exponent_index = unsigned.find(|character| character == 'e' || character == 'E');
        let (mantissa, explicit_exponent) = match exponent_index {
            Some(index) => (
                &unsigned[..index],
                unsigned[index + 1..]
                    .parse::<i64>()
                    .context("JSON number exponent is out of range")?,
            ),
            None => (unsigned, 0),
        };
        let (whole, fraction) = mantissa
            .split_once('.')
            .map_or((mantissa, ""), |(whole, fraction)| (whole, fraction));
        ensure!(
            !whole.is_empty()
                && whole.bytes().all(|byte| byte.is_ascii_digit())
                && fraction.bytes().all(|byte| byte.is_ascii_digit()),
            "invalid JSON number"
        );
        let mut digits = String::with_capacity(whole.len() + fraction.len());
        digits.push_str(whole);
        digits.push_str(fraction);
        let significant = digits.trim_start_matches('0');
        if significant.is_empty() {
            digits.clear();
            digits.push('0');
        } else {
            digits = significant.to_owned();
        }

        let fraction_len = i64::try_from(fraction.len()).context("JSON number is too large")?;
        let exponent = explicit_exponent
            .checked_sub(fraction_len)
            .context("JSON number exponent is out of range")?;
        let digit_len = i64::try_from(digits.len()).context("JSON number is too large")?;
        let adjusted = exponent
            .checked_add(digit_len - 1)
            .context("JSON number exponent is out of range")?;
        Ok(Self {
            digits,
            exponent,
            adjusted,
            negative,
            decimal: mantissa.contains('.') || exponent_index.is_some(),
        })
    }

    fn is_zero(&self) -> bool {
        self.digits == "0"
    }

    fn cmp_number(&self, other: &Self) -> Ordering {
        match (self.is_zero(), other.is_zero()) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if other.negative {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            (false, true) => {
                return if self.negative {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            (false, false) => {}
        }
        if self.negative != other.negative {
            return if self.negative {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }

        let magnitude = self.cmp_magnitude(other);
        if self.negative {
            magnitude.reverse()
        } else {
            magnitude
        }
    }

    fn cmp_magnitude(&self, other: &Self) -> Ordering {
        match self.adjusted.cmp(&other.adjusted) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
        let left = self.digits.as_bytes();
        let right = other.digits.as_bytes();
        for index in 0..left.len().max(right.len()) {
            let left_digit = left.get(index).copied().unwrap_or(b'0');
            let right_digit = right.get(index).copied().unwrap_or(b'0');
            match left_digit.cmp(&right_digit) {
                Ordering::Equal => {}
                ordering => return ordering,
            }
        }
        Ordering::Equal
    }

    fn python_string(&self) -> Result<String> {
        if !self.decimal {
            return Ok(if self.is_zero() {
                "0".to_owned()
            } else if self.negative {
                format!("-{}", self.digits)
            } else {
                self.digits.clone()
            });
        }

        let sign = if self.negative { "-" } else { "" };
        if self.is_zero() {
            if (-6..=0).contains(&self.exponent) {
                let zeros = usize::try_from(self.exponent.unsigned_abs())?;
                return Ok(if zeros == 0 {
                    format!("{sign}0")
                } else {
                    format!("{sign}0.{}", "0".repeat(zeros))
                });
            }
            let exponent = if self.exponent >= 0 {
                format!("E+{}", self.exponent)
            } else {
                format!("E{}", self.exponent)
            };
            return Ok(format!("{sign}0{exponent}"));
        }
        if self.exponent <= 0 && self.adjusted >= -6 {
            let point = i64::try_from(self.digits.len())?
                .checked_add(self.exponent)
                .context("JSON number scale is out of range")?;
            if point > 0 {
                let point = usize::try_from(point)?;
                if point == self.digits.len() {
                    return Ok(format!("{sign}{}", self.digits));
                }
                return Ok(format!(
                    "{sign}{}.{}",
                    &self.digits[..point],
                    &self.digits[point..]
                ));
            }
            let zero_count = usize::try_from(point.unsigned_abs())?;
            return Ok(format!("{sign}0.{}{}", "0".repeat(zero_count), self.digits));
        }

        let mantissa = if self.digits.len() == 1 {
            self.digits.clone()
        } else {
            format!("{}.{}", &self.digits[..1], &self.digits[1..])
        };
        let exponent = if self.adjusted >= 0 {
            format!("E+{}", self.adjusted)
        } else {
            format!("E{}", self.adjusted)
        };
        Ok(format!("{sign}{mantissa}{exponent}"))
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn read_source(root: &Path, locator: &str, remaining: usize) -> Result<Vec<u8>> {
    let (filename, member) = locator
        .split_once('!')
        .map_or((locator, None), |(filename, member)| {
            (filename, Some(member))
        });
    let relative = Path::new(filename);
    ensure!(
        !filename.is_empty()
            && !relative.is_absolute()
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir)),
        "use a comparison source path relative to the source root"
    );
    let path = root
        .join(relative)
        .canonicalize()
        .with_context(|| format!("comparison source unavailable: {filename}"))?;
    ensure!(
        path.starts_with(root) && path.is_file(),
        "comparison source escapes the root or is not a file"
    );
    let mut stream = BufReader::new(File::open(path)?);
    let Some(member) = member else {
        return read_limited(stream, remaining);
    };
    ensure!(!member.is_empty(), "comparison archive member is empty");

    let compressed = stream.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read> = if compressed {
        Box::new(GzDecoder::new(stream))
    } else {
        Box::new(stream)
    };
    let mut archive = tar::Archive::new(reader);
    let mut found = None;
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.path()?.as_ref() == Path::new(member) {
            ensure!(
                entry.header().entry_type().is_file(),
                "comparison archive member is not a regular file"
            );
            found = Some(read_limited(entry, remaining)?);
        }
    }
    found.with_context(|| format!("comparison archive member missing: {member}"))
}

fn read_limited(reader: impl Read, remaining: usize) -> Result<Vec<u8>> {
    let limit = u64::try_from(remaining).context("comparison source limit is too large")?;
    let mut bytes = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= remaining,
        "comparison sources exceed 32 MiB in total"
    );
    Ok(bytes)
}
