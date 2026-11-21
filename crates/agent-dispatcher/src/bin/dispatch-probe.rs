//! Tiny manual acceptance fixture. Never launched by the unit test suite.
#[cfg(target_os = "linux")]
use serde_json::json;
#[cfg(target_os = "linux")]
use std::{
    fs,
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "linux")]
fn emit(phase: &str, extra: serde_json::Value) {
    let mut clock = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut clock) },
        0
    );
    let monotonic_ns = u128::try_from(clock.tv_sec).unwrap() * 1_000_000_000
        + u128::try_from(clock.tv_nsec).unwrap();
    println!(
        "{}",
        json!({ "phase": phase, "pid": std::process::id(),
        "time_ns": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos().to_string(),
        "monotonic_ns": monotonic_ns.to_string(), "extra": extra })
    );
}
#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "child") {
        unsafe {
            libc::setsid();
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
        emit("child", json!({}));
        thread::sleep(Duration::from_secs(60));
        return;
    }
    let own = fs::read_to_string("/proc/self/cgroup").unwrap();
    let group = own.lines().find_map(|l| l.strip_prefix("0::")).unwrap();
    let root = std::path::Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/'));
    let caps = ["cpu.max", "memory.max", "memory.swap.max", "pids.max"]
        .into_iter()
        .map(|name| {
            (
                name,
                fs::read_to_string(root.join(name))
                    .unwrap()
                    .trim()
                    .to_owned(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    emit(
        "start",
        json!({ "caps": caps, "argv": args, "cgroup": group }),
    );
    if args.first().is_some_and(|a| a == "cpu") {
        let before = fs::read_to_string(root.join("cpu.stat")).unwrap();
        let started = Instant::now();
        let mut value = 1u64;
        while started.elapsed() < Duration::from_secs(3) {
            value = std::hint::black_box(value.wrapping_mul(6364136223846793005).wrapping_add(1));
        }
        emit(
            "cpu",
            json!({"before": before, "after": fs::read_to_string(root.join("cpu.stat")).unwrap(),
            "elapsed_ns": started.elapsed().as_nanos().to_string(), "value": value}),
        );
        emit("end", json!({}));
        return;
    }
    if args.first().is_some_and(|a| a == "memory") {
        emit("memory_attempt", json!({"bytes": 96 << 20}));
        let mut pages = vec![0u8; 96 << 20];
        for offset in (0..pages.len()).step_by(4096) {
            unsafe {
                std::ptr::write_volatile(pages.as_mut_ptr().add(offset), 1);
            }
        }
        std::hint::black_box(pages);
        emit("unexpected_memory_survival", json!({}));
        std::process::exit(7);
    }
    let child = if args.first().is_some_and(|a| a == "fork") {
        Some(
            Command::new(std::env::current_exe().unwrap())
                .arg("child")
                .spawn()
                .unwrap(),
        )
    } else {
        None
    };
    if let Some(mut child) = child {
        emit("spawned", json!({ "child_pid": child.id() }));
        thread::sleep(Duration::from_secs(60));
        let _ = child.wait();
    } else {
        let seconds = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(6);
        thread::sleep(Duration::from_secs(seconds));
    }
    emit("end", json!({}));
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("dispatch-probe is unavailable outside Linux");
    std::process::exit(2);
}
