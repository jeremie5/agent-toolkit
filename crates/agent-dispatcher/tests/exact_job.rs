#![cfg(target_os = "linux")]
use agent_dispatcher::{
    engine::{self, ExactJobPass, ExactJobRequest},
    model::{
        Completion, Config, ExitRecord, HostLimits, Job, JobSpec, LaunchRecovery, Phase, Registry,
        ReleaseRequest, ReservationRelease, Resources, RetainedReservation, RetentionPolicy,
    },
    scheduler::Headroom,
    store::{self, Store},
    systemd::{self, Backend, Host, Unit},
};
use anyhow::{Context, Result, ensure};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Hooks {
    host: usize,
    headroom: usize,
    inspect: Vec<String>,
    start: Vec<u64>,
    stop: Vec<String>,
    empty: Vec<String>,
    fence: usize,
    verify_fence: usize,
    quiescent: usize,
}

struct Fake {
    calls: RefCell<Hooks>,
    units: RefCell<BTreeMap<String, Unit>>,
    populated: RefCell<BTreeSet<String>>,
    fail_start: Cell<bool>,
    refuse_start_before_enqueue: Cell<bool>,
    report_cgroup_nonempty: Cell<bool>,
    retain_population_after_stop: Cell<bool>,
    memory_available: Cell<u64>,
    disk_available: Cell<u64>,
    watched_stop: RefCell<Option<(PathBuf, u64)>>,
    cleaning_seen_before_stop: Cell<bool>,
    poll_seconds_mutation_path: RefCell<Option<PathBuf>>,
    reported_boot_id: RefCell<Option<String>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            calls: RefCell::new(Hooks::default()),
            units: RefCell::new(BTreeMap::new()),
            populated: RefCell::new(BTreeSet::new()),
            fail_start: Cell::new(false),
            refuse_start_before_enqueue: Cell::new(false),
            report_cgroup_nonempty: Cell::new(false),
            retain_population_after_stop: Cell::new(false),
            memory_available: Cell::new(1 << 30),
            disk_available: Cell::new(1 << 30),
            watched_stop: RefCell::new(None),
            cleaning_seen_before_stop: Cell::new(false),
            poll_seconds_mutation_path: RefCell::new(None),
            reported_boot_id: RefCell::new(None),
        }
    }

    fn hooks(&self) -> Hooks {
        self.calls.borrow().clone()
    }

    fn finish(&self, unit: &str) {
        let mut units = self.units.borrow_mut();
        let unit = units.get_mut(unit).unwrap();
        unit.sub = "exited".into();
        unit.exit = ExitRecord {
            result: "success".into(),
            code: 1,
            status: 0,
        };
    }

    fn mutate_poll_seconds_during_next_headroom(&self, path: &Path) {
        *self.poll_seconds_mutation_path.borrow_mut() = Some(path.to_path_buf());
    }

    fn report_boot_id(&self, boot_id: &str) {
        *self.reported_boot_id.borrow_mut() = Some(boot_id.into());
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
        self.calls.borrow_mut().host += 1;
        let mut host = host();
        if let Some(boot_id) = self.reported_boot_id.borrow().as_ref() {
            host.boot_id = boot_id.clone();
        }
        Ok(host)
    }

    fn headroom(&self, _: &Registry, _: &Host) -> Result<Headroom> {
        self.calls.borrow_mut().headroom += 1;
        let mutation_path = self.poll_seconds_mutation_path.borrow_mut().take();
        if let Some(path) = mutation_path {
            let mut state = Store::open(path)?;
            state.registry.config.poll_seconds += 1;
            state.save()?;
            drop(state);
        }
        Ok(Headroom {
            memory_available: self.memory_available.get(),
            disk_available: self.disk_available.get(),
        })
    }

    fn inspect(&self, unit: &str) -> Result<Option<Unit>> {
        self.calls.borrow_mut().inspect.push(unit.into());
        Ok(self.units.borrow().get(unit).cloned())
    }

    fn start(&self, path: &Path, registry: &Registry, job: &Job) -> Result<()> {
        self.calls.borrow_mut().start.push(job.id);
        let persisted = store::read_registry(path)?;
        let durable = persisted
            .jobs
            .iter()
            .find(|saved| saved.id == job.id)
            .context("target missing from saved registry")?;
        ensure!(
            durable.phase == Phase::Starting,
            "start preceded durable intent"
        );
        ensure!(
            serde_json::to_value(&persisted)? == serde_json::to_value(registry)?,
            "start did not receive the complete durable registry"
        );
        let expected_cgroup = systemd::expected_cgroup(&host(), registry, job);
        ensure!(
            job.cgroup.as_deref() == Some(expected_cgroup.as_str()),
            "start did not receive the target's expected cgroup"
        );
        if self.refuse_start_before_enqueue.get() {
            return Err(
                systemd::StartNotAttempted(anyhow::anyhow!("known pre-enqueue refusal")).into(),
            );
        }
        if self.fail_start.get() {
            anyhow::bail!("uncertain start result");
        }
        let cgroup = job.cgroup.clone().context("target cgroup missing")?;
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

    fn stop(&self, name: &str) -> Result<()> {
        self.calls.borrow_mut().stop.push(name.into());
        if let Some((path, id)) = self.watched_stop.borrow().clone() {
            let registry = store::read_registry(&path)?;
            let job = registry
                .jobs
                .iter()
                .find(|job| job.id == id)
                .context("watched target missing")?;
            let unit = self
                .units
                .borrow()
                .get(name)
                .cloned()
                .context("watched target unit missing")?;
            ensure!(job.unit == name, "stop did not name the watched target");
            ensure!(
                job.phase == Phase::Cleaning,
                "stop preceded durable cleanup intent"
            );
            ensure!(
                job.cgroup.as_deref() == Some(unit.cgroup.as_str()),
                "stop target cgroup changed"
            );
            ensure!(
                unit.description == registry.owner(id),
                "stop target owner changed"
            );
            self.cleaning_seen_before_stop.set(true);
        }
        let mut units = self.units.borrow_mut();
        let unit = units.get_mut(name).context("unknown fake unit")?;
        let cgroup = unit.cgroup.clone();
        if !self.retain_population_after_stop.get() {
            self.populated.borrow_mut().remove(&cgroup);
        }
        unit.active = "inactive".into();
        unit.sub = "dead".into();
        Ok(())
    }

    fn empty(&self, cgroup: &str) -> Result<bool> {
        self.calls.borrow_mut().empty.push(cgroup.into());
        Ok(!self.report_cgroup_nonempty.get() && !self.populated.borrow().contains(cgroup))
    }

    fn fence_launch(&self, _: &Path, _: &Registry, _: &Job) -> Result<()> {
        self.calls.borrow_mut().fence += 1;
        Ok(())
    }

    fn verify_launch_fence(&self, _: &Registry, _: &Job) -> Result<()> {
        self.calls.borrow_mut().verify_fence += 1;
        Ok(())
    }

    fn launch_quiescent(&self, _: &Path, _: &Job) -> Result<()> {
        self.calls.borrow_mut().quiescent += 1;
        Ok(())
    }
}

fn resources(cpu_millis: u64, memory_bytes: u64, tasks: u64, disk_bytes: u64) -> Resources {
    Resources {
        cpu_millis,
        memory_bytes,
        tasks,
        disk_bytes,
    }
}

fn spec(cwd: &Path) -> JobSpec {
    let limits = resources(100, 8 << 20, 2, 1 << 20);
    JobSpec {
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
    }
}

fn retained_spec(cwd: &Path) -> JobSpec {
    let mut job_spec = spec(cwd);
    job_spec.retention = Some(RetentionPolicy {
        acceptor: "fixture-acceptor".into(),
    });
    job_spec
}

fn setup() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let registry = Registry {
        version: 1,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        next_id: 1,
        config: Config {
            budget: resources(1000, 128 << 20, 32, 128 << 20),
            interactive_memory_reserve_bytes: 64 << 20,
            disk_free_floor_bytes: 64 << 20,
            disk_path: dir.path().to_path_buf(),
            max_parallel: 8,
            bypass_limit: 2,
            poll_seconds: 1,
            stop_grace_seconds: 1,
            execution_enabled: true,
        },
        jobs: vec![],
    };
    Store::init(path.clone(), registry).unwrap();
    (dir, path)
}

fn submit(path: &Path, _cwd: &Path, job_spec: JobSpec, request_id: &str) -> u64 {
    Store::open(path.to_path_buf())
        .unwrap()
        .submit_once(job_spec, Some(request_id.into()))
        .unwrap()
}

fn request(path: &Path, id: u64, admission_until_unix: u64) -> ExactJobRequest {
    let registry = store::read_registry(path).unwrap();
    let job = registry.jobs.iter().find(|job| job.id == id).unwrap();
    ExactJobRequest {
        job_id: id,
        expected_namespace: registry.namespace.clone(),
        expected_request_id: job.request_id.clone().unwrap(),
        expected_spec: job.spec.clone(),
        expected_config: registry.config.clone(),
        admission_until_unix,
    }
}

fn window_end() -> u64 {
    store::now().unwrap() + 3600
}

