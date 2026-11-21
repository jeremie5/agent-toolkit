#![cfg(target_os = "linux")]
use agent_dispatcher::{
    engine,
    model::*,
    scheduler::Headroom,
    store::{self, Store},
    systemd::{Backend, Host, Unit},
};
use anyhow::{Result, bail, ensure};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

struct Fake {
    units: RefCell<BTreeMap<String, Unit>>,
    populated: RefCell<BTreeSet<String>>,
    starts: RefCell<Vec<u64>>,
    fail_stop: bool,
    fail_launch: bool,
    fail_headroom: bool,
    disk: u64,
    expected_start_history: RefCell<Option<(usize, String)>>,
}
impl Fake {
    fn new() -> Self {
        Self {
            units: RefCell::new(BTreeMap::new()),
            populated: RefCell::new(BTreeSet::new()),
            starts: RefCell::new(Vec::new()),
            fail_stop: false,
            fail_launch: false,
            fail_headroom: false,
            disk: 1 << 30,
            expected_start_history: RefCell::new(None),
        }
    }
}
fn host() -> Host {
    Host {
        boot_id: "boot-a".into(),
        manager_cgroup: "/user.slice/user-1000.slice/user@1000.service".into(),
        controllers: "cpu memory pids".into(),
        logical_cpus: 4,
    }
}
impl Backend for Fake {
    fn host(&self) -> Result<Host> {
        Ok(host())
    }
    fn headroom(&self, _: &Registry, _: &Host) -> Result<Headroom> {
        if self.fail_headroom {
            bail!("headroom unavailable");
        }
        Ok(Headroom {
            memory_available: 1 << 30,
            disk_available: self.disk,
        })
    }
    fn inspect(&self, unit: &str) -> Result<Option<Unit>> {
        Ok(self.units.borrow().get(unit).cloned())
    }
    fn start(&self, path: &Path, registry: &Registry, job: &Job) -> Result<()> {
        // Reservation and identity MUST exist on disk before execution starts.
        let persisted = store::read_registry(path)?;
        assert_eq!(
            persisted
                .jobs
                .iter()
                .find(|j| j.id == job.id)
                .unwrap()
                .phase,
            Phase::Starting
        );
        if let Some((history_count, payload)) = self.expected_start_history.borrow().as_ref() {
            assert_eq!(registry.jobs.len(), *history_count + 2);
            assert_eq!(
                serde_json::to_vec(registry)?,
                serde_json::to_vec(&persisted)?,
                "Backend::start must receive the complete durable registry"
            );
            for (index, history) in registry.jobs.iter().take(*history_count).enumerate() {
                assert_eq!(history.id, index as u64 + 1);
                assert_eq!(history.phase, Phase::Succeeded);
                assert_eq!(history.spec.env.get("HISTORY_PAYLOAD"), Some(payload));
            }
            assert_eq!(registry.jobs[*history_count].phase, Phase::Queued);
            assert_eq!(registry.jobs[*history_count + 1].id, job.id);
            assert_eq!(registry.jobs[*history_count + 1].phase, Phase::Starting);
        }
        self.starts.borrow_mut().push(job.id);
        if self.fail_launch {
            bail!("uncertain launch");
        }
        let cgroup = job.cgroup.clone().unwrap();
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
                    code: 0,
                    status: 0,
                },
            },
        );
        Ok(())
    }
    fn stop(&self, unit: &str) -> Result<()> {
        if self.fail_stop {
            bail!("stop failure");
        }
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

fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let cfg = Config {
        budget: Resources {
            cpu_millis: 1000,
            memory_bytes: 128 << 20,
            tasks: 32,
            disk_bytes: 32 << 20,
        },
        interactive_memory_reserve_bytes: 64 << 20,
        disk_free_floor_bytes: 64 << 20,
        disk_path: dir.path().to_path_buf(),
        max_parallel: 2,
        bypass_limit: 2,
        poll_seconds: 1,
        stop_grace_seconds: 1,
        execution_enabled: true,
    };
    let registry = Registry {
        version: 1,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        next_id: 1,
        config: cfg,
        jobs: vec![],
    };
    Store::init(path.clone(), registry).unwrap();
    (dir, path)
}
fn submit(path: &Path, cwd: &Path) -> u64 {
    let limits = Resources {
        cpu_millis: 500,
        memory_bytes: 64 << 20,
        tasks: 8,
        disk_bytes: 8 << 20,
    };
    Store::open(path.to_path_buf())
        .unwrap()
        .submit(JobSpec {
            label: "fixture".into(),
            authorization_ref: "unit-test".into(),
            argv: vec!["/usr/bin/true".into()],
            cwd: cwd.to_path_buf(),
            env: BTreeMap::new(),
            estimate: limits.clone(),
            limits,
            timeout_seconds: 60,
            deadline_unix: None,
            cleanup_seconds: 0,
            exclusive_keys: vec![],
            retention: None,
            host_limits: None,
        })
        .unwrap()
}

