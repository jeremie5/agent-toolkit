use crate::{
    model::{Config, Job, JobSpec, Phase, Registry, validate_consumer_key},
    scheduler,
    store::{self, Store},
    systemd::{self, Backend, Host, Unit},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Caller-supplied consistency guards, not an authorization issuer.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExactJobRequest {
    pub job_id: u64,
    pub expected_namespace: String,
    pub expected_request_id: String,
    pub expected_spec: JobSpec,
    pub expected_config: Config,
    pub admission_until_unix: u64,
}

impl ExactJobRequest {
    fn validate(&self) -> Result<()> {
        ensure!(self.job_id > 0, "target job ID must be positive");
        ensure!(
            self.expected_namespace.len() == 32
                && self
                    .expected_namespace
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit()),
            "expected namespace must contain exactly 32 hexadecimal characters"
        );
        validate_consumer_key(&self.expected_request_id)?;
        ensure!(
            self.admission_until_unix > 0,
            "finite admission boundary required"
        );
        self.expected_config.validate()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ExactJobPass {
    pub admitted: bool,
    pub held_reason: Option<String>,
    pub job: Job,
}

/// Pure launch-snapshot consistency check; not a launch or authorization issuer.
pub fn validate_start_snapshot<'a>(
    current: &'a Registry,
    expected: &Registry,
    job: &Job,
) -> Result<&'a Job> {
    current.validate()?;
    expected.validate()?;
    ensure!(current.config.execution_enabled, "execution is disabled");
    ensure!(
        current.namespace == expected.namespace && current.config == expected.config,
        "launch namespace/configuration snapshot changed"
    );
    let supplied = expected
        .jobs
        .iter()
        .find(|j| j.id == job.id)
        .context("launch job not in supplied registry")?;
    let actual = current
        .jobs
        .iter()
        .find(|j| j.id == job.id)
        .context("launch job disappeared")?;
    ensure!(
        supplied == job && actual == job,
        "launch job snapshot changed"
    );
    ensure!(
        actual.phase == Phase::Starting
            && !actual.cancel_requested
            && actual.launch_recovery.is_none()
            && actual.started_at.is_some()
            && actual.boot_id.is_some()
            && actual.cgroup.is_some(),
        "no current initial launch intent"
    );
    ensure!(
        actual.unit == current.unit(actual.id),
        "launch unit identity changed"
    );
    if actual.spec.retention.is_some() {
        ensure!(
            actual
                .reservation
                .as_ref()
                .is_some_and(|r| r.release.is_none()),
            "launch reservation is not pending"
        );
    }
    Ok(actual)
}

fn exact_index(registry: &Registry, request: &ExactJobRequest) -> Result<usize> {
    ensure!(
        registry.namespace == request.expected_namespace,
        "exact target namespace mismatch"
    );
    ensure!(
        serde_json::to_value(&registry.config)? == serde_json::to_value(&request.expected_config)?,
        "exact target configuration mismatch"
    );
    let index = registry
        .jobs
        .iter()
        .position(|job| job.id == request.job_id)
        .context("unknown exact target job")?;
    let job = &registry.jobs[index];
    ensure!(
        job.request_id.as_deref() == Some(request.expected_request_id.as_str()),
        "exact target request identity mismatch"
    );
    ensure!(
        job.spec == request.expected_spec,
        "exact target JobSpec mismatch"
    );
    Ok(index)
}

fn read_job(path: &Path, id: u64) -> Result<(Registry, Job)> {
    let store = store::LockedSnapshot::open(path)?;
    let job = store
        .registry
        .jobs
        .iter()
        .find(|j| j.id == id)
        .context("unknown job")?
        .clone();
    Ok((store.into_registry(), job))
}

fn change(path: &Path, id: u64, update: impl FnOnce(&mut Job)) -> Result<()> {
    let mut store = Store::open(path.to_path_buf())?;
    let job = store
        .registry
        .jobs
        .iter_mut()
        .find(|j| j.id == id)
        .context("unknown job")?;
    let previous_phase = job.phase;
    update(job);
    let execution = job.spec.retention.is_some() && previous_phase != job.phase;
    if execution {
        store.save_execution_state(id)
    } else {
        store.save()
    }
}

