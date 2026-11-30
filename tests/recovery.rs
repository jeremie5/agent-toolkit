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

#[test]
fn resume_returns_complete_verified_edit_ranges_with_indentation() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let state = root.join("state");
    let code = "    def changed(self):\n        # literal ``` inside the source\n        first = 1\n\n        second = 2\n        third = 3\n        return first + second + third\n";
    std::fs::write(root.join("code.py"), format!("class Task:\n{code}")).unwrap();
    std::fs::write(root.join("stale.py"), "old_value = 1\n").unwrap();
    std::fs::write(
        root.join("long.py"),
        format!("long_value = '{}'\n", "é".repeat(1_300)),
    )
    .unwrap();
    let base = commit(root, &state, &["--set", r#"{"source":"baseline"}"#]);
    let saved = call(
        root,
        &state,
        "experiment_save",
        json!({
            "base":base,
            "variants":[{"set":{"source":"candidate"}}],
            "decision":{
                "summary":"Change the focused method.",
                "limits":"Only inspected the source.",
                "next_check":"Run the method's unit test.",
                "evidence":[
                    {"fact":"Long original.","ref":"long.py#L1"},
                    {"fact":"Method anchor.","ref":"code.py#L2-L8"},
                    {"fact":"Old default.","ref":"stale.py#L1"}
                ]
            }
        }),
    );
    assert_eq!(saved["isError"], false, "{saved}");
    std::fs::write(root.join("stale.py"), "replacement_value = 2\n").unwrap();
    let result = call(
        root,
        &state,
        "relay_discover",
        json!({"question":"Continue the focused method change.","mode":"resume"}),
    );
    assert_eq!(result["isError"], false, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("code.py#L2-L8\n````\n{code}````\n")),
        "{text}"
    );
    assert!(
        text.contains("Stale or unavailable source | stale.py#L1"),
        "{text}"
    );
    assert!(text.contains("outside the source excerpt budget"), "{text}");
    assert!(!text.contains("replacement_value") && !text.contains("long_value"));
    assert!(text.len() <= 10 * 1024);
}

