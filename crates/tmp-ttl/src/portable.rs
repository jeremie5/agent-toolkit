use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::io::Read;

const REGISTRY_FILE: &str = "registry-portable-v1.json";
const LOCK_FILE: &str = "registry-portable-v1.lock";
const STAGING_FILE: &str = "registry-portable-v1.next";

#[derive(Parser)]
#[command(version, about = "Register temporary directories for expiry")]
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
    /// Cancel expiry without deleting the directory.
    Forget { path: PathBuf },
    /// Show durable registrations.
    List,
    /// Automatic cleanup is unavailable on this platform.
    Sweep {
        #[arg(long)]
        dry_run: bool,
    },
    /// Daemon mode is unavailable on this platform.
    Daemon {
        #[arg(long, default_value_t = 30)]
        interval: u64,
    },
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    format: Option<String>,
    roots: Vec<PathBuf>,
    entries: Vec<Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: PathBuf,
    root: PathBuf,
    expires_at: u64,
    token: String,
    #[serde(default)]
    last_error: Option<String>,
}

struct Store {
    path: PathBuf,
    _lock: File,
    registry: Registry,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn ttl(value: &str) -> Result<u64> {
    let (digits, multiplier) = match value.as_bytes().last() {
        Some(b's') => (&value[..value.len() - 1], 1),
        Some(b'm') => (&value[..value.len() - 1], 60),
        Some(b'h') => (&value[..value.len() - 1], 3600),
        Some(b'd') => (&value[..value.len() - 1], 86400),
        _ => bail!("TTL must be a positive integer followed by s, m, h or d"),
    };
    let seconds = digits
        .parse::<u64>()?
        .checked_mul(multiplier)
        .context("TTL overflow")?;
    ensure!(seconds > 0, "TTL must be positive");
    Ok(seconds)
}

fn deadline(value: &str) -> Result<u64> {
    now()?.checked_add(ttl(value)?).context("expiry overflow")
}

#[cfg(unix)]
fn token() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(windows)]
fn token() -> Result<String> {
    use std::ffi::c_void;

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, length: u32, flags: u32)
        -> i32;
    }

    let mut bytes = [0u8; 16];
    // STATUS_SUCCESS is zero; the system-preferred provider needs no handle.
    let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), bytes.as_mut_ptr(), 16, 2) };
    ensure!(
        status == 0,
        "BCryptGenRandom failed with status {status:#x}"
    );
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn ensure_regular_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "{} must be a regular file",
                path.display()
            );
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_registry(path: &Path) -> Result<Registry> {
    ensure_regular_file(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    set_no_follow(&mut options);
    match options.open(path) {
        Ok(file) => {
            let registry: Registry = serde_json::from_reader(file)
                .context("invalid portable registry: refusing to change state")?;
            ensure!(
                registry.format.as_deref() == Some("tmp-ttl-portable-v1"),
                "registry format is not tmp-ttl-portable-v1"
            );
            Ok(registry)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Registry {
            format: Some("tmp-ttl-portable-v1".to_owned()),
            ..Registry::default()
        }),
        Err(error) => Err(error.into()),
    }
}

fn validate_state_directory_metadata(_path: &Path, metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "state path must be a real directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "state directory {} must have mode 0700",
            _path.display()
        );
    }
    Ok(())
}

