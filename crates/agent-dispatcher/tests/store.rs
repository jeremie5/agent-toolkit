#![cfg(target_os = "linux")]
use agent_dispatcher::wait::{self, WaitReport};
use agent_dispatcher::{
    model::*,
    store::{self, Store},
};
use std::time::Duration;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
};

fn registry(disk: &std::path::Path) -> Registry {
    Registry {
        version: 1,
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
fn spec(cwd: &std::path::Path) -> JobSpec {
    let limits = Resources {
        cpu_millis: 100,
        memory_bytes: 16 << 20,
        tasks: 8,
        disk_bytes: 1 << 20,
    };
    JobSpec {
        label: "literal argv".into(),
        authorization_ref: "authorized test fixture".into(),
        argv: vec!["/usr/bin/printf".into(), "$HOME;`echo secret`\"".into()],
        cwd: cwd.into(),
        env: BTreeMap::new(),
        estimate: limits.clone(),
        limits,
        timeout_seconds: 10,
        deadline_unix: None,
        cleanup_seconds: 0,
        exclusive_keys: vec![],
        retention: None,
        host_limits: None,
    }
}

#[test]
fn queue_and_cancellation_survive_reopen_with_literal_argv() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    drop(store);
    let mut store = Store::open(path.clone()).unwrap();
    assert_eq!(store.registry.jobs[0].spec.argv[1], "$HOME;`echo secret`\"");
    store.cancel(1).unwrap();
    drop(store);
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Cancelled
    );
    assert!(Store::init(path, registry(temp.path())).is_err());
}

#[test]
fn invalid_state_is_preserved_instead_of_reset() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    drop(Store::init(path.clone(), registry(temp.path())).unwrap());
    fs::write(path.join("registry.json"), "broken registry").unwrap();
    assert!(Store::open(path.clone()).is_err());
    assert_eq!(
        fs::read_to_string(path.join("registry.json")).unwrap(),
        "broken registry"
    );
}

#[test]
fn one_runner_but_clients_can_still_open_state() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    drop(Store::init(path.clone(), registry(temp.path())).unwrap());
    let runner = store::runner_lock(&path).unwrap();
    assert!(store::runner_lock(&path).is_err());
    assert!(Store::open(path.clone()).is_ok());
    drop(runner);
    assert!(store::runner_lock(&path).is_ok());
}

#[test]
fn shared_or_symlinked_state_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("shared");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Store::init(path.clone(), registry(temp.path())).is_err());
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(store::safe_path(&link).is_err());
}

#[test]
fn missing_authorization_and_impossible_jobs_are_rejected_before_queueing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path, registry(temp.path())).unwrap();
    let mut job = spec(temp.path());
    job.authorization_ref.clear();
    assert!(store.submit(job).is_err());
    let mut job = spec(temp.path());
    job.limits.memory_bytes = 256 << 20;
    assert!(store.submit(job).is_err());
    assert!(store.registry.jobs.is_empty());
}

#[test]
fn lost_submit_reply_retries_the_same_job_after_reopen_and_conflicts_do_not_write() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let expected = spec(temp.path());
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    assert_eq!(
        store
            .submit_once(expected.clone(), Some("agent/task/request-1".into()))
            .unwrap(),
        1
    );
    drop(store); // Simulate a lost response and reconnect.
    let mut store = Store::open(path.clone()).unwrap();
    assert_eq!(
        store
            .submit_once(expected.clone(), Some("agent/task/request-1".into()))
            .unwrap(),
        1
    );
    assert_eq!(store.registry.jobs.len(), 1);
    assert_eq!(store.registry.next_id, 2);
    let before = fs::read(path.join("registry.json")).unwrap();
    let mut changed = expected;
    changed.argv.push("different work".into());
    assert!(
        store
            .submit_once(changed, Some("agent/task/request-1".into()))
            .is_err()
    );
    assert_eq!(fs::read(path.join("registry.json")).unwrap(), before);
}

#[test]
fn wait_timeout_and_disconnect_preserve_queued_work() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    drop(store);
    let before = fs::read(path.join("registry.json")).unwrap();
    assert!(matches!(
        wait::wait(&path, 1, Duration::ZERO, Duration::from_millis(10), || {
            false
        })
        .unwrap(),
        WaitReport::WaitTimedOut { .. }
    ));
    assert!(matches!(
        wait::wait(
            &path,
            1,
            Duration::from_secs(1),
            Duration::from_millis(10),
            || true
        )
        .unwrap(),
        WaitReport::WaitInterrupted { .. }
    ));
    assert_eq!(fs::read(path.join("registry.json")).unwrap(), before);
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Queued
    );
}