fn job(path: &Path, id: u64) -> Job {
    store::read_registry(path)
        .unwrap()
        .jobs
        .into_iter()
        .find(|job| job.id == id)
        .unwrap()
}

fn job_value(path: &Path, id: u64) -> serde_json::Value {
    serde_json::to_value(job(path, id)).unwrap()
}

fn release_request(path: &Path, id: u64) -> ReleaseRequest {
    let registry = store::read_registry(path).unwrap();
    let job = registry.jobs.iter().find(|job| job.id == id).unwrap();
    ReleaseRequest {
        job_id: id,
        expected_namespace: registry.namespace.clone(),
        expected_request_id: job.request_id.clone().unwrap(),
        expected_spec: job.spec.clone(),
        expected_config: registry.config.clone(),
        expected_hold_id: job.reservation.as_ref().unwrap().id.clone(),
        expected_completion: registry.terminal_completion(job).unwrap(),
        expected_boot_id: job.boot_id.clone().unwrap(),
        expected_unit: job.unit.clone(),
        expected_cgroup: job.cgroup.clone().unwrap(),
        evidence_id: "fixture-evidence".into(),
        evidence_sha256: "a".repeat(64),
        accepted_by: job.spec.retention.as_ref().unwrap().acceptor.clone(),
    }
}

fn finish_retained(path: &Path, cwd: &Path, request_id: &str) -> u64 {
    let id = submit(path, cwd, retained_spec(cwd), request_id);
    let backend = Fake::new();
    let exact_request = request(path, id, window_end());
    engine::run_exact_once(path, &backend, &exact_request).unwrap();
    engine::run_exact_once(path, &backend, &exact_request).unwrap();
    let running = job(path, id);
    backend.finish(&running.unit);
    engine::run_exact_once(path, &backend, &exact_request).unwrap();
    id
}