#[test]
fn job_spec_deadline_fit_includes_cleanup_and_stop_grace_at_boundary() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    let mut spec = store::read_registry(&path).unwrap().jobs[0].spec.clone();
    spec.timeout_seconds = 10;
    spec.cleanup_seconds = 3;

    assert!(spec.fits_deadline(100, 116, 3));
    assert!(!spec.fits_deadline(100, 115, 3));
    assert!(!spec.fits_deadline(100, 116, 4));
}

#[test]
fn job_spec_deadline_fit_rejects_arithmetic_overflow() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    let mut spec = store::read_registry(&path).unwrap().jobs[0].spec.clone();
    spec.timeout_seconds = 10;
    spec.cleanup_seconds = 0;

    assert!(!spec.fits_deadline(u64::MAX - 10, u64::MAX, 1));
    spec.cleanup_seconds = u64::MAX;
    assert!(!spec.fits_deadline(1, u64::MAX, 1));
}

#[test]
fn legacy_job_spec_defaults_new_deadline_fields() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    let mut spec = store::read_registry(&path).unwrap().jobs[0].spec.clone();
    spec.deadline_unix = Some(1234);
    spec.cleanup_seconds = 17;
    let mut legacy = serde_json::to_value(spec).unwrap();
    let fields = legacy.as_object_mut().unwrap();
    fields.remove("deadline_unix");
    fields.remove("cleanup_seconds");

    let decoded: JobSpec = serde_json::from_value(legacy).unwrap();
    assert_eq!(decoded.deadline_unix, None);
    assert_eq!(decoded.cleanup_seconds, 0);
}

#[test]
fn expired_absolute_deadline_times_out_queued_job_without_launch() {
    let (dir, path) = setup();
    let id = submit(&path, dir.path());
    {
        let mut store = Store::open(path.clone()).unwrap();
        store.registry.jobs[0].spec.deadline_unix = Some(store::now().unwrap() - 1);
        store.save().unwrap();
    }

    let backend = Fake::new();
    assert!(
        engine::tick_until(&path, &backend, &host(), true, None)
            .unwrap()
            .is_empty()
    );

    let job = store::read_registry(&path).unwrap().jobs.remove(0);
    assert_eq!(job.id, id);
    assert_eq!(job.phase, Phase::TimedOut);
    assert_eq!(job.completion.unwrap().outcome, Phase::TimedOut);
    assert!(job.started_at.is_none());
    assert!(backend.starts.borrow().is_empty());
}

#[test]
fn finite_runner_window_preserves_job_that_cannot_fit() {
    let (dir, path) = setup();
    let id = submit(&path, dir.path());
    let window_end = store::now().unwrap().saturating_add(1);
    let backend = Fake::new();

    assert!(
        engine::tick_until(&path, &backend, &host(), true, Some(window_end))
            .unwrap()
            .is_empty()
    );

    let job = store::read_registry(&path).unwrap().jobs.remove(0);
    assert_eq!(job.id, id);
    assert_eq!(job.phase, Phase::Queued);
    assert!(job.started_at.is_none());
    assert!(job.completion.is_none());
    assert!(job.blocked_reason.is_some());
    assert!(backend.starts.borrow().is_empty());
}

#[test]
fn window_ineligible_fairness_barrier_does_not_block_younger_fitting_job() {
    let (dir, path) = setup();
    let older_id = submit(&path, dir.path());
    let younger_id = submit(&path, dir.path());
    {
        let mut store = Store::open(path.clone()).unwrap();
        store.registry.jobs[0].spec.timeout_seconds = 3600;
        store.registry.jobs[0].bypasses = store.registry.config.bypass_limit;
        store.registry.jobs[1].spec.timeout_seconds = 1;
        store.save().unwrap();
    }

    let window_end = store::now().unwrap().saturating_add(120);
    let backend = Fake::new();
    let started = engine::tick_until(&path, &backend, &host(), true, Some(window_end)).unwrap();

    assert_eq!(started, vec![younger_id]);
    assert_eq!(backend.starts.borrow().as_slice(), &[younger_id]);

    let registry = store::read_registry(&path).unwrap();
    let older = &registry.jobs[0];
    assert_eq!(older.id, older_id);
    assert_eq!(older.phase, Phase::Queued);
    assert!(!older.cancel_requested);
    assert_eq!(older.bypasses, registry.config.bypass_limit + 1);
    assert_eq!(
        older.blocked_reason.as_deref(),
        Some("cannot fit finite runner window; preserved for successor")
    );
    assert!(older.completion.is_none());

    let younger = &registry.jobs[1];
    assert_eq!(younger.id, younger_id);
    assert_eq!(younger.phase, Phase::Starting);
}