#[test]
fn contended_wait_times_out_without_a_snapshot_or_releasing_the_writer() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    drop(store);
    let before = fs::read(path.join("registry.json")).unwrap();
    for timeout in [Duration::ZERO, Duration::from_millis(40)] {
        let writer = Store::open(path.clone()).unwrap();
        let observer_path = path.clone();
        let (delivered, result) = std::sync::mpsc::channel();
        let observer = std::thread::spawn(move || {
            delivered
                .send(wait::wait(
                    &observer_path,
                    1,
                    timeout,
                    Duration::from_millis(1),
                    || false,
                ))
                .unwrap();
        });
        let while_locked = result.recv_timeout(Duration::from_millis(500));
        drop(writer); // Release even on regression so this test cannot hang.
        observer.join().unwrap();
        assert!(matches!(
            while_locked
                .expect("wait exceeded its deadline behind a paused writer")
                .unwrap(),
            WaitReport::WaitTimedOut {
                job_id: 1,
                job: None
            }
        ));
    }
    assert_eq!(fs::read(path.join("registry.json")).unwrap(), before);
}

#[test]
fn contended_wait_retries_before_long_poll_interval() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    store.cancel(1).unwrap();
    let expected_completion = store.registry.jobs[0].completion.clone().unwrap();
    drop(store);
    let registry_file = path.join("registry.json");
    let before = fs::read(&registry_file).unwrap();

    let writer = Store::open(path.clone()).unwrap();
    let observer_path = path.clone();
    let (contended, attempt) = std::sync::mpsc::channel();
    let observer = std::thread::spawn(move || {
        let mut calls = 0;
        wait::wait(
            &observer_path,
            1,
            Duration::from_secs(1),
            Duration::from_secs(10),
            || {
                calls += 1;
                if calls == 2 {
                    let _ = contended.send(());
                }
                false
            },
        )
    });
    let saw_contention = attempt.recv_timeout(Duration::from_secs(2));
    drop(writer);
    let result = observer.join().unwrap().unwrap();
    assert!(
        saw_contention.is_ok(),
        "wait missed its first contended attempt"
    );
    match result {
        WaitReport::Completed { job_id, completion } => {
            assert_eq!(job_id, 1);
            assert_eq!(completion, expected_completion);
        }
        other => panic!("expected cancelled completion after writer release, got {other:?}"),
    }
    assert_eq!(fs::read(&registry_file).unwrap(), before);
}