#[test]
fn unfinished_cli_keeps_completed_reservations_visible_until_explicit_release() {
    use std::os::unix::fs::MetadataExt;

    let (dir, path) = setup();
    let held = finish_retained(&path, dir.path(), "status-retained-fixture");
    let marker = dir.path().join("must-not-run");
    let mut queued_spec = spec(dir.path());
    queued_spec.argv = vec![
        "/usr/bin/touch".into(),
        marker.to_string_lossy().into_owned(),
    ];
    let peer = submit(&path, dir.path(), queued_spec, "status-queued-peer");
    let status = |args: &[&str]| {
        let registry_path = path.join("registry.json");
        let before = std::fs::read(&registry_path).unwrap();
        let identity = std::fs::metadata(&registry_path).unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-dispatcher"))
            .arg("--state-dir")
            .arg(&path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(&registry_path).unwrap(), before);
        let after = std::fs::metadata(&registry_path).unwrap();
        assert_eq!(
            (after.ino(), after.mtime(), after.mtime_nsec()),
            (identity.ino(), identity.mtime(), identity.mtime_nsec())
        );
        assert!(!marker.exists(), "status executed a queued payload");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };

    for acknowledged in [false, true] {
        if acknowledged {
            let completion = job(&path, held).completion.unwrap();
            Store::open(path.clone())
                .unwrap()
                .acknowledge(held, &completion.id, "fixture-consumer")
                .unwrap();
        }
        let result = status(&["status", "--unfinished"]);
        let jobs = result["jobs"].as_array().unwrap();
        let visible = jobs.iter().find(|j| j["id"] == held).unwrap();
        assert_eq!(visible["phase"], "succeeded");
        assert_eq!(
            visible["reservation"]["id"],
            job(&path, held).reservation.unwrap().id
        );
        assert!(visible["reservation"]["release"].is_null());
        assert_eq!(
            visible["completion"]["acknowledged_by"]
                .as_array()
                .unwrap()
                .len(),
            usize::from(acknowledged)
        );
        assert!(jobs.iter().any(|j| j["id"] == peer));
        assert_eq!(result["completed_jobs_omitted"], 0);
    }

    store::release_reservation_exact(&path, &release_request(&path, held)).unwrap();
    let result = status(&["status", "--unfinished"]);
    assert_eq!(result["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(result["jobs"][0]["id"], peer);
    assert_eq!(result["completed_jobs_omitted"], 1);
    let exact = status(&["status", &held.to_string()]);
    assert!(exact["reservation"]["release"].is_object());
}

fn set_phase(path: &Path, id: u64, phase: Phase) {
    let runner = host();
    let mut state = Store::open(path.to_path_buf()).unwrap();
    let mut target = state
        .registry
        .jobs
        .iter()
        .find(|job| job.id == id)
        .unwrap()
        .clone();
    target.phase = phase;
    target.started_at = Some(1);
    target.boot_id = Some(runner.boot_id.clone());
    target.cgroup = Some(systemd::expected_cgroup(&runner, &state.registry, &target));
    if phase == Phase::Cleaning {
        target.cleanup_outcome = Some(Phase::Failed);
    }
    let slot = state
        .registry
        .jobs
        .iter_mut()
        .find(|job| job.id == id)
        .unwrap();
    *slot = target;
    state.save().unwrap();
}

fn set_recovery(path: &Path, id: u64) {
    let runner = host();
    let mut state = Store::open(path.to_path_buf()).unwrap();
    state.registry.version = 3;
    let mut target = state
        .registry
        .jobs
        .iter()
        .find(|job| job.id == id)
        .unwrap()
        .clone();
    target.phase = Phase::Starting;
    if target.reservation.is_none() {
        target.started_at = Some(1);
    }
    target.boot_id = Some(runner.boot_id.clone());
    target.cgroup = Some(systemd::expected_cgroup(&runner, &state.registry, &target));
    target.launch_recovery = Some(LaunchRecovery {
        token: "0123456789abcdef0123456789abcdef".into(),
        boot_id: runner.boot_id,
        manager_cgroup: runner.manager_cgroup,
        requested_at: 1,
    });
    let slot = state
        .registry
        .jobs
        .iter_mut()
        .find(|job| job.id == id)
        .unwrap();
    *slot = target;
    state.save().unwrap();
}

fn assert_held(result: Result<ExactJobPass>) {
    let pass = result.expect("an ordinary selection hold should be returned as a pass");
    assert!(!pass.admitted);
    assert!(pass.held_reason.is_some());
}

#[test]
fn exact_request_mismatches_have_no_backend_effects_or_peer_writes() {
    for mismatch in [
        "id",
        "namespace",
        "request",
        "spec",
        "config-cpu",
        "config-memory",
        "config-tasks",
        "config-disk",
        "config-memory-reserve",
        "config-disk-floor",
        "config-disk-path",
        "config-parallel",
        "config-bypass",
        "config-poll",
        "config-stop-grace",
        "config-execution",
    ] {
        let (dir, path) = setup();
        let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
        let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
        let peer_before = job_value(&path, peer);
        let mut request = request(&path, target, window_end());
        match mismatch {
            "id" => request.job_id = peer,
            "namespace" => request.expected_namespace = "00000000000000000000000000000000".into(),
            "request" => request.expected_request_id.push_str("-changed"),
            "spec" => request.expected_spec.label.push_str("-changed"),
            "config-cpu" => request.expected_config.budget.cpu_millis += 1,
            "config-memory" => request.expected_config.budget.memory_bytes += 1,
            "config-tasks" => request.expected_config.budget.tasks += 1,
            "config-disk" => request.expected_config.budget.disk_bytes += 1,
            "config-memory-reserve" => {
                request.expected_config.interactive_memory_reserve_bytes += 1
            }
            "config-disk-floor" => request.expected_config.disk_free_floor_bytes += 1,
            "config-disk-path" => {
                request.expected_config.disk_path = dir.path().join("other-state")
            }
            "config-parallel" => request.expected_config.max_parallel += 1,
            "config-bypass" => request.expected_config.bypass_limit += 1,
            "config-poll" => request.expected_config.poll_seconds += 1,
            "config-stop-grace" => request.expected_config.stop_grace_seconds += 1,
            "config-execution" => request.expected_config.execution_enabled = false,
            _ => unreachable!(),
        }
        let backend = Fake::new();
        if let Ok(pass) = engine::run_exact_once(&path, &backend, &request) {
            assert!(!pass.admitted, "{mismatch} mismatch admitted work");
        }
        assert_eq!(
            backend.hooks(),
            Hooks::default(),
            "{mismatch} mismatch called backend"
        );
        assert_eq!(
            job_value(&path, peer),
            peer_before,
            "{mismatch} mismatch changed peer"
        );
    }
}

#[test]
fn exact_admission_revalidates_config_at_durable_reservation() {
    let (dir, path) = setup();
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let request = request(&path, target, window_end());
    let target_before = job_value(&path, target);
    let peer_before = job_value(&path, peer);
    let original_poll_seconds = store::read_registry(&path).unwrap().config.poll_seconds;
    let backend = Fake::new();
    // The fixture changes only current config while headroom is queried. This
    // creates drift after initial binding validation and before reservation.
    backend.mutate_poll_seconds_during_next_headroom(&path);

    let result = engine::run_exact_once(&path, &backend, &request);

    assert!(
        result.is_err(),
        "config drift must fail locked revalidation"
    );
    let hooks = backend.hooks();
    assert_eq!(hooks.host, 1);
    assert_eq!(hooks.headroom, 1);
    assert!(hooks.start.is_empty());
    assert!(hooks.inspect.is_empty());
    assert!(hooks.stop.is_empty());
    assert!(hooks.empty.is_empty());
    assert_eq!(hooks.fence, 0);
    assert_eq!(hooks.verify_fence, 0);
    assert_eq!(hooks.quiescent, 0);
    assert_eq!(job_value(&path, target), target_before);
    assert_eq!(job_value(&path, peer), peer_before);
    assert_eq!(job(&path, target).phase, Phase::Queued);
    // The only persisted change is the deliberate fixture mutation itself.
    assert_eq!(
        store::read_registry(&path).unwrap().config.poll_seconds,
        original_poll_seconds + 1
    );
}

#[test]
fn exact_pass_uses_the_existing_runner_lock() {
    let (dir, path) = setup();
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let before = job_value(&path, target);
    let runner = store::runner_lock(&path).unwrap();
    let backend = Fake::new();

    assert!(
        engine::run_exact_once(&path, &backend, &request(&path, target, window_end())).is_err()
    );

    assert_eq!(backend.hooks(), Hooks::default());
    assert_eq!(job_value(&path, target), before);
    drop(runner);
}

#[test]
fn exact_admission_starts_only_target_after_durable_reservation() {
    let (dir, path) = setup();
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let peer_before = job_value(&path, peer);
    let backend = Fake::new();

    let pass =
        engine::run_exact_once(&path, &backend, &request(&path, target, window_end())).unwrap();

    assert!(pass.admitted);
    assert_eq!(pass.job.id, target);
    assert_eq!(backend.hooks().start, vec![target]);
    assert_eq!(job(&path, target).phase, Phase::Starting);
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn exact_selection_respects_fifo_and_a_blocked_fairness_barrier() {
    let (dir, path) = setup();
    let earlier = submit(&path, dir.path(), spec(dir.path()), "earlier-request");
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let earlier_before = job_value(&path, earlier);
    let backend = Fake::new();
    assert_held(engine::run_exact_once(
        &path,
        &backend,
        &request(&path, target, window_end()),
    ));
    assert!(backend.hooks().start.is_empty());
    assert_eq!(job_value(&path, earlier), earlier_before);

    let (dir, path) = setup();
    let mut old_spec = spec(dir.path());
    old_spec.limits.cpu_millis = 900;
    old_spec.estimate.cpu_millis = 10;
    let old = submit(&path, dir.path(), old_spec, "old-request");
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let mut blocker_spec = spec(dir.path());
    blocker_spec.limits.cpu_millis = 200;
    blocker_spec.estimate.cpu_millis = 100;
    let blocker = submit(&path, dir.path(), blocker_spec, "blocker-request");
    set_phase(&path, blocker, Phase::Running);
    {
        let mut state = Store::open(path.clone()).unwrap();
        let bypass_limit = state.registry.config.bypass_limit;
        let old = state
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == old)
            .unwrap();
        old.bypasses = bypass_limit;
        old.blocked_reason = Some("configured hard-limit budget".into());
        state.save().unwrap();
    }
    let old_before = job_value(&path, old);
    let blocker_before = job_value(&path, blocker);
    let backend = Fake::new();
    assert_held(engine::run_exact_once(
        &path,
        &backend,
        &request(&path, target, window_end()),
    ));
    let hooks = backend.hooks();
    assert!(hooks.start.is_empty());
    assert!(hooks.inspect.is_empty());
    assert!(hooks.stop.is_empty());
    assert!(hooks.empty.is_empty());
    assert_eq!(hooks.verify_fence, 0);
    assert_eq!(hooks.quiescent, 0);
    assert_eq!(job_value(&path, old), old_before);
    assert_eq!(job_value(&path, blocker), blocker_before);
}

#[test]
fn exact_backfill_holds_for_unaccounted_older_live_queue_peers() {
    let (dir, path) = setup();
    let mut older_spec = spec(dir.path());
    older_spec.limits.cpu_millis = 900;
    older_spec.estimate.cpu_millis = 10;
    let older = submit(&path, dir.path(), older_spec, "older-request");
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let mut blocker_spec = spec(dir.path());
    blocker_spec.limits.cpu_millis = 200;
    blocker_spec.estimate.cpu_millis = 100;
    let blocker = submit(&path, dir.path(), blocker_spec, "blocker-request");
    set_phase(&path, blocker, Phase::Running);
    let bypass_limit = {
        let mut state = Store::open(path.clone()).unwrap();
        let bypass_limit = state.registry.config.bypass_limit;
        let older = state
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == older)
            .unwrap();
        older.bypasses = bypass_limit - 1;
        older.blocked_reason = Some("configured hard-limit budget".into());
        state.save().unwrap();
        bypass_limit
    };
    let older_before = job_value(&path, older);
    let target_before = job_value(&path, target);
    let blocker_before = job_value(&path, blocker);
    let registry = store::read_registry(&path).unwrap();
    let free = Headroom {
        memory_available: 1 << 30,
        disk_available: 1 << 30,
    };
    let ordinary_selection =
        agent_dispatcher::scheduler::next(&registry.jobs, &registry.config, &free).unwrap();
    assert_eq!(registry.jobs[ordinary_selection].id, target);
    let backend = Fake::new();
    let blocked_request = request(&path, target, window_end());

    for _ in 0..2 {
        assert_held(engine::run_exact_once(&path, &backend, &blocked_request));
        assert_eq!(job_value(&path, older), older_before);
        assert_eq!(job(&path, older).bypasses, bypass_limit - 1);
        assert_eq!(job_value(&path, target), target_before);
        assert_eq!(job_value(&path, blocker), blocker_before);
    }

    let hooks = backend.hooks();
    assert!(hooks.start.is_empty());
    assert!(hooks.inspect.is_empty());
    assert!(hooks.stop.is_empty());
    assert!(hooks.empty.is_empty());
    assert_eq!(hooks.verify_fence, 0);
    assert_eq!(hooks.quiescent, 0);
    assert_eq!(job_value(&path, older), older_before);
    assert_eq!(job(&path, older).bypasses, bypass_limit - 1);
    assert_eq!(job_value(&path, target), target_before);
    assert_eq!(job_value(&path, blocker), blocker_before);

    let (dir, path) = setup();
    let mut window_ineligible_spec = spec(dir.path());
    window_ineligible_spec.timeout_seconds = 7200;
    let older = submit(
        &path,
        dir.path(),
        window_ineligible_spec,
        "older-window-request",
    );
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let older_before = job_value(&path, older);
    let target_before = job_value(&path, target);
    let backend = Fake::new();
    let admission_until = window_end();
    let window_request = request(&path, target, admission_until);
    let registry = store::read_registry(&path).unwrap();
    let now = store::now().unwrap();
    let stop_grace = registry.config.stop_grace_seconds;
    let older_spec = &registry.jobs[0].spec;
    let target_spec = &registry.jobs[1].spec;
    assert!(older_spec.deadline_unix.is_none());
    assert!(!older_spec.fits_deadline(now, admission_until, stop_grace));
    assert!(target_spec.fits_deadline(now, admission_until, stop_grace));

    for _ in 0..2 {
        assert_held(engine::run_exact_once(&path, &backend, &window_request));
        assert_eq!(job_value(&path, older), older_before);
        assert_eq!(job(&path, older).bypasses, 0);
        assert_eq!(job_value(&path, target), target_before);
    }

    let hooks = backend.hooks();
    assert!(hooks.start.is_empty());
    assert!(hooks.inspect.is_empty());
    assert!(hooks.stop.is_empty());
    assert!(hooks.empty.is_empty());
    assert_eq!(hooks.verify_fence, 0);
    assert_eq!(hooks.quiescent, 0);
    assert_eq!(job_value(&path, older), older_before);
    assert_eq!(job(&path, older).bypasses, 0);
    assert_eq!(job_value(&path, target), target_before);
}

#[test]
fn resource_and_window_holds_do_not_backfill_another_job() {
    for case in ["hard-limit", "ram", "disk", "exclusive", "window"] {
        let (dir, path) = setup();
        let mut target_spec = spec(dir.path());
        let mut alternate_spec = spec(dir.path());
        let active_spec = spec(dir.path());
        let fake = Fake::new();
        let admission_until = match case {
            "hard-limit" => {
                target_spec.limits.cpu_millis = 900;
                target_spec.estimate.cpu_millis = 10;
                window_end()
            }
            "ram" => {
                target_spec.limits.memory_bytes = 80 << 20;
                target_spec.estimate.memory_bytes = 1 << 20;
                fake.memory_available.set(120 << 20);
                window_end()
            }
            "disk" => {
                target_spec.limits.disk_bytes = 64 << 20;
                fake.disk_available.set((64 << 20) + (9 << 20));
                window_end()
            }
            "exclusive" => {
                target_spec.exclusive_keys = vec!["shared-lock".into()];
                window_end()
            }
            "window" => {
                target_spec.timeout_seconds = 7200;
                alternate_spec.timeout_seconds = 1;
                store::now().unwrap() + 3600
            }
            _ => unreachable!(),
        };
        let target = submit(&path, dir.path(), target_spec, "target-request");
        let alternate = submit(&path, dir.path(), alternate_spec, "alternate-request");
        let active = if matches!(case, "hard-limit" | "ram" | "disk" | "exclusive") {
            let mut active_spec = active_spec;
            match case {
                "hard-limit" => {
                    active_spec.limits.cpu_millis = 200;
                    active_spec.estimate.cpu_millis = 100;
                }
                "ram" => {
                    active_spec.limits.memory_bytes = 32 << 20;
                    active_spec.estimate.memory_bytes = 1 << 20;
                }
                "disk" => active_spec.limits.disk_bytes = 8 << 20,
                "exclusive" => active_spec.exclusive_keys = vec!["shared-lock".into()],
                _ => unreachable!(),
            }
            let id = submit(&path, dir.path(), active_spec, "active-request");
            set_phase(&path, id, Phase::Running);
            Some(id)
        } else {
            None
        };
        let alternate_before = job_value(&path, alternate);
        let active_before = active.map(|id| job_value(&path, id));

        assert_held(engine::run_exact_once(
            &path,
            &fake,
            &request(&path, target, admission_until),
        ));

        assert!(fake.hooks().start.is_empty(), "{case} hold started work");
        assert!(
            fake.hooks().inspect.is_empty(),
            "{case} hold inspected a peer"
        );
        assert_eq!(
            job_value(&path, alternate),
            alternate_before,
            "{case} hold changed alternate"
        );
        if let (Some(id), Some(before)) = (active, active_before) {
            assert_eq!(
                job_value(&path, id),
                before,
                "{case} hold changed active peer"
            );
        }
    }
}

#[test]
fn exact_pass_preserves_expired_cancelled_and_active_peer_records() {
    let (dir, path) = setup();
    let mut expired_spec = spec(dir.path());
    expired_spec.deadline_unix = Some(0);
    let expired = submit(&path, dir.path(), expired_spec, "expired-request");
    let cancelled = submit(&path, dir.path(), spec(dir.path()), "cancelled-request");
    Store::open(path.clone())
        .unwrap()
        .cancel(cancelled)
        .unwrap();
    let running_expired = submit(
        &path,
        dir.path(),
        spec(dir.path()),
        "running-expired-request",
    );
    set_phase(&path, running_expired, Phase::Running);
    let mut state = Store::open(path.clone()).unwrap();
    state
        .registry
        .jobs
        .iter_mut()
        .find(|job| job.id == running_expired)
        .unwrap()
        .started_at = Some(0);
    state.save().unwrap();
    drop(state);
    let running_cancelled = submit(
        &path,
        dir.path(),
        spec(dir.path()),
        "running-cancelled-request",
    );
    set_phase(&path, running_cancelled, Phase::Running);
    {
        let mut state = Store::open(path.clone()).unwrap();
        state
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == running_cancelled)
            .unwrap()
            .cancel_requested = true;
        state.save().unwrap();
    }
    let cleaning = submit(&path, dir.path(), spec(dir.path()), "cleaning-request");
    set_phase(&path, cleaning, Phase::Cleaning);
    let recovery = submit(&path, dir.path(), spec(dir.path()), "recovery-request");
    set_recovery(&path, recovery);
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let peers = [
        expired,
        cancelled,
        running_expired,
        running_cancelled,
        cleaning,
        recovery,
    ];
    let before = peers.map(|id| job_value(&path, id));
    let backend = Fake::new();

    let pass =
        engine::run_exact_once(&path, &backend, &request(&path, target, window_end())).unwrap();

    assert!(pass.admitted);
    assert_eq!(backend.hooks().start, vec![target]);
    assert!(backend.hooks().stop.is_empty());
    assert!(backend.hooks().inspect.is_empty());
    assert!(backend.hooks().empty.is_empty());
    assert_eq!(backend.hooks().fence, 0);
    assert_eq!(backend.hooks().verify_fence, 0);
    assert_eq!(backend.hooks().quiescent, 0);
    assert_eq!(
        peers.map(|id| job_value(&path, id)),
        before,
        "only the requested target may be mutated"
    );
}

