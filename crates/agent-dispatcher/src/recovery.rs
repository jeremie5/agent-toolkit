//! Explicit recovery of an uncertain launch. Absence by itself never authorizes
//! release. Caller custody, durable execution revocation, an acknowledged
//! retained manager name fence, and quiescence are all required.
use crate::{
    model::{Job, LaunchRecovery, Phase, Registry},
    store::{self, LockedSnapshot, Store},
    systemd::{self, Backend, Host},
};
use anyhow::{Context, Result, ensure};
use std::path::Path;

fn snapshot(path: &Path, id: u64) -> Result<(Registry, Job)> {
    let snapshot = LockedSnapshot::open(path)?;
    let job = snapshot
        .registry
        .jobs
        .iter()
        .find(|j| j.id == id)
        .context("unknown job")?
        .clone();
    let registry = snapshot.into_registry();
    Ok((registry, job))
}

fn identity(registry: &Registry, job: &Job, host: &Host) -> Result<()> {
    ensure!(
        job.boot_id.as_deref() == Some(host.boot_id.as_str()),
        "recovery boot identity changed; use normal reconciliation after reboot"
    );
    ensure!(
        job.cgroup.as_deref() == Some(systemd::expected_cgroup(host, registry, job).as_str()),
        "recovery cgroup identity mismatch"
    );
    if let Some(recovery) = &job.launch_recovery {
        ensure!(
            recovery.boot_id == host.boot_id && recovery.manager_cgroup == host.manager_cgroup,
            "recovery manager identity changed"
        );
    }
    Ok(())
}

/// Acquires the existing lifetime runner lock. A live coordinator must first be
/// stopped and its whole control cgroup reaped; this does not create a bypass
/// lock or run any queued work. Expected identities are mandatory target guards.
pub fn recover_launch(
    path: &Path,
    backend: &impl Backend,
    id: u64,
    expected_namespace: &str,
    expected_boot: &str,
    expected_unit: &str,
) -> Result<()> {
    let _runner = store::runner_lock(path)?;
    let host = backend.host()?;
    let (registry, job) = snapshot(path, id)?;
    ensure!(
        registry.namespace == expected_namespace
            && job.unit == expected_unit
            && host.boot_id == expected_boot,
        "recovery target identity mismatch"
    );
    identity(&registry, &job, &host)?;
    if job.launch_recovery.is_some() && job.phase == Phase::Lost {
        // Repeating an already completed recovery never changes its receipt.
        return Ok(());
    }
    ensure!(
        matches!(job.phase, Phase::Starting | Phase::Cleaning),
        "only unresolved starting launches or their pending recovery can be recovered"
    );
    ensure!(
        registry
            .jobs
            .iter()
            .all(|j| j.id == id || !j.phase.holds_resources()),
        "other active jobs prevent isolated launch recovery"
    );
    // The next writable open decodes its own registry. Release this large
    // history snapshot before that allocation or the nested resume pass.
    drop(registry);
    if job.launch_recovery.is_none() {
        ensure!(
            job.phase == Phase::Starting && backend.inspect(&job.unit)?.is_none(),
            "existing unit must use normal reconciliation; do not abandon it"
        );
        backend.launch_quiescent(path, &job)?;
        let mut store = Store::open(path.to_path_buf())?;
        store.registry.version = 3;
        let job = store
            .registry
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .context("unknown job")?;
        ensure!(
            job.phase == Phase::Starting && job.launch_recovery.is_none(),
            "launch state changed before durable revocation"
        );
        job.launch_recovery = Some(LaunchRecovery {
            token: store::token()?,
            boot_id: host.boot_id.clone(),
            manager_cgroup: host.manager_cgroup.clone(),
            requested_at: store::now()?,
        });
        job.last_error = Some("launch revoked; outcome unknown; reservation retained until manager fence and quiescence verified".into());
        // Version3 intentionally fails closed in legacy readers/__exec binaries.
        // Save+directory sync precede ANY manager-side fencing mutation.
        store.save()?;
    }
    resume(path, backend, &host, id)
}

/// Called only while holding the existing runner lock, including after restart.
pub(crate) fn resume(path: &Path, backend: &impl Backend, host: &Host, id: u64) -> Result<()> {
    let (registry, job) = snapshot(path, id)?;
    identity(&registry, &job, host)?;
    ensure!(
        job.launch_recovery.is_some() && matches!(job.phase, Phase::Starting | Phase::Cleaning),
        "no pending launch recovery"
    );
    if backend.verify_launch_fence(&registry, &job).is_err() {
        backend.fence_launch(path, &registry, &job)?;
    }
    backend.verify_launch_fence(&registry, &job)?;
    backend.launch_quiescent(path, &job)?;
    let current = backend.host()?;
    ensure!(
        current.boot_id == host.boot_id && current.manager_cgroup == host.manager_cgroup,
        "manager/boot changed during fencing"
    );
    // Do not keep the decoded history alive while opening a writable Store.
    drop(registry);
    if job.phase == Phase::Starting {
        let mut store = Store::open(path.to_path_buf())?;
        let job = store
            .registry
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .context("unknown job")?;
        job.phase = Phase::Cleaning;
        job.cleanup_outcome = Some(Phase::Lost);
        job.exit = None;
        job.last_error = Some("launch outcome unknown; durable execution revocation and exact manager name fence retained".into());
        if job.spec.retention.is_some() {
            store.save_execution_state(id)?;
        } else {
            store.save()?;
        }
    }
    // Recheck after the durable cleanup transition. An uncertain verification
    // or interrupted save leaves a resource-holding state, never a completion.
    let (registry, job) = snapshot(path, id)?;
    backend.verify_launch_fence(&registry, &job)?;
    backend.launch_quiescent(path, &job)?;
    let current = backend.host()?;
    identity(&registry, &job, &current)?;
    // The final write has its own locked decode; only the selected job is
    // needed beyond this point.
    drop(registry);
    let mut store = Store::open(path.to_path_buf())?;
    let namespace = store.registry.namespace.clone();
    let job = store
        .registry
        .jobs
        .iter_mut()
        .find(|j| j.id == id)
        .context("unknown job")?;
    job.complete(Phase::Lost, store::now()?, &namespace);
    if job.spec.retention.is_some() {
        store.save_execution_state(id)?;
    } else {
        store.save()?;
    }
    Ok(())
}