#[test]
fn resume_hands_off_a_checked_draft_path_and_rejects_changed_bytes() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let state = root.join("state");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    let patch = "diff --git a/values.py b/values.py\n--- a/values.py\n+++ b/values.py\n@@ -1 +1 @@\n-value = 1\n+value = 2\n";
    let check = "from values import value\nassert value == 2\n";
    std::fs::write(root.join("values.py"), "value = 1\n").unwrap();
    std::fs::write(root.join("draft.patch"), patch).unwrap();
    std::fs::write(root.join("check.py"), check).unwrap();
    let base = commit(root, &state, &["--set", r#"{"source":"baseline"}"#]);
    let decision = json!({
        "summary":"Update the default.",
        "limits":"The draft is unapplied.",
        "next_check":"python3 check.py must exit successfully.",
        "draft_patch":"draft.patch",
        "evidence":[
            {"fact":"Original default.","ref":"values.py#L1"},
            {"fact":"Runnable check for the new default.","ref":"check.py#file"}
        ]
    });
    let mut writer = project(root, &state)
        .args(["research", "save-draft", "--base", &base])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(writer.stdin.as_mut().unwrap(), "{decision}").unwrap();
    let written = writer.wait_with_output().unwrap();
    assert!(written.status.success(), "{written:?}");
    let receipt: Value = serde_json::from_slice(&written.stdout).unwrap();
    assert_eq!(receipt["revisions"], json!([]));
    let saved = call(
        root,
        &state,
        "experiment_save",
        json!({
            "base":base,"variants":[],"decision":decision
        }),
    );
    assert_eq!(saved["isError"], false, "{saved}");
    let same: Value = serde_json::from_str(saved["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(same, receipt);
    let empty = call(root, &state, "experiment_save", json!({"variants":[]}));
    assert_eq!(empty["isError"], true, "{empty}");
    let recover = || {
        call(
            root,
            &state,
            "relay_discover",
            json!({
                "question":"Continue the default update.","mode":"resume"
            }),
        )["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let verified = recover();
    assert_eq!(research(root, &state, &["resume"]), verified);
    assert!(verified.contains("Verified unapplied draft patch | draft.patch"));
    assert!(verified.contains("Saved verification | python3 check.py must exit successfully."));
    assert!(verified.contains("git apply --check"));
    assert!(!verified.contains("diff --git"));
    assert!(!verified.contains("value = 1"));
    assert!(!verified.contains("assert value == 2"));

    std::fs::write(root.join("draft.patch"), format!("{patch}\n")).unwrap();
    let changed_patch = recover();
    assert!(changed_patch.contains("Draft patch or its cited source changed"));
    assert!(!changed_patch.contains("Verified unapplied draft patch"));
    assert!(changed_patch.contains("value = 1"));

    std::fs::write(root.join("draft.patch"), patch).unwrap();
    std::fs::write(root.join("check.py"), format!("{check}\n")).unwrap();
    let changed_check = recover();
    assert!(changed_check.contains("Stale or unavailable source | check.py#file"));
    assert!(!changed_check.contains("Verified unapplied draft patch"));
    let rejected = project(root, &state)
        .args(["research", "resume", "--apply"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(
        std::fs::read_to_string(root.join("values.py")).unwrap(),
        "value = 1\n"
    );

    std::fs::write(root.join("check.py"), check).unwrap();
    std::fs::write(root.join("values.py"), "value = 3\n").unwrap();
    let changed_source = recover();
    assert!(changed_source.contains("Stale or unavailable source | values.py#L1"));
    assert!(!changed_source.contains("Verified unapplied draft patch"));

    std::fs::write(root.join("values.py"), "value = 1\n").unwrap();
    let saved = research(
        root,
        &state,
        &[
            "save-draft",
            "--patch",
            "draft.patch",
            "--summary",
            "Update default",
            "--coverage",
            "Default only",
            "--check",
            "python3 check.py",
            "--check-file",
            "check.py",
            "--ref",
            "values.py#L1",
        ],
    );
    assert!(serde_json::from_str::<Value>(&saved).unwrap()["decision"].is_string());
    let applied = research(root, &state, &["resume", "--apply"]);
    assert!(applied.contains("Applied verified draft patch | draft.patch"));
    assert!(applied.contains("Saved verification | python3 check.py"));
    let applied_source = std::fs::read_to_string(root.join("values.py")).unwrap();
    assert_eq!(applied_source.replace("\r\n", "\n"), "value = 2\n");
}

#[cfg(unix)]
#[test]
fn hypothesis_probe_checks_the_same_script_on_base_and_exact_patch_without_editing_the_project() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let state = root.join("state");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    std::fs::write(root.join("value"), "old\n").unwrap();
    git(&["add", "value"]);
    git(&[
        "-c",
        "user.name=Probe Test",
        "-c",
        "user.email=probe@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "Base",
    ]);
    let base = git(&["rev-parse", "HEAD"]);
    std::fs::write(root.join("value"), "new\n").unwrap();
    std::fs::write(root.join("probe.patch"), git(&["diff", "--binary", "HEAD"])).unwrap();
    std::fs::write(root.join("value"), "incomplete\n").unwrap();
    std::fs::write(
        root.join("rejected.patch"),
        git(&["diff", "--binary", "HEAD"]),
    )
    .unwrap();
    std::fs::write(root.join("value"), "working tree only\n").unwrap();
    std::fs::write(
        root.join("check.sh"),
        "read -r value < value\nprintf '{\"observed\":\"%s\",\"control\":true}\\n' \"$value\"\n",
    )
    .unwrap();
    let probe = |receipt, reject_patch, limits: &[&str]| {
        let mut args = vec![
            "probe",
            "--base",
            "HEAD",
            "--patch",
            "probe.patch",
            "--check",
            "check.sh",
            "--expect-base",
            "old",
            "--expect-candidate",
            "new",
            "--runner",
            "/bin/sh",
            "--receipt",
            receipt,
        ];
        if let Some(path) = reject_patch {
            args.extend(["--reject-patch", path]);
        }
        args.extend(limits);
        serde_json::from_str::<Value>(&research(root, &state, &args)).unwrap()
    };
    let output = probe("proof.json", None, &[]);
    assert_eq!(output["verdict"], "supported");
    assert_eq!(output["base"]["observed"], "old");
    assert_eq!(output["candidate"]["observed"], "new");
    assert_eq!(
        std::fs::read_to_string(root.join("value")).unwrap(),
        "working tree only\n"
    );
    let receipt: Value =
        serde_json::from_slice(&std::fs::read(root.join("proof.json")).unwrap()).unwrap();
    assert_eq!(receipt["base_commit"], base.trim());
    assert_eq!(
        receipt["candidate_patch_sha256"].as_str().unwrap().len(),
        64
    );
    assert_eq!(receipt["check_sha256"].as_str().unwrap().len(), 64);
    let challenged = probe("challenged.json", Some("rejected.patch"), &[]);
    assert_eq!(challenged["verdict"], "supported");
    assert_eq!(challenged["rejection"]["observed"], "incomplete");
    let challenge_receipt: Value =
        serde_json::from_slice(&std::fs::read(root.join("challenged.json")).unwrap()).unwrap();
    assert_eq!(challenge_receipt["rejection"]["patch"], "rejected.patch");
    assert_eq!(
        challenge_receipt["rejection"]["patch_sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    let nondiscriminating = probe("nondiscriminating.json", Some("probe.patch"), &[]);
    assert_eq!(nondiscriminating["verdict"], "inconclusive");
    assert_eq!(
        nondiscriminating["reason"],
        "check accepted the competing patch"
    );
    std::fs::write(
        root.join("check.sh"),
        "echo 'missing local module' >&2\nexit 7\n",
    )
    .unwrap();
    let failed = probe("failure.json", None, &[]);
    assert_eq!(failed["verdict"], "inconclusive");
    assert_eq!(failed["base"]["error"], "runner_failed");
    let diagnostic = failed["base"]["detail"].as_str().unwrap();
    assert!(diagnostic.contains('7'), "{diagnostic}");
    assert!(diagnostic.contains("missing local module"), "{diagnostic}");
    let failed_receipt: Value =
        serde_json::from_slice(&std::fs::read(root.join("failure.json")).unwrap()).unwrap();
    assert_eq!(failed_receipt["base"], failed["base"]);
    std::fs::write(
        root.join("check.sh"),
        r#"read -r value < value
if [ "$value" = old ]; then sleep 1.2; fi
if [ "$value" = new ]; then
    marker="${0%/*}/../../runner-status"
    printf started > "$marker"
    (sleep 1.2; printf escaped > "$marker") &
    wait
fi
printf '{"observed":"%s","control":true}\n' "$value"
"#,
    )
    .unwrap();
    let budgeted = probe(
        "budgeted.json",
        None,
        &["--timeout-seconds", "3", "--budget-seconds", "2"],
    );
    assert_eq!(budgeted["base"]["observed"], "old");
    assert_eq!(budgeted["candidate"]["error"], "timeout");
    assert_eq!(budgeted["verdict"], "inconclusive");
    let budgeted_receipt: Value =
        serde_json::from_slice(&std::fs::read(root.join("budgeted.json")).unwrap()).unwrap();
    assert_eq!(budgeted_receipt["budget_seconds"], 2);
    assert_eq!(budgeted_receipt["timeout_seconds"], 3);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        std::fs::write(
            root.join("check.sh"),
            r#"read -r value < value
if [ "$value" = new ]; then
    marker="${0%/*}/../../exited-runner-status"
    printf started > "$marker"
    (sleep 1.2; printf escaped > "$marker") >/dev/null 2>&1 &
fi
printf '{"observed":"%s","control":true}\n' "$value"
"#,
        )
        .unwrap();
        let exited = probe("exited-runner.json", None, &["--budget-seconds", "5"]);
        assert_eq!(exited["verdict"], "supported");
    }
    std::thread::sleep(std::time::Duration::from_millis(1300));
    assert_eq!(
        std::fs::read_to_string(root.join("runner-status")).unwrap(),
        "started"
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(
        std::fs::read_to_string(root.join("exited-runner-status")).unwrap(),
        "started"
    );
    assert!(!std::fs::read_dir(root).unwrap().any(|item| {
        item.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".toolkit-probe-")
    }));
}

#[cfg(unix)]
#[test]
fn hypothesis_probe_captures_new_source_without_staging_it_and_detects_stale_worktree() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let state = root.join("state");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q"]);
    std::fs::write(root.join("value"), "old\n").unwrap();
    std::fs::write(root.join(".gitignore"), "cache/\n").unwrap();
    git(&["add", "value", ".gitignore"]);
    git(&[
        "-c",
        "user.name=Probe Test",
        "-c",
        "user.email=probe@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "Base",
    ]);
    std::fs::create_dir(root.join("cache")).unwrap();
    std::fs::write(root.join("cache/noise"), "ignore this\n").unwrap();
    std::fs::write(root.join("value"), "new\n").unwrap();
    std::fs::write(root.join("new-source"), "present\n").unwrap();
    std::fs::write(
        root.join("check.sh"),
        r#"read -r value < value
if [ "$value" = old ]; then
    printf 'edited during check\n' > "${0%/*}/../../value"
elif ! test -f new-source; then exit 2
fi
printf '{"observed":"%s","control":true}\n' "$value"
"#,
    )
    .unwrap();
    let answer = research(
        root,
        &state,
        &[
            "probe",
            "--base",
            "HEAD",
            "--capture-patch",
            "candidate.patch",
            "--check",
            "check.sh",
            "--expect-base",
            "old",
            "--expect-candidate",
            "new",
            "--runner",
            "/bin/sh",
            "--receipt",
            "proof.json",
        ],
    );
    let output: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(output["candidate"]["observed"], "new");
    assert_eq!(output["verdict"], "inconclusive");
    assert_eq!(output["reason"], "working tree changed during comparison");
    let receipt: Value =
        serde_json::from_slice(&std::fs::read(root.join("proof.json")).unwrap()).unwrap();
    assert_eq!(receipt["worktree_changed"], true);
    let patch = std::fs::read_to_string(root.join("candidate.patch")).unwrap();
    assert!(patch.contains("b/new-source"));
    assert!(!patch.contains("check.sh") && !patch.contains("cache/"));
    assert!(git(&["diff", "--cached", "--name-only"]).is_empty());
}