#[test]
fn uncertain_exact_launch_retains_reservation_and_is_never_retried() {
    let (dir, path) = setup();
    let target = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "target-request",
    );
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let peer_before = job_value(&path, peer);
    let backend = Fake::new();
    backend.fail_start.set(true);

    assert!(
        engine::run_exact_once(&path, &backend, &request(&path, target, window_end())).is_err()
    );
    let reserved = job(&path, target);
    assert_eq!(reserved.phase, Phase::Starting);
    assert!(reserved.last_error.is_some());
    assert!(reserved.reserves_resources());
    assert!(reserved.reservation.as_ref().unwrap().release.is_none());
    assert_eq!(backend.hooks().start, vec![target]);

    backend.fail_start.set(false);
    assert!(
        engine::run_exact_once(&path, &backend, &request(&path, target, window_end())).is_err()
    );
    assert_eq!(backend.hooks().start, vec![target]);
    assert!(backend.hooks().inspect.contains(&reserved.unit));
    assert_eq!(job(&path, target).phase, Phase::Starting);
    assert!(job(&path, target).reserves_resources());
    assert!(
        job(&path, target)
            .reservation
            .as_ref()
            .unwrap()
            .release
            .is_none()
    );
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn queue_wide_pre_enqueue_refusal_finishes_without_replay_and_allows_later_work() {
    let (dir, path) = setup();
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let backend = Fake::new();
    backend.refuse_start_before_enqueue.set(true);

    assert!(engine::tick(&path, &backend, &host(), true).is_err());

    let refused = job(&path, target);
    assert_eq!(refused.phase, Phase::Failed);
    assert_eq!(refused.completion.as_ref().unwrap().outcome, Phase::Failed);
    assert!(!refused.reserves_resources());
    assert_eq!(backend.hooks().start, vec![target]);
    assert!(backend.units.borrow().is_empty());
    assert!(backend.hooks().stop.is_empty());
    assert_eq!(backend.hooks().fence, 0);
    assert_eq!(backend.hooks().verify_fence, 0);
    assert_eq!(backend.hooks().quiescent, 0);

    backend.refuse_start_before_enqueue.set(false);
    assert_eq!(
        engine::tick(&path, &backend, &host(), true).unwrap(),
        vec![peer]
    );

    assert_eq!(backend.hooks().start, vec![target, peer]);
    assert_eq!(job(&path, target).phase, Phase::Failed);
    assert_eq!(job(&path, peer).phase, Phase::Starting);
    assert_eq!(backend.hooks().fence, 0);
    assert_eq!(backend.hooks().verify_fence, 0);
    assert_eq!(backend.hooks().quiescent, 0);
}

#[test]
fn exact_pre_enqueue_refusal_holds_retained_capacity_until_release() {
    let (dir, path) = setup();
    let mut retained = retained_spec(dir.path());
    retained.estimate.cpu_millis = 900;
    retained.limits.cpu_millis = 900;
    let target = submit(&path, dir.path(), retained, "target-request");
    let mut peer_spec = spec(dir.path());
    peer_spec.estimate.cpu_millis = 200;
    peer_spec.limits.cpu_millis = 200;
    let peer = submit(&path, dir.path(), peer_spec, "peer-request");
    let backend = Fake::new();
    backend.refuse_start_before_enqueue.set(true);
    let target_request = request(&path, target, window_end());

    assert!(engine::run_exact_once(&path, &backend, &target_request).is_err());

    let refused = job(&path, target);
    assert_eq!(refused.phase, Phase::Failed);
    assert_eq!(refused.completion.as_ref().unwrap().outcome, Phase::Failed);
    assert!(refused.reserves_resources());
    assert!(refused.reservation.as_ref().unwrap().release.is_none());
    assert_eq!(backend.hooks().start, vec![target]);
    assert!(backend.units.borrow().is_empty());
    assert!(backend.hooks().stop.is_empty());
    assert_eq!(backend.hooks().fence, 0);
    assert_eq!(backend.hooks().verify_fence, 0);
    assert_eq!(backend.hooks().quiescent, 0);

    let repeated = engine::run_exact_once(&path, &backend, &target_request).unwrap();
    assert!(!repeated.admitted);
    assert_eq!(repeated.job.phase, Phase::Failed);
    let peer_request = request(&path, peer, window_end());
    assert_held(engine::run_exact_once(&path, &backend, &peer_request));
    assert_eq!(backend.hooks().start, vec![target]);

    let release = release_request(&path, target);
    store::release_reservation_exact(&path, &release).unwrap();
    backend.refuse_start_before_enqueue.set(false);
    let admitted = engine::run_exact_once(&path, &backend, &peer_request).unwrap();

    assert!(admitted.admitted);
    assert_eq!(admitted.job.phase, Phase::Starting);
    assert_eq!(backend.hooks().start, vec![target, peer]);
    assert_eq!(job(&path, target).phase, Phase::Failed);
    assert!(
        job(&path, target)
            .reservation
            .as_ref()
            .unwrap()
            .release
            .is_some()
    );
    assert_eq!(backend.hooks().fence, 0);
    assert_eq!(backend.hooks().verify_fence, 0);
    assert_eq!(backend.hooks().quiescent, 0);
}

