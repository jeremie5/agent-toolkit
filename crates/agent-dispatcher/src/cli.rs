use crate::{
    engine,
    model::{Config, JobSpec, Phase, Registry, ReleaseRequest},
    recovery,
    store::{self, Store},
    systemd::{self, Backend, Systemd},
    usage,
    wait::{self, WaitReport},
};
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

#[derive(Parser)]
#[command(
    version,
    about = "Durable local admission queue for already authorized agent jobs"
)]
struct Cli {
    #[arg(long, global = true, env = "AGENT_DISPATCHER_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Serialize)]
struct ConfigureSummary<'a> {
    version: u32,
    namespace: &'a str,
    next_id: u64,
    job_count: usize,
    config: &'a Config,
}

#[derive(Serialize)]
struct UnfinishedStatus<'a> {
    version: u32,
    namespace: &'a str,
    next_id: u64,
    config: &'a Config,
    jobs: Vec<&'a crate::model::Job>,
    completed_jobs_omitted: usize,
}

#[derive(Subcommand)]
enum Action {
    /// Initialize a private state directory with an explicit resource budget.
    Init {
        #[arg(long)]
        config: PathBuf,
    },
    /// Update the resource configuration of an existing, inactive state.
    Configure {
        #[arg(long)]
        config: PathBuf,
    },
    /// Enqueue a JSON job spec. Does not execute it.
    Submit {
        #[arg(long)]
        spec: PathBuf,
        /// Reusing this key with the exact same spec returns the existing ID.
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Wait for verified dispatcher cleanup. Disconnecting does not cancel work.
    Wait {
        id: u64,
        #[arg(long, default_value_t = 3600, value_parser = clap::value_parser!(u64).range(0..=604800))]
        timeout_seconds: u64,
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(100..=60000))]
        poll_millis: u64,
    },
    /// Durably acknowledge an exact completion for a named consumer.
    #[command(name = "ack")]
    Acknowledge {
        id: u64,
        #[arg(long)]
        completion_id: String,
        #[arg(long)]
        consumer: String,
    },
    /// Release retained capacity after independent exact evidence acceptance.
    #[command(name = "release-reservation")]
    ReleaseReservation {
        #[arg(long)]
        request: PathBuf,
    },
    /// Print JSON state, including log references and blocked reasons.
    Status {
        id: Option<u64>,
        /// Omit completed terminal jobs only after any retained capacity is released.
        #[arg(long, conflicts_with = "id")]
        unfinished: bool,
    },
    /// Persist cancellation. The active dispatcher verifies descendant cleanup.
    Cancel { id: u64 },
    /// Run the foreground dispatcher. No service installation or autostart.
    Run {
        #[arg(long)]
        once: bool,
        /// Absolute UTC boundary. Stop admitting before jobs cease to fit.
        #[arg(long)]
        until_unix: Option<u64>,
        /// Existing custody transition requests drain by creating this file.
        #[arg(long)]
        drain_file: Option<PathBuf>,
    },
    /// Run one admission/reconciliation pass for one exact target job.
    #[command(name = "run-job")]
    RunJob {
        #[arg(long, required = true)]
        once: bool,
        /// Complete typed exact-target request JSON.
        #[arg(long)]
        request: PathBuf,
    },
    /// Reconcile/cancel existing jobs without admitting queued work.
    Reconcile,
    /// Revoke an unresolved launch and fence its exact unit name. Never replay.
    RecoverLaunch {
        id: u64,
        #[arg(long)]
        expected_namespace: String,
        #[arg(long)]
        expected_boot_id: String,
        #[arg(long)]
        expected_unit: String,
    },
    /// Inspect host capabilities without launching a job.
    Doctor,
    /// Print or read this job's user journal. Retention is managed by journald.
    Logs {
        id: u64,
        #[arg(long)]
        show: bool,
    },
    /// Print retained native Linux resource accounting for a job.
    Usage { id: u64 },
    #[command(name = "__exec", hide = true)]
    Exec {
        id: u64,
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=604800))]
        guard_timeout_seconds: u64,
    },
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn install_signals() {
    unsafe {
        libc::signal(libc::SIGINT, signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, signal as *const () as libc::sighandler_t);
    }
}

fn default_state() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is required")?)
            .join(".local/state"),
    };
    ensure!(base.is_absolute(), "state base must be absolute");
    Ok(base.join("agent-dispatcher"))
}

