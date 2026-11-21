//! Portable validation only. This backend never starts a process or writes state.

use crate::model::{Config, Job, JobSpec, Registry};
use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use fs2::FileExt;
use serde::Serialize;
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::BufReader,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Serialize)]
pub struct HardLimitCapabilities {
    pub cpu_quota: bool,
    pub memory_max: bool,
    pub memory_swap_max: bool,
    pub tasks_max: bool,
    pub wall_time: bool,
    pub process_tree_cleanup: bool,
    pub disk_quota: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Capabilities {
    pub backend: &'static str,
    pub execution_available: bool,
    pub state_read_only: bool,
    pub queue_writes: bool,
    pub hard_limits: HardLimitCapabilities,
}

#[derive(Clone, Debug, Serialize)]
pub struct NormalizedJob {
    pub config: Config,
    pub spec: JobSpec,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PortableBackend;

impl PortableBackend {
    pub const fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "portable-validation-only",
            execution_available: false,
            state_read_only: true,
            queue_writes: false,
            hard_limits: HardLimitCapabilities {
                cpu_quota: false,
                memory_max: false,
                memory_swap_max: false,
                tasks_max: false,
                wall_time: false,
                process_tree_cleanup: false,
                disk_quota: false,
            },
        }
    }

    pub fn normalize_job(&self, config: &Config, spec: &JobSpec) -> Result<NormalizedJob> {
        config.validate()?;
        spec.validate(config)?;
        Ok(NormalizedJob {
            config: config.clone(),
            spec: spec.clone(),
        })
    }

    /// Fail closed on every launch request. No process is created.
    pub fn launch(&self, _spec: &JobSpec) -> Result<()> {
        self.refuse_launch()
    }

    fn refuse_launch(&self) -> Result<()> {
        bail!("portable backend cannot enforce dispatcher hard limits; launch refused")
    }
}

/// Read and validate a dispatcher registry under its shared writer lock.
/// This portable path never changes queue state.
pub fn read_registry(path: &Path) -> Result<Registry> {
    safe_path(path)?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "state path must be a directory"
    );

    let lock_path = path.join("registry.lock");
    let lock_metadata = fs::symlink_metadata(&lock_path)?;
    ensure!(
        lock_metadata.is_file() && !lock_metadata.file_type().is_symlink(),
        "registry lock must be a regular file"
    );
    let lock = OpenOptions::new()
        .read(true)
        .open(&lock_path)
        .with_context(|| format!("open registry lock {}", lock_path.display()))?;
    FileExt::try_lock_shared(&lock).context("state is busy")?;

    let registry_path = path.join("registry.json");
    let registry_metadata = fs::symlink_metadata(&registry_path)?;
    ensure!(
        registry_metadata.is_file() && !registry_metadata.file_type().is_symlink(),
        "registry must be a regular file"
    );
    let registry_file = File::open(&registry_path)?;
    let registry: Registry =
        serde_json::from_reader(BufReader::new(registry_file)).context("invalid registry JSON")?;
    registry.validate()?;
    Ok(registry)
}

fn safe_path(path: &Path) -> Result<()> {
    use std::path::Component::{Normal, Prefix, RootDir};

    ensure!(path.is_absolute(), "state path must be absolute");
    let mut prefix = PathBuf::new();
    for component in path.components() {
        ensure!(
            matches!(component, Prefix(_) | RootDir | Normal(_)),
            "state path must not contain . or .."
        );
        prefix.push(component);
        if matches!(component, Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(metadata) => ensure!(
                !metadata.file_type().is_symlink(),
                "symlink component in state path"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", prefix.display()));
            }
        }
    }
    Ok(())
}

#[derive(Parser)]
#[command(name = "agent-dispatcher")]
struct Cli {
    #[arg(long, global = true, env = "AGENT_DISPATCHER_STATE_DIR")]
    _state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    Doctor,
    Status {
        id: Option<u64>,
        #[arg(long, conflicts_with = "id")]
        unfinished: bool,
    },
    #[command(name = "normalize-job")]
    NormalizeJob {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        spec: PathBuf,
    },
    #[command(external_subcommand)]
    Unsupported(Vec<OsString>),
}