#[test]
fn exact_pre_enqueue_refusal_with_uncertain_unit_or_cgroup_stays_reserved() {
    for evidence in ["foreign-unit", "nonempty-cgroup"] {
        let (dir, path) = setup();
        let target = submit(
            &path,
            dir.path(),
            retained_spec(dir.path()),
            "target-request",
        );
        let backend = Fake::new();
        backend.refuse_start_before_enqueue.set(true);
        if evidence == "foreign-unit" {
            let registry = store::read_registry(&path).unwrap();
            let target_job = registry.jobs.iter().find(|job| job.id == target).unwrap();
            backend.units.borrow_mut().insert(
                target_job.unit.clone(),
                Unit {
                    description: "foreign owner".into(),
                    active: "active".into(),
                    sub: "running".into(),
                    cgroup: "/foreign/cgroup".into(),
                    exit: ExitRecord {
                        result: "success".into(),
                        code: 0,
                        status: 0,
                    },
                },
            );
        } else {
            backend.report_cgroup_nonempty.set(true);
        }
        let target_request = request(&path, target, window_end());

        assert!(engine::run_exact_once(&path, &backend, &target_request).is_err());

        let unresolved = job(&path, target);
        assert_eq!(unresolved.phase, Phase::Starting, "{evidence}");
        assert!(unresolved.reserves_resources(), "{evidence}");
        assert!(unresolved.completion.is_none(), "{evidence}");
        assert!(unresolved.reservation.as_ref().unwrap().release.is_none());
        assert_eq!(backend.hooks().start, vec![target]);
        assert!(backend.hooks().stop.is_empty());
        assert_eq!(backend.hooks().fence, 0);
        assert_eq!(backend.hooks().verify_fence, 0);
        assert_eq!(backend.hooks().quiescent, 0);

        backend.refuse_start_before_enqueue.set(false);
        assert!(engine::run_exact_once(&path, &backend, &target_request).is_err());
        let still_unresolved = job(&path, target);
        assert_eq!(still_unresolved.phase, Phase::Starting, "{evidence}");
        assert!(still_unresolved.reserves_resources(), "{evidence}");
        assert!(
            still_unresolved
                .reservation
                .as_ref()
                .unwrap()
                .release
                .is_none()
        );
        assert_eq!(backend.hooks().start, vec![target]);
    }
}

#[test]
fn exact_target_cleanup_is_durable_guarded_and_repeatable() {
    let (dir, path) = setup();
    let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let peer_before = job_value(&path, peer);
    let backend = Fake::new();
    let request = request(&path, target, window_end());
    engine::run_exact_once(&path, &backend, &request).unwrap();
    engine::run_exact_once(&path, &backend, &request).unwrap();
    let running = job(&path, target);
    assert_eq!(running.phase, Phase::Running);
    let exact_cgroup = running.cgroup.clone().unwrap();
    backend.finish(&running.unit);
    *backend.watched_stop.borrow_mut() = Some((path.clone(), target));

    let completed = engine::run_exact_once(&path, &backend, &request).unwrap();
    assert_eq!(job(&path, target).phase, Phase::Succeeded);
    assert!(backend.cleaning_seen_before_stop.get());
    assert_eq!(backend.hooks().empty, vec![exact_cgroup]);
    assert!(completed.job.completion.is_some());
    let stable = job(&path, target);
    let before_repeat = backend.hooks();

    let repeated = engine::run_exact_once(&path, &backend, &request).unwrap();

    assert_eq!(
        serde_json::to_value(&repeated.job).unwrap(),
        serde_json::to_value(&stable).unwrap()
    );
    assert_eq!(
        backend.hooks(),
        before_repeat,
        "completed target caused backend hooks"
    );
    assert_eq!(
        stable.completion.as_ref().unwrap().acknowledged_by,
        Vec::<String>::new()
    );
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn exact_cleanup_rejects_foreign_identity_and_retains_nonempty_cgroup() {
    for mismatch in ["owner", "boot", "cgroup", "nonempty"] {
        let (dir, path) = setup();
        let target = submit(&path, dir.path(), spec(dir.path()), "target-request");
        let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
        let peer_before = job_value(&path, peer);
        let backend = Fake::new();
        let request = request(&path, target, window_end());
        engine::run_exact_once(&path, &backend, &request).unwrap();
        engine::run_exact_once(&path, &backend, &request).unwrap();
        let running = job(&path, target);
        match mismatch {
            "owner" => {
                backend
                    .units
                    .borrow_mut()
                    .get_mut(&running.unit)
                    .unwrap()
                    .description = "different-owner".into();
            }
            "boot" => {
                let mut state = Store::open(path.clone()).unwrap();
                state
                    .registry
                    .jobs
                    .iter_mut()
                    .find(|job| job.id == target)
                    .unwrap()
                    .boot_id = Some("boot-old".into());
                state.save().unwrap();
            }
            "cgroup" => {
                backend
                    .units
                    .borrow_mut()
                    .get_mut(&running.unit)
                    .unwrap()
                    .cgroup = "/different/cgroup".into();
            }
            "nonempty" => backend.retain_population_after_stop.set(true),
            _ => unreachable!(),
        }
        backend.finish(&running.unit);
        let result = engine::run_exact_once(&path, &backend, &request);
        if mismatch == "nonempty" {
            assert!(result.is_err());
            let retained = job(&path, target);
            assert_eq!(retained.phase, Phase::Cleaning);
            assert!(retained.completion.is_none());
            assert!(backend.hooks().stop.contains(&retained.unit));
        } else {
            assert!(result.is_err());
            let retained = job(&path, target);
            assert_eq!(retained.phase, Phase::Running);
            assert!(retained.phase.holds_resources());
            assert!(retained.completion.is_none());
            assert!(backend.hooks().stop.is_empty());
        }
        assert_eq!(job_value(&path, peer), peer_before);
    }
}

#[test]
fn exact_pass_resumes_only_the_target_pending_launch_recovery() {
    let (dir, path) = setup();
    let recovery = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "recovery-request",
    );
    let backend = Fake::new();
    let exact_request = request(&path, recovery, window_end());
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    let launched = job(&path, recovery);
    let cgroup = launched.cgroup.clone().unwrap();
    backend.units.borrow_mut().remove(&launched.unit);
    backend.populated.borrow_mut().remove(&cgroup);
    set_recovery(&path, recovery);
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let peer_before = job_value(&path, peer);

    let pass = engine::run_exact_once(&path, &backend, &exact_request).unwrap();

    assert!(!pass.admitted);
    let recovered = job(&path, recovery);
    assert_eq!(recovered.phase, Phase::Lost);
    assert_eq!(recovered.completion.as_ref().unwrap().outcome, Phase::Lost);
    assert_eq!(backend.hooks().start, vec![recovery]);
    assert!(backend.hooks().inspect.is_empty());
    assert!(backend.hooks().stop.is_empty());
    assert!(backend.hooks().verify_fence >= 2);
    assert!(backend.hooks().quiescent >= 2);
    assert!(recovered.reserves_resources());
    assert!(recovered.reservation.as_ref().unwrap().release.is_none());
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn terminal_retained_peer_does_not_block_isolated_launch_recovery() {
    let (dir, path) = setup();
    let terminal_peer = finish_retained(&path, dir.path(), "terminal-peer-request");
    let peer_before = job_value(&path, terminal_peer);
    assert_eq!(job(&path, terminal_peer).phase, Phase::Succeeded);
    assert!(job(&path, terminal_peer).reserves_resources());

    let target = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "recovery-request",
    );
    let backend = Fake::new();
    backend.fail_start.set(true);
    let exact_request = request(&path, target, window_end());
    assert!(engine::run_exact_once(&path, &backend, &exact_request).is_err());
    let unresolved = job(&path, target);
    assert_eq!(unresolved.phase, Phase::Starting);
    assert!(unresolved.reservation.as_ref().unwrap().release.is_none());
    let namespace = store::read_registry(&path).unwrap().namespace;
    let expected_boot = unresolved.boot_id.clone().unwrap();

    agent_dispatcher::recovery::recover_launch(
        &path,
        &backend,
        target,
        &namespace,
        &expected_boot,
        &unresolved.unit,
    )
    .unwrap();

    let recovered = job(&path, target);
    assert_eq!(recovered.phase, Phase::Lost);
    assert!(recovered.reserves_resources());
    assert!(recovered.reservation.as_ref().unwrap().release.is_none());
    assert_eq!(backend.hooks().start, vec![target]);
    let peer_after = job(&path, terminal_peer);
    assert_eq!(peer_after.phase, Phase::Succeeded);
    assert!(peer_after.reserves_resources());
    assert_eq!(job_value(&path, terminal_peer), peer_before);
}

