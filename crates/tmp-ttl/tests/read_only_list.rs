use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
const STATE_FILES: (&str, &str) = ("registry.json", "registry.lock");
#[cfg(not(target_os = "linux"))]
const STATE_FILES: (&str, &str) = ("registry-portable-v1.json", "registry-portable-v1.lock");

fn cli(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tmp-ttl"));
    command.arg("--state-dir").arg(state);
    command
}

fn entries(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn missing_state_stays_absent() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("missing-state");
    assert_eq!(
        entries(cli(&state).arg("list").output().unwrap()),
        json!([])
    );
    assert!(!state.exists());
}

#[test]
fn reads_the_committed_entries_without_creating_or_waiting_on_a_writer_lock() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let created = cli(&state)
        .args(["create", "readonly-test", "--ttl", "1h"])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );

    let registry = state.join(STATE_FILES.0);
    let lock_path = state.join(STATE_FILES.1);
    let before = fs::read(&registry).unwrap();
    let recorded: Value = serde_json::from_slice(&before).unwrap();
    let expected = &recorded["entries"];
    assert_eq!(expected.as_array().unwrap().len(), 1);
    assert_eq!(
        expected[0]["path"],
        String::from_utf8(created.stdout).unwrap().trim()
    );
    fs::remove_file(&lock_path).unwrap();

    #[cfg(unix)]
    fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
    let listed = cli(&state).arg("list").output();
    #[cfg(unix)]
    fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    assert_eq!(&entries(listed.unwrap()), expected);
    assert!(!lock_path.exists());

    let writer = fs::File::create_new(&lock_path).unwrap();
    writer.lock_exclusive().unwrap();
    let mut reader = cli(&state)
        .arg("list")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while reader.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            reader.kill().unwrap();
            reader.wait().unwrap();
            panic!("list waited for the registry writer lock");
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(&entries(reader.wait_with_output().unwrap()), expected);
    assert_eq!(fs::read(registry).unwrap(), before);
}

#[test]
fn corrupt_registry_returns_an_error_without_creating_a_lock() {
    let state = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    fs::set_permissions(
        state.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let registry = state.path().join(STATE_FILES.0);
    fs::write(&registry, b"{broken").unwrap();
    let result = cli(state.path()).arg("list").output().unwrap();
    assert!(!result.status.success());
    let message = String::from_utf8_lossy(&result.stderr);
    assert!(
        message.contains("invalid") && message.contains("registry"),
        "{message}"
    );
    assert_eq!(fs::read(registry).unwrap(), b"{broken");
    assert!(!state.path().join(STATE_FILES.1).exists());
}