#[test]
fn admission_preserves_large_terminal_history_and_passes_full_durable_registry_to_start() {
    const HISTORY_COUNT: usize = 64;
    const HISTORY_PAYLOAD_BYTES: usize = 4 * 1024;

    let (dir, path) = setup();
    submit(&path, dir.path());
    let payload = "h".repeat(HISTORY_PAYLOAD_BYTES);
    let original_history = {
        let mut store = Store::open(path.clone()).unwrap();
        let template = store.registry.jobs[0].clone();
        let namespace = store.registry.namespace.clone();
        let mut jobs = Vec::with_capacity(HISTORY_COUNT + 2);
        let make_job = |id: u64| {
            let mut job = template.clone();
            job.id = id;
            job.unit = format!("ad{namespace}j{id}.service");
            job.log_ref = format!("journal:user-unit:{}", job.unit);
            job.submitted_at = id;
            job
        };

        for id in 1..=HISTORY_COUNT as u64 {
            let mut job = make_job(id);
            job.spec
                .env
                .insert("HISTORY_PAYLOAD".into(), payload.clone());
            job.complete(Phase::Succeeded, id, &namespace);
            jobs.push(job);
        }

        let excluded_id = HISTORY_COUNT as u64 + 1;
        let mut excluded = make_job(excluded_id);
        excluded.spec.timeout_seconds = 3600;
        jobs.push(excluded);
        let selected_id = excluded_id + 1;
        let mut selected = make_job(selected_id);
        selected.spec.timeout_seconds = 1;
        jobs.push(selected);

        let original_history = serde_json::to_vec(&jobs[..HISTORY_COUNT]).unwrap();
        store.registry.jobs = jobs;
        store.registry.next_id = selected_id + 1;
        store.save().unwrap();
        original_history
    };

    let window_end = store::now().unwrap().saturating_add(120);
    let backend = Fake::new();
    *backend.expected_start_history.borrow_mut() = Some((HISTORY_COUNT, payload));

    let started = engine::tick_until(&path, &backend, &host(), true, Some(window_end)).unwrap();
    let registry = store::read_registry(&path).unwrap();
    let excluded = &registry.jobs[HISTORY_COUNT];
    let selected = &registry.jobs[HISTORY_COUNT + 1];

    assert_eq!(started, vec![selected.id]);
    assert_eq!(backend.starts.borrow().as_slice(), &[selected.id]);
    assert_eq!(registry.jobs.len(), HISTORY_COUNT + 2);
    assert_eq!(
        serde_json::to_vec(&registry.jobs[..HISTORY_COUNT]).unwrap(),
        original_history,
        "terminal history must remain unchanged and in order"
    );
    assert_eq!(excluded.phase, Phase::Queued);
    assert_eq!(
        excluded.blocked_reason.as_deref(),
        Some("cannot fit finite runner window; preserved for successor")
    );
    assert_eq!(selected.phase, Phase::Starting);
    assert_eq!(selected.boot_id.as_deref(), Some("boot-a"));
    assert!(selected.started_at.is_some());
    assert!(selected.cgroup.is_some());
}

