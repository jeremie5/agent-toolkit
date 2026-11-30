use crate::{draft, source, worktree_patch};
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Child, ChildStderr, ChildStdout, Command};
use std::process::{ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "probe_windows.rs"]
mod windows;
#[cfg(windows)]
use windows::Runner;

const MAX_CHECK_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_BYTES: usize = 4096;
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LABEL_BYTES: usize = 64;
const MAX_WITNESS_BYTES: usize = 160;
const STDERR_TAIL_BYTES: usize = 1024;

#[derive(Args)]
pub(crate) struct Probe {
    /// Git revision to use as the baseline.
    #[arg(long)]
    base: String,
    /// Git revision to compare. Defaults to HEAD when no patch is supplied.
    #[arg(long, conflicts_with = "patch")]
    candidate: Option<String>,
    /// Project-relative unapplied patch to apply to the exported base.
    #[arg(long)]
    patch: Option<String>,
    /// Save the current working tree diff to a new project-relative patch and probe it.
    #[arg(long, conflicts_with_all = ["candidate", "patch"])]
    capture_patch: Option<PathBuf>,
    /// Competing patch on the same base that the check must reject.
    #[arg(long)]
    reject_patch: Option<String>,
    /// Project-relative script which emits one JSON observation.
    #[arg(long)]
    check: String,
    #[arg(long)]
    expect_base: String,
    #[arg(long)]
    expect_candidate: String,
    /// Absolute executable path. The check file is its sole argument.
    #[arg(long)]
    runner: PathBuf,
    /// Time limit for each execution of the check.
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=120))]
    timeout_seconds: u64,
    /// Shared time allowance across the base, candidate, and optional competing patch.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=360))]
    budget_seconds: Option<u64>,
    /// Save the detailed, source-pinnable receipt at a new project-relative file.
    #[arg(long)]
    receipt: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    observed: String,
    control: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    witness: Option<String>,
}

#[derive(Serialize)]
struct Unusable {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

impl From<&'static str> for Unusable {
    fn from(error: &'static str) -> Self {
        Self {
            error,
            detail: None,
        }
    }
}

impl Unusable {
    fn explain(error: &'static str, detail: &str) -> Self {
        Self {
            error,
            detail: Some(short_text(detail)),
        }
    }
}

type Leg = std::result::Result<Observation, Unusable>;

fn valid_label(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_LABEL_BYTES
        && !value.chars().any(char::is_control)
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn commit(root: &Path, revision: &str) -> Result<String> {
    let result = draft::git(root)
        .args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ])
        .output()
        .context("resolve Git revision")?;
    ensure!(
        result.status.success(),
        "could not resolve Git revision {revision}"
    );
    let oid = std::str::from_utf8(&result.stdout)?.trim();
    ensure!(
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid resolved commit ID"
    );
    Ok(oid.to_owned())
}

fn export(root: &Path, oid: &str, dest: &Path) -> Result<()> {
    fs::create_dir(dest)?;
    let mut process = draft::git(root)
        .args(["archive", "--format=tar", oid])
        .stdout(Stdio::piped())
        .spawn()
        .context("start git archive")?;
    let mut stream = process
        .stdout
        .take()
        .expect("piped stdout")
        .take(MAX_ARCHIVE_BYTES);
    let unpacked = tar::Archive::new(&mut stream).unpack(dest);
    if let Err(error) = unpacked {
        let _ = process.kill();
        process.wait()?;
        return Err(error).context("unpack Git snapshot within the 128 MiB limit");
    }
    // Drain padding so Git can finish even if the archive reader stopped at the end marker.
    let drained = std::io::copy(&mut stream, &mut std::io::sink());
    if drained.is_err() || stream.limit() == 0 {
        let _ = process.kill();
    }
    let status = process.wait()?;
    drained?;
    ensure!(
        stream.limit() != 0,
        "Git snapshot exceeds the 128 MiB limit"
    );
    ensure!(status.success(), "git archive failed for {oid}");
    Ok(())
}

fn short_text(text: &str) -> String {
    let mut result = String::new();
    for ch in text.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if result.len() + ch.len_utf8() > MAX_WITNESS_BYTES {
            break;
        }
        result.push(ch);
    }
    result
}

fn decode(bytes: &[u8]) -> Leg {
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err("output_limit".into());
    }
    let mut result: Observation = serde_json::from_slice(bytes)
        .map_err(|error| Unusable::explain("invalid_observation", &error.to_string()))?;
    if !valid_label(&result.observed) {
        return Err(Unusable::explain(
            "invalid_observation",
            "observed must contain 1 to 64 bytes and no control characters",
        ));
    }
    if let Some(witness) = &mut result.witness {
        *witness = short_text(witness);
    }
    Ok(result)
}

