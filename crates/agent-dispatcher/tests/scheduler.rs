#![cfg(target_os = "linux")]
use agent_dispatcher::{
    model::*,
    scheduler::{self, Headroom},
};
use std::{collections::BTreeMap, path::PathBuf};

fn resources(cpu: u64, mem: u64) -> Resources {
    Resources {
        cpu_millis: cpu,
        memory_bytes: mem,
        tasks: 8,
        disk_bytes: 10,
    }
}
fn config() -> Config {
    let mut budget = resources(2000, 2048);
    budget.tasks = 64;
    budget.disk_bytes = 100;
    Config {
        budget,
        interactive_memory_reserve_bytes: 512,
        disk_free_floor_bytes: 100,
        disk_path: PathBuf::from("/tmp"),
        max_parallel: 8,
        bypass_limit: 2,
        poll_seconds: 1,
        stop_grace_seconds: 1,
        execution_enabled: false,
    }
}
fn job(id: u64, cpu: u64, mem: u64) -> Job {
    Job {
        id,
        request_id: None,
        spec: JobSpec {
            label: format!("job {id}"),
            authorization_ref: "test".into(),
            argv: vec!["/usr/bin/true".into()],
            cwd: PathBuf::from("/tmp"),
            env: BTreeMap::new(),
            estimate: resources(10, 1),
            limits: resources(cpu, mem),
            timeout_seconds: 10,
            deadline_unix: None,
            cleanup_seconds: 0,
            exclusive_keys: vec![],
            retention: None,
            host_limits: None,
        },
        cwd_dev: 0,
        cwd_ino: 0,
        phase: Phase::Queued,
        submitted_at: 0,
        started_at: None,
        finished_at: None,
        bypasses: 0,
        cancel_requested: false,
        boot_id: None,
        unit: String::new(),
        cgroup: None,
        cleanup_outcome: None,
        exit: None,
        last_error: None,
        blocked_reason: None,
        log_ref: String::new(),
        completion: None,
        launch_recovery: None,
        reservation: None,
    }
}
fn free() -> Headroom {
    Headroom {
        memory_available: 8192,
        disk_available: 1000,
    }
}

#[test]
fn compatible_jobs_are_admitted_together_but_full_limits_prevent_oversubscription() {
    let mut jobs = vec![job(1, 1000, 1024), job(2, 1000, 1024), job(3, 10, 1)];
    assert_eq!(scheduler::next(&jobs, &config(), &free()), Some(0));
    jobs[0].phase = Phase::Starting;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), Some(1));
    jobs[1].phase = Phase::Running;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), None);
    // Tiny estimates do not allow a third job past the sum of hard limits.
}

#[test]
fn cleaning_retains_budget_and_exclusive_keys() {
    let mut jobs = vec![job(1, 1000, 1024), job(2, 100, 100)];
    for j in &mut jobs {
        j.spec.exclusive_keys = vec!["build:repo".into()];
    }
    jobs[0].phase = Phase::Cleaning;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), None);
    jobs[0].phase = Phase::Succeeded;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), Some(1));
}

#[test]
fn bounded_backfill_prevents_starvation() {
    let mut jobs = vec![job(1, 1500, 100), job(2, 500, 100), job(3, 500, 100)];
    jobs[2].phase = Phase::Running;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), Some(0));
    jobs[0].spec.limits.cpu_millis = 2000;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), Some(1));
    scheduler::record_bypass(&mut jobs, 1);
    scheduler::record_bypass(&mut jobs, 1);
    assert_eq!(scheduler::next(&jobs, &config(), &free()), None);
    jobs[2].phase = Phase::Succeeded;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), Some(0));
}

#[test]
fn live_headroom_preserves_ram_reserve_and_disk_floor() {
    let jobs = vec![job(1, 100, 1024)];
    assert!(
        scheduler::next(
            &jobs,
            &config(),
            &Headroom {
                memory_available: 1535,
                disk_available: 1000
            }
        )
        .is_none()
    );
    assert!(
        scheduler::next(
            &jobs,
            &config(),
            &Headroom {
                memory_available: 8192,
                disk_available: 109
            }
        )
        .is_none()
    );
    assert_eq!(
        scheduler::next(
            &jobs,
            &config(),
            &Headroom {
                memory_available: 1536,
                disk_available: 110
            }
        ),
        Some(0)
    );
}

#[test]
fn slots_tasks_disk_and_overflow_are_independent_constraints() {
    let mut cfg = config();
    let mut jobs = vec![job(1, 10, 1), job(2, 10, 1)];
    jobs[0].phase = Phase::Starting;
    cfg.max_parallel = 1;
    assert!(scheduler::next(&jobs, &cfg, &free()).is_none());
    cfg.max_parallel = 8;
    cfg.budget.tasks = 8;
    assert!(scheduler::next(&jobs, &cfg, &free()).is_none());
    cfg.budget.tasks = 64;
    cfg.budget.disk_bytes = 19;
    assert!(scheduler::next(&jobs, &cfg, &free()).is_none());
    cfg.budget.disk_bytes = u64::MAX;
    jobs[0].spec.limits.disk_bytes = u64::MAX;
    assert!(scheduler::next(&jobs, &cfg, &free()).is_none());
}

#[test]
fn cancelled_queue_entries_do_not_block_admission() {
    let mut jobs = vec![job(1, 2000, 2048), job(2, 10, 1)];
    jobs[0].cancel_requested = true;
    jobs[0].bypasses = 100;
    assert_eq!(scheduler::next(&jobs, &config(), &free()), Some(1));
}

#[test]
fn exhaustive_small_cpu_memory_grid_never_overbooks() {
    let cfg = config();
    for cpu_a in [10, 500, 1000, 2000] {
        for cpu_b in [10, 500, 1000, 2000] {
            for mem_a in [1, 512, 1024, 2048] {
                for mem_b in [1, 512, 1024, 2048] {
                    let mut jobs = vec![job(1, cpu_a, mem_a), job(2, cpu_b, mem_b)];
                    jobs[0].phase = Phase::Running;
                    let admitted = scheduler::next(&jobs, &cfg, &free()).is_some();
                    assert_eq!(
                        admitted,
                        cpu_a + cpu_b <= 2000
                            && mem_a + mem_b <= 2048
                            && 16 <= cfg.budget.tasks
                            && 20 <= cfg.budget.disk_bytes
                    );
                }
            }
        }
    }
}