#[test]
fn reconciliation_preserves_large_terminal_history_and_completes_running_and_cleaning_jobs() {
    const HISTORY_COUNT: usize = 3_200;
    const HISTORY_PAYLOAD_BYTES: usize = 1_024;

    let (dir, path) = setup();
    submit(&path, dir.path());
    let backend = Fake::new();
    let original_history = {
        let mut store = Store::open(path.clone()).unwrap();
        let template = store.registry.jobs[0].clone();
        let namespace = store.registry.namespace.clone();
        let runner_host = host();
        let payload = "h".repeat(HISTORY_PAYLOAD_BYTES);
        let mut jobs = Vec::with_capacity(HISTORY_COUNT + 2);
        let make_job = |id: u64| {
            let mut job = template.clone();
            job.id = id;
            job.unit = format!("ad{namespace}j{id}.service");
            job.log_ref = format!("journal:user-unit:{}", job.unit);
            job.submitted_at = id;
            job
        };

        for id in 1..=HISTORY_COUNT as u64 {
            let mut job = make_job(id);
            job.spec
                .env
                .insert("HISTORY_PAYLOAD".into(), payload.clone());
            job.complete(Phase::Succeeded, id, &namespace);
            jobs.push(job);
        }

        let running_id = HISTORY_COUNT as u64 + 1;
        let mut running = make_job(running_id);
        running.phase = Phase::Running;
        running.started_at = Some(store::now().unwrap());
        running.boot_id = Some(runner_host.boot_id.clone());
        running.cgroup = Some(agent_dispatcher::systemd::expected_cgroup(
            &runner_host,
            &store.registry,
            &running,
        ));
        let running_exit = ExitRecord {
            result: "success".into(),
            code: 1,
            status: 0,
        };
        backend
            .populated
            .borrow_mut()
            .insert(running.cgroup.clone().unwrap());
        backend.units.borrow_mut().insert(
            running.unit.clone(),
            Unit {
                description: store.registry.owner(running.id),
                active: "active".into(),
                sub: "exited".into(),
                cgroup: running.cgroup.clone().unwrap(),
                exit: running_exit,
            },
        );
        jobs.push(running);

        let cleaning_id = running_id + 1;
        let mut cleaning = make_job(cleaning_id);
        cleaning.phase = Phase::Cleaning;
        cleaning.started_at = Some(store::now().unwrap());
        cleaning.boot_id = Some(runner_host.boot_id.clone());
        cleaning.cgroup = Some(agent_dispatcher::systemd::expected_cgroup(
            &runner_host,
            &store.registry,
            &cleaning,
        ));
        cleaning.cleanup_outcome = Some(Phase::TimedOut);
        let cleaning_exit = ExitRecord {
            result: "timeout".into(),
            code: 0,
            status: 0,
        };
        cleaning.exit = Some(cleaning_exit.clone());
        backend
            .populated
            .borrow_mut()
            .insert(cleaning.cgroup.clone().unwrap());
        backend.units.borrow_mut().insert(
            cleaning.unit.clone(),
            Unit {
                description: store.registry.owner(cleaning.id),
                active: "active".into(),
                sub: "running".into(),
                cgroup: cleaning.cgroup.clone().unwrap(),
                exit: cleaning_exit,
            },
        );
        jobs.push(cleaning);

        let original_history = serde_json::to_vec(&jobs[..HISTORY_COUNT]).unwrap();
        store.registry.jobs = jobs;
        store.registry.next_id = cleaning_id + 1;
        store.save().unwrap();
        drop(store);
        original_history
    };

    assert!(
        engine::tick(&path, &backend, &host(), false)
            .unwrap()
            .is_empty()
    );

    let registry = store::read_registry(&path).unwrap();
    assert_eq!(registry.jobs.len(), HISTORY_COUNT + 2);
    assert_eq!(
        serde_json::to_vec(&registry.jobs[..HISTORY_COUNT]).unwrap(),
        original_history,
        "terminal history must remain byte-for-byte unchanged and in order"
    );
    assert!(backend.starts.borrow().is_empty());
    assert!(backend.populated.borrow().is_empty());

    let running = &registry.jobs[HISTORY_COUNT];
    assert_eq!(running.id, HISTORY_COUNT as u64 + 1);
    assert_eq!(running.phase, Phase::Succeeded);
    let running_completion = running.completion.as_ref().unwrap();
    assert_eq!(running_completion.outcome, Phase::Succeeded);
    assert_eq!(
        running_completion.id,
        format!("{}:{}:completion:1", registry.namespace, running.id)
    );

    let cleaning = &registry.jobs[HISTORY_COUNT + 1];
    assert_eq!(cleaning.id, HISTORY_COUNT as u64 + 2);
    assert_eq!(cleaning.phase, Phase::TimedOut);
    let cleaning_completion = cleaning.completion.as_ref().unwrap();
    assert_eq!(cleaning_completion.outcome, Phase::TimedOut);
    assert_eq!(
        cleaning_completion.id,
        format!("{}:{}:completion:1", registry.namespace, cleaning.id)
    );
}

#[test]
fn restart_adopts_same_units_and_cleanup_failure_keeps_reservation() {
    let (dir, path) = setup();
    let a = submit(&path, dir.path());
    let b = submit(&path, dir.path());
    let c = submit(&path, dir.path());
    let mut backend = Fake::new();
    assert_eq!(
        engine::tick(&path, &backend, &host(), true).unwrap(),
        vec![a, b]
    );
    engine::tick(&path, &backend, &host(), true).unwrap();
    assert_eq!(*backend.starts.borrow(), vec![a, b]);
    Store::open(path.clone()).unwrap().cancel(a).unwrap();
    backend.fail_stop = true;
    assert!(engine::tick(&path, &backend, &host(), true).is_err());
    let registry = store::read_registry(&path).unwrap();
    assert_eq!(registry.jobs[0].phase, Phase::Cleaning);
    assert_eq!(registry.jobs[2].phase, Phase::Queued);
    backend.fail_stop = false;
    assert_eq!(
        engine::tick(&path, &backend, &host(), true).unwrap(),
        vec![c]
    );
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Cancelled
    );
}

