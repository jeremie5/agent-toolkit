mod mcp;

use anyhow::{Context, Result, bail, ensure};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub(crate) fn state_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("AGENT_TOOLKIT_STATE_DIR").filter(|path| !path.is_empty())
    {
        return Ok(path.into());
    }
    if let Some(path) = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(path.join("agent-toolkit"));
    }
    #[cfg(target_os = "windows")]
    let directory = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let directory = std::env::home_dir().map(|path| path.join("Library/Application Support"));
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let directory = std::env::home_dir().map(|path| path.join(".local/state"));
    Ok(directory
        .context("set AGENT_TOOLKIT_STATE_DIR to a user-owned directory")?
        .join("agent-toolkit"))
}

fn has_option(args: &[OsString], name: &str) -> bool {
    args.iter().take_while(|arg| *arg != "--").any(|arg| {
        let arg = arg.to_string_lossy();
        arg == name
            || arg
                .strip_prefix(name)
                .is_some_and(|tail| tail.starts_with('='))
    })
}

fn with_state(
    name: &str,
    mut args: Vec<OsString>,
    path: &Path,
    env: &str,
    explicit: bool,
) -> Vec<OsString> {
    if !has_option(&args, "--state-dir") && (explicit || std::env::var_os(env).is_none()) {
        args.splice(
            0..0,
            [OsString::from("--state-dir"), path.as_os_str().to_owned()],
        );
    }
    args.insert(0, name.into());
    args
}

fn main() -> Result<()> {
    let mut args = std::env::args_os();
    let executable = args.next().unwrap_or_else(|| "agent-toolkit".into());
    let mut args: Vec<OsString> = args.collect();
    let mut explicit = false;
    let mut state = None;
    if args.first().is_some_and(|arg| arg == "--state-dir") {
        ensure!(args.len() >= 2, "--state-dir needs a path");
        args.remove(0);
        let path = args.remove(0);
        ensure!(!path.is_empty(), "--state-dir needs a path");
        state = Some(PathBuf::from(path));
        explicit = true;
    } else if let Some(path) = args
        .first()
        .and_then(|arg| arg.to_str())
        .and_then(|arg| arg.strip_prefix("--state-dir="))
    {
        ensure!(!path.is_empty(), "--state-dir needs a path");
        state = Some(PathBuf::from(path));
        args.remove(0);
        explicit = true;
    }
    let command = if args.is_empty() {
        "--help".into()
    } else {
        args.remove(0)
    };
    if command == "__exec" {
        // systemd invokes the current executable with the dispatcher's exact state path.
        args.insert(0, command);
        if let Some(path) = state {
            args.splice(0..0, [OsString::from("--state-dir"), path.into_os_string()]);
        }
        args.insert(0, executable);
        return agent_dispatcher::run(args);
    }
    match command.to_str() {
        Some("--help" | "-h" | "help") => {
            println!(
                "agent-toolkit [--state-dir PATH] COMMAND\n\n  dispatch  Queue and supervise authorized jobs\n  ledger    Run Goal Ledger hooks and its MCP server\n  lease     Create and manage expiring temporary directories\n  research  Store and retrieve research evidence\n  mcp       Serve the toolkit over stdio\n  platform  Show the operating system and state directory"
            );
            return Ok(());
        }
        Some("--version" | "-V") => {
            println!("agent-toolkit {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    let state = match state {
        Some(path) => path,
        None => state_dir()?,
    };
    let state = if state.is_absolute() {
        state
    } else {
        std::env::current_dir()?.join(state)
    };
    match command.to_str() {
        Some("dispatch") => agent_dispatcher::run(with_state(
            "agent-dispatcher",
            args,
            &state.join("dispatcher"),
            "AGENT_DISPATCHER_STATE_DIR",
            explicit,
        )),
        Some("lease") => tmp_ttl::run(with_state(
            "tmp-ttl",
            args,
            &state.join("leases"),
            "TMP_TTL_STATE_DIR",
            explicit,
        )),
        Some("ledger") => {
            args.insert(0, OsStr::new("goal-ledger").into());
            goal_ledger::run_at(args, Some(state.join("ledger/tasks.sqlite3")))
        }
        Some("research") => {
            if !has_option(&args, "--db")
                && (explicit || std::env::var_os("RESEARCH_RELAY_DB").is_none())
            {
                args.splice(
                    0..0,
                    [
                        OsString::from("--db"),
                        state.join("research/evidence.sqlite3").into_os_string(),
                    ],
                );
            }
            args.insert(0, "research-relay".into());
            research_relay::run(args)
        }
        Some("mcp") => {
            ensure!(
                args.is_empty(),
                "usage: agent-toolkit [--state-dir PATH] mcp"
            );
            mcp::run(&state)
        }
        Some("platform") => {
            ensure!(args.is_empty(), "usage: agent-toolkit platform");
            println!(
                "{}",
                serde_json::json!({"os": std::env::consts::OS, "arch": std::env::consts::ARCH, "state_dir": state})
            );
            Ok(())
        }
        _ => bail!("unknown command {:?}; see agent-toolkit --help", command),
    }
}
