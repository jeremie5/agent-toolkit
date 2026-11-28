use crate::{ENTRY, Entry, Listing, connect, lineage, lookup, matching_entries, source, tags};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

const MAX_BYTES: usize = 10 * 1024;
const MAX_FINDINGS: usize = 10;
const MAX_PIN_BYTES: usize = 1_200;
const MAX_PINS: usize = 8;
const RETAINED_BYTES: usize = 2_120;
const RESUME_SOURCE_BYTES: usize = 5_000;
const RESUME_PIN_BYTES: usize = 2_500;

/// Recover the latest saved decision and contiguous, verified edit context.
pub fn resume_decision(path: &Path, root: &Path) -> Result<Option<String>> {
    resume(path, root, false)
}

pub(crate) fn resume(path: &Path, root: &Path, apply: bool) -> Result<Option<String>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = connect(path, false)?;
    let Some(decision) = lineage::latest_decision(&db, root)? else {
        return Ok(None);
    };

    let mut output = String::new();
    if let Some(path) = decision["draft_patch"]["path"].as_str() {
        if decision["draft_patch"]["state"] == "verified"
            && decision["evidence"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|source| source["state"] == "verified")
        {
            let sha256 = decision["draft_patch"]["sha256"]
                .as_str()
                .context("saved draft has no digest")?;
            if apply {
                let bytes = crate::draft::read(root, path)?;
                ensure!(
                    source::digest(&bytes) == sha256,
                    "draft changed during verification"
                );
                crate::draft::check(root, &bytes, true)?;
            }
            render_decision_summary(&mut output, &decision, "Saved verification")?;
            let state = if apply {
                "Applied verified draft patch"
            } else {
                "Verified unapplied draft patch"
            };
            writeln!(output, "{state} | {path}")?;
            writeln!(output, "SHA-256 | {sha256}")?;
            if !apply {
                output.push_str("Check the patch with git apply --check. If it applies, apply it with git apply and use the saved verification before reconstructing a check. Inspect source for any gap in the draft or verification.\n");
            }
            return Ok(Some(output));
        }
        writeln!(
            output,
            "Draft patch or its cited source changed or is unavailable | {path}"
        )?;
    }
    ensure!(
        !apply,
        "no verified draft to apply; run research resume to inspect the saved evidence"
    );
    render_decision(&mut output, &db, &decision)?;
    let mut originals = String::from("\nVerified source ranges for the handoff\n");
    let header = originals.len();
    let mut shown = BTreeSet::new();
    let mut omitted = false;
    let source_budget = RESUME_SOURCE_BYTES.min(MAX_BYTES.saturating_sub(output.len() + 245));
    for row in decision["evidence"].as_array().into_iter().flatten() {
        let Some(reference) = row["ref"].as_str() else {
            continue;
        };
        if row["state"] != "verified" || !shown.insert(reference) {
            continue;
        }
        let original = row["original"]["text"].as_str();
        let line_pin = reference
            .rsplit_once('#')
            .is_some_and(|(_, range)| range.starts_with('L'));
        let Some(code) = original.filter(|code| line_pin && code.len() <= RESUME_PIN_BYTES) else {
            omitted = true;
            continue;
        };
        let ticks = code.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(3.max(ticks + 1));
        let newline = if code.ends_with('\n') { "" } else { "\n" };
        let block = format!("{reference}\n{fence}\n{code}{newline}{fence}\n");
        if originals.len() + block.len() <= source_budget {
            originals.push_str(&block);
        } else {
            omitted = true;
        }
    }
    if originals.len() > header {
        output.push_str(&originals);
        output.push_str("Use the verified ranges for edits they cover. Inspect missing context where the edit or test needs it.\n");
    }
    if omitted {
        output.push_str(
            "Some cited ranges are outside the source excerpt budget or use a non-line selector.\n",
        );
    }
    ensure!(output.len() <= MAX_BYTES, "resume response is too large");
    Ok(Some(output))
}