#[test]
fn uncertain_launch_is_never_retried_and_boot_change_resolves_loss() {
    let (dir, path) = setup();
    let id = submit(&path, dir.path());
    let mut backend = Fake::new();
    backend.fail_launch = true;
    assert!(engine::tick(&path, &backend, &host(), true).is_err());
    backend.fail_launch = false;
    assert!(engine::tick(&path, &backend, &host(), true).is_err());
    assert_eq!(*backend.starts.borrow(), vec![id]);
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Starting
    );
    let mut new_host = host();
    new_host.boot_id = "boot-b".into();
    engine::tick(&path, &backend, &new_host, false).unwrap();
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Lost
    );
}

#[test]
fn foreign_unit_is_never_adopted_or_stopped() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    let backend = Fake::new();
    engine::tick(&path, &backend, &host(), true).unwrap();
    let unit = store::read_registry(&path).unwrap().jobs[0].unit.clone();
    backend
        .units
        .borrow_mut()
        .get_mut(&unit)
        .unwrap()
        .description = "foreign".into();
    Store::open(path.clone()).unwrap().cancel(1).unwrap();
    assert!(engine::tick(&path, &backend, &host(), false).is_err());
    assert_eq!(backend.units.borrow().get(&unit).unwrap().active, "active");
    assert!(
        store::read_registry(&path).unwrap().jobs[0]
            .phase
            .holds_resources()
    );
}

#[test]
fn successful_main_exit_still_stops_descendants_before_releasing_budget() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    let backend = Fake::new();
    engine::tick(&path, &backend, &host(), true).unwrap();
    let job = store::read_registry(&path).unwrap().jobs[0].clone();
    assert!(job.completion.is_none());
    {
        let mut units = backend.units.borrow_mut();
        let unit = units.get_mut(&job.unit).unwrap();
        unit.sub = "exited".into();
        unit.exit.code = 1;
    }
    assert!(
        backend
            .populated
            .borrow()
            .contains(job.cgroup.as_ref().unwrap())
    );
    engine::tick(&path, &backend, &host(), false).unwrap();
    assert!(backend.populated.borrow().is_empty());
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Succeeded
    );
    let completed = store::read_registry(&path).unwrap().jobs[0]
        .completion
        .clone()
        .unwrap();
    assert_eq!(completed.outcome, Phase::Succeeded);
}

#[test]
fn disk_floor_violation_stops_owned_jobs_and_admits_nothing() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    let mut backend = Fake::new();
    engine::tick(&path, &backend, &host(), true).unwrap();
    submit(&path, dir.path());
    backend.disk = 0;
    assert!(
        engine::tick(&path, &backend, &host(), true)
            .unwrap()
            .is_empty()
    );
    let registry = store::read_registry(&path).unwrap();
    assert_eq!(registry.jobs[0].phase, Phase::Failed);
    assert_eq!(registry.jobs[1].phase, Phase::Queued);
}

#[test]
fn timeout_and_queued_cancel_are_durable() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    submit(&path, dir.path());
    Store::open(path.clone()).unwrap().cancel(2).unwrap();
    let backend = Fake::new();
    engine::tick(&path, &backend, &host(), true).unwrap();
    {
        let mut store = Store::open(path.clone()).unwrap();
        store.registry.jobs[0].started_at = Some(0);
        store.save().unwrap();
    }
    engine::tick(&path, &backend, &host(), false).unwrap();
    let registry = store::read_registry(&path).unwrap();
    assert_eq!(registry.jobs[0].phase, Phase::TimedOut);
    assert_eq!(registry.jobs[1].phase, Phase::Cancelled);
}

#[test]
fn unavailable_admission_headroom_does_not_block_cancellation() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    let mut backend = Fake::new();
    engine::tick(&path, &backend, &host(), true).unwrap();
    Store::open(path.clone()).unwrap().cancel(1).unwrap();
    backend.fail_headroom = true;
    let mut changed_host = host();
    changed_host.logical_cpus = 0;
    engine::tick(&path, &backend, &changed_host, false).unwrap();
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Cancelled
    );
}

struct CrashBeforeSpawn(Fake);
impl Backend for CrashBeforeSpawn {
    fn host(&self) -> Result<Host> {
        self.0.host()
    }
    fn headroom(&self, registry: &Registry, host: &Host) -> Result<Headroom> {
        self.0.headroom(registry, host)
    }
    fn inspect(&self, unit: &str) -> Result<Option<Unit>> {
        self.0.inspect(unit)
    }
    fn start(&self, path: &Path, _: &Registry, job: &Job) -> Result<()> {
        let saved = store::read_registry(path)?;
        assert_eq!(
            saved.jobs.iter().find(|j| j.id == job.id).unwrap().phase,
            Phase::Starting
        );
        std::process::exit(77); // OS closes both state/runner locks; no process is spawned.
    }
    fn stop(&self, unit: &str) -> Result<()> {
        self.0.stop(unit)
    }
    fn empty(&self, cgroup: &str) -> Result<bool> {
        self.0.empty(cgroup)
    }
}

