use crate::draft;
use anyhow::{Context, Result, ensure};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use tempfile::Builder;

const MAX_PATCH_BYTES: usize = 64 * 1024;
const MAX_STAGE_BYTES: u64 = 128 * 1024 * 1024;
const SCRATCH_PREFIX: &str = ".toolkit-probe-";
const SCRATCH_EXCLUDE: &str = ":(exclude,top,glob).toolkit-probe-*";
const SCRATCH_DESCENDANT_EXCLUDE: &str = ":(exclude,top,glob).toolkit-probe-*/**";

/// Capture the current worktree against a resolved commit without changing the
/// repository's real index or object database.
pub(crate) fn capture(root: &Path, base: &str, exclude: &[&Path]) -> Result<Vec<u8>> {
    draft::check_root(root)?;
    validate_base(root, base)?;
    for path in exclude {
        ensure!(
            is_relative_path(path),
            "excluded path must be project-relative"
        );
    }

    let scratch = Builder::new()
        .prefix(SCRATCH_PREFIX)
        .tempdir_in(root)
        .context("create worktree patch scratch")?;
    let scratch_index = scratch.path().join("index");
    let scratch_objects = scratch.path().join("objects");
    fs::create_dir_all(scratch_objects.join("info"))?;

    let real_index = git_path(root, "index")?;
    let real_objects = git_path(root, "objects")?;
    write_alternate(&scratch_objects, &real_objects)?;

    match fs::metadata(&real_index) {
        Ok(metadata) => {
            ensure!(metadata.is_file(), "Git index is not a regular file");
            fs::copy(&real_index, &scratch_index).context("copy the read-only Git index")?;
            make_writable(&scratch_index)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            run_git(
                scratch_git(root, &scratch_index, &scratch_objects).args(["read-tree", "HEAD"]),
                "initialize scratch index from HEAD",
            )?;
        }
        Err(error) => return Err(error).context("inspect the Git index"),
    }

    let unmerged = run_git(
        scratch_git(root, &scratch_index, &scratch_objects).args(["ls-files", "--unmerged", "-z"]),
        "inspect unmerged index entries",
    )?;
    ensure!(
        unmerged.stdout.is_empty(),
        "cannot capture a worktree with unresolved index entries"
    );

    let tracked = run_git(
        scratch_git(root, &scratch_index, &scratch_objects).args([
            "diff-files",
            "--name-only",
            "-z",
        ]),
        "list tracked worktree changes",
    )?;
    let tracked_paths = filtered_paths(&tracked.stdout, exclude)?;
    let untracked = run_git(
        scratch_git(root, &scratch_index, &scratch_objects).args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ]),
        "list unignored untracked paths",
    )?;
    let untracked_paths = filtered_paths(&untracked.stdout, exclude)?;
    check_staged_paths(
        root,
        &scratch_index,
        &scratch_objects,
        &tracked_paths,
        &untracked_paths,
    )?;

    if !tracked_paths.is_empty() {
        let pathspecs = scratch.path().join("tracked-pathspecs");
        write_pathspecs(&pathspecs, &tracked_paths)?;
        add_paths(root, &scratch_index, &scratch_objects, &pathspecs, true)?;
    }
    if !untracked_paths.is_empty() {
        let pathspecs = scratch.path().join("untracked-pathspecs");
        write_pathspecs(&pathspecs, &untracked_paths)?;
        add_paths(root, &scratch_index, &scratch_objects, &pathspecs, false)?;
    }

    let mut diff = scratch_git(root, &scratch_index, &scratch_objects);
    diff.args([
        "diff",
        "--cached",
        "--binary",
        "--full-index",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-renames",
        base,
        "--",
        ".",
    ]);
    for path in exclude {
        diff.arg(exclude_pathspec(path));
    }
    diff.arg(SCRATCH_EXCLUDE);
    diff.arg(SCRATCH_DESCENDANT_EXCLUDE);
    let patch = run_git_limited(
        diff,
        "diff the scratch index against the pinned base",
        MAX_PATCH_BYTES,
    )?;
    ensure!(
        patch.len() <= MAX_PATCH_BYTES,
        "draft patch must be a UTF-8 Git diff of at most 64 KiB"
    );
    ensure!(
        patch.is_empty()
            || std::str::from_utf8(&patch).is_ok_and(|text| text.starts_with("diff --git ")),
        "draft patch must be a UTF-8 Git diff of at most 64 KiB"
    );
    Ok(patch)
}