#[test]
fn cli_sigint_interrupts_a_wait_while_the_writer_lock_stays_held() {
    use std::{process::Command, time::Instant};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut writer = Store::init(path.clone(), registry(temp.path())).unwrap();
    writer.submit(spec(temp.path())).unwrap();
    let before = fs::read(path.join("registry.json")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-dispatcher"))
        .arg("--state-dir")
        .arg(&path)
        .args(["wait", "1", "--timeout-seconds", "30"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    // Deliver SIGINT only after the real CLI has installed its handler. The
    // registry lock remains held through both this handshake and the response.
    let ready_deadline = Instant::now() + Duration::from_secs(2);
    let handler_ready = loop {
        let status = fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap_or_default();
        let caught = status
            .lines()
            .find_map(|line| line.strip_prefix("SigCgt:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .unwrap_or(0);
        if caught & (1 << (libc::SIGINT - 1)) != 0 {
            break true;
        }
        if Instant::now() >= ready_deadline || child.try_wait().unwrap().is_some() {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let signalled = handler_ready && unsafe { libc::kill(child.id() as i32, libc::SIGINT) } == 0;
    let response_deadline = Instant::now() + Duration::from_millis(500);
    let replied_while_locked = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= response_deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !replied_while_locked {
        child.kill().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    drop(writer);
    assert!(handler_ready && signalled, "CLI SIGINT handshake failed");
    assert!(
        replied_while_locked,
        "SIGINT wait remained blocked behind writer"
    );
    assert_eq!(output.status.code(), Some(130));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["event"], "wait_interrupted");
    assert_eq!(report["job_id"], 1);
    assert!(report["job"].is_null());
    assert_eq!(fs::read(path.join("registry.json")).unwrap(), before);
}

#[test]
fn completion_is_reconnectable_and_acknowledgement_is_consumer_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    store.cancel(1).unwrap();
    drop(store);
    let completion = match wait::wait(&path, 1, Duration::ZERO, Duration::from_millis(10), || {
        false
    })
    .unwrap()
    {
        WaitReport::Completed { completion, .. } => completion,
        _ => panic!("cancelled queued job must have durable completion"),
    };
    assert_eq!(completion.outcome, Phase::Cancelled);
    let mut store = Store::open(path.clone()).unwrap();
    assert!(store.acknowledge(1, "wrong-token", "agent-A").is_err());
    assert_eq!(
        store
            .acknowledge(1, &completion.id, "agent-A")
            .unwrap()
            .acknowledged_by,
        vec!["agent-A"]
    );
    assert_eq!(
        store
            .acknowledge(1, &completion.id, "agent-A")
            .unwrap()
            .acknowledged_by,
        vec!["agent-A"]
    );
    store.acknowledge(1, &completion.id, "agent-B").unwrap();
    drop(store);
    let persisted = store::read_registry(&path).unwrap().jobs[0]
        .completion
        .clone()
        .unwrap();
    assert_eq!(persisted.id, completion.id);
    assert_eq!(persisted.acknowledged_by, vec!["agent-A", "agent-B"]);
}

#[test]
fn pending_cleanup_is_not_a_completion() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    let job = &mut store.registry.jobs[0];
    job.phase = Phase::Cleaning;
    job.boot_id = Some("test-boot".into());
    job.cgroup = Some("/user.slice/test-owned-job".into());
    job.started_at = Some(1);
    job.cleanup_outcome = Some(Phase::Succeeded);
    store.save().unwrap();
    assert!(store.acknowledge(1, "not-ready", "agent-A").is_err());
    drop(store);
    match wait::wait(&path, 1, Duration::ZERO, Duration::from_millis(10), || {
        false
    })
    .unwrap()
    {
        WaitReport::WaitTimedOut { job: Some(job), .. } => assert_eq!(job.phase, Phase::Cleaning),
        _ => panic!("cleanup retains resources and blocks completion delivery"),
    }
}

#[test]
fn legacy_terminal_result_has_a_stable_token_without_wait_mutating_state() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    store.cancel(1).unwrap();
    drop(store);
    let file = path.join("registry.json");
    let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    legacy["version"] = 1.into();
    legacy["jobs"][0]
        .as_object_mut()
        .unwrap()
        .remove("completion");
    fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let before = fs::read(&file).unwrap();
    let get = || match wait::wait(&path, 1, Duration::ZERO, Duration::from_millis(10), || {
        false
    })
    .unwrap()
    {
        WaitReport::Completed { completion, .. } => completion,
        _ => panic!("legacy terminal result must be reconnectable"),
    };
    assert_eq!(get(), get());
    assert_eq!(fs::read(&file).unwrap(), before);
    let completion = get();
    Store::open(path.clone())
        .unwrap()
        .acknowledge(1, &completion.id, "agent-A")
        .unwrap();
    assert_eq!(store::read_registry(&path).unwrap().version, 2);
}

#[test]
fn sleeping_waiter_does_not_hold_the_cancellation_lock() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store.submit(spec(temp.path())).unwrap();
    drop(store);
    let observer_path = path.clone();
    let (ready, observed) = std::sync::mpsc::channel();
    let observer = std::thread::spawn(move || {
        let mut announced = false;
        wait::wait(
            &observer_path,
            1,
            Duration::from_secs(2),
            Duration::from_millis(10),
            || {
                if !announced {
                    ready.send(()).unwrap();
                    announced = true;
                }
                false
            },
        )
        .unwrap()
    });
    observed.recv_timeout(Duration::from_secs(1)).unwrap();
    Store::open(path).unwrap().cancel(1).unwrap();
    assert!(matches!(
        observer.join().unwrap(),
        WaitReport::Completed { .. }
    ));
}

#[test]
fn concurrent_submit_retries_reserve_one_job() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    drop(Store::init(path.clone(), registry(temp.path())).unwrap());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let path = path.clone();
        let work = spec(temp.path());
        let barrier = barrier.clone();
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            Store::open(path)
                .unwrap()
                .submit_once(work, Some("concurrent-request".into()))
                .unwrap()
        }));
    }
    assert_eq!(threads.remove(0).join().unwrap(), 1);
    assert_eq!(threads.remove(0).join().unwrap(), 1);
    let stored = store::read_registry(&path).unwrap();
    assert_eq!(stored.jobs.len(), 1);
    assert_eq!(stored.next_id, 2);
}

#[test]
fn a_failed_write_cannot_make_a_retry_return_an_uncommitted_job() {
    // The production CLI requires a regular user; root bypasses this fixture's
    // permission failure and is not a supported execution identity.
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "run this suite as a regular user"
    );
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    let work = spec(temp.path());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
    let failed = store.submit_once(work.clone(), Some("write-failure-request".into()));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(failed.is_err());
    assert!(store::read_registry(&path).unwrap().jobs.is_empty());
    assert_eq!(
        store
            .submit_once(work, Some("write-failure-request".into()))
            .unwrap(),
        1
    );
    let persisted = store::read_registry(&path).unwrap();
    assert_eq!(persisted.jobs.len(), 1);
    assert_eq!(persisted.next_id, 2);
}

#[test]
fn an_interrupted_staging_write_does_not_replace_the_authoritative_registry() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let work = spec(temp.path());
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store
        .submit_once(work.clone(), Some("before-interruption".into()))
        .unwrap();
    let authoritative = fs::read(path.join("registry.json")).unwrap();
    let partial = path.join(".next-0123456789abcdef0123456789abcdef");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)
        .unwrap();
    file.write_all(b"{\"version\":2,\"jobs\":[").unwrap();
    file.sync_all().unwrap();
    drop(file);
    drop(store); // Reopen after interruption before the atomic registry rename.
    let mut reopened = Store::open(path.clone()).unwrap();
    assert_eq!(
        reopened
            .submit_once(work, Some("before-interruption".into()))
            .unwrap(),
        1
    );
    assert_eq!(reopened.registry.jobs.len(), 1);
    assert_eq!(fs::read(path.join("registry.json")).unwrap(), authoritative);
    assert_eq!(fs::read(partial).unwrap(), b"{\"version\":2,\"jobs\":[");
}