#[test]
#[ignore = "subprocess fixture invoked only by the crash durability test"]
fn crash_after_admission_fixture() {
    let path = std::env::var_os("AD_CRASH_FIXTURE_STATE").expect("fixture state is required");
    let path = std::path::PathBuf::from(path);
    let _runner = store::runner_lock(&path).unwrap();
    engine::tick(&path, &CrashBeforeSpawn(Fake::new()), &host(), true).unwrap();
    panic!("fixture should exit before backend launch");
}

#[test]
fn process_crash_after_admission_preserves_intent_without_duplicate_execution() {
    let (dir, path) = setup();
    submit(&path, dir.path());
    submit(&path, dir.path());
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_after_admission_fixture", "--ignored"])
        .env("AD_CRASH_FIXTURE_STATE", &path)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(77));
    let saved = store::read_registry(&path).unwrap();
    assert_eq!(saved.jobs[0].phase, Phase::Starting);
    assert_eq!(saved.jobs[1].phase, Phase::Queued);
    let _runner = store::runner_lock(&path).unwrap();
    let restarted = Fake::new();
    assert!(engine::tick(&path, &restarted, &host(), true).is_err());
    assert!(restarted.starts.borrow().is_empty());
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Starting
    );
}

struct Fencing {
    original: Fake,
    path: std::path::PathBuf,
    fail_ack: Cell<bool>,
    fail_empty: Cell<bool>,
    foreign_race: bool,
    populate_on_fence: bool,
    crash_stage: u8,
    checks: Cell<u8>,
}

impl Fencing {
    fn new(path: &Path) -> Self {
        Self {
            original: Fake::new(),
            path: path.to_path_buf(),
            fail_ack: Cell::new(false),
            fail_empty: Cell::new(false),
            foreign_race: false,
            populate_on_fence: false,
            crash_stage: 0,
            checks: Cell::new(0),
        }
    }
    fn marker(&self) -> std::path::PathBuf {
        self.path.join("fake-manager-retained-mask")
    }
    fn delayed_original_launch(&self) -> Result<()> {
        ensure!(
            !self.marker().exists(),
            "manager refuses delayed StartTransientUnit for masked name"
        );
        Ok(())
    }
}

impl Backend for Fencing {
    fn host(&self) -> Result<Host> {
        self.original.host()
    }
    fn headroom(&self, registry: &Registry, host: &Host) -> Result<Headroom> {
        self.original.headroom(registry, host)
    }
    fn inspect(&self, unit: &str) -> Result<Option<Unit>> {
        self.original.inspect(unit)
    }
    fn start(&self, path: &Path, registry: &Registry, job: &Job) -> Result<()> {
        self.original.start(path, registry, job)
    }
    fn stop(&self, unit: &str) -> Result<()> {
        self.original.stop(unit)
    }
    fn empty(&self, group: &str) -> Result<bool> {
        self.original.empty(group)
    }
    fn fence_launch(&self, path: &Path, _: &Registry, job: &Job) -> Result<()> {
        let saved = store::read_registry(path)?;
        assert_eq!(saved.version, 3);
        let saved = saved.jobs.iter().find(|j| j.id == job.id).unwrap();
        assert!(saved.launch_recovery.is_some());
        assert!(saved.phase.holds_resources());
        if self.crash_stage == 1 {
            std::process::exit(71);
        }
        ensure!(
            !self.foreign_race,
            "foreign unit won name race; cannot fence it"
        );
        std::fs::write(self.marker(), job.unit.as_bytes())?;
        std::fs::File::open(self.marker())?.sync_all()?;
        std::fs::File::open(path)?.sync_all()?;
        if self.populate_on_fence {
            self.original
                .populated
                .borrow_mut()
                .insert(job.cgroup.clone().unwrap());
        }
        if self.crash_stage == 2 {
            std::process::exit(72);
        }
        ensure!(
            !self.fail_ack.get(),
            "mask may exist but manager acknowledgment is uncertain"
        );
        Ok(())
    }
    fn verify_launch_fence(&self, _: &Registry, job: &Job) -> Result<()> {
        ensure!(
            !self.fail_ack.get() && self.marker().exists(),
            "manager mask not acknowledged"
        );
        ensure!(
            std::fs::read_to_string(self.marker())? == job.unit,
            "wrong mask identity"
        );
        Ok(())
    }
    fn launch_quiescent(&self, _: &Path, job: &Job) -> Result<()> {
        self.checks.set(self.checks.get() + 1);
        if self.crash_stage == 3 && self.checks.get() == 3 {
            std::process::exit(73);
        }
        ensure!(
            !self.fail_empty.get() && self.original.empty(job.cgroup.as_deref().unwrap())?,
            "exact process/cgroup absence unproved"
        );
        Ok(())
    }
}

