#![cfg(target_os = "linux")]
use agent_dispatcher::{
    model::{Completion, Config, JobSpec, Phase, Registry, Resources},
    store::{self, Store},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let state_path = temp.path().join("state");
    let marker_path = temp.path().join("job-ran");
    let config = Config {
        budget: Resources {
            cpu_millis: 1000,
            memory_bytes: 128 << 20,
            tasks: 32,
            disk_bytes: 32 << 20,
        },
        interactive_memory_reserve_bytes: 64 << 20,
        disk_free_floor_bytes: 64 << 20,
        disk_path: temp.path().canonicalize().unwrap(),
        max_parallel: 2,
        bypass_limit: 2,
        poll_seconds: 1,
        stop_grace_seconds: 1,
        execution_enabled: false,
    };
    let registry = Registry {
        version: 2,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        next_id: 1,
        config,
        jobs: Vec::new(),
    };
    let mut state = Store::init(state_path.clone(), registry).unwrap();

    for id in 1..=7 {
        state.submit(spec(temp.path(), &marker_path, id)).unwrap();
    }
    state.cancel(2).unwrap();
    state.cancel(3).unwrap();

    let terminal_without_completion = state
        .registry
        .jobs
        .iter_mut()
        .find(|job| job.id == 4)
        .unwrap();
    terminal_without_completion.phase = Phase::Lost;
    terminal_without_completion.finished_at = Some(123);
    terminal_without_completion.completion = None;

    for (id, phase) in [
        (5, Phase::Starting),
        (6, Phase::Running),
        (7, Phase::Cleaning),
    ] {
        let job = state
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == id)
            .unwrap();
        job.phase = phase;
        job.started_at = Some(100);
        job.boot_id = Some("fixture-boot".into());
        job.cgroup = Some("/user.slice/agent-dispatcher-fixture.scope".into());
        if phase == Phase::Cleaning {
            job.cleanup_outcome = Some(Phase::Failed);
        }
    }

    state.save().unwrap();
    drop(state);
    (temp, state_path, marker_path)
}

fn spec(cwd: &Path, marker: &Path, id: u64) -> JobSpec {
    let limits = Resources {
        cpu_millis: 100,
        memory_bytes: 16 << 20,
        tasks: 8,
        disk_bytes: 1 << 20,
    };
    JobSpec {
        label: format!("status fixture {id}"),
        authorization_ref: "existing test authorization".into(),
        argv: vec![
            "/usr/bin/touch".into(),
            marker.to_string_lossy().into_owned(),
        ],
        cwd: cwd.to_path_buf(),
        env: BTreeMap::new(),
        estimate: limits.clone(),
        limits,
        timeout_seconds: 10,
        deadline_unix: None,
        cleanup_seconds: 0,
        exclusive_keys: Vec::new(),
        retention: None,
        host_limits: None,
    }
}

fn run_cli(state_path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agent-dispatcher"))
        .arg("--state-dir")
        .arg(state_path)
        .args(args)
        .output()
        .unwrap()
}

fn json_output(output: Output) -> Value {
    assert!(
        output.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    inode: u64,
    mtime: i64,
    mtime_nsec: i64,
}

fn file_identity(path: &Path) -> FileIdentity {
    let metadata = fs::metadata(path).unwrap();
    FileIdentity {
        inode: metadata.ino(),
        mtime: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
    }
}

struct StateSnapshot {
    bytes: Vec<u8>,
    identity: FileIdentity,
    next_id: u64,
    completions: Vec<Option<Completion>>,
}

fn state_snapshot(state_path: &Path) -> StateSnapshot {
    let registry = store::read_registry(state_path).unwrap();
    let registry_path = state_path.join("registry.json");
    StateSnapshot {
        bytes: fs::read(&registry_path).unwrap(),
        identity: file_identity(&registry_path),
        next_id: registry.next_id,
        completions: registry
            .jobs
            .iter()
            .map(|job| job.completion.clone())
            .collect(),
    }
}

fn assert_state_unchanged(state_path: &Path, before: &StateSnapshot) {
    let registry_path = state_path.join("registry.json");
    assert_eq!(fs::read(&registry_path).unwrap(), before.bytes);
    assert_eq!(file_identity(&registry_path), before.identity);

    let after = store::read_registry(state_path).unwrap();
    assert_eq!(after.next_id, before.next_id);
    assert_eq!(
        after
            .jobs
            .iter()
            .map(|job| job.completion.clone())
            .collect::<Vec<_>>(),
        before.completions
    );
}

#[test]
fn unfinished_status_omits_only_completed_terminal_jobs_without_mutating_state() {
    let (_temp, state_path, marker_path) = fixture();
    let before = state_snapshot(&state_path);
    let registry = store::read_registry(&state_path).unwrap();
    let full_registry = serde_json::to_value(&registry).unwrap();

    let result = json_output(run_cli(&state_path, &["status", "--unfinished"]));

    assert_eq!(result["version"], full_registry["version"]);
    assert_eq!(result["namespace"], full_registry["namespace"]);
    assert_eq!(result["next_id"], full_registry["next_id"]);
    assert_eq!(result["config"], full_registry["config"]);
    assert_eq!(result["completed_jobs_omitted"], 2);
    assert_eq!(result.as_object().unwrap().len(), 6);

    let all_jobs = full_registry["jobs"].as_array().unwrap();
    let expected_retained = [0, 3, 4, 5, 6]
        .into_iter()
        .map(|index| all_jobs[index].clone())
        .collect::<Vec<_>>();
    assert_eq!(result["jobs"], Value::Array(expected_retained));
    assert_eq!(
        result["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["id"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 4, 5, 6, 7]
    );

    assert_state_unchanged(&state_path, &before);
    assert!(!marker_path.exists(), "status must not execute queued jobs");
}

#[test]
fn default_and_exact_status_keep_the_full_existing_responses() {
    let (_temp, state_path, marker_path) = fixture();
    let before = state_snapshot(&state_path);
    let registry = store::read_registry(&state_path).unwrap();
    let full_registry = serde_json::to_value(&registry).unwrap();

    let default_status = json_output(run_cli(&state_path, &["status"]));
    assert_eq!(default_status, full_registry);
    assert!(
        !default_status
            .as_object()
            .unwrap()
            .contains_key("completed_jobs_omitted")
    );
    assert_state_unchanged(&state_path, &before);

    let exact_status = json_output(run_cli(&state_path, &["status", "2"]));
    assert_eq!(
        exact_status,
        serde_json::to_value(&registry.jobs[1]).unwrap()
    );
    assert_state_unchanged(&state_path, &before);
    assert!(!marker_path.exists(), "status must not execute queued jobs");
}

#[test]
fn unfinished_status_conflicts_with_the_positional_job_id() {
    let (_temp, state_path, marker_path) = fixture();
    let before = state_snapshot(&state_path);

    let output = run_cli(&state_path, &["status", "2", "--unfinished"]);

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    assert_state_unchanged(&state_path, &before);
    assert!(!marker_path.exists(), "status must not execute queued jobs");
}
