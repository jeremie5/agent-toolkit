//! Pure deterministic admission. No process execution or host mutation.
use crate::model::{Config, Job, Phase, Resources};
use std::collections::BTreeSet;

#[derive(Clone, Debug)]
pub struct Headroom {
    pub memory_available: u64,
    pub disk_available: u64,
}

pub fn blocked_reason(job: &Job, jobs: &[Job], config: &Config, free: &Headroom) -> Option<String> {
    let held: Vec<_> = jobs.iter().filter(|j| j.reserves_resources()).collect();
    if held.len() >= config.max_parallel {
        return Some("parallel slot limit".into());
    }
    let used = held.iter().try_fold(Resources::default(), |sum, j| {
        sum.checked_add(&j.spec.limits)
    });
    let total = used.and_then(|sum| sum.checked_add(&job.spec.limits));
    let Some(total) = total else {
        return Some("reservation overflow".into());
    };
    if !total.fits(&config.budget) {
        return Some("configured hard-limit budget".into());
    }
    if total.memory_bytes
        > free
            .memory_available
            .saturating_sub(config.interactive_memory_reserve_bytes)
    {
        return Some("live RAM headroom / interactive reserve".into());
    }
    if total.disk_bytes
        > free
            .disk_available
            .saturating_sub(config.disk_free_floor_bytes)
    {
        return Some("live filesystem headroom / disk floor".into());
    }
    let keys: BTreeSet<_> = held.iter().flat_map(|j| &j.spec.exclusive_keys).collect();
    if job.spec.exclusive_keys.iter().any(|k| keys.contains(k)) {
        return Some("exclusive key held".into());
    }
    None
}

/// FIFO with bounded backfill. After N bypasses a blocked older job forms a
/// barrier, so younger arrivals cannot perpetually prevent it from starting.
pub fn next(jobs: &[Job], config: &Config, free: &Headroom) -> Option<usize> {
    next_eligible(jobs, config, free, |_| true)
}

pub(crate) fn next_eligible(
    jobs: &[Job],
    config: &Config,
    free: &Headroom,
    eligible: impl Fn(&Job) -> bool,
) -> Option<usize> {
    for (i, job) in jobs
        .iter()
        .enumerate()
        .filter(|(_, j)| j.phase == Phase::Queued && !j.cancel_requested && eligible(j))
    {
        if blocked_reason(job, jobs, config, free).is_none() {
            return Some(i);
        }
        if job.bypasses >= config.bypass_limit {
            return None;
        }
    }
    None
}

pub fn record_bypass(jobs: &mut [Job], admitted: usize) {
    for job in &mut jobs[..admitted] {
        if job.phase == Phase::Queued && !job.cancel_requested {
            job.bypasses = job.bypasses.saturating_add(1);
        }
    }
}
