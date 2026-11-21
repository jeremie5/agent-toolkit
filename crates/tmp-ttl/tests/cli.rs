#![cfg(target_os = "linux")]

use serde_json::Value;
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn binary() -> &'static OsStr {
    OsStr::new(env!("CARGO_BIN_EXE_tmp-ttl"))
}

fn run<I, S>(state: &Path, args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(binary())
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .output()
        .expect("run tmp-ttl")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "expected success, got {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn json(output: &Output) -> Value {
    assert_success(output);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "expected JSON stdout ({error})\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn json_even_on_failure(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "expected JSON stdout ({error})\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn printed_path(output: &Output) -> PathBuf {
    assert_success(output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 1, "create output must be one line");
    let path = PathBuf::from(stdout.trim());
    assert!(
        path.is_absolute(),
        "create output must be absolute: {path:?}"
    );
    path
}

fn temp_root(temp: &TempDir) -> PathBuf {
    // allow-root intentionally rejects broad paths. Keeping the root below two
    // fixture components also makes every test exercise that guard honestly.
    let root = temp.path().join("fixtures").join("container");
    fs::create_dir_all(&root).expect("create fixture root");
    root
}

fn child_dir(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    fs::create_dir_all(&path).expect("create fixture directory");
    path
}

fn allow_root(state: &Path, root: &Path) {
    let output = run(
        state,
        vec![OsString::from("allow-root"), root.as_os_str().to_owned()],
    );
    assert_success(&output);
}

fn register(state: &Path, path: &Path, ttl: &str) -> Output {
    run(
        state,
        vec![
            OsString::from("register"),
            path.as_os_str().to_owned(),
            OsString::from("--ttl"),
            OsString::from(ttl),
        ],
    )
}

fn list(state: &Path) -> Value {
    json(&run(state, ["list"]))
}

fn path_in_entry(entry: &Value) -> &str {
    entry
        .get("path")
        .and_then(Value::as_str)
        .expect("registry entry path")
}

fn expires_at(entry: &Value) -> u64 {
    entry
        .get("expires_at")
        .and_then(Value::as_u64)
        .expect("numeric registry expiry")
}

fn report_status<'a>(report: &'a Value, path: &Path) -> &'a str {
    let report = report.as_array().expect("sweep JSON array");
    let item = report
        .iter()
        .find(|item| path_in_entry(item) == path.to_string_lossy())
        .unwrap_or_else(|| panic!("sweep report did not contain {path:?}: {report:?}"));
    item.get("status")
        .and_then(Value::as_str)
        .expect("sweep status")
}

#[test]
fn create_prints_unique_absolute_directories_and_registers_them() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");

    let first = printed_path(&run(&state, ["create", "scratch", "--ttl", "1h"]));
    let second = printed_path(&run(&state, ["create", "scratch", "--ttl", "1h"]));

    assert_ne!(first, second, "create must produce unique directories");
    assert!(first.is_dir());
    assert!(second.is_dir());
    assert!(first.starts_with(state.join("workspaces")));
    assert!(second.starts_with(state.join("workspaces")));

    let entries = list(&state);
    let entries = entries.as_array().expect("list JSON array");
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| path_in_entry(entry) == first.to_string_lossy())
    );
    assert!(
        entries
            .iter()
            .any(|entry| path_in_entry(entry) == second.to_string_lossy())
    );

    let explicit_parent = child_dir(temp.path(), "explicit-parent");
    allow_root(&state, &explicit_parent);
    let explicit = printed_path(&run(
        &state,
        vec![
            OsString::from("create"),
            OsString::from("named"),
            OsString::from("--ttl"),
            OsString::from("1h"),
            OsString::from("--parent"),
            explicit_parent.as_os_str().to_owned(),
        ],
    ));
    assert!(explicit.starts_with(&explicit_parent));
    assert!(explicit.is_dir());
    assert_eq!(list(&state).as_array().unwrap().len(), 3);
}

#[test]
fn allow_root_enrolls_a_container_but_the_root_itself_cannot_be_registered() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);

    assert_eq!(list(&state).as_array().unwrap().len(), 0);
    let root_registration = register(&state, &root, "1h");
    assert!(!root_registration.status.success());

    let child = child_dir(&root, "child");
    let registered = register(&state, &child, "1h");
    assert_success(&registered);
    let entry = json(&registered);
    assert_eq!(path_in_entry(&entry), child.to_string_lossy());
    assert_eq!(list(&state).as_array().unwrap().len(), 1);
}

#[test]
fn register_and_list_persist_the_same_entry_across_cli_restarts() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "persistent");

    let registered = json(&register(&state, &path, "1h"));
    let expires = expires_at(&registered);

    // Each invocation opens and closes the registry, so this list is a fresh
    // process read rather than an in-process cache check.
    let after_restart = list(&state);
    let entries = after_restart.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(path_in_entry(&entries[0]), path.to_string_lossy());
    assert_eq!(expires_at(&entries[0]), expires);
}

