use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    /// 1000 = one CPU. Admission reserves the quota, not predicted average usage.
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub tasks: u64,
    /// Cooperative upper estimate, not a filesystem quota.
    pub disk_bytes: u64,
}

impl Resources {
    pub fn fits(&self, budget: &Self) -> bool {
        self.cpu_millis <= budget.cpu_millis
            && self.memory_bytes <= budget.memory_bytes
            && self.tasks <= budget.tasks
            && self.disk_bytes <= budget.disk_bytes
    }

    pub fn checked_add(&self, other: &Self) -> Option<Self> {
        Some(Self {
            cpu_millis: self.cpu_millis.checked_add(other.cpu_millis)?,
            memory_bytes: self.memory_bytes.checked_add(other.memory_bytes)?,
            tasks: self.tasks.checked_add(other.tasks)?,
            disk_bytes: self.disk_bytes.checked_add(other.disk_bytes)?,
        })
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.cpu_millis >= 10,
            "CPU quota must be at least 10 millicpus"
        );
        ensure!(self.cpu_millis <= 1_000_000, "CPU quota too large");
        ensure!(
            self.memory_bytes >= 1_048_576,
            "memory limit must be at least 1 MiB"
        );
        ensure!(self.tasks >= 2, "task limit must be at least 2");
        ensure!(
            self.disk_bytes > 0,
            "declare a nonzero disk reservation, including output/logs"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub budget: Resources,
    pub interactive_memory_reserve_bytes: u64,
    pub disk_free_floor_bytes: u64,
    /// All declared job output must be on this filesystem.
    pub disk_path: PathBuf,
    pub max_parallel: usize,
    pub bypass_limit: u32,
    pub poll_seconds: u64,
    pub stop_grace_seconds: u64,
    /// Templates are inert until the operator explicitly enables execution.
    pub execution_enabled: bool,
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        self.budget.validate()?;
        ensure!(self.disk_path.is_absolute(), "disk_path must be absolute");
        ensure!(
            self.interactive_memory_reserve_bytes >= 1_048_576,
            "RAM reserve is required"
        );
        ensure!(self.disk_free_floor_bytes > 0, "disk floor is required");
        ensure!(
            (1..=128).contains(&self.max_parallel),
            "max_parallel must be 1..128"
        );
        ensure!(
            (1..=100).contains(&self.bypass_limit),
            "bypass_limit must be 1..100"
        );
        ensure!(
            (1..=60).contains(&self.poll_seconds),
            "poll_seconds must be 1..60"
        );
        ensure!(
            (1..=10).contains(&self.stop_grace_seconds),
            "stop grace must be 1..10 seconds"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub label: String,
    /// A human approval, task, or other existing authorization reference.
    /// Metadata only: the dispatcher does not issue or verify approvals.
    pub authorization_ref: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Estimate is retained for planning/feedback. Admission uses limits.
    pub estimate: Resources,
    /// Aggregate capacity reserved for the host and caller-owned external work.
    pub limits: Resources,
    /// Optional native process caps inside the aggregate reservation.
    /// Requires retention until external cleanup is independently accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_limits: Option<HostLimits>,
    pub timeout_seconds: u64,
    /// Absolute UTC completion boundary, including declared external cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cleanup_seconds: u64,
    #[serde(default)]
    pub exclusive_keys: Vec<String>,
    /// Retain admitted capacity until an exact caller-accepted release.
    /// Consistency metadata, not authority or proof of acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<RetentionPolicy>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostLimits {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub tasks: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RetentionPolicy {
    pub acceptor: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RetainedReservation {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ReservationRelease>,
}

/// Exact caller consistency bindings, not an authorization issuer.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRequest {
    pub job_id: u64,
    pub expected_namespace: String,
    pub expected_request_id: String,
    pub expected_spec: JobSpec,
    pub expected_config: Config,
    pub expected_hold_id: String,
    /// Canonical completion without consumer acknowledgements.
    pub expected_completion: Completion,
    pub expected_boot_id: String,
    pub expected_unit: String,
    pub expected_cgroup: String,
    pub evidence_id: String,
    pub evidence_sha256: String,
    pub accepted_by: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReservationRelease {
    pub request: ReleaseRequest,
    pub released_at: u64,
}

impl ReleaseRequest {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.job_id > 0, "release job ID must be positive");
        ensure!(
            self.expected_namespace.len() == 32
                && self
                    .expected_namespace
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit()),
            "invalid release namespace"
        );
        validate_consumer_key(&self.expected_request_id)?;
        validate_consumer_key(&self.evidence_id)?;
        validate_consumer_key(&self.accepted_by)?;
        self.expected_config.validate()?;
        self.expected_spec.validate(&self.expected_config)?;
        ensure!(
            self.expected_spec
                .retention
                .as_ref()
                .is_some_and(|p| p.acceptor == self.accepted_by),
            "release acceptor does not match retention policy"
        );
        ensure!(
            self.evidence_sha256.len() == 64
                && self.evidence_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "release evidence must have a SHA-256 digest"
        );
        ensure!(
            self.expected_hold_id
                == format!("{}:{}:reservation:1", self.expected_namespace, self.job_id)
                && self.expected_unit
                    == format!("ad{}j{}.service", self.expected_namespace, self.job_id),
            "invalid release hold/unit identity"
        );
        ensure!(
            !self.expected_boot_id.is_empty()
                && self.expected_boot_id.len() <= 128
                && !self.expected_boot_id.chars().any(char::is_control)
                && self.expected_cgroup.starts_with('/')
                && self.expected_cgroup.len() > 1
                && self.expected_cgroup.len() <= 4096
                && !self.expected_cgroup.chars().any(char::is_control),
            "invalid release ownership bindings"
        );
        ensure!(
            self.expected_completion.outcome.is_terminal()
                && self.expected_completion.acknowledged_by.is_empty()
                && self.expected_completion.id
                    == format!("{}:{}:completion:1", self.expected_namespace, self.job_id),
            "release requires a canonical terminal completion"
        );
        Ok(())
    }