fn read_job_checked(
    path: &Path,
    id: u64,
    expected: Option<&ExactJobRequest>,
) -> Result<(Registry, Job)> {
    let Some(request) = expected else {
        return read_job(path, id);
    };
    ensure!(id == request.job_id, "exact target ID changed");
    let store = store::LockedSnapshot::open(path)?;
    let index = exact_index(&store.registry, request)?;
    let job = store.registry.jobs[index].clone();
    Ok((store.into_registry(), job))
}

fn change_checked(
    path: &Path,
    id: u64,
    expected: Option<&ExactJobRequest>,
    update: impl FnOnce(&mut Job),
) -> Result<()> {
    let Some(request) = expected else {
        return change(path, id, update);
    };
    ensure!(id == request.job_id, "exact target ID changed");
    let mut store = Store::open(path.to_path_buf())?;
    let index = exact_index(&store.registry, request)?;
    let previous_phase = store.registry.jobs[index].phase;
    update(&mut store.registry.jobs[index]);
    let job = &store.registry.jobs[index];
    if job.spec.retention.is_some() && previous_phase != job.phase {
        store.save_execution_state(id)
    } else {
        store.save()
    }
}

fn record_start_failure(
    path: &Path,
    backend: &impl Backend,
    host: &Host,
    id: u64,
    expected: Option<&ExactJobRequest>,
    error: &anyhow::Error,
) -> Result<bool> {
    change_checked(path, id, expected, |job| {
        job.last_error = Some(format!("{error:#}"));
    })?;
    if !error.is::<systemd::StartNotAttempted>() {
        return Ok(false);
    }
    let (registry, job) = read_job_checked(path, id, expected)?;
    let expected_cgroup = systemd::expected_cgroup(host, &registry, &job);
    drop(registry);
    if job.phase != Phase::Starting
        || job.boot_id.as_deref() != Some(host.boot_id.as_str())
        || job.cgroup.as_deref() != Some(expected_cgroup.as_str())
        || backend.inspect(&job.unit)?.is_some()
        || !backend.empty(&expected_cgroup)?
    {
        return Ok(false);
    }
    // This backend proved no enqueue was attempted. Persist cleanup intent
    // before the normal ownership/whole-cgroup reconciliation checks. A crash
    // before this write keeps the original conservative Starting behavior.
    change_checked(path, id, expected, |job| {
        job.phase = Phase::Cleaning;
        job.cleanup_outcome = Some(if job.cancel_requested {
            Phase::Cancelled
        } else {
            Phase::Failed
        });
        job.exit = None;
    })?;
    reconcile_one_checked(path, backend, host, id, false, expected)?;
    Ok(true)
}

fn owned(registry: &Registry, job: &Job, unit: &Unit) -> Result<()> {
    ensure!(
        unit.description == registry.owner(job.id),
        "unit ownership mismatch; refusing to stop or adopt it"
    );
    ensure!(
        unit.cgroup.is_empty() || job.cgroup.as_deref() == Some(unit.cgroup.as_str()),
        "unit cgroup identity mismatch"
    );
    ensure!(
        unit.finished() || !unit.cgroup.is_empty(),
        "running unit omitted its cgroup"
    );
    Ok(())
}

fn completed(unit: &Unit) -> Phase {
    if unit.exit.result == "timeout" {
        Phase::TimedOut
    } else if unit.exit.result == "success" && unit.exit.code == 1 && unit.exit.status == 0 {
        Phase::Succeeded
    } else {
        Phase::Failed
    }
}

fn reconcile_one(
    path: &Path,
    backend: &impl Backend,
    host: &Host,
    id: u64,
    disk_emergency: bool,
) -> Result<()> {
    reconcile_one_checked(path, backend, host, id, disk_emergency, None)
}