fn unresolved() -> (tempfile::TempDir, std::path::PathBuf) {
    let (dir, path) = setup();
    submit(&path, dir.path());
    submit(&path, dir.path());
    let mut uncertain = Fake::new();
    uncertain.fail_launch = true;
    assert!(engine::tick(&path, &uncertain, &host(), true).is_err());
    (dir, path)
}

fn recover(path: &Path, backend: &Fencing) -> Result<()> {
    let saved = store::read_registry(path)?;
    agent_dispatcher::recovery::recover_launch(
        path,
        backend,
        1,
        &saved.namespace,
        &host().boot_id,
        &saved.jobs[0].unit,
    )
}

#[test]
fn explicit_recovery_fences_late_launch_and_preserves_unknown_without_replay() {
    let (_dir, path) = unresolved();
    let backend = Fencing::new(&path);
    recover(&path, &backend).unwrap();
    assert!(backend.delayed_original_launch().is_err());
    let saved = store::read_registry(&path).unwrap();
    assert_eq!(saved.version, 3);
    assert_eq!(saved.jobs[0].phase, Phase::Lost);
    assert!(saved.jobs[0].exit.is_none());
    assert!(saved.jobs[0].launch_recovery.is_some());
    let receipt = saved.jobs[0].completion.clone();
    recover(&path, &backend).unwrap();
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].completion,
        receipt
    );
    assert!(backend.original.starts.borrow().is_empty());
    assert_eq!(
        engine::tick(&path, &backend, &host(), true).unwrap(),
        vec![2]
    );
    assert!(backend.delayed_original_launch().is_err());
}

#[test]
fn uncertain_mask_acknowledgment_retains_reservation_and_restart_resumes() {
    let (_dir, path) = unresolved();
    let backend = Fencing::new(&path);
    backend.fail_ack.set(true);
    assert!(recover(&path, &backend).is_err());
    let saved = store::read_registry(&path).unwrap();
    assert_eq!(saved.jobs[0].phase, Phase::Starting);
    assert!(saved.jobs[0].completion.is_none());
    assert!(saved.jobs[0].launch_recovery.is_some());
    assert!(backend.marker().exists());
    assert!(engine::tick(&path, &backend, &host(), true).is_err());
    assert!(backend.original.starts.borrow().is_empty());
    let restarted = Fencing::new(&path);
    engine::tick(&path, &restarted, &host(), false).unwrap();
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Lost
    );
    assert!(restarted.original.starts.borrow().is_empty());
}

#[test]
fn quiescence_and_foreign_race_fail_closed() {
    let (_dir, path) = unresolved();
    let mut backend = Fencing::new(&path);
    backend.fail_empty.set(true);
    assert!(recover(&path, &backend).is_err());
    assert!(
        store::read_registry(&path).unwrap().jobs[0]
            .launch_recovery
            .is_none()
    );
    backend.fail_empty.set(false);
    backend.foreign_race = true;
    assert!(recover(&path, &backend).is_err());
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Starting
    );
    assert!(!backend.marker().exists());
}

#[test]
fn manager_fence_alone_cannot_release_a_remaining_descendant() {
    let (_dir, path) = unresolved();
    let mut backend = Fencing::new(&path);
    backend.populate_on_fence = true;
    assert!(recover(&path, &backend).is_err());
    let saved = store::read_registry(&path).unwrap();
    assert!(backend.marker().exists());
    assert_eq!(saved.jobs[0].phase, Phase::Starting);
    assert!(saved.jobs[0].completion.is_none());
    assert!(engine::tick(&path, &backend, &host(), true).is_err());
    assert!(backend.original.starts.borrow().is_empty());
    backend.original.populated.borrow_mut().clear();
    engine::tick(&path, &backend, &host(), false).unwrap();
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Lost
    );
}

#[test]
fn recovery_cannot_bypass_coordinator_lock_or_target_identity() {
    let (_dir, path) = unresolved();
    let backend = Fencing::new(&path);
    let owner = store::runner_lock(&path).unwrap();
    assert!(recover(&path, &backend).is_err());
    drop(owner);
    let saved = store::read_registry(&path).unwrap();
    assert!(
        agent_dispatcher::recovery::recover_launch(
            &path,
            &backend,
            1,
            "wrong",
            &host().boot_id,
            &saved.jobs[0].unit
        )
        .is_err()
    );
    assert!(
        agent_dispatcher::recovery::recover_launch(
            &path,
            &backend,
            1,
            &saved.namespace,
            "wrong-boot",
            &saved.jobs[0].unit
        )
        .is_err()
    );
    assert!(
        agent_dispatcher::recovery::recover_launch(
            &path,
            &backend,
            1,
            &saved.namespace,
            &host().boot_id,
            "wrong.service"
        )
        .is_err()
    );
    assert!(
        store::read_registry(&path).unwrap().jobs[0]
            .launch_recovery
            .is_none()
    );
}

