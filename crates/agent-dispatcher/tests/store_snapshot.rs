#![cfg(target_os = "linux")]
use agent_dispatcher::{
    model::{
        Completion, Config, ExitRecord, Job, JobSpec, LaunchRecovery, Phase, Registry, Resources,
    },
    store::{self, Store},
};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

fn registry(disk: &Path, version: u32) -> Registry {
    Registry {
        version,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        next_id: 1,
        config: Config {
            budget: Resources {
                cpu_millis: 1000,
                memory_bytes: 128 << 20,
                tasks: 32,
                disk_bytes: 32 << 20,
            },
            interactive_memory_reserve_bytes: 64 << 20,
            disk_free_floor_bytes: 64 << 20,
            disk_path: disk.into(),
            max_parallel: 2,
            bypass_limit: 2,
            poll_seconds: 1,
            stop_grace_seconds: 1,
            execution_enabled: false,
        },
        jobs: vec![],
    }
}

fn job_spec(cwd: &Path) -> JobSpec {
    let limits = Resources {
        cpu_millis: 100,
        memory_bytes: 16 << 20,
        tasks: 8,
        disk_bytes: 1 << 20,
    };
    JobSpec {
        label: "persisted fixture".into(),
        authorization_ref: "authorized snapshot test".into(),
        argv: vec!["/usr/bin/true".into(), "literal argument".into()],
        cwd: cwd.into(),
        env: BTreeMap::from([
            ("DATASET".into(), "nightly".into()),
            ("RUN_MODE".into(), "recovery-check".into()),
        ]),
        estimate: limits.clone(),
        limits,
        timeout_seconds: 60,
        deadline_unix: Some(1_900_000_000),
        cleanup_seconds: 5,
        exclusive_keys: vec!["gpu-0".into(), "workspace:shared".into()],
        retention: None,
        host_limits: None,
    }
}

fn base_job(registry: &Registry, cwd: &Path, id: u64, request_id: &str) -> Job {
    let unit = registry.unit(id);
    Job {
        id,
        request_id: Some(request_id.into()),
        spec: job_spec(cwd),
        cwd_dev: 1,
        cwd_ino: 2,
        phase: Phase::Queued,
        submitted_at: 10 + id,
        started_at: None,
        finished_at: None,
        bypasses: 0,
        cancel_requested: false,
        boot_id: None,
        unit: unit.clone(),
        cgroup: None,
        cleanup_outcome: None,
        exit: None,
        last_error: None,
        blocked_reason: None,
        log_ref: format!("journal:user-unit:{unit}"),
        completion: None,
        launch_recovery: None,
        reservation: None,
    }
}

fn completed_job(registry: &Registry, cwd: &Path) -> Job {
    let mut job = base_job(registry, cwd, 1, "agent/task/request-terminal");
    job.started_at = Some(12);
    job.boot_id = Some("boot-complete".into());
    job.cgroup = Some("/user.slice/user-1000.slice/job-1".into());
    job.exit = Some(ExitRecord {
        result: "success".into(),
        code: 0,
        status: 0,
    });
    job.complete(Phase::Succeeded, 20, &registry.namespace);
    job
}

fn version_two_registry(disk: &Path) -> Registry {
    let mut registry = registry(disk, 2);
    let completed = completed_job(&registry, disk);
    registry.jobs.push(completed);
    registry.next_id = 2;
    registry
}

fn version_three_registry(disk: &Path) -> Registry {
    let mut registry = registry(disk, 3);
    let completed = completed_job(&registry, disk);

    let mut recovering = base_job(&registry, disk, 2, "agent/task/request-recovery");
    recovering.phase = Phase::Starting;
    recovering.started_at = Some(30);
    recovering.boot_id = Some("boot-recovery".into());
    recovering.cgroup = Some("/user.slice/user-1000.slice/job-2".into());
    recovering.launch_recovery = Some(LaunchRecovery {
        token: "a".repeat(32),
        boot_id: "boot-recovery".into(),
        manager_cgroup: "/user.slice/user-1000.slice/user@1000.service".into(),
        requested_at: 40,
    });

    registry.jobs = vec![completed, recovering];
    registry.next_id = 3;
    registry
}

fn expected_json(registry: &Registry) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(registry).unwrap();
    bytes.push(b'\n');
    bytes
}

fn assert_registry_file(path: &Path, expected: &Registry) -> Vec<u8> {
    let actual = fs::read(path.join("registry.json")).unwrap();
    assert_eq!(actual, expected_json(expected));
    assert!(actual.ends_with(b"\n"));
    assert!(!actual.ends_with(b"\n\n"));

    let decoded = store::read_registry(path).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    actual
}