/// Open bounded original evidence using the project's existing finding index and decisions.
pub fn discover(path: &Path, root: &Path, question: &str, ids: &[String]) -> Result<String> {
    if !path.try_exists()? {
        return Ok(
            "No indexed evidence in this project. Inspect the original project files.".into(),
        );
    }
    let db = connect(path, false)?;
    let mut response = String::new();
    let mut saved = String::new();
    let decision = if ids.is_empty() {
        lineage::latest_decision(&db, root)?
    } else {
        None
    };
    if let Some(decision) = &decision {
        render_decision(&mut saved, &db, decision)?;
    } else if ids.is_empty() {
        render_heads(&mut response, &db)?;
    }
    let (mut entries, more) = related(&db, question, ids)?;
    if let Some(decision) = &decision {
        let cited: BTreeSet<_> = decision["evidence"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["ref"].as_str()?.rsplit_once('#').map(|(file, _)| file))
            .collect();
        let mut ranked = entries
            .into_iter()
            .map(|entry| {
                let body = entry.body()?;
                let overlaps = body.refs.iter().any(|pin| {
                    pin.locator
                        .rsplit_once('#')
                        .is_some_and(|(file, _)| cited.contains(file))
                });
                Ok((!overlaps, entry))
            })
            .collect::<Result<Vec<_>>>()?;
        ranked.sort_by_key(|(unrelated, _)| *unrelated);
        entries = ranked.into_iter().map(|(_, entry)| entry).collect();
    }
    if entries.is_empty() {
        response.push_str("\nNo indexed findings matched. Inspect the original project files.");
        if let Some(decision) = &decision {
            append_originals(&mut response, decision, &BTreeMap::new(), saved.len());
        }
        response.push_str(&saved);
        return Ok(response);
    }
    let mut sources = BTreeMap::new();
    let mut shown = BTreeSet::new();
    let mut covered: source::LineRanges = BTreeMap::new();
    let mut excerpts = String::new();
    let mut last_file = None;
    let mut omitted = more;
    for entry in entries {
        let label = one_line(&entry.result);
        let mut section = format!("\n{} | {}\n", entry.id, clip(&label, 180));
        let pins = entry.body()?.refs;
        let mut displayed = Vec::new();
        for pin in pins.iter().take(MAX_PINS) {
            let Some((file, selector)) = pin.locator.rsplit_once('#') else {
                omitted = true;
                continue;
            };
            let next = sources.len() + 1;
            let alias = *sources.entry(file.to_owned()).or_insert(next);
            if !shown.insert((pin.locator.clone(), pin.sha256.clone())) {
                writeln!(section, "S{alias}#{selector} shown above")?;
                continue;
            }
            if !last_file
                .as_ref()
                .is_some_and(|(path, _): &(String, Vec<u8>)| path == file)
            {
                last_file.take();
                last_file = source::open(root, file)
                    .ok()
                    .map(|bytes| (file.to_owned(), bytes));
            }
            let original = last_file
                .as_ref()
                .and_then(|(_, bytes)| pin.verify_snapshot(bytes, selector).ok());
            let Some(original) = original else {
                writeln!(section, "S{alias}#{selector} stale or unavailable")?;
                continue;
            };
            let text = String::from_utf8_lossy(&original.bytes);
            if selector.starts_with('/') {
                writeln!(
                    section,
                    "S{alias}#{selector}, original lines {}–{}",
                    original.first, original.last
                )?;
            } else {
                writeln!(
                    section,
                    "S{alias} lines {}–{}",
                    original.first, original.last
                )?;
            }
            let start = section.len();
            let mut line_count = 0;
            for line in text.lines() {
                let original = line.trim();
                if section.len() - start + original.len() + 1 > MAX_PIN_BYTES {
                    section.push_str("... excerpt shortened. Open the original range.\n");
                    break;
                }
                writeln!(section, "{original}")?;
                line_count += 1;
            }
            if selector.starts_with('L') && line_count != 0 {
                displayed.push((
                    file.to_owned(),
                    original.first,
                    original.first + line_count - 1,
                ));
            }
        }
        omitted |= pins.len() > MAX_PINS;
        let map_bytes: usize = sources.keys().map(|path| path.len() + 12).sum();
        let reserved = if decision.is_some() {
            RETAINED_BYTES
        } else {
            0
        };
        if response.len()
            + saved.len()
            + excerpts.len()
            + section.len()
            + map_bytes
            + 220
            + reserved
            > MAX_BYTES
        {
            omitted = true;
            break;
        }
        excerpts.push_str(&section);
        for (file, first, last) in displayed {
            covered.entry(file).or_default().push((first, last));
        }
    }
    response.push_str("\nIndexed evidence. Cite original files and line numbers.\n");
    let mut files: Vec<_> = sources.into_iter().collect();
    files.sort_by_key(|(_, number)| *number);
    for (file, number) in files {
        if !excerpts.contains(&format!("S{number} ")) && !excerpts.contains(&format!("S{number}#"))
        {
            continue;
        }
        writeln!(response, "S{number} = {file}")?;
    }
    response.push_str(&excerpts);
    if omitted && decision.is_none() {
        response.push_str("\nMore evidence may be available. Search a narrower question or open exact finding IDs.");
    }
    if let Some(decision) = &decision {
        append_originals(&mut response, decision, &covered, saved.len());
    }
    response.push_str(&saved);
    ensure!(
        response.len() <= MAX_BYTES,
        "discovery response is too large"
    );
    Ok(response)
}

