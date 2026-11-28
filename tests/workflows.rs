use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn toolkit(state: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-toolkit"));
    cmd.arg("--state-dir")
        .arg(state)
        .env_remove("GOAL_LEDGER_DB")
        .env_remove("RESEARCH_RELAY_DB")
        .env_remove("RESEARCH_RELAY_EXPERIMENT_DB")
        .env_remove("RESEARCH_RELAY_PROFILE");
    cmd
}

#[test]
fn proof_projection_verifies_the_whole_pin_and_reuses_only_visible_lines() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let source = root.join("result.txt");
    std::fs::write(&source, "retained setup\nmeasured result\nsource limit\n").unwrap();
    let profile = root.join("reader.json");
    std::fs::write(&profile, r#"{"db":"research/evidence.sqlite3","root":"."}"#).unwrap();
    success(toolkit(root).arg("research").arg("--root").arg(root).args([
        "publish",
        "projection-finding",
        "--family",
        "fixture",
        "--topic",
        "projection",
        "--result",
        "Fixture result",
        "--ref",
        "result.txt#L1-L3",
    ]));
    let claims = profile.with_extension("claims.json");
    let projection = |lines| {
        json!({"projection-finding":[{
            "label":"Result", "refs":[{"pin":"result.txt#L1-L3", "lines":lines}]
        }]})
    };
    std::fs::write(&claims, projection(vec![[2, 2]]).to_string()).unwrap();
    let mut session = research_relay::EvidenceSession::default();
    let proof = session.proof(&profile, "projection").unwrap();
    assert!(proof.contains("[result.txt:2]") && proof.contains("2 | measured result"));
    assert!(!proof.contains("source limit"));
    assert!(!proof.contains("Use relay_read_source"));
    let compact = session
        .proof_with_options(&profile, "projection", true, true)
        .unwrap();
    assert!(compact.contains("[result.txt:2]\n2 | measured result"));
    let remaining = session
        .read(&profile, "projection", vec!["result.txt:2-3".into()])
        .unwrap();
    assert!(!remaining.contains("measured result"));
    assert!(remaining.contains("3 | source limit"));
    std::fs::write(&claims, projection(vec![[4, 4]]).to_string()).unwrap();
    assert!(
        session
            .proof(&profile, "projection")
            .unwrap_err()
            .to_string()
            .contains("invalid proof ranges")
    );
    std::fs::write(&claims, projection(vec![[1, 1], [3, 3]]).to_string()).unwrap();
    let gapped = session.proof(&profile, "projection").unwrap();
    assert!(gapped.contains("[result.txt:1-3]"));
    assert!(gapped.contains("1 | retained setup"));
    assert!(gapped.contains("3 | source limit"));
    assert!(!gapped.contains("2 | measured result"));
    assert!(gapped.contains("Some linked ranges include lines omitted here"));
    let literal = session
        .proof_with_layout(&profile, "projection", true, true, true)
        .unwrap();
    assert!(literal.contains("[result.txt lines 1-3](<"));
    assert!(literal.contains("1 | retained setup\n2 | measured result\n3 | source limit"));
    let seen = session
        .read(&profile, "projection", vec!["result.txt:2".into()])
        .unwrap();
    assert!(seen.contains("1 identical verified line already shown"));
    std::fs::write(&claims, projection(vec![[2, 2]]).to_string()).unwrap();
    std::fs::write(&source, "changed setup\nmeasured result\nsource limit\n").unwrap();
    assert!(
        session
            .proof(&profile, "projection")
            .unwrap_err()
            .to_string()
            .contains("evidence changed")
    );
}

