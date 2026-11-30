mod comparison;
mod discovery;
pub use discovery::{discover, resume_decision};
mod draft;
mod lineage;
pub mod mcp;
mod probe;
mod source;
mod source_search;
mod worktree_patch;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use source::Pin;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_EVIDENCE_BYTES: usize = 8192;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS entry (
    seq INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, family TEXT NOT NULL,
    base TEXT REFERENCES entry(id), supersedes TEXT REFERENCES entry(id),
    kind TEXT NOT NULL, result TEXT NOT NULL, body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS by_family ON entry(family,seq);
CREATE INDEX IF NOT EXISTS revisions ON entry(supersedes);
CREATE TABLE IF NOT EXISTS tag (
    topic TEXT NOT NULL, id TEXT NOT NULL REFERENCES entry(id), PRIMARY KEY(topic,id)
);
CREATE TABLE IF NOT EXISTS watch (
    reader TEXT NOT NULL, topic TEXT NOT NULL, PRIMARY KEY(reader,topic)
);
CREATE TABLE IF NOT EXISTS receipt (
    reader TEXT NOT NULL, id TEXT NOT NULL REFERENCES entry(id),
    decision TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, PRIMARY KEY(reader,id)
);";
const ENTRY: &str = "seq,id,family,base,supersedes,kind,result,body";

#[derive(Parser)]
#[command(
    name = "research-relay",
    version,
    about = "Store and retrieve verified research evidence"
)]
struct Cli {
    #[arg(long, global = true, env = "RESEARCH_RELAY_DB")]
    db: Option<PathBuf>,
    #[arg(long, global = true, env = "RESEARCH_RELAY_ROOT", default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Publish(Publish),
    Find(Listing),
    Show {
        id: String,
    },
    Brief(Brief),
    Read {
        id: String,
        numbers: Vec<usize>,
        #[arg(long, default_value_t = 16384)]
        max_bytes: usize,
    },
    Compare {
        #[arg(value_name = "FAMILY")]
        family_name: String,
        #[command(flatten)]
        filter: Listing,
        #[arg(long, num_args = 1..)]
        read: Vec<usize>,
    },
    Watch {
        reader: String,
        #[arg(required = true)]
        topics: Vec<String>,
    },
    Inbox {
        reader: String,
        #[command(flatten)]
        filter: Listing,
    },
    Ack {
        reader: String,
        id: String,
        #[arg(long)]
        decision: String,
    },
    Receipts {
        id: String,
    },
    Recover {
        profile: PathBuf,
        #[command(flatten)]
        brief: Brief,
    },
    /// Open the latest saved implementation handoff and verify its evidence.
    Resume {
        /// Apply the verified draft to the worktree after Git checks it.
        #[arg(long)]
        apply: bool,
    },
    /// Save a source draft decision from JSON on standard input.
    SaveDraft(SaveDraft),
    /// Run the same check on a pinned base and candidate.
    Probe(probe::Probe),
    Lineage {
        #[command(subcommand)]
        command: lineage::Command,
    },
}

#[derive(Args)]
struct SaveDraft {
    /// Link the decision to an existing experiment revision.
    #[arg(long)]
    base: Option<String>,
    /// Save an existing unapplied Git patch without JSON on standard input.
    #[arg(long, requires_all = ["summary", "check", "coverage"])]
    patch: Option<String>,
    #[arg(long, requires = "patch")]
    summary: Option<String>,
    /// Exact command to run after applying the draft.
    #[arg(long, requires = "patch")]
    check: Option<String>,
    /// Result and scope of the author's check.
    #[arg(long, requires = "patch")]
    coverage: Option<String>,
    /// Project-relative check script to pin in full.
    #[arg(long, requires = "patch")]
    check_file: Option<String>,
    /// Cite an original source span. Repeat as needed.
    #[arg(long = "ref", requires = "patch")]
    refs: Vec<String>,
}

impl SaveDraft {
    fn save(self, path: &Path, root: &Path) -> Result<()> {
        let (decision, expected) = if let Some(patch) = self.patch {
            let bytes = draft::read(root, &patch)?;
            draft::check(root, &bytes, false)?;
            let mut evidence: Vec<_> = self
                .refs
                .into_iter()
                .map(|reference| json!({"fact":"Source", "ref":reference}))
                .collect();
            if let Some(check_file) = self.check_file {
                ensure!(
                    !check_file.contains('#'),
                    "use a check file path without a selector"
                );
                evidence.push(
                    json!({"fact":"Saved verification file", "ref":format!("{check_file}#file")}),
                );
            }
            (
                json!({"summary":self.summary,"limits":self.coverage,"next_check":self.check,
                   "draft_patch":patch,"evidence":evidence}),
                Some(source::digest(&bytes)),
            )
        } else {
            const MAX_BYTES: u64 = 32 * 1024;
            let mut input = Vec::new();
            std::io::stdin()
                .take(MAX_BYTES + 1)
                .read_to_end(&mut input)?;
            ensure!(
                input.len() as u64 <= MAX_BYTES,
                "draft decision JSON exceeds 32 KiB"
            );
            (
                serde_json::from_slice(&input).context("read draft decision JSON")?,
                None,
            )
        };
        let arguments = json!({"base":self.base,"variants":[],"decision":decision});
        println!("{}", mcp::save(path, root, &arguments, expected)?);
        Ok(())
    }
}

#[derive(Args)]
struct Publish {
    id: String,
    #[arg(long)]
    family: Option<String>,
    #[arg(long)]
    base: Option<String>,
    #[arg(long)]
    supersedes: Option<String>,
    #[arg(long, default_value = "finding", value_parser = ["finding", "routine", "correction", "replication"])]
    kind: String,
    #[arg(long)]
    result: String,
    #[arg(long)]
    topic: Vec<String>,
    #[arg(long)]
    set: Vec<String>,
    #[arg(long)]
    limit: Option<String>,
    #[arg(long)]
    reopen: Option<String>,
    #[arg(long = "ref", required = true)]
    refs: Vec<String>,
    #[arg(long)]
    control: Vec<String>,
    #[arg(long)]
    scope_ref: Vec<String>,
    #[arg(long)]
    decision_ref: Vec<String>,
}

#[derive(Args)]
struct Listing {
    #[arg(long)]
    topic: Option<String>,
    #[arg(long)]
    family: Option<String>,
    #[arg(long)]
    query: Option<String>,
    #[arg(long)]
    history: bool,
    #[arg(long, conflicts_with = "before")]
    after: Option<i64>,
    #[arg(long)]
    before: Option<i64>,
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
    count: u32,
}

#[derive(Args, Default)]
struct Brief {
    #[arg(required_unless_present = "topic", conflicts_with = "topic")]
    id: Option<String>,
    #[arg(long)]
    topic: Option<String>,
    #[arg(long, visible_alias = "evidence")]
    text: bool,
    #[arg(long)]
    source_lines: bool,
    #[arg(long)]
    full: bool,
    #[arg(long)]
    verify: bool,
    #[arg(long = "pin")]
    numbers: Vec<usize>,
    #[arg(long)]
    comparison: bool,
    #[arg(long, requires = "comparison")]
    structured: bool,
    /// Show verified model claims and the sourced measured selection criterion.
    #[arg(long, requires = "comparison", conflicts_with_all = ["structured", "primary_lines"])]
    claims: bool,
    #[arg(long, requires = "comparison", conflicts_with = "structured")]
    primary_lines: bool,
    /// Show literal verified comparison evidence with its case and bracket labels.
    #[arg(long, requires = "comparison", conflicts_with_all = ["claims", "primary_lines", "structured", "source_lines", "original"])]
    witness: bool,
    /// Group verified facts or excerpts with their exact original citations.
    #[arg(long, conflicts_with_all = ["claims", "primary_lines", "structured", "source_lines", "original", "witness"])]
    proof: bool,
    /// List comparison source paths once and retain exact line ranges.
    #[arg(long, requires = "proof")]
    compact: bool,
    /// Show contiguous original excerpts next to their claim and citation.
    #[arg(long, requires = "proof")]
    literal: bool,
    /// Reopen cited lines, source ranges, or setup, cases, decision and scope groups.
    #[arg(long, value_delimiter = ',', num_args = 0.., default_missing_value = "cited")]
    original: Vec<String>,
    /// Include requested neighboring lines with a separate verification marker.
    #[arg(long, requires = "original")]
    context: bool,
    #[arg(long, default_value_t = DEFAULT_EVIDENCE_BYTES)]
    max_bytes: usize,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
struct Body {
    #[serde(rename = "set")]
    settings: BTreeMap<String, String>,
    limit: Option<String>,
    reopen: Option<String>,
    refs: Vec<Pin>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    seq: i64,
    id: String,
    family: String,
    base: Option<String>,
    supersedes: Option<String>,
    kind: String,
    result: String,
    body: String,
}

impl Entry {
    fn row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get(0)?,
            id: row.get(1)?,
            family: row.get(2)?,
            base: row.get(3)?,
            supersedes: row.get(4)?,
            kind: row.get(5)?,
            result: row.get(6)?,
            body: row.get(7)?,
        })
    }
    fn body(&self) -> Result<Body> {
        Ok(serde_json::from_str(&self.body)?)
    }
    fn parent(&self) -> Option<&str> {
        self.base.as_deref().or(self.supersedes.as_deref())
    }
}

