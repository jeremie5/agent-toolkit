#![cfg(target_os = "linux")]
use agent_dispatcher::{
    model::{Config, Registry, Resources},
    store::Store,
};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

fn disabled_registry(disk: &Path) -> Registry {
    Registry {
        version: 3,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        next_id: 1,
        config: Config {
            budget: Resources {
                cpu_millis: 1000,
                memory_bytes: 128 << 20,
                tasks: 32,
                disk_bytes: 32 << 20,
            },
            interactive_memory_reserve_bytes: 64 << 20,
            disk_free_floor_bytes: 64 << 20,
            disk_path: disk.into(),
            max_parallel: 2,
            bypass_limit: 2,
            poll_seconds: 1,
            stop_grace_seconds: 1,
            execution_enabled: false,
        },
        jobs: vec![],
    }
}

/// Owns a CLI child and always reaps it, including when an assertion fails.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn exec(state_dir: &Path, guard_timeout_seconds: u64) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_agent-dispatcher"))
            .arg("--state-dir")
            .arg(state_dir)
            .args(["__exec", "0", "--guard-timeout-seconds"])
            .arg(guard_timeout_seconds.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self(Some(child))
    }

    fn child(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }

    fn wait_within(mut self, timeout: Duration) -> Output {
        let deadline = Instant::now() + timeout;
        loop {
            if self.child().try_wait().unwrap().is_some() {
                return self.0.take().unwrap().wait_with_output().unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "agent-dispatcher child did not exit within {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_running(&mut self) {
        if let Some(status) = self.child().try_wait().unwrap() {
            let output = self.0.take().unwrap().wait_with_output().unwrap();
            panic!(
                "agent-dispatcher exited while the registry writer was held ({status}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn init_locked_state(temp: &tempfile::TempDir) -> (PathBuf, Store) {
    let state_dir = temp.path().join("state");
    let writer = Store::init(state_dir.clone(), disabled_registry(temp.path())).unwrap();
    (state_dir, writer)
}

#[test]
fn cli_guard_waits_past_default_budget_then_refuses_disabled_execution() {
    let temp = tempfile::tempdir().unwrap();
    let (state_dir, writer) = init_locked_state(&temp);
    let mut child = ChildGuard::exec(&state_dir, 30);

    let held_since = Instant::now();
    while held_since.elapsed() < Duration::from_secs(6) {
        child.assert_running();
        thread::sleep(Duration::from_millis(20));
    }
    drop(writer);

    let output = child.wait_within(Duration::from_secs(45));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "disabled execution unexpectedly ran"
    );
    assert!(
        stderr.contains("execution is disabled before payload"),
        "expected the disabled-execution refusal after releasing the writer; got: {stderr}"
    );
    assert!(
        !stderr.contains("registry guard deadline elapsed"),
        "explicit 30-second guard budget was not honored: {stderr}"
    );
}

#[test]
fn cli_guard_deadline_expires_while_writer_remains_held() {
    let temp = tempfile::tempdir().unwrap();
    let (state_dir, writer) = init_locked_state(&temp);
    let child = ChildGuard::exec(&state_dir, 1);

    let output = child.wait_within(Duration::from_secs(15));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "guard deadline unexpectedly succeeded"
    );
    assert!(
        stderr.contains("registry guard deadline elapsed; refusing payload"),
        "expected the finite guard deadline while the writer remained held; got: {stderr}"
    );
    drop(writer);
}