#[test]
fn queued_retained_cancellation_and_timeout_never_create_reservations() {
    for (expected_phase, cancel_first) in [(Phase::Cancelled, true), (Phase::TimedOut, false)] {
        let (dir, path) = setup();
        let mut retained = retained_spec(dir.path());
        if !cancel_first {
            retained.deadline_unix = Some(store::now().unwrap() - 1);
        }
        let target = submit(&path, dir.path(), retained, "target-request");
        if cancel_first {
            let mut state = Store::open(path.clone()).unwrap();
            state.cancel(target).unwrap();
        }
        let backend = Fake::new();

        let pass =
            engine::run_exact_once(&path, &backend, &request(&path, target, window_end())).unwrap();

        assert!(!pass.admitted);
        assert_eq!(pass.job.phase, expected_phase);
        assert!(pass.job.reservation.is_none());
        assert!(!pass.job.reserves_resources());
        assert!(backend.hooks().start.is_empty());
    }
}

#[test]
fn terminal_retention_holds_capacity_after_ack_until_exact_release() {
    let (dir, path) = setup();
    let mut retained = retained_spec(dir.path());
    retained.estimate.cpu_millis = 900;
    retained.limits.cpu_millis = 900;
    let target = submit(&path, dir.path(), retained, "retained-request");
    let mut peer_spec = spec(dir.path());
    peer_spec.estimate.cpu_millis = 200;
    peer_spec.limits.cpu_millis = 200;
    let peer = submit(&path, dir.path(), peer_spec, "peer-request");
    let backend = Fake::new();
    let exact_request = request(&path, target, window_end());
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    let running = job(&path, target);
    backend.finish(&running.unit);

    let completed = engine::run_exact_once(&path, &backend, &exact_request).unwrap();

    assert_eq!(completed.job.phase, Phase::Succeeded);
    assert!(!completed.job.phase.holds_resources());
    assert!(completed.job.reserves_resources());
    assert!(
        completed
            .job
            .reservation
            .as_ref()
            .unwrap()
            .release
            .is_none()
    );
    let completion_id = completed.job.completion.as_ref().unwrap().id.clone();
    {
        let mut state = Store::open(path.clone()).unwrap();
        let acknowledgment = state
            .acknowledge(target, &completion_id, "fixture-consumer")
            .unwrap();
        assert_eq!(acknowledgment.acknowledged_by, vec!["fixture-consumer"]);
    }
    let acknowledged = job(&path, target);
    assert!(acknowledged.reserves_resources());
    assert!(acknowledged.reservation.as_ref().unwrap().release.is_none());
    assert_eq!(
        acknowledged.completion.as_ref().unwrap().acknowledged_by,
        vec!["fixture-consumer"]
    );

    let peer_before = job_value(&path, peer);
    let peer_pass =
        engine::run_exact_once(&path, &backend, &request(&path, peer, window_end())).unwrap();
    assert!(!peer_pass.admitted);
    assert!(peer_pass.held_reason.is_some());
    assert_eq!(backend.hooks().start, vec![target]);
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn host_limited_aggregate_hold_blocks_peer_until_exact_release_under_runner_lock() {
    let (dir, path) = setup();
    let mut retained = retained_spec(dir.path());
    retained.estimate.cpu_millis = 900;
    retained.limits.cpu_millis = 900;
    retained.host_limits = Some(HostLimits {
        cpu_millis: 500,
        memory_bytes: 4 << 20,
        tasks: 2,
    });
    let target = submit(&path, dir.path(), retained, "retained-request");
    let mut peer_spec = spec(dir.path());
    peer_spec.estimate.cpu_millis = 200;
    peer_spec.limits.cpu_millis = 200;
    let peer = submit(&path, dir.path(), peer_spec, "peer-request");
    let backend = Fake::new();
    let exact_request = request(&path, target, window_end());
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    let running = job(&path, target);
    backend.finish(&running.unit);
    let completed = engine::run_exact_once(&path, &backend, &exact_request).unwrap();

    assert_eq!(completed.job.phase, Phase::Succeeded);
    assert_eq!(
        completed.job.spec.host_resources(),
        resources(500, 4 << 20, 2, 1 << 20)
    );
    assert!(completed.job.reserves_resources());
    let completion_id = completed.job.completion.as_ref().unwrap().id.clone();
    Store::open(path.clone())
        .unwrap()
        .acknowledge(target, &completion_id, "fixture-consumer")
        .unwrap();
    assert!(job(&path, target).reserves_resources());

    let valid = release_request(&path, target);
    let _runner = store::runner_lock(&path).unwrap();
    assert!(
        engine::tick(&path, &backend, &host(), true)
            .unwrap()
            .is_empty()
    );
    assert_eq!(backend.hooks().start, vec![target]);

    let released = store::release_reservation_exact(&path, &valid).unwrap();
    assert_eq!(released.request, valid);
    assert!(!job(&path, target).reserves_resources());
    assert_eq!(
        engine::tick(&path, &backend, &host(), true).unwrap(),
        vec![peer]
    );
    assert_eq!(backend.hooks().start, vec![target, peer]);
}

#[test]
fn retained_reservation_survives_boot_mismatch_with_existing_unit() {
    let (dir, path) = setup();
    let target = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "retained-request",
    );
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let peer_before = job_value(&path, peer);
    let backend = Fake::new();
    let exact_request = request(&path, target, window_end());
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    backend.report_boot_id("boot-b");

    assert!(engine::run_exact_once(&path, &backend, &exact_request).is_err());

    let retained = job(&path, target);
    assert_eq!(retained.phase, Phase::Running);
    assert!(retained.reserves_resources());
    assert!(retained.reservation.as_ref().unwrap().release.is_none());
    assert!(backend.hooks().stop.is_empty());
    assert_eq!(backend.hooks().start, vec![target]);
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn retained_reservation_survives_absent_unit_reboot_as_lost_completion() {
    let (dir, path) = setup();
    let target = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "retained-request",
    );
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let peer_before = job_value(&path, peer);
    let backend = Fake::new();
    let exact_request = request(&path, target, window_end());
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    let running = job(&path, target);
    let old_cgroup = running.cgroup.clone().unwrap();
    backend.units.borrow_mut().remove(&running.unit);
    backend.populated.borrow_mut().remove(&old_cgroup);
    backend.report_boot_id("boot-b");

    let pass = engine::run_exact_once(&path, &backend, &exact_request).unwrap();

    assert_eq!(pass.job.phase, Phase::Lost);
    assert_eq!(pass.job.completion.as_ref().unwrap().outcome, Phase::Lost);
    assert!(pass.job.reserves_resources());
    assert!(pass.job.reservation.as_ref().unwrap().release.is_none());
    assert!(backend.hooks().stop.is_empty());
    assert_eq!(backend.hooks().start, vec![target]);
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn pure_start_snapshot_guard_rejects_stale_or_invalid_intent() {
    let (dir, path) = setup();
    let target = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "retained-request",
    );
    let backend = Fake::new();
    engine::run_exact_once(&path, &backend, &request(&path, target, window_end())).unwrap();
    let expected = store::read_registry(&path).unwrap();
    let job = expected
        .jobs
        .iter()
        .find(|job| job.id == target)
        .unwrap()
        .clone();

    assert_eq!(
        engine::validate_start_snapshot(&expected, &expected, &job).unwrap(),
        &job
    );
    let mut changed_config = expected.clone();
    changed_config.config.poll_seconds += 1;
    assert!(engine::validate_start_snapshot(&changed_config, &expected, &job).is_err());

    let mut disabled_snapshot = expected.clone();
    disabled_snapshot.config.execution_enabled = false;
    assert!(engine::validate_start_snapshot(&disabled_snapshot, &disabled_snapshot, &job).is_err());

    let mut cancelled = expected.clone();
    cancelled
        .jobs
        .iter_mut()
        .find(|saved| saved.id == target)
        .unwrap()
        .cancel_requested = true;
    assert!(engine::validate_start_snapshot(&cancelled, &expected, &job).is_err());

    let mut not_starting = expected.clone();
    not_starting
        .jobs
        .iter_mut()
        .find(|saved| saved.id == target)
        .unwrap()
        .phase = Phase::Running;
    assert!(engine::validate_start_snapshot(&not_starting, &expected, &job).is_err());
    let running_job = not_starting
        .jobs
        .iter()
        .find(|saved| saved.id == target)
        .unwrap();
    assert!(engine::validate_start_snapshot(&not_starting, &not_starting, running_job).is_err());

    let mut revoked = expected.clone();
    revoked.version = 3;
    let actual = revoked
        .jobs
        .iter_mut()
        .find(|saved| saved.id == target)
        .unwrap();
    actual.launch_recovery = Some(LaunchRecovery {
        token: "0123456789abcdef0123456789abcdef".into(),
        boot_id: actual.boot_id.clone().unwrap(),
        manager_cgroup: host().manager_cgroup,
        requested_at: 1,
    });
    assert!(engine::validate_start_snapshot(&revoked, &expected, &job).is_err());
    assert_eq!(backend.hooks().start, vec![target]);
    assert!(backend.hooks().inspect.is_empty());
    assert!(backend.hooks().stop.is_empty());
}