fn lookup(db: &Connection, id: &str) -> Result<Entry> {
    db.query_row(
        &format!("SELECT {ENTRY} FROM entry WHERE id=?1"),
        [id],
        Entry::row,
    )
    .optional()?
    .with_context(|| format!("unknown entry {id}"))
}

fn tags(db: &Connection, id: &str) -> Result<BTreeSet<String>> {
    Ok(db
        .prepare("SELECT topic FROM tag WHERE id=? ORDER BY topic")?
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn settings(db: &Connection, entry: &Entry) -> Result<BTreeMap<String, String>> {
    let mut current = entry.clone();
    let mut chain = Vec::new();
    let mut visited = BTreeSet::new();
    loop {
        ensure!(
            visited.insert(current.id.clone()),
            "cycle in research ancestry"
        );
        chain.push(current.body()?.settings);
        let Some(parent) = current.parent() else {
            break;
        };
        current = lookup(db, parent)?;
    }
    Ok(chain.into_iter().rev().flatten().collect())
}

fn publish(db: &mut Connection, root: &Path, input: Publish) -> Result<()> {
    let mut refs = Vec::new();
    for (paths, role) in [
        (input.refs, None),
        (input.control, Some("control")),
        (input.scope_ref, Some("scope")),
        (input.decision_ref, Some("decision")),
    ] {
        for path in paths {
            refs.push(Pin::new(root, path, role)?);
        }
    }
    let mut settings = BTreeMap::new();
    for item in input.set {
        let (key, value) = item.split_once('=').context("settings require key=value")?;
        ensure!(
            !key.is_empty()
                && !value.is_empty()
                && settings.insert(key.to_owned(), value.to_owned()).is_none(),
            "invalid or repeated setting: {key}"
        );
    }
    let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let base = input
        .base
        .as_deref()
        .map(|id| lookup(&txn, id))
        .transpose()?;
    let prior = input
        .supersedes
        .as_deref()
        .map(|id| lookup(&txn, id))
        .transpose()?;
    let family = input
        .family
        .as_deref()
        .or_else(|| base.as_ref().map(|e| e.family.as_str()))
        .or_else(|| prior.as_ref().map(|e| e.family.as_str()))
        .context("a new family requires --family")?;
    let mut topics: BTreeSet<_> = input.topic.into_iter().collect();
    for related in [base.as_ref(), prior.as_ref()].into_iter().flatten() {
        ensure!(
            related.family == family,
            "related entries must share a family"
        );
        topics.extend(tags(&txn, &related.id)?);
    }
    ensure!(
        input.kind != "correction" || prior.is_some(),
        "a correction requires --supersedes"
    );
    ensure!(
        input.kind != "routine" || prior.is_none(),
        "a routine cannot supersede a finding"
    );
    ensure!(
        !input.id.trim().is_empty()
            && !family.trim().is_empty()
            && !input.result.trim().is_empty()
            && topics.iter().all(|t| !t.trim().is_empty()),
        "entry ID, family, result and topics must have content"
    );
    let body = Body {
        settings,
        limit: input.limit,
        reopen: input.reopen,
        refs,
    };
    let existing = txn
        .query_row(
            &format!("SELECT {ENTRY} FROM entry WHERE id=?1"),
            [&input.id],
            Entry::row,
        )
        .optional()?;
    if let Some(old) = existing {
        ensure!(
            old.family == family
                && old.base == input.base
                && old.supersedes == input.supersedes
                && old.kind == input.kind
                && old.result == input.result
                && old.body()? == body
                && tags(&txn, &input.id)? == topics,
            "{} already has different content or evidence",
            input.id
        );
    } else {
        txn.execute("INSERT INTO entry(id,family,base,supersedes,kind,result,body) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![input.id, family, input.base, input.supersedes, input.kind, input.result, serde_json::to_string(&body)?])?;
        for topic in topics {
            txn.execute(
                "INSERT INTO tag(topic,id) VALUES(?1,?2)",
                params![topic, input.id],
            )?;
        }
    }
    txn.commit()?;
    println!("{}", input.id);
    Ok(())
}

fn list(
    db: &Connection,
    root: &Path,
    filter: Listing,
    reader: Option<&str>,
    compare: bool,
    read: &[usize],
) -> Result<()> {
    if let Some(reader) = reader {
        ensure!(
            db.query_row(
                "SELECT 1 FROM watch WHERE reader=?1 LIMIT 1",
                [reader],
                |_| Ok(())
            )
            .optional()?
            .is_some(),
            "reader has no subscribed topics; use watch first"
        );
    }
    let descending = filter.after.is_none();
    let mut entries = matching_entries(db, &filter, reader)?;
    let more = entries.len() > filter.count as usize;
    entries.truncate(filter.count as usize);
    let cursor = entries.last().map(|e| e.seq);
    if descending {
        entries.reverse();
    }
    let mut seen = BTreeSet::new();
    for entry in entries {
        println!(
            "{}\t{}\t{}\t{}\tseq={}",
            entry.id, entry.family, entry.kind, entry.result, entry.seq
        );
        if compare {
            let body = entry.body()?;
            if let Some(parent) = entry.parent() {
                println!("  inherits {parent}");
            }
            let config = if entry.parent().is_some_and(|parent| seen.contains(parent)) {
                body.settings
            } else {
                settings(db, &entry)?
            };
            if !config.is_empty() {
                println!("  settings: {}", serde_json::to_string(&config)?);
            }
            if let Some(limit) = body.limit {
                println!("  limit: {limit}");
            }
            if let Some(reopen) = body.reopen {
                println!("  reopen: {reopen}");
            }
            if !read.is_empty() {
                print_refs(root, &body.refs, read, 16384)?;
            }
            seen.insert(entry.id);
        }
    }
    if let Some(cursor) = cursor.filter(|_| more) {
        eprintln!(
            "More entries: {} {cursor}",
            if descending { "--before" } else { "--after" }
        );
    }
    Ok(())
}

fn matching_entries(db: &Connection, filter: &Listing, reader: Option<&str>) -> Result<Vec<Entry>> {
    let order = if filter.after.is_none() {
        "DESC"
    } else {
        "ASC"
    };
    let sql = format!("SELECT {ENTRY} FROM entry e WHERE
        (?1 IS NULL OR e.seq > ?1) AND (?2 IS NULL OR e.seq < ?2)
        AND (?3 IS NULL OR EXISTS(SELECT 1 FROM tag WHERE id=e.id AND topic=?3))
        AND (?4 IS NULL OR e.family=?4)
        AND (?5 IS NULL OR instr(lower(e.result),lower(?5)) OR instr(lower(e.family),lower(?5)) OR instr(lower(e.id),lower(?5))
          OR EXISTS(SELECT 1 FROM tag WHERE id=e.id AND instr(lower(topic),lower(?5))))
        AND (?6 OR (e.kind!='routine' AND NOT EXISTS(SELECT 1 FROM entry c WHERE c.supersedes=e.id)))
        AND (?7 IS NULL OR (EXISTS(SELECT 1 FROM tag t JOIN watch w USING(topic) WHERE t.id=e.id AND w.reader=?7)
          AND NOT EXISTS(SELECT 1 FROM receipt r WHERE r.id=e.id AND r.reader=?7)))
        ORDER BY e.seq {order} LIMIT ?8");
    Ok(db
        .prepare(&sql)?
        .query_map(
            params![
                filter.after,
                filter.before,
                filter.topic,
                filter.family,
                filter.query,
                filter.history,
                reader,
                filter.count + 1
            ],
            Entry::row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Find candidate evidence by indexed text. Use proof to verify the source.
pub fn search_findings(path: &Path, query: &str, count: u32) -> Result<Value> {
    ensure!(
        !query.trim().is_empty() && query.len() <= 256,
        "query must contain 1 to 256 bytes"
    );
    ensure!((1..=20).contains(&count), "count must be between 1 and 20");
    if !path.try_exists()? {
        return Ok(json!({"findings":[],"more":false}));
    }
    let db = connect(path, false)?;
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='entry')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(json!({"findings":[],"more":false}));
    }
    let filter = Listing {
        query: Some(query.trim().into()),
        count,
        topic: None,
        family: None,
        history: false,
        after: None,
        before: None,
    };
    let entries = matching_entries(&db, &filter, None)?;
    let more = entries.len() > count as usize;
    let findings = entries
        .into_iter()
        .take(count as usize)
        .map(|entry| {
            let topics = tags(&db, &entry.id)?;
            let summary: String = entry.result.chars().take(400).collect();
            Ok(json!({"id":entry.id,"family":entry.family,"topics":topics,"summary":summary}))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"findings":findings,"more":more}))
}

/// Read one bounded lineage head with its recent ancestor results.
pub fn recent_lineage(path: &Path, root: &Path) -> Result<Value> {
    if !path.try_exists()? {
        return Ok(json!({"heads":[]}));
    }
    let db = connect(path, false)?;
    let has_lineage = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='experiment_revision')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_lineage {
        return Ok(json!({"heads":[]}));
    }
    lineage::recovery_snapshot(&db, root)
}

fn describe(db: &Connection, entry: &Entry) -> Result<Value> {
    let body = entry.body()?;
    let newer = db
        .prepare("SELECT id FROM entry WHERE supersedes=?1 ORDER BY seq")?
        .query_map([&entry.id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result = json!({"id":entry.id,"family":entry.family,"kind":entry.kind,"result":entry.result,
        "topics":tags(db,&entry.id)?,"settings":settings(db,entry)?});
    for (key, value) in [
        ("base", entry.base.as_ref()),
        ("supersedes", entry.supersedes.as_ref()),
        ("limit", body.limit.as_ref()),
        ("reopen", body.reopen.as_ref()),
    ] {
        if let Some(value) = value {
            result[key] = json!(value);
        }
    }
    if !newer.is_empty() {
        result["superseded_by"] = json!(newer);
    }
    Ok(result)
}

fn print_refs(root: &Path, refs: &[Pin], numbers: &[usize], max_bytes: usize) -> Result<()> {
    let all: Vec<_> = (1..=refs.len()).collect();
    let selected = if numbers.is_empty() { &all } else { numbers };
    let mut text = String::new();
    for &number in selected {
        let pin = number
            .checked_sub(1)
            .and_then(|index| refs.get(index))
            .context("evidence index out of range")?;
        let excerpt = pin.verify(root)?;
        ensure!(
            excerpt.bytes.len() <= max_bytes,
            "verified excerpt exceeds --max-bytes"
        );
        text.push_str(&format!(
            "[{number}] {}\n{}\n",
            pin.locator,
            std::str::from_utf8(&excerpt.bytes)?.trim_end()
        ));
        ensure!(
            text.len() <= max_bytes,
            "verified excerpts exceed --max-bytes"
        );
    }
    print!("{text}");
    Ok(())
}

fn brief(
    db: &Connection,
    root: &Path,
    args: Brief,
    extra: &BTreeMap<String, Vec<Pin>>,
    profile_path: Option<&Path>,
    replay: comparison::Replay<'_>,
) -> Result<String> {
    ensure!(
        (1..=65536).contains(&args.max_bytes),
        "use --max-bytes from 1 to 65536"
    );
    let entry = if let Some(id) = args.id.as_deref() {
        lookup(db, id)?
    } else {
        let topic = args.topic.as_deref().context("provide an ID or topic")?;
        let mut rows = db
            .prepare(&format!(
                "SELECT {ENTRY} FROM entry e WHERE e.kind!='routine'
            AND EXISTS(SELECT 1 FROM tag WHERE topic=?1 AND id=e.id)
            AND NOT EXISTS(SELECT 1 FROM entry c WHERE c.supersedes=e.id) LIMIT 2"
            ))?
            .query_map([topic], Entry::row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            rows.len() == 1,
            "expected one current finding for {topic}, got {}",
            rows.len()
        );
        rows.pop().expect("one checked finding")
    };
    let mut refs = entry.body()?.refs;
    for pin in extra.get(&entry.id).into_iter().flatten() {
        if let Some(old) = refs.iter().find(|old| old.locator == pin.locator) {
            ensure!(old.sha256 == pin.sha256, "conflicting pin: {}", pin.locator);
        } else {
            refs.push(pin.clone());
        }
    }
    let find_source = matches!(&replay, comparison::Replay::Find(_));
    if args.comparison || args.proof || !args.original.is_empty() || find_source {
        ensure!(
            args.numbers.is_empty() && !args.verify,
            "comparison verifies its complete set of pins"
        );
        let explicit_ranges = args.original.iter().any(|citation| citation.contains(':'));
        let pinned_source = args.proof
            || find_source
            || explicit_ranges
            || (args.witness && matches!(&replay, comparison::Replay::Record(_)))
            || (!args.original.is_empty()
                && matches!(&replay, comparison::Replay::VerifiedDelta(..)));
        let definitions = if let Some(profile) = profile_path {
            let path = profile.with_extension("comparisons.json");
            match std::fs::read(&path) {
                Ok(bytes) => Some(serde_json::from_slice::<serde_json::Map<String, Value>>(
                    &bytes,
                )?),
                Err(error) if pinned_source && error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", path.display()));
                }
            }
        } else {
            ensure!(pinned_source, "--comparison requires a recovery profile");
            None
        };
        if let Some(spec) = definitions.as_ref().and_then(|items| items.get(&entry.id)) {
            let view = if !args.original.is_empty() || find_source {
                ensure!(args.original.len() <= 256, "select at most 256 citations");
                comparison::View::Original {
                    citations: &args.original,
                    max_bytes: args.max_bytes,
                    context: args.context,
                }
            } else if args.primary_lines {
                comparison::View::Primary
            } else if args.witness {
                comparison::View::Witness {
                    max_bytes: args.max_bytes,
                }
            } else if args.proof {
                comparison::View::Proof {
                    max_bytes: args.max_bytes,
                    compact: args.compact,
                    literal: args.literal,
                }
            } else if args.claims {
                comparison::View::Claims {
                    source_lines: args.source_lines,
                    max_bytes: args.max_bytes,
                }
            } else {
                comparison::View::Structured
            };
            let rendered = comparison::evaluate(root, &entry.id, spec, &refs, view, replay)?;
            ensure!(
                rendered.len() < args.max_bytes,
                "comparison exceeds --max-bytes"
            );
            return Ok(rendered);
        }
        ensure!(pinned_source, "no comparison for {}", entry.id);
        if explicit_ranges || find_source {
            return comparison::render_pin_ranges(
                root,
                &entry.id,
                &refs,
                &args.original,
                args.max_bytes,
                args.context,
                replay,
            );
        }
        if args.proof
            && let Some(projection) = proof_projection(profile_path, &entry.id)?
        {
            return render_proof_projection(root, &entry.id, &refs, &projection, &args, replay);
        }
        let sections = proof_sections(profile_path, &entry.id)?;
        return render_pinned_proof(root, &entry.id, &refs, &sections, &args, replay);
    }
    let mut evidence = Vec::new();
    let mut total = 0;
    let numbers = if args.numbers.is_empty() {
        (1..=refs.len()).collect()
    } else {
        args.numbers
    };
    for &number in &numbers {
        let pin = number
            .checked_sub(1)
            .and_then(|index| refs.get(index))
            .context("evidence index out of range")?;
        let excerpt = pin.verify(root)?;
        if args.verify {
            continue;
        }
        total += excerpt.bytes.len();
        ensure!(total <= args.max_bytes, "brief exceeds --max-bytes");
        let original = String::from_utf8(excerpt.bytes)?;
        let text = if let Some(focus) = pin.focus.as_deref().filter(|_| !args.full) {
            ensure!(
                original.contains(focus),
                "focused excerpt changed: {}",
                pin.locator
            );
            focus
        } else {
            original.trim_end()
        };
        evidence.push(json!({"number":number,"ref":pin.locator,"role":pin.role.as_deref().unwrap_or("evidence"),"excerpt":text,
            "source_line":excerpt.first,"source_end_line":excerpt.last}));
    }
    if args.verify {
        return Ok(json!({"finding":entry.id,"verified_pins":numbers}).to_string());
    }
    let mut result = describe(db, &entry)?;
    result["evidence"] = json!(evidence);
    result["source_root"] = json!(root);
    let rendered = if args.text || args.source_lines {
        let mut rows = vec![
            format!("{} ({})", entry.id, entry.kind),
            entry.result.clone(),
        ];
        if let Some(next) = result["reopen"].as_str() {
            rows.push(format!("Next check: {next}"));
        }
        for item in &evidence {
            let locator = item["ref"].as_str().expect("verified locator");
            let (file, _) = locator.rsplit_once('#').expect("verified selector");
            rows.push(format!(
                "[{}] {}:{}-{} {}\n{}",
                item["number"],
                root.join(file).display(),
                item["source_line"],
                item["source_end_line"],
                item["role"].as_str().unwrap_or_default(),
                item["excerpt"].as_str().unwrap_or_default()
            ));
        }
        rows.join("\n")
    } else {
        result.to_string()
    };
    ensure!(rendered.len() < args.max_bytes, "brief exceeds --max-bytes");
    Ok(rendered)
}

type EvidenceSections = BTreeMap<String, BTreeMap<String, String>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofSection {
    label: String,
    refs: Vec<ProofExcerpt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofExcerpt {
    pin: String,
    lines: Vec<(usize, usize)>,
}

fn proof_projection(profile: Option<&Path>, finding: &str) -> Result<Option<Vec<ProofSection>>> {
    let Some(profile) = profile else {
        return Ok(None);
    };
    let path = profile.with_extension("claims.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut projections: BTreeMap<String, Vec<ProofSection>> =
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", path.display()))?;
            Ok(projections.remove(finding))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

#[derive(Debug)]
struct ProjectionBudgetExceeded;

impl std::fmt::Display for ProjectionBudgetExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("proof exceeds --max-bytes")
    }
}

impl std::error::Error for ProjectionBudgetExceeded {}

fn projection_room(current: usize, added: usize, max_bytes: usize) -> Result<()> {
    if current
        .checked_add(added)
        .is_none_or(|length| length >= max_bytes)
    {
        return Err(ProjectionBudgetExceeded.into());
    }
    Ok(())
}

fn append_projection_text(output: &mut String, text: &str, max_bytes: usize) -> bool {
    if output
        .len()
        .checked_add(text.len())
        .is_some_and(|length| length < max_bytes)
    {
        output.push_str(text);
        true
    } else {
        false
    }
}

fn append_projection_if_fits(output: &mut String, text: &str, max_bytes: usize, fits: &mut bool) {
    if *fits {
        *fits = append_projection_text(output, text, max_bytes);
    }
}

fn verified_projection_selection<'a, 'c>(
    root: &Path,
    pins: &[Pin],
    checked: &'c mut BTreeMap<&'a str, source::Excerpt>,
    selection: &'a ProofExcerpt,
) -> Result<(&'a str, &'c source::Excerpt, Vec<(usize, usize)>)> {
    let locator = selection.pin.as_str();
    let (path, selector) = locator.rsplit_once('#').context("expected a line pin")?;
    ensure!(
        selector.starts_with('L'),
        "proof projection needs a line pin"
    );
    let excerpt = match checked.entry(locator) {
        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::btree_map::Entry::Vacant(entry) => {
            let pin = pins
                .iter()
                .find(|pin| pin.locator == locator)
                .with_context(|| format!("unknown proof pin: {locator}"))?;
            entry.insert(pin.verify(root)?)
        }
    };
    let mut ranges = selection.lines.clone();
    ranges.sort_unstable();
    ensure!(
        !ranges.is_empty()
            && ranges.iter().all(|&(first, last)| first >= excerpt.first
                && last <= excerpt.last
                && first <= last)
            && ranges.windows(2).all(|pair| pair[0].1 < pair[1].0),
        "invalid proof ranges for {locator}"
    );
    Ok((path, excerpt, ranges))
}

fn render_proof_projection(
    root: &Path,
    finding: &str,
    pins: &[Pin],
    sections: &[ProofSection],
    args: &Brief,
    replay: comparison::Replay<'_>,
) -> Result<String> {
    match replay {
        comparison::Replay::Record(snapshot) => {
            let mut full_snapshot = (*snapshot).clone();
            match render_proof_projection_full(
                root,
                finding,
                pins,
                sections,
                args,
                comparison::Replay::Record(&mut full_snapshot),
            ) {
                Ok(output) => {
                    *snapshot = full_snapshot;
                    Ok(output)
                }
                Err(error) if error.downcast_ref::<ProjectionBudgetExceeded>().is_some() => {
                    let mut outline_snapshot = (*snapshot).clone();
                    let output = render_proof_projection_outline(
                        root,
                        finding,
                        pins,
                        sections,
                        args,
                        comparison::Replay::Record(&mut outline_snapshot),
                    )?;
                    *snapshot = outline_snapshot;
                    Ok(output)
                }
                Err(error) => Err(error),
            }
        }
        comparison::Replay::All => match render_proof_projection_full(
            root,
            finding,
            pins,
            sections,
            args,
            comparison::Replay::All,
        ) {
            Ok(output) => Ok(output),
            Err(error) if error.downcast_ref::<ProjectionBudgetExceeded>().is_some() => {
                render_proof_projection_outline(
                    root,
                    finding,
                    pins,
                    sections,
                    args,
                    comparison::Replay::All,
                )
            }
            Err(error) => Err(error),
        },
        replay => render_proof_projection_full(root, finding, pins, sections, args, replay),
    }
}

fn render_proof_projection_full(
    root: &Path,
    finding: &str,
    pins: &[Pin],
    sections: &[ProofSection],
    args: &Brief,
    mut replay: comparison::Replay<'_>,
) -> Result<String> {
    use std::fmt::Write;

    ensure!(!sections.is_empty(), "empty proof projection for {finding}");
    if let comparison::Replay::Record(snapshot) = &mut replay {
        snapshot.bind((root.display().to_string(), finding.to_owned()));
    }
    let mut checked = BTreeMap::new();
    let mut links = source::ProofLinks::new(args.compact);
    let mut out = format!(
        "Verified original excerpts for {finding}\nSource root {}\n",
        root.display()
    );
    projection_room(0, out.len(), args.max_bytes)?;
    let source_map_position = out.len();
    let mut repeated = 0;
    let mut has_unshown_context = false;
    for section in sections {
        ensure!(
            !section.label.trim().is_empty() && !section.refs.is_empty(),
            "proof section needs a label and at least one excerpt"
        );
        projection_room(out.len(), section.label.len() + 2, args.max_bytes)?;
        writeln!(out, "\n{}", section.label)?;
        let links_position = out.len();
        let mut section_links = source::ProofLinks::new(true);
        for selection in &section.refs {
            let (path, excerpt, mut ranges) =
                verified_projection_selection(root, pins, &mut checked, selection)?;
            // The whole pin was checked. A contiguous citation is directly usable
            // even when this proof displays only selected lines within it.
            let first = ranges[0].0;
            let last = ranges.last().unwrap().1;
            if let comparison::Replay::Record(snapshot) = &mut replay {
                snapshot.record_proof_span(path, first, last);
            }
            if args.literal {
                ranges = vec![(first, last)];
            } else {
                has_unshown_context |= ranges.windows(2).any(|pair| pair[1].0 - pair[0].1 > 1);
            }
            let link = if args.literal && args.compact {
                links.literal_span(root, path, path, first, last)
            } else if args.literal {
                section_links.literal_span(root, path, path, first, last)
            } else {
                let locations = if first == last {
                    first.to_string()
                } else {
                    format!("{first}-{last}")
                };
                let caption = format!("{path}:{locations}");
                links.link(root, path, path, &caption, first)
            };
            projection_room(out.len(), link.len() + 1, args.max_bytes)?;
            writeln!(out, "{link}")?;
            let lines: Vec<_> = std::str::from_utf8(&excerpt.bytes)?.lines().collect();
            for (first, last) in ranges {
                for number in first..=last {
                    let line = lines
                        .get(number - excerpt.first)
                        .context("missing verified line")?;
                    if let comparison::Replay::Record(snapshot) = &mut replay
                        && snapshot.record_proof_line(path, number, line, true)
                    {
                        repeated += 1;
                        continue;
                    }
                    projection_room(
                        out.len(),
                        number.to_string().len() + 4 + line.len(),
                        args.max_bytes,
                    )?;
                    writeln!(out, "{number} | {line}")?;
                }
            }
        }
        if args.literal && !args.compact {
            let literal_links = section_links.literal_links(root);
            projection_room(out.len(), literal_links.len(), args.max_bytes)?;
            out.insert_str(links_position, &literal_links);
        }
    }
    if !args.compact && has_unshown_context {
        let notice = "\nSome linked ranges include lines omitted here. Use relay_read_source for those rows.\n";
        projection_room(out.len(), notice.len(), args.max_bytes)?;
        out.push_str(notice);
    }
    let mut replay_note = String::new();
    comparison::write_proof_replay_note(&mut replay_note, repeated)?;
    projection_room(out.len(), replay_note.len(), args.max_bytes)?;
    out.push_str(&replay_note);
    let grouped = links.literal_source_map(root);
    if out
        .len()
        .checked_add(grouped.len())
        .is_some_and(|length| length < args.max_bytes)
    {
        out.insert_str(source_map_position, &grouped);
    }
    Ok(out)
}

fn render_proof_projection_outline(
    root: &Path,
    finding: &str,
    pins: &[Pin],
    sections: &[ProofSection],
    args: &Brief,
    mut replay: comparison::Replay<'_>,
) -> Result<String> {
    ensure!(!sections.is_empty(), "empty proof projection for {finding}");
    if let comparison::Replay::Record(snapshot) = &mut replay {
        snapshot.bind((root.display().to_string(), finding.to_owned()));
    }
    let mut checked = BTreeMap::new();
    let mut out = String::new();
    let mut fits = true;
    append_projection_if_fits(
        &mut out,
        "Verified claim source ranges for ",
        args.max_bytes,
        &mut fits,
    );
    append_projection_if_fits(&mut out, finding, args.max_bytes, &mut fits);
    append_projection_if_fits(&mut out, "\nSource root ", args.max_bytes, &mut fits);
    append_projection_if_fits(
        &mut out,
        &root.display().to_string(),
        args.max_bytes,
        &mut fits,
    );
    append_projection_if_fits(&mut out, "\n", args.max_bytes, &mut fits);

    for section in sections {
        ensure!(
            !section.label.trim().is_empty() && !section.refs.is_empty(),
            "proof section needs a label and at least one excerpt"
        );
        append_projection_if_fits(&mut out, "\n", args.max_bytes, &mut fits);
        append_projection_if_fits(&mut out, &section.label, args.max_bytes, &mut fits);
        append_projection_if_fits(&mut out, "\n", args.max_bytes, &mut fits);
        for selection in &section.refs {
            let (path, _excerpt, ranges) =
                verified_projection_selection(root, pins, &mut checked, selection)?;
            if let comparison::Replay::Record(snapshot) = &mut replay {
                for &(first, last) in &ranges {
                    snapshot.record_proof_span(path, first, last);
                }
            }

            if fits {
                let multiple = ranges.len() > 1;
                let mut label = String::new();
                fits = append_projection_text(&mut label, path, args.max_bytes);
                if fits && multiple {
                    fits = append_projection_text(&mut label, " lines ", args.max_bytes);
                } else if fits {
                    fits = append_projection_text(&mut label, ":", args.max_bytes);
                }
                for (index, &(first, last)) in ranges.iter().enumerate() {
                    if !fits {
                        break;
                    }
                    if index > 0 {
                        fits = append_projection_text(&mut label, ", ", args.max_bytes);
                    }
                    if !fits {
                        break;
                    }
                    let span = if first == last {
                        first.to_string()
                    } else {
                        format!("{first}-{last}")
                    };
                    fits = append_projection_text(&mut label, &span, args.max_bytes);
                }
                if fits {
                    let link = source::citation_link(root, path, &label, ranges[0].0);
                    fits = append_projection_text(&mut out, &link, args.max_bytes)
                        && append_projection_text(&mut out, "\n", args.max_bytes);
                }
            }
        }
    }

    let hint = "Use relay_read_source with these exact citations to read the original lines.\n";
    append_projection_if_fits(&mut out, hint, args.max_bytes, &mut fits);
    ensure!(fits, "proof exceeds --max-bytes");
    Ok(out)
}

fn proof_sections(profile: Option<&Path>, finding: &str) -> Result<EvidenceSections> {
    let Some(profile) = profile else {
        return Ok(BTreeMap::new());
    };
    let path = profile.with_extension("sections.json");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut sections: BTreeMap<String, EvidenceSections> =
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", path.display()))?;
            Ok(sections.remove(finding).unwrap_or_default())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn render_pinned_proof(
    root: &Path,
    finding: &str,
    refs: &[Pin],
    sections: &EvidenceSections,
    args: &Brief,
    replay: comparison::Replay<'_>,
) -> Result<String> {
    use std::fmt::Write;

    ensure!(
        args.original.iter().all(|item| matches!(
            item.as_str(),
            "cited" | "setup" | "cases" | "decision" | "scope"
        )),
        "select a pinned group: cited, setup, cases, decision, or scope"
    );
    let all = args.original.is_empty() || args.original.iter().any(|item| item == "cited");
    let identity = (root.display().to_string(), finding.to_owned());
    let mut replay = replay;
    match &mut replay {
        comparison::Replay::Record(snapshot) | comparison::Replay::VerifiedDelta(snapshot, ..) => {
            snapshot.bind(identity);
        }
        comparison::Replay::All
        | comparison::Replay::Citations { .. }
        | comparison::Replay::Find(_) => {}
    }
    let mut out = if args.proof {
        format!(
            "Original project excerpts reopened and checked against recorded digests for {finding}. Links point to the original lines.\nSource root {}",
            root.display()
        )
    } else {
        format!(
            "Verified original evidence for {finding}\nSource root {}",
            root.display()
        )
    };
    let mut raw_bytes = 0;
    let mut selected = 0;
    let mut repeated = 0;
    let mut repeated_lines = 0;
    let mut pins_by_locator: BTreeMap<&str, &Pin> =
        refs.iter().map(|p| (p.locator.as_str(), p)).collect();
    let mut links = source::ProofLinks::new(args.compact);
    let mut layout = Vec::new();
    for (heading, fields) in sections {
        ensure!(
            !heading.trim().is_empty() && !fields.is_empty(),
            "evidence section needs a heading and pins"
        );
        for (locator, label) in fields {
            ensure!(
                !label.trim().is_empty(),
                "evidence pin label is empty: {locator}"
            );
            let pin = pins_by_locator
                .remove(locator.as_str())
                .with_context(|| format!("unknown or repeated section pin: {locator}"))?;
            layout.push((pin, heading.as_str(), Some(label.as_str())));
        }
    }
    layout.extend(
        refs.iter()
            .filter(|p| pins_by_locator.contains_key(p.locator.as_str()))
            .map(|p| (p, "", None)),
    );
    let mut current_heading = "";
    for (pin, heading, label) in layout {
        let role = pin.role.as_deref().unwrap_or("evidence");
        let group = match role {
            "control" => "setup",
            "evidence" => "cases",
            other => other,
        };
        if !all && !args.original.iter().any(|item| item == group) {
            continue;
        }
        selected += 1;
        let excerpt = pin.verify(root)?;
        raw_bytes += excerpt.bytes.len();
        ensure!(raw_bytes <= args.max_bytes, "proof exceeds --max-bytes");
        let original = std::str::from_utf8(&excerpt.bytes)?;
        let full = original.trim_end();
        let text = if let Some(focus) = pin.focus.as_deref().filter(|_| args.proof) {
            ensure!(
                original.contains(focus),
                "focused excerpt changed: {}",
                pin.locator
            );
            focus
        } else {
            full
        };
        match &mut replay {
            comparison::Replay::Record(snapshot) if text == full => {
                snapshot.seen_or_remember_pin(&pin.locator, &pin.sha256);
            }
            comparison::Replay::VerifiedDelta(snapshot, ..) => {
                if snapshot.seen_or_remember_pin(&pin.locator, &pin.sha256) {
                    repeated += 1;
                    continue;
                }
            }
            _ => {}
        }
        let (path, selector) = pin.locator.rsplit_once('#').expect("verified selector");
        let first = excerpt.first;
        let last = excerpt.last;
        if args.proof
            && selector.starts_with('L')
            && let comparison::Replay::Record(snapshot) = &mut replay
        {
            snapshot.record_proof_span(path, first, last);
        }
        let range = if first == last {
            first.to_string()
        } else {
            format!("{first}–{last}")
        };
        if current_heading != heading {
            let title = if heading.is_empty() {
                "Other pinned evidence"
            } else {
                heading
            };
            write!(out, "\n\n{title}")?;
            current_heading = heading;
        }
        let numbered = label.is_some() && text == full && selector.starts_with('L');
        let label = label.unwrap_or(role);
        let caption = format!("{path}:{range}");
        let link = links.link(root, path, path, &caption, first);
        write!(out, "\n\n{label} {link}")?;
        if numbered {
            for (offset, line) in text.lines().enumerate() {
                let number = first + offset;
                match &mut replay {
                    comparison::Replay::Record(snapshot) => {
                        snapshot.seen_or_remember_line(path, number, line, true);
                    }
                    comparison::Replay::VerifiedDelta(snapshot, ..) => {
                        if snapshot.seen_or_remember_line(path, number, line, true) {
                            repeated_lines += 1;
                            continue;
                        }
                    }
                    comparison::Replay::All
                    | comparison::Replay::Citations { .. }
                    | comparison::Replay::Find(_) => {}
                }
                write!(out, "\n{number} | {line}")?;
            }
        } else {
            write!(out, "\n{text}")?;
        }
    }
    ensure!(selected > 0, "no selected original evidence for {finding}");
    if repeated > 0 {
        let noun = if repeated == 1 { "pin" } else { "pins" };
        write!(
            out,
            "\n\nReverified {repeated} unchanged {noun} already shown in this connection."
        )?;
    }
    if repeated_lines > 0 {
        let noun = if repeated_lines == 1 { "line" } else { "lines" };
        write!(
            out,
            "\n\nReverified {repeated_lines} unchanged {noun} already shown in this connection."
        )?;
    }
    if args.proof && !args.compact {
        write!(
            out,
            "\n\nrelay_read_source rechecks these pins with citations [\"cited\"] and accepts relative file:line ranges with context=true for neighboring lines."
        )?;
    }
    ensure!(out.len() < args.max_bytes, "proof exceeds --max-bytes");
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    db: PathBuf,
    root: PathBuf,
    #[serde(default)]
    references: BTreeMap<String, Vec<Pin>>,
}

fn recover(profile: &Path, view: Brief, replay: comparison::Replay<'_>) -> Result<String> {
    let path = profile.canonicalize()?;
    let directory = path.parent().context("profile has no parent")?;
    let profile: Profile = serde_json::from_slice(&std::fs::read(&path)?)?;
    brief(
        &connect(&directory.join(profile.db), false)?,
        &directory.join(profile.root).canonicalize()?,
        view,
        &profile.references,
        Some(&path),
        replay,
    )
}

/// Open the exact finding returned by search, even when several findings share a topic.
pub fn prove_finding(profile: &Path, id: &str) -> Result<String> {
    prove_finding_with_limit(profile, id, DEFAULT_EVIDENCE_BYTES)
}

/// Verify and render a finding's original evidence within a caller-supplied byte budget.
pub fn prove_finding_with_limit(profile: &Path, id: &str, max_bytes: usize) -> Result<String> {
    ensure!(
        !id.trim().is_empty() && id.len() <= 4096,
        "invalid finding ID"
    );
    ensure!(
        (1..=DEFAULT_EVIDENCE_BYTES).contains(&max_bytes),
        "max_bytes must be between 1 and {DEFAULT_EVIDENCE_BYTES}"
    );
    recover(
        profile,
        Brief {
            id: Some(id.to_owned()),
            text: true,
            proof: true,
            max_bytes,
            ..Default::default()
        },
        comparison::Replay::All,
    )
}

/// Query a configured reader profile using the same verified evidence as the CLI.
pub fn recover_topic(
    profile: &Path,
    topic: &str,
    mode: &str,
    pins: Vec<usize>,
    citations: Vec<String>,
    context: bool,
    source_lines: bool,
) -> Result<String> {
    recover_query(
        profile,
        topic,
        mode,
        RecoveryOptions {
            pins,
            citations,
            context,
            source_lines,
            ..Default::default()
        },
        comparison::Replay::All,
    )
}

/// Reopen explicit source ranges and report digest coverage and locations.
pub fn check_citations(
    profile: &Path,
    topic: &str,
    citations: Vec<String>,
    context: bool,
) -> Result<String> {
    check_citations_with_layout(profile, topic, citations, context, false, None)
}

fn check_citations_with_layout(
    profile: &Path,
    topic: &str,
    citations: Vec<String>,
    context: bool,
    compact: bool,
    proof: Option<&comparison::WitnessSnapshot>,
) -> Result<String> {
    ensure!(
        !citations.is_empty() && citations.iter().all(|citation| citation.contains(':')),
        "citation checks require explicit file or alias ranges"
    );
    recover_query(
        profile,
        topic,
        "original",
        RecoveryOptions {
            citations,
            context,
            ..Default::default()
        },
        comparison::Replay::Citations { compact, proof },
    )
}

/// Look for literal text in the original files registered by the finding.
pub struct SourceQuery {
    pub terms: Vec<String>,
    pub citations: Vec<String>,
    pub radius: usize,
    pub limit: usize,
    pub context: bool,
}

pub fn find_source(profile: &Path, topic: &str, query: SourceQuery) -> Result<String> {
    find_source_with_witness(profile, topic, query, None)
}

fn find_source_with_witness(
    profile: &Path,
    topic: &str,
    query: SourceQuery,
    witness: Option<&mut comparison::WitnessSnapshot>,
) -> Result<String> {
    ensure!(
        (1..=8).contains(&query.terms.len())
            && query.terms.iter().all(|term| {
                !term.trim().is_empty()
                    && term.len() <= 256
                    && !term.contains('\n')
                    && !term.contains('\r')
            }),
        "provide 1 to 8 nonempty single-line terms of up to 256 bytes"
    );
    ensure!(
        query.citations.len() <= 256
            && query
                .citations
                .iter()
                .all(|citation| citation.len() <= 4096 && citation.contains(':')),
        "search citations require explicit file or alias ranges"
    );
    ensure!(query.limit > 0, "search needs at least one match per term");
    recover_query(
        profile,
        topic,
        "original",
        RecoveryOptions {
            citations: query.citations,
            context: query.context,
            ..Default::default()
        },
        comparison::Replay::Find(source_search::Query {
            terms: &query.terms,
            radius: query.radius.min(2),
            limit: query.limit.min(4),
            witness,
        }),
    )
}

/// Keep a bounded record of original lines shown in this connection.
#[derive(Default)]
pub struct EvidenceSession {
    witness: comparison::WitnessSnapshot,
    reused_proof: Option<ReusedProof>,
    continuations: BTreeMap<u64, SourceSelection>,
    last_cursor: u64,
}

struct ReusedProof {
    profile: PathBuf,
    topic: String,
    compact: bool,
    literal: bool,
}

#[derive(Clone)]
struct SourceSelection {
    profile: PathBuf,
    topic: String,
    citations: Vec<String>,
    context: bool,
    reuse: bool,
    offset: Option<usize>,
    finding: Option<(String, String)>,
    preferred_bytes: Option<usize>,
    proof_ranges: Option<source::LineRanges>,
}

impl EvidenceSession {
    pub fn proof(&mut self, profile: &Path, topic: &str) -> Result<String> {
        self.proof_with_reuse(profile, topic, false)
    }

    pub fn proof_with_reuse(&mut self, profile: &Path, topic: &str, reuse: bool) -> Result<String> {
        self.proof_with_options(profile, topic, reuse, false)
    }

    pub fn proof_with_options(
        &mut self,
        profile: &Path,
        topic: &str,
        reuse: bool,
        compact: bool,
    ) -> Result<String> {
        self.proof_with_layout(profile, topic, reuse, compact, false)
    }

    pub fn proof_with_layout(
        &mut self,
        profile: &Path,
        topic: &str,
        reuse: bool,
        compact: bool,
        literal: bool,
    ) -> Result<String> {
        const REUSE_NOTICE: &str = "\nSearch with relay_find_source. Use reuse=false for full excerpts. Pass a source cursor to relay_read_source. Use relay_evidence mode=verify with cover_proof=true to check which proof ranges your citations omit.";
        const COMPACT_LITERAL_NOTICE: &str = "\nUse relay_evidence mode=verify with cover_proof=true to check which proof ranges your citations omit. Search with relay_find_source. Set context=true for neighboring lines outside checked pins.";
        let replay_literal = reuse && literal && self.proof_reuse(profile, topic).is_some();
        let mut proof = self.open(profile, topic, "proof", compact, literal, replay_literal)?;
        self.reused_proof = reuse.then(|| ReusedProof {
            profile: profile.to_owned(),
            topic: topic.to_owned(),
            compact,
            literal,
        });
        let notice = if compact && literal {
            COMPACT_LITERAL_NOTICE
        } else {
            REUSE_NOTICE
        };
        if (reuse || compact) && proof.len() + notice.len() < DEFAULT_EVIDENCE_BYTES {
            proof.push_str(notice);
        }
        Ok(proof)
    }

    pub fn reuses_original(&self, profile: &Path, topic: &str) -> bool {
        self.proof_reuse(profile, topic).is_some()
    }

    pub fn find_source(
        &mut self,
        profile: &Path,
        topic: &str,
        query: SourceQuery,
        reuse: bool,
    ) -> Result<String> {
        if !reuse {
            return find_source(profile, topic, query);
        }
        let mut witness = self.witness.clone();
        let text = find_source_with_witness(profile, topic, query, Some(&mut witness))?;
        self.witness = witness;
        Ok(text)
    }

    fn proof_reuse(&self, profile: &Path, topic: &str) -> Option<&ReusedProof> {
        self.reused_proof
            .as_ref()
            .filter(|proof| proof.profile == profile && proof.topic == topic)
    }

    pub fn original_context_default(&self, profile: &Path, topic: &str, reuse: bool) -> bool {
        self.proof_reuse(profile, topic)
            .is_some_and(|proof| !(reuse && proof.compact && proof.literal))
    }

    pub fn verify_source(
        &self,
        profile: &Path,
        topic: &str,
        citations: Vec<String>,
        context: bool,
    ) -> Result<String> {
        self.verify_source_with_proof_check(profile, topic, citations, context, false)
    }

    pub fn verify_source_with_proof_check(
        &self,
        profile: &Path,
        topic: &str,
        citations: Vec<String>,
        context: bool,
        cover_proof: bool,
    ) -> Result<String> {
        let compact = self
            .proof_reuse(profile, topic)
            .is_some_and(|proof| proof.compact);
        let proof = cover_proof.then_some(&self.witness);
        check_citations_with_layout(profile, topic, citations, context, compact, proof)
    }

    fn open(
        &mut self,
        profile: &Path,
        topic: &str,
        mode: &str,
        compact: bool,
        literal: bool,
        replay_visible: bool,
    ) -> Result<String> {
        let mut witness = if replay_visible {
            let mut witness = self.witness.clone();
            witness.start_proof_replay();
            witness
        } else {
            comparison::WitnessSnapshot::default()
        };
        let text = recover_query(
            profile,
            topic,
            mode,
            RecoveryOptions {
                compact,
                literal,
                ..Default::default()
            },
            comparison::Replay::Record(&mut witness),
        )?;
        witness.finish_proof_replay();
        self.witness = witness;
        Ok(text)
    }

    pub fn read(&mut self, profile: &Path, topic: &str, citations: Vec<String>) -> Result<String> {
        self.read_with_context(profile, topic, citations, false)
    }

    pub fn read_with_context(
        &mut self,
        profile: &Path,
        topic: &str,
        citations: Vec<String>,
        context: bool,
    ) -> Result<String> {
        self.read_source(profile, topic, citations, context, None)
    }

    pub fn read_source(
        &mut self,
        profile: &Path,
        topic: &str,
        citations: Vec<String>,
        context: bool,
        page_offset: Option<usize>,
    ) -> Result<String> {
        ensure!(
            page_offset.is_none()
                || (!citations.is_empty() && citations.iter().all(|c| c.contains(':'))),
            "source continuation requires explicit file or alias ranges"
        );
        if citations.is_empty() {
            ensure!(!context, "context requires a source range");
            return self.open(profile, topic, "witness", false, false, false);
        }
        let selection = SourceSelection {
            profile: profile.to_owned(),
            topic: topic.to_owned(),
            citations,
            context,
            reuse: true,
            offset: page_offset,
            finding: None,
            preferred_bytes: None,
            proof_ranges: None,
        };
        let (mut text, next, witness) = self.render_source(&selection)?;
        if let Some(next) = next {
            use std::fmt::Write;
            writeln!(
                text,
                "\nContinue with relay_read_source, the same topic and citations, context={context}, and page_offset={next}."
            )?;
        }
        ensure!(
            text.len() < DEFAULT_EVIDENCE_BYTES,
            "source exceeds page size"
        );
        self.witness = witness;
        Ok(text)
    }

    /// Read explicit original ranges and keep the request behind a continuation cursor.
    pub fn read_source_page(
        &mut self,
        profile: &Path,
        topic: &str,
        citations: Vec<String>,
        context: bool,
        reuse: bool,
    ) -> Result<String> {
        const REUSE_FIRST_SOURCE_PAGE_BYTES: usize = 2_560;
        ensure!(
            !citations.is_empty() && citations.iter().all(|citation| citation.contains(':')),
            "source pages require explicit file or alias ranges"
        );
        let preferred_bytes = (reuse && self.reuses_original(profile, topic))
            .then_some(REUSE_FIRST_SOURCE_PAGE_BYTES);
        let proof_ranges = preferred_bytes.and_then(|_| self.witness.proof_ranges().cloned());
        let finding = proof_ranges
            .as_ref()
            .and_then(|_| self.witness.identity())
            .map(|(root, finding)| (root.to_owned(), finding.to_owned()));
        self.read_cursor_page(SourceSelection {
            profile: profile.to_owned(),
            topic: topic.to_owned(),
            citations,
            context,
            reuse,
            offset: Some(0),
            finding,
            preferred_bytes,
            proof_ranges,
        })
    }

    /// Recheck the original pins and continue the selected ranges in this connection.
    pub fn continue_source(&mut self, profile: &Path, cursor: &str) -> Result<String> {
        let id = cursor
            .strip_prefix('c')
            .and_then(|number| number.parse().ok())
            .context("invalid source cursor")?;
        let selection = self
            .continuations
            .get(&id)
            .filter(|selection| selection.profile == profile)
            .context("unknown source cursor for this profile")?
            .clone();
        self.read_cursor_page(selection)
    }

    fn read_cursor_page(&mut self, mut selection: SourceSelection) -> Result<String> {
        use std::fmt::Write;

        const RETAINED_CURSORS: usize = 8;
        let reuse = selection.reuse;
        let (mut text, next, witness) = self.render_source(&selection)?;
        if let Some(next) = next {
            let id = self
                .last_cursor
                .checked_add(1)
                .context("source cursor exhausted")?;
            writeln!(
                text,
                "\nContinue with relay_read_source({{\"cursor\":\"c{id}\"}})"
            )?;
            ensure!(
                text.len() < DEFAULT_EVIDENCE_BYTES,
                "source exceeds page size"
            );
            selection.offset = Some(next);
            selection.preferred_bytes = None;
            let (root, finding) = witness.identity().context("missing source identity")?;
            selection.finding = Some((root.to_owned(), finding.to_owned()));
            self.continuations.insert(id, selection);
            if self.continuations.len() > RETAINED_CURSORS {
                self.continuations.pop_first();
            }
            self.last_cursor = id;
        }
        if reuse {
            self.witness = witness;
        }
        Ok(text)
    }

    fn render_source(
        &self,
        selection: &SourceSelection,
    ) -> Result<(String, Option<usize>, comparison::WitnessSnapshot)> {
        let mut witness = self.witness.clone();
        let mut next = None;
        let text = recover_query(
            &selection.profile,
            &selection.topic,
            "original",
            RecoveryOptions {
                citations: selection.citations.clone(),
                context: selection.context || selection.reuse,
                ..Default::default()
            },
            comparison::Replay::VerifiedDelta(
                &mut witness,
                comparison::SourceRead {
                    context: selection.context,
                    reuse: selection.reuse,
                    page: selection.offset.map(|offset| comparison::SourcePage {
                        offset,
                        next: &mut next,
                        preferred_bytes: selection.preferred_bytes,
                        proof_ranges: selection.proof_ranges.as_ref(),
                    }),
                },
            ),
        )?;
        if let Some((root, finding)) = &selection.finding {
            ensure!(
                witness.identity() == Some((root.as_str(), finding.as_str())),
                "source finding changed; reopen the original ranges"
            );
        }
        Ok((text, next, witness))
    }
}

#[derive(Default)]
struct RecoveryOptions {
    pins: Vec<usize>,
    citations: Vec<String>,
    context: bool,
    source_lines: bool,
    compact: bool,
    literal: bool,
}

fn recover_query(
    profile: &Path,
    topic: &str,
    mode: &str,
    options: RecoveryOptions,
    replay: comparison::Replay<'_>,
) -> Result<String> {
    let RecoveryOptions {
        pins,
        citations,
        context,
        source_lines,
        compact,
        literal,
    } = options;
    ensure!(
        !topic.trim().is_empty() && topic.len() <= 4096,
        "topic must contain 1 to 4096 bytes"
    );
    ensure!(
        matches!(
            mode,
            "evidence"
                | "verify"
                | "source"
                | "comparison"
                | "claims"
                | "primary"
                | "original"
                | "witness"
                | "proof"
        ),
        "unsupported evidence mode"
    );
    ensure!(pins.len() <= 256, "select at most 256 pins");
    ensure!(
        mode == "original" || citations.is_empty(),
        "citations require original mode"
    );
    ensure!(
        !context || mode == "original",
        "context requires original mode"
    );
    ensure!(
        !source_lines || mode == "claims",
        "source_lines requires claims mode"
    );
    let citations = if mode == "original"
        && citations.is_empty()
        && !matches!(&replay, comparison::Replay::Find(_))
    {
        vec!["cited".to_owned()]
    } else {
        citations
    };
    recover(
        profile,
        Brief {
            id: None,
            topic: Some(topic.to_owned()),
            text: true,
            source_lines: mode == "source" || source_lines,
            full: mode == "source",
            verify: mode == "verify",
            comparison: matches!(
                mode,
                "comparison" | "claims" | "primary" | "original" | "witness" | "proof"
            ),
            structured: mode == "comparison",
            claims: mode == "claims",
            primary_lines: mode == "primary",
            witness: mode == "witness",
            proof: mode == "proof",
            compact,
            literal,
            original: citations,
            context,
            numbers: pins,
            max_bytes: DEFAULT_EVIDENCE_BYTES,
        },
        replay,
    )
}

fn connect(path: &Path, write: bool) -> Result<Connection> {
    if write {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
    }
    let db = Connection::open_with_flags(
        path,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    db.busy_timeout(Duration::from_secs(15))?;
    db.execute_batch("PRAGMA foreign_keys=ON")?;
    if write {
        db.execute_batch(SCHEMA)?;
    }
    Ok(db)
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) if error.exit_code() == 0 => {
            error.print()?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    if let Command::Recover {
        profile,
        brief: mut view,
    } = cli.command
    {
        view.text = true;
        println!("{}", recover(&profile, view, comparison::Replay::All)?);
        return Ok(());
    }
    let root = cli.root.canonicalize()?;
    if let Command::Probe(probe) = cli.command {
        return probe.run(&root);
    }
    let path = cli.db.context("specify --db or RESEARCH_RELAY_DB")?;
    if let Command::Lineage { command } = cli.command {
        return lineage::run(&path, &root, command);
    }
    if let Command::Resume { apply } = cli.command {
        let handoff =
            discovery::resume(&path, &root, apply)?.context("no saved implementation handoff")?;
        print!("{handoff}");
        return Ok(());
    }
    if let Command::SaveDraft(input) = cli.command {
        return input.save(&path, &root);
    }
    let write = matches!(
        cli.command,
        Command::Publish(_) | Command::Watch { .. } | Command::Ack { .. }
    );
    let mut db = connect(&path, write)?;
    match cli.command {
        Command::Publish(input) => publish(&mut db, &root, input),
        Command::Find(filter) => list(&db, &root, filter, None, false, &[]),
        Command::Inbox { reader, filter } => list(&db, &root, filter, Some(&reader), false, &[]),
        Command::Compare {
            family_name,
            mut filter,
            read,
        } => {
            ensure!(
                filter.family.is_none(),
                "compare takes the family as a positional argument"
            );
            filter.family = Some(family_name);
            filter.history = true;
            list(&db, &root, filter, None, true, &read)
        }
        Command::Brief(args) => {
            println!(
                "{}",
                brief(
                    &db,
                    &root,
                    args,
                    &BTreeMap::new(),
                    None,
                    comparison::Replay::All
                )?
            );
            Ok(())
        }
        Command::Show { id } => {
            let entry = lookup(&db, &id)?;
            let mut view = describe(&db, &entry)?;
            view["evidence"] = json!(
                entry
                    .body()?
                    .refs
                    .into_iter()
                    .map(|pin| pin.locator)
                    .collect::<Vec<_>>()
            );
            println!("{view}");
            Ok(())
        }
        Command::Read {
            id,
            numbers,
            max_bytes,
        } => print_refs(&root, &lookup(&db, &id)?.body()?.refs, &numbers, max_bytes),
        Command::Watch { reader, topics } => {
            ensure!(
                !reader.trim().is_empty() && topics.iter().all(|topic| !topic.trim().is_empty()),
                "reader and topics must have content"
            );
            let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for topic in topics {
                txn.execute(
                    "INSERT OR IGNORE INTO watch(reader,topic) VALUES(?1,?2)",
                    params![reader, topic],
                )?;
            }
            Ok(txn.commit()?)
        }
        Command::Ack {
            reader,
            id,
            decision,
        } => {
            ensure!(
                !reader.trim().is_empty() && !decision.trim().is_empty(),
                "reader and decision must have content"
            );
            let txn = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            lookup(&txn, &id)?;
            let old = txn
                .query_row(
                    "SELECT decision FROM receipt WHERE reader=?1 AND id=?2",
                    params![reader, id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            ensure!(
                old.as_ref().is_none_or(|value| value == &decision),
                "receipt already exists with a different decision"
            );
            txn.execute(
                "INSERT OR IGNORE INTO receipt(reader,id,decision) VALUES(?1,?2,?3)",
                params![reader, id, decision],
            )?;
            Ok(txn.commit()?)
        }
        Command::Receipts { id } => {
            let mut stmt = db
                .prepare("SELECT reader,id,at,decision FROM receipt WHERE id=?1 ORDER BY reader")?;
            let rows = stmt.query_map([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                let (reader, id, at, decision) = row?;
                println!("{reader}\t{id}\t{at}\t{decision}");
            }
            Ok(())
        }
        Command::Recover { .. } => bail!("recovery requires a profile"),
        Command::Resume { .. } => unreachable!("resume uses the verified handoff reader"),
        Command::SaveDraft(_) => unreachable!("drafts use the verified handoff writer"),
        Command::Probe(_) => unreachable!("probes run without a ledger connection"),
        Command::Lineage { .. } => bail!("lineage requires its own command"),
    }
}
