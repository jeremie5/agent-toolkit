use crate::{
    model::{ExitRecord, Job, Registry, Resources},
    scheduler::Headroom,
    store,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Serialize)]
pub struct Host {
    pub boot_id: String,
    pub manager_cgroup: String,
    pub controllers: String,
    pub logical_cpus: u64,
}

#[derive(Clone, Debug)]
pub struct Unit {
    pub description: String,
    pub active: String,
    pub sub: String,
    pub cgroup: String,
    pub exit: ExitRecord,
}

impl Unit {
    pub fn finished(&self) -> bool {
        matches!(self.active.as_str(), "failed" | "inactive") || self.sub == "exited"
    }
}

/// A launch refused before attempting any service-manager enqueue.
/// Enqueue errors must not use this type: their outcome may be uncertain.
#[derive(Debug)]
pub struct StartNotAttempted(pub anyhow::Error);

impl std::fmt::Display for StartNotAttempted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "native launch not attempted: {}", self.0)
    }
}

impl std::error::Error for StartNotAttempted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

pub trait Backend {
    fn host(&self) -> Result<Host>;
    fn headroom(&self, registry: &Registry, host: &Host) -> Result<Headroom>;
    fn inspect(&self, unit: &str) -> Result<Option<Unit>>;
    /// Only preparation that attempted no manager enqueue may return
    /// `StartNotAttempted`. All other errors retain uncertain launch intent.
    fn start(&self, path: &Path, registry: &Registry, job: &Job) -> Result<()>;
    fn stop(&self, unit: &str) -> Result<()>;
    fn empty(&self, cgroup: &str) -> Result<bool>;
    fn fence_launch(&self, _path: &Path, _registry: &Registry, _job: &Job) -> Result<()> {
        bail!("launch fencing is unsupported by this backend")
    }
    fn verify_launch_fence(&self, _registry: &Registry, _job: &Job) -> Result<()> {
        bail!("launch fence verification is unsupported by this backend")
    }
    fn launch_quiescent(&self, _path: &Path, _job: &Job) -> Result<()> {
        bail!("launch quiescence verification is unsupported by this backend")
    }
}

pub struct Systemd;
mod fencing;

pub(crate) fn control(program: &str, args: &[String], seconds: u64) -> Result<Output> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().context("missing stdout")?;
    let stderr = child.stderr.take().context("missing stderr")?;
    let a = thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.take(262145).read_to_end(&mut buf).map(|_| buf)
    });
    let b = thread::spawn(move || {
        let mut buf = Vec::new();
        stderr.take(262145).read_to_end(&mut buf).map(|_| buf)
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > Duration::from_secs(seconds) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} control call timed out; execution outcome is uncertain");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stdout = a
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader failed"))??;
    let stderr = b
        .join()
        .map_err(|_| anyhow::anyhow!("stderr reader failed"))??;
    ensure!(
        stdout.len() <= 262144 && stderr.len() <= 262144,
        "control response too large"
    );
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn properties(output: &[u8]) -> Result<BTreeMap<String, String>> {
    let text = std::str::from_utf8(output)?;
    text.lines()
        .map(|line| {
            let (k, v) = line.split_once('=').context("invalid systemd properties")?;
            Ok((k.to_owned(), v.to_owned()))
        })
        .collect()
}

fn property<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str> {
    map.get(key)
        .map(String::as_str)
        .with_context(|| format!("systemd omitted {key}"))
}

fn cgroup_path(cgroup: &str) -> Result<PathBuf> {
    ensure!(
        cgroup.starts_with('/') && cgroup != "/",
        "invalid cgroup path"
    );
    ensure!(
        cgroup.split('/').skip(1).all(|p| !p.is_empty()
            && p != "."
            && p != ".."
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:@\\".contains(&b))),
        "invalid cgroup component"
    );
    Ok(Path::new("/sys/fs/cgroup").join(&cgroup[1..]))
}

pub fn expected_cgroup(host: &Host, registry: &Registry, job: &Job) -> String {
    format!("{}/{}/{}", host.manager_cgroup, registry.slice(), job.unit)
}

fn memory_available(manager: &str) -> Result<u64> {
    let meminfo = fs::read_to_string("/proc/meminfo")?;
    let kib = meminfo
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")
                .and_then(|v| v.split_whitespace().next())
        })
        .context("no MemAvailable")?
        .parse::<u64>()?;
    let mut available = kib.checked_mul(1024).context("MemAvailable overflow")?;
    let root = Path::new("/sys/fs/cgroup");
    let mut ancestor = cgroup_path(manager)?;
    while ancestor != root {
        let max = fs::read_to_string(ancestor.join("memory.max"))?;
        if max.trim() != "max" {
            let current: u64 = fs::read_to_string(ancestor.join("memory.current"))?
                .trim()
                .parse()?;
            available = available.min(max.trim().parse::<u64>()?.saturating_sub(current));
        }
        ancestor = ancestor
            .parent()
            .context("invalid cgroup ancestry")?
            .to_path_buf();
    }
    Ok(available)
}