    pub(crate) fn matches_job(
        &self,
        registry: &Registry,
        job: &Job,
        check_config: bool,
    ) -> Result<()> {
        self.validate()?;
        ensure!(
            registry.namespace == self.expected_namespace
                && job.id == self.job_id
                && job.request_id.as_deref() == Some(self.expected_request_id.as_str())
                && job.spec == self.expected_spec
                && job.unit == self.expected_unit
                && job.boot_id.as_deref() == Some(self.expected_boot_id.as_str())
                && job.cgroup.as_deref() == Some(self.expected_cgroup.as_str())
                && job
                    .reservation
                    .as_ref()
                    .is_some_and(|r| r.id == self.expected_hold_id),
            "release job/ownership/hold bindings changed"
        );
        ensure!(
            !check_config || registry.config == self.expected_config,
            "release configuration changed"
        );
        ensure!(
            registry.terminal_completion(job)? == self.expected_completion,
            "release completion changed"
        );
        Ok(())
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl JobSpec {
    /// Native process controls; admission always reserves the full `limits`.
    pub fn host_resources(&self) -> Resources {
        let mut resources = self.limits.clone();
        if let Some(host) = &self.host_limits {
            resources.cpu_millis = host.cpu_millis;
            resources.memory_bytes = host.memory_bytes;
            resources.tasks = host.tasks;
        }
        resources
    }

    pub fn fits_deadline(&self, now: u64, end: u64, stop_grace: u64) -> bool {
        now.checked_add(self.timeout_seconds)
            .and_then(|v| v.checked_add(self.cleanup_seconds))
            .and_then(|v| v.checked_add(stop_grace))
            .is_some_and(|v| v <= end)
    }

    pub fn validate(&self, config: &Config) -> Result<()> {
        self.validate_fields()?;
        ensure!(
            self.limits.fits(&config.budget),
            "job cannot fit host budget"
        );
        Ok(())
    }

    fn validate_fields(&self) -> Result<()> {
        if let Some(policy) = &self.retention {
            validate_consumer_key(&policy.acceptor)?;
        }
        ensure!(
            !self.label.trim().is_empty() && self.label.len() <= 200,
            "label is required (max 200 bytes)"
        );
        ensure!(
            !self.authorization_ref.trim().is_empty() && self.authorization_ref.len() <= 1000,
            "existing authorization_ref is required (max 1000 bytes)"
        );
        ensure!(
            !self.argv.is_empty() && self.argv.len() <= 256,
            "argv must contain 1..256 elements"
        );
        ensure!(
            PathBuf::from(&self.argv[0]).is_absolute(),
            "executable must be an absolute path"
        );
        ensure!(
            self.argv
                .iter()
                .all(|s| !s.contains('\0') && s.len() <= 65536),
            "invalid argv"
        );
        ensure!(self.cwd.is_absolute(), "cwd must be absolute");
        self.estimate.validate()?;
        self.limits.validate()?;
        if self.host_limits.is_some() {
            ensure!(
                self.retention.is_some(),
                "host limits require retained capacity"
            );
            let host = self.host_resources();
            host.validate()?;
            ensure!(
                host.fits(&self.limits),
                "host limits exceed aggregate limits"
            );
        }
        ensure!(self.estimate.fits(&self.limits), "estimate exceeds limits");
        ensure!(
            (1..=604800).contains(&self.timeout_seconds),
            "timeout must be 1..604800 seconds"
        );
        ensure!(self.cleanup_seconds <= 604800, "cleanup reserve too large");
        ensure!(self.exclusive_keys.len() <= 64, "too many exclusive keys");
        let mut keys = self.exclusive_keys.clone();
        keys.sort();
        keys.dedup();
        ensure!(
            keys.len() == self.exclusive_keys.len(),
            "duplicate exclusive key"
        );
        ensure!(
            keys.iter().all(|k| !k.is_empty()
                && k.len() <= 128
                && k.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_:./".contains(&b))),
            "invalid exclusive key"
        );
        ensure!(self.env.len() <= 128, "too many environment variables");
        ensure!(
            self.env.iter().all(|(k, v)| !k.is_empty()
                && k.len() <= 128
                && !k.starts_with("AD_")
                && k.bytes().enumerate().all(|(i, b)| b == b'_'
                    || b.is_ascii_alphabetic()
                    || (i > 0 && b.is_ascii_digit()))
                && !v.contains('\0')
                && v.len() <= 65536),
            "invalid environment"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Starting,
    Running,
    Cleaning,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Lost,
}

impl Phase {
    pub fn holds_resources(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Cleaning)
    }

    pub fn is_terminal(self) -> bool {
        self != Self::Queued && !self.holds_resources()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExitRecord {
    pub result: String,
    pub code: i32,
    pub status: i32,
}

pub fn validate_consumer_key(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_:./".contains(&b)),
        "request/consumer key must contain 1..128 letters, digits, or -_:./"
    );
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub id: String,
    pub outcome: Phase,
    pub finished_at: u64,
    pub exit: Option<ExitRecord>,
    pub log_ref: String,
    #[serde(default)]
    pub acknowledged_by: Vec<String>,
}

/// A permanent execution revocation for an unresolved launch. This record is
/// introduced only by the explicit recovery command, never by an absence poll.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LaunchRecovery {
    pub token: String,
    pub boot_id: String,
    pub manager_cgroup: String,
    pub requested_at: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub spec: JobSpec,
    pub cwd_dev: u64,
    pub cwd_ino: u64,
    pub phase: Phase,
    pub submitted_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub bypasses: u32,
    pub cancel_requested: bool,
    pub boot_id: Option<String>,
    pub unit: String,
    pub cgroup: Option<String>,
    /// Intended terminal job phase saved before cleanup, not a cleanup-success flag.
    pub cleanup_outcome: Option<Phase>,
    pub exit: Option<ExitRecord>,
    pub last_error: Option<String>,
    pub blocked_reason: Option<String>,
    pub log_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<Completion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_recovery: Option<LaunchRecovery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Keep the large release receipt out of every historical job allocation.
    pub reservation: Option<Box<RetainedReservation>>,
}

impl Job {
    pub fn reserves_resources(&self) -> bool {
        self.phase.holds_resources()
            || self
                .reservation
                .as_ref()
                .is_some_and(|r| r.release.is_none())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn reserve_on_start(&mut self, namespace: &str) -> Result<()> {
        if self.spec.retention.is_some() {
            ensure!(
                self.phase == Phase::Starting && self.reservation.is_none(),
                "reservation already admitted"
            );
            self.reservation = Some(Box::new(RetainedReservation {
                id: format!("{namespace}:{}:reservation:1", self.id),
                release: None,
            }));
        }
        Ok(())
    }

    /// Called only after verified cleanup, or cancellation before launch.
    pub fn complete(&mut self, outcome: Phase, finished_at: u64, namespace: &str) {
        self.phase = outcome;
        self.finished_at = Some(finished_at);
        self.blocked_reason = None;
        self.completion = Some(Completion {
            id: format!("{namespace}:{}:completion:1", self.id),
            outcome,
            finished_at,
            exit: self.exit.clone(),
            log_ref: self.log_ref.clone(),
            acknowledged_by: Vec::new(),
        });
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    pub version: u32,
    pub namespace: String,
    pub next_id: u64,
    pub config: Config,
    pub jobs: Vec<Job>,
}

impl Registry {
    pub fn validate(&self) -> Result<()> {
        ensure!((1..=3).contains(&self.version), "unsupported state version");
        ensure!(
            self.namespace.len() == 32 && self.namespace.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid namespace"
        );
        self.config.validate()?;
        let mut previous = 0;
        let mut requests = std::collections::BTreeSet::new();
        for job in &self.jobs {
            if let Some(recovery) = &job.launch_recovery {
                ensure!(self.version == 3, "recovery requires state version 3");
                ensure!(
                    recovery.token.len() == 32
                        && recovery.token.bytes().all(|b| b.is_ascii_hexdigit())
                        && job.boot_id.as_deref() == Some(recovery.boot_id.as_str())
                        && !recovery.manager_cgroup.is_empty(),
                    "invalid launch recovery identity"
                );
                ensure!(
                    matches!(job.phase, Phase::Starting | Phase::Cleaning | Phase::Lost),
                    "revoked launch cannot become runnable or successful"
                );
                if job.phase == Phase::Cleaning {
                    ensure!(
                        job.cleanup_outcome == Some(Phase::Lost),
                        "recovery outcome must remain unknown"
                    );
                }
                ensure!(job.exit.is_none(), "recovery cannot invent an exit result");
            }
            ensure!(
                job.id > previous && job.id < self.next_id,
                "invalid job sequence"
            );
            previous = job.id;
            if let Some(key) = &job.request_id {
                validate_consumer_key(key)?;
                ensure!(requests.insert(key), "duplicate request ID");
            }
            if job.phase.is_terminal() && !job.reserves_resources() {
                job.spec.validate_fields()?;
            } else {
                job.spec.validate(&self.config)?;
            }
            if job.spec.retention.is_some() {
                ensure!(
                    job.request_id.is_some(),
                    "retention requires an idempotent request ID"
                );
                ensure!(
                    job.started_at.is_none() || job.reservation.is_some(),
                    "admitted retention omitted its reservation"
                );
            } else {
                ensure!(
                    job.reservation.is_none(),
                    "reservation without retention policy"
                );
            }
            if let Some(reservation) = &job.reservation {
                ensure!(
                    reservation.id == format!("{}:{}:reservation:1", self.namespace, job.id)
                        && job.phase != Phase::Queued
                        && job.started_at.is_some()
                        && job.boot_id.is_some()
                        && job.cgroup.is_some(),
                    "invalid admitted reservation identity"
                );
                if let Some(release) = &reservation.release {
                    release.request.matches_job(self, job, false)?;
                    ensure!(
                        release.released_at >= release.request.expected_completion.finished_at,
                        "release predates completion"
                    );
                }
            }
            ensure!(job.unit == self.unit(job.id), "unit identity mismatch");
            ensure!(
                job.log_ref == format!("journal:user-unit:{}", job.unit),
                "log identity mismatch"
            );
            if job.phase.holds_resources() {
                ensure!(
                    job.boot_id.is_some() && job.cgroup.is_some() && job.started_at.is_some(),
                    "missing execution intent"
                );
            }
            if job.phase == Phase::Cleaning {
                ensure!(
                    job.cleanup_outcome
                        .is_some_and(|p| !p.holds_resources() && p != Phase::Queued),
                    "invalid cleanup intent"
                );
            }
            if job.phase.is_terminal() {
                ensure!(
                    job.finished_at.is_some(),
                    "terminal job omitted finish timestamp"
                );
            }
            if let Some(completion) = &job.completion {
                ensure!(
                    job.phase.is_terminal(),
                    "completion before cleanup finished"
                );
                let expected = self.terminal_completion(job)?;
                ensure!(
                    completion.id == expected.id
                        && completion.outcome == expected.outcome
                        && completion.finished_at == expected.finished_at
                        && completion.exit == expected.exit
                        && completion.log_ref == expected.log_ref,
                    "completion identity/content mismatch"
                );
                ensure!(
                    completion.acknowledged_by.len() <= 128,
                    "too many acknowledgement consumers"
                );
                let mut consumers = std::collections::BTreeSet::new();
                for consumer in &completion.acknowledged_by {
                    validate_consumer_key(consumer)?;
                    ensure!(consumers.insert(consumer), "duplicate acknowledgement");
                }
            }
        }
        Ok(())
    }

    /// Legacy terminal records already contain durable completion facts.
    /// Derive their stable event identity without mutating state during a wait.
    pub fn terminal_completion(&self, job: &Job) -> Result<Completion> {
        ensure!(job.phase.is_terminal(), "job cleanup is not complete");
        let finished_at = job
            .finished_at
            .context("terminal job omitted finish timestamp")?;
        Ok(Completion {
            id: format!("{}:{}:completion:1", self.namespace, job.id),
            outcome: job.phase,
            finished_at,
            exit: job.exit.clone(),
            log_ref: job.log_ref.clone(),
            acknowledged_by: Vec::new(),
        })
    }

    pub fn unit(&self, id: u64) -> String {
        format!("ad{}j{id}.service", self.namespace)
    }
    pub fn slice(&self) -> String {
        format!("ad{}.slice", self.namespace)
    }
    pub fn owner(&self, id: u64) -> String {
        format!("agent-dispatcher:{}:{id}", self.namespace)
    }
}