fn validate_base(root: &Path, base: &str) -> Result<()> {
    ensure!(
        matches!(base.len(), 40 | 64) && base.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "base must be a resolved Git commit ID"
    );
    let revision = format!("{base}^{{commit}}");
    let resolved = run_git(
        plain_git(root)
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(revision),
        "verify the pinned base commit",
    )?;
    let resolved = trim_line(&resolved.stdout)?;
    ensure!(
        resolved == base.as_bytes(),
        "base is not a resolved Git commit ID"
    );
    Ok(())
}

fn plain_git(root: &Path) -> Command {
    let mut command = draft::git(root);
    command
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0");
    command
}

fn scratch_git(root: &Path, index: &Path, objects: &Path) -> Command {
    let mut command = plain_git(root);
    command
        .env("GIT_INDEX_FILE", index)
        .env("GIT_OBJECT_DIRECTORY", objects)
        .arg("-c")
        .arg("core.splitIndex=false")
        .arg("-c")
        .arg("core.untrackedCache=false")
        .arg("-c")
        .arg("core.fsmonitor=false");
    command
}

fn run_git(command: &mut Command, operation: &str) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("run Git to {operation}"))?;
    ensure!(
        output.status.success(),
        "Git failed to {operation}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

fn git_path(root: &Path, name: &str) -> Result<PathBuf> {
    let output = run_git(
        plain_git(root).args(["rev-parse", "--path-format=absolute", "--git-path", name]),
        "locate repository metadata",
    )?;
    let bytes = trim_line(&output.stdout)?;
    let path = path_from_bytes(bytes)?;
    ensure!(
        path.is_absolute(),
        "Git returned a non-absolute metadata path"
    );
    Ok(path)
}

fn trim_line(bytes: &[u8]) -> Result<&[u8]> {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    ensure!(
        !bytes.contains(&b'\n') && !bytes.contains(&b'\r') && !bytes.contains(&0),
        "Git returned an invalid metadata path"
    );
    Ok(bytes)
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> Result<PathBuf> {
    Ok(PathBuf::from(std::str::from_utf8(bytes)?.to_owned()))
}

fn write_alternate(scratch_objects: &Path, real_objects: &Path) -> Result<()> {
    let bytes = path_bytes(real_objects)?;
    ensure!(
        !bytes.contains(&b'\n') && !bytes.contains(&b'\r') && !bytes.contains(&0),
        "Git object path cannot be represented as an alternate"
    );
    let mut alternates = bytes;
    alternates.push(b'\n');
    fs::write(scratch_objects.join("info/alternates"), alternates)
        .context("write the read-only object alternate")
}

#[cfg(unix)]
fn make_writable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::metadata(path)?;
    let mut permissions = metadata.permissions();
    if permissions.mode() & 0o200 == 0 {
        permissions.set_mode(permissions.mode() | 0o200);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_writable(path: &Path) -> Result<()> {
    let metadata = fs::metadata(path)?;
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Ok(path.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Result<Vec<u8>> {
    Ok(path
        .to_str()
        .context("Git object path is not valid UTF-8")?
        .as_bytes()
        .to_vec())
}

fn is_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn filtered_paths(bytes: &[u8], exclude: &[&Path]) -> Result<Vec<PathBuf>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(
        bytes.last() == Some(&0),
        "Git returned an invalid NUL path list"
    );
    let mut paths = Vec::new();
    for path in bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = path_from_bytes(path)?;
        ensure!(is_relative_path(&path), "Git returned a non-project path");
        if excluded(&path, exclude) {
            continue;
        }
        paths.push(path);
    }
    Ok(paths)
}

fn excluded(path: &Path, exclude: &[&Path]) -> bool {
    let reserved = path.components().next().is_some_and(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .starts_with(SCRATCH_PREFIX)
    });
    reserved || exclude.iter().any(|excluded| path.starts_with(excluded))
}

fn write_pathspecs(file_path: &Path, paths: &[PathBuf]) -> Result<()> {
    let mut file = fs::File::create(file_path)?;
    for path in paths {
        file.write_all(&path_bytes(path)?)?;
        file.write_all(&[0])?;
    }
    Ok(())
}

fn check_staged_paths(
    root: &Path,
    index: &Path,
    objects: &Path,
    tracked: &[PathBuf],
    untracked: &[PathBuf],
) -> Result<()> {
    let mut total = 0u64;
    for path in tracked {
        let metadata = match fs::symlink_metadata(root.join(path)) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        };
        if metadata.file_type().is_file() {
            add_file_size(&mut total, metadata.len())?;
        } else if metadata.file_type().is_dir() {
            ensure!(
                is_gitlink(root, index, objects, path)?,
                "refusing to recurse into a tracked directory during patch capture"
            );
        } else if !metadata.file_type().is_symlink() {
            anyhow::bail!("unsupported worktree file type during patch capture");
        }
    }
    for path in untracked {
        ensure!(
            !has_nested_git_worktree(root, path),
            "refusing to stage an untracked path inside a nested Git worktree"
        );
        let metadata = fs::symlink_metadata(root.join(path))
            .with_context(|| format!("inspect untracked path {}", path.display()))?;
        ensure!(
            !metadata.file_type().is_dir(),
            "refusing to stage an untracked directory during patch capture"
        );
        if metadata.file_type().is_file() {
            add_file_size(&mut total, metadata.len())?;
        } else if !metadata.file_type().is_symlink() {
            anyhow::bail!("unsupported untracked file type during patch capture");
        }
    }
    Ok(())
}

fn add_file_size(total: &mut u64, size: u64) -> Result<()> {
    *total = total
        .checked_add(size)
        .context("worktree staging size overflow")?;
    ensure!(
        *total <= MAX_STAGE_BYTES,
        "worktree patch capture exceeds the 128 MiB staging limit"
    );
    Ok(())
}

fn is_gitlink(root: &Path, index: &Path, objects: &Path, path: &Path) -> Result<bool> {
    let mut command = scratch_git(root, index, objects);
    command
        .arg("--literal-pathspecs")
        .args(["ls-files", "--stage", "-z", "--"])
        .arg(path);
    let output = run_git(&mut command, "inspect a tracked directory entry")?;
    let expected_path = path_bytes(path)?;
    for entry in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let (metadata, name_with_tab) = entry.split_at(tab);
        let name = &name_with_tab[1..];
        if name == expected_path && metadata.starts_with(b"160000 ") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_nested_git_worktree(root: &Path, path: &Path) -> bool {
    let mut current = root.join(path).parent().map(Path::to_path_buf);
    while let Some(directory) = current {
        if directory == root {
            break;
        }
        if directory.join(".git").exists() {
            return true;
        }
        current = directory.parent().map(Path::to_path_buf);
    }
    false
}

fn add_paths(
    root: &Path,
    index: &Path,
    objects: &Path,
    pathspecs: &Path,
    update: bool,
) -> Result<()> {
    let mut command = scratch_git(root, index, objects);
    command.arg("--literal-pathspecs").arg("add");
    if update {
        command.arg("--update");
    }
    command
        .arg("--pathspec-file-nul")
        .arg(pathspec_file_arg(pathspecs));
    run_git(&mut command, "stage worktree paths in the scratch index")?;
    Ok(())
}

fn pathspec_file_arg(path: &Path) -> OsString {
    let mut argument = OsString::from("--pathspec-from-file=");
    argument.push(path.as_os_str());
    argument
}

fn run_git_limited(mut command: Command, operation: &str, limit: usize) -> Result<Vec<u8>> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("start Git to {operation}"))?;
    let stdout = child.stdout.take().expect("piped Git stdout");
    let stderr = child.stderr.take().expect("piped Git stderr");
    let stderr_reader = thread::spawn(move || read_tail(stderr, 4096));
    let mut bytes = Vec::with_capacity(limit.min(8192));
    let read_result = stdout.take((limit + 1) as u64).read_to_end(&mut bytes);
    if let Err(error) = read_result {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_reader.join();
        return Err(error).with_context(|| format!("read Git output to {operation}"));
    }
    if bytes.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_reader.join();
        anyhow::bail!("draft patch must be a UTF-8 Git diff of at most 64 KiB");
    }
    let status = child
        .wait()
        .with_context(|| format!("wait for Git to {operation}"))?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("read Git error output"))??;
    ensure!(
        status.success(),
        "Git failed to {operation}: {}",
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(bytes)
}

fn read_tail(mut reader: impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::collections::VecDeque;
    let mut tail = VecDeque::with_capacity(limit);
    let mut buffer = [0; 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        for byte in &buffer[..count] {
            if tail.len() == limit {
                tail.pop_front();
            }
            tail.push_back(*byte);
        }
    }
    Ok(tail.into_iter().collect())
}

fn exclude_pathspec(path: &Path) -> OsString {
    let mut argument = OsString::from(":(exclude,top,literal)");
    let mut first = true;
    for component in path.components() {
        if !first {
            argument.push("/");
        }
        argument.push(component.as_os_str());
        first = false;
    }
    argument
}