#[test]
fn cancellation_does_not_convert_uncertain_execution_to_success_or_no_execution() {
    let (_dir, path) = unresolved();
    Store::open(path.clone()).unwrap().cancel(1).unwrap();
    recover(&path, &Fencing::new(&path)).unwrap();
    assert_eq!(
        store::read_registry(&path).unwrap().jobs[0].phase,
        Phase::Lost
    );
}

#[test]
fn recovery_record_cannot_be_downgraded_or_report_success() {
    let (_dir, path) = unresolved();
    recover(&path, &Fencing::new(&path)).unwrap();
    let mut saved = store::read_registry(&path).unwrap();
    saved.version = 2;
    assert!(saved.validate().is_err());
    saved.version = 3;
    saved.jobs[0].phase = Phase::Succeeded;
    assert!(saved.validate().is_err());
}

#[test]
fn fenced_recovery_after_a_real_boot_change_preserves_loss() {
    let (_dir, path) = unresolved();
    let backend = Fencing::new(&path);
    backend.fail_ack.set(true);
    assert!(recover(&path, &backend).is_err());
    let mut new_host = host();
    new_host.boot_id = "boot-b".into();
    engine::tick(&path, &backend, &new_host, false).unwrap();
    let saved = store::read_registry(&path).unwrap();
    assert_eq!(saved.jobs[0].phase, Phase::Lost);
    assert!(saved.jobs[0].exit.is_none());
    assert!(backend.original.starts.borrow().is_empty());
}

#[test]
#[ignore = "subprocess fixture only; fake manager and private state"]
fn launch_recovery_crash_fixture() {
    let path = std::path::PathBuf::from(std::env::var_os("AD_RECOVERY_STATE").unwrap());
    let mut backend = Fencing::new(&path);
    backend.crash_stage = std::env::var("AD_RECOVERY_CRASH_STAGE")
        .unwrap()
        .parse()
        .unwrap();
    recover(&path, &backend).unwrap();
    panic!("fixture must crash at requested durable boundary");
}

#[test]
fn process_crashes_before_fence_after_fence_and_after_cleanup_intent_resume_without_replay() {
    for stage in 1..=3 {
        let (_dir, path) = unresolved();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "launch_recovery_crash_fixture", "--ignored"])
            .env("AD_RECOVERY_STATE", &path)
            .env("AD_RECOVERY_CRASH_STAGE", stage.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(70 + stage));
        let saved = store::read_registry(&path).unwrap();
        assert_eq!(saved.version, 3);
        assert!(saved.jobs[0].phase.holds_resources());
        assert_eq!(
            saved.jobs[0].phase,
            if stage == 3 {
                Phase::Cleaning
            } else {
                Phase::Starting
            }
        );
        assert!(saved.jobs[0].completion.is_none());
        assert_eq!(saved.jobs[1].phase, Phase::Queued);
        let restarted = Fencing::new(&path);
        engine::tick(&path, &restarted, &host(), false).unwrap();
        assert_eq!(
            store::read_registry(&path).unwrap().jobs[0].phase,
            Phase::Lost
        );
        assert!(restarted.original.starts.borrow().is_empty());
        assert!(restarted.delayed_original_launch().is_err());
    }
}

struct NativeIntentOnly;
impl Backend for NativeIntentOnly {
    fn host(&self) -> Result<Host> {
        agent_dispatcher::systemd::Systemd.host()
    }
    fn headroom(&self, r: &Registry, h: &Host) -> Result<Headroom> {
        agent_dispatcher::systemd::Systemd.headroom(r, h)
    }
    fn inspect(&self, u: &str) -> Result<Option<Unit>> {
        agent_dispatcher::systemd::Systemd.inspect(u)
    }
    fn start(&self, _: &Path, _: &Registry, _: &Job) -> Result<()> {
        std::process::exit(74);
    }
    fn stop(&self, _: &str) -> Result<()> {
        bail!("intent-only fixture cannot stop units")
    }
    fn empty(&self, g: &str) -> Result<bool> {
        agent_dispatcher::systemd::Systemd.empty(g)
    }
}

#[test]
#[ignore = "explicit approved native probe only; persists intent but never starts a unit"]
fn native_unacknowledged_launch_fixture() {
    let path = std::path::PathBuf::from(std::env::var_os("AD_NATIVE_INTENT_STATE").unwrap());
    let saved = store::read_registry(&path).unwrap();
    assert_eq!(saved.jobs.len(), 1);
    assert_eq!(saved.jobs[0].spec.argv, vec!["/usr/bin/true"]);
    let _runner = store::runner_lock(&path).unwrap();
    let backend = NativeIntentOnly;
    engine::tick(&path, &backend, &backend.host().unwrap(), true).unwrap();
    panic!("fixture must exit after durable intent and before native launch");
}