fn reconcile_one_checked(
    path: &Path,
    backend: &impl Backend,
    host: &Host,
    id: u64,
    disk_emergency: bool,
    expected: Option<&ExactJobRequest>,
) -> Result<()> {
    let (registry, job) = read_job_checked(path, id, expected)?;
    if !job.phase.holds_resources() {
        return Ok(());
    }
    if job.launch_recovery.is_some() && job.boot_id.as_deref() == Some(host.boot_id.as_str()) {
        drop(registry);
        crate::recovery::resume(path, backend, host, id)?;
        if expected.is_some() {
            read_job_checked(path, id, expected)?;
        }
        return Ok(());
    }
    ensure!(
        job.cgroup.as_deref() == Some(systemd::expected_cgroup(host, &registry, &job).as_str()),
        "saved cgroup does not belong to this manager and namespace"
    );
    let unit = backend.inspect(&job.unit)?;
    if let Some(unit) = &unit {
        owned(&registry, &job, unit)?;
    }
    drop(registry);
    let old_boot = job.boot_id.as_deref() != Some(host.boot_id.as_str());
    let clock_expired = store::now()?.saturating_sub(job.started_at.context("no start timestamp")?)
        >= job.spec.timeout_seconds;

    if job.phase != Phase::Cleaning {
        let outcome = if old_boot {
            ensure!(
                unit.is_none(),
                "unit exists after boot identity changed; manual inspection required"
            );
            Some(Phase::Lost)
        } else if job.cancel_requested {
            // An unacknowledged start may still be accepted by the manager.
            ensure!(
                unit.is_some() || job.phase != Phase::Starting,
                "cancel pending: unresolved launch intent retains its reservation"
            );
            Some(Phase::Cancelled)
        } else if disk_emergency {
            ensure!(
                unit.is_some() || job.phase != Phase::Starting,
                "disk emergency with unresolved launch intent"
            );
            Some(Phase::Failed)
        } else if let Some(unit) = &unit {
            if unit.finished() {
                Some(completed(unit))
            } else if clock_expired {
                Some(Phase::TimedOut)
            } else {
                None
            }
        } else {
            ensure!(
                job.phase != Phase::Starting,
                "unresolved launch intent: unit absent; retain reservation until it appears or boot changes"
            );
            Some(Phase::Lost)
        };
        if let Some(outcome) = outcome {
            let exit = unit.as_ref().map(|u| u.exit.clone());
            change_checked(path, id, expected, |j| {
                j.phase = Phase::Cleaning;
                j.cleanup_outcome = Some(if j.launch_recovery.is_some() {
                    Phase::Lost
                } else if j.cancel_requested {
                    Phase::Cancelled
                } else {
                    outcome
                });
                j.exit = exit;
                j.last_error = if disk_emergency {
                    Some("disk free-space floor crossed; stopping owned jobs".into())
                } else {
                    None
                };
            })?; // Durable cleanup intent precedes destructive process control.
        } else {
            change_checked(path, id, expected, |j| {
                j.phase = Phase::Running;
                j.last_error = None;
            })?;
            return Ok(());
        }
    }

    // Reinspect before stopping; never issue a stop against a different owner.
    let (registry, job) = read_job_checked(path, id, expected)?;
    if let Some(unit) = backend.inspect(&job.unit)? {
        owned(&registry, &job, &unit)?;
        backend.stop(&job.unit)?;
    }
    if let Some(unit) = backend.inspect(&job.unit)? {
        owned(&registry, &job, &unit)?;
        ensure!(
            matches!(unit.active.as_str(), "inactive" | "failed"),
            "unit not stopped yet"
        );
    }
    let namespace = registry.namespace.clone();
    drop(registry);
    ensure!(
        backend.empty(job.cgroup.as_deref().context("no cgroup identity")?)?,
        "descendants remain; reservation retained"
    );
    let finished = store::now()?;
    change_checked(path, id, expected, |j| {
        j.complete(
            j.cleanup_outcome.unwrap_or(Phase::Lost),
            finished,
            &namespace,
        );
    })?;
    Ok(())
}

