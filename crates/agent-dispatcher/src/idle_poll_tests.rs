use crate::{
    engine,
    model::{Config, ExitRecord, JobSpec, Phase, Registry, Resources},
    store::{self, IdleToken, Store},
    systemd::{Backend, Host, Unit},
};
use anyhow::Result;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

const NAMESPACE: &str = "0123456789abcdef0123456789abcdef";

fn config(disk: &Path) -> Config {
    Config {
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
        execution_enabled: true,
    }
}

fn registry(disk: &Path) -> Registry {
    Registry {
        version: 1,
        namespace: NAMESPACE.into(),
        next_id: 1,
        config: config(disk),
        jobs: vec![],
    }
}

fn spec(cwd: &Path, retention: bool) -> JobSpec {
    let limits = Resources {
        cpu_millis: 500,
        memory_bytes: 64 << 20,
        tasks: 8,
        disk_bytes: 8 << 20,
    };
    JobSpec {
        label: "idle poll fixture".into(),
        authorization_ref: "unit-test".into(),
        argv: vec!["/usr/bin/true".into()],
        cwd: cwd.into(),
        env: BTreeMap::new(),
        estimate: limits.clone(),
        limits,
        host_limits: None,
        timeout_seconds: 60,
        deadline_unix: None,
        cleanup_seconds: 0,
        exclusive_keys: vec![],
        retention: retention.then(|| crate::model::RetentionPolicy {
            acceptor: "operator-1".into(),
        }),
    }
}

fn seed_token(path: PathBuf, disk: &Path) -> IdleToken {
    let store = Store::init(path, registry(disk)).unwrap();
    store.idle_token().unwrap().expect("empty store is idle")
}

fn assert_cache_miss(token: &IdleToken) {
    assert!(!matches!(token.unchanged(), Ok(true)));
}

fn host() -> Host {
    Host {
        boot_id: "boot-test".into(),
        manager_cgroup: "/user.slice/user-1000.slice/user@1000.service".into(),
        controllers: "cpu memory pids".into(),
        logical_cpus: 4,
    }
}

#[derive(Default)]
struct FakeBackend {
    units: RefCell<BTreeMap<String, Unit>>,
    populated: RefCell<BTreeSet<String>>,
    starts: RefCell<Vec<u64>>,
    headroom_calls: Cell<usize>,
}

impl FakeBackend {
    fn finish_all(&self) {
        self.populated.borrow_mut().clear();
        for unit in self.units.borrow_mut().values_mut() {
            unit.active = "inactive".into();
            unit.sub = "dead".into();
        }
    }
}

impl Backend for FakeBackend {
    fn host(&self) -> Result<Host> {
        Ok(host())
    }

    fn headroom(&self, _: &Registry, _: &Host) -> Result<crate::scheduler::Headroom> {
        self.headroom_calls.set(self.headroom_calls.get() + 1);
        Ok(crate::scheduler::Headroom {
            memory_available: 1 << 30,
            disk_available: 1 << 30,
        })
    }

    fn inspect(&self, unit: &str) -> Result<Option<Unit>> {
        Ok(self.units.borrow().get(unit).cloned())
    }

    fn start(&self, path: &Path, registry: &Registry, job: &crate::model::Job) -> Result<()> {
        let persisted = store::read_registry(path)?;
        assert_eq!(
            persisted
                .jobs
                .iter()
                .find(|saved| saved.id == job.id)
                .unwrap()
                .phase,
            Phase::Starting
        );
        let cgroup = job.cgroup.clone().unwrap();
        self.starts.borrow_mut().push(job.id);
        self.populated.borrow_mut().insert(cgroup.clone());
        self.units.borrow_mut().insert(
            job.unit.clone(),
            Unit {
                description: registry.owner(job.id),
                active: "active".into(),
                sub: "running".into(),
                cgroup,
                exit: ExitRecord {
                    result: "success".into(),
                    code: 1,
                    status: 0,
                },
            },
        );
        Ok(())
    }

    fn stop(&self, unit: &str) -> Result<()> {
        let mut units = self.units.borrow_mut();
        let info = units.get_mut(unit).unwrap();
        self.populated.borrow_mut().remove(&info.cgroup);
        info.active = "inactive".into();
        info.sub = "dead".into();
        Ok(())
    }

    fn empty(&self, cgroup: &str) -> Result<bool> {
        Ok(!self.populated.borrow().contains(cgroup))
    }
}