#[test]
fn source_checks_and_continuations_preserve_the_selected_lines() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let profile = root.join("reader.json");
    let source = root.join("report.txt");
    let body: String = (1..=140)
        .map(|n| format!("original row {n} {}\n", "x".repeat(90)))
        .collect();
    std::fs::write(&source, &body).unwrap();
    std::fs::write(&profile, r#"{"db":"research/evidence.sqlite3","root":"."}"#).unwrap();
    success(toolkit(root).arg("research").arg("--root").arg(root).args([
        "publish",
        "source-finding",
        "--family",
        "fixture",
        "--topic",
        "source-topic",
        "--result",
        "Fixture result",
        "--ref",
        "report.txt#L2-L139",
    ]));
    let visible_lines = |text: &str| {
        text.lines()
            .filter_map(|line| {
                let (number, marker, content) =
                    if let Some((number, content)) = line.split_once(" | ") {
                        (number, '|', content)
                    } else if let Some((number, content)) = line.split_once(" ~ ") {
                        (number, '~', content)
                    } else {
                        return None;
                    };
                Some((number.parse::<usize>().ok()?, marker, content.to_owned()))
            })
            .collect::<Vec<_>>()
    };
    let exact_hit = research_relay::find_source(
        &profile,
        "source-topic",
        research_relay::SourceQuery {
            terms: vec!["ORIGINAL ROW 12".into()],
            citations: vec!["report.txt:10-14".into()],
            radius: 1,
            limit: 1,
            context: false,
        },
    )
    .unwrap();
    let expected_rows = [11, 12, 13]
        .into_iter()
        .map(|number| {
            (
                number,
                '|',
                format!("original row {number} {}", "x".repeat(90)),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(visible_lines(&exact_hit), expected_rows, "{exact_hit}");

    let pin_edge = research_relay::find_source(
        &profile,
        "source-topic",
        research_relay::SourceQuery {
            terms: vec!["original row 2 ".into()],
            citations: Vec::new(),
            radius: 3,
            limit: 12,
            context: false,
        },
    )
    .unwrap();
    assert_eq!(
        visible_lines(&pin_edge)
            .into_iter()
            .map(|(number, _, _)| number)
            .collect::<Vec<_>>(),
        [2, 3, 4],
        "{pin_edge}"
    );

    let explicit_edge = research_relay::find_source(
        &profile,
        "source-topic",
        research_relay::SourceQuery {
            terms: vec!["original row 40 ".into()],
            citations: vec!["report.txt:40-41".into()],
            radius: 2,
            limit: 1,
            context: false,
        },
    )
    .unwrap();
    assert_eq!(
        visible_lines(&explicit_edge)
            .into_iter()
            .map(|(number, _, _)| number)
            .collect::<Vec<_>>(),
        [40, 41],
        "{explicit_edge}"
    );

    let contextual_hit = research_relay::find_source(
        &profile,
        "source-topic",
        research_relay::SourceQuery {
            terms: vec!["ORIGINAL ROW 1 ".into()],
            citations: vec!["report.txt:1-2".into()],
            radius: 0,
            limit: 1,
            context: true,
        },
    )
    .unwrap();
    assert_eq!(
        visible_lines(&contextual_hit),
        vec![(1, '~', format!("original row 1 {}", "x".repeat(90)))],
        "{contextual_hit}"
    );

    let ranges = || vec!["report.txt:1-140".into(), "report.txt:35-94".into()];
    let confirmation =
        research_relay::check_citations(&profile, "source-topic", ranges(), true).unwrap();
    assert!(confirmation.contains("Verified source [report.txt lines 2–139]"));
    assert!(confirmation.contains("Neighboring context read [report.txt lines 1, 140]"));
    assert!(!confirmation.contains("original row"));
    assert!(research_relay::check_citations(&profile, "source-topic", ranges(), false).is_err());

    let mut session = research_relay::EvidenceSession::default();
    let mut offset = 0;
    let mut shown = Vec::new();
    for _ in 0..4 {
        let page = session
            .read_source(&profile, "source-topic", ranges(), true, Some(offset))
            .unwrap();
        assert!(page.len() < 8192);
        for line in page.lines() {
            if let Some((number, _)) = line.split_once(" | ").or_else(|| line.split_once(" ~ "))
                && let Ok(number) = number.parse::<usize>()
            {
                shown.push(number);
            }
        }
        let Some((_, next)) = page.rsplit_once("page_offset=") else {
            break;
        };
        let next: usize = next.trim_end().trim_end_matches('.').parse().unwrap();
        assert!(next > offset);
        offset = next;
    }
    assert!(offset > 0);
    assert_eq!(shown, (1..=140).collect::<Vec<_>>());

    let cursor_from_page = |page: &str| {
        page.lines().find_map(|line| {
            let arguments = line
                .strip_prefix("Continue with relay_read_source(")?
                .strip_suffix(')')?;
            let value: Value = serde_json::from_str(arguments).ok()?;
            let object = value.as_object()?;
            if object.len() != 1 || !object.contains_key("cursor") {
                return None;
            }
            value.get("cursor")?.as_str().map(str::to_owned)
        })
    };
    let append_source_rows = |page: &str, rows: &mut Vec<usize>| {
        assert!(page.len() < 8192);
        for line in page.lines() {
            let Some((number, text)) = line.split_once(" | ").or_else(|| line.split_once(" ~ "))
            else {
                continue;
            };
            let Ok(number) = number.parse::<usize>() else {
                continue;
            };
            assert!((1..=140).contains(&number));
            assert_eq!(text, format!("original row {number} {}", "x".repeat(90)));
            rows.push(number);
        }
    };

    // The same session has already read every selected line through the numeric
    // offset API. Cursor paging must still return the full raw request exactly once.
    let mut page_session = session;
    let mut page = page_session
        .read_source_page(&profile, "source-topic", ranges(), true, false)
        .unwrap();
    let mut paged_rows = Vec::new();
    let mut completed = false;
    for _ in 0..16 {
        append_source_rows(&page, &mut paged_rows);
        let Some(cursor) = cursor_from_page(&page) else {
            completed = true;
            break;
        };
        assert!(!cursor.is_empty());
        page = page_session.continue_source(&profile, &cursor).unwrap();
    }
    assert!(completed, "cursor paging did not finish within 16 pages");
    assert_eq!(paged_rows, (1..=140).collect::<Vec<_>>());
    assert!(page_session.continue_source(&profile, "").is_err());
    assert!(page_session.continue_source(&profile, "c999999").is_err());

    std::fs::write(
        profile.with_extension("claims.json"),
        json!({"source-finding":[{
            "label":"First checked line",
            "refs":[{"pin":"report.txt#L2-L139","lines":[[2,2]]}]
        }]})
        .to_string(),
    )
    .unwrap();
    let mut proof_session = research_relay::EvidenceSession::default();
    proof_session
        .proof_with_options(&profile, "source-topic", true, false)
        .unwrap();
    let first = proof_session
        .read_source_page(&profile, "source-topic", ranges(), true, true)
        .unwrap();
    assert!(first.len() < 3_000);
    let mut short_page_rows = Vec::new();
    append_source_rows(&first, &mut short_page_rows);
    let cursor = cursor_from_page(&first).expect("short first page should return a cursor");
    let mut rest = proof_session.continue_source(&profile, &cursor).unwrap();
    assert!(rest.len() > 3_000);
    for _ in 0..3 {
        append_source_rows(&rest, &mut short_page_rows);
        let Some(cursor) = cursor_from_page(&rest) else {
            break;
        };
        rest = proof_session.continue_source(&profile, &cursor).unwrap();
    }
    assert_eq!(
        short_page_rows,
        (1..=140).filter(|&number| number != 2).collect::<Vec<_>>()
    );

    let mut resume_session = research_relay::EvidenceSession::default();
    let first_page = resume_session
        .read_source_page(&profile, "source-topic", ranges(), true, false)
        .unwrap();
    let resume_cursor = cursor_from_page(&first_page).expect("first page should return a cursor");
    std::fs::write(&source, body.replace("original row 2 ", "changed row 2 ")).unwrap();
    assert!(research_relay::check_citations(&profile, "source-topic", ranges(), true).is_err());
    let stale_search = research_relay::find_source(
        &profile,
        "source-topic",
        research_relay::SourceQuery {
            terms: vec!["original row 2 ".into()],
            citations: Vec::new(),
            radius: 2,
            limit: 1,
            context: false,
        },
    )
    .unwrap_err();
    assert!(format!("{stale_search:#}").contains("evidence changed"));
    let error = resume_session
        .continue_source(&profile, &resume_cursor)
        .unwrap_err();
    assert!(format!("{error:#}").contains("evidence changed"));
}

fn success(cmd: &mut Command) -> String {
    let output = cmd.output().expect("command launched");
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 output")
}

#[test]
fn evidence_and_lineage_share_the_research_database() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::write(
        root.join("evidence.json"),
        "{\n  \"response\": 104.28737117193276\n}\n",
    )
    .unwrap();
    let research = || {
        let mut cmd = toolkit(root);
        cmd.arg("research").arg("--root").arg(root);
        cmd
    };
    success(research().args([
        "publish",
        "base",
        "--family",
        "fixture",
        "--topic",
        "demo",
        "--set",
        "load=5",
        "--result",
        "Baseline",
        "--ref",
        "evidence.json#/response",
    ]));
    success(research().args([
        "publish",
        "variant",
        "--base",
        "base",
        "--set",
        "cap=35",
        "--result",
        "Candidate",
        "--ref",
        "evidence.json#/response",
    ]));
    let proof: Value =
        serde_json::from_str(&success(research().args(["brief", "variant"]))).unwrap();
    assert_eq!(proof["settings"], json!({"cap":"35","load":"5"}));
    assert_eq!(proof["evidence"][0]["source_line"], 2);
    assert_eq!(proof["evidence"][0]["excerpt"], "104.28737117193276");
    success(research().args(["watch", "reader", "demo"]));
    assert!(success(research().args(["inbox", "reader"])).contains("variant"));
    success(research().args(["ack", "reader", "variant", "--decision", "compare"]));
    assert!(!success(research().args(["inbox", "reader"])).contains("variant"));

    let commit = |args: &[&str]| -> Value {
        serde_json::from_str(&success(research().args(["lineage", "commit"]).args(args))).unwrap()
    };
    let base = commit(&["--set", r#"{"geometry":27,"remanence":1.31}"#]);
    let id = base["id"].as_str().unwrap();
    let variant = commit(&[
        "--parent",
        id,
        "--set",
        r#"{"remanence":1.2707}"#,
        "--requires",
        "remanence",
    ]);
    let tip = variant["id"].as_str().unwrap();
    assert_eq!(
        variant,
        commit(&[
            "--parent",
            id,
            "--set",
            r#"{"remanence":1.2707}"#,
            "--requires",
            "remanence"
        ])
    );
    let onto = commit(&["--parent", id, "--set", r#"{"geometry":30}"#]);
    let onto = onto["id"].as_str().unwrap();
    let plan: Value = serde_json::from_str(&success(research().args([
        "lineage", "rebase", "--base", id, "--tip", tip, "--onto", onto, "--apply",
    ])))
    .unwrap();
    assert_eq!(plan["steps"][0]["status"], "rerun");
    let rebased = plan["tip"].as_str().unwrap();
    let setup: Value =
        serde_json::from_str(&success(research().args(["lineage", "checkout", rebased]))).unwrap();
    assert_eq!(setup["setup"], json!({"geometry":30,"remanence":1.2707}));
    success(research().args([
        "lineage",
        "record",
        rebased,
        "--verdict",
        "modeled",
        "--ref",
        "evidence.json#L2",
    ]));
    assert!(success(research().args(["lineage", "results", rebased])).contains("verified"));
    std::fs::write(root.join("evidence.json"), "{\n  \"response\": 90\n}\n").unwrap();
    let stale = research().args(["brief", "variant"]).output().unwrap();
    assert!(!stale.status.success());
    assert!(stale.stdout.is_empty());
    assert!(success(research().args(["lineage", "results", rebased])).contains("stale"));
}

#[test]
fn project_mode_discovers_existing_evidence_and_isolates_new_revisions() {
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    let existing = fixture.path().join("existing");
    let new = fixture.path().join("new");
    std::fs::create_dir(&existing).unwrap();
    std::fs::create_dir(&new).unwrap();
    let input = existing.join("deploy.toml");
    std::fs::write(&input, "workers = 8\np95_budget_ms = 120\n").unwrap();
    let outside = fixture.path().join("outside.txt");
    std::fs::write(&outside, "outside project\n").unwrap();

    let project = |root: &Path| {
        let mut cmd = toolkit(&state);
        cmd.arg("--project")
            .arg(root)
            .env("RESEARCH_RELAY_ROOT", fixture.path())
            .env("RESEARCH_RELAY_PROFILE", fixture.path().join("wrong.json"))
            .env("RESEARCH_RELAY_DB", fixture.path().join("wrong.sqlite3"))
            .env(
                "RESEARCH_RELAY_EXPERIMENT_DB",
                fixture.path().join("wrong.sqlite3"),
            );
        cmd
    };
    let publish = |id: &str, source: &str| {
        project(&existing)
            .args([
                "research",
                "publish",
                id,
                "--family",
                "deployment",
                "--topic",
                "runtime",
                "--result",
                "Worker pool decision",
                "--ref",
                source,
            ])
            .output()
            .unwrap()
    };
    let result = publish("deploy-workers", "deploy.toml#L1-L2");
    assert!(result.status.success(), "{:?}", result);
    assert!(publish("second-setting", "deploy.toml#L2").status.success());
    assert!(
        !publish("outside-setting", "../outside.txt#L1")
            .status
            .success()
    );
    assert!(
        !project(&existing)
            .args(["research", "find", "--root", "."])
            .output()
            .unwrap()
            .status
            .success()
    );

    let tool = |id: u64, name: &str, args: Value| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}});
    let session = |root: &Path, requests: &[Value]| -> Vec<Value> {
        let mut child = project(root)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for request in requests {
            writeln!(input, "{request}").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let search = tool(2, "relay_search", json!({"query":"worker pool"}));
    let proof = tool(3, "relay_prove_finding", json!({"id":"deploy-workers"}));
    let replies = session(
        &existing,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            search.clone(),
            proof.clone(),
            tool(4, "toolkit_dispatch", json!({"command":"status"})),
        ],
    );
    let tools = replies[0]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "relay_search"));
    assert!(!tools.iter().any(|tool| tool["name"] == "toolkit_dispatch"));
    assert_eq!(
        replies[1]["result"]["structuredContent"]["findings"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let cited = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(cited.contains("workers = 8") && cited.contains("deploy.toml"));
    assert_eq!(replies[3]["result"]["isError"], true);
    assert_eq!(
        std::fs::read_to_string(&input).unwrap(),
        "workers = 8\np95_budget_ms = 120\n"
    );

    let platform: Value = serde_json::from_str(&success(project(&new).arg("platform"))).unwrap();
    let new_db = Path::new(platform["research_db"].as_str().unwrap());
    let fresh = session(&new, &[search.clone()]);
    assert_eq!(
        fresh[0]["result"]["structuredContent"]["findings"],
        json!([])
    );
    assert!(!new_db.exists());
    let fresh = session(
        &new,
        &[
            tool(
                5,
                "experiment_commit",
                json!({"set":{"workers":8,"budget_ms":120}}),
            ),
            search,
        ],
    );
    let revision = fresh[0]["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap();
    assert_eq!(
        fresh[1]["result"]["structuredContent"]["findings"],
        json!([])
    );
    let result = success(project(&new).args(["research", "lineage", "checkout", revision]));
    assert!(result.contains("\"workers\":8"));
    assert!(
        !project(&existing)
            .args(["research", "lineage", "checkout", revision])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!fixture.path().join("wrong.sqlite3").exists());

    std::fs::write(input, "workers = 4\np95_budget_ms = 120\n").unwrap();
    let stale = session(&existing, &[proof]);
    assert_eq!(stale[0]["result"]["isError"], true);
    assert!(
        stale[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("evidence changed")
    );
}

#[test]
fn unified_mcp_exposes_ledger_and_runs_a_lease_operation() {
    let fixture = tempfile::tempdir().unwrap();
    let profile = fixture.path().join("profile.json");
    std::fs::write(&profile, r#"{"db":"research/evidence.sqlite3","root":"."}"#).unwrap();
    std::fs::write(fixture.path().join("result.txt"), "Measured result\n").unwrap();
    success(
        toolkit(fixture.path())
            .arg("research")
            .arg("--root")
            .arg(fixture.path())
            .args([
                "publish",
                "baseline",
                "--family",
                "demo",
                "--topic",
                "demo",
                "--result",
                "Fixture finding",
                "--ref",
                "result.txt#L1",
            ]),
    );
    let mut child = toolkit(fixture.path())
        .arg("mcp")
        .env("RESEARCH_RELAY_PROFILE", &profile)
        .env("RESEARCH_RELAY_ROOT", fixture.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"toolkit_lease","arguments":{"command":"create","args":["smoke","--ttl","1h"]}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"experiment_commit","arguments":{"set":{"ring_mm":27}}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"experiment_heads","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"demo","mode":"verify","pins":[1]}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"request_latest","arguments":{"session_id":"toolkit-smoke"}}}),
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"toolkit_dispatch","arguments":{"command":"wait","args":["1","--timeout-seconds=31"]}}}),
        json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"experiment_checkout","arguments":{}}}),
    ] {
        writeln!(input, "{request}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 9);
    for name in [
        "request_latest",
        "toolkit_dispatch",
        "experiment_heads",
        "relay_evidence",
    ] {
        assert!(
            replies[1]["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name),
            "{name}"
        );
    }
    let reply = &replies[2]["result"];
    assert_eq!(reply["isError"], false, "{reply}");
    let outcome: Value =
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    let path = Path::new(outcome["stdout"].as_str().unwrap().trim());
    assert!(path.is_dir());
    assert!(path.starts_with(fixture.path().canonicalize().unwrap()));
    let decode = |index: usize| -> Value {
        let result = &replies[index]["result"];
        assert_eq!(result["isError"], false, "{result}");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let commit = decode(3);
    assert!(commit["id"].is_string(), "{commit}");
    assert_eq!(replies[3]["result"]["structuredContent"], commit);
    let heads = decode(4);
    assert_eq!(heads["heads"][0]["id"], commit["id"]);
    assert_eq!(replies[4]["result"]["structuredContent"], heads);
    assert_eq!(decode(5), json!({"finding":"baseline","verified_pins":[1]}));
    assert_eq!(decode(6)["request"], Value::Null);
    assert_eq!(decode(6)["synchronized"], 0);
    assert_eq!(replies[7]["result"]["isError"], true);
    assert!(
        replies[7]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("MCP wait permits 0 to 30 seconds")
    );
    let failed = &replies[8]["result"];
    assert_eq!(failed["isError"], true);
    assert!(
        failed["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("revision")
    );
    assert_eq!(
        serde_json::from_str::<Value>(failed["content"][0]["text"].as_str().unwrap()).unwrap(),
        failed["structuredContent"]
    );
}

#[cfg(unix)]
#[test]
fn dispatcher_wait_keeps_native_ledger_reads_responsive_and_ordered() {
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};

    let python_available = Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !python_available {
        eprintln!("Skipping MCP concurrency fixture: python3 is unavailable");
        return;
    }

    let fixture = tempfile::tempdir().unwrap();
    let entered = fixture.path().join("dispatcher-wait-entered");
    let release = fixture.path().join("dispatcher-wait-release");
    let adapter = fixture.path().join("fake-dispatcher.py");
    let names = serde_json::to_string(&[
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
    ])
    .unwrap();
    let python_path =
        |path: &Path| serde_json::to_string(&path.to_string_lossy().into_owned()).unwrap();
    let script = r#"
import json
import sys
import time
from pathlib import Path

entered = Path(@ENTERED@)
release = Path(@RELEASE@)
request = json.load(sys.stdin)
if request.get("method") == "tools/list":
    print(json.dumps({"tools": [{"name": name, "inputSchema": {"type": "object"}} for name in @NAMES@]}))
elif request.get("method") == "tools/call" and request.get("params", {}).get("name") == "dispatcher_wait":
    entered.touch()
    deadline = time.monotonic() + 4
    while not release.exists() and time.monotonic() < deadline:
        time.sleep(0.005)
    print(json.dumps({"content": [{"type": "text", "text": "wait completed"}], "isError": False}))
else:
    print(json.dumps({"content": [{"type": "text", "text": "unexpected request"}], "isError": True}))
"#;
    let script = script
        .replace("@ENTERED@", &python_path(&entered))
        .replace("@RELEASE@", &python_path(&release))
        .replace("@NAMES@", &names);
    std::fs::write(&adapter, script).unwrap();

    let mut child = toolkit(fixture.path())
        .arg("mcp")
        .env("AGENT_DISPATCHER_ADAPTER", &adapter)
        .env("AGENT_TOOLKIT_PYTHON", "python3")
        .env_remove("RESEARCH_RELAY_ROOT")
        .env_remove("RESEARCH_RELAY_DISCOVERY_PROFILE")
        .env_remove("RESEARCH_RELAY_DISCOVERY_SCRIPT")
        .env_remove("RESEARCH_RELAY_DISCOVERY_RELAY")
        .env_remove("RESEARCH_RELAY_DISCOVERY_RECOVER")
        .env_remove("TMP_TTL_STATE_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let call = |id, name: &str, arguments| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}});
    let read_reply = |output: &mut BufReader<_>| {
        let mut line = String::new();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "MCP process closed stdout"
        );
        serde_json::from_str::<Value>(&line).unwrap()
    };

    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
    )
    .unwrap();
    input.flush().unwrap();
    let list = read_reply(&mut output);
    assert_eq!(list["id"], 1);
    let tool_names: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    let mut unique_names = tool_names.clone();
    unique_names.sort();
    unique_names.dedup();
    assert_eq!(
        tool_names.len(),
        unique_names.len(),
        "duplicate MCP tool name"
    );
    let dispatcher_names: Vec<&str> = tool_names
        .iter()
        .filter(|name| name.starts_with("dispatcher_"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        dispatcher_names,
        [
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
        ]
    );
    assert!(!tool_names.iter().any(|name| {
        matches!(
            name.as_str(),
            "dispatcher_run_exact_once" | "dispatcher_release_reservation_exact"
        )
    }));

    for (id, session_id) in [(2, "idle-first"), (3, "idle-second")] {
        writeln!(
            input,
            "{}",
            call(id, "request_latest", json!({"session_id":session_id}))
        )
        .unwrap();
    }
    input.flush().unwrap();
    assert_eq!(read_reply(&mut output)["id"], 2);
    assert_eq!(read_reply(&mut output)["id"], 3);

    writeln!(input, "{}", call(4, "dispatcher_wait", json!({}))).unwrap();
    input.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !entered.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        entered.exists(),
        "fake Dispatcher adapter did not receive wait"
    );

    writeln!(
        input,
        "{}",
        call(5, "request_latest", json!({"session_id":"during-wait"}))
    )
    .unwrap();
    input.flush().unwrap();
    let native = read_reply(&mut output);
    assert_eq!(native["id"], 5, "native Ledger read waited for Dispatcher");

    std::fs::write(&release, "release").unwrap();
    let dispatcher = read_reply(&mut output);
    assert_eq!(dispatcher["id"], 4);
    assert_eq!(dispatcher["result"]["isError"], false);
    drop(input);
    drop(output);
    assert!(child.wait().unwrap().success());
}

#[test]
fn comparison_claims_and_original_citations_recover_verified_lines_in_cli_and_mcp() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let archive = "{\n  \"floor\": 103.5,\n  \"candidate\": 104.25\n}\n";
    std::fs::write(root.join("archive.json"), archive).unwrap();
    std::fs::write(
        root.join("decision.txt"),
        "Context above\nMeasure the valley for the candidate\nRecommend the candidate after review\n",
    )
    .unwrap();
    let profile = root.join("reader.json");
    std::fs::write(&profile, r#"{"db":"research/evidence.sqlite3","root":"."}"#).unwrap();
    let comparisons_path = profile.with_extension("comparisons.json");
    let comparison = json!({
        "sources": {
            "A": {
                "path": "archive.json",
                "sha256": "fe0316945cadc0609f18a4a080249ed9a3c083ebd9628ee77c0067bb2ec9c56a"
            }
        },
        "floor": "A#/floor",
        "matched_controls": {},
        "cases": {"candidate": {"response": "A#/candidate"}},
        "selection": {
            "case": "candidate",
            "criterion": "decision.txt#L2",
            "measurement": "decision.txt#L3"
        }
    });
    let write_comparison = |spec: &Value| {
        std::fs::write(
            &comparisons_path,
            json!({"fixture-finding": spec}).to_string(),
        )
        .unwrap();
    };
    write_comparison(&comparison);
    success(toolkit(root).arg("research").arg("--root").arg(root).args([
        "publish",
        "fixture-finding",
        "--family",
        "fixture",
        "--topic",
        "citation-fixture",
        "--result",
        "Fixture comparison",
        "--ref",
        "archive.json#/candidate",
        "--decision-ref",
        "decision.txt#L2",
        "--decision-ref",
        "decision.txt#L3",
    ]));

    let recover = |citations: &str| {
        let mut command = toolkit(root);
        command.arg("research").arg("recover").arg(&profile).args([
            "--topic",
            "citation-fixture",
            "--original",
        ]);
        if !citations.is_empty() {
            command.args(citations.split_whitespace());
        }
        command.output().unwrap()
    };
    let output = recover("A:2-3,A:3");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("archive.json\n2 |   \"floor\": 103.5,\n3 |   \"candidate\": 104.25"),
        "{text}"
    );
    assert_eq!(text.matches("3 |   \"candidate\": 104.25").count(), 1);
    let separate = recover("A:2 A:3");
    assert!(separate.status.success());
    assert_eq!(String::from_utf8(separate.stdout).unwrap(), text);
    let by_path = recover("archive.json:2-3");
    assert!(by_path.status.success());
    assert_eq!(String::from_utf8(by_path.stdout).unwrap(), text);
    let default = recover("");
    assert!(default.status.success());
    let default = String::from_utf8(default.stdout).unwrap();
    assert!(default.starts_with(text.trim_end()));
    assert!(default.ends_with(
        "decision.txt\n2 | Measure the valley for the candidate\n3 | Recommend the candidate after review\n\n"
    ));

    let recover_claims = || {
        toolkit(root)
            .arg("research")
            .arg("recover")
            .arg(&profile)
            .args(["--topic", "citation-fixture", "--comparison", "--claims"])
            .output()
            .unwrap()
    };
    let claims = recover_claims();
    assert!(
        claims.status.success(),
        "{}",
        String::from_utf8_lossy(&claims.stderr)
    );
    let claims_text = String::from_utf8(claims.stdout).unwrap();
    let claims_lower = claims_text.to_lowercase();
    assert!(claims_lower.contains("candidate"), "{claims_text}");
    assert!(claims_text.contains("104.25"), "{claims_text}");
    assert!(
        claims_text.contains("[S2:2](<decision.txt:2>)\nMeasure the valley for the candidate"),
        "{claims_text}"
    );
    assert!(
        claims_text.contains("[S2:3](<decision.txt:3>)\nRecommend the candidate after review"),
        "{claims_text}"
    );
    assert!(
        claims_text.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields.next().is_some_and(|alias| {
                !alias.is_empty()
                    && fields.next() == Some("decision.txt:2-3")
                    && fields.next().is_none()
            })
        }),
        "{claims_text}"
    );

    let source_lines = toolkit(root)
        .arg("research")
        .arg("recover")
        .arg(&profile)
        .args([
            "--topic",
            "citation-fixture",
            "--comparison",
            "--claims",
            "--source-lines",
        ])
        .output()
        .unwrap();
    assert!(
        source_lines.status.success(),
        "{}",
        String::from_utf8_lossy(&source_lines.stderr)
    );
    let source_lines_text = String::from_utf8(source_lines.stdout).unwrap();
    assert!(
        source_lines_text.starts_with(claims_text.trim_end()),
        "{source_lines_text}"
    );
    let witnesses = source_lines_text
        .split_once("Verified original report lines")
        .expect("verified original report lines section")
        .1;
    assert!(
        witnesses.contains("archive.json\n2 |   \"floor\": 103.5,\n3 |   \"candidate\": 104.25"),
        "{witnesses}"
    );
    assert!(
        !witnesses.contains("decision.txt")
            && !witnesses.contains("Measure the valley for the candidate")
            && !witnesses.contains("Recommend the candidate after review"),
        "decision lines are already quoted in the claims: {witnesses}"
    );

    let replay = toolkit(root)
        .arg("research")
        .arg("recover")
        .arg(&profile)
        .args([
            "--topic",
            "citation-fixture",
            "--comparison",
            "--claims",
            "--original",
        ])
        .output()
        .unwrap();
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    assert_eq!(
        String::from_utf8(replay.stdout).unwrap().trim_end(),
        default.trim_end()
    );

    let contextual_recover = |context: bool| {
        let mut command = toolkit(root);
        command.arg("research").arg("recover").arg(&profile).args([
            "--topic",
            "citation-fixture",
            "--original",
            "S2:1-3",
        ]);
        if context {
            command.arg("--context");
        }
        command.output().unwrap()
    };
    let contextual = contextual_recover(true);
    assert!(
        contextual.status.success(),
        "{}",
        String::from_utf8_lossy(&contextual.stderr)
    );
    let contextual_text = String::from_utf8(contextual.stdout).unwrap();
    assert!(
        contextual_text.starts_with("Source root: "),
        "{contextual_text}"
    );
    assert!(
        contextual_text.contains(
            "| verified source line   ~ neighboring original line outside the verified pins\n"
        ),
        "{contextual_text}"
    );
    assert!(
        contextual_text.trim_end().ends_with(
            "\nS2 decision.txt\n1 ~ Context above\n2 | Measure the valley for the candidate\n3 | Recommend the candidate after review"
        ),
        "{contextual_text}"
    );
    assert!(
        !contextual_recover(false).status.success(),
        "out-of-pin original lines unexpectedly succeeded without --context"
    );

    let mut invalid = comparison.clone();
    invalid["selection"]["criterion"] = json!("archive.json#/candidate");
    write_comparison(&invalid);
    assert!(
        !recover_claims().status.success(),
        "selection referencing a non-decision pin unexpectedly succeeded"
    );
    invalid = comparison.clone();
    invalid["selection"]["case"] = json!("unknown-case");
    write_comparison(&invalid);
    assert!(
        !recover_claims().status.success(),
        "selection referencing an unknown case unexpectedly succeeded"
    );
    write_comparison(&comparison);

    for invalid in ["Z:2", "A:2-x", "A:5", "S2:1-2"] {
        let failed = recover(invalid);
        assert!(!failed.status.success(), "{invalid} unexpectedly succeeded");
    }

    let mut child = toolkit(root)
        .arg("mcp")
        .env("RESEARCH_RELAY_PROFILE", &profile)
        .env("RESEARCH_RELAY_ROOT", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"claims"}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:2-3"]}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["Z:2"]}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:5"]}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original"}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-3"]}}}),
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-3"],"context":true}}}),
        json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"claims","context":true}}}),
        json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"verify","context":true}}}),
        json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"claims","source_lines":true}}}),
        json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","source_lines":true}}}),
        json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"witness"}}}),
        json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["A:2-3"]}}}),
        json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture"}}}),
        json!({"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["A:1-3","S2:1-2"]}}}),
        json!({"jsonrpc":"2.0","id":17,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:2-3"],"context":true}}}),
        json!({"jsonrpc":"2.0","id":18,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","replay":true}}}),
        json!({"jsonrpc":"2.0","id":19,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["cited"]}}}),
        json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["setup","decision","A:1"]}}}),
        json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["cases"]}}}),
        json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof"}}}),
        json!({"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["S2:1-2"],"context":true}}}),
        json!({"jsonrpc":"2.0","id":24,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["decision.txt:2"],"reuse":true}}}),
        json!({"jsonrpc":"2.0","id":25,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["decision.txt:2"]}}}),
        json!({"jsonrpc":"2.0","id":26,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","reuse":true}}}),
        json!({"jsonrpc":"2.0","id":27,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:3"]}}}),
        json!({"jsonrpc":"2.0","id":28,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:3"]}}}),
        json!({"jsonrpc":"2.0","id":29,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:3"],"reuse":false}}}),
        json!({"jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof"}}}),
        json!({"jsonrpc":"2.0","id":31,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:3"]}}}),
        json!({"jsonrpc":"2.0","id":32,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:3"]}}}),
        json!({"jsonrpc":"2.0","id":33,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","reuse":true}}}),
        json!({"jsonrpc":"2.0","id":34,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-2"]}}}),
        json!({"jsonrpc":"2.0","id":35,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-2"],"context":false,"reuse":false}}}),
        json!({"jsonrpc":"2.0","id":36,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-2"],"reuse":false}}}),
        json!({"jsonrpc":"2.0","id":37,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"verify","citations":["S2:1-2"],"reuse":true}}}),
        json!({"jsonrpc":"2.0","id":38,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["S2:1-2"],"context":true,"verify_only":true}}}),
        json!({"jsonrpc":"2.0","id":39,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","compact":true}}}),
        json!({"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"relay_find_source","arguments":{"topic":"citation-fixture","terms":["candidate"],"citations":["A:3"],"radius":0,"limit":1,"context":false}}}),
        json!({"jsonrpc":"2.0","id":41,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","literal":true,"reuse":true}}}),
        json!({"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["A:3"]}}}),
        json!({"jsonrpc":"2.0","id":43,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:3"],"reuse":false,"literal":true,"compact":true}}}),
        json!({"jsonrpc":"2.0","id":44,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"verify","citations":["S2:1-2"],"context":true,"literal":true,"compact":true}}}),
        json!({"jsonrpc":"2.0","id":45,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","literal":true,"compact":true,"reuse":true}}}),
        json!({"jsonrpc":"2.0","id":46,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-2"]}}}),
        json!({"jsonrpc":"2.0","id":47,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-2"],"context":true}}}),
        json!({"jsonrpc":"2.0","id":48,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["S2:1-2"],"reuse":false}}}),
        json!({"jsonrpc":"2.0","id":49,"method":"tools/call","params":{"name":"relay_find_source","arguments":{"topic":"citation-fixture","terms":["candidate"],"citations":["A:3"],"radius":0}}}),
        json!({"jsonrpc":"2.0","id":50,"method":"tools/call","params":{"name":"relay_find_source","arguments":{"topic":"citation-fixture","terms":["candidate"],"citations":["A:3"],"radius":0,"reuse":false}}}),
        json!({"jsonrpc":"2.0","id":51,"method":"tools/call","params":{"name":"relay_find_source","arguments":{"topic":"citation-fixture","terms":["{"],"citations":["A:1"],"radius":0}}}),
        json!({"jsonrpc":"2.0","id":52,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["A:1"]}}}),
        json!({"jsonrpc":"2.0","id":53,"method":"tools/call","params":{"name":"relay_find_source","arguments":{"topic":"citation-fixture","terms":["{","candidate"],"citations":["A:1","A:3"],"radius":0}}}),
        json!({"jsonrpc":"2.0","id":54,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","literal":true,"compact":true,"reuse":true}}}),
        json!({"jsonrpc":"2.0","id":55,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"verify","citations":["A:3","S2:2"],"cover_proof":true,"literal":true,"compact":true}}}),
        json!({"jsonrpc":"2.0","id":56,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"verify","citations":["A:3"],"cover_proof":true,"literal":true,"compact":true}}}),
        json!({"jsonrpc":"2.0","id":57,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"verify","citations":["A:2-3","S2:2","S2:3"],"cover_proof":true,"literal":true,"compact":true}}}),
        json!({"jsonrpc":"2.0","id":58,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","reuse":true}}}),
        json!({"jsonrpc":"2.0","id":59,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"original","citations":["A:1-4","S2:1-3"],"context":true}}}),
        json!({"jsonrpc":"2.0","id":60,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["A:3","S2:2"]}}}),
        json!({"jsonrpc":"2.0","id":61,"method":"tools/call","params":{"name":"relay_read_source","arguments":{"topic":"citation-fixture","citations":["A:3"]}}}),
        json!({"jsonrpc":"2.0","id":62,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","literal":true,"compact":true,"reuse":true}}}),
        json!({"jsonrpc":"2.0","id":63,"method":"tools/call","params":{"name":"relay_evidence","arguments":{"topic":"citation-fixture","mode":"proof","literal":true,"compact":true,"reuse":false}}}),
    ] {
        writeln!(input, "{request}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let claims_reply = &replies[1]["result"];
    assert_eq!(claims_reply["isError"], false, "{claims_reply}");
    let mcp_claims = claims_reply["content"][0]["text"].as_str().unwrap();
    assert_eq!(mcp_claims.trim_end(), claims_text.trim_end());
    let reply = &replies[2]["result"];
    assert_eq!(reply["isError"], false, "{reply}");
    let mcp_text = reply["content"][0]["text"].as_str().unwrap();
    let cli_text = String::from_utf8(recover("A:2-3").stdout).unwrap();
    assert_eq!(mcp_text.trim_end(), cli_text.trim_end());
    assert_eq!(replies[3]["result"]["isError"], true);
    assert_eq!(replies[4]["result"]["isError"], true);
    assert_eq!(
        replies[5]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .trim_end(),
        default.trim_end()
    );
    assert_eq!(replies[6]["result"]["isError"], true);
    let contextual_reply = &replies[7]["result"];
    assert_eq!(contextual_reply["isError"], false, "{contextual_reply}");
    assert_eq!(
        contextual_reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .trim_end(),
        contextual_text.trim_end()
    );
    assert_eq!(replies[8]["result"]["isError"], true);
    assert_eq!(replies[9]["result"]["isError"], true);
    let mcp_source_lines_reply = &replies[10]["result"];
    assert_eq!(
        mcp_source_lines_reply["isError"], false,
        "{mcp_source_lines_reply}"
    );
    assert_eq!(
        mcp_source_lines_reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .trim_end(),
        source_lines_text.trim_end()
    );
    assert_eq!(replies[11]["result"]["isError"], true);
    let witness = success(
        toolkit(root)
            .arg("research")
            .arg("recover")
            .arg(&profile)
            .args(["--topic", "citation-fixture", "--comparison", "--witness"]),
    );
    assert_eq!(witness.matches("104.25").count(), 1, "{witness}");
    assert!(witness.contains("candidate A:3 pass"), "{witness}");
    assert!(
        witness.contains("S2 decision.txt\n2 | Measure the valley")
            && witness.contains("Measured selection criterion for candidate S2:2"),
        "{witness}"
    );
    let mcp_witness = &replies[12]["result"];
    assert_eq!(mcp_witness["isError"], false, "{mcp_witness}");
    assert_eq!(
        mcp_witness["content"][0]["text"]
            .as_str()
            .unwrap()
            .trim_end(),
        witness.trim_end()
    );
    let source_result = |index: usize| {
        let result = &replies[index]["result"];
        assert_eq!(result["isError"], false, "{result}");
        result["content"][0]["text"].as_str().unwrap()
    };
    let proof = success(
        toolkit(root)
            .arg("research")
            .arg("recover")
            .arg(&profile)
            .args(["--topic", "citation-fixture", "--comparison", "--proof"]),
    );
    assert_eq!(source_result(21).trim_end(), proof.trim_end());
    let source_root = root
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    let source_root = source_root.strip_prefix("//?/").unwrap_or(&source_root);
    let source_path = |name| format!("{source_root}/{name}");
    let archive_path = source_path("archive.json");
    let decision_path = source_path("decision.txt");
    assert!(proof.contains(&format!("104.25 (pass) [A:3](<{archive_path}:3>)")));
    assert!(proof.contains("Recommend the candidate after review ["));
    assert!(proof.contains(&format!("](<{decision_path}:3>)")));
    assert!(source_result(22).contains("1 ~ Context above"));
    assert!(source_result(22).contains("2 | Measure the valley for the candidate"));
    assert!(source_result(23).contains("1 identical verified line already shown"));
    assert!(!source_result(23).contains("Measure the valley"));
    assert!(source_result(24).contains("2 | Measure the valley for the candidate"));
    assert!(source_result(25).contains("Use reuse=false"));
    assert!(source_result(26).contains("3 |   \"candidate\": 104.25"));
    assert!(source_result(27).contains("1 identical verified line already shown"));
    assert!(source_result(27).contains("Rechecked locations: A:3"));
    assert!(!source_result(27).contains("104.25"));
    assert!(source_result(28).contains("3 |   \"candidate\": 104.25"));
    assert_eq!(source_result(30), source_result(31));
    assert!(source_result(31).contains("3 |   \"candidate\": 104.25"));
    assert!(source_result(33).contains("1 ~ Context above"));
    assert_eq!(replies[34]["result"]["isError"], true);
    assert!(source_result(35).contains("1 ~ Context above"));
    assert!(source_result(35).contains("2 | Measure the valley for the candidate"));
    assert!(source_result(36).contains("Verified source [S2:2]"));
    assert!(source_result(36).contains("Neighboring context read [S2:1]"));
    assert!(!source_result(36).contains("Measure the valley"));
    assert_eq!(source_result(36), source_result(37));
    let compact = source_result(38);
    assert!(compact.contains("\nA [archive.json lines "));
    assert!(compact.contains(&format!("](<{archive_path}:")));
    assert!(compact.contains("104.25 (pass) [A:3]"));
    assert!(compact.contains("Recommend the candidate after review"));
    assert_eq!(compact.matches("[archive.json lines ").count(), 1);
    assert_eq!(compact.matches("[decision.txt lines ").count(), 1);
    let literal = source_result(40);
    assert!(literal.starts_with("Original source excerpts. | marks verified lines.\n"));
    assert!(literal.contains(&format!(
        "A [archive.json lines 3](<{archive_path}:3>)\n[A:3]\n3 |   \"candidate\": 104.25"
    )));
    assert!(source_result(41).contains("1 identical verified line already shown"));
    assert!(!source_result(41).contains("104.25"));
    assert_eq!(source_result(42), source_result(28));
    assert_eq!(source_result(43), source_result(36));
    let grouped = source_result(44);
    assert!(grouped.contains("A [archive.json lines "));
    assert_eq!(grouped.matches(&format!("](<{archive_path}:")).count(), 1);
    assert!(grouped.contains("verified proof rows already shown in this connection"));
    assert!(!grouped.contains("3 |   \"candidate\": 104.25"));
    assert!(source_result(45).contains("1 line outside the verified pins"));
    assert!(!source_result(45).contains("Context above"));
    assert!(source_result(46).contains("1 ~ Context above"));
    assert_eq!(source_result(47), source_result(35));
    assert!(source_result(48).contains("archive.json:3"));
    assert!(source_result(48).contains("already shown"));
    assert!(!source_result(48).contains("104.25"));
    assert!(source_result(49).contains("3 |   \"candidate\": 104.25"));
    assert!(source_result(50).contains("1 | {"));
    assert!(source_result(51).contains("1 identical verified line already shown"));
    assert!(source_result(52).contains("[archive.json lines 1, 3]"));
    assert!(!source_result(52).contains("104.25"));
    let proof_for_coverage = source_result(53);
    assert!(
        proof_for_coverage.contains("A [archive.json lines 2, 3]"),
        "{proof_for_coverage}"
    );
    assert!(
        proof_for_coverage.contains("decision.txt"),
        "{proof_for_coverage}"
    );
    let partial_proof = source_result(54);
    assert!(
        partial_proof.contains("Proof ranges missing from these citations"),
        "{partial_proof}"
    );
    let missing = partial_proof
        .split_once("Proof ranges missing from these citations\n")
        .unwrap()
        .1
        .trim();
    let expected = format!(
        "[archive.json lines 2](<{archive_path}:2>)\n[decision.txt lines 3](<{decision_path}:3>)"
    );
    assert_eq!(missing, expected.as_str());
    let omitted_decisions = source_result(55);
    assert!(
        omitted_decisions.contains("Proof ranges missing from these citations"),
        "{omitted_decisions}"
    );
    let missing = omitted_decisions
        .split_once("Proof ranges missing from these citations\n")
        .unwrap()
        .1
        .trim();
    let expected = format!(
        "[archive.json lines 2](<{archive_path}:2>)\n[decision.txt lines 2-3](<{decision_path}:2>)"
    );
    assert_eq!(missing, expected.as_str());
    let complete = source_result(56);
    assert!(
        complete.contains("Citations cover the preceding proof."),
        "{complete}"
    );
    let preferred = source_result(58);
    let start_of_archive = preferred.find("1 | {").unwrap();
    assert!(
        preferred.find("3 |   \"candidate\": 104.25").unwrap() < start_of_archive,
        "{preferred}"
    );
    assert!(
        preferred.find("2 | Measure the valley").unwrap() < start_of_archive,
        "{preferred}"
    );
    assert!(preferred.contains("1 ~ Context above"));
    let recheck = source_result(59);
    assert!(recheck.contains(&format!("A [archive.json lines 3](<{archive_path}:3>)")));
    assert!(recheck.contains(&format!("S2 [decision.txt lines 2](<{decision_path}:2>)")));
    let (_, gaps) = recheck
        .split_once("Proof ranges outside this request\n")
        .unwrap();
    assert_eq!(
        gaps.trim(),
        format!(
            "[archive.json lines 2](<{archive_path}:2>)\n[decision.txt lines 3](<{decision_path}:3>)"
        )
    );
    assert!(!source_result(60).contains("Proof ranges outside this request"));
    let repeated_literal = source_result(61);
    assert!(repeated_literal.contains("verified proof rows already shown in this connection"));
    assert!(repeated_literal.contains("A [archive.json lines 2, 3]"));
    assert!(!repeated_literal.contains("3 |   \"candidate\": 104.25"));
    assert!(source_result(62).contains("3 |   \"candidate\": 104.25"));
    let mcp_search = source_result(39);
    assert!(mcp_search.contains("archive.json:3"), "{mcp_search}");
    assert!(
        mcp_search.contains("3 |   \"candidate\": 104.25"),
        "{mcp_search}"
    );
    let before_opening = source_result(13);
    assert!(before_opening.contains("3 |   \"candidate\": 104.25"));
    assert_eq!(source_result(14).trim_end(), witness.trim_end());
    let new_lines = source_result(15);
    assert!(new_lines.contains("1 | {"), "{new_lines}");
    assert!(!new_lines.contains("Context above"), "{new_lines}");
    assert!(
        new_lines.contains("1 line outside the verified pins"),
        "{new_lines}"
    );
    assert!(!new_lines.contains("104.25"), "{new_lines}");
    assert!(
        new_lines.contains("3 identical verified lines already shown"),
        "{new_lines}"
    );
    assert!(source_result(16).ends_with(before_opening.split_once("\n\n").unwrap().1));
    assert_eq!(replies[17]["result"]["isError"], true);
    assert!(source_result(18).contains("4 identical verified lines already shown"));
    assert!(source_result(19).contains("4 identical verified lines already shown"));
    assert!(!source_result(19).contains("1 | {"));
    assert!(source_result(20).contains("\"candidate\": 104.25"));
    assert!(!source_result(20).contains("\"floor\""));

    let mut session = research_relay::EvidenceSession::default();
    session
        .read(&profile, "citation-fixture", Vec::new())
        .unwrap();

    let mut delta = research_relay::EvidenceSession::default();
    delta.proof(&profile, "citation-fixture").unwrap();
    assert!(
        delta
            .read(
                &profile,
                "citation-fixture",
                vec!["A:1".into(), "A:999".into()]
            )
            .is_err()
    );
    assert!(
        delta
            .read(&profile, "citation-fixture", vec!["A:1".into()])
            .unwrap()
            .contains("1 | {")
    );
    assert!(
        delta
            .read(&profile, "citation-fixture", vec!["A:1".into()])
            .unwrap()
            .contains("1 identical verified line already shown")
    );

    std::fs::write(
        root.join("archive.json"),
        archive.replace("104.25", "104.26"),
    )
    .unwrap();
    let stale = recover("A:2-3");
    assert!(
        !stale.status.success(),
        "changed source unexpectedly verified"
    );
    assert!(
        session
            .read(&profile, "citation-fixture", vec!["A:2-3".into()])
            .is_err()
    );

    let plain_proof = || {
        research_relay::recover_topic(
            &profile,
            "citation-fixture",
            "proof",
            Vec::new(),
            Vec::new(),
            false,
            false,
        )
    };
    std::fs::write(&comparisons_path, "[]").unwrap();
    assert!(
        plain_proof().is_err(),
        "invalid comparison file was ignored"
    );
    std::fs::remove_file(&comparisons_path).unwrap();
    assert!(plain_proof().is_err(), "changed pin unexpectedly verified");
    std::fs::write(root.join("archive.json"), archive).unwrap();
    let literal = plain_proof().unwrap();
    let literal_cli = success(
        toolkit(root)
            .arg("research")
            .arg("recover")
            .arg(&profile)
            .args(["--topic", "citation-fixture", "--proof"]),
    );
    assert_eq!(literal.trim_end(), literal_cli.trim_end());
    assert!(literal.contains(&format!("[archive.json:3](<{archive_path}:3>)\n104.25")));
    assert!(literal.contains(&format!(
        "[decision.txt:2](<{decision_path}:2>)\nMeasure the valley"
    )));
    assert!(!literal.contains("Fixture comparison"));
    std::fs::write(
        profile.with_extension("sections.json"),
        json!({"fixture-finding":{"Fixture decision":{"decision.txt#L2":"Measurement source"}}})
            .to_string(),
    )
    .unwrap();
    let grouped = plain_proof().unwrap();
    assert!(grouped.contains("Fixture decision\n\nMeasurement source [decision.txt:2]"));
    assert!(grouped.contains("\n2 | Measure the valley for the candidate"));
    assert!(grouped.contains("Other pinned evidence"));

    let mut pinned = research_relay::EvidenceSession::default();
    assert_eq!(pinned.proof(&profile, "citation-fixture").unwrap(), grouped);
    let decision_lines = || vec!["decision.txt:1-2".into()];
    let checked_range = pinned
        .read(&profile, "citation-fixture", decision_lines())
        .unwrap();
    assert!(checked_range.contains("1 line outside the verified pins"));
    assert!(checked_range.contains("1 identical verified line"));
    assert!(!checked_range.contains("Context above"));
    assert!(!checked_range.contains("Measure the valley"));
    let checked_context = pinned
        .read_with_context(&profile, "citation-fixture", decision_lines(), true)
        .unwrap();
    assert!(checked_context.contains("1 ~ Context above"));
    assert!(checked_context.contains("1 identical verified line"));
    assert!(!checked_context.contains("Measure the valley"));
    let context_replay = pinned
        .read_with_context(&profile, "citation-fixture", decision_lines(), true)
        .unwrap();
    assert!(context_replay.contains("1 unchanged neighboring line already shown"));
    assert!(!context_replay.contains("Context above"));

    let decision = std::fs::read_to_string(root.join("decision.txt")).unwrap();
    std::fs::write(
        root.join("decision.txt"),
        decision.replace("Context above", "Changed context"),
    )
    .unwrap();
    let changed_context = pinned
        .read_with_context(&profile, "citation-fixture", decision_lines(), true)
        .unwrap();
    assert!(changed_context.contains("1 ~ Changed context"));
    assert!(changed_context.contains("1 identical verified line"));
    assert!(!changed_context.contains("unchanged neighboring"));
    std::fs::write(root.join("unregistered.txt"), "unrelated project text\n").unwrap();
    assert!(
        pinned
            .read_with_context(
                &profile,
                "citation-fixture",
                vec!["unregistered.txt:1".into()],
                true,
            )
            .is_err()
    );
    let checked = pinned
        .read(&profile, "citation-fixture", vec!["cited".into()])
        .unwrap();
    assert!(checked.contains("Reverified 3 unchanged pins"));
    assert!(!checked.contains("104.25"));
    std::fs::write(
        root.join("archive.json"),
        archive.replace("104.25", "104.26"),
    )
    .unwrap();
    assert!(
        pinned
            .read(&profile, "citation-fixture", vec!["cited".into()])
            .is_err()
    );
    assert!(
        pinned
            .read_with_context(
                &profile,
                "citation-fixture",
                vec!["archive.json:2-3".into()],
                true,
            )
            .is_err()
    );
}