/// Admit or reconcile only the bound target. This function owns the runner
/// lock for this single pass; it neither ACKs a result nor runs a global pass.
pub fn run_exact_once(
    path: &Path,
    backend: &impl Backend,
    request: &ExactJobRequest,
) -> Result<ExactJobPass> {
    request.validate()?;
    store::safe_path(path)?;
    ensure!(
        path.is_dir() && path.join("registry.json").is_file(),
        "exact admission requires an existing state"
    );
    let _runner = store::runner_lock(path)?;
    let (registry, job) = read_job_checked(path, request.job_id, Some(request))?;
    if job.phase.is_terminal() {
        return Ok(ExactJobPass {
            admitted: false,
            held_reason: None,
            job,
        });
    }
    let host = backend.host()?;
    if job.phase.holds_resources() {
        // Headroom uncertainty must not skip cancellation or owned cleanup.
        let emergency = backend
            .headroom(&registry, &host)
            .is_ok_and(|free| free.disk_available < registry.config.disk_free_floor_bytes);
        drop(registry);
        if let Err(error) = reconcile_one_checked(
            path,
            backend,
            &host,
            request.job_id,
            emergency,
            Some(request),
        ) {
            let message = format!("{error:#}");
            change_checked(path, request.job_id, Some(request), |job| {
                job.last_error = Some(message);
            })?;
            return Err(error)
                .context("exact target reconciliation incomplete; reservation retained");
        }
        let (_, job) = read_job_checked(path, request.job_id, Some(request))?;
        return Ok(ExactJobPass {
            admitted: false,
            held_reason: None,
            job,
        });
    }
    ensure!(job.phase == Phase::Queued, "unsupported exact target phase");
    ensure!(
        registry.config.execution_enabled,
        "execution is disabled in this state"
    );
    ensure!(
        registry.config.budget.cpu_millis <= host.logical_cpus.saturating_mul(1000),
        "CPU budget exceeds available logical CPUs"
    );
    let headroom = backend.headroom(&registry, &host)?;
    drop(registry);
    let intent = {
        let mut store = Store::open(path.to_path_buf())?;
        // Revalidate all bindings at the durable reservation boundary.
        let index = exact_index(&store.registry, request)?;
        let config = store.registry.config.clone();
        let now = store::now()?;
        let namespace = store.registry.namespace.clone();
        let job = &store.registry.jobs[index];
        ensure!(
            job.phase == Phase::Queued,
            "exact target phase changed before admission"
        );
        if job.cancel_requested {
            let job = &mut store.registry.jobs[index];
            job.complete(Phase::Cancelled, now, &namespace);
            let job = job.clone();
            store.save()?;
            return Ok(ExactJobPass {
                admitted: false,
                held_reason: None,
                job,
            });
        }
        if job
            .spec
            .deadline_unix
            .is_some_and(|end| !job.spec.fits_deadline(now, end, config.stop_grace_seconds))
        {
            let job = &mut store.registry.jobs[index];
            job.last_error =
                Some("absolute deadline cannot fit execution and cleanup; never launched".into());
            job.complete(Phase::TimedOut, now, &namespace);
            let job = job.clone();
            store.save()?;
            return Ok(ExactJobPass {
                admitted: false,
                held_reason: None,
                job,
            });
        }
        let eligible = |candidate: &Job| {
            candidate.spec.fits_deadline(
                now,
                request.admission_until_unix,
                config.stop_grace_seconds,
            ) && candidate.spec.deadline_unix.is_none_or(|end| {
                candidate
                    .spec
                    .fits_deadline(now, end, config.stop_grace_seconds)
            })
        };
        let reason = if !eligible(job) {
            Some("cannot fit finite admission window; target remains queued".into())
        } else if let Some(reason) =
            scheduler::blocked_reason(job, &store.registry.jobs, &config, &headroom)
        {
            Some(reason)
        } else if scheduler::next_eligible(&store.registry.jobs, &config, &headroom, eligible)
            != Some(index)
        {
            Some("ordinary queue selection or fairness barrier does not select target".into())
        } else if store.registry.jobs[..index].iter().any(|peer| {
            peer.phase == Phase::Queued
                && !peer.cancel_requested
                && peer
                    .spec
                    .deadline_unix
                    .is_none_or(|end| peer.spec.fits_deadline(now, end, config.stop_grace_seconds))
        }) {
            // Global backfill advances earlier peers' bypass counters. An
            // exact pass cannot do that, so it must not consume that backfill.
            Some("backfill would require updating peer fairness counters".into())
        } else {
            None
        };
        if reason.is_some() {
            return Ok(ExactJobPass {
                admitted: false,
                held_reason: reason,
                job: store.registry.jobs[index].clone(),
            });
        }
        // No peer diagnostics, deadlines or bypass counters are changed.
        let cgroup = systemd::expected_cgroup(&host, &store.registry, &store.registry.jobs[index]);
        let job = &mut store.registry.jobs[index];
        job.phase = Phase::Starting;
        job.started_at = Some(now);
        job.boot_id = Some(host.boot_id.clone());
        job.cgroup = Some(cgroup);
        job.blocked_reason = None;
        job.reserve_on_start(&namespace)?;
        let job = job.clone();
        if job.spec.retention.is_some() {
            store.save_admitted(job.id)?;
        } else {
            store.save()?;
        }
        (store.registry, job)
    };
    // An uncertain start remains Starting. No later pass may start it again.
    let launch = backend.start(path, &intent.0, &intent.1);
    // Only the selected job is needed after launch; release retained history before readback.
    drop(intent);
    if let Err(error) = launch {
        if record_start_failure(path, backend, &host, request.job_id, Some(request), &error)? {
            return Err(error).context("launch was not attempted; pre-payload cleanup verified");
        }
        return Err(error).context("exact target launch intent retained; do not replay");
    }
    let (_, job) = read_job_checked(path, request.job_id, Some(request))?;
    Ok(ExactJobPass {
        admitted: true,
        held_reason: None,
        job,
    })
}