/// Portable CLI entry point. `args` includes argv[0].
pub fn run(args: Vec<OsString>) -> Result<()> {
    let Cli {
        _state_dir,
        command,
    } = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) if error.exit_code() == 0 => {
            error.print()?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let backend = PortableBackend;
    match command {
        Action::Doctor => {
            println!("{}", serde_json::to_string_pretty(&backend.capabilities())?);
            Ok(())
        }
        Action::Status { id, unfinished } => {
            let state_path = if let Some(path) = _state_dir {
                path
            } else {
                default_state()?
            };
            let registry = read_registry(&state_path)?;
            if let Some(id) = id {
                let job = registry
                    .jobs
                    .iter()
                    .find(|job| job.id == id)
                    .context("unknown job ID")?;
                println!("{}", serde_json::to_string_pretty(job)?);
            } else if unfinished {
                let jobs: Vec<&Job> = registry
                    .jobs
                    .iter()
                    .filter(|job| !job.phase.is_terminal() || job.reserves_resources())
                    .collect();
                let completed_jobs_omitted = registry.jobs.len() - jobs.len();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "version": registry.version,
                        "namespace": &registry.namespace,
                        "next_id": registry.next_id,
                        "config": &registry.config,
                        "jobs": jobs,
                        "completed_jobs_omitted": completed_jobs_omitted,
                    }))?
                );
            } else {
                println!("{}", serde_json::to_string_pretty(&registry)?);
            }
            Ok(())
        }
        Action::NormalizeJob { config, spec } => {
            let config: Config =
                serde_json::from_reader(fs::File::open(config)?).context("invalid config JSON")?;
            let spec: JobSpec =
                serde_json::from_reader(fs::File::open(spec)?).context("invalid job JSON")?;
            let normalized = backend.normalize_job(&config, &spec)?;
            println!("{}", serde_json::to_string_pretty(&normalized)?);
            Ok(())
        }
        Action::Unsupported(arguments) => {
            let command = arguments
                .first()
                .and_then(|value| value.to_str())
                .unwrap_or("<unknown>");
            match command {
                "run" | "run-job" | "__exec" => backend.refuse_launch(),
                _ => bail!(
                    "portable mode supports doctor, status and normalize-job; `{command}` requires the Linux state store"
                ),
            }
        }
    }
}

fn default_state() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("AGENT_DISPATCHER_STATE_DIR") {
        let path = PathBuf::from(path);
        ensure!(path.is_absolute(), "state path must be absolute");
        return Ok(path);
    }
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .map(|path| path.join("AppData/Local"))
        })
        .context("LOCALAPPDATA or USERPROFILE is required")?;
    #[cfg(not(target_os = "windows"))]
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is required")?)
            .join(".local/state"),
    };
    ensure!(base.is_absolute(), "state base must be absolute");
    Ok(base.join("agent-dispatcher"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Resources;

    #[test]
    fn reads_existing_registry_without_enabling_execution() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        File::create(dir.join("registry.lock")).unwrap();
        let registry = Registry {
            version: 3,
            namespace: "a".repeat(32),
            next_id: 1,
            config: Config {
                budget: Resources {
                    cpu_millis: 10,
                    memory_bytes: 1 << 20,
                    tasks: 2,
                    disk_bytes: 1,
                },
                interactive_memory_reserve_bytes: 1 << 20,
                disk_free_floor_bytes: 1,
                disk_path: dir.clone(),
                max_parallel: 1,
                bypass_limit: 1,
                poll_seconds: 1,
                stop_grace_seconds: 1,
                execution_enabled: true,
            },
            jobs: Vec::new(),
        };
        let path = dir.join("registry.json");
        let original = serde_json::to_vec(&registry).unwrap();
        fs::write(&path, &original).unwrap();
        assert_eq!(read_registry(&dir).unwrap().namespace, registry.namespace);
        assert!(!PortableBackend.capabilities().execution_available);
        assert!(PortableBackend.refuse_launch().is_err());
        assert_eq!(fs::read(path).unwrap(), original);
    }
}
