#![cfg(target_os = "linux")]

use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

fn cli(state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tmp-ttl"))
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .output()
        .unwrap()
}
fn fixture() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
    let temp = tempfile::Builder::new()
        .prefix("tmp-ttl-recovery-")
        .tempdir()
        .unwrap();
    let state = temp.path().join("state");
    let output = cli(&state, &["create", "recovery", "--ttl", "1d"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    (temp, state, path)
}
fn expire(state: &Path) -> Value {
    let registry = state.join("registry.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    value["entries"][0]["expires_at"] = 0.into();
    fs::write(registry, serde_json::to_vec(&value).unwrap()).unwrap();
    value
}
#[test]
fn resumes_journaled_rename_after_restart() {
    let (_temp, state, path) = fixture();
    fs::write(path.join("scratch"), "disposable").unwrap();
    let mut value = expire(&state);
    let quarantine = path.with_file_name(format!(
        ".tmp-ttl-deleting-{}",
        value["entries"][0]["token"].as_str().unwrap()
    ));
    value["entries"][0]["cleanup_path"] = quarantine.to_str().unwrap().into();
    fs::write(
        state.join("registry.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
    fs::rename(&path, &quarantine).unwrap();
    // A new folder at the original name must survive recovery.
    fs::create_dir(&path).unwrap();
    fs::write(path.join("keep"), "permanent").unwrap();
    let output = cli(&state, &["sweep"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!quarantine.exists());
    assert_eq!(fs::read_to_string(path.join("keep")).unwrap(), "permanent");
}
#[test]
fn permission_failure_retains_lease_and_retries() {
    let (_temp, state, path) = fixture();
    let locked = path.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("scratch"), "disposable").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let value = expire(&state);
    let quarantine = path.with_file_name(format!(
        ".tmp-ttl-deleting-{}",
        value["entries"][0]["token"].as_str().unwrap()
    ));
    let output = cli(&state, &["sweep"]);
    // Restore before assertions so even a failed test leaves no permission-blocked fixture.
    let actual_locked = if quarantine.exists() {
        quarantine.join("locked")
    } else {
        locked
    };
    fs::set_permissions(actual_locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!output.status.success());
    assert!(quarantine.join(".tmp-ttl-lease").exists());
    let registry: Value =
        serde_json::from_slice(&fs::read(state.join("registry.json")).unwrap()).unwrap();
    assert!(registry["entries"][0]["last_error"].is_string());
    assert!(cli(&state, &["sweep"]).status.success());
    assert!(!quarantine.exists());
}
#[test]
fn modified_marker_blocks_without_renaming_or_deleting() {
    let (_temp, state, path) = fixture();
    fs::write(path.join("keep"), "permanent").unwrap();
    fs::write(path.join(".tmp-ttl-lease"), "replaced").unwrap();
    expire(&state);
    assert!(!cli(&state, &["sweep"]).status.success());
    assert_eq!(fs::read_to_string(path.join("keep")).unwrap(), "permanent");
}

#[test]
fn nested_allowed_roots_cannot_be_enrolled_via_parent_root() {
    let temp = tempfile::Builder::new()
        .prefix("tmp-ttl-roots-")
        .tempdir()
        .unwrap();
    let state = temp.path().join("state");
    let root = temp.path().join("scratch");
    let nested = root.join("nested");
    fs::create_dir_all(&nested).unwrap();
    assert!(
        cli(&state, &["allow-root", root.to_str().unwrap()])
            .status
            .success()
    );
    assert!(
        cli(&state, &["allow-root", nested.to_str().unwrap()])
            .status
            .success()
    );
    assert!(
        !cli(
            &state,
            &["register", nested.to_str().unwrap(), "--ttl", "1d"]
        )
        .status
        .success()
    );
    assert!(nested.exists());
}

#[test]
fn forgetting_a_missing_root_cancels_stale_registration() {
    let (_temp, state, path) = fixture();
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
    let output = cli(&state, &["forget", path.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = cli(&state, &["list"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        serde_json::json!([])
    );
}