/// One reconciliation/admission pass. Clients remain available during all
/// systemd calls. A runner lock must be held by the caller for the whole pass.
pub fn tick(path: &Path, backend: &impl Backend, host: &Host, admit: bool) -> Result<Vec<u64>> {
    tick_until(path, backend, host, admit, None)
}

/// Finite runner admission; jobs that cannot fit this window stay queued.
pub fn tick_until(
    path: &Path,
    backend: &impl Backend,
    host: &Host,
    admit: bool,
    window_end: Option<u64>,
) -> Result<Vec<u64>> {
    tick_until_inner(path, backend, host, admit, window_end, None)
}

/// Run a pass and observe a cache token only from its initial durable snapshot.
pub fn tick_until_observed(
    path: &Path,
    backend: &impl Backend,
    host: &Host,
    admit: bool,
    window_end: Option<u64>,
    observed: &mut Option<store::IdleToken>,
) -> Result<Vec<u64>> {
    *observed = None;
    tick_until_inner(path, backend, host, admit, window_end, Some(observed))
}

fn tick_until_inner(
    path: &Path,
    backend: &impl Backend,
    host: &Host,
    admit: bool,
    window_end: Option<u64>,
    observed: Option<&mut Option<store::IdleToken>>,
) -> Result<Vec<u64>> {
    let observe_idle = observed.is_some();
    let (registry, idle_token) = {
        let store = Store::open(path.to_path_buf())?;
        let idle_token = if observe_idle {
            store.idle_token().ok().flatten()
        } else {
            None
        };
        (store.registry, idle_token)
    };
    if let Some(slot) = observed {
        *slot = idle_token;
    }

    // Admission prerequisites must not prevent cancellation or cleanup.
    let headroom = backend.headroom(&registry, host);
    let emergency = headroom
        .as_ref()
        .is_ok_and(|free| free.disk_available < registry.config.disk_free_floor_bytes);
    let active_ids = registry
        .jobs
        .iter()
        .filter(|j| j.phase.holds_resources())
        .map(|j| j.id)
        .collect::<Vec<_>>();
    let budget_cpu_millis = registry.config.budget.cpu_millis;
    let execution_enabled = registry.config.execution_enabled;
    // The token pins files, not history. Release this potentially large decoded
    // snapshot before reconciliation/admission opens another Store.
    drop(registry);
    let mut errors = Vec::new();
    for id in active_ids {
        if let Err(e) = reconcile_one(path, backend, host, id, emergency) {
            let message = format!("{e:#}");
            change(path, id, |j| j.last_error = Some(message.clone()))?;
            errors.push(format!("job {}: {message}", id));
        }
    }
    ensure!(
        errors.is_empty(),
        "reconciliation incomplete; no new admissions: {}",
        errors.join("; ")
    );
    if !admit {
        return Ok(Vec::new());
    }
    headroom?;
    if emergency {
        return Ok(Vec::new());
    }
    ensure!(
        budget_cpu_millis <= host.logical_cpus.saturating_mul(1000),
        "CPU budget exceeds available logical CPUs"
    );
    ensure!(
        execution_enabled,
        "execution is disabled in this state's configuration"
    );
    let mut started = Vec::new();
    loop {
        // Every accepted job is durably reserved before launching another.
        let headroom = {
            let snapshot = store::LockedSnapshot::open(path)?.into_registry();
            backend.headroom(&snapshot, host)?
        };
        let intent = {
            let mut store = Store::open(path.to_path_buf())?;
            let config = store.registry.config.clone();
            let now = store::now()?;
            let namespace = store.registry.namespace.clone();
            for job in store
                .registry
                .jobs
                .iter_mut()
                .filter(|j| j.phase == Phase::Queued)
            {
                if job
                    .spec
                    .deadline_unix
                    .is_some_and(|end| !job.spec.fits_deadline(now, end, config.stop_grace_seconds))
                {
                    job.last_error = Some(
                        "absolute deadline cannot fit execution and cleanup; never launched".into(),
                    );
                    job.complete(Phase::TimedOut, now, &namespace);
                }
            }
            // Exclude window-ineligible work from fairness without cancelling it.
            let fits_window = |job: &Job| {
                window_end
                    .is_none_or(|end| job.spec.fits_deadline(now, end, config.stop_grace_seconds))
            };
            // Stage only diagnostic updates. Keep job indices and the complete
            // borrowed registry intact instead of copying the retained history.
            let reasons: Vec<_> = store
                .registry
                .jobs
                .iter()
                .enumerate()
                .filter(|(_, job)| job.phase == Phase::Queued)
                .map(|(index, job)| {
                    let reason = if !fits_window(job) {
                        Some("cannot fit finite runner window; preserved for successor".into())
                    } else {
                        scheduler::blocked_reason(job, &store.registry.jobs, &config, &headroom)
                    };
                    (index, reason)
                })
                .collect();
            let selected =
                scheduler::next_eligible(&store.registry.jobs, &config, &headroom, fits_window);
            for (index, reason) in reasons {
                store.registry.jobs[index].blocked_reason = reason;
            }
            if let Some(i) = selected {
                scheduler::record_bypass(&mut store.registry.jobs, i);
                let cgroup =
                    systemd::expected_cgroup(host, &store.registry, &store.registry.jobs[i]);
                let job = &mut store.registry.jobs[i];
                job.phase = Phase::Starting;
                job.started_at = Some(store::now()?);
                job.boot_id = Some(host.boot_id.clone());
                job.cgroup = Some(cgroup);
                job.blocked_reason = None;
                job.reserve_on_start(&namespace)?;
                let job = job.clone();
                if job.spec.retention.is_some() {
                    store.save_admitted(job.id)?;
                } else {
                    store.save()?;
                }
                let registry = store.registry;
                Some((registry, job))
            } else {
                // A fairness barrier is distinct from a resource-fit decision.
                if let Some(barrier) = store
                    .registry
                    .jobs
                    .iter()
                    .find(|j| {
                        j.phase == Phase::Queued
                            && j.bypasses >= config.bypass_limit
                            && j.blocked_reason.is_some()
                    })
                    .map(|j| j.id)
                {
                    for job in store
                        .registry
                        .jobs
                        .iter_mut()
                        .filter(|j| j.phase == Phase::Queued && j.id > barrier)
                    {
                        job.blocked_reason = Some(format!("fairness barrier at job {barrier}"));
                    }
                }
                store.save()?;
                None
            }
        };
        let Some((registry, job)) = intent else {
            break;
        };
        // Do not retry this call after a crash or uncertain response.
        let launch = backend.start(path, &registry, &job);
        // Error recording opens another Store; do not overlap its history with this snapshot.
        drop(registry);
        if let Err(e) = launch {
            if record_start_failure(path, backend, host, job.id, None, &e)? {
                return Err(e).context("launch was not attempted; pre-payload cleanup verified");
            }
            return Err(e).context("launch intent retained; no additional admission this pass");
        }
        started.push(job.id);
    }
    Ok(started)
}