fn list_snapshot(state_dir: &Path) -> Result<Vec<Entry>> {
    ensure!(
        state_dir.is_absolute(),
        "state directory path must be absolute"
    );
    let metadata = match fs::symlink_metadata(state_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    validate_state_directory_metadata(state_dir, &metadata)?;

    // Writers publish complete registries with atomic replacement, so listing needs no lock.
    let state_dir = fs::canonicalize(state_dir)?;
    Ok(read_registry(&state_dir.join(REGISTRY_FILE))?.entries)
}

impl Store {
    fn open(path: PathBuf) -> Result<Self> {
        ensure!(path.is_absolute(), "state directory path must be absolute");
        ensure_state_directory(&path)?;
        let path = fs::canonicalize(path)?;
        let lock_path = path.join(LOCK_FILE);
        ensure_regular_file(&lock_path)?;
        let mut lock_options = OpenOptions::new();
        lock_options
            .create(true)
            .truncate(false)
            .read(true)
            .write(true);
        set_new_file_mode(&mut lock_options);
        set_no_follow(&mut lock_options);
        let lock = lock_options.open(&lock_path)?;
        ensure!(
            lock.metadata()?.is_file(),
            "state lock is not a regular file"
        );
        FileExt::lock_exclusive(&lock)?;

        let registry = read_registry(&path.join(REGISTRY_FILE))?;
        Ok(Self {
            path,
            _lock: lock,
            registry,
        })
    }

    fn save(&self) -> Result<()> {
        let target = self.path.join(REGISTRY_FILE);
        let staging = self.path.join(STAGING_FILE);
        ensure_regular_file(&staging)?;
        let mut options = OpenOptions::new();
        options.create(true).truncate(true).write(true);
        set_new_file_mode(&mut options);
        set_no_follow(&mut options);
        let mut file = options.open(&staging)?;
        serde_json::to_writer_pretty(&mut file, &self.registry)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        replace_file(&staging, &target)?;
        sync_directory(&self.path)?;
        Ok(())
    }

    fn root_for(&self, path: &Path) -> Result<PathBuf> {
        self.registry
            .roots
            .iter()
            .filter(|root| path.starts_with(root) && path != root.as_path())
            .max_by_key(|root| root.components().count())
            .cloned()
            .context("directory must be below an allowed temporary root (use allow-root)")
    }

    fn allow_root(&mut self, path: &Path) -> Result<PathBuf> {
        let path = canonical_directory(path)?;
        ensure!(
            path.components().count() >= 3,
            "temporary root is too broad"
        );
        if let Some(home) = home_dir() {
            ensure!(
                !home.starts_with(&path),
                "cannot allow home or its ancestors"
            );
        }
        let workspace_root = self.path.join("workspaces");
        ensure!(
            !self.path.starts_with(&path) && !path.starts_with(&self.path)
                || path == workspace_root,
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
        if !self.registry.roots.contains(&path) {
            self.registry.roots.push(path.clone());
            self.save()?;
        }
        Ok(path)
    }

    fn register(&mut self, path: &Path, expires_at: u64) -> Result<Entry> {
        let path = canonical_directory(path)?;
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
                .any(|entry| entry.path.starts_with(&path) || path.starts_with(&entry.path)),
            "registration overlaps an existing lease; use renew"
        );
        ensure!(
            fs::symlink_metadata(path.join(".git")).is_err(),
            "cannot register a repository root"
        );
        let entry = Entry {
            path,
            root,
            expires_at,
            token: token()?,
            last_error: None,
        };
        self.registry.entries.push(entry.clone());
        if let Err(error) = self.save() {
            self.registry.entries.pop();
            return Err(error);
        }
        Ok(entry)
    }

    fn renew(&mut self, path: &Path, expires_at: u64) -> Result<()> {
        let path = canonical_directory(path)?;
        let entry = self
            .registry
            .entries
            .iter_mut()
            .find(|entry| entry.path == path)
            .context("not registered")?;
        ensure!(entry.expires_at > now()?, "lease already expired");
        entry.expires_at = expires_at;
        entry.last_error = None;
        self.save()
    }

    fn forget(&mut self, path: &Path) -> Result<()> {
        let path =
            if path.is_absolute() && self.registry.entries.iter().any(|entry| entry.path == path) {
                path.to_path_buf()
            } else {
                canonical_for_lookup(path)?
            };
        let index = self
            .registry
            .entries
            .iter()
            .position(|entry| entry.path == path)
            .context("not registered")?;
        self.registry.entries.remove(index);
        self.save()
    }
}

fn canonical_directory(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "path must be absolute");
    let path = fs::canonicalize(path).with_context(|| format!("resolve {}", path.display()))?;
    ensure!(path.is_dir(), "{} is not a directory", path.display());
    Ok(path)
}

fn canonical_for_lookup(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "path must be absolute");
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let name = path.file_name().context("path has no final component")?;
            let parent = path.parent().context("path has no parent")?;
            Ok(fs::canonicalize(parent)?.join(name))
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn ensure_state_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match fs::symlink_metadata(path) {
        Ok(metadata) => validate_state_directory_metadata(path, &metadata)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700).create(path)?;
            let metadata = fs::symlink_metadata(path)?;
            ensure!(
                metadata.is_dir()
                    && !metadata.file_type().is_symlink()
                    && metadata.permissions().mode() & 0o077 == 0,
                "created state directory {} is not private",
                path.display()
            );
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_state_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    validate_state_directory_metadata(path, &metadata)
}

#[cfg(unix)]
fn set_new_file_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
}

#[cfg(windows)]
fn set_new_file_mode(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn set_no_follow(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW);
}