pub fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) if error.exit_code() == 0 => {
            error.print()?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "run as a regular user, not root"
    );
    let path = cli.state_dir.map(Ok).unwrap_or_else(default_state)?;
    store::safe_path(&path)?;
    match cli.command {
        Action::Init { config } => {
            let config: Config = serde_json::from_reader(fs::File::open(config)?)?;
            config.validate()?;
            validate_disk_path(&config.disk_path)?;
            let registry = Registry {
                version: 2,
                namespace: store::token()?,
                next_id: 1,
                config,
                jobs: Vec::new(),
            };
            json(&Store::init(path, registry)?.registry)?;
        }
        Action::Configure { config } => {
            let registry = configure_state(&path, config)?;
            json(&configure_summary(&registry))?;
        }
        Action::Submit { spec, request_id } => {
            let spec: JobSpec = serde_json::from_reader(fs::File::open(spec)?)?;
            println!("{}", Store::open(path)?.submit_once(spec, request_id)?);
        }
        Action::Wait {
            id,
            timeout_seconds,
            poll_millis,
        } => {
            install_signals();
            let report = wait::wait(
                &path,
                id,
                Duration::from_secs(timeout_seconds),
                Duration::from_millis(poll_millis),
                || STOP.load(Ordering::Relaxed),
            )?;
            json(&report)?;
            match report {
                WaitReport::Completed { .. } => {}
                WaitReport::WaitTimedOut { .. } => std::process::exit(124),
                WaitReport::WaitInterrupted { .. } => std::process::exit(130),
            }
        }
        Action::Acknowledge {
            id,
            completion_id,
            consumer,
        } => {
            json(&Store::open(path)?.acknowledge(id, &completion_id, &consumer)?)?;
        }
        Action::ReleaseReservation { request } => {
            let request: ReleaseRequest = serde_json::from_reader(fs::File::open(request)?)?;
            json(&store::release_reservation_exact(&path, &request)?)?;
        }
        Action::Status { id, unfinished } => {
            let registry = durable_status_snapshot(&path)?;
            if let Some(id) = id {
                json(
                    registry
                        .jobs
                        .iter()
                        .find(|j| j.id == id)
                        .context("unknown job ID")?,
                )?;
            } else if unfinished {
                json(&unfinished_status(&registry))?;
            } else {
                json(&registry)?;
            }
        }
        Action::Cancel { id } => {
            Store::open(path)?.cancel(id)?;
            println!("cancellation recorded for job {id}");
        }
        Action::Run {
            once,
            until_unix,
            drain_file,
        } => {
            let _runner = store::runner_lock(&path)?;
            let config = Store::open(path.clone())?.registry.config.clone();
            ensure!(
                config.execution_enabled,
                "execution disabled; use an explicitly enabled config for a new state"
            );
            let host = Systemd.host()?;
            install_signals();
            let mut draining = false;
            let mut idle_token: Option<store::IdleToken> = None;
            loop {
                draining |= STOP.load(Ordering::Relaxed)
                    || until_unix.is_some_and(|end| store::now().unwrap_or(u64::MAX) >= end)
                    || drain_file.as_ref().is_some_and(|file| file.exists());
                let unchanged_idle = !once
                    && idle_token
                        .as_ref()
                        .is_some_and(|token| matches!(token.unchanged(), Ok(true)));
                let result = if unchanged_idle {
                    if draining {
                        break;
                    }
                    Ok(Vec::new())
                } else if once {
                    idle_token = None;
                    engine::tick_until(&path, &Systemd, &host, !draining, until_unix)
                } else {
                    idle_token = None;
                    let mut observed = None;
                    let result = engine::tick_until_observed(
                        &path,
                        &Systemd,
                        &host,
                        !draining,
                        until_unix,
                        &mut observed,
                    );
                    if result.is_ok() {
                        idle_token = observed;
                    }
                    result
                };
                // Retain lifetime and inherited shared leases until cleanup succeeds.
                if draining && result.is_ok() {
                    let state = Store::open(path.clone())?;
                    if !state
                        .registry
                        .jobs
                        .iter()
                        .any(|job| job.phase.holds_resources())
                    {
                        break;
                    }
                }
                if once {
                    json(&result?)?;
                    break;
                }
                match result {
                    Ok(ids) if !ids.is_empty() => eprintln!("admitted {ids:?}"),
                    Err(error) => eprintln!("pass blocked: {error:#}"),
                    _ => {}
                }
                // Short sleeps keep foreground interruption responsive.
                for _ in 0..config.poll_seconds * 10 {
                    if !draining && STOP.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Action::RunJob { once, request } => {
            ensure!(once, "run-job requires --once");
            let request: engine::ExactJobRequest =
                serde_json::from_reader(fs::File::open(request)?)?;
            json(&engine::run_exact_once(&path, &Systemd, &request)?)?;
        }
        Action::Reconcile => {
            let _runner = store::runner_lock(&path)?;
            json(&engine::tick(&path, &Systemd, &Systemd.host()?, false)?)?;
        }
        Action::Doctor => json(&Systemd.host()?)?,
        Action::RecoverLaunch {
            id,
            expected_namespace,
            expected_boot_id,
            expected_unit,
        } => {
            recovery::recover_launch(
                &path,
                &Systemd,
                id,
                &expected_namespace,
                &expected_boot_id,
                &expected_unit,
            )?;
            let store = Store::open(path)?;
            json(
                store
                    .registry
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .context("unknown job")?,
            )?;
        }
        Action::Logs { id, show } => {
            let store = Store::open(path)?;
            let job = store
                .registry
                .jobs
                .iter()
                .find(|j| j.id == id)
                .context("unknown job ID")?;
            if show {
                let status = std::process::Command::new("/usr/bin/journalctl")
                    .args(["--user", "--no-pager", "-n", "200", "-u", &job.unit])
                    .status()?;
                ensure!(status.success(), "journal read failed");
            } else {
                println!("{}", job.log_ref);
            }
        }
        Action::Usage { id } => {
            let registry = durable_status_snapshot(&path)?;
            json(&usage::read(&registry, id)?)?;
        }
        Action::Exec {
            id,
            guard_timeout_seconds,
        } => systemd::exec_job_with_guard_timeout(
            &path,
            id,
            Duration::from_secs(guard_timeout_seconds),
        )?,
    }
    Ok(())
}

fn validate_disk_path(path: &std::path::Path) -> Result<()> {
    store::safe_path(path)?;
    ensure!(
        path.is_dir() && path.canonicalize()? == path,
        "disk_path must be an existing canonical directory"
    );
    Ok(())
}

fn durable_status_snapshot(path: &std::path::Path) -> Result<Registry> {
    loop {
        if let Some(registry) = store::try_durable_snapshot(path)? {
            return Ok(registry);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn configure_state(state_path: &std::path::Path, config_path: PathBuf) -> Result<Registry> {
    let _runner = store::runner_lock(state_path)?;
    let mut state = Store::open(state_path.to_path_buf())?;
    ensure!(
        (2..=3).contains(&state.registry.version),
        "configure requires state version 2 or 3"
    );

    let config: Config = serde_json::from_reader(fs::File::open(config_path)?)?;
    config.validate()?;
    validate_disk_path(&config.disk_path)?;
    ensure!(
        config.disk_path == state.registry.config.disk_path,
        "configure cannot change disk_path"
    );
    ensure!(
        config.execution_enabled == state.registry.config.execution_enabled,
        "configure cannot change execution_enabled"
    );

    for job in &state.registry.jobs {
        ensure!(
            !job.reserves_resources(),
            "cannot configure while job {} reserves resources",
            job.id
        );
        ensure!(
            job.phase == Phase::Queued || job.phase.is_terminal(),
            "cannot configure while job {} is unfinished",
            job.id
        );
        if job.phase == Phase::Queued {
            job.spec.validate(&config).with_context(|| {
                format!("queued job {} is incompatible with proposed config", job.id)
            })?;
        }
    }

    state.registry.config = config;
    state.save()?;
    Ok(state.registry)
}

fn configure_summary(registry: &Registry) -> ConfigureSummary<'_> {
    ConfigureSummary {
        version: registry.version,
        namespace: &registry.namespace,
        next_id: registry.next_id,
        job_count: registry.jobs.len(),
        config: &registry.config,
    }
}

fn unfinished_status(registry: &Registry) -> UnfinishedStatus<'_> {
    let jobs: Vec<_> = registry
        .jobs
        .iter()
        .filter(|job| {
            job.reserves_resources() || !(job.phase.is_terminal() && job.completion.is_some())
        })
        .collect();
    let completed_jobs_omitted = registry.jobs.len() - jobs.len();

    UnfinishedStatus {
        version: registry.version,
        namespace: &registry.namespace,
        next_id: registry.next_id,
        config: &registry.config,
        jobs,
        completed_jobs_omitted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn test_config(disk_path: &std::path::Path) -> Config {
        Config {
            budget: crate::model::Resources {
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

    fn test_spec(cwd: &std::path::Path) -> JobSpec {
        let limits = crate::model::Resources {
            cpu_millis: 100,
            memory_bytes: 16 << 20,
            tasks: 8,
            disk_bytes: 1 << 20,
        };
        JobSpec {
            label: "configure test".into(),
            authorization_ref: "existing test authorization".into(),
            argv: vec!["/usr/bin/printf".into(), "fixture".into()],
            cwd: cwd.to_path_buf(),
            env: BTreeMap::new(),
            estimate: limits.clone(),
            limits,
            host_limits: None,
            timeout_seconds: 10,
            deadline_unix: None,
            cleanup_seconds: 0,
            exclusive_keys: Vec::new(),
            retention: None,
        }
    }

    fn create_state(path: &std::path::Path, disk_path: &std::path::Path) {
        let registry = Registry {
            version: 2,
            namespace: "0123456789abcdef0123456789abcdef".into(),
            next_id: 1,
            config: test_config(disk_path),
            jobs: Vec::new(),
        };
        drop(Store::init(path.to_path_buf(), registry).unwrap());
    }

    fn write_config(path: &std::path::Path, config: &Config) {
        std::fs::write(path, serde_json::to_vec_pretty(config).unwrap()).unwrap();
    }

    #[test]
    fn configure_increases_budget_and_preserves_state_history() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        create_state(&state_path, temp.path());

        let mut state = Store::open(state_path.clone()).unwrap();
        state.submit(test_spec(temp.path())).unwrap();
        state.cancel(1).unwrap();
        let completion_id = state.registry.jobs[0]
            .completion
            .as_ref()
            .unwrap()
            .id
            .clone();
        state
            .acknowledge(1, &completion_id, "configure-test")
            .unwrap();
        drop(state);

        let before = store::read_registry(&state_path).unwrap();
        let before_job = serde_json::to_value(&before.jobs[0]).unwrap();
        let mut proposed = before.config.clone();
        proposed.budget.memory_bytes = 256 << 20;
        write_config(&config_path, &proposed);

        let after = configure_state(&state_path, config_path).unwrap();
        assert_eq!(after.version, before.version);
        assert_eq!(after.namespace, before.namespace);
        assert_eq!(after.next_id, before.next_id);
        assert_eq!(serde_json::to_value(&after.jobs[0]).unwrap(), before_job);
        assert_eq!(after.config.budget.memory_bytes, 256 << 20);
        assert_eq!(after.config.disk_path, before.config.disk_path);
        assert_eq!(
            after.config.execution_enabled,
            before.config.execution_enabled
        );
        let summary = serde_json::to_value(configure_summary(&after)).unwrap();
        assert_eq!(summary["job_count"], after.jobs.len());
        assert!(summary.get("jobs").is_none());
    }

    #[test]
    fn configure_can_reduce_budget_below_terminal_history_limits() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        create_state(&state_path, temp.path());

        let mut state = Store::open(state_path.clone()).unwrap();
        state.submit(test_spec(temp.path())).unwrap();
        state.cancel(1).unwrap();
        let mut fitting_queued_spec = test_spec(temp.path());
        fitting_queued_spec.limits.memory_bytes = 4 << 20;
        fitting_queued_spec.estimate.memory_bytes = 4 << 20;
        state.submit(fitting_queued_spec).unwrap();
        drop(state);

        let before = store::read_registry(&state_path).unwrap();
        let terminal_job = serde_json::to_value(&before.jobs[0]).unwrap();
        let queued_job = serde_json::to_value(&before.jobs[1]).unwrap();
        let mut proposed = before.config.clone();
        proposed.budget.memory_bytes = 8 << 20;
        write_config(&config_path, &proposed);

        let after = configure_state(&state_path, config_path).unwrap();
        assert_eq!(after.config.budget.memory_bytes, 8 << 20);
        assert_eq!(serde_json::to_value(&after.jobs[0]).unwrap(), terminal_job);
        assert_eq!(serde_json::to_value(&after.jobs[1]).unwrap(), queued_job);
        assert_eq!(after.jobs[1].phase, Phase::Queued);
    }

    #[test]
    fn invalid_config_is_rejected_without_changing_registry_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        create_state(&state_path, temp.path());
        let before = fs::read(state_path.join("registry.json")).unwrap();

        let mut proposed = test_config(temp.path());
        proposed.max_parallel = 0;
        write_config(&config_path, &proposed);
        assert!(configure_state(&state_path, config_path).is_err());
        assert_eq!(fs::read(state_path.join("registry.json")).unwrap(), before);
    }

    #[test]
    fn configure_cannot_change_disk_path_or_execution_policy() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        let other_disk = temp.path().join("other-disk");
        std::fs::create_dir(&other_disk).unwrap();
        create_state(&state_path, temp.path());
        let before = fs::read(state_path.join("registry.json")).unwrap();

        let mut proposed = test_config(temp.path());
        proposed.disk_path = other_disk;
        write_config(&config_path, &proposed);
        assert!(configure_state(&state_path, config_path.clone()).is_err());
        assert_eq!(fs::read(state_path.join("registry.json")).unwrap(), before);

        proposed = test_config(temp.path());
        proposed.execution_enabled = true;
        write_config(&config_path, &proposed);
        assert!(configure_state(&state_path, config_path).is_err());
        assert_eq!(fs::read(state_path.join("registry.json")).unwrap(), before);
    }

    #[test]
    fn queued_job_that_exceeds_reduced_budget_is_rejected_without_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        create_state(&state_path, temp.path());
        let mut state = Store::open(state_path.clone()).unwrap();
        state.submit(test_spec(temp.path())).unwrap();
        drop(state);
        let before = fs::read(state_path.join("registry.json")).unwrap();

        let mut proposed = test_config(temp.path());
        proposed.budget.memory_bytes = 8 << 20;
        write_config(&config_path, &proposed);
        assert!(configure_state(&state_path, config_path).is_err());
        assert_eq!(fs::read(state_path.join("registry.json")).unwrap(), before);
    }

    #[test]
    fn unfinished_job_rejects_configure_without_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        create_state(&state_path, temp.path());
        let mut state = Store::open(state_path.clone()).unwrap();
        state.submit(test_spec(temp.path())).unwrap();
        let job = &mut state.registry.jobs[0];
        job.phase = Phase::Running;
        job.started_at = Some(1);
        job.boot_id = Some("test-boot".into());
        job.cgroup = Some("/user.slice/test.scope".into());
        state.save().unwrap();
        drop(state);
        let before = fs::read(state_path.join("registry.json")).unwrap();

        let proposed = test_config(temp.path());
        write_config(&config_path, &proposed);
        assert!(configure_state(&state_path, config_path).is_err());
        assert_eq!(fs::read(state_path.join("registry.json")).unwrap(), before);
    }

    #[test]
    fn running_owner_lock_rejects_configure_without_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        create_state(&state_path, temp.path());
        let proposed = test_config(temp.path());
        write_config(&config_path, &proposed);
        let before = fs::read(state_path.join("registry.json")).unwrap();
        let _owner = store::runner_lock(&state_path).unwrap();

        assert!(configure_state(&state_path, config_path).is_err());
        assert_eq!(fs::read(state_path.join("registry.json")).unwrap(), before);
    }

    #[test]
    fn legacy_state_version_is_rejected_without_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state");
        let config_path = temp.path().join("config.json");
        create_state(&state_path, temp.path());
        let registry_path = state_path.join("registry.json");
        let mut registry: serde_json::Value =
            serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
        registry["version"] = serde_json::Value::from(1);
        std::fs::write(
            &registry_path,
            serde_json::to_vec_pretty(&registry).unwrap(),
        )
        .unwrap();
        let before = fs::read(&registry_path).unwrap();
        write_config(&config_path, &test_config(temp.path()));

        assert!(configure_state(&state_path, config_path).is_err());
        assert_eq!(fs::read(&registry_path).unwrap(), before);
    }

    #[test]
    fn malformed_terminal_job_specs_are_still_rejected() {
        for malformed_field in ["relative_executable", "estimate_exceeds_limits"] {
            let temp = tempfile::tempdir().unwrap();
            let state_path = temp.path().join("state");
            create_state(&state_path, temp.path());
            let mut state = Store::open(state_path.clone()).unwrap();
            state.submit(test_spec(temp.path())).unwrap();
            state.cancel(1).unwrap();
            drop(state);

            let registry_path = state_path.join("registry.json");
            let mut registry: serde_json::Value =
                serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
            match malformed_field {
                "relative_executable" => {
                    registry["jobs"][0]["spec"]["argv"][0] = "printf".into();
                }
                "estimate_exceeds_limits" => {
                    registry["jobs"][0]["spec"]["estimate"]["memory_bytes"] =
                        serde_json::Value::from(32 << 20);
                }
                _ => unreachable!(),
            }
            fs::write(
                &registry_path,
                serde_json::to_vec_pretty(&registry).unwrap(),
            )
            .unwrap();

            assert!(store::read_registry(&state_path).is_err());
        }
    }
}