fn assert_reopened_state(path: PathBuf, expected: &Registry) {
    let reopened = Store::open(path.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&reopened.registry).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_registry_file(&path, expected);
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

#[test]
fn version_one_input_is_persisted_as_two_without_mutating_store_registry() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let input = registry(temp.path(), 1);
    let mut expected = input.clone();
    expected.version = 2;

    let store = Store::init(path.clone(), input).unwrap();
    assert_eq!(store.registry.version, 1);
    let file = path.join("registry.json");
    assert_registry_file(&path, &expected);

    let before = file_identity(&file);
    thread::sleep(Duration::from_millis(2));
    store.save().unwrap();
    assert_eq!(file_identity(&file), before);
    assert_registry_file(&path, &expected);

    drop(store);
    let reopened = Store::open(path.clone()).unwrap();
    assert_eq!(reopened.registry.version, 2);
    drop(reopened);
    assert_reopened_state(path, &expected);
}

#[test]
fn version_two_snapshot_matches_registry_pretty_json_and_reopens_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let input = version_two_registry(temp.path());
    input.validate().unwrap();
    let expected = input.clone();

    let store = Store::init(path.clone(), input).unwrap();
    assert_eq!(store.registry.version, 2);
    assert_registry_file(&path, &expected);
    drop(store);

    assert_reopened_state(path, &expected);
}

#[test]
fn version_three_snapshot_preserves_completion_and_recovery_records_exactly() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let input = version_three_registry(temp.path());
    input.validate().unwrap();
    let expected = input.clone();

    let store = Store::init(path.clone(), input).unwrap();
    assert_eq!(store.registry.version, 3);
    assert_registry_file(&path, &expected);

    let terminal = &store.registry.jobs[0];
    let completion: &Completion = terminal.completion.as_ref().unwrap();
    assert_eq!(completion.outcome, Phase::Succeeded);
    assert_eq!(completion.acknowledged_by, Vec::<String>::new());
    assert_eq!(
        terminal.request_id.as_deref(),
        Some("agent/task/request-terminal")
    );
    assert_eq!(
        terminal.spec.env.get("DATASET").map(String::as_str),
        Some("nightly")
    );
    assert_eq!(
        terminal.spec.exclusive_keys,
        vec!["gpu-0".to_owned(), "workspace:shared".to_owned()]
    );

    let recovering = &store.registry.jobs[1];
    assert_eq!(recovering.phase, Phase::Starting);
    assert_eq!(
        recovering.request_id.as_deref(),
        Some("agent/task/request-recovery")
    );
    assert_eq!(
        recovering.launch_recovery.as_ref().unwrap().token,
        "a".repeat(32)
    );
    drop(store);

    assert_reopened_state(path, &expected);
}

#[test]
fn boxed_reservations_preserve_legacy_pending_and_released_json() {
    let temp = tempfile::tempdir().unwrap();
    let registry = registry(temp.path(), 2);
    let mut fixture = serde_json::to_value(completed_job(&registry, temp.path())).unwrap();
    fixture["spec"]["retention"] = serde_json::json!({ "acceptor": "reviewer" });
    let hold_id = format!("{}:1:reservation:1", registry.namespace);

    let mut pending_json = fixture.clone();
    pending_json["reservation"] = serde_json::json!({ "id": hold_id });
    let pending: Job = serde_json::from_value(pending_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&pending).unwrap(), pending_json);
    assert!(pending.reserves_resources());

    let config_json = serde_json::to_value(&registry.config).unwrap();
    let request_json = serde_json::json!({
        "job_id": fixture["id"],
        "expected_namespace": registry.namespace,
        "expected_request_id": fixture["request_id"],
        "expected_spec": fixture["spec"],
        "expected_config": config_json,
        "expected_hold_id": hold_id,
        "expected_completion": fixture["completion"],
        "expected_boot_id": fixture["boot_id"],
        "expected_unit": fixture["unit"],
        "expected_cgroup": fixture["cgroup"],
        "evidence_id": "fixture-evidence",
        "evidence_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "accepted_by": "reviewer"
    });
    let released_reservation_json = serde_json::json!({
        "id": hold_id,
        "release": {
            "request": request_json,
            "released_at": 21
        }
    });
    let mut released_json = fixture;
    released_json["reservation"] = released_reservation_json;
    let released: Job = serde_json::from_value(released_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&released).unwrap(), released_json);
    assert!(!released.reserves_resources());
}
