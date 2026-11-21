use crate::model::{
    Completion, Job, JobSpec, Phase, Registry, ReleaseRequest, ReservationRelease,
    validate_consumer_key,
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub fn token() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn safe_path(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "path must be absolute");
    let text = path.to_str().context("path must be UTF-8")?;
    ensure!(
        !text.contains('%') && !text.chars().any(char::is_control),
        "path contains a systemd specifier/control character"
    );
    let mut prefix = PathBuf::new();
    for c in path.components() {
        ensure!(
            matches!(c, Component::RootDir | Component::Normal(_)),
            "path must not contain . or .."
        );
        prefix.push(c);
        match fs::symlink_metadata(&prefix) {
            Ok(m) => ensure!(
                !m.file_type().is_symlink(),
                "symlink component: {}",
                prefix.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub fn private_dir(path: &Path) -> Result<()> {
    safe_path(path)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "state must be an owned private directory (0700): {}",
        path.display()
    );
    Ok(())
}

fn open_directory(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryStamp {
    dev: u64,
    ino: u64,
    uid: u32,
    gid: u32,
    mode: u32,
}

impl DirectoryStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RegistryStamp {
    dev: u64,
    ino: u64,
    size: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    nlink: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl RegistryStamp {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
            nlink: metadata.nlink(),
            mtime: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }
}

/// Identity of a registry snapshot whose contents have been validated and whose
/// directory entry has crossed the persistence barrier. The pinned file
/// descriptors prevent inode reuse while this identity is cached.
struct SnapshotIdentity {
    path: PathBuf,
    directory: File,
    directory_stamp: DirectoryStamp,
    registry: File,
    registry_stamp: RegistryStamp,
}

/// A pinned identity for an idle terminal-only registry.
pub struct IdleToken {
    identity: SnapshotIdentity,
}

/// A pending job observation bound to the state path and requested job ID.
pub(crate) struct WaitToken {
    job_id: u64,
    identity: SnapshotIdentity,
}

pub(crate) enum WaitSnapshot {
    Unchanged,
    Pending { job: Box<Job>, token: WaitToken },
    Complete(Completion),
}

fn checked_directory(path: &Path) -> Result<(File, DirectoryStamp)> {
    safe_path(path)?;
    let named = fs::symlink_metadata(path)?;
    ensure!(
        named.is_dir() && named.uid() == unsafe { libc::geteuid() } && named.mode() & 0o077 == 0,
        "state must be an owned private directory (0700): {}",
        path.display()
    );
    let file = open_directory(path)?;
    let stamp = DirectoryStamp::from_metadata(&file.metadata()?);
    ensure!(
        stamp == DirectoryStamp::from_metadata(&named),
        "state directory changed while opening: {}",
        path.display()
    );
    Ok((file, stamp))
}

impl SnapshotIdentity {
    fn pin(path: &Path) -> Result<Self> {
        let (directory, directory_stamp) = checked_directory(path)?;
        let registry = open_file(&path.join("registry.json"), false)?;
        let registry_stamp = RegistryStamp::from_metadata(&registry.metadata()?);
        Ok(Self {
            path: path.to_path_buf(),
            directory,
            directory_stamp,
            registry,
            registry_stamp,
        })
    }

    /// Read and validate the exact registry file that will be held by the
    /// returned identity, then sync the directory before exposing the snapshot.
    fn read_durable(path: &Path) -> Result<(Registry, Self)> {
        let (directory, directory_stamp) = checked_directory(path)?;
        let mut registry = open_file(&path.join("registry.json"), false)?;
        let registry_stamp = RegistryStamp::from_metadata(&registry.metadata()?);
        #[cfg(test)]
        faults::hit(faults::Point::ReadRegistry, path)?;
        let decoded = decode_registry(&mut registry)?;
        ensure!(
            RegistryStamp::from_metadata(&registry.metadata()?) == registry_stamp,
            "registry changed while reading: {}",
            path.display()
        );
        sync_directory_file(path, &directory)?;

        // Confirm that the names still identify the descriptors whose bytes
        // were read and synced before allowing either a completion or token to
        // escape the writer lock.
        let (_named_directory, named_directory_stamp) = checked_directory(path)?;
        ensure!(
            named_directory_stamp == directory_stamp
                && DirectoryStamp::from_metadata(&directory.metadata()?) == directory_stamp,
            "state directory changed while reading: {}",
            path.display()
        );
        let named_registry = fs::symlink_metadata(path.join("registry.json"))?;
        ensure!(
            RegistryStamp::from_metadata(&named_registry) == registry_stamp
                && RegistryStamp::from_metadata(&registry.metadata()?) == registry_stamp,
            "registry changed while reading: {}",
            path.display()
        );

        Ok((
            decoded,
            Self {
                path: path.to_path_buf(),
                directory,
                directory_stamp,
                registry,
                registry_stamp,
            },
        ))
    }

    /// Check the exact pinned identity while the caller already holds the
    /// cooperative writer lock.
    fn unchanged_locked(&self, path: &Path) -> Result<bool> {
        if self.path.as_path() != path {
            return Ok(false);
        }

        let (_directory, directory_stamp) = checked_directory(path)?;
        if directory_stamp != self.directory_stamp
            || DirectoryStamp::from_metadata(&self.directory.metadata()?) != self.directory_stamp
        {
            return Ok(false);
        }

        let registry = open_file(&path.join("registry.json"), false)?;
        let registry_stamp = RegistryStamp::from_metadata(&registry.metadata()?);
        Ok(registry_stamp == self.registry_stamp
            && RegistryStamp::from_metadata(&self.registry.metadata()?) == self.registry_stamp)
    }
}

impl WaitToken {
    fn matches(&self, path: &Path, job_id: u64) -> bool {
        self.job_id == job_id && self.identity.path.as_path() == path
    }
}

fn open_file(path: &Path, create: bool) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    #[cfg(test)]
    faults::hit(faults::Point::AfterOpen, path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0
            && m.nlink() == 1,
        "state file must be owned, private, and singly linked"
    );
    Ok(f)
}

/// Visible snapshot for internal callers already holding the registry lock, or
/// execution-intent checks that do not publish a durable completion/reply.
/// Result consumers must use `try_durable_snapshot` instead.
pub fn read_registry(path: &Path) -> Result<Registry> {
    #[cfg(test)]
    faults::hit(faults::Point::ReadRegistry, path)?;
    decode_registry(open_file(&path.join("registry.json"), false)?)
}

fn decode_registry(reader: impl Read) -> Result<Registry> {
    let registry: Registry = serde_json::from_reader(BufReader::new(reader))
        .context("invalid registry; refusing to replace state")?;
    registry.validate()?;
    Ok(registry)
}

/// Try to pin a snapshot behind the writer lock without waiting for its owner.
/// A successful read completes any interrupted post-rename persistence barrier;
/// the lock is dropped before returning. Contention returns None so the caller
/// can observe its deadline and interruption flag.
pub fn try_durable_snapshot(path: &Path) -> Result<Option<Registry>> {
    private_dir(path)?;
    let lock = open_file(&path.join("registry.lock"), true)?;
    match lock.try_lock_exclusive() {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let registry = read_registry(path)?;
    sync_directory(path)?;
    Ok(Some(registry))
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(test)]
    faults::hit(faults::Point::DirectorySync, path)?;
    File::open(path)?.sync_all()?;
    Ok(())
}

fn sync_directory_file(_path: &Path, directory: &File) -> Result<()> {
    #[cfg(test)]
    faults::hit(faults::Point::DirectorySync, _path)?;
    directory.sync_all()?;
    Ok(())
}

/// Try to observe one job while never waiting for the writer lock. A cached
/// pending observation is reusable only for its exact path and job ID and only
/// while the pinned registry and directory identities still match.
pub(crate) fn try_wait_snapshot(
    path: &Path,
    id: u64,
    cached: Option<&WaitToken>,
) -> Result<Option<WaitSnapshot>> {
    private_dir(path)?;
    let lock = open_file(&path.join("registry.lock"), true)?;
    match lock.try_lock_exclusive() {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    if let Some(token) = cached
        && token.matches(path, id)
        && token.identity.unchanged_locked(path)?
    {
        return Ok(Some(WaitSnapshot::Unchanged));
    }

    let (registry, identity) = SnapshotIdentity::read_durable(path)?;
    let job = registry
        .jobs
        .iter()
        .find(|job| job.id == id)
        .context("unknown job ID")?;
    if job.phase.is_terminal() {
        return Ok(Some(WaitSnapshot::Complete(match &job.completion {
            Some(value) => value.clone(),
            None => registry.terminal_completion(job)?,
        })));
    }

    Ok(Some(WaitSnapshot::Pending {
        job: Box::new(job.clone()),
        token: WaitToken {
            job_id: id,
            identity,
        },
    }))
}

/// A validated registry snapshot held behind the cooperative writer lock.
/// Unlike `Store`, it does not retain a second serialized copy of the history.
pub(crate) struct LockedSnapshot {
    pub(crate) registry: Registry,
    _lock: File,
}

impl LockedSnapshot {
    /// Open a validated snapshot while waiting for the writer lock.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        private_dir(path)?;
        let lock = open_file(&path.join("registry.lock"), true)?;
        lock.lock_exclusive()?;
        Self::read_locked(path, lock)
    }

    /// Open a validated snapshot only if the writer lock is immediately free.
    pub(crate) fn try_open(path: &Path) -> Result<Option<Self>> {
        private_dir(path)?;
        let lock = open_file(&path.join("registry.lock"), true)?;
        match lock.try_lock_exclusive() {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        Ok(Some(Self::read_locked(path, lock)?))
    }

    fn read_locked(path: &Path, lock: File) -> Result<Self> {
        let registry = read_registry(path)?;
        // Do not expose a visible post-rename record until its directory entry
        // has crossed the same persistence barrier used by writable opens.
        sync_directory(path)?;
        Ok(Self {
            registry,
            _lock: lock,
        })
    }

    /// Move out the decoded snapshot and release the lock with the wrapper.
    pub(crate) fn into_registry(self) -> Registry {
        self.registry
    }
}

/// A separate process-lifetime lock serializes dispatchers without blocking clients.
pub fn runner_lock(path: &Path) -> Result<File> {
    private_dir(path)?;
    let f = open_file(&path.join("runner.lock"), true)?;
    f.try_lock_exclusive()
        .context("another dispatcher owns this state")?;
    Ok(f)
}

pub struct Store {
    pub path: PathBuf,
    pub registry: Registry,
    durable_prior: Mutex<bool>,
    initial_write: Mutex<bool>,
    _lock: File,
}

impl Store {
    /// Pin the current registry only when the locked snapshot has no queued or
    /// resource-holding jobs. Internal callers must use this immediately after
    /// a fresh durable open, before mutating the public in-memory registry.
    pub(crate) fn idle_token(&self) -> Result<Option<IdleToken>> {
        if !self
            .registry
            .jobs
            .iter()
            .all(|job| job.phase.is_terminal() && !job.reserves_resources())
        {
            return Ok(None);
        }

        Ok(Some(IdleToken {
            identity: SnapshotIdentity::pin(&self.path)?,
        }))
    }
}

impl IdleToken {
    /// Check the pinned snapshot under the cooperative writer lock without
    /// decoding the registry. A mismatch requires a normal durable read.
    pub fn unchanged(&self) -> Result<bool> {
        safe_path(&self.identity.path)?;
        let lock = open_file(&self.identity.path.join("registry.lock"), true)?;
        lock.lock_exclusive()?;
        self.identity.unchanged_locked(&self.identity.path)
    }
}

// Only the exact-release operation in this module can construct this privilege.
struct ReleaseTransition {
    prior: Job,
    receipt: ReservationRelease,
}

fn terminal_unchanged(previous: &Job, next: &Job) -> Result<()> {
    let mut before = previous.clone();
    let mut after = next.clone();
    before.reservation = None;
    after.reservation = None;
    if let (Some(old), Some(new)) = (&mut before.completion, &mut after.completion) {
        ensure!(
            new.acknowledged_by.starts_with(&old.acknowledged_by),
            "protected acknowledgements cannot be removed or reordered"
        );
        old.acknowledged_by.clear();
        new.acknowledged_by.clear();
    }
    ensure!(
        before == after,
        "protected terminal result or identity changed"
    );
    Ok(())
}

fn protected_transitions(
    prior: &Registry,
    next: &Registry,
    release: Option<&ReleaseTransition>,
    admission: Option<u64>,
    execution: Option<u64>,
) -> Result<()> {
    // Both registries were validated before this call, so IDs are strictly ordered.
    // Avoid rescanning the retained ledger for every historical job.
    let next_job = |id| {
        next.jobs
            .binary_search_by_key(&id, |job| job.id)
            .ok()
            .map(|index| &next.jobs[index])
    };
    if let Some(id) = execution {
        ensure!(
            release.is_none()
                && admission.is_none()
                && prior.namespace == next.namespace
                && prior.config == next.config
                && prior.next_id == next.next_id
                && prior.jobs.len() == next.jobs.len(),
            "execution transition changed unrelated state"
        );
        for job in &prior.jobs {
            if job.id != id {
                ensure!(
                    next_job(job.id) == Some(job),
                    "execution transition changed a peer"
                );
            }
        }
        let before = prior
            .jobs
            .iter()
            .find(|j| j.id == id)
            .context("execution target disappeared")?;
        let after = next_job(id).context("execution target disappeared")?;
        ensure!(
            before
                .reservation
                .as_ref()
                .is_some_and(|r| r.release.is_none()),
            "no pending execution reservation"
        );
        let edge = match before.phase {
            Phase::Starting => matches!(after.phase, Phase::Running | Phase::Cleaning),
            Phase::Running => after.phase == Phase::Cleaning,
            Phase::Cleaning => {
                after.phase.is_terminal() && before.cleanup_outcome == Some(after.phase)
            }
            _ => false,
        };
        ensure!(edge, "invalid protected execution transition");
    }
    if let Some(id) = admission {
        ensure!(
            release.is_none()
                && execution.is_none()
                && prior.namespace == next.namespace
                && prior.config == next.config,
            "admission namespace/configuration changed"
        );
        let before = prior
            .jobs
            .iter()
            .find(|j| j.id == id)
            .context("admission target disappeared")?;
        let after = next_job(id).context("admission target disappeared")?;
        ensure!(
            before.phase == Phase::Queued
                && before.reservation.is_none()
                && before.spec.retention.is_some()
                && after.phase == Phase::Starting
                && after
                    .reservation
                    .as_ref()
                    .is_some_and(|r| r.release.is_none()),
            "no initial retained admission transition"
        );
    }
    if let Some(allowed) = release {
        let mut expected = prior.clone();
        let job = expected
            .jobs
            .iter_mut()
            .find(|j| j.id == allowed.prior.id)
            .context("release target disappeared")?;
        ensure!(*job == allowed.prior, "release prior record changed");
        let reservation = job
            .reservation
            .as_mut()
            .context("release has no reservation")?;
        ensure!(
            reservation.release.is_none(),
            "release transition already committed"
        );
        reservation.release = Some(allowed.receipt.clone());
        ensure!(
            &expected == next,
            "release may change only the exact reservation receipt"
        );
    }
    if prior.jobs.iter().any(|j| j.spec.retention.is_some()) {
        // save normalizes legacy in-memory v1 to persisted v2 without changing
        // the caller's snapshot. Compare the version that would be persisted.
        let persisted_version = if next.jobs.iter().any(|j| j.launch_recovery.is_some()) {
            3
        } else {
            next.version.max(2)
        };
        ensure!(
            prior.namespace == next.namespace && persisted_version >= prior.version,
            "protected namespace/version changed"
        );
    }
    if prior
        .jobs
        .iter()
        .any(|j| j.reservation.as_ref().is_some_and(|r| r.release.is_none()))
    {
        ensure!(
            prior.config == next.config,
            "pending reservation prevents configuration changes"
        );
    }
    for before in &prior.jobs {
        let after = next_job(before.id);
        if before.spec.retention.is_none() {
            ensure!(
                after.is_none_or(|j| j.spec.retention.is_none() && j.reservation.is_none()),
                "cannot retrofit retention onto an existing job"
            );
            continue;
        }
        let after = after.context("protected job cannot be deleted")?;
        ensure!(
            before.spec == after.spec
                && before.request_id == after.request_id
                && before.cwd_dev == after.cwd_dev
                && before.cwd_ino == after.cwd_ino
                && before.unit == after.unit
                && before.log_ref == after.log_ref
                && before.submitted_at == after.submitted_at,
            "protected job bindings changed"
        );
        if before.phase.is_terminal() {
            terminal_unchanged(before, after)?;
        }
        if let Some(old) = &before.reservation {
            let new = after
                .reservation
                .as_ref()
                .context("protected reservation cannot be removed")?;
            ensure!(
                old.id == new.id
                    && before.started_at == after.started_at
                    && before.boot_id == after.boot_id
                    && before.cgroup == after.cgroup,
                "admitted reservation identity changed"
            );
            ensure!(
                !before.cancel_requested || after.cancel_requested,
                "protected cancellation cannot be revoked"
            );
            if before.launch_recovery.is_some() {
                ensure!(
                    before.launch_recovery == after.launch_recovery,
                    "protected launch revocation is immutable"
                );
            }
            if before.phase == Phase::Cleaning {
                ensure!(
                    before.cleanup_outcome == after.cleanup_outcome && before.exit == after.exit,
                    "protected cleanup intent/result changed"
                );
            }
            if old.release.is_some() {
                ensure!(old == new, "accepted release receipt is immutable");
            } else if new.release.is_some() {
                ensure!(
                    release.is_some_and(
                        |r| r.prior.id == before.id && Some(&r.receipt) == new.release.as_ref()
                    ),
                    "ordinary save cannot release a reservation"
                );
            }
            ensure!(
                after.phase == before.phase || execution == Some(before.id),
                "ordinary save cannot change an admitted execution phase"
            );
        } else if after.reservation.is_some() {
            ensure!(
                admission == Some(before.id)
                    && before.phase == Phase::Queued
                    && after.phase == Phase::Starting,
                "ordinary save cannot create an admitted reservation"
            );
        }
    }
    for job in next
        .jobs
        .iter()
        .filter(|j| !prior.jobs.iter().any(|old| old.id == j.id))
    {
        ensure!(
            job.spec.retention.is_none()
                || (job.phase == Phase::Queued && job.reservation.is_none()),
            "new retained job must first be queued"
        );
    }
    Ok(())
}

/// Release only after the qualified caller independently accepts the evidence.
/// This validates consistency, not the caller's approval or physical evidence.
pub fn release_reservation_exact(
    path: &Path,
    request: &ReleaseRequest,
) -> Result<ReservationRelease> {
    request.validate()?;
    // Exact terminal release is serialized with admission and reconciliation by
    // the registry writer lock. The foreground runner can retain its custody.
    let mut store = Store::try_open(path.to_path_buf())?
        .context("registry writer busy; release not attempted")?;
    let index = store
        .registry
        .jobs
        .iter()
        .position(|j| j.id == request.job_id)
        .context("unknown release target")?;
    let prior = store.registry.jobs[index].clone();
    request.matches_job(&store.registry, &prior, false)?;
    if let Some(receipt) = prior.reservation.as_ref().and_then(|r| r.release.as_ref()) {
        ensure!(
            &receipt.request == request,
            "reservation was released with different acceptance bindings"
        );
        // try_open completed the directory persistence barrier before this reply.
        return Ok(receipt.clone());
    }
    request.matches_job(&store.registry, &prior, true)?;
    let receipt = ReservationRelease {
        request: request.clone(),
        released_at: now()?,
    };
    ensure!(
        receipt.released_at >= request.expected_completion.finished_at,
        "clock precedes completion; release not attempted"
    );
    store.registry.jobs[index]
        .reservation
        .as_mut()
        .context("no admitted reservation")?
        .release = Some(receipt.clone());
    store.save_inner(Some(&ReleaseTransition {
        prior,
        receipt: receipt.clone(),
    }))?;
    Ok(receipt)
}

impl Store {
    pub fn init(path: PathBuf, registry: Registry) -> Result<Self> {
        private_dir(&path)?;
        let lock = open_file(&path.join("registry.lock"), true)?;
        lock.lock_exclusive()?;
        ensure!(
            !path.join("registry.json").try_exists()?,
            "state already initialized"
        );
        registry.validate()?;
        let store = Self {
            path,
            registry,
            durable_prior: Mutex::new(false),
            initial_write: Mutex::new(true),
            _lock: lock,
        };
        store.save()?;
        Ok(store)
    }

    pub fn open(path: PathBuf) -> Result<Self> {
        private_dir(&path)?;
        let lock = open_file(&path.join("registry.lock"), true)?;
        lock.lock_exclusive()?;
        let registry = read_registry(&path)?;
        // A previous writer may have exited after rename but before syncing the
        // directory. Do not expose that visible record until recovery succeeds.
        sync_directory(&path)?;
        Ok(Self {
            path,
            registry,
            durable_prior: Mutex::new(true),
            initial_write: Mutex::new(false),
            _lock: lock,
        })
    }

    /// Bounded callers refuse writer contention instead of blocking or reentering.
    pub(crate) fn try_open(path: PathBuf) -> Result<Option<Self>> {
        private_dir(&path)?;
        let lock = open_file(&path.join("registry.lock"), true)?;
        match lock.try_lock_exclusive() {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let registry = read_registry(&path)?;
        sync_directory(&path)?;
        Ok(Some(Self {
            path,
            registry,
            durable_prior: Mutex::new(true),
            initial_write: Mutex::new(false),
            _lock: lock,
        }))
    }

    pub fn save(&self) -> Result<()> {
        self.save_inner(None)
    }

    // Only engine admission paths in this crate use this after their scheduler
    // checks under the same Store lock. No public save flag can select it.
    pub(crate) fn save_admitted(&self, id: u64) -> Result<()> {
        self.save_transition(None, Some(id), None)
    }

    // Engine/recovery call this only after their owned lifecycle checks. Public
    // save cannot manufacture cleanup or a terminal result for a held job.
    pub(crate) fn save_execution_state(&self, id: u64) -> Result<()> {
        self.save_transition(None, None, Some(id))
    }

    fn save_inner(&self, release: Option<&ReleaseTransition>) -> Result<()> {
        self.save_transition(release, None, None)
    }

    fn save_transition(
        &self,
        release: Option<&ReleaseTransition>,
        admission: Option<u64>,
        execution: Option<u64>,
    ) -> Result<()> {
        self.registry.validate()?;
        let initial = {
            let mut permitted = self
                .initial_write
                .lock()
                .map_err(|_| anyhow::anyhow!("initial-write lock poisoned"))?;
            std::mem::replace(&mut *permitted, false)
        };
        // Only the persisted format version differs from the in-memory state.
        // Borrow the history rather than cloning every job for each save.
        #[derive(serde::Serialize)]
        struct Snapshot<'a> {
            version: u32,
            namespace: &'a str,
            next_id: u64,
            config: &'a crate::model::Config,
            jobs: &'a [Job],
        }
        // Keep this exhaustive so a future registry field cannot be omitted.
        let Registry {
            version,
            namespace,
            next_id,
            config,
            jobs,
        } = &self.registry;
        let version = if jobs.iter().any(|j| j.launch_recovery.is_some()) {
            3
        } else {
            (*version).max(2)
        };
        let (mut durable_prior, lock_error) = match self.durable_prior.lock() {
            Ok(guard) => (guard, None),
            Err(poisoned) => (
                poisoned.into_inner(),
                Some(anyhow::anyhow!("persisted snapshot lock poisoned")),
            ),
        };
        // Compare the validated prior directly. A failed transition or
        // persistence check invalidates the no-op path until a successful save.
        let prior_was_durable = std::mem::replace(&mut *durable_prior, false);
        let unchanged = match read_registry(&self.path) {
            Ok(prior) => {
                protected_transitions(&prior, &self.registry, release, admission, execution)?;
                prior_was_durable
                    && prior.version == version
                    && &prior.namespace == namespace
                    && prior.next_id == *next_id
                    && &prior.config == config
                    && &prior.jobs == jobs
            }
            Err(error)
                if initial
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                ensure!(
                    release.is_none()
                        && admission.is_none()
                        && execution.is_none()
                        && self.registry.jobs.iter().all(|j| j.spec.retention.is_none()
                            || (j.phase == Phase::Queued && j.reservation.is_none())),
                    "initial state cannot invent admitted retention"
                );
                false
            }
            Err(error) => return Err(error).context("cannot validate current durable prior state"),
        };
        // Keep prior-state and transition validation errors ahead of lock errors.
        if let Some(error) = lock_error {
            return Err(error);
        }
        if unchanged {
            *durable_prior = true;
            return Ok(());
        }
        let snapshot = Snapshot {
            version,
            namespace,
            next_id: *next_id,
            config,
            jobs,
        };
        let mut encoded = serde_json::to_vec_pretty(&snapshot)?;
        encoded.push(b'\n');
        let staging = self.path.join(format!(".next-{}", token()?));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&staging)?;
        f.write_all(&encoded)?;
        f.sync_all()?;
        fs::rename(&staging, self.path.join("registry.json"))?;
        #[cfg(test)]
        faults::hit(faults::Point::AfterRename, &self.path)?;
        sync_directory(&self.path)?;
        *durable_prior = true;
        Ok(())
    }

    pub fn submit(&mut self, spec: JobSpec) -> Result<u64> {
        self.submit_once(spec, None)
    }

    pub fn submit_once(&mut self, spec: JobSpec, request_id: Option<String>) -> Result<u64> {
        // A prior failed save can leave an uncommitted record in this object's
        // cache. Resolve request keys against the durable snapshot while our
        // existing registry lock still excludes other writers.
        self.registry = read_registry(&self.path)?;
        if let Some(key) = &request_id {
            validate_consumer_key(key)?;
            if let Some(job) = self
                .registry
                .jobs
                .iter()
                .find(|job| job.request_id.as_ref() == Some(key))
            {
                ensure!(
                    job.spec == spec,
                    "request ID already belongs to a different spec"
                );
                // Reloading a post-rename record is not itself proof of durable
                // acceptance, including retries on this same Store instance.
                sync_directory(&self.path)?;
                return Ok(job.id);
            }
        }
        spec.validate(&self.registry.config)?;
        safe_path(&spec.cwd)?;
        ensure!(
            spec.cwd.canonicalize()? == spec.cwd,
            "cwd must be canonical"
        );
        let cwd = fs::metadata(&spec.cwd)?;
        ensure!(cwd.is_dir(), "cwd is not a directory");
        let executable = fs::metadata(&spec.argv[0])?;
        ensure!(
            executable.is_file() && executable.mode() & 0o111 != 0,
            "executable must be an executable file"
        );
        ensure!(
            cwd.dev() == fs::metadata(&self.registry.config.disk_path)?.dev(),
            "cwd must be on the configured disk filesystem"
        );
        let id = self.registry.next_id;
        self.registry.next_id = id.checked_add(1).context("job ID exhausted")?;
        let unit = self.registry.unit(id);
        let log_ref = format!("journal:user-unit:{unit}");
        self.registry.jobs.push(Job {
            id,
            request_id,
            spec,
            cwd_dev: cwd.dev(),
            cwd_ino: cwd.ino(),
            phase: Phase::Queued,
            submitted_at: now()?,
            started_at: None,
            finished_at: None,
            bypasses: 0,
            cancel_requested: false,
            boot_id: None,
            unit,
            cgroup: None,
            cleanup_outcome: None,
            exit: None,
            last_error: None,
            blocked_reason: None,
            log_ref,
            completion: None,
            launch_recovery: None,
            reservation: None,
        });
        self.save()?;
        Ok(id)
    }

    pub fn cancel(&mut self, id: u64) -> Result<()> {
        let namespace = self.registry.namespace.clone();
        let job = self
            .registry
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .context("unknown job ID")?;
        if job.phase == Phase::Queued {
            job.complete(Phase::Cancelled, now()?, &namespace);
        } else if job.phase.holds_resources() {
            job.cancel_requested = true;
        }
        self.save()
    }

    pub fn acknowledge(
        &mut self,
        id: u64,
        completion_id: &str,
        consumer: &str,
    ) -> Result<Completion> {
        validate_consumer_key(consumer)?;
        // Never acknowledge a completion retained in cache by a failed save.
        // Recover the visible record's barrier before creating any new ack.
        self.registry = read_registry(&self.path)?;
        sync_directory(&self.path)?;
        let index = self
            .registry
            .jobs
            .iter()
            .position(|job| job.id == id)
            .context("unknown job ID")?;
        let expected = self
            .registry
            .terminal_completion(&self.registry.jobs[index])?;
        ensure!(expected.id == completion_id, "completion ID mismatch");
        let completion = self.registry.jobs[index].completion.get_or_insert(expected);
        if !completion.acknowledged_by.iter().any(|key| key == consumer) {
            ensure!(
                completion.acknowledged_by.len() < 128,
                "too many acknowledgement consumers"
            );
            completion.acknowledged_by.push(consumer.to_owned());
        }
        let result = completion.clone();
        self.save()?;
        Ok(result)
    }
}

#[cfg(test)]
mod faults {
    use super::*;
    use std::cell::RefCell;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Point {
        AfterOpen,
        ReadRegistry,
        AfterRename,
        DirectorySync,
    }
    type Hook = Box<dyn FnMut(Point, &Path) -> Result<()>>;
    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }
    pub(super) struct Guard;
    pub(super) fn install(hook: impl FnMut(Point, &Path) -> Result<()> + 'static) -> Guard {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    pub(super) fn hit(point: Point, path: &Path) -> Result<()> {
        HOOK.with(|slot| match slot.borrow_mut().as_mut() {
            Some(hook) => hook(point, path),
            None => Ok(()),
        })
    }
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    use crate::{
        model::{Config, Resources},
        wait::{self, WaitReport},
    };
    use std::{
        collections::BTreeMap,
        io::{self, Cursor, Read},
        os::unix::fs::PermissionsExt,
        sync::mpsc,
        thread,
        time::Duration,
    };

    struct CountingReader<R> {
        inner: R,
        reads: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.inner.read(buffer)
        }
    }

    fn setup() -> (tempfile::TempDir, PathBuf, JobSpec) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state");
        let limits = Resources {
            cpu_millis: 1000,
            memory_bytes: 16 << 20,
            tasks: 8,
            disk_bytes: 1 << 20,
        };
        let registry = Registry {
            version: 2,
            namespace: "fedcba9876543210fedcba9876543210".into(),
            next_id: 1,
            config: Config {
                budget: limits.clone(),
                interactive_memory_reserve_bytes: 64 << 20,
                disk_free_floor_bytes: 64 << 20,
                disk_path: temp.path().into(),
                max_parallel: 1,
                bypass_limit: 1,
                poll_seconds: 1,
                stop_grace_seconds: 1,
                execution_enabled: false,
            },
            jobs: Vec::new(),
        };
        drop(Store::init(path.clone(), registry).unwrap());
        let spec = JobSpec {
            label: "durability regression".into(),
            authorization_ref: "authorized unit fixture".into(),
            argv: vec!["/usr/bin/true".into()],
            cwd: temp.path().into(),
            env: BTreeMap::new(),
            estimate: limits.clone(),
            limits,
            host_limits: None,
            timeout_seconds: 10,
            deadline_unix: None,
            cleanup_seconds: 0,
            exclusive_keys: Vec::new(),
            retention: None,
        };
        (temp, path, spec)
    }

    fn fail_directory_sync() -> faults::Guard {
        faults::install(|point, _| {
            if point == faults::Point::DirectorySync {
                anyhow::bail!("injected directory sync failure");
            }
            Ok(())
        })
    }

    fn wait_token(path: &Path, id: u64) -> WaitToken {
        match try_wait_snapshot(path, id, None)
            .unwrap()
            .expect("writer lock should be free")
        {
            WaitSnapshot::Pending { token, .. } => token,
            _ => panic!("fixture job should be pending"),
        }
    }

    fn add_queued_job(path: &Path, spec: JobSpec) -> u64 {
        let mut store = Store::open(path.to_path_buf()).unwrap();
        let id = store.submit(spec).unwrap();
        drop(store);
        id
    }

    #[test]
    fn unchanged_running_wait_snapshot_skips_registry_read_and_directory_sync() {
        let (_temp, path, spec) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        let id = store.submit(spec).unwrap();
        let job = store
            .registry
            .jobs
            .iter_mut()
            .find(|job| job.id == id)
            .unwrap();
        job.phase = Phase::Running;
        job.started_at = Some(now().unwrap());
        job.boot_id = Some("wait-fixture-boot".into());
        job.cgroup = Some("/wait-fixture/job-1".into());
        store.save().unwrap();
        drop(store);

        let token = wait_token(&path, id);
        let read = std::rc::Rc::new(std::cell::Cell::new(false));
        let synced = std::rc::Rc::new(std::cell::Cell::new(false));
        let read_flag = read.clone();
        let sync_flag = synced.clone();
        let expected_path = path.clone();
        let fault = faults::install(move |point, name| {
            if name == expected_path.as_path() {
                match point {
                    faults::Point::ReadRegistry => {
                        read_flag.set(true);
                        anyhow::bail!("unchanged wait snapshot was reread");
                    }
                    faults::Point::DirectorySync => {
                        sync_flag.set(true);
                        anyhow::bail!("unchanged wait snapshot was directory-synced");
                    }
                    _ => {}
                }
            }
            Ok(())
        });
        let snapshot = try_wait_snapshot(&path, id, Some(&token)).unwrap();
        drop(fault);

        assert!(matches!(snapshot, Some(WaitSnapshot::Unchanged)));
        assert!(!read.get());
        assert!(!synced.get());
    }

    #[test]
    fn changed_pending_wait_snapshot_is_reread_and_directory_synced() {
        let (_temp, path, spec) = setup();
        let id = add_queued_job(&path, spec);
        let token = wait_token(&path, id);
        let mut store = Store::open(path.clone()).unwrap();
        store.registry.config.max_parallel += 1;
        store.save().unwrap();
        drop(store);

        let read = std::rc::Rc::new(std::cell::Cell::new(false));
        let synced = std::rc::Rc::new(std::cell::Cell::new(false));
        let read_flag = read.clone();
        let sync_flag = synced.clone();
        let expected_path = path.clone();
        let fault = faults::install(move |point, name| {
            if name == expected_path.as_path() {
                if point == faults::Point::ReadRegistry {
                    read_flag.set(true);
                }
                if point == faults::Point::DirectorySync {
                    sync_flag.set(true);
                }
            }
            Ok(())
        });
        let snapshot = try_wait_snapshot(&path, id, Some(&token)).unwrap();
        drop(fault);

        assert!(matches!(snapshot, Some(WaitSnapshot::Pending { .. })));
        assert!(read.get());
        assert!(synced.get());
    }

    #[test]
    fn changed_terminal_wait_snapshot_recovers_visible_post_rename_sync_failure() {
        let (_temp, path, spec) = setup();
        let id = add_queued_job(&path, spec);
        let token = wait_token(&path, id);

        let renamed = std::rc::Rc::new(std::cell::Cell::new(false));
        let synced_after_rename = std::rc::Rc::new(std::cell::Cell::new(false));
        let renamed_flag = renamed.clone();
        let sync_flag = synced_after_rename.clone();
        let expected_path = path.clone();
        let fault = faults::install(move |point, name| {
            if name == expected_path.as_path() {
                if point == faults::Point::AfterRename {
                    renamed_flag.set(true);
                }
                if point == faults::Point::DirectorySync && renamed_flag.get() {
                    sync_flag.set(true);
                    anyhow::bail!("injected post-rename directory sync failure");
                }
            }
            Ok(())
        });
        let mut store = Store::open(path.clone()).unwrap();
        assert!(store.cancel(id).is_err());
        drop(store);
        assert!(
            renamed.get(),
            "terminal registry should be visible after rename"
        );
        assert!(synced_after_rename.get());
        assert!(try_wait_snapshot(&path, id, Some(&token)).is_err());
        drop(fault);

        let recovered = try_wait_snapshot(&path, id, Some(&token)).unwrap();
        assert!(matches!(recovered, Some(WaitSnapshot::Complete(_))));
    }

    #[test]
    fn cached_wait_snapshot_does_not_block_behind_writer_lock() {
        let (_temp, path, spec) = setup();
        let id = add_queued_job(&path, spec);
        let token = wait_token(&path, id);
        let writer = Store::open(path.clone()).unwrap();

        let snapshot = try_wait_snapshot(&path, id, Some(&token)).unwrap();
        assert!(snapshot.is_none());

        drop(writer);
    }

    #[test]
    fn wait_cache_is_bound_to_path_and_job_id_and_rejects_replaced_or_corrupt_files() {
        let (temp, path, spec) = setup();
        let id = add_queued_job(&path, spec);
        let token = wait_token(&path, id);

        let wrong_id_error = match try_wait_snapshot(&path, id + 1, Some(&token)) {
            Err(error) => error,
            Ok(_) => panic!("a token for another job must not be reused"),
        };
        assert!(wrong_id_error.to_string().contains("unknown job ID"));

        let other_path = temp.path().join("other-state");
        let other_registry = read_registry(&path).unwrap();
        drop(Store::init(other_path.clone(), other_registry).unwrap());
        let other = try_wait_snapshot(&other_path, id, Some(&token)).unwrap();
        assert!(matches!(other, Some(WaitSnapshot::Pending { .. })));

        fs::write(path.join("registry.json"), b"{").unwrap();
        let corrupt_error = match try_wait_snapshot(&path, id, Some(&token)) {
            Err(error) => error,
            Ok(_) => panic!("a corrupt replacement must not reuse the cached job"),
        };
        assert!(format!("{corrupt_error:#}").contains("invalid registry"));

        let (_replacement_temp, replacement_path, replacement_spec) = setup();
        let replacement_id = add_queued_job(&replacement_path, replacement_spec);
        let replacement_token = wait_token(&replacement_path, replacement_id);
        let registry_file = replacement_path.join("registry.json");
        let bytes = fs::read(&registry_file).unwrap();
        let replacement = replacement_path.join("replacement.json");
        fs::write(&replacement, bytes).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(replacement, &registry_file).unwrap();
        let replaced =
            try_wait_snapshot(&replacement_path, replacement_id, Some(&replacement_token)).unwrap();
        assert!(matches!(replaced, Some(WaitSnapshot::Pending { .. })));
    }

    #[test]
    fn locked_snapshot_holds_writer_lock_until_drop() {
        let (_temp, path, _) = setup();
        let snapshot = LockedSnapshot::try_open(&path).unwrap().unwrap();
        assert!(Store::try_open(path.clone()).unwrap().is_none());

        drop(snapshot);
        assert!(Store::try_open(path).unwrap().is_some());
    }

    #[test]
    fn locked_snapshot_try_open_refuses_writer_contention() {
        let (_temp, path, _) = setup();
        let writer = Store::open(path.clone()).unwrap();
        assert!(LockedSnapshot::try_open(&path).unwrap().is_none());

        drop(writer);
        assert!(LockedSnapshot::try_open(&path).unwrap().is_some());
    }

    #[test]
    fn locked_snapshot_directory_sync_failure_refuses_snapshot() {
        let (_temp, path, _) = setup();
        let fault = fail_directory_sync();
        assert!(LockedSnapshot::open(&path).is_err());
        drop(fault);

        assert!(Store::try_open(path).unwrap().is_some());
    }

    #[test]
    fn unchanged_idle_token_skips_registry_read_and_directory_sync() {
        let (_temp, path, _) = setup();
        let store = Store::open(path.clone()).unwrap();
        let token = store.idle_token().unwrap().unwrap();
        drop(store);

        let reads = std::rc::Rc::new(std::cell::Cell::new(false));
        let read_was_attempted = reads.clone();
        let fault = faults::install(move |point, _| {
            if point == faults::Point::ReadRegistry {
                read_was_attempted.set(true);
                anyhow::bail!("unexpected registry read");
            }
            Ok(())
        });
        assert!(token.unchanged().unwrap());
        assert!(Store::open(path.clone()).is_err());
        drop(fault);
        assert!(reads.get(), "full open should exercise the read hook");

        let fault = fail_directory_sync();
        assert!(token.unchanged().unwrap());
        assert!(Store::open(path).is_err());
        drop(fault);
    }

    #[test]
    fn changed_idle_token_requires_directory_sync_after_failed_rename_barrier() {
        let (_temp, path, _) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        let token = store.idle_token().unwrap().unwrap();
        store.registry.config.max_parallel += 1;

        let fault = fail_directory_sync();
        assert!(store.save().is_err());
        drop(store);
        assert!(!token.unchanged().unwrap());
        assert!(Store::open(path.clone()).is_err());
        drop(fault);
        assert!(Store::open(path).is_ok());
    }

    // Logical fixture only: no manager, worker or payload is started.
    fn retained_terminal() -> (tempfile::TempDir, PathBuf, ReleaseRequest) {
        let (temp, path, mut spec) = setup();
        spec.retention = Some(crate::model::RetentionPolicy {
            acceptor: "reviewer".into(),
        });
        let mut store = Store::open(path.clone()).unwrap();
        let id = store
            .submit_once(spec, Some("retained-fixture".into()))
            .unwrap();
        let namespace = store.registry.namespace.clone();
        let job = &mut store.registry.jobs[0];
        job.phase = Phase::Starting;
        job.started_at = Some(1);
        job.boot_id = Some("fixture-boot".into());
        job.cgroup = Some("/fixture/retained".into());
        job.reserve_on_start(&namespace).unwrap();
        store.save_admitted(id).unwrap();
        store.registry.jobs[0].phase = Phase::Cleaning;
        store.registry.jobs[0].cleanup_outcome = Some(Phase::Succeeded);
        store.save_execution_state(id).unwrap();
        store.registry.jobs[0].complete(Phase::Succeeded, 2, &namespace);
        store.save_execution_state(id).unwrap();
        let job = &store.registry.jobs[0];
        let request = ReleaseRequest {
            job_id: id,
            expected_namespace: namespace,
            expected_request_id: "retained-fixture".into(),
            expected_spec: job.spec.clone(),
            expected_config: store.registry.config.clone(),
            expected_hold_id: job.reservation.as_ref().unwrap().id.clone(),
            expected_completion: store.registry.terminal_completion(job).unwrap(),
            expected_boot_id: job.boot_id.clone().unwrap(),
            expected_unit: job.unit.clone(),
            expected_cgroup: job.cgroup.clone().unwrap(),
            evidence_id: "fixture-acceptance".into(),
            evidence_sha256: "a".repeat(64),
            accepted_by: "reviewer".into(),
        };
        drop(store);
        (temp, path, request)
    }

    #[test]
    fn release_error_after_rename_is_unknown_not_guaranteed_pending() {
        let (_temp, path, request) = retained_terminal();
        let fault = faults::install(|point, _| {
            if point == faults::Point::AfterRename {
                anyhow::bail!("lost release response after rename");
            }
            Ok(())
        });
        assert!(release_reservation_exact(&path, &request).is_err());
        let visible = read_registry(&path).unwrap();
        assert!(
            visible.jobs[0]
                .reservation
                .as_ref()
                .unwrap()
                .release
                .is_some()
        );
        drop(fault);
        let receipt = release_reservation_exact(&path, &request).unwrap();
        assert_eq!(receipt.request, request);
        assert!(!read_registry(&path).unwrap().jobs[0].reserves_resources());
    }

    #[test]
    fn release_idempotent_reply_requires_recovered_directory_barrier() {
        let (_temp, path, request) = retained_terminal();
        let mut renamed = false;
        let fault = faults::install(move |point, _| {
            if point == faults::Point::AfterRename {
                renamed = true;
            }
            if renamed && point == faults::Point::DirectorySync {
                anyhow::bail!("release persistence barrier unavailable");
            }
            Ok(())
        });
        assert!(release_reservation_exact(&path, &request).is_err());
        assert!(
            release_reservation_exact(&path, &request).is_err(),
            "visible receipt is not yet a durable acknowledgement"
        );
        drop(fault);
        let first = release_reservation_exact(&path, &request).unwrap();
        assert_eq!(release_reservation_exact(&path, &request).unwrap(), first);
    }

    #[test]
    fn failed_release_cache_cannot_restore_pending_over_visible_release() {
        let (_temp, path, request) = retained_terminal();
        let mut store = Store::open(path.clone()).unwrap();
        let prior = store.registry.jobs[0].clone();
        let receipt = ReservationRelease {
            request: request.clone(),
            released_at: now().unwrap(),
        };
        store.registry.jobs[0].reservation.as_mut().unwrap().release = Some(receipt.clone());
        let fault = faults::install(|point, _| {
            if point == faults::Point::AfterRename {
                anyhow::bail!("uncertain committed release");
            }
            Ok(())
        });
        assert!(
            store
                .save_inner(Some(&ReleaseTransition {
                    prior: prior.clone(),
                    receipt
                }))
                .is_err()
        );
        drop(fault);
        store.registry.jobs[0] = prior;
        assert!(
            store.save().is_err(),
            "stale pending cache must not erase a released receipt"
        );
        drop(store);
        assert_eq!(
            release_reservation_exact(&path, &request).unwrap().request,
            request
        );
    }

    #[test]
    fn registry_decode_batches_reads_for_large_valid_input() {
        let (_temp, path, base_spec) = setup();
        let mut registry = read_registry(&path).unwrap();
        for id in 1..=150 {
            let mut spec = base_spec.clone();
            spec.label = "x".repeat(180);
            let unit = registry.unit(id);
            registry.jobs.push(Job {
                id,
                request_id: None,
                spec,
                cwd_dev: 0,
                cwd_ino: 0,
                phase: Phase::Queued,
                submitted_at: id,
                started_at: None,
                finished_at: None,
                bypasses: 0,
                cancel_requested: false,
                boot_id: None,
                unit: unit.clone(),
                cgroup: None,
                cleanup_outcome: None,
                exit: None,
                last_error: None,
                blocked_reason: None,
                log_ref: format!("journal:user-unit:{unit}"),
                completion: None,
                launch_recovery: None,
                reservation: None,
            });
        }
        registry.next_id = 151;
        registry.validate().unwrap();

        let encoded = serde_json::to_vec(&registry).unwrap();
        assert!((128 * 1024..=192 * 1024).contains(&encoded.len()));
        let mut reader = CountingReader {
            inner: Cursor::new(encoded.as_slice()),
            reads: 0,
        };
        let decoded = decode_registry(&mut reader).unwrap();

        assert_eq!(serde_json::to_vec(&decoded).unwrap(), encoded);
        assert!(
            reader.reads < encoded.len() / 1024,
            "{} underlying reads for {} bytes",
            reader.reads,
            encoded.len()
        );
    }

    #[test]
    fn invalid_registry_json_keeps_refusal_context() {
        let error = decode_registry(Cursor::new(&b"{"[..])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("invalid registry; refusing to replace state")
        );
    }

    #[test]
    fn poisoned_cache_does_not_mask_durable_prior_validation_failure() {
        let (_temp, path, _) = setup();
        let store = std::sync::Arc::new(Store::open(path).unwrap());
        let other = store.clone();
        assert!(
            std::thread::spawn(move || {
                let _guard = other.durable_prior.lock().unwrap();
                panic!("injected cache poison");
            })
            .join()
            .is_err()
        );
        let fault = faults::install(|point, _| {
            if point == faults::Point::ReadRegistry {
                anyhow::bail!("injected prior validation failure");
            }
            Ok(())
        });
        let error = format!("{:#}", store.save().unwrap_err());
        assert!(error.contains("injected prior validation failure"));
        assert!(!error.contains("persisted snapshot lock poisoned"));
        drop(fault);
        assert!(
            store
                .save()
                .unwrap_err()
                .to_string()
                .contains("persisted snapshot lock poisoned")
        );
    }

    #[test]
    fn failed_save_cannot_skip_retry_when_memory_reverts_to_old_snapshot() {
        let (_temp, path, _) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        let original = store.registry.config.max_parallel;
        store.registry.config.max_parallel = original + 1;
        let fault = faults::install(|point, _| {
            if point == faults::Point::AfterRename {
                anyhow::bail!("injected failure after rename");
            }
            Ok(())
        });
        assert!(store.save().is_err());
        assert_eq!(
            read_registry(&path).unwrap().config.max_parallel,
            original + 1
        );
        drop(fault);
        store.registry.config.max_parallel = original;
        store.save().unwrap();
        assert_eq!(read_registry(&path).unwrap().config.max_parallel, original);
    }

    #[test]
    fn identical_retry_after_failed_directory_sync_still_requires_persistence() {
        let (_temp, path, _) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        store.registry.config.max_parallel += 1;
        let fault = fail_directory_sync();
        assert!(store.save().is_err());
        assert!(store.save().is_err());
        drop(fault);
        store.save().unwrap();
        assert_eq!(
            read_registry(&path).unwrap().config.max_parallel,
            store.registry.config.max_parallel
        );
    }

    #[test]
    fn wait_pins_snapshot_while_replacement_is_attempted_between_open_and_metadata() {
        let (_temp, path, spec) = setup();
        Store::open(path.clone()).unwrap().submit(spec).unwrap();
        let (opened, saw_open) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let reader_path = path.clone();
        let reader = thread::spawn(move || {
            let _hook = faults::install(move |point, name| {
                if point == faults::Point::AfterOpen
                    && name.file_name() == Some(std::ffi::OsStr::new("registry.json"))
                {
                    opened.send(()).unwrap();
                    resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                Ok(())
            });
            wait::wait(
                &reader_path,
                1,
                Duration::ZERO,
                Duration::from_millis(1),
                || false,
            )
        });
        saw_open.recv_timeout(Duration::from_secs(5)).unwrap();
        let (renamed, saw_rename) = mpsc::channel();
        let writer_path = path.clone();
        let writer = thread::spawn(move || {
            let _hook = faults::install(move |point, _| {
                if point == faults::Point::AfterRename {
                    renamed.send(()).unwrap();
                }
                Ok(())
            });
            Store::open(writer_path).unwrap().cancel(1).unwrap();
        });
        let replaced_while_pinned = saw_rename.recv_timeout(Duration::from_secs(1)).is_ok();
        resume.send(()).unwrap();
        let snapshot = reader.join().unwrap();
        writer.join().unwrap();
        assert!(
            snapshot.is_ok(),
            "healthy atomic replacement must not fail metadata validation: {snapshot:?}"
        );
        assert!(
            !replaced_while_pinned,
            "writer replaced an inode while snapshot acquisition was still validating it"
        );
    }

    #[test]
    fn completion_waits_for_writer_directory_sync_barrier() {
        let (_temp, path, spec) = setup();
        Store::open(path.clone()).unwrap().submit(spec).unwrap();
        let (renamed, saw_rename) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let writer_path = path.clone();
        let writer = thread::spawn(move || {
            let _hook = faults::install(move |point, _| {
                if point == faults::Point::AfterRename {
                    renamed.send(()).unwrap();
                    resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                Ok(())
            });
            Store::open(writer_path).unwrap().cancel(1).unwrap();
        });
        saw_rename.recv_timeout(Duration::from_secs(5)).unwrap();
        let (delivered, result) = mpsc::channel();
        let reader = thread::spawn(move || {
            delivered
                .send(wait::wait(
                    &path,
                    1,
                    Duration::from_secs(2),
                    Duration::from_millis(1),
                    || false,
                ))
                .unwrap();
        });
        let premature = result.recv_timeout(Duration::from_millis(200)).ok();
        let delivered_early = premature.is_some();
        resume.send(()).unwrap();
        writer.join().unwrap();
        let completed =
            premature.unwrap_or_else(|| result.recv_timeout(Duration::from_secs(5)).unwrap());
        reader.join().unwrap();
        assert!(matches!(completed.unwrap(), WaitReport::Completed { .. }));
        assert!(
            !delivered_early,
            "completion escaped between rename and directory sync"
        );
    }

    #[test]
    fn failed_directory_sync_blocks_completion_until_a_reader_reestablishes_it() {
        let (_temp, path, spec) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        store.submit(spec).unwrap();
        let fault = fail_directory_sync();
        assert!(store.cancel(1).is_err());
        drop(store); // Visible terminal rename, but no successful persistence barrier.
        let result = wait::wait(&path, 1, Duration::ZERO, Duration::from_millis(1), || false);
        drop(fault);
        assert!(
            result.is_err(),
            "wait must propagate a failed recovery persistence barrier"
        );
        assert!(matches!(
            wait::wait(&path, 1, Duration::ZERO, Duration::from_millis(1), || false).unwrap(),
            WaitReport::Completed { .. }
        ));
    }

    #[test]
    fn same_store_ack_requires_recovery_barrier_before_mutating_completion() {
        let (_temp, path, spec) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        store.submit(spec).unwrap();
        let fault = fail_directory_sync();
        assert!(store.cancel(1).is_err());
        let token = store.registry.jobs[0]
            .completion
            .as_ref()
            .unwrap()
            .id
            .clone();
        let result = store.acknowledge(1, &token, "consumer");
        let visible = read_registry(&path).unwrap();
        drop(fault);
        assert!(result.is_err());
        assert!(
            visible.jobs[0]
                .completion
                .as_ref()
                .unwrap()
                .acknowledged_by
                .is_empty(),
            "ack mutated a completion before its prior persistence barrier was established"
        );
        assert_eq!(
            store
                .acknowledge(1, &token, "consumer")
                .unwrap()
                .acknowledged_by,
            vec!["consumer"]
        );
    }

    #[test]
    fn same_store_duplicate_submit_requires_post_rename_recovery_barrier() {
        let (_temp, path, spec) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        let fault = fail_directory_sync();
        assert!(
            store
                .submit_once(spec.clone(), Some("recover-id".into()))
                .is_err()
        );
        let retry = store.submit_once(spec.clone(), Some("recover-id".into()));
        drop(fault);
        assert!(
            retry.is_err(),
            "recovered ID escaped without a directory sync barrier"
        );
        assert_eq!(
            store.submit_once(spec, Some("recover-id".into())).unwrap(),
            1
        );
        assert_eq!(store.registry.jobs.len(), 1);
    }

    #[test]
    fn reopened_store_duplicate_submit_requires_post_rename_recovery_barrier() {
        let (_temp, path, spec) = setup();
        let mut store = Store::open(path.clone()).unwrap();
        let fault = fail_directory_sync();
        assert!(
            store
                .submit_once(spec.clone(), Some("recover-id".into()))
                .is_err()
        );
        drop(store);
        let retry = Store::open(path.clone())
            .and_then(|mut reopened| reopened.submit_once(spec.clone(), Some("recover-id".into())));
        drop(fault);
        assert!(
            retry.is_err(),
            "reopened store reported a recovered ID without a persistence barrier"
        );
        let mut reopened = Store::open(path).unwrap();
        assert_eq!(
            reopened
                .submit_once(spec, Some("recover-id".into()))
                .unwrap(),
            1
        );
        assert_eq!(reopened.registry.jobs.len(), 1);
    }
}

#[cfg(test)]
#[path = "idle_poll_tests.rs"]
mod idle_poll_tests;
