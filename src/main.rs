mod mcp;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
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
    let mut state = None;
    let mut project = None;
    while let Some(argument) = args.first().and_then(|arg| arg.to_str()) {
        let (flag, value) = match argument.split_once('=') {
            Some((flag, value)) => (flag, Some(OsString::from(value))),
            None => (argument, None),
        };
        let (option, target) = match flag {
            "--state-dir" => ("--state-dir", &mut state),
            "--project" => ("--project", &mut project),
            _ => break,
        };
        ensure!(target.is_none(), "{option} was supplied more than once");
        args.remove(0);
        let value = match value {
            Some(value) => value,
            None => {
                ensure!(!args.is_empty(), "{option} needs a path");
                args.remove(0)
            }
        };
        ensure!(!value.is_empty(), "{option} needs a path");
        *target = Some(PathBuf::from(value));
    }
    let explicit = state.is_some();
    let command = if args.is_empty() {
        "--help".into()
    } else {
        args.remove(0)
    };
    if command == "__exec" {
        ensure!(
            project.is_none(),
            "--project does not apply to Dispatcher workers"
        );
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
                "agent-toolkit [--state-dir PATH] [--project ROOT] COMMAND\n\n  dispatch  Queue and supervise authorized jobs\n  ledger    Run Goal Ledger hooks and its MCP server\n  lease     Create and manage expiring temporary directories\n  research  Store and retrieve research evidence\n  mcp       Serve the toolkit over stdio\n  platform  Show the operating system and state directory\n\nUse --project with research, mcp, or platform to select an isolated research store."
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
    if let Some(project) = project {
        return run_project(&state, &project, &command, args);
    }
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
            mcp::run(&state, None)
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

fn run_project(state: &Path, root: &Path, command: &OsStr, mut args: Vec<OsString>) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("resolve project root {}", root.display()))?;
    ensure!(root.is_dir(), "project root is not a directory");
    let key = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let state = state.join("projects").join(key);
    let db = state.join("research/evidence.sqlite3");
    match command.to_str() {
        Some("research") => {
            ensure!(
                !has_option(&args, "--db") && !has_option(&args, "--root"),
                "--project already selects --db and --root"
            );
            args.splice(
                0..0,
                [
                    "research-relay".into(),
                    "--db".into(),
                    db.into_os_string(),
                    "--root".into(),
                    root.into_os_string(),
                ],
            );
            research_relay::run(args)
        }
        Some("mcp") => {
            ensure!(args.is_empty(), "usage: agent-toolkit --project ROOT mcp");
            let directory =
                tempfile::tempdir().context("create the project reader profile directory")?;
            let reader = directory.path().join("reader.json");
            std::fs::write(
                &reader,
                serde_json::to_vec(&serde_json::json!({"db": db, "root": root}))?,
            )?;
            mcp::run(
                &state,
                Some(mcp::ProjectReader {
                    root: &root,
                    profile: &reader,
                }),
            )
        }
        Some("platform") => {
            ensure!(
                args.is_empty(),
                "usage: agent-toolkit --project ROOT platform"
            );
            println!(
                "{}",
                serde_json::json!({
                    "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
                    "state_dir": state, "project_root": root, "research_db": db
                })
            );
            Ok(())
        }
        _ => bail!("--project is available with research, mcp, and platform"),
    }
}
