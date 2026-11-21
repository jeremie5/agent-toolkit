#![cfg(target_os = "linux")]
use agent_dispatcher::{
    model::{Config, JobSpec, Phase, Registry, Resources},
    store::Store,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    inode: u64,
    mtime: i64,
    mtime_nsec: i64,
}

fn identity(path: &Path) -> FileIdentity {
    let metadata = fs::metadata(path).unwrap();
    FileIdentity {
        inode: metadata.ino(),
        mtime: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
    }
}

fn snapshot(state_path: &Path) -> (Vec<u8>, FileIdentity) {
    let registry = state_path.join("registry.json");
    (fs::read(&registry).unwrap(), identity(&registry))
}

fn assert_unchanged(state_path: &Path, before: &(Vec<u8>, FileIdentity)) {
    assert_eq!(snapshot(state_path), *before);
}

fn config(disk_path: &Path) -> Config {
    Config {
        budget: Resources {
            cpu_millis: 1000,
            memory_bytes: 128 << 20,
            tasks: 32,
            disk_bytes: 32 << 20,
        },
        interactive_memory_reserve_bytes: 64 << 20,
        disk_free_floor_bytes: 64 << 20,
        disk_path: disk_path.to_path_buf(),
        max_parallel: 2,
        bypass_limit: 2,
        poll_seconds: 1,
        stop_grace_seconds: 1,
        execution_enabled: false,
    }
}

fn spec(cwd: &Path, marker: &Path) -> JobSpec {
    let limits = Resources {
        cpu_millis: 100,
        memory_bytes: 16 << 20,
        tasks: 8,
        disk_bytes: 1 << 20,
    };
    JobSpec {
        label: "usage test".into(),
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

fn init_state(state_path: PathBuf, disk_path: &Path, version: u32) -> Store {
    Store::init(
        state_path,
        Registry {
            version,
            namespace: "0123456789abcdef0123456789abcdef".into(),
            next_id: 1,
            config: config(disk_path),
            jobs: Vec::new(),
        },
    )
    .unwrap()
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

#[test]
fn queued_cancelled_and_pending_reads_are_read_only_and_unknown_ids_fail() {
    let temp = tempfile::tempdir().unwrap();
    let state_path = temp.path().join("state");
    let marker = temp.path().join("job-ran");
    let root = temp.path().canonicalize().unwrap();
    let mut state = init_state(state_path.clone(), &root, 2);

    for _ in 0..3 {
        state.submit(spec(&root, &marker)).unwrap();
    }
    state.cancel(2).unwrap();
    let running = state
        .registry
        .jobs
        .iter_mut()
        .find(|job| job.id == 3)
        .unwrap();
    running.phase = Phase::Running;
    running.started_at = Some(100);
    running.boot_id = Some("0123456789abcdef0123456789abcdef".into());
    running.cgroup = Some("/user.slice/test.scope".into());
    state.save().unwrap();
    drop(state);

    let before = snapshot(&state_path);
    for (id, status, reason) in [
        (1, "unavailable", "job_not_started"),
        (2, "unavailable", "job_not_started"),
        (3, "pending", "job_not_terminal"),
    ] {
        let report = json_output(run_cli(&state_path, &["usage", &id.to_string()]));
        assert_eq!(report["format"], "agent-dispatcher.usage.v1");
        assert_eq!(report["job_id"], id);
        assert_eq!(report["status"], status);
        assert_eq!(report["reason"], reason);
        assert_eq!(report["source"], "systemd_journal");
        assert_unchanged(&state_path, &before);
        assert!(!marker.exists());
    }

    let unknown = run_cli(&state_path, &["usage", "99"]);
    assert!(!unknown.status.success());
    assert_unchanged(&state_path, &before);
    assert!(!marker.exists());
}

#[test]
fn v2_and_v3_usage_reads_preserve_state_bytes_and_inode_without_execution() {
    for version in [2, 3] {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let marker = temp.path().join("job-ran");
        let root = temp.path().canonicalize().unwrap();
        let mut state = init_state(state_path.clone(), &root, version);
        state.submit(spec(&root, &marker)).unwrap();
        drop(state);

        let before = snapshot(&state_path);
        let report = json_output(run_cli(&state_path, &["usage", "1"]));
        assert_eq!(report["status"], "unavailable");
        assert_eq!(report["reason"], "job_not_started");
        assert_unchanged(&state_path, &before);
        assert!(!marker.exists());
    }
}
