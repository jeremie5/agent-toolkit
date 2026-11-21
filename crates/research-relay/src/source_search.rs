use crate::comparison::merge_line_ranges;
use crate::source::{ProofLinks, citation_link};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::ops::RangeInclusive;
use std::path::Path;

pub(crate) struct Query<'a> {
    pub(crate) terms: &'a [String],
    pub(crate) radius: usize,
    pub(crate) limit: usize,
    pub(crate) witness: Option<&'a mut crate::comparison::WitnessSnapshot>,
}

pub(crate) fn render(
    root: &Path,
    files: &Value,
    snapshots: &BTreeMap<String, Vec<u8>>,
    pins: &BTreeMap<String, Vec<RangeInclusive<usize>>>,
    selected: BTreeMap<&str, Vec<(usize, usize)>>,
    query: Query<'_>,
    context: bool,
    max_bytes: usize,
) -> Result<String> {
    const OMITTED: &str = "\nMore matches omitted.\n";
    const EMPTY: &str = "\nNo matching excerpts shown.\n";
    const REUSED_SUFFIX: &str = " identical source lines already shown.\n";
    const REUSED_CITATIONS: &str = "\nPreviously shown source citations\n";

    let needles: Vec<_> = query
        .terms
        .iter()
        .map(|term| term.to_ascii_lowercase())
        .collect();
    let radius = query.radius;
    let limit = query.limit;
    let has_witness = query.witness.is_some();
    let mut witness = query.witness;
    let mut counts = vec![0; needles.len()];
    let mut omitted = false;
    let mut displayed = false;
    let mut identical_lines = 0usize;
    let mut repeated_links = ProofLinks::new(true);
    let mut repeated_links_bytes = 0;
    let mut output = format!("Source root {}\n", root.display());
    if context {
        output.push_str("| verified  ~ neighboring original context\n");
    }
    let repeated_reserve = if has_witness {
        1 + usize::MAX.to_string().len() + REUSED_SUFFIX.len() + REUSED_CITATIONS.len()
    } else {
        0
    };
    let cap = max_bytes.saturating_sub(OMITTED.len() + EMPTY.len() + repeated_reserve);
    ensure!(output.len() < cap, "source search exceeds --max-bytes");

    for (alias, bytes) in snapshots {
        let requested = selected.get(alias.as_str());
        if !selected.is_empty() && requested.is_none() {
            continue;
        }
        let path = files[alias].as_str().context("missing source path")?;
        let text = std::str::from_utf8(bytes).context("source is not UTF-8")?;
        let last_line = text.lines().count();
        let bounds = match requested {
            Some(ranges) => {
                ensure!(
                    ranges.iter().all(|&(_, last)| last <= last_line),
                    "{alias}: search range exceeds end of source"
                );
                merge_line_ranges(ranges.clone())
            }
            None if last_line > 0 => vec![(1, last_line)],
            None => continue,
        };
        // A comparison source with no pin-range entry has a verified whole-file digest.
        let verified = pins.get(alias).map(|pins| {
            merge_line_ranges(
                pins.iter()
                    .map(|range| (*range.start(), *range.end()))
                    .collect(),
            )
        });
        let bounds = match &verified {
            Some(verified) if !context => {
                let mut clipped = Vec::new();
                for (first, last) in bounds {
                    for &(pin_first, pin_last) in verified {
                        let low = first.max(pin_first);
                        let high = last.min(pin_last);
                        if low <= high {
                            clipped.push((low, high));
                        }
                    }
                }
                clipped
            }
            _ => bounds,
        };
        let mut excerpts = Vec::new();
        let mut scopes = bounds.into_iter().peekable();
        for (i, line) in text.lines().enumerate() {
            let number = i + 1;
            while scopes.peek().is_some_and(|&(_, last)| last < number) {
                scopes.next();
            }
            let Some(&(first, last)) = scopes.peek() else {
                break;
            };
            if number < first {
                continue;
            }
            let line = line.to_ascii_lowercase();
            let mut matched = false;
            for (needle, count) in needles.iter().zip(&mut counts) {
                if line.contains(needle) {
                    if *count < limit {
                        *count += 1;
                        matched = true;
                    } else {
                        omitted = true;
                    }
                }
            }
            if matched {
                excerpts.push((
                    first.max(number.saturating_sub(radius)),
                    last.min(number.saturating_add(radius)),
                ));
            }
        }

        // Render a whole cited block or omit it, so its label always covers the shown rows.
        let mut lines = text.lines();
        let mut previous = 0;
        for (first, last) in merge_line_ranges(excerpts) {
            let label = if first == last {
                format!("{path}:{first}")
            } else {
                format!("{path}:{first}-{last}")
            };
            let mut excerpt = format!("\n{}\n", citation_link(root, path, &label, first));
            let remaining = cap.saturating_sub(output.len() + repeated_links_bytes);
            let mut fits = excerpt.len() < remaining;
            let mut repeated_in_block = 0usize;
            let mut to_remember = Vec::new();
            let rows = lines
                .by_ref()
                .skip(first - 1 - previous)
                .take(last - first + 1);
            for (number, line) in (first..=last).zip(rows) {
                let checked = verified.as_ref().is_none_or(|ranges| {
                    let index = ranges.partition_point(|&(_, last)| last < number);
                    ranges.get(index).is_some_and(|&(first, _)| first <= number)
                });
                if witness
                    .as_deref()
                    .is_some_and(|snapshot| snapshot.line_was_shown(path, number, line, checked))
                {
                    repeated_in_block = repeated_in_block.saturating_add(1);
                    continue;
                }
                fits &= excerpt.len() + line.len() + 27 < remaining;
                if !fits {
                    continue;
                }
                let marker = if checked { '|' } else { '~' };
                writeln!(excerpt, "{number} {marker} {line}")?;
                if has_witness {
                    to_remember.push((number, line, checked));
                }
            }
            previous = last;
            if fits {
                displayed = true;
                // Reserve enough room to retain every wholly cached span as a link.
                let grouped_budget = excerpt.len() + alias.len() + 8;
                if repeated_in_block == last - first + 1 && grouped_budget < remaining {
                    repeated_links.literal_span(root, alias, path, first, last);
                    repeated_links_bytes += grouped_budget;
                } else {
                    output.push_str(&excerpt);
                }
                identical_lines = identical_lines.saturating_add(repeated_in_block);
                if let Some(snapshot) = witness.as_deref_mut() {
                    for (number, line, checked) in to_remember {
                        snapshot.seen_or_remember_line(path, number, line, checked);
                    }
                }
            } else {
                omitted = true;
            }
        }
    }

    if !displayed {
        output.push_str(EMPTY);
    }
    if repeated_links_bytes > 0 {
        output.push_str(REUSED_CITATIONS);
        output.push_str(&repeated_links.literal_links(root));
    }
    if identical_lines > 0 {
        write!(output, "\n{identical_lines}{REUSED_SUFFIX}")?;
    }
    if omitted {
        output.push_str(OMITTED);
    }
    Ok(output)
}