fn append_originals(
    out: &mut String,
    decision: &Value,
    covered: &source::LineRanges,
    reserved: usize,
) {
    let mut supplemental = String::from("\nAdditional checked originals for the saved decision\n");
    let header_len = supplemental.len();
    let limit = RETAINED_BYTES.min(MAX_BYTES.saturating_sub(out.len() + reserved));
    let mut seen = BTreeSet::new();
    for row in decision["evidence"].as_array().into_iter().flatten() {
        let Some(reference) = row["ref"].as_str() else {
            continue;
        };
        let Some((file, selector)) = reference.rsplit_once('#') else {
            continue;
        };
        let original = &row["original"];
        let (Some(text), Some(first)) = (original["text"].as_str(), original["first"].as_u64())
        else {
            continue;
        };
        if !selector.starts_with('L') {
            continue;
        }
        let spans = covered.get(file).map(Vec::as_slice).unwrap_or(&[]);
        let terms = search_terms(row["fact"].as_str().unwrap_or_default());
        let ranked = text.lines().enumerate().filter_map(|(at, line)| {
            let number = first as usize + at;
            let line = line.trim();
            if line.is_empty()
                || line.len() > 260
                || spans.iter().any(|&(a, b)| (a..=b).contains(&number))
                || seen.contains(&(file, number))
            {
                return None;
            }
            let normalized = line.to_ascii_lowercase().replace('_', " ");
            let matches = terms
                .iter()
                .filter(|term| normalized.contains(term.as_str()))
                .count();
            Some((matches, number, line))
        });
        let mut lines: Vec<_> = ranked.collect();
        lines.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        lines.truncate(4);
        lines.sort_by_key(|row| row.1);
        if lines.is_empty() {
            continue;
        }
        let mut span = format!("{file}\n");
        for &(_, number, line) in &lines {
            use std::fmt::Write;
            writeln!(span, "{number} | {line}").expect("writing to a string");
        }
        if supplemental.len() + span.len() <= limit {
            seen.extend(lines.into_iter().map(|(_, n, _)| (file, n)));
            supplemental.push_str(&span);
        }
    }
    if supplemental.len() > header_len {
        out.push_str(&supplemental);
    }
}

fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

fn clip(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn has_table(db: &Connection, table: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )?)
}

fn render_heads(out: &mut String, db: &Connection) -> Result<()> {
    if !has_table(db, "experiment_revision")? {
        return Ok(());
    }
    let mut query = db.prepare(
        "SELECT r.id,d.patch FROM experiment_revision r JOIN experiment_delta d ON r.delta_id=d.id
        WHERE NOT EXISTS(SELECT 1 FROM experiment_revision c WHERE c.parent=r.id)
        ORDER BY r.seq DESC LIMIT 3",
    )?;
    let heads = query
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !heads.is_empty() {
        out.push_str(
            "Exact experiment parents. A variant inherits settings from its selected parent.\n",
        );
    }
    for (id, patch) in heads {
        let patch: serde_json::Value = serde_json::from_str(&patch)?;
        let settings = patch.get("set").cloned().unwrap_or_else(|| json!({}));
        writeln!(out, "{id} changes {}", clip(&settings.to_string(), 700))?;
    }
    Ok(())
}

fn render_decision_summary(out: &mut String, decision: &Value, check_label: &str) -> Result<()> {
    for (key, label) in [
        ("summary", "Decision"),
        ("limits", "Limits"),
        ("next_check", check_label),
    ] {
        if let Some(text) = decision[key].as_str() {
            writeln!(out, "{label} | {}", one_line(text))?;
        }
    }
    Ok(())
}