#[cfg(windows)]
fn set_no_follow(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn default_state_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(home_dir)
        .context("LOCALAPPDATA or USERPROFILE is required")?;

    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".local/state")))
        .context("XDG_STATE_HOME or HOME is required")?;

    Ok(base.join("tmp-ttl-portable"))
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 80
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)),
        "name must be 1-80 letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn emit_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub(super) fn run(args: Vec<OsString>) -> Result<()> {
    #[cfg(all(unix, not(test)))]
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
    if matches!(&cli.command, Command::Sweep { .. } | Command::Daemon { .. }) {
        bail!("automatic cleanup is unsupported on this platform; no paths were changed");
    }
    let state = match cli.state_dir {
        Some(path) => path,
        None => default_state_dir()?,
    };
    if matches!(&cli.command, Command::List) {
        return emit_json(&list_snapshot(&state)?);
    }
    let mut store = Store::open(state)?;
    match cli.command {
        Command::AllowRoot { path } => println!("{}", store.allow_root(&path)?.display()),
        Command::Create { name, ttl, parent } => {
            validate_name(&name)?;
            let expires_at = deadline(&ttl)?;
            let parent = match parent {
                Some(parent) => canonical_directory(&parent)?,
                None => {
                    let path = store.path.join("workspaces");
                    ensure_state_directory(&path)?;
                    store.allow_root(&path)?
                }
            };
            ensure!(
                store.registry.roots.contains(&parent),
                "create parent must be an allowed root"
            );
            let mut created = None;
            for _ in 0..8 {
                let path = parent.join(format!("{}-{}", name, token()?));
                match fs::create_dir(&path) {
                    Ok(()) => {
                        created = Some(path);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            let path = created.context("could not allocate a unique temporary directory")?;
            let entry = store.register(&path, expires_at)?;
            println!("{}", entry.path.display());
        }
        Command::Register { path, ttl } => {
            let entry = store.register(&path, deadline(&ttl)?)?;
            emit_json(&entry)?;
        }
        Command::Renew { path, ttl } => store.renew(&path, deadline(&ttl)?)?,
        Command::Forget { path } => store.forget(&path)?,
        Command::List => unreachable!(),
        Command::Sweep { .. } | Command::Daemon { .. } => unreachable!(),
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(staging: &Path, target: &Path) -> Result<()> {
    fs::rename(staging, target).context("replace portable registry")
}

#[cfg(windows)]
fn replace_file(staging: &Path, target: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, replacement: *const u16, flags: u32) -> i32;
    }

    let existing: Vec<u16> = staging.as_os_str().encode_wide().chain(Some(0)).collect();
    let replacement: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let result = unsafe {
        MoveFileExW(
            existing.as_ptr(),
            replacement.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    ensure!(
        result != 0,
        "replace portable registry: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(windows)]
fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Entry, REGISTRY_FILE, Result, Store, run};
    use std::{
        ffi::OsString,
        fs,
        path::{Path, PathBuf},
    };

    fn run_command(state: &Path, command: &[OsString]) -> Result<()> {
        let mut args = vec![
            OsString::from("tmp-ttl"),
            OsString::from("--state-dir"),
            state.as_os_str().to_owned(),
        ];
        args.extend_from_slice(command);
        run(args)
    }

    fn words(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    fn only_entry(state: PathBuf) -> Result<Entry> {
        let store = Store::open(state)?;
        assert_eq!(store.registry.entries.len(), 1);
        Ok(store.registry.entries[0].clone())
    }

    #[test]
    fn portable_list_rejects_corrupt_or_incompatible_registries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cases: [(&str, &[u8], &str); 2] = [
            (
                "corrupt",
                b"{ this is not valid JSON",
                "invalid portable registry",
            ),
            (
                "incompatible",
                br#"{"format":"another-format","roots":[],"entries":[]}"#,
                "registry format is not tmp-ttl-portable-v1",
            ),
        ];
        for (name, contents, expected_error) in cases {
            let state = temp.path().join(name);
            fs::create_dir(&state)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
            }
            fs::write(state.join(REGISTRY_FILE), contents)?;

            let error = run_command(&state, &words(&["list"]))
                .expect_err("portable list must reject invalid registry data");
            assert!(format!("{error:#}").contains(expected_error));
            assert_eq!(fs::read(state.join(REGISTRY_FILE))?, contents);
            assert!(!state.join(super::LOCK_FILE).exists());
            assert!(!state.join(super::STAGING_FILE).exists());
        }
        Ok(())
    }

    #[test]
    fn portable_cli_lifecycle_and_sweep_refusal_preserve_data() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("portable-state");

        run_command(
            &state,
            &words(&["create", "portable-regression", "--ttl", "2d"]),
        )?;
        let first = only_entry(state.clone())?;
        assert!(first.path.is_dir());
        fs::write(first.path.join("keep.txt"), "preserve me")?;

        run_command(&state, &words(&["list"]))?;
        assert_eq!(only_entry(state.clone())?.path, first.path);

        run_command(
            &state,
            &[
                OsString::from("renew"),
                first.path.as_os_str().to_owned(),
                OsString::from("--ttl"),
                OsString::from("3d"),
            ],
        )?;
        run_command(&state, &words(&["list"]))?;
        let renewed = only_entry(state.clone())?;
        assert!(renewed.expires_at > first.expires_at);

        let registry_before = fs::read(state.join(REGISTRY_FILE))?;
        for command in [words(&["sweep"]), words(&["sweep", "--dry-run"])] {
            let error = run_command(&state, &command).expect_err("portable sweep must refuse");
            assert!(format!("{error:#}").contains("automatic cleanup is unsupported"));
            assert_eq!(fs::read(state.join(REGISTRY_FILE))?, registry_before);
            assert_eq!(
                fs::read_to_string(first.path.join("keep.txt"))?,
                "preserve me"
            );
        }

        run_command(
            &state,
            &[OsString::from("forget"), first.path.as_os_str().to_owned()],
        )?;
        let store = Store::open(state)?;
        assert!(store.registry.entries.is_empty());
        assert_eq!(
            fs::read_to_string(first.path.join("keep.txt"))?,
            "preserve me"
        );
        Ok(())
    }
}
