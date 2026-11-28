use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};

const OUTPUT_LIMIT: usize = 64 * 1024;
const ADAPTER_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const REQUEST_LIMIT: usize = 1024 * 1024;
const MAX_DISPATCHER_WORKERS: usize = 16;
const DISPATCHER_TOOLS: &[&str] = &[
    "dispatcher_doctor",
    "dispatcher_init",
    "dispatcher_status",
    "dispatcher_submit",
    "dispatcher_wait",
    "dispatcher_ack",
    "dispatcher_cancel",
    "dispatcher_run_once",
    "dispatcher_reconcile",
    "dispatcher_logs",
    "dispatcher_usage",
];
const TOOLS: &[(&str, &str, &[&str])] = &[
    (
        "toolkit_dispatch",
        "dispatch",
        &[
            "init",
            "submit",
            "wait",
            "ack",
            "status",
            "cancel",
            "run-job",
            "reconcile",
            "logs",
            "usage",
            "doctor",
        ],
    ),
    (
        "toolkit_lease",
        "lease",
        &[
            "create",
            "register",
            "allow-root",
            "renew",
            "forget",
            "list",
            "sweep",
        ],
    ),
    (
        "toolkit_research",
        "research",
        &[
            "publish", "show", "find", "brief", "read", "compare", "watch", "inbox", "ack",
            "receipts", "recover", "lineage",
        ],
    ),
];

pub(crate) struct ProjectReader<'a> {
    pub root: &'a Path,
    pub profile: &'a Path,
}