fn stderr_detail(mut pipe: impl Read) -> io::Result<Option<String>> {
    let mut tail = [0; STDERR_TAIL_BYTES];
    let mut chunk = [0; STDERR_TAIL_BYTES];
    let mut len: usize = 0;
    loop {
        let read = pipe.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        let keep = len.min(tail.len() - read);
        tail.copy_within(len - keep..len, 0);
        tail[keep..keep + read].copy_from_slice(&chunk[..read]);
        len = keep + read;
    }
    Ok(String::from_utf8_lossy(&tail[..len])
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(short_text))
}
#[cfg(unix)]
fn signal_runner_group(process: &Child) {
    if let Ok(group) = libc::pid_t::try_from(process.id()) {
        // The unreaped runner is the leader of the process group created for this check.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn poll_runner(process: &mut Child) -> io::Result<Option<ExitStatus>> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // Keep the leader unreaped until the owned process group has been signaled.
    let status = unsafe {
        libc::waitid(
            libc::P_PID,
            process.id() as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if status != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // With WNOHANG waitid leaves si_pid zero when no child exit was reported.
    if unsafe { info.assume_init().si_pid() } == 0 {
        return Ok(None);
    }
    signal_runner_group(process);
    process.wait().map(Some)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn poll_runner(process: &mut Child) -> io::Result<Option<ExitStatus>> {
    process.try_wait()
}

#[cfg(not(windows))]
struct Runner(Child);

#[cfg(not(windows))]
impl Runner {
    fn spawn(
        runner: &Path,
        script: &Path,
        tree: &Path,
    ) -> io::Result<(Self, ChildStdout, ChildStderr)> {
        let mut command = Command::new(runner);
        command
            .arg(script)
            .current_dir(tree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);
        let mut process = command.spawn()?;
        let stdout = process.stdout.take().expect("piped stdout");
        let stderr = process.stderr.take().expect("piped stderr");
        Ok((Self(process), stdout, stderr))
    }

    fn poll(&mut self) -> io::Result<Option<ExitStatus>> {
        poll_runner(&mut self.0)
    }

    fn stop(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        signal_runner_group(&self.0);
        let _ = self.0.kill();
        self.0.wait().map(|_| ())
    }
}

fn observe(runner: &Path, script: &Path, tree: &Path, deadline: Instant) -> Leg {
    let (mut process, pipe, stderr) = Runner::spawn(runner, script, tree)
        .map_err(|error| Unusable::explain("runner_failed", &error.to_string()))?;
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe
            .take((MAX_OUTPUT_BYTES + 1) as u64)
            .read_to_end(&mut bytes);
        let _ = send.send(result.map(|_| bytes));
    });
    let (send_detail, receive_detail) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send_detail.send(stderr_detail(stderr).ok().flatten());
    });
    loop {
        match process.poll() {
            Ok(Some(status)) => {
                let bytes = match receive
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(Ok(bytes)) => bytes,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        return Err("timeout".into());
                    }
                    _ => {
                        return Err("output_unavailable".into());
                    }
                };
                let detail = match receive_detail
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(detail) => detail,
                    Err(mpsc::RecvTimeoutError::Timeout) => return Err("timeout".into()),
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                };
                if status.success() || bytes.len() > MAX_OUTPUT_BYTES {
                    return decode(&bytes);
                }
                let detail = detail
                    .map(|line| format!("{status}. {line}"))
                    .unwrap_or_else(|| format!("runner exited with {status}"));
                return Err(Unusable::explain("runner_failed", &detail));
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(10)),
                );
            }
            Ok(None) => {
                process.stop().map_err(|error| {
                    Unusable::explain("runner_cleanup_failed", &error.to_string())
                })?;
                return Err("timeout".into());
            }
            Err(error) => {
                process.stop().map_err(|cleanup| {
                    Unusable::explain("runner_cleanup_failed", &cleanup.to_string())
                })?;
                return Err(Unusable::explain("runner_failed", &error.to_string()));
            }
        }
    }
}

fn verdict(
    base: &Leg,
    candidate: &Leg,
    expect_base: &str,
    expect_candidate: &str,
) -> (&'static str, &'static str) {
    let (Ok(base), Ok(candidate)) = (base, candidate) else {
        return ("inconclusive", "missing observation");
    };
    if !base.control || base.observed != expect_base {
        ("inconclusive", "base prediction or control did not hold")
    } else if !candidate.control {
        ("contradicted", "candidate control failed")
    } else if base.observed == candidate.observed {
        ("inconclusive", "observations did not differ")
    } else if candidate.observed == expect_candidate {
        ("supported", "predictions and controls matched")
    } else {
        ("contradicted", "candidate prediction did not hold")
    }
}