fn render_decision(out: &mut String, db: &Connection, decision: &Value) -> Result<()> {
    out.push_str("\nRecent saved decision. Compare its scope and proposed check with the checked original evidence.\n");
    render_decision_summary(out, decision, "Proposed check (unmeasured)")?;
    for row in decision["evidence"].as_array().into_iter().flatten() {
        let reference = row["ref"].as_str().unwrap_or_default();
        if row["state"].as_str() == Some("verified") {
            writeln!(
                out,
                "{} | {reference}",
                one_line(row["fact"].as_str().unwrap_or_default())
            )?;
        } else {
            writeln!(out, "Stale or unavailable source | {reference}")?;
        }
    }
    let (variants, common_base) = lineage::decision_variants(db, decision)?;
    let base_id = common_base.as_ref().and_then(|base| base["id"].as_str());
    if let (Some(base), Some(id)) = (&common_base, base_id) {
        writeln!(
            out,
            "Shared parent {id} | inherited settings {}",
            clip(&base["setup"].to_string(), 700)
        )?;
    }
    for variant in variants {
        let id = variant["id"].as_str().unwrap_or_default();
        let parent = variant["parent"]
            .as_str()
            .map(|id| {
                if Some(id) == base_id {
                    "shared parent"
                } else {
                    id
                }
            })
            .unwrap_or("root");
        let status = if variant["recorded"] == true {
            "recorded result"
        } else {
            "unmeasured"
        };
        let change = json!({"set": variant["set"], "unset": variant["unset"]}).to_string();
        writeln!(
            out,
            "Revision {id} | {parent} | {status} | {}",
            clip(&change, 180)
        )?;
    }
    Ok(())
}

fn related(db: &Connection, question: &str, ids: &[String]) -> Result<(Vec<Entry>, bool)> {
    if !has_table(db, "entry")? {
        return Ok((Vec::new(), false));
    }
    if !ids.is_empty() {
        let found = ids.iter().map(|id| lookup(db, id)).collect::<Result<_>>()?;
        return Ok((found, false));
    }
    let terms = search_terms(question);
    let mut recent = db.prepare(&format!(
        "SELECT {ENTRY} FROM entry e
         WHERE e.kind!='routine' AND NOT EXISTS(SELECT 1 FROM entry c WHERE c.supersedes=e.id)
         ORDER BY e.seq DESC LIMIT 21"
    ))?;
    let newest = recent
        .query_map([], Entry::row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut candidates: BTreeMap<_, _> = newest
        .into_iter()
        .map(|entry| (entry.id.clone(), entry))
        .collect();
    for term in &terms {
        let filter = Listing {
            query: Some(term.clone()),
            count: 16,
            topic: None,
            family: None,
            history: false,
            before: None,
            after: None,
        };
        for entry in matching_entries(db, &filter, None)? {
            candidates.entry(entry.id.clone()).or_insert(entry);
        }
    }

    let small_index = candidates.len() <= MAX_FINDINGS;
    let mut scored = Vec::new();
    for entry in candidates.into_values() {
        let title = entry.result.to_ascii_lowercase();
        let id = entry.id.to_ascii_lowercase();
        let topics = tags(db, &entry.id)?
            .into_iter()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        let mut rank = 0;
        for term in &terms {
            rank += 5 * usize::from(title.contains(term))
                + 3 * usize::from(id.contains(term))
                + 2 * usize::from(topics.contains(term));
        }
        if rank > 0 || small_index {
            scored.push((rank, entry));
        }
    }
    scored.sort_by(|(a, first), (b, second)| b.cmp(a).then_with(|| second.seq.cmp(&first.seq)));
    let more = scored.len() > MAX_FINDINGS;
    Ok((
        scored
            .into_iter()
            .take(MAX_FINDINGS)
            .map(|(_, entry)| entry)
            .collect(),
        more,
    ))
}

fn search_terms(question: &str) -> Vec<String> {
    const COMMON: &[&str] = &[
        "about",
        "actually",
        "available",
        "before",
        "could",
        "decide",
        "decision",
        "evidence",
        "for",
        "from",
        "have",
        "into",
        "next",
        "please",
        "project",
        "should",
        "that",
        "the",
        "their",
        "this",
        "what",
        "which",
        "with",
        "would",
    ];
    let folded = question.to_ascii_lowercase();
    let mut seen = BTreeSet::new();
    folded
        .split(|character: char| !character.is_alphanumeric() && character != '-')
        .filter(|word| (3..=64).contains(&word.len()) && !COMMON.contains(word))
        .filter(|word| seen.insert(*word))
        .take(18)
        .map(str::to_owned)
        .collect()
}
