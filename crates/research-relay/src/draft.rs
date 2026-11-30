use crate::source;
use anyhow::{Context, Result, ensure};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub(crate) fn read(root: &Path, path: &str) -> Result<Vec<u8>> {
    ensure!(
        path.ends_with(".patch") && !path.contains(['!', '#', '\r', '\n']),
        "draft patch must be a project-relative .patch file"
    );
    let bytes = source::open(root, path)?;
    ensure!(
        bytes.len() <= 64 * 1024
            && std::str::from_utf8(&bytes).is_ok_and(|text| text.starts_with("diff --git ")),
        "draft patch must be a UTF-8 Git diff of at most 64 KiB"
    );
    Ok(bytes)
}

pub(crate) fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR");
    command
}

fn apply(mut command: Command, bytes: &[u8], check: bool) -> Result<()> {
    command.args([
        "-c",
        "apply.ignoreWhitespace=false",
        "apply",
        "--whitespace=error-all",
    ]);
    if check {
        command.arg("--check");
    }
    let mut child = command
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("start git apply")?;
    let sent = child.stdin.take().expect("piped stdin").write_all(bytes);
    ensure!(child.wait()?.success(), "Git rejected the draft patch");
    sent.context("send verified bytes to git apply")
}

pub(crate) fn check_root(root: &Path) -> Result<()> {
    let worktree = git(root)
        .args(["rev-parse", "--is-inside-work-tree", "--show-prefix"])
        .output()
        .context("locate the Git worktree")?;
    ensure!(
        worktree.status.success()
            && matches!(worktree.stdout.as_slice(), b"true\n\n" | b"true\r\n\r\n"),
        "select the root of the Git worktree"
    );
    Ok(())
}

pub(crate) fn check(root: &Path, bytes: &[u8], apply_to_worktree: bool) -> Result<()> {
    check_root(root)?;
    apply(git(root), bytes, true)?;
    if apply_to_worktree {
        apply(git(root), bytes, false)?;
    }
    Ok(())
}

pub(crate) fn apply_to_export(root: &Path, ceiling: &Path, bytes: &[u8]) -> Result<()> {
    let mut command = git(root);
    command.env("GIT_CEILING_DIRECTORIES", ceiling);
    apply(command, bytes, false)
}