fn artifact_target(root: &Path, path: &Path, kind: &str) -> Result<PathBuf> {
    ensure!(relative(path), "{kind} path must be project-relative");
    let dest = root.join(path);
    let parent = dest
        .parent()
        .with_context(|| format!("missing {kind} parent"))?
        .canonicalize()?;
    ensure!(parent.starts_with(root), "{kind} path leaves the project");
    let dest = parent.join(
        dest.file_name()
            .with_context(|| format!("missing {kind} filename"))?,
    );
    ensure!(
        fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "{kind} must be a new file"
    );
    Ok(dest)
}

fn save_artifact(dest: &Path, contents: &[u8]) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(dest.parent().context("missing artifact parent")?)?;
    file.write_all(contents)?;
    file.persist_noclobber(dest)
        .with_context(|| format!("save {}", dest.display()))?;
    Ok(())
}

fn status(leg: &Leg) -> Value {
    match leg {
        Ok(report) => json!(report),
        Err(error) => json!(error),
    }
}

impl Probe {
    pub(crate) fn run(self, root: &Path) -> Result<()> {
        ensure!(
            valid_label(&self.expect_base)
                && valid_label(&self.expect_candidate)
                && self.expect_base != self.expect_candidate,
            "expected observations must be distinct nonempty labels of at most 64 bytes"
        );
        ensure!(
            self.runner.is_absolute() && self.runner.is_file(),
            "runner must be an absolute executable path"
        );
        let check = Path::new(&self.check);
        ensure!(
            relative(check) && !self.check.contains('!'),
            "check path must be project-relative"
        );
        let script = source::open(root, &self.check)?;
        ensure!(
            !script.is_empty() && script.len() <= MAX_CHECK_BYTES,
            "check must contain 1 to 65536 bytes"
        );
        let receipt = self
            .receipt
            .as_deref()
            .map(|path| artifact_target(root, path, "receipt"))
            .transpose()?;
        let capture = self
            .capture_patch
            .as_deref()
            .map(|path| {
                ensure!(
                    path.to_str().is_some_and(
                        |p| p.ends_with(".patch") && !p.contains(['!', '#', '\r', '\n'])
                    ),
                    "captured patch must be a project-relative .patch file"
                );
                artifact_target(root, path, "captured patch")
            })
            .transpose()?;
        ensure!(
            capture.is_none() || capture != receipt,
            "patch and receipt require different files"
        );
        draft::check_root(root)?;
        let base = commit(root, &self.base)?;
        let mut excluded = vec![check];
        for path in [&capture, &receipt].into_iter().flatten() {
            excluded.push(path.strip_prefix(root)?);
        }
        excluded.extend(self.reject_patch.as_deref().map(Path::new));
        let budget = self
            .budget_seconds
            .map(|seconds| Instant::now() + Duration::from_secs(seconds));
        let patch = if let Some(dest) = capture.as_deref() {
            let bytes = worktree_patch::capture(root, &base, &excluded)?;
            ensure!(!bytes.is_empty(), "working tree has no changes to compare");
            save_artifact(dest, &bytes)?;
            Some(bytes)
        } else {
            self.patch
                .as_deref()
                .map(|path| draft::read(root, path))
                .transpose()?
        };
        let rejected_patch = self
            .reject_patch
            .as_deref()
            .map(|path| draft::read(root, path))
            .transpose()?;
        let candidate = if patch.is_some() {
            base.clone()
        } else {
            let oid = commit(root, self.candidate.as_deref().unwrap_or("HEAD"))?;
            ensure!(oid != base, "base and candidate resolve to the same commit");
            oid
        };

        let basename = check.file_name().context("missing check filename")?;
        let timeout = Duration::from_secs(self.timeout_seconds);
        let compare = |oid: &str, patch: Option<&[u8]>| -> Result<Leg> {
            if budget.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(Err("timeout".into()));
            }
            let scratch = tempfile::Builder::new()
                .prefix(".toolkit-probe-")
                .tempdir_in(root)?;
            let tree = scratch.path().join("tree");
            export(root, oid, &tree)?;
            if let Some(patch) = patch {
                draft::apply_to_export(&tree, scratch.path(), patch)?;
            }
            let checks = scratch.path().join("check");
            fs::create_dir(&checks)?;
            let check = checks.join(basename);
            fs::write(&check, &script)?;
            let now = Instant::now();
            let per_leg_deadline = now + timeout;
            let deadline = budget.map_or(per_leg_deadline, |shared| shared.min(per_leg_deadline));
            let observation = if now < deadline {
                observe(&self.runner, &check, &tree, deadline)
            } else {
                Err("timeout".into())
            };
            scratch.close().context("retire probe scratch")?;
            Ok(observation)
        };
        let base_result = compare(&base, None)?;
        let candidate_result = compare(&candidate, patch.as_deref())?;
        let rejected_result = rejected_patch
            .as_deref()
            .map(|patch| compare(&base, Some(patch)))
            .transpose()?;
        let decision = verdict(
            &base_result,
            &candidate_result,
            &self.expect_base,
            &self.expect_candidate,
        );
        let (verdict, reason) = match (decision.0, rejected_result.as_ref()) {
            ("supported", Some(Ok(result))) if result.control => {
                if result.observed == self.expect_candidate {
                    ("inconclusive", "check accepted the competing patch")
                } else {
                    (
                        "supported",
                        "predictions matched and check rejected the competing patch",
                    )
                }
            }
            ("supported", Some(_)) => ("inconclusive", "competing patch or its control failed"),
            _ => decision,
        };
        let worktree_changed = capture.is_some()
            && Some(worktree_patch::capture(root, &base, &excluded)?.as_slice())
                != patch.as_deref();
        let (verdict, reason) = if worktree_changed {
            ("inconclusive", "working tree changed during comparison")
        } else {
            (verdict, reason)
        };
        let base_report = status(&base_result);
        let candidate_report = status(&candidate_result);
        let rejected_report = rejected_result.as_ref().map(status);
        if let Some(dest) = receipt {
            let mut proof = json!({
                "version":1, "base_commit":base, "candidate_commit":patch.is_none().then_some(candidate),
                "candidate_patch": self.patch.as_deref().map(Path::new).or(self.capture_patch.as_deref()),
                "candidate_patch_sha256":patch.as_deref().map(source::digest),
                "check":self.check, "check_sha256":source::digest(&script), "runner":self.runner,
                "platform":std::env::consts::OS, "architecture":std::env::consts::ARCH,
                "timeout_seconds":self.timeout_seconds,
                "expect_base":self.expect_base, "expect_candidate":self.expect_candidate,
                "base":base_report, "candidate":candidate_report, "verdict":verdict, "reason":reason,
            });
            if let Some(budget) = self.budget_seconds {
                proof["budget_seconds"] = json!(budget);
            }
            if worktree_changed {
                proof["worktree_changed"] = json!(true);
            }
            if let (Some(bytes), Some(report)) =
                (rejected_patch.as_deref(), rejected_report.as_ref())
            {
                proof["rejection"] = json!({"patch":self.reject_patch, "patch_sha256":source::digest(bytes), "result":report});
            }
            let mut bytes = serde_json::to_vec_pretty(&proof)?;
            bytes.push(b'\n');
            save_artifact(&dest, &bytes)?;
        }
        let mut summary = json!({"verdict":verdict, "reason":reason,
            "base":base_report, "candidate":candidate_report, "receipt":self.receipt});
        if let Some(report) = rejected_report {
            summary["rejection"] = report;
        }
        println!("{summary}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(observed: &str, control: bool) -> Leg {
        Ok(Observation {
            observed: observed.into(),
            control,
            witness: None,
        })
    }