#[test]
fn empty_and_terminal_only_snapshots_are_reusable_without_holding_registry_lock() {
    let temp = Arc::new(tempfile::tempdir().unwrap());
    let empty_path = temp.path().join("empty");
    let empty = Store::init(empty_path.clone(), registry(temp.path())).unwrap();
    let empty_token = empty.idle_token().unwrap().expect("empty store is idle");
    drop(empty);
    let backend = FakeBackend::default();
    assert!(empty_token.unchanged().unwrap());
    assert_eq!(backend.headroom_calls.get(), 0);
    let mut observed = Some(empty_token);
    assert!(
        engine::tick_until_observed(&empty_path, &backend, &host(), true, None, &mut observed)
            .unwrap()
            .is_empty()
    );
    let after_first = backend.headroom_calls.get();
    assert!(after_first > 0);
    assert!(observed.is_some());
    assert!(
        engine::tick_until_observed(&empty_path, &backend, &host(), true, None, &mut observed)
            .unwrap()
            .is_empty()
    );
    assert!(backend.headroom_calls.get() > after_first);

    let terminal_path = temp.path().join("terminal");
    let mut terminal = Store::init(terminal_path.clone(), registry(temp.path())).unwrap();
    let id = terminal.submit(spec(temp.path(), false)).unwrap();
    terminal.cancel(id).unwrap();
    let token = terminal
        .idle_token()
        .unwrap()
        .expect("terminal-only store is idle");
    drop(terminal);
    assert!(token.unchanged().unwrap());

    let (sent, received) = mpsc::channel();
    let keepalive = Arc::clone(&temp);
    let path = terminal_path;
    let opener = thread::spawn(move || {
        let result = Store::open(path)
            .map(drop)
            .map_err(|error| format!("{error:#}"));
        let _ = sent.send(result);
        drop(keepalive);
    });
    let opened = received
        .recv_timeout(Duration::from_secs(5))
        .expect("idle token must not retain the registry flock");
    assert!(
        opened.is_ok(),
        "Store::open failed while token was held: {opened:?}"
    );
    opener.join().unwrap();
    assert!(token.unchanged().unwrap());
}

#[test]
fn ordinary_submit_invalidates_observation_and_admits_once() {
    let temp = Arc::new(tempfile::tempdir().unwrap());
    let path = temp.path().join("state");
    let idle = seed_token(path.clone(), temp.path());
    let mut cached = Some(idle);
    let (sent, received) = mpsc::channel();
    let keepalive = Arc::clone(&temp);
    let cwd = temp.path().to_path_buf();
    let submit_path = path.clone();
    let submitter = thread::spawn(move || {
        let _keepalive = keepalive;
        let result = Store::open(submit_path)
            .and_then(|mut store| {
                let id = store.submit(spec(&cwd, false))?;
                Ok((id, store.idle_token()?.is_none()))
            })
            .map_err(|error| format!("{error:#}"));
        let _ = sent.send(result);
    });
    let (id, queued_has_no_token) = received
        .recv_timeout(Duration::from_secs(5))
        .expect("submit must proceed while idle token is held")
        .unwrap();
    submitter.join().unwrap();
    assert!(queued_has_no_token);
    assert_cache_miss(cached.as_ref().unwrap());
    let backend = FakeBackend::default();

    assert_eq!(
        engine::tick_until_observed(&path, &backend, &host(), true, None, &mut cached).unwrap(),
        vec![id]
    );
    assert_eq!(*backend.starts.borrow(), vec![id]);
    assert!(cached.is_none(), "active work must discard the idle token");
    assert!(
        engine::tick_until_observed(&path, &backend, &host(), true, None, &mut cached)
            .unwrap()
            .is_empty()
    );
    assert_eq!(*backend.starts.borrow(), vec![id]);
    assert!(Store::open(path).unwrap().idle_token().unwrap().is_none());
}

#[test]
fn pending_retained_reservation_never_gets_an_idle_token() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    store
        .submit_once(spec(temp.path(), true), Some("retained-request".into()))
        .unwrap();
    drop(store);

    let backend = FakeBackend::default();
    assert_eq!(
        engine::tick_until(&path, &backend, &host(), true, None)
            .unwrap()
            .len(),
        1
    );
    backend.finish_all();
    assert!(
        engine::tick_until(&path, &backend, &host(), true, None)
            .unwrap()
            .is_empty()
    );

    let store = Store::open(path).unwrap();
    let job = &store.registry.jobs[0];
    assert!(job.phase.is_terminal());
    assert!(
        job.reservation
            .as_ref()
            .is_some_and(|reservation| reservation.release.is_none())
    );
    assert!(store.idle_token().unwrap().is_none());
}

#[test]
fn same_bytes_replacement_and_deletion_miss_while_old_inode_is_pinned() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let token = seed_token(path.clone(), temp.path());
    let registry_path = path.join("registry.json");
    let old_metadata = fs::metadata(&registry_path).unwrap();
    let bytes = fs::read(&registry_path).unwrap();
    let replacement = path.join("replacement");
    fs::write(&replacement, &bytes).unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&replacement, &registry_path).unwrap();

    let new_metadata = fs::metadata(&registry_path).unwrap();
    assert_eq!(old_metadata.len(), new_metadata.len());
    assert_ne!(old_metadata.ino(), new_metadata.ino());
    assert_eq!(fs::read(&registry_path).unwrap(), bytes);
    assert_cache_miss(&token);

    fs::remove_file(&registry_path).unwrap();
    assert_cache_miss(&token);
}

#[test]
fn registry_and_private_directory_permission_changes_miss() {
    let temp = tempfile::tempdir().unwrap();
    let file_path = temp.path().join("file-state");
    let file_token = seed_token(file_path.clone(), temp.path());
    fs::set_permissions(
        file_path.join("registry.json"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert_cache_miss(&file_token);

    let dir_path = temp.path().join("dir-state");
    let dir_token = seed_token(dir_path.clone(), temp.path());
    fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cache_miss(&dir_token);
}
