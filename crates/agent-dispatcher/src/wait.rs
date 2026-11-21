//! Reconnectable observation of durable state. Waiting never runs/cancels work.
use crate::{
    model::{Completion, Job},
    store,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WaitReport {
    Completed { job_id: u64, completion: Completion },
    WaitTimedOut { job_id: u64, job: Option<Box<Job>> },
    WaitInterrupted { job_id: u64, job: Option<Box<Job>> },
}

pub fn wait(
    path: &Path,
    id: u64,
    timeout: Duration,
    poll: Duration,
    mut interrupted: impl FnMut() -> bool,
) -> Result<WaitReport> {
    store::safe_path(path)?;
    ensure!(!poll.is_zero(), "poll interval must be positive");
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("wait duration too large")?;
    let mut last_job = None;
    let mut token = None;
    let mut first_attempt = true;
    loop {
        if interrupted() {
            return Ok(WaitReport::WaitInterrupted {
                job_id: id,
                job: last_job,
            });
        }
        // A zero timeout permits one uncontended snapshot attempt. Subsequent
        // attempts must not extend the deadline while a writer retains its lock.
        if !first_attempt && Instant::now() >= deadline {
            return Ok(WaitReport::WaitTimedOut {
                job_id: id,
                job: last_job,
            });
        }
        first_attempt = false;
        // Acquisition/validation and the persistence barrier share the writer
        // lock. Contention never blocks; a successful read drops that guard
        // before polling or sleeping.
        let retry_after = match store::try_wait_snapshot(path, id, token.as_ref())? {
            Some(store::WaitSnapshot::Unchanged) => poll,
            Some(store::WaitSnapshot::Pending {
                job,
                token: next_token,
            }) => {
                last_job = Some(job);
                token = Some(next_token);
                poll
            }
            Some(store::WaitSnapshot::Complete(completion)) => {
                return Ok(WaitReport::Completed {
                    job_id: id,
                    completion,
                });
            }
            None => {
                // A brief writer lock should not consume a whole job-poll interval.
                poll.min(Duration::from_millis(10))
            }
        };
        if interrupted() {
            return Ok(WaitReport::WaitInterrupted {
                job_id: id,
                job: last_job,
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(WaitReport::WaitTimedOut {
                job_id: id,
                job: last_job,
            });
        }
        let wake_at = Instant::now() + retry_after.min(remaining);
        while Instant::now() < wake_at {
            if interrupted() {
                return Ok(WaitReport::WaitInterrupted {
                    job_id: id,
                    job: last_job,
                });
            }
            thread::sleep(
                wake_at
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100)),
            );
        }
    }
}
