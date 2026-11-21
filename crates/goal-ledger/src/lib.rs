mod codex;
pub mod ledger;
pub mod mcp;
mod rollout;

pub use ledger::{Ledger, NewRequest, Request, RequestUpdate, Status};

use anyhow::{Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Run Goal Ledger's CLI using arguments that include the executable name.
pub fn run(args: Vec<OsString>) -> Result<()> {
    run_at(args, None)
}

/// Run Goal Ledger's CLI with an optional host-selected database path.
///
/// A non-empty `GOAL_LEDGER_DB` environment variable takes precedence over
/// `default_db`. When neither is supplied, the platform's standard state
/// directory is used, while existing legacy state on macOS and Windows is
/// retained.
pub fn run_at(args: Vec<OsString>, default_db: Option<PathBuf>) -> Result<()> {
    let mut args = args.into_iter().skip(1);
    let command = args.next().and_then(|arg| arg.into_string().ok());
    if args.next().is_some() {
        bail!("usage: goal-ledger <hook|mcp>");
    }

    match command.as_deref() {
        Some("hook") => {
            // A bookkeeping failure must never interrupt a Codex turn.
            if let Err(err) = db_path(default_db.as_deref()).and_then(|path| codex::run_hook(&path))
            {
                eprintln!("goal-ledger hook skipped: {err:#}");
            }
            Ok(())
        }
        Some("mcp") => mcp::run(&db_path(default_db.as_deref())?),
        Some("--version" | "-V") => {
            println!("goal-ledger {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help" | "-h") | None => {
            println!(
                "goal-ledger <hook|mcp>\n\n  hook  Handle a Codex lifecycle event on stdin\n  mcp   Serve task ledger tools over MCP stdio"
            );
            Ok(())
        }
        Some(_) => bail!("usage: goal-ledger <hook|mcp>"),
    }
}

fn db_path(default_db: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("GOAL_LEDGER_DB").filter(|path| !path.is_empty()) {
        return Ok(path.into());
    }
    if let Some(path) = default_db {
        return Ok(path.to_path_buf());
    }
    platform_default_db_path()
}

fn platform_default_db_path() -> Result<PathBuf> {
    if let Some(state_home) = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(ledger_path(state_home));
    }

    #[cfg(target_os = "windows")]
    {
        let home = std::env::home_dir();
        let legacy_path = home.as_deref().map(legacy_ledger_path);
        if let Some(path) = legacy_path.as_ref().filter(|path| path.exists()) {
            return Ok(path.clone());
        }
        let state_home = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                home.map(|path| path.join("AppData").join("Local"))
                    .filter(|path| path.is_absolute())
            })
            .ok_or_else(|| anyhow::anyhow!("set GOAL_LEDGER_DB to a local SQLite path"))?;
        Ok(ledger_path(state_home))
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::home_dir();
        let legacy_path = home.as_deref().map(legacy_ledger_path);
        if let Some(path) = legacy_path.as_ref().filter(|path| path.exists()) {
            return Ok(path.clone());
        }
        let state_home = home
            .map(|path| path.join("Library").join("Application Support"))
            .filter(|path| path.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("set GOAL_LEDGER_DB to a local SQLite path"))?;
        Ok(ledger_path(state_home))
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let state_home = std::env::home_dir()
            .map(|home| home.join(".local").join("state"))
            .filter(|path| path.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("set GOAL_LEDGER_DB to a local SQLite path"))?;
        Ok(ledger_path(state_home))
    }
}

fn ledger_path(state_home: PathBuf) -> PathBuf {
    state_home.join("goal-ledger").join("tasks.sqlite3")
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn legacy_ledger_path(home: &Path) -> PathBuf {
    home.join(".local")
        .join("state")
        .join("goal-ledger")
        .join("tasks.sqlite3")
}
