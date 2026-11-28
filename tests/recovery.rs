use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn project(root: &Path, state: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-toolkit"));
    cmd.arg("--state-dir").arg(state).arg("--project").arg(root);
    cmd
}

fn research(root: &Path, state: &Path, args: &[&str]) -> String {
    let output = project(root, state)
        .arg("research")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    String::from_utf8(output.stdout).unwrap()
}

fn call(root: &Path, state: &Path, name: &str, arguments: Value) -> Value {
    let mut child = project(root, state)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.as_mut().unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
               "params":{"name":name,"arguments":arguments}})
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output);
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"].clone()
}

fn commit(root: &Path, state: &Path, args: &[&str]) -> String {
    let mut command = vec!["lineage", "commit"];
    command.extend(args);
    serde_json::from_str::<Value>(&research(root, state, &command)).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn recovery_batches_citations_and_exposes_measured_ancestors_of_a_proposal() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let state = root.join("state");
    for (path, line) in [
        ("geometry.txt", "Geometry clears the fixed support."),
        ("pressure.txt", "Pressure is equivalent in the fixed setup."),
        ("retention.txt", "Original retention source."),
    ] {
        std::fs::write(root.join(path), format!("{line}\n")).unwrap();
        research(
            root,
            &state,
            &[
                "publish",
                path,
                "--family",
                "fixture",
                "--topic",
                path,
                "--result",
                line,
                "--ref",
                &format!("{path}#L1"),
            ],
        );
    }
    let baseline = commit(root, &state, &["--set", r#"{"workers":8,"limit":120}"#]);
    research(
        root,
        &state,
        &[
            "lineage",
            "record",
            &baseline,
            "--verdict",
            "control measured",
            "--ref",
            "geometry.txt#L1",
        ],
    );
    let candidate = commit(
        root,
        &state,
        &["--parent", &baseline, "--set", r#"{"workers":4}"#],
    );
    let long_metrics = json!({"wide_log":"z".repeat(4_000),"pressure_mm3":1078}).to_string();
    research(
        root,
        &state,
        &[
            "lineage",
            "record",
            &candidate,
            "--verdict",
            "candidate measured",
            "--metrics",
            &long_metrics,
            "--ref",
            "pressure.txt#L1",
        ],
    );
    commit(
        root,
        &state,
        &[
            "--parent",
            &candidate,
            "--set",
            r#"{"next_check":"refit a separate support"}"#,
        ],
    );
    std::fs::write(root.join("retention.txt"), "Replacement retention text.\n").unwrap();

    let result = call(
        root,
        &state,
        "relay_recover",
        json!({"queries":["geometry", "pressure", "retention"]}),
    );
    assert_eq!(result["isError"], false, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Geometry clears the fixed support."),
        "{text}"
    );
    assert!(
        text.contains("Pressure is equivalent in the fixed setup."),
        "{text}"
    );
    assert!(
        text.contains("geometry.txt") && text.contains("pressure.txt"),
        "{text}"
    );
    assert!(
        text.contains("evidence changed") && !text.contains("Replacement retention text."),
        "{text}"
    );
    assert!(text.contains("refit a separate support"), "{text}");
    assert!(
        text.contains("control measured") && text.contains("candidate measured"),
        "{text}"
    );
    assert!(text.len() <= 12 * 1024);
}

#[test]
fn standalone_discovery_groups_sources_and_keeps_negative_and_stale_evidence() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let state = root.join("state");
    std::fs::write(
        root.join("checks.txt"),
        "Large dataset took 22 ms.\nSmall dataset took 15 ms.\nInput validation failed.\nQueue order matched before restart.\n",
    )
    .unwrap();
    std::fs::write(root.join("stale.txt"), "Evidence to be replaced.\n").unwrap();
    for (id, label, reference) in [
        ("check-large", "Large dataset timing", "checks.txt#L1"),
        ("check-small", "Small dataset timing", "checks.txt#L2"),
        (
            "check-safety",
            "Input validation for the dataset",
            "checks.txt#L3",
        ),
        ("check-stale", "Older dataset validation", "stale.txt#L1"),
    ] {
        research(
            root,
            &state,
            &[
                "publish", id, "--family", "dataset", "--result", label, "--ref", reference,
            ],
        );
    }
    std::fs::write(root.join("stale.txt"), "Replacement content.\n").unwrap();
    let result = call(
        root,
        &state,
        "relay_discover",
        json!({"question":"Compare the datasets, their timing, and input validation."}),
    );
    assert_eq!(result["isError"], false, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Large dataset took 22 ms."), "{text}");
    assert!(text.contains("Small dataset took 15 ms."), "{text}");
    assert!(text.contains("Input validation failed."), "{text}");
    assert!(text.contains("stale or unavailable"), "{text}");
    assert!(!text.contains("Replacement content."));
    assert_eq!(text.matches("checks.txt").count(), 1, "{text}");

    let baseline = commit(root, &state, &["--set", r#"{"workers":2}"#]);
    std::fs::write(root.join("extra.txt"), "The queue retained 4 rows.\n").unwrap();
    let saved = call(
        root,
        &state,
        "experiment_save",
        json!({
            "base":baseline,
            "variants":[{"set":{"sample":"large"}}],
            "decision":{
                "summary":"Continue with the checked input shape.",
                "limits":"The check used one representative input.",
                "next_check":"Compare both inputs at the same target load.",
                "evidence":[
                {"fact":"The measured time is 22 ms.","ref":"checks.txt#L1"},
                {"fact":"Four rows retained.","ref":"extra.txt#L1"},
                {"fact":"Queue order matched before restart.","ref":"checks.txt#L4"}
            ]
            }
        }),
    );
    assert_eq!(saved["isError"], false, "{saved}");
    let retrieved = call(
        root,
        &state,
        "relay_discover",
        json!({"question":"Compare dataset timings."}),
    );
    let text = retrieved["content"][0]["text"].as_str().unwrap();
    assert!(
        text.find("Indexed evidence")
            .zip(text.find("Recent saved decision"))
            .is_some_and(|(proof, decision)| proof < decision),
        "{text}"
    );
    assert!(text.contains("Proposed check (unmeasured)"), "{text}");
    assert!(
        text.contains(&format!("Shared parent {baseline}")),
        "{text}"
    );
    assert!(
        text.contains(r#"inherited settings {"workers":2}"#),
        "{text}"
    );
    let supplemental = text
        .split("Additional checked originals")
        .nth(1)
        .expect(text);
    assert!(
        supplemental.contains("The queue retained 4 rows."),
        "{text}"
    );
    assert!(
        supplemental.contains("4 | Queue order matched before restart."),
        "{text}"
    );
    assert!(
        !supplemental.contains("Large dataset took 22 ms."),
        "{text}"
    );
    assert!(
        text.contains(r#"unmeasured | {"set":{"sample":"large"},"unset":[]}"#),
        "{text}"
    );
    let exact = call(
        root,
        &state,
        "relay_discover",
        json!({"question":"Small dataset timing.", "findings":["check-small"]}),
    );
    let text = exact["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Small dataset took 15 ms."), "{text}");
    assert!(!text.contains("Recent saved decision"), "{text}");
}