#[test]
fn concurrent_registrations_are_serialized_without_losing_records() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);

    let mut handles = Vec::new();
    for index in 0..12u32 {
        let state = state.clone();
        let path = child_dir(&root, &format!("parallel-{index}"));
        handles.push(thread::spawn(move || register(&state, &path, "1h")));
    }

    for handle in handles {
        let output = handle.join().expect("registration thread");
        assert_success(&output);
    }

    let entries = list(&state);
    let entries = entries.as_array().expect("list JSON array");
    assert_eq!(entries.len(), 12);
    for index in 0..12u32 {
        let path = root.join(format!("parallel-{index}"));
        assert!(
            entries
                .iter()
                .any(|entry| path_in_entry(entry) == path.to_string_lossy())
        );
    }
}

#[test]
fn overlapping_registrations_are_rejected_in_both_directions() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);

    let parent = child_dir(&root, "parent");
    let child = child_dir(&parent, "child");
    assert_success(&register(&state, &parent, "1h"));

    let nested = register(&state, &child, "1h");
    assert!(
        !nested.status.success(),
        "child lease must overlap parent lease"
    );
    assert_eq!(list(&state).as_array().unwrap().len(), 1);

    assert_success(&run(
        &state,
        vec![OsString::from("forget"), parent.as_os_str().to_owned()],
    ));
    assert_success(&register(&state, &child, "1h"));

    let enclosing = register(&state, &parent, "1h");
    assert!(
        !enclosing.status.success(),
        "parent lease must overlap child lease"
    );
    let entries = list(&state);
    assert_eq!(entries.as_array().unwrap().len(), 1);
    assert_eq!(path_in_entry(&entries[0]), child.to_string_lossy());
}

#[test]
fn expired_entries_support_dry_run_then_are_deleted_by_sweep() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "expires");
    assert_success(&register(&state, &path, "1s"));
    thread::sleep(Duration::from_secs(2));

    let dry_run = run(&state, ["sweep", "--dry-run"]);
    let dry_report = json(&dry_run);
    assert_eq!(report_status(&dry_report, &path), "would-delete");
    assert!(path.is_dir(), "dry-run must not remove the directory");
    assert_eq!(list(&state).as_array().unwrap().len(), 1);

    let sweep = run(&state, ["sweep"]);
    let report = json(&sweep);
    assert_eq!(report_status(&report, &path), "deleted");
    assert!(!path.exists());
    assert!(list(&state).as_array().unwrap().is_empty());
}

#[test]
fn renew_extends_a_lease_and_forget_only_cancels_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "renewable");
    assert_success(&register(&state, &path, "1h"));
    let before = list(&state).as_array().unwrap()[0].clone();

    assert_success(&run(
        &state,
        vec![
            OsString::from("renew"),
            path.as_os_str().to_owned(),
            OsString::from("--ttl"),
            OsString::from("2h"),
        ],
    ));
    let after = list(&state).as_array().unwrap()[0].clone();
    assert!(expires_at(&after) > expires_at(&before));

    let not_due = json(&run(&state, ["sweep"]));
    assert!(not_due.as_array().unwrap().is_empty());
    assert!(path.is_dir());

    assert_success(&run(
        &state,
        vec![OsString::from("forget"), path.as_os_str().to_owned()],
    ));
    assert!(path.is_dir(), "forget must not delete the directory");
    assert!(!path.join(".tmp-ttl-lease").exists());
    assert!(list(&state).as_array().unwrap().is_empty());
}

#[test]
fn renew_refuses_an_expired_lease() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "expired-renew");
    assert_success(&register(&state, &path, "1s"));
    thread::sleep(Duration::from_secs(2));

    let output = run(
        &state,
        vec![
            OsString::from("renew"),
            path.as_os_str().to_owned(),
            OsString::from("--ttl"),
            OsString::from("2h"),
        ],
    );
    assert!(!output.status.success());
    assert!(path.is_dir());
    assert_eq!(list(&state).as_array().unwrap().len(), 1);
}

#[test]
fn sweep_blocks_replaced_directories_without_touching_the_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "replace-me");
    assert_success(&register(&state, &path, "1s"));
    thread::sleep(Duration::from_secs(2));

    let saved_original = root.join("saved-original");
    fs::rename(&path, &saved_original).expect("move original directory");
    fs::create_dir(&path).expect("create replacement directory");
    fs::write(path.join("replacement.txt"), b"replacement").expect("write replacement");

    let sweep = run(&state, ["sweep"]);
    assert!(!sweep.status.success(), "blocked sweep must signal failure");
    let report = json_even_on_failure(&sweep);
    assert_eq!(report_status(&report, &path), "blocked");
    assert!(path.join("replacement.txt").is_file());
    assert!(saved_original.is_dir());
    let entries = list(&state);
    assert_eq!(entries.as_array().unwrap().len(), 1);
    assert!(
        entries[0]
            .get("last_error")
            .is_some_and(|error| !error.is_null())
    );
}