#[test]
fn exact_release_checks_bindings_and_is_idempotent_without_releasing_peers() {
    let (dir, path) = setup();
    let target = finish_retained(&path, dir.path(), "retained-request");
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let completion_id = job(&path, target).completion.as_ref().unwrap().id.clone();
    {
        let mut state = Store::open(path.clone()).unwrap();
        state
            .acknowledge(target, &completion_id, "fixture-consumer")
            .unwrap();
    }
    let valid = release_request(&path, target);
    let target_before = job_value(&path, target);
    let peer_before = job_value(&path, peer);

    for mismatch in [
        "job",
        "namespace",
        "request",
        "spec",
        "config",
        "hold",
        "completion",
        "boot",
        "unit",
        "cgroup",
        "acceptor",
    ] {
        let mut altered = valid.clone();
        match mismatch {
            "job" => {
                altered.job_id = peer;
                altered.expected_hold_id =
                    format!("{}:{peer}:reservation:1", altered.expected_namespace);
                altered.expected_unit = format!("ad{}j{peer}.service", altered.expected_namespace);
                altered.expected_completion.id =
                    format!("{}:{peer}:completion:1", altered.expected_namespace);
            }
            "namespace" => {
                altered.expected_namespace = "fedcba9876543210fedcba9876543210".into();
                altered.expected_hold_id = format!(
                    "{}:{}:reservation:1",
                    altered.expected_namespace, altered.job_id
                );
                altered.expected_unit = format!(
                    "ad{}j{}.service",
                    altered.expected_namespace, altered.job_id
                );
                altered.expected_completion.id = format!(
                    "{}:{}:completion:1",
                    altered.expected_namespace, altered.job_id
                );
            }
            "request" => altered.expected_request_id.push_str("-changed"),
            "spec" => altered.expected_spec.label.push_str("-changed"),
            "config" => altered.expected_config.poll_seconds += 1,
            "hold" => altered.expected_hold_id.push_str("-changed"),
            "completion" => altered.expected_completion.finished_at += 1,
            "boot" => altered.expected_boot_id = "boot-other".into(),
            "unit" => altered.expected_unit.push_str("-other"),
            "cgroup" => altered.expected_cgroup.push_str("/other"),
            "acceptor" => altered.accepted_by = "other-acceptor".into(),
            _ => unreachable!(),
        }
        assert!(
            store::release_reservation_exact(&path, &altered).is_err(),
            "{mismatch} mismatch released the target"
        );
        assert_eq!(
            job_value(&path, target),
            target_before,
            "{mismatch} changed target"
        );
        assert_eq!(
            job_value(&path, peer),
            peer_before,
            "{mismatch} changed peer"
        );
    }

    let released = store::release_reservation_exact(&path, &valid).unwrap();
    assert_eq!(
        released.request.expected_completion.acknowledged_by,
        Vec::<String>::new()
    );
    assert_eq!(
        store::release_reservation_exact(&path, &valid).unwrap(),
        released,
        "identical release retry must return the committed receipt"
    );
    let released_job = job(&path, target);
    assert!(!released_job.reserves_resources());
    assert_eq!(
        released_job.reservation.as_ref().unwrap().release,
        Some(released.clone())
    );
    assert_eq!(
        released_job.completion.as_ref().unwrap().acknowledged_by,
        vec!["fixture-consumer"]
    );

    let mut changed_evidence_id = valid.clone();
    changed_evidence_id.evidence_id.push_str("-changed");
    assert!(store::release_reservation_exact(&path, &changed_evidence_id).is_err());
    let mut changed_digest = valid.clone();
    changed_digest.evidence_sha256 = "b".repeat(64);
    assert!(store::release_reservation_exact(&path, &changed_digest).is_err());
    assert_eq!(
        job_value(&path, target),
        serde_json::to_value(released_job).unwrap()
    );
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn exact_release_refuses_a_live_retained_job_without_mutating_peers() {
    let (dir, path) = setup();
    let target = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "retained-request",
    );
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let backend = Fake::new();
    let exact_request = request(&path, target, window_end());
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    engine::run_exact_once(&path, &backend, &exact_request).unwrap();
    let live = job(&path, target);
    assert_eq!(live.phase, Phase::Running);
    let registry = store::read_registry(&path).unwrap();
    let claimed = ReleaseRequest {
        job_id: live.id,
        expected_namespace: registry.namespace.clone(),
        expected_request_id: live.request_id.clone().unwrap(),
        expected_spec: live.spec.clone(),
        expected_config: registry.config.clone(),
        expected_hold_id: live.reservation.as_ref().unwrap().id.clone(),
        expected_completion: Completion {
            id: format!("{}:{}:completion:1", registry.namespace, live.id),
            outcome: Phase::Succeeded,
            finished_at: store::now().unwrap(),
            exit: None,
            log_ref: live.log_ref.clone(),
            acknowledged_by: Vec::new(),
        },
        expected_boot_id: live.boot_id.clone().unwrap(),
        expected_unit: live.unit.clone(),
        expected_cgroup: live.cgroup.clone().unwrap(),
        evidence_id: "fixture-evidence".into(),
        evidence_sha256: "a".repeat(64),
        accepted_by: live.spec.retention.as_ref().unwrap().acceptor.clone(),
    };
    let target_before = job_value(&path, target);
    let peer_before = job_value(&path, peer);

    assert!(store::release_reservation_exact(&path, &claimed).is_err());

    assert_eq!(job_value(&path, target), target_before);
    assert_eq!(job_value(&path, peer), peer_before);
    assert_eq!(backend.hooks().start, vec![target]);
}

#[test]
fn protected_jobs_keep_their_bindings_when_ordinary_history_leaves_id_gaps() {
    let (dir, path) = setup();
    let mut protected = Vec::new();
    for index in 0..3 {
        let ordinary = submit(
            &path,
            dir.path(),
            spec(dir.path()),
            &format!("ordinary-{index}"),
        );
        Store::open(path.clone()).unwrap().cancel(ordinary).unwrap();
        protected.push(finish_retained(
            &path,
            dir.path(),
            &format!("retained-{index}"),
        ));
    }
    let before: Vec<_> = protected.iter().map(|&id| job_value(&path, id)).collect();
    {
        let mut state = Store::open(path.clone()).unwrap();
        state
            .registry
            .jobs
            .retain(|job| job.spec.retention.is_some());
        state.save().unwrap();
        assert_eq!(
            state
                .registry
                .jobs
                .iter()
                .map(|job| job.id)
                .collect::<Vec<_>>(),
            protected
        );
    }
    for &id in &protected {
        let mut state = Store::open(path.clone()).unwrap();
        state
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == id)
            .unwrap()
            .spec
            .label
            .push_str("-changed");
        assert!(
            state.save().is_err(),
            "protected binding changed after ordinary history removal"
        );
        drop(state);
        assert_eq!(
            protected
                .iter()
                .map(|&id| job_value(&path, id))
                .collect::<Vec<_>>(),
            before
        );
    }
}

#[test]
fn public_save_cannot_delete_rebind_or_forge_a_retained_release() {
    for mutation in [
        "delete",
        "rebind",
        "release",
        "policy",
        "reservation",
        "config",
    ] {
        let (dir, path) = setup();
        let target = finish_retained(&path, dir.path(), "retained-request");
        let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
        let before = job_value(&path, target);
        let peer_before = job_value(&path, peer);
        let forged_request = release_request(&path, target);
        let released_at = forged_request.expected_completion.finished_at;
        let mut state = Store::open(path.clone()).unwrap();
        let index = state
            .registry
            .jobs
            .iter()
            .position(|job| job.id == target)
            .unwrap();
        match mutation {
            "delete" => {
                state.registry.jobs.remove(index);
            }
            "rebind" => {
                state.registry.jobs[index].spec.label.push_str("-changed");
            }
            "release" => {
                state.registry.jobs[index]
                    .reservation
                    .as_mut()
                    .unwrap()
                    .release = Some(ReservationRelease {
                    request: forged_request,
                    released_at,
                });
            }
            "policy" => {
                state.registry.jobs[index].spec.retention = None;
                state.registry.jobs[index].reservation = None;
            }
            "reservation" => {
                state.registry.jobs[index].reservation = None;
                state.registry.jobs[index].started_at = None;
            }
            "config" => state.registry.config.poll_seconds += 1,
            _ => unreachable!(),
        };
        assert!(
            state.save().is_err(),
            "ordinary save bypassed {mutation} guard"
        );
        drop(state);
        assert_eq!(
            job_value(&path, target),
            before,
            "{mutation} reached durable state"
        );
        assert_eq!(
            job_value(&path, peer),
            peer_before,
            "{mutation} changed peer"
        );
    }
}