fn tool_list(project_only: bool, has_profile: bool) -> Vec<Value> {
    let mut tools = if project_only {
        Vec::new()
    } else {
        goal_ledger::mcp::tool_definitions()
    };
    tools.extend(research_relay::mcp::tool_definitions());
    if has_profile {
        tools.push(json!({
            "name":"relay_evidence","description":"Find a topic and verify its pinned evidence.",
            "inputSchema":{
                "type":"object","required":["topic","mode"],"additionalProperties":false,
                "properties":{
                    "topic":{"type":"string","minLength":1,"maxLength":4096},
                    "mode":{"type":"string","enum":["evidence","verify","source","comparison","claims","primary","original","witness","proof"],"description":"Proof returns verified facts or excerpts with original citations. Verify with explicit citations reopens the ranges and returns their coverage. Original returns original source text."},
                    "pins":{"type":"array","maxItems":256,"items":{"type":"integer","minimum":1}},
                    "citations":{"type":"array","minItems":1,"maxItems":256,"items":{"type":"string","maxLength":4096},"description":"In verify or original mode, use comparison aliases or cited relative file ranges, such as B:40-48 or docs/notes.md:1-3."},
                    "cover_proof":{"type":"boolean","description":"In verify mode, also return ranges from the preceding proof that the supplied citations do not cover."},
                    "context":{"type":"boolean","description":"Include requested lines outside the checked pins in original or verify mode. After a compact literal proof with reuse enabled, an original read with reuse shows only verified lines by default. Use true for neighboring lines."},
                    "reuse":{"type":"boolean","description":"Proof sets reuse for later original reads, which can override it. Reuse omits unchanged text after checking the source. Verify accepts this setting and checks all selected citations."},
                    "compact":{"type":"boolean","description":"In proof mode, shorten exact line citations and list comparison paths once. Can be retained on original or verify follow-ups."},
                    "literal":{"type":"boolean","description":"In proof mode, show original lines beside results and decisions, or contiguous projected excerpts. Can be retained on original or verify follow-ups."},
                    "source_lines":{"type":"boolean","description":"In claims mode, include the literal checked report lines with the claims."},
                    "structured":{"type":"boolean","description":"Return the comparison as structured content."}
                }
            },
            "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}
        }));
        tools.push(json!({
            "name":"relay_read_source",
            "description":"Read original project lines by topic, or resume a long read with its returned cursor. Recheck selected pins and omit unchanged lines already shown. Set verify_only for a citation check.",
            "inputSchema":{
                "type":"object","additionalProperties":false,
                "properties":{
                    "topic":{"type":"string","minLength":1,"maxLength":4096},
                    "cursor":{"type":"string","minLength":2,"maxLength":21,"description":"Continue a source read in this connection. Pass the returned cursor by itself."},
                    "citations":{"type":"array","minItems":1,"maxItems":256,"items":{"type":"string","maxLength":4096},"description":"Use setup, cases, decision, scope, or cited for groups. Use comparison aliases or cited relative file ranges, such as B:40-48 or docs/notes.md:1-3, for specific lines."},
                    "context":{"type":"boolean","description":"Include neighboring lines within the requested ranges, marked with ~. Citation checks report them separately."},
                    "verify_only":{"type":"boolean","description":"Reopen the explicit source ranges, verify applicable digests, and return citation coverage without source bodies."},
                    "page_offset":{"type":"integer","minimum":0,"description":"Numeric offset for callers passing the same topic, ranges and context. Fresh explicit reads return a cursor."}
                }
            },
            "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}
        }));
        tools.push(json!({
            "name":"relay_find_source",
            "description":"Find literal text in a topic's original evidence files. Returns short, cited excerpts with original line numbers. Matches ignore ASCII case.",
            "inputSchema":{
                "type":"object","required":["topic","terms"],"additionalProperties":false,
                "properties":{
                    "topic":{"type":"string","minLength":1,"maxLength":4096},
                    "terms":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"string","minLength":1,"maxLength":256},"description":"Literal words, identifiers, or single-line phrases. Each term is searched independently."},
                    "citations":{"type":"array","maxItems":256,"items":{"type":"string","minLength":1,"maxLength":4096},"description":"Optional exact file or alias ranges to search, such as B:40-48."},
                    "context":{"type":"boolean","default":false,"description":"Also search lines outside verified pins in the same source files, marked with ~."},
                    "radius":{"type":"integer","minimum":0,"default":1,"description":"Requested surrounding lines per hit, capped at 2 on each side."},
                    "limit":{"type":"integer","minimum":1,"default":2,"description":"Requested matching lines per term, capped at 4."},
                    "reuse":{"type":"boolean","description":"Keep citations and omit identical lines already shown in this connection. Inherits proof reuse by default."}
                }
            },
            "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}
        }));
    }
    if project_only {
        tools.extend([
            json!({"name":"relay_discover","description":"Start here for a project decision. Give the full question to recover original evidence, the shared setup and measured variants, and the recent saved decision. Use resume mode when continuing the latest saved work to get contiguous verified edit and test ranges. Read additional source only where the task needs context outside those ranges.",
                "inputSchema":{"type":"object","required":["question"],"additionalProperties":false,"properties":{
                    "question":{"type":"string","minLength":1,"maxLength":1200},
                    "mode":{"type":"string","enum":["evidence","resume"],"default":"evidence","description":"Resume the latest saved decision with its verified draft patch, or with its verified source ranges. Falls back to evidence discovery when no decision is saved."},
                    "findings":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"string","minLength":1,"maxLength":256}}
                }},
                "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}}),
            json!({"name":"relay_recover","description":"Start here when resuming project work. Return recent saved experiment changes, recorded results, and verified source excerpts. Supply up to four short literal phrases for different parts of the decision.",
                "inputSchema":{"type":"object","required":["queries"],"additionalProperties":false,"properties":{"queries":{"type":"array","minItems":1,"maxItems":4,"items":{"type":"string","minLength":1,"maxLength":256}}}},
                "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}}),
            json!({"name":"relay_search","description":"Search indexed finding IDs, summaries, families and topic labels by literal text. Open a returned ID with relay_prove_finding before using its evidence.",
                "inputSchema":{"type":"object","required":["query"],"additionalProperties":false,"properties":{"query":{"type":"string","minLength":1,"maxLength":256},"count":{"type":"integer","minimum":1,"maximum":20}}},
                "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}}),
            json!({"name":"relay_prove_finding","description":"Open a finding by its exact ID and verify its original cited excerpts.",
                "inputSchema":{"type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"string","minLength":1,"maxLength":4096}}},
                "annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}}),

        ]);
        return tools;
    }
    if [
        "RESEARCH_RELAY_DISCOVERY_SCRIPT",
        "RESEARCH_RELAY_DISCOVERY_PROFILE",
        "RESEARCH_RELAY_DISCOVERY_RELAY",
        "RESEARCH_RELAY_DISCOVERY_RECOVER",
    ]
    .iter()
    .all(|name| configured_path(name).is_some())
    {
        if let Ok(mut discovery) = discovery_tool_definition() {
            discovery["name"] = json!("research_relay_discovery");
            tools.push(discovery);
        }
    }
    if configured_path("AGENT_DISPATCHER_ADAPTER").is_some() {
        if let Ok(dispatcher_tools) = dispatcher_tool_definitions() {
            tools.extend(dispatcher_tools);
        }
    }
    tools.extend(TOOLS.iter().map(|(name, group, operations)| {
        json!({
            "name": name, "description": format!("Run a bounded Agent Toolkit {group} operation."),
            "inputSchema": {"type":"object", "required":["command"], "additionalProperties":false,
            "properties": {"command":{"type":"string","enum":operations},
                    "args":{"type":"array","items":{"type":"string"},"maxItems":128}}},
            "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":false}
        })
    }));
    tools
}

fn project_evidence_tool(
    state: &Path,
    project: &ProjectReader<'_>,
    name: &str,
    args: &Value,
) -> Result<Value> {
    let args = args.as_object().context("arguments must be an object")?;
    if name == "relay_recover" {
        return project_recovery(state, project, args);
    }
    if name == "relay_discover" {
        ensure!(
            args.keys()
                .all(|key| matches!(key.as_str(), "question" | "findings" | "mode")),
            "unexpected argument"
        );
        let question = args
            .get("question")
            .and_then(Value::as_str)
            .context("question must be a string")?
            .trim();
        ensure!(
            !question.is_empty() && question.len() <= 1200,
            "question must contain 1 to 1200 bytes"
        );
        let ids = if let Some(value) = args.get("findings") {
            let values = value.as_array().context("findings must be an array")?;
            ensure!(
                (1..=8).contains(&values.len()),
                "supply one to eight finding IDs"
            );
            values
                .iter()
                .map(|value| {
                    let value = value.as_str().context("finding IDs must be strings")?;
                    ensure!(
                        !value.is_empty() && value.len() <= 256,
                        "each finding ID must contain 1 to 256 bytes"
                    );
                    Ok(value.to_owned())
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let path = state.join("research/evidence.sqlite3");
        match args.get("mode").map(Value::as_str) {
            Some(Some("resume")) => {
                ensure!(
                    ids.is_empty(),
                    "resume mode uses the saved decision without finding IDs"
                );
                if let Some(handoff) = research_relay::resume_decision(&path, project.root)? {
                    return Ok(tool_text(handoff, false));
                }
            }
            None | Some(Some("evidence")) => {}
            _ => anyhow::bail!("mode must be evidence or resume"),
        }
        return Ok(tool_text(
            research_relay::discover(&path, project.root, question, &ids)?,
            false,
        ));
    }
    if name == "relay_search" {
        ensure!(
            args.keys().all(|key| key == "query" || key == "count"),
            "unexpected argument"
        );
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .context("query must be a string")?;
        let count = args
            .get("count")
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .context("count must be an integer")
            })
            .transpose()?
            .unwrap_or(8);
        let findings = research_relay::search_findings(
            &state.join("research/evidence.sqlite3"),
            query,
            count,
        )?;
        let mut result = tool_text(findings.to_string(), false);
        result["structuredContent"] = findings;
        return Ok(result);
    }
    ensure!(args.keys().all(|key| key == "id"), "unexpected argument");
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .context("id must be a string")?;
    Ok(tool_text(
        research_relay::prove_finding(project.profile, id)?,
        false,
    ))
}

fn project_recovery(
    state: &Path,
    project: &ProjectReader<'_>,
    args: &Map<String, Value>,
) -> Result<Value> {
    const RESPONSE_BYTES: usize = 12 * 1024;
    ensure!(
        args.keys().all(|key| key == "queries"),
        "unexpected argument"
    );
    let queries = args
        .get("queries")
        .and_then(Value::as_array)
        .context("queries must be an array")?;
    ensure!(
        (1..=4).contains(&queries.len()),
        "supply one to four literal queries"
    );
    let queries = queries
        .iter()
        .map(|value| {
            let query = value
                .as_str()
                .context("each query must be a string")?
                .trim();
            ensure!(
                !query.is_empty() && query.len() <= 256,
                "each query must contain 1 to 256 bytes"
            );
            Ok(query)
        })
        .collect::<Result<Vec<_>>>()?;

    let db = state.join("research/evidence.sqlite3");
    let mut answer = String::from("Recent experiment changes and checked project evidence\n");
    let lineage = research_relay::recent_lineage(&db, project.root)?;
    for revision in lineage["heads"][0]["revisions"]
        .as_array()
        .into_iter()
        .flatten()
    {
        append_revision_preview(&mut answer, revision)?;
    }

    let mut seen = BTreeSet::new();
    for query in queries {
        let found = research_relay::search_findings(&db, query, 4)?;
        let id = found["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|finding| finding["id"].as_str())
            .find(|id| seen.insert((*id).to_owned()));
        let Some(id) = id else {
            continue;
        };
        let section = match research_relay::prove_finding_with_limit(project.profile, id, 2000) {
            Ok(proof) => proof
                .lines()
                .filter(|line| {
                    *line != id
                        && !line.starts_with("Source root ")
                        && !line.starts_with("Original project excerpts reopened")
                        && !line.starts_with("Verified original evidence for ")
                        && !line.starts_with("relay_read_source rechecks")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Err(error) => format!("Proof unavailable. {error:#}"),
        };
        if answer.len() + id.len() + section.len() + 4 > RESPONSE_BYTES - 96 {
            answer.push_str("\nFurther excerpts exceed the recovery limit. Use relay_prove_finding for an exact result.");
            break;
        }
        writeln!(answer, "\n{id}\n{section}")?;
    }
    if seen.is_empty() {
        answer.push_str("\nNo indexed findings matched those literal phrases.");
    }
    Ok(tool_text(answer, false))
}

fn append_revision_preview(answer: &mut String, item: &Value) -> Result<()> {
    // Bound each revision separately. A proposed head or verbose result must
    // leave space for the other measured variants in the returned lineage.
    let revision = &item["revision"];
    let id = revision["id"].as_str().context("revision ID is missing")?;
    let patch =
        json!({"set":revision["set"],"unset":revision["unset"],"requires":revision["requires"]})
            .to_string();
    writeln!(
        answer,
        "Revision {id} changes {}",
        recovery_preview(&patch, 285)
    )?;
    let Some(result) = item["results"].as_array().and_then(|rows| rows.first()) else {
        writeln!(answer, "No result recorded.")?;
        return Ok(());
    };
    let refs = result["refs"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let evidence = if refs.is_empty() {
        "unreferenced"
    } else {
        result["evidence_state"].as_str().unwrap_or("unknown")
    };
    let verdict = result["verdict"].as_str().unwrap_or_default();
    writeln!(
        answer,
        "{evidence} result {}. Metrics {}",
        recovery_preview(verdict, 108),
        recovery_preview(&result["metrics"].to_string(), 210)
    )?;
    let displayed = refs
        .iter()
        .filter_map(|pin| pin["ref"].as_str())
        .filter(|reference| reference.len() <= 135)
        .take(2);
    let mut count = 0;
    for reference in displayed {
        writeln!(answer, "Source {reference}")?;
        count += 1;
    }
    if count < refs.len() {
        writeln!(answer, "Open experiment_results for other sources.")?;
    }
    Ok(())
}

fn recovery_preview(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes - 3;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &value[..end])
}

fn configured_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn tool_text(text: String, error: bool) -> Value {
    json!({"content":[{"type":"text","text":text}],"isError":error})
}

fn python_command() -> OsString {
    std::env::var_os("AGENT_TOOLKIT_PYTHON").unwrap_or_else(|| OsString::from("python3"))
}

fn adapter_path(name: &str) -> Result<PathBuf> {
    configured_path(name)
        .with_context(|| format!("set {name} to the installed compatibility adapter"))
}

fn run_json_adapter(mut command: Command, request: &Value) -> Result<Value> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .context("adapter stdin was not captured")?;
    serde_json::to_writer(&mut stdin, request)?;
    stdin.write_all(b"\n")?;
    drop(stdin);

    let stdout = child
        .stdout
        .take()
        .context("adapter stdout was not captured")?;
    let stderr = child
        .stderr
        .take()
        .context("adapter stderr was not captured")?;
    let (status, stdout, stderr) = thread::scope(|scope| -> Result<_> {
        let stdout = scope.spawn(move || capture_bounded(stdout, ADAPTER_OUTPUT_LIMIT));
        let stderr = scope.spawn(move || capture_bounded(stderr, OUTPUT_LIMIT));
        let status = child.wait()?;
        let stdout = stdout
            .join()
            .map_err(|_| anyhow::anyhow!("adapter stdout capture failed"))??;
        let stderr = stderr
            .join()
            .map_err(|_| anyhow::anyhow!("adapter stderr capture failed"))??;
        Ok((status, stdout, stderr))
    })?;
    ensure!(
        !stdout.1,
        "adapter response exceeds {ADAPTER_OUTPUT_LIMIT} bytes"
    );
    let output = String::from_utf8(stdout.0).context("adapter returned non-UTF-8 output")?;
    match serde_json::from_str(&output) {
        Ok(value) => Ok(value),
        Err(error) => {
            let stderr = String::from_utf8_lossy(&stderr.0);
            let detail = stderr.trim();
            let code = status
                .code()
                .map(|code| format!(" (exit status {code})"))
                .unwrap_or_default();
            Err(anyhow::anyhow!(
                "adapter returned invalid JSON{code}: {}{}",
                error,
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", detail.chars().take(500).collect::<String>())
                }
            ))
        }
    }
}

fn dispatcher_adapter_request(request: &Value) -> Result<Value> {
    let adapter = adapter_path("AGENT_DISPATCHER_ADAPTER")?;
    let mut command = Command::new(python_command());
    command.arg("-B").arg(adapter);
    run_json_adapter(command, request)
}

fn dispatcher_tool_definitions() -> Result<Vec<Value>> {
    let response = dispatcher_adapter_request(&json!({"method":"tools/list"}))?;
    let definitions = response["tools"]
        .as_array()
        .context("dispatcher adapter returned no tool list")?;
    let live = definitions
        .iter()
        .filter(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| DISPATCHER_TOOLS.contains(&name))
        })
        .cloned()
        .collect::<Vec<_>>();
    for expected in DISPATCHER_TOOLS {
        ensure!(
            live.iter().any(|tool| tool["name"] == *expected),
            "dispatcher adapter did not publish {expected}"
        );
    }
    Ok(live)
}

fn discovery_command() -> Result<Command> {
    let script = adapter_path("RESEARCH_RELAY_DISCOVERY_SCRIPT")?;
    let profile = configured_path("RESEARCH_RELAY_DISCOVERY_PROFILE")
        .context("set RESEARCH_RELAY_DISCOVERY_PROFILE")?;
    let relay = configured_path("RESEARCH_RELAY_DISCOVERY_RELAY")
        .context("set RESEARCH_RELAY_DISCOVERY_RELAY")?;
    let recover = configured_path("RESEARCH_RELAY_DISCOVERY_RECOVER")
        .context("set RESEARCH_RELAY_DISCOVERY_RECOVER")?;
    let mut command = Command::new(python_command());
    command
        .arg("-B")
        .arg(script)
        .env_remove("AGENT_DISPATCHER_AUTHORIZATION")
        .arg("--profile")
        .arg(profile)
        .arg("--relay")
        .arg(relay)
        .arg("--recover")
        .arg(recover);
    Ok(command)
}

fn discovery_tool_definition() -> Result<Value> {
    let mut command = Command::new(python_command());
    command
        .arg("-B")
        .arg(adapter_path("RESEARCH_RELAY_DISCOVERY_SCRIPT")?)
        .arg("--describe")
        .env_remove("AGENT_DISPATCHER_AUTHORIZATION")
        .stdin(Stdio::null());
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "discovery adapter could not describe its tool"
    );
    serde_json::from_slice(&output.stdout)
        .context("discovery adapter returned invalid tool definition")
}

fn discovery_tool(args: &Value) -> Result<Value> {
    let mut command = discovery_command()?;
    command.arg("--mcp-result");
    run_json_adapter(command, args)
}

fn citation_args(args: &Map<String, Value>) -> Result<Vec<String>> {
    args.get("citations")
        .map(|value| -> Result<Vec<String>> {
            let items = value.as_array().context("citations must be an array")?;
            ensure!(
                (1..=256).contains(&items.len()),
                "select 1 to 256 citations"
            );
            items
                .iter()
                .map(|citation| {
                    let citation = citation
                        .as_str()
                        .filter(|value| !value.is_empty() && value.len() <= 4096)
                        .context("each citation must be a string of 1 to 4096 bytes")?;
                    Ok(citation.to_owned())
                })
                .collect()
        })
        .transpose()
        .map(|citations| citations.unwrap_or_default())
}

fn evidence_tool(
    session: &mut research_relay::EvidenceSession,
    profile: Option<&Path>,
    args: &Value,
) -> Result<Value> {
    let profile = profile.context("set RESEARCH_RELAY_PROFILE")?;
    let args = args.as_object().context("arguments must be an object")?;
    ensure!(
        args.keys().all(|key| matches!(
            key.as_str(),
            "topic"
                | "mode"
                | "pins"
                | "citations"
                | "structured"
                | "context"
                | "source_lines"
                | "reuse"
                | "compact"
                | "literal"
                | "cover_proof"
        )),
        "unexpected evidence argument"
    );
    let topic = args
        .get("topic")
        .and_then(Value::as_str)
        .context("topic must be a string")?;
    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .context("mode must be a string")?;
    let pins = args
        .get("pins")
        .map(|value| -> Result<Vec<usize>> {
            value
                .as_array()
                .context("pins must be an array")?
                .iter()
                .map(|pin| {
                    pin.as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&n| n > 0)
                        .context("pins must be positive integers")
                })
                .collect()
        })
        .transpose()?
        .unwrap_or_default();
    let structured = args
        .get("structured")
        .map(|value| value.as_bool().context("structured must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    ensure!(
        !structured || mode == "comparison",
        "structured output requires comparison mode"
    );
    let citations = citation_args(args)?;
    let cover_proof = args
        .get("cover_proof")
        .map(|value| value.as_bool().context("cover_proof must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    ensure!(
        !cover_proof || (mode == "verify" && !citations.is_empty()),
        "cover_proof requires verify mode and explicit citations"
    );
    let source_lines = args
        .get("source_lines")
        .map(|value| value.as_bool().context("source_lines must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    let reuse = args
        .get("reuse")
        .map(|value| value.as_bool().context("reuse must be a boolean"))
        .transpose()?;
    let reuse_original = reuse.unwrap_or_else(|| session.reuses_original(profile, topic));
    let context = args
        .get("context")
        .map(|value| value.as_bool().context("context must be a boolean"))
        .transpose()?
        .unwrap_or_else(|| {
            citations.iter().any(|citation| citation.contains(':'))
                && match mode {
                    "original" => session.original_context_default(profile, topic, reuse_original),
                    "verify" => session.reuses_original(profile, topic),
                    _ => false,
                }
        });
    ensure!(
        reuse != Some(true) || matches!(mode, "proof" | "original" | "verify"),
        "reuse requires proof, original, or verify mode"
    );
    let compact = args
        .get("compact")
        .map(|value| value.as_bool().context("compact must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let literal = args
        .get("literal")
        .map(|value| value.as_bool().context("literal must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let proof =
        mode == "proof" && pins.is_empty() && citations.is_empty() && !context && !source_lines;
    let explicit_ranges =
        !citations.is_empty() && citations.iter().all(|citation| citation.contains(':'));
    if compact || literal {
        ensure!(
            proof || matches!(mode, "original" | "verify"),
            "proof layout requires proof, original, or verify mode"
        );
    }
    let answer = if proof {
        session.proof_with_layout(profile, topic, reuse.unwrap_or(false), compact, literal)?
    } else if mode == "verify" && !citations.is_empty() {
        ensure!(
            pins.is_empty() && !source_lines,
            "citation checks accept explicit ranges and context"
        );
        session.verify_source_with_proof_check(profile, topic, citations, context, cover_proof)?
    } else if mode == "original" && explicit_ranges {
        ensure!(
            pins.is_empty() && !source_lines,
            "source ranges accept explicit citations and context"
        );
        session.read_source_page(profile, topic, citations, context, reuse_original)?
    } else if mode == "original" && reuse_original {
        ensure!(
            pins.is_empty() && !source_lines,
            "reuse accepts only original citations and context"
        );
        let citations = if citations.is_empty() {
            vec!["cited".into()]
        } else {
            citations
        };
        session.read_source(profile, topic, citations, context, None)?
    } else {
        research_relay::recover_topic(profile, topic, mode, pins, citations, context, source_lines)?
    };
    if structured {
        let mut result = tool_text("Verified comparison in structuredContent.".into(), false);
        result["structuredContent"] = serde_json::from_str(&answer)?;
        Ok(result)
    } else {
        Ok(tool_text(answer, false))
    }
}

fn source_tool(
    session: &mut research_relay::EvidenceSession,
    profile: Option<&Path>,
    args: &Value,
) -> Result<Value> {
    let profile = profile.context("set RESEARCH_RELAY_PROFILE")?;
    let args = args.as_object().context("arguments must be an object")?;
    ensure!(
        args.keys().all(|key| matches!(
            key.as_str(),
            "topic" | "citations" | "context" | "verify_only" | "page_offset" | "cursor"
        )),
        "unexpected source argument"
    );
    if let Some(cursor) = args.get("cursor") {
        ensure!(args.len() == 1, "pass a source cursor by itself");
        let cursor = cursor.as_str().context("cursor must be a string")?;
        return Ok(tool_text(session.continue_source(profile, cursor)?, false));
    }
    let topic = args
        .get("topic")
        .and_then(Value::as_str)
        .context("topic must be a string")?;
    let citations = citation_args(args)?;
    let explicit_ranges =
        !citations.is_empty() && citations.iter().all(|citation| citation.contains(':'));
    let context = args
        .get("context")
        .map(|value| value.as_bool().context("context must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let verify_only = args
        .get("verify_only")
        .map(|value| value.as_bool().context("verify_only must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let page_offset = args
        .get("page_offset")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .context("page_offset must be a nonnegative integer")
        })
        .transpose()?;
    ensure!(
        !verify_only || page_offset.is_none(),
        "citation checks do not use page offsets"
    );
    let answer = if verify_only {
        session.verify_source(profile, topic, citations, context)?
    } else if explicit_ranges && page_offset.is_none() {
        session.read_source_page(profile, topic, citations, context, true)?
    } else {
        session.read_source(profile, topic, citations, context, page_offset)?
    };
    Ok(tool_text(answer, false))
}

fn find_source_tool(
    session: &mut research_relay::EvidenceSession,
    profile: Option<&Path>,
    args: &Value,
) -> Result<Value> {
    let profile = profile.context("set RESEARCH_RELAY_PROFILE")?;
    let args = args.as_object().context("arguments must be an object")?;
    ensure!(
        args.keys().all(|key| matches!(
            key.as_str(),
            "topic" | "terms" | "citations" | "context" | "radius" | "limit" | "reuse"
        )),
        "unexpected source search argument"
    );
    let topic = args
        .get("topic")
        .and_then(Value::as_str)
        .context("topic must be a string")?;
    let terms = args
        .get("terms")
        .and_then(Value::as_array)
        .context("terms must be an array")?;
    ensure!((1..=8).contains(&terms.len()), "select 1 to 8 search terms");
    let terms = terms
        .iter()
        .map(|term| {
            term.as_str()
                .map(str::to_owned)
                .context("term must be a string")
        })
        .collect::<Result<Vec<_>>>()?;
    let context = args
        .get("context")
        .map(|value| value.as_bool().context("context must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let count = |key, default| -> Result<usize> {
        Ok(args
            .get(key)
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .with_context(|| format!("{key} must be a nonnegative integer"))
            })
            .transpose()?
            .unwrap_or(default))
    };
    let reuse = args
        .get("reuse")
        .map(|value| value.as_bool().context("reuse must be a boolean"))
        .transpose()?
        .unwrap_or_else(|| session.reuses_original(profile, topic));
    let answer = session.find_source(
        profile,
        topic,
        research_relay::SourceQuery {
            terms,
            citations: citation_args(args)?,
            radius: count("radius", 1)?,
            limit: count("limit", 2)?,
            context,
        },
        reuse,
    )?;
    Ok(tool_text(answer, false))
}

fn experiment_tool(
    state: &Path,
    project: Option<&ProjectReader<'_>>,
    name: &str,
    args: &Value,
) -> Result<Value> {
    if let Some(project) = project {
        return research_relay::mcp::call_tool(
            &state.join("research/evidence.sqlite3"),
            project.root,
            name,
            args,
        );
    }
    let path = configured_path("RESEARCH_RELAY_EXPERIMENT_DB")
        .or_else(|| configured_path("RESEARCH_RELAY_DB"))
        .unwrap_or_else(|| state.join("research/evidence.sqlite3"));
    let root = configured_path("RESEARCH_RELAY_ROOT")
        .unwrap_or_else(|| PathBuf::from("."))
        .canonicalize()?;
    research_relay::mcp::call_tool(&path, &root, name, args)
}

fn capture(mut stream: impl Read) -> io::Result<(String, bool)> {
    let (retained, truncated) = capture_bounded(&mut stream, OUTPUT_LIMIT)?;
    Ok((String::from_utf8_lossy(&retained).into_owned(), truncated))
}

fn capture_bounded(mut stream: impl Read, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut retained = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(retained.len());
        let keep = remaining.min(read);
        retained.extend_from_slice(&buffer[..keep]);
        truncated |= keep < read;
    }
    Ok((retained, truncated))
}

fn run_tool(state: &Path, name: &str, args: &Value) -> Result<(Value, bool)> {
    let (_, group, operations) = TOOLS
        .iter()
        .find(|(tool, _, _)| *tool == name)
        .context("unknown tool")?;
    let arguments = args.as_object().context("arguments must be an object")?;
    ensure!(
        arguments
            .keys()
            .all(|key| key == "command" || key == "args"),
        "unexpected argument"
    );
    let operation = args["command"]
        .as_str()
        .context("command must be a string")?;
    ensure!(
        operations.contains(&operation),
        "unsupported MCP operation: {operation}"
    );
    let mut argv: Vec<OsString> = Vec::new();
    if let Some(supplied) = arguments.get("args") {
        let supplied = supplied.as_array().context("args must be an array")?;
        ensure!(supplied.len() <= 128, "too many arguments");
        for item in supplied {
            let item = item.as_str().context("each argument must be a string")?;
            ensure!(item.len() <= 32 * 1024, "argument is too long");
            argv.push(OsString::from(item));
        }
    }
    if *group == "dispatch" && operation == "wait" {
        let mut supplied = false;
        for (index, arg) in argv.iter().enumerate() {
            let arg = arg.to_string_lossy();
            let timeout = if arg == "--timeout-seconds" {
                Some(
                    argv.get(index + 1)
                        .context("--timeout-seconds needs a value")?
                        .to_string_lossy()
                        .into_owned(),
                )
            } else {
                arg.strip_prefix("--timeout-seconds=").map(str::to_owned)
            };
            if let Some(timeout) = timeout {
                supplied = true;
                ensure!(
                    timeout.parse::<u32>().is_ok_and(|seconds| seconds <= 30),
                    "MCP wait permits 0 to 30 seconds"
                );
            }
        }
        if !supplied {
            argv.extend([OsString::from("--timeout-seconds"), OsString::from("30")]);
        }
    }
    if *group == "lease" {
        if let Some(path) = configured_path("TMP_TTL_STATE_DIR") {
            if argv.iter().any(|arg| {
                let arg = arg.to_string_lossy();
                arg == "--state-dir" || arg.starts_with("--state-dir=")
            }) {
                anyhow::bail!("lease MCP uses the configured TMP_TTL_STATE_DIR");
            }
            argv.splice(0..0, [OsString::from("--state-dir"), path.into_os_string()]);
        }
    }
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--state-dir")
        .arg(state)
        .arg(group)
        .arg(operation)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("AGENT_DISPATCHER_AUTHORIZATION")
        .spawn()?;
    let stdout = child.stdout.take().context("stdout was not captured")?;
    let stderr = child.stderr.take().context("stderr was not captured")?;
    let (status, stdout, stderr) = thread::scope(|scope| -> Result<_> {
        let stdout = scope.spawn(|| capture(stdout));
        let stderr = scope.spawn(|| capture(stderr));
        let status = child.wait()?;
        let stdout = stdout
            .join()
            .map_err(|_| anyhow::anyhow!("stdout capture failed"))??;
        let stderr = stderr
            .join()
            .map_err(|_| anyhow::anyhow!("stderr capture failed"))??;
        Ok((status, stdout, stderr))
    })?;
    let output = json!({"exit_code":status.code(),"stdout":stdout.0,"stderr":stderr.0,"truncated":stdout.1||stderr.1});
    Ok((output, !status.success()))
}

fn response(
    state: &Path,
    project: Option<&ProjectReader<'_>>,
    message: Value,
    evidence_session: &mut research_relay::EvidenceSession,
) -> Option<Value> {
    let invalid = |id: Value, code: i32, error: &str| json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":error}});
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Some(invalid(Value::Null, -32600, "Invalid Request"));
    };
    let id = message.get("id")?.clone();
    let configured_profile = if project.is_none() {
        configured_path("RESEARCH_RELAY_PROFILE")
    } else {
        None
    };
    let profile = project
        .map(|project| project.profile)
        .or(configured_profile.as_deref());
    let result = match method {
        "initialize" => {
            let version = message["params"]["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                .unwrap_or("2025-06-18");
            json!({"protocolVersion":version,"capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"agent-toolkit","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":tool_list(project.is_some(), profile.is_some())}),
        "tools/call" => {
            let name = message["params"]["name"].as_str().unwrap_or_default();
            let args = &message["params"]["arguments"];
            let empty = json!({});
            let args = if args.is_null() { &empty } else { args };
            if name == "relay_evidence" {
                evidence_tool(evidence_session, profile, args)
                    .unwrap_or_else(|error| tool_text(format!("{error:#}"), true))
            } else if name == "relay_read_source" {
                source_tool(evidence_session, profile, args)
                    .unwrap_or_else(|error| tool_text(format!("{error:#}"), true))
            } else if name == "relay_find_source" {
                find_source_tool(evidence_session, profile, args)
                    .unwrap_or_else(|error| tool_text(format!("{error:#}"), true))
            } else if name.starts_with("experiment_") {
                let (value, failed) = match experiment_tool(state, project, name, args) {
                    Ok(value) => (value, false),
                    Err(error) => {
                        let message: String = format!("{error:#}")
                            .trim()
                            .replace(['\r', '\n'], " ")
                            .chars()
                            .take(500)
                            .collect();
                        (json!({"error": message}), true)
                    }
                };
                let mut reply = tool_text(value.to_string(), failed);
                if name != "experiment_save" {
                    reply["structuredContent"] = value;
                }
                reply
            } else if let Some(project) = project {
                if matches!(
                    name,
                    "relay_discover" | "relay_recover" | "relay_search" | "relay_prove_finding"
                ) {
                    project_evidence_tool(state, project, name, args)
                        .unwrap_or_else(|error| tool_text(format!("{error:#}"), true))
                } else {
                    tool_text("Tool is unavailable in project research mode.".into(), true)
                }
            } else if goal_ledger::mcp::tool_definitions()
                .iter()
                .any(|tool| tool["name"] == name)
            {
                let path = configured_path("GOAL_LEDGER_DB")
                    .unwrap_or_else(|| state.join("ledger/tasks.sqlite3"));
                match goal_ledger::Ledger::open(&path) {
                    Ok(mut ledger) => goal_ledger::mcp::call_tool(&mut ledger, name, args.clone()),
                    Err(error) => tool_text(error.to_string(), true),
                }
            } else if name == "research_relay_discovery" {
                discovery_tool(args).unwrap_or_else(|error| tool_text(format!("{error:#}"), true))
            } else if DISPATCHER_TOOLS.contains(&name) {
                dispatcher_adapter_request(&json!({
                    "method":"tools/call",
                    "params":{"name":name,"arguments":args}
                }))
                .unwrap_or_else(|error| tool_text(format!("{error:#}"), true))
            } else {
                let (value, error) = run_tool(state, name, args)
                    .unwrap_or_else(|e| (json!({"error":e.to_string()}), true));
                tool_text(value.to_string(), error)
            }
        }
        _ => return Some(invalid(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub(crate) fn run(state: &Path, project: Option<ProjectReader<'_>>) -> Result<()> {
    let mut stdin = io::BufReader::new(io::stdin().lock());
    let mut evidence_session = research_relay::EvidenceSession::default();
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    loop {
        let mut pending = Vec::with_capacity(workers.len());
        for worker in workers.drain(..) {
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                pending.push(worker);
            }
        }
        workers = pending;
        let mut line = Vec::new();
        if stdin
            .by_ref()
            .take(REQUEST_LIMIT as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        ensure!(line.len() <= REQUEST_LIMIT, "MCP request exceeds limit");
        let message = match serde_json::from_slice::<Value>(&line) {
            Ok(message) => message,
            Err(_) => {
                let mut stdout = io::stdout().lock();
                writeln!(
                    stdout,
                    "{}",
                    json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}})
                )?;
                stdout.flush()?;
                continue;
            }
        };
        let dispatcher_call = project.is_none()
            && message.get("method").and_then(Value::as_str) == Some("tools/call")
            && message.get("id").is_some()
            && message["params"]["name"]
                .as_str()
                .is_some_and(|name| DISPATCHER_TOOLS.contains(&name));
        if dispatcher_call && workers.len() < MAX_DISPATCHER_WORKERS {
            let state = state.to_path_buf();
            workers.push(thread::spawn(move || {
                let mut evidence_session = research_relay::EvidenceSession::default();
                if let Some(reply) = response(&state, None, message, &mut evidence_session) {
                    let mut stdout = io::stdout().lock();
                    let _ = writeln!(stdout, "{reply}");
                    let _ = stdout.flush();
                }
            }));
        } else if dispatcher_call {
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            let reply = json!({
                "jsonrpc":"2.0",
                "id":id,
                "result":{
                    "content":[{"type":"text","text":"Dispatcher MCP bridge is busy; retry this call."}],
                    "isError":true,
                    "structuredContent":{"code":"busy","retryable":true}
                }
            });
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        } else if let Some(reply) =
            response(state, project.as_ref(), message, &mut evidence_session)
        {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
    for worker in workers {
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("MCP request worker panicked"))?;
    }
    Ok(())
}