impl Backend for Systemd {
    fn fence_launch(&self, path: &Path, registry: &Registry, job: &Job) -> Result<()> {
        fencing::install(path, registry, job)
    }

    fn verify_launch_fence(&self, registry: &Registry, job: &Job) -> Result<()> {
        fencing::verify(registry, job)
    }

    fn launch_quiescent(&self, path: &Path, job: &Job) -> Result<()> {
        fencing::quiescent(path, job)
    }
    fn host(&self) -> Result<Host> {
        ensure!(
            unsafe { libc::geteuid() } != 0,
            "run as a regular user, not root"
        );
        let output = control(
            "/usr/bin/systemctl",
            &[
                "--user".into(),
                "--no-ask-password".into(),
                "show".into(),
                "--property=ControlGroup".into(),
                "--property=Version".into(),
            ],
            5,
        )?;
        ensure!(
            output.status.success(),
            "user manager inaccessible: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let props = properties(&output.stdout)?;
        let version: u64 = property(&props, "Version")?
            .split('.')
            .next()
            .context("no systemd version")?
            .parse()?;
        ensure!(
            version >= 254,
            "systemd 254+ required for literal argv expansion control"
        );
        let manager_cgroup = property(&props, "ControlGroup")?.to_owned();
        let uid = unsafe { libc::geteuid() };
        ensure!(
            manager_cgroup == format!("/user.slice/user-{uid}.slice/user@{uid}.service"),
            "unexpected user manager cgroup"
        );
        let root = cgroup_path(&manager_cgroup)?;
        let controllers = fs::read_to_string(root.join("cgroup.controllers"))?;
        let enabled = fs::read_to_string(root.join("cgroup.subtree_control"))?;
        for key in ["cpu", "memory", "pids"] {
            ensure!(
                controllers.split_whitespace().any(|c| c == key)
                    && enabled.split_whitespace().any(|c| c == key),
                "{key} controller is not delegated/enabled; no fallback to unconstrained execution"
            );
        }
        ensure!(
            Path::new("/usr/bin/systemd-run").is_file(),
            "systemd-run missing"
        );
        Ok(Host {
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                .trim()
                .to_owned(),
            manager_cgroup,
            controllers: controllers.trim().to_owned(),
            logical_cpus: thread::available_parallelism()?.get() as u64,
        })
    }

    fn headroom(&self, registry: &Registry, host: &Host) -> Result<Headroom> {
        Ok(Headroom {
            memory_available: memory_available(&host.manager_cgroup)?,
            disk_available: fs2::available_space(&registry.config.disk_path)?,
        })
    }

    fn inspect(&self, unit: &str) -> Result<Option<Unit>> {
        let output = control("/usr/bin/systemctl", &[
            "--user".into(), "--no-ask-password".into(), "show".into(), unit.into(),
            "--property=LoadState,Description,ActiveState,SubState,ControlGroup,Result,ExecMainCode,ExecMainStatus".into()], 5)?;
        let props = properties(&output.stdout)?;
        if property(&props, "LoadState")? == "not-found" {
            return Ok(None);
        }
        ensure!(
            output.status.success() && property(&props, "LoadState")? == "loaded",
            "cannot inspect unit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(Some(Unit {
            description: property(&props, "Description")?.into(),
            active: property(&props, "ActiveState")?.into(),
            sub: property(&props, "SubState")?.into(),
            cgroup: property(&props, "ControlGroup")?.into(),
            exit: ExitRecord {
                result: property(&props, "Result")?.into(),
                code: property(&props, "ExecMainCode")?.parse()?,
                status: property(&props, "ExecMainStatus")?.parse()?,
            },
        }))
    }

    fn start(&self, path: &Path, registry: &Registry, job: &Job) -> Result<()> {
        // Serialize the enqueue decision with cancel/configure/recovery writers.
        // A worker uses finite nonblocking acquisition below, never a blocking
        // reentrant open while this guard owns the registry lock.
        let (_guard, args) = (|| -> Result<(store::LockedSnapshot, Vec<String>)> {
            let guard = wait_for_registry_guard(Duration::from_secs(5), || {
                store::LockedSnapshot::try_open(path)
            })?;
            let job = crate::engine::validate_start_snapshot(&guard.registry, registry, job)?;
            let registry = &guard.registry;
            let host = self.host()?;
            ensure!(
                job.boot_id.as_deref() == Some(host.boot_id.as_str())
                    && job.cgroup.as_deref()
                        == Some(expected_cgroup(&host, registry, job).as_str()),
                "native launch boot/manager/cgroup identity changed"
            );
            let executable = std::env::current_exe()?;
            store::safe_path(&executable)?;
            let limits = job.spec.host_resources();
            let mut args = vec![
                "--user".into(),
                "--no-ask-password".into(),
                "--quiet".into(),
                "--no-block".into(),
                "--expand-environment=no".into(),
                "--service-type=exec".into(),
                "--remain-after-exit".into(),
                format!("--unit={}", job.unit),
                format!("--description={}", registry.owner(job.id)),
                format!("--slice={}", registry.slice()),
                format!("--working-directory={}", job.spec.cwd.display()),
            ];
            for prop in [
                format!("MemoryMax={}", limits.memory_bytes),
                "MemorySwapMax=0".into(),
                "OOMPolicy=kill".into(),
                format!(
                    "CPUQuota={}.{}%",
                    limits.cpu_millis / 10,
                    limits.cpu_millis % 10
                ),
                "CPUQuotaPeriodSec=100ms".into(),
                format!("TasksMax={}", limits.tasks),
                format!("RuntimeMaxSec={}s", job.spec.timeout_seconds),
                format!("TimeoutStopSec={}s", registry.config.stop_grace_seconds),
                "KillMode=control-group".into(),
                "SendSIGKILL=yes".into(),
                "Restart=no".into(),
                "NoNewPrivileges=yes".into(),
                "LimitCORE=0".into(),
                "UMask=0077".into(),
                "StandardInput=null".into(),
                "StandardOutput=journal".into(),
                "StandardError=journal".into(),
                "ExitType=main".into(),
            ] {
                args.push(format!("--property={prop}"));
            }
            args.extend([
                "--".into(),
                executable
                    .to_str()
                    .context("binary path is not UTF-8")?
                    .into(),
                "--state-dir".into(),
                path.to_str().context("state path is not UTF-8")?.into(),
                "__exec".into(),
                job.id.to_string(),
                "--guard-timeout-seconds".into(),
                job.spec.timeout_seconds.to_string(),
            ]);
            Ok((guard, args))
        })()
        .map_err(StartNotAttempted)?;
        let output = control("/usr/bin/systemd-run", &args, 5)?;
        ensure!(
            output.status.success(),
            "systemd start failed or uncertain: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn stop(&self, unit: &str) -> Result<()> {
        let output = control(
            "/usr/bin/systemctl",
            &[
                "--user".into(),
                "--no-ask-password".into(),
                "stop".into(),
                unit.into(),
            ],
            20,
        )?;
        ensure!(
            output.status.success(),
            "stop failed or uncertain: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn empty(&self, cgroup: &str) -> Result<bool> {
        let path = cgroup_path(cgroup)?;
        match fs::read_to_string(path.join("cgroup.events")) {
            Ok(events) => {
                let populated = events
                    .lines()
                    .find_map(|l| l.strip_prefix("populated "))
                    .context("no populated indicator")?;
                ensure!(
                    matches!(populated, "0" | "1"),
                    "invalid populated indicator"
                );
                Ok(populated == "0") // Includes all descendant cgroups.
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Missing events alone does not prove absence: check the cgroup itself.
                Ok(!path.try_exists()?)
            }
            Err(e) => Err(e.into()),
        }
    }
}

fn numeric_limit(path: &Path, file: &str, upper: u64) -> Result<()> {
    let value = fs::read_to_string(path.join(file))?;
    let value: u64 = value
        .trim()
        .parse()
        .with_context(|| format!("{file} missing a finite cap"))?;
    ensure!(value > 0 && value <= upper, "{file} exceeds declared cap");
    Ok(())
}

pub fn verify_limits(path: &Path, limits: &Resources) -> Result<()> {
    numeric_limit(path, "memory.max", limits.memory_bytes)?;
    numeric_limit(path, "pids.max", limits.tasks)?;
    ensure!(
        fs::read_to_string(path.join("memory.swap.max"))?.trim() == "0",
        "swap must be disabled for the job"
    );
    ensure!(
        fs::read_to_string(path.join("memory.oom.group"))?.trim() == "1",
        "group OOM behavior must be enabled"
    );
    let cpu = fs::read_to_string(path.join("cpu.max"))?;
    let parts: Vec<_> = cpu.split_whitespace().collect();
    ensure!(parts.len() == 2, "invalid cpu.max");
    let quota: u64 = parts[0].parse().context("CPU quota must be finite")?;
    let period: u64 = parts[1].parse()?;
    ensure!(
        quota > 0
            && period > 0
            && u128::from(quota) * 1000 <= u128::from(period) * u128::from(limits.cpu_millis),
        "CPU quota exceeds declared cap"
    );
    Ok(())
}

fn wait_for_registry_guard<T>(
    timeout: Duration,
    mut try_open: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let guard_until = Instant::now()
        .checked_add(timeout)
        .context("guard deadline overflow")?;
    loop {
        ensure!(
            Instant::now() < guard_until,
            "registry guard deadline elapsed; refusing payload"
        );
        if let Some(guard) = try_open()? {
            // The deadline bounds retries while the writer is busy. A successful
            // try_open returns a fully validated snapshot and may take longer.
            return Ok(guard);
        }
        let remaining = guard_until.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "registry guard deadline elapsed; refusing payload"
        );
        thread::sleep(Duration::from_millis(10).min(remaining));
    }
}

