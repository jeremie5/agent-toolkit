mod fsops;
use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Parser)]
#[command(
    version,
    about = "Register temporary directories for automatic expiry (Linux 5.6+)"
)]
struct Cli {
    #[arg(long, global = true, env = "TMP_TTL_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Create a uniquely named, registered scratch directory; print its path.
    Create {
        name: String,
        #[arg(long, default_value = "24h")]
        ttl: String,
        #[arg(long)]
        parent: Option<PathBuf>,
    },
    /// Register an existing directory below an allowed temporary root.
    Register {
        path: PathBuf,
        #[arg(long)]
        ttl: String,
    },
    /// Allow a temporary container; does not enroll its existing contents.
    AllowRoot { path: PathBuf },
    /// Replace an unexpired lease's deadline with now + TTL.
    Renew {
        path: PathBuf,
        #[arg(long)]
        ttl: String,
    },
    /// Cancel cleanup without deleting the directory.
    Forget { path: PathBuf },
    /// Show durable registrations and their last cleanup errors.
    List,
    /// Clean expired registrations; dry-run performs no deletion or state mutation.
    Sweep {
        #[arg(long)]
        dry_run: bool,
    },
    /// Continuously sweep, including overdue leases after restart.
    Daemon {
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// Preserve this exact recorded quarantine during automatic sweeps.
        #[arg(long, value_name = "CLEANUP_PATH")]
        hold_quarantine: Vec<PathBuf>,
    },
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    roots: Vec<PathBuf>,
    entries: Vec<Entry>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: PathBuf,
    root: PathBuf,
    expires_at: u64,
    dev: u64,
    ino: u64,
    token: String,
    #[serde(default)]
    cleanup_path: Option<PathBuf>,
    #[serde(default)]
    last_error: Option<String>,
}
#[derive(Serialize)]
struct Report {
    path: PathBuf,
    status: &'static str,
    error: Option<String>,
}
struct Store {
    path: PathBuf,
    _lock: File,
    registry: Registry,
}
fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
fn ttl(s: &str) -> Result<u64> {
    let (digits, mult) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b'h') => (&s[..s.len() - 1], 3600),
        Some(b'd') => (&s[..s.len() - 1], 86400),
        _ => bail!("TTL must be a positive integer followed by s, m, h or d"),
    };
    let seconds = digits
        .parse::<u64>()?
        .checked_mul(mult)
        .context("TTL overflow")?;
    ensure!(seconds > 0, "TTL must be positive");
    Ok(seconds)
}
fn deadline(s: &str) -> Result<u64> {
    now()?.checked_add(ttl(s)?).context("expiry overflow")
}
fn token() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn private_dir(path: &Path) -> Result<File> {
    fsops::absolute(path)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    open_private_dir(path)
}
fn open_private_dir(path: &Path) -> Result<File> {
    let dir = fsops::dir(path)?;
    fsops::owned(&dir)?;
    ensure!(
        dir.metadata()?.mode() & 0o077 == 0,
        "{} must have mode 0700",
        path.display()
    );
    Ok(dir)
}
fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}
impl Registry {
    fn read(dir: &File) -> Result<Self> {
        let file = match fsops::open_at(
            dir.as_raw_fd(),
            Path::new("registry.json"),
            libc::O_RDONLY | libc::O_NONBLOCK,
            0,
            false,
        ) {
            Ok(file) => file,
            Err(error) if is_not_found(&error) => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        ensure!(
            file.metadata()?.is_file(),
            "registry must be a regular file"
        );
        serde_json::from_reader(file).context("invalid registry: refusing cleanup")
    }
}
impl Store {
    fn open(path: PathBuf) -> Result<Self> {
        let dir = private_dir(&path)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path.join("registry.lock"))?;
        lock.lock_exclusive()?;
        let registry = Registry::read(&dir)?;
        Ok(Self {
            path,
            _lock: lock,
            registry,
        })
    }
    fn save(&self) -> Result<()> {
        let target = self.path.join("registry.json");
        let staging = self.path.join("registry.next");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&staging)?;
        serde_json::to_writer_pretty(&mut f, &self.registry)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        fs::rename(staging, target)?;
        fsops::dir(&self.path)?.sync_all()?;
        Ok(())
    }
    fn root_for(&self, path: &Path) -> Result<PathBuf> {
        self.registry
            .roots
            .iter()
            .filter(|r| path.starts_with(r) && path != r.as_path())
            .max_by_key(|r| r.components().count())
            .cloned()
            .context("directory must be below an allowed temporary root (use allow-root)")
    }
    fn allow_root(&mut self, path: &Path) -> Result<()> {
        fsops::absolute(path)?;
        let dir = fsops::dir(path)?;
        fsops::owned(&dir)?;
        ensure!(
            path.components().count() >= 3,
            "temporary root is too broad"
        );
        if let Some(home) = std::env::var_os("HOME") {
            ensure!(
                !Path::new(&home).starts_with(path),
                "cannot allow home or its ancestors"
            );
        }
        ensure!(
            !self.path.starts_with(path) && !path.starts_with(&self.path)
                || path == self.path.join("workspaces"),
            "cannot allow registry storage"
        );
        ensure!(
            fs::symlink_metadata(path.join(".git")).is_err(),
            "cannot allow a repository root"
        );
        ensure!(
            !self
                .registry
                .entries
                .iter()
                .any(|entry| path.starts_with(&entry.path)),
            "cannot allow a root inside a registered directory"
        );
        if !self.registry.roots.contains(&path.to_path_buf()) {
            self.registry.roots.push(path.to_path_buf());
            self.save()?;
        }
        Ok(())
    }
    fn register(&mut self, path: PathBuf, expires_at: u64) -> Result<Entry> {
        fsops::absolute(&path)?;
        ensure!(
            !self
                .registry
                .roots
                .iter()
                .any(|root| root.starts_with(&path)),
            "cannot register an allowed root or its ancestor"
        );
        let root = self.root_for(&path)?;
        ensure!(
            !self.path.starts_with(&path),
            "cannot register state storage or ancestor"
        );
        ensure!(
            !self
                .registry
                .entries
                .iter()
                .any(|e| e.path.starts_with(&path) || path.starts_with(&e.path)),
            "registration overlaps an existing lease; use renew"
        );
        let dir = fsops::child_dir(&fsops::dir(&root)?, path.strip_prefix(&root)?)?;
        fsops::owned(&dir)?;
        ensure!(
            fs::symlink_metadata(path.join(".git")).is_err(),
            "cannot register a repository root"
        );
        let meta = dir.metadata()?;
        let entry = Entry {
            path,
            root,
            expires_at,
            dev: meta.dev(),
            ino: meta.ino(),
            token: token()?,
            cleanup_path: None,
            last_error: None,
        };
        fsops::put_marker(&dir, &entry.token)?;
        self.registry.entries.push(entry.clone());
        if let Err(e) = self.save() {
            self.registry.entries.pop();
            let _ = fsops::unlink(&dir, std::ffi::OsStr::new(fsops::MARKER), false);
            return Err(e);
        }
        Ok(entry)
    }
}
fn validate(dir: &File, e: &Entry) -> Result<()> {
    let meta = dir.metadata()?;
    ensure!(
        meta.dev() == e.dev && meta.ino() == e.ino,
        "directory identity changed"
    );
    ensure!(
        fsops::marker(dir)? == e.token,
        "lease marker changed or missing"
    );
    Ok(())
}
fn sweep(store: &mut Store, dry: bool, held_quarantines: &[PathBuf]) -> Result<Vec<Report>> {
    let mut reports = Vec::new();
    let current_time = now()?;
    let due: Vec<_> = store
        .registry
        .entries
        .iter()
        .filter(|e| {
            e.expires_at <= current_time
                && !e
                    .cleanup_path
                    .as_ref()
                    .is_some_and(|path| held_quarantines.contains(path))
        })
        .map(|e| e.path.clone())
        .collect();
    for path in due {
        let index = store
            .registry
            .entries
            .iter()
            .position(|e| e.path == path)
            .unwrap();
        let mut entry = store.registry.entries[index].clone();
        let result = (|| -> Result<&'static str> {
            let root = fsops::dir(&entry.root)?;
            ensure!(
                store.registry.roots.contains(&entry.root),
                "root is no longer allowed"
            );
            let rel = entry.path.strip_prefix(&entry.root)?;
            ensure!(!rel.as_os_str().is_empty(), "cannot delete a root");
            let parent = fsops::child_dir(&root, rel.parent().context("missing parent")?)?;
            let original = entry.path.file_name().context("missing name")?;
            let quarantine_name = format!(".tmp-ttl-deleting-{}", entry.token);
            let quarantine = Path::new(&quarantine_name);
            let quarantined = if entry.cleanup_path.is_some() {
                match fsops::child_dir(&parent, quarantine) {
                    Ok(dir) => {
                        validate(&dir, &entry)?;
                        Some(dir)
                    }
                    Err(e)
                        if e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        None
                    }
                    Err(e) => return Err(e),
                }
            } else {
                None
            };
            let dir = if let Some(dir) = quarantined {
                dir
            } else {
                let dir = match fsops::child_dir(&parent, Path::new(original)) {
                    Ok(dir) => dir,
                    Err(e)
                        if e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        return Ok("missing");
                    }
                    Err(e) => return Err(e),
                };
                validate(&dir, &entry)?;
                if dry {
                    return Ok("would-delete");
                }
                entry.cleanup_path = Some(entry.path.with_file_name(&quarantine_name));
                store.registry.entries[index] = entry.clone();
                store.save()?;
                fsops::rename(&parent, original, quarantine.as_os_str())?;
                let moved = fsops::child_dir(&parent, quarantine)?;
                if let Err(e) = validate(&moved, &entry) {
                    let _ = fsops::rename(&parent, quarantine.as_os_str(), original);
                    return Err(e);
                }
                moved
            };
            if dry {
                return Ok("would-delete");
            }
            fsops::clear(&dir, true, 0)?;
            // Keep the marker until all ordinary contents have been successfully removed.
            fsops::unlink(&dir, std::ffi::OsStr::new(fsops::MARKER), false)?;
            if let Err(e) = fsops::unlink(&parent, quarantine.as_os_str(), true) {
                let _ = fsops::put_marker(&dir, &entry.token);
                return Err(e);
            }
            parent.sync_all()?;
            Ok("deleted")
        })();
        match result {
            Ok(status) => {
                if !dry {
                    store.registry.entries.remove(index);
                    store.save()?;
                }
                reports.push(Report {
                    path,
                    status,
                    error: None,
                });
            }
            Err(e) => {
                let error = format!("{e:#}");
                if !dry {
                    store.registry.entries[index].last_error = Some(error.clone());
                    store.save()?;
                }
                reports.push(Report {
                    path,
                    status: "blocked",
                    error: Some(error),
                });
            }
        }
    }
    Ok(reports)
}
fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
pub(super) fn run(args: Vec<OsString>) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "run as an ordinary user, never root"
    );
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            error.print()?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let state = cli.state_dir.unwrap_or_else(|| {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").expect("HOME required")).join(".local/state")
            })
            .join("tmp-ttl")
    });
    if matches!(cli.command, Command::List) {
        // Writers publish with rename; this descriptor sees one complete snapshot.
        let registry = match open_private_dir(&state) {
            Ok(dir) => Registry::read(&dir)?,
            Err(error) if is_not_found(&error) => Registry::default(),
            Err(error) => return Err(error),
        };
        return print_json(&registry.entries);
    }
    if let Command::Daemon {
        interval,
        ref hold_quarantine,
    } = cli.command
    {
        ensure!(interval > 0, "interval must be positive");
        private_dir(&state)?;
        let singleton = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(state.join("daemon.lock"))?;
        singleton
            .try_lock_exclusive()
            .context("another daemon is running")?;
        if !hold_quarantine.is_empty() {
            let store = Store::open(state.clone())?;
            for path in hold_quarantine {
                ensure!(
                    path.is_absolute()
                        && store
                            .registry
                            .entries
                            .iter()
                            .any(|entry| { entry.cleanup_path.as_deref() == Some(path.as_path()) }),
                    "not a recorded absolute cleanup path: {}",
                    path.display()
                );
            }
        }
        loop {
            match Store::open(state.clone())
                .and_then(|mut store| sweep(&mut store, false, hold_quarantine))
            {
                Ok(report) => {
                    if !report.is_empty() {
                        print_json(&report)?;
                    }
                }
                Err(e) => eprintln!("tmp-ttl: {e:#}"),
            }
            std::thread::sleep(Duration::from_secs(interval));
        }
    }
    let mut store = Store::open(state)?;
    match cli.command {
        Command::AllowRoot { path } => {
            store.allow_root(&path)?;
            println!("{}", path.display());
        }
        Command::Create { name, ttl, parent } => {
            ensure!(
                !name.is_empty()
                    && name.len() <= 80
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
                "name must be 1-80 letters, digits, hyphens or underscores"
            );
            let expires = deadline(&ttl)?;
            let parent = parent.unwrap_or_else(|| store.path.join("workspaces"));
            if parent == store.path.join("workspaces") {
                private_dir(&parent)?;
                store.allow_root(&parent)?;
            }
            ensure!(
                store.registry.roots.contains(&parent),
                "create parent must be an allowed root"
            );
            let dir = fsops::dir(&parent)?;
            let path = parent.join(format!("{name}-{}", token()?));
            let name_c = std::ffi::CString::new(path.file_name().unwrap().as_encoded_bytes())?;
            ensure!(
                unsafe { libc::mkdirat(dir.as_raw_fd(), name_c.as_ptr(), 0o700) } == 0,
                "create directory: {}",
                std::io::Error::last_os_error()
            );
            match store.register(path.clone(), expires) {
                Ok(_) => println!("{}", path.display()),
                Err(e) => {
                    let _ = fsops::unlink(&dir, path.file_name().unwrap(), true);
                    return Err(e);
                }
            }
        }
        Command::Register { path, ttl } => {
            let e = store.register(path, deadline(&ttl)?)?;
            print_json(&e)?;
        }
        Command::Renew { path, ttl } => {
            let expires = deadline(&ttl)?;
            let e = store
                .registry
                .entries
                .iter_mut()
                .find(|e| e.path == path)
                .context("not registered")?;
            ensure!(
                e.cleanup_path.is_none() && e.expires_at > now()?,
                "lease expired or cleanup already started"
            );
            validate(
                &fsops::child_dir(&fsops::dir(&e.root)?, e.path.strip_prefix(&e.root)?)?,
                e,
            )?;
            e.expires_at = expires;
            e.last_error = None;
            store.save()?;
        }
        Command::Forget { path } => {
            let i = store
                .registry
                .entries
                .iter()
                .position(|e| e.path == path)
                .context("not registered")?;
            let e = &store.registry.entries[i];
            ensure!(
                e.cleanup_path.is_none(),
                "cleanup already started; inspect cleanup_path before recovery"
            );
            let existing_dir = fsops::dir(&e.root)
                .and_then(|root| fsops::child_dir(&root, e.path.strip_prefix(&e.root)?));
            if let Ok(dir) = existing_dir
                && validate(&dir, e).is_ok()
            {
                fsops::unlink(&dir, std::ffi::OsStr::new(fsops::MARKER), false)?;
            }
            store.registry.entries.remove(i);
            store.save()?;
        }
        Command::Sweep { dry_run } => {
            let report = sweep(&mut store, dry_run, &[])?;
            let failed = report.iter().any(|r| r.status == "blocked");
            print_json(&report)?;
            ensure!(
                !failed,
                "some expired directories could not be safely removed"
            );
        }
        Command::List | Command::Daemon { .. } => unreachable!(),
    }
    Ok(())
}
