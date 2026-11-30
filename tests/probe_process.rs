use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn main() {
    let mut args = env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if arg == "--probe-test-descendant" {
            let marker = args.next().expect("descendant marker path");
            fs::write(&marker, "started").unwrap();
            std::thread::sleep(Duration::from_secs(4));
            fs::write(&marker, "escaped").unwrap();
            return;
        }
        let script = PathBuf::from(&arg);
        if script
            .file_name()
            .is_some_and(|name| name == "process-check.json")
        {
            run_check(&script);
            return;
        }
        if arg == "--list" {
            println!("committed_candidate_stops_runner_descendants: test");
            return;
        }
    }
    committed_candidate_stops_runner_descendants();
}

fn run_check(script: &Path) {
    let settings: Value = serde_json::from_slice(&fs::read(script).unwrap()).unwrap();
    let value = fs::read_to_string("value.txt").unwrap();
    if value.trim() == "new" {
        let marker = Path::new(settings["marker"].as_str().unwrap());
        let mut descendant = Command::new(env::current_exe().unwrap())
            .arg("--probe-test-descendant")
            .arg(marker)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !marker.is_file() {
            if descendant.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                let _ = descendant.kill();
                let _ = descendant.wait();
                panic!("test descendant did not start");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if settings["hang"].as_bool().unwrap() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }
    println!("{}", json!({"observed":value.trim(),"control":true}));
}

fn committed_candidate_stops_runner_descendants() {
    let temp = tempfile::Builder::new()
        .prefix("probe process space ")
        .tempdir()
        .unwrap();
    let root = temp.path();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Probe test",
                "-c",
                "user.email=probe@example.invalid",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    fs::write(root.join("value.txt"), "old\n").unwrap();
    git(&["add", "value.txt"]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    fs::write(root.join("value.txt"), "new\n").unwrap();
    git(&["commit", "-qam", "candidate"]);
    let candidate = git(&["rev-parse", "HEAD"]);

    let mut markers = Vec::new();
    for hang in [false, true] {
        let marker = root.join(format!("descendant-{hang}"));
        fs::write(
            root.join("process-check.json"),
            serde_json::to_vec(&json!({"marker": marker, "hang": hang})).unwrap(),
        )
        .unwrap();
        let receipt = format!("receipt-{hang}.json");
        let binary = env::var_os("AGENT_TOOLKIT_PROBE_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agent-toolkit").into());
        let result = Command::new(binary)
            .current_dir(root)
            .args([
                "research",
                "probe",
                "--base",
                &base,
                "--candidate",
                &candidate,
                "--check",
                "process-check.json",
                "--runner",
            ])
            .arg(env::current_exe().unwrap())
            .args([
                "--expect-base",
                "old",
                "--expect-candidate",
                "new",
                "--timeout-seconds",
                "3",
                "--receipt",
                &receipt,
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let report: Value = serde_json::from_slice(&fs::read(root.join(receipt)).unwrap()).unwrap();
        assert_eq!(report["base_commit"], base);
        assert_eq!(report["candidate_commit"], candidate);
        assert_eq!(report["base"]["observed"], "old");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "started");
        if hang {
            assert_eq!(report["verdict"], "inconclusive");
            assert_eq!(report["candidate"]["error"], "timeout");
        } else {
            assert_eq!(report["verdict"], "supported");
            assert_eq!(report["candidate"]["observed"], "new");
        }
        markers.push(marker);
    }
    std::thread::sleep(Duration::from_secs(4));
    for marker in markers {
        assert_eq!(fs::read_to_string(marker).unwrap(), "started");
    }
    assert!(!fs::read_dir(root).unwrap().any(|item| {
        item.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".toolkit-probe-")
    }));
    println!("committed_candidate_stops_runner_descendants passed");
}