/// Executed inside the unit, then replaces itself with literal argv. The user
/// program cannot run before these native limit checks succeed.
pub fn exec_job(path: &Path, id: u64) -> Result<()> {
    exec_job_with_guard_timeout(path, id, Duration::from_secs(5))
}

/// Internal launcher entry with a wait bounded by the admitted native runtime.
/// This wait does not replace the unit timer or any post-acquisition check.
pub fn exec_job_with_guard_timeout(path: &Path, id: u64, guard_timeout: Duration) -> Result<()> {
    ensure!(
        !guard_timeout.is_zero() && guard_timeout <= Duration::from_secs(604800),
        "invalid worker guard timeout"
    );
    store::safe_path(path)?;
    // The parent's durable post-launch save can own the writer during slow I/O.
    // The launcher supplies the admitted runtime as this retry bound, rather
    // than assuming a five-second disk commit. Native RuntimeMaxSec still
    // includes this wait; acquiring the guard never grants a fresh runtime.
    let guard = wait_for_registry_guard(guard_timeout, || store::LockedSnapshot::try_open(path))?;
    let registry = &guard.registry;
    ensure!(
        registry.config.execution_enabled,
        "execution is disabled before payload"
    );
    let job = registry
        .jobs
        .iter()
        .find(|j| j.id == id)
        .context("unknown job")?;
    ensure!(
        matches!(
            job.phase,
            crate::model::Phase::Starting | crate::model::Phase::Running
        ) && !job.cancel_requested
            && job.launch_recovery.is_none(),
        "job has no live execution intent"
    );
    if job.spec.retention.is_some() {
        ensure!(
            job.reservation
                .as_ref()
                .is_some_and(|r| r.release.is_none()),
            "execution reservation is not pending"
        );
    }
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    ensure!(
        job.boot_id.as_deref() == Some(boot.trim()),
        "boot identity changed"
    );
    let cgroups = fs::read_to_string("/proc/self/cgroup")?;
    let own = cgroups
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .context("cgroup v2 required")?;
    ensure!(
        job.cgroup.as_deref() == Some(own),
        "execution cgroup identity mismatch"
    );
    verify_limits(&cgroup_path(own)?, &job.spec.host_resources())?;
    let status = fs::read_to_string("/proc/self/status")?;
    ensure!(
        status.lines().any(|l| l == "NoNewPrivs:\t1"),
        "NoNewPrivileges must be effective"
    );
    let cwd = fs::metadata(std::env::current_dir()?)?;
    ensure!(
        cwd.dev() == job.cwd_dev && cwd.ino() == job.cwd_ino,
        "working directory identity changed"
    );
    ensure!(
        job.spec
            .deadline_unix
            .is_none_or(|end| job.spec.fits_deadline(
                store::now().unwrap_or(u64::MAX),
                end,
                registry.config.stop_grace_seconds
            )),
        "absolute deadline elapsed before execution"
    );
    let argv = job.spec.argv.clone();
    let env = job.spec.env.clone();
    // The launch decision linearizes under the guard. A cancellation recorded
    // after this point requires normal owned stop/reconciliation; it is not a
    // promise to win a race with exec. Never retain this lock in user payload.
    drop(guard);
    // No shell, no PATH lookup, and no inherited user-manager credentials.
    let error = Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(&env)
        .exec();
    Err(error).context("exec failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_guard_accepts_a_slow_successful_snapshot() {
        let guard = wait_for_registry_guard(Duration::from_millis(5), || {
            thread::sleep(Duration::from_millis(20));
            Ok(Some("validated snapshot"))
        })
        .unwrap();

        assert_eq!(guard, "validated snapshot");
    }

    #[test]
    fn registry_guard_times_out_while_writer_stays_busy() {
        let attempts = std::cell::Cell::new(0);
        let error = wait_for_registry_guard(Duration::from_millis(5), || {
            attempts.set(attempts.get() + 1);
            Ok(None::<()>)
        })
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("registry guard deadline elapsed")
        );
        assert!(attempts.get() > 0);
    }

    #[test]
    fn registry_guard_propagates_immediate_open_errors() {
        let error = wait_for_registry_guard(Duration::from_secs(1), || -> Result<Option<()>> {
            anyhow::bail!("snapshot open failed")
        })
        .unwrap_err();

        assert!(error.to_string().contains("snapshot open failed"));
    }

    #[test]
    fn invalid_cgroup_paths_are_rejected() {
        for path in ["/", "relative", "/a/../b", "/a//b", "/a\nb"] {
            assert!(cgroup_path(path).is_err());
        }
        assert!(
            cgroup_path(
                "/user.slice/user-1000.slice/user@1000.service/adabc.slice/adabcj1.service"
            )
            .is_ok()
        );
    }
    #[test]
    fn native_caps_must_be_finite_and_within_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let limits = Resources {
            cpu_millis: 500,
            memory_bytes: 1_048_576,
            tasks: 8,
            disk_bytes: 1,
        };
        for (name, value) in [
            ("cpu.max", "50000 100000"),
            ("memory.max", "1048576"),
            ("memory.swap.max", "0"),
            ("memory.oom.group", "1"),
            ("pids.max", "8"),
        ] {
            fs::write(dir.path().join(name), value).unwrap();
        }
        assert!(verify_limits(dir.path(), &limits).is_ok());
        fs::write(dir.path().join("cpu.max"), "50001 100000").unwrap();
        assert!(verify_limits(dir.path(), &limits).is_err());
        fs::write(dir.path().join("cpu.max"), "50000 100000").unwrap();
        fs::write(dir.path().join("memory.max"), "max").unwrap();
        assert!(verify_limits(dir.path(), &limits).is_err());
    }
}