    #[test]
    fn only_distinct_predicted_observations_with_controls_support_a_change() {
        let base = record("old", true);
        for (left, right, expected) in [
            (&base, record("new", true), "supported"),
            (&base, record("old", true), "inconclusive"),
            (&base, record("new", false), "contradicted"),
            (&base, record("different", true), "contradicted"),
            (&base, Err("timeout".into()), "inconclusive"),
            (&record("new", true), record("new", true), "inconclusive"),
            (&record("old", false), record("new", true), "inconclusive"),
        ] {
            assert_eq!(verdict(left, &right, "old", "new").0, expected);
        }
    }

    #[test]
    fn observations_require_one_bounded_record() {
        assert!(decode(br#"{"observed":"old","control":true}"#).is_ok());
        let invalid = decode(br#"{"observed":"old"}"#).err().unwrap();
        assert_eq!(invalid.error, "invalid_observation");
        assert!(invalid.detail.unwrap().contains("missing field `control`"));
        assert!(decode(b"{}\n{}").is_err());
        assert!(matches!(
            decode(&vec![b' '; MAX_OUTPUT_BYTES + 1]),
            Err(Unusable {
                error: "output_limit",
                detail: None
            })
        ));
    }

    #[test]
    fn diagnostic_drains_stderr_and_keeps_the_last_nonempty_line() {
        let mut stderr = vec![b'x'; 3 * STDERR_TAIL_BYTES];
        stderr.extend_from_slice(b"\nModuleNotFoundError: local_dependency\n\n");
        assert_eq!(
            stderr_detail(stderr.as_slice()).unwrap().as_deref(),
            Some("ModuleNotFoundError: local_dependency")
        );
    }
}