#[cfg(unix)]
#[test]
fn sweep_removes_interior_symlinks_without_following_them() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "symlink-container");
    let outside = child_dir(temp.path(), "outside");
    fs::write(outside.join("keep.txt"), b"keep").expect("write outside fixture");
    symlink(&outside, path.join("outside-link")).expect("create interior symlink");
    assert_success(&register(&state, &path, "1s"));
    thread::sleep(Duration::from_secs(2));

    let report = json(&run(&state, ["sweep"]));
    assert_eq!(report_status(&report, &path), "deleted");
    assert!(!path.exists());
    assert!(outside.join("keep.txt").is_file());
}

#[cfg(unix)]
#[test]
fn register_rejects_symlink_ancestors() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let real = child_dir(&root, "real");
    let target = child_dir(&real, "target");
    let alias = root.join("alias");
    symlink(&real, &alias).expect("create ancestor symlink");

    let output = register(&state, &alias.join("target"), "1h");
    assert!(!output.status.success());
    assert!(target.is_dir());
    assert!(list(&state).as_array().unwrap().is_empty());
}

#[test]
fn invalid_ttls_and_ttl_overflow_are_rejected_without_registration() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "invalid-ttl");

    for ttl in ["", "1", "0s", "-1s", "1x", "18446744073709551615d"] {
        let output = register(&state, &path, ttl);
        assert!(!output.status.success(), "TTL {ttl:?} should be rejected");
    }
    assert!(list(&state).as_array().unwrap().is_empty());
}

#[test]
fn register_rejects_missing_non_directories_and_repository_roots() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);

    let missing = root.join("missing");
    assert!(!register(&state, &missing, "1h").status.success());

    let file = root.join("file");
    fs::write(&file, b"not a directory").unwrap();
    assert!(!register(&state, &file, "1h").status.success());

    let repo = child_dir(&root, "repo");
    fs::create_dir(repo.join(".git")).unwrap();
    assert!(!register(&state, &repo, "1h").status.success());
    assert!(list(&state).as_array().unwrap().is_empty());
}

#[test]
fn corrupted_registry_fails_closed_before_sweep_can_delete_anything() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "corrupted-state");
    assert_success(&register(&state, &path, "1s"));
    thread::sleep(Duration::from_secs(2));
    fs::write(state.join("registry.json"), b"{ this is not valid JSON").expect("corrupt registry");

    let sweep = run(&state, ["sweep"]);
    assert!(!sweep.status.success());
    assert!(String::from_utf8_lossy(&sweep.stderr).contains("invalid registry"));
    assert!(path.is_dir(), "invalid state must fail closed");
}

struct DaemonGuard(Child);

impl DaemonGuard {
    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.0.try_wait()
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn daemon_sweeps_expired_entries_and_preserves_an_explicit_quarantine() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let root = temp_root(&temp);
    allow_root(&state, &root);
    let path = child_dir(&root, "daemon-expiry");
    assert_success(&register(&state, &path, "1s"));
    let preserved = child_dir(&root, "daemon-preserved");
    fs::write(preserved.join("evidence"), b"retain this").unwrap();
    assert_success(&register(&state, &preserved, "1s"));
    let registry_path = state.join("registry.json");
    let mut registry: Value = serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
    let entry = registry["entries"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["path"].as_str() == preserved.to_str())
        .unwrap();
    let quarantine = root.join(format!(
        ".tmp-ttl-deleting-{}",
        entry["token"].as_str().unwrap()
    ));
    fs::rename(&preserved, &quarantine).unwrap();
    entry["cleanup_path"] = serde_json::json!(quarantine);
    fs::write(&registry_path, serde_json::to_vec(&registry).unwrap()).unwrap();

    let child = Command::new(binary())
        .arg("--state-dir")
        .arg(&state)
        .args(["daemon", "--interval", "1", "--hold-quarantine"])
        .arg(&quarantine)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start tmp-ttl daemon");
    let mut daemon = DaemonGuard(child);
    let timeout = Instant::now() + Duration::from_secs(8);
    // The directory moves to quarantine before the daemon publishes lease removal.
    while Instant::now() < timeout
        && list(&state)
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"].as_str() == path.to_str())
    {
        if let Some(status) = daemon.try_wait().expect("poll daemon") {
            panic!("daemon exited before cleanup: {status}");
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !path.exists(),
        "daemon did not remove the expired directory"
    );
    assert_eq!(
        fs::read(quarantine.join("evidence")).unwrap(),
        b"retain this"
    );
    let entries = list(&state);
    let entries = entries.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["cleanup_path"].as_str(), quarantine.to_str());
}