#[test]
fn public_save_cannot_create_a_retained_admission_from_queued_state() {
    let (dir, path) = setup();
    let target = submit(
        &path,
        dir.path(),
        retained_spec(dir.path()),
        "retained-request",
    );
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let before = serde_json::to_value(store::read_registry(&path).unwrap()).unwrap();
    let mut state = Store::open(path.clone()).unwrap();
    let index = state
        .registry
        .jobs
        .iter()
        .position(|job| job.id == target)
        .unwrap();
    let namespace = state.registry.namespace.clone();
    let mut candidate = state.registry.jobs[index].clone();
    candidate.phase = Phase::Starting;
    candidate.started_at = Some(store::now().unwrap());
    candidate.boot_id = Some(host().boot_id.clone());
    candidate.cgroup = Some(systemd::expected_cgroup(
        &host(),
        &state.registry,
        &candidate,
    ));
    candidate.reservation = Some(Box::new(RetainedReservation {
        id: format!("{namespace}:{target}:reservation:1"),
        release: None,
    }));
    state.registry.jobs[index] = candidate;

    assert!(
        state.save().is_err(),
        "ordinary save minted a retained reservation"
    );
    drop(state);

    assert_eq!(
        serde_json::to_value(store::read_registry(&path).unwrap()).unwrap(),
        before
    );
    assert_eq!(job(&path, target).phase, Phase::Queued);
    assert!(job(&path, target).reservation.is_none());
    assert_eq!(job(&path, peer).phase, Phase::Queued);
}

#[test]
fn public_save_cannot_forge_retained_completion_or_cleanup_from_starting() {
    for mutation in ["completion", "cleanup"] {
        let (dir, path) = setup();
        let target = submit(
            &path,
            dir.path(),
            retained_spec(dir.path()),
            "retained-request",
        );
        let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
        let backend = Fake::new();
        let exact_request = request(&path, target, window_end());
        let launched = engine::run_exact_once(&path, &backend, &exact_request).unwrap();
        assert_eq!(launched.job.phase, Phase::Starting);
        let target_before = job_value(&path, target);
        let peer_before = job_value(&path, peer);
        let mut state = Store::open(path.clone()).unwrap();
        let namespace = state.registry.namespace.clone();
        let target_job = state
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == target)
            .unwrap();
        match mutation {
            "completion" => {
                target_job.complete(Phase::Succeeded, store::now().unwrap(), &namespace)
            }
            "cleanup" => {
                target_job.phase = Phase::Cleaning;
                target_job.cleanup_outcome = Some(Phase::Succeeded);
            }
            _ => unreachable!(),
        }
        state
            .registry
            .validate()
            .expect("candidate remains structurally valid");

        assert!(
            state.save().is_err(),
            "ordinary save forged retained {mutation}"
        );
        drop(state);
        assert_eq!(job_value(&path, target), target_before);
        assert_eq!(job_value(&path, peer), peer_before);
    }
}

#[test]
fn public_save_cannot_revoke_retained_cancellation_or_launch_recovery() {
    for mutation in ["cancellation", "launch-recovery"] {
        let (dir, path) = setup();
        let target = submit(
            &path,
            dir.path(),
            retained_spec(dir.path()),
            "retained-request",
        );
        let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
        let backend = Fake::new();
        backend.fail_start.set(true);
        let exact_request = request(&path, target, window_end());
        assert!(engine::run_exact_once(&path, &backend, &exact_request).is_err());

        if mutation == "cancellation" {
            Store::open(path.clone()).unwrap().cancel(target).unwrap();
        } else {
            set_recovery(&path, target);
        }
        let before = job_value(&path, target);
        let peer_before = job_value(&path, peer);
        let mut state = Store::open(path.clone()).unwrap();
        let target_job = state
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == target)
            .unwrap();
        match mutation {
            "cancellation" => target_job.cancel_requested = false,
            "launch-recovery" => target_job.launch_recovery = None,
            _ => unreachable!(),
        }

        assert!(
            state.save().is_err(),
            "ordinary save bypassed {mutation} rollback guard"
        );
        drop(state);
        assert_eq!(job_value(&path, target), before);
        assert_eq!(job_value(&path, peer), peer_before);
    }
}

#[test]
fn stale_snapshot_cannot_undo_committed_release_and_later_config_change_is_allowed() {
    let (dir, path) = setup();
    let target = finish_retained(&path, dir.path(), "retained-request");
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let stale_snapshot = store::read_registry(&path).unwrap();
    let valid = release_request(&path, target);
    let peer_before = job_value(&path, peer);
    let released = store::release_reservation_exact(&path, &valid).unwrap();

    {
        let mut state = Store::open(path.clone()).unwrap();
        state.registry.config.poll_seconds += 1;
        state.save().unwrap();
    }
    assert_eq!(
        store::release_reservation_exact(&path, &valid).unwrap(),
        released,
        "identical release retry remains idempotent after a later config change"
    );
    {
        // The integration surface exposes a stale Registry snapshot, not the
        // Store's private encoded-byte cache. Replaying that public stale view
        // must still be rejected against the committed durable receipt.
        let mut state = Store::open(path.clone()).unwrap();
        state.registry = stale_snapshot;
        assert!(state.save().is_err());
    }

    let registry = store::read_registry(&path).unwrap();
    let durable = registry.jobs.iter().find(|job| job.id == target).unwrap();
    assert_eq!(
        registry.config.poll_seconds,
        valid.expected_config.poll_seconds + 1
    );
    assert_eq!(
        durable.reservation.as_ref().unwrap().release,
        Some(released)
    );
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn exact_release_refuses_a_busy_registry_writer() {
    let (dir, path) = setup();
    let target = finish_retained(&path, dir.path(), "retained-request");
    let peer = submit(&path, dir.path(), spec(dir.path()), "peer-request");
    let peer_before = job_value(&path, peer);
    let valid = release_request(&path, target);
    let target_before = job_value(&path, target);
    let held_store = Store::open(path.clone()).unwrap();

    let result = store::release_reservation_exact(&path, &valid);

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("registry writer busy")
    );
    drop(held_store);
    assert_eq!(job_value(&path, target), target_before);
    assert_eq!(job_value(&path, peer), peer_before);
}

#[test]
fn ordinary_jobs_omit_optional_retention_representation() {
    let (dir, path) = setup();
    let target = submit(&path, dir.path(), spec(dir.path()), "ordinary-request");
    let job = job(&path, target);
    let spec_value = serde_json::to_value(&job.spec).unwrap();
    let job_value = serde_json::to_value(&job).unwrap();

    assert_eq!(job.spec.retention, None);
    assert!(job.reservation.is_none());
    assert!(!spec_value.as_object().unwrap().contains_key("retention"));
    assert!(!job_value.as_object().unwrap().contains_key("reservation"));
    let decoded: JobSpec = serde_json::from_value(spec_value).unwrap();
    assert_eq!(decoded.retention, None);
}

#[test]
fn absent_host_limits_preserve_the_legacy_job_spec_shape() {
    let (dir, _) = setup();
    let job_spec = spec(dir.path());
    let legacy_shape = serde_json::to_value(&job_spec).unwrap();

    assert!(
        !legacy_shape
            .as_object()
            .unwrap()
            .contains_key("host_limits")
    );
    let decoded: JobSpec = serde_json::from_value(legacy_shape).unwrap();
    assert_eq!(decoded, job_spec);
}

#[test]
fn host_limits_require_retention_and_must_fit_aggregate_limits() {
    let (dir, path) = setup();
    let config = store::read_registry(&path).unwrap().config;
    let mut job_spec = spec(dir.path());
    job_spec.host_limits = Some(HostLimits {
        cpu_millis: 10,
        memory_bytes: 1 << 20,
        tasks: 2,
    });
    assert!(job_spec.validate(&config).is_err());

    job_spec.retention = Some(RetentionPolicy {
        acceptor: "fixture-acceptor".into(),
    });
    assert!(job_spec.validate(&config).is_ok());

    for host in [
        HostLimits {
            cpu_millis: 9,
            memory_bytes: 1 << 20,
            tasks: 2,
        },
        HostLimits {
            cpu_millis: 10,
            memory_bytes: (1 << 20) - 1,
            tasks: 2,
        },
        HostLimits {
            cpu_millis: 10,
            memory_bytes: 1 << 20,
            tasks: 1,
        },
        HostLimits {
            cpu_millis: job_spec.limits.cpu_millis + 1,
            memory_bytes: 1 << 20,
            tasks: 2,
        },
        HostLimits {
            cpu_millis: 10,
            memory_bytes: job_spec.limits.memory_bytes + 1,
            tasks: 2,
        },
        HostLimits {
            cpu_millis: 10,
            memory_bytes: 1 << 20,
            tasks: job_spec.limits.tasks + 1,
        },
    ] {
        let mut invalid = job_spec.clone();
        invalid.host_limits = Some(host);
        assert!(invalid.validate(&config).is_err());
    }
}

#[test]
fn host_resources_applies_host_caps_and_keeps_aggregate_disk_reservation() {
    let (dir, _) = setup();
    let mut job_spec = spec(dir.path());
    let aggregate = resources(2_000, 6_u64 << 30, 256, 1_u64 << 30);
    job_spec.estimate = aggregate.clone();
    job_spec.limits = aggregate;
    job_spec.retention = Some(RetentionPolicy {
        acceptor: "fixture-acceptor".into(),
    });
    job_spec.host_limits = Some(HostLimits {
        cpu_millis: 500,
        memory_bytes: 7_u64 << 29,
        tasks: 128,
    });

    assert_eq!(
        job_spec.host_resources(),
        resources(500, 7_u64 << 29, 128, 1_u64 << 30)
    );
}
