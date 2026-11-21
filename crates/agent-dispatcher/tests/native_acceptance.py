#!/usr/bin/env python3
"""Explicitly invoked, tiny systemd tests. Not part of cargo test; never builds.

Use an already authorized resource lane and a tmp-ttl scratch directory.
Preserves state/evidence on failure. No installation, autostart, or foreign stops.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import signal
import time


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dispatcher", type=Path, required=True)
    parser.add_argument("--probe", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--interactive-memory-reserve-bytes", type=int, required=True)
    parser.add_argument("--minimum-free-bytes", type=int, required=True)
    parser.add_argument("--execute-authorized", action="store_true", required=True)
    args = parser.parse_args()
    if args.interactive_memory_reserve_bytes < 1 or args.minimum_free_bytes < 1:
        raise RuntimeError("memory reserve and minimum free space must be positive")
    for path in (args.dispatcher, args.probe, args.scratch):
        if not path.is_absolute() or path.resolve() != path:
            raise RuntimeError("paths must be absolute and canonical")
    if not args.scratch.is_dir():
        raise RuntimeError("provide an existing task-owned scratch directory")
    if args.scratch.stat().st_uid != os.geteuid():
        raise RuntimeError("scratch directory must be owned by the current user")
    work = args.scratch / ("native-" + os.urandom(8).hex())
    work.mkdir(mode=0o700)
    state = work / "state"
    config = {
        "budget": {"cpu_millis": 200, "memory_bytes": 128 << 20, "tasks": 32, "disk_bytes": 32 << 20},
        "interactive_memory_reserve_bytes": args.interactive_memory_reserve_bytes,
        "disk_free_floor_bytes": args.minimum_free_bytes,
        "disk_path": str(work), "max_parallel": 2, "bypass_limit": 2,
        "poll_seconds": 1, "stop_grace_seconds": 1, "execution_enabled": True,
    }
    prefix = [str(args.dispatcher), "--state-dir", str(state)]
    known = []
    states = [(prefix, known)]
    def interrupted(signum, frame):
        raise KeyboardInterrupt(f"signal {signum}")
    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)
    evidence = {"work": str(work), "snapshots": [], "journal": {}}

    def call(*argv):
        return subprocess.check_output(prefix + list(argv), text=True, timeout=30)

    def write(name, value):
        path = work / name
        path.write_text(json.dumps(value, indent=2) + "\n")
        path.chmod(0o600)
        return str(path)

    def submit(mode="sleep", key=None, timeout=30, seconds=6, cpu=100):
        limits = {"cpu_millis": cpu, "memory_bytes": 64 << 20, "tasks": 16, "disk_bytes": 16 << 20}
        estimate = {"cpu_millis": 10, "memory_bytes": 16 << 20, "tasks": 4, "disk_bytes": 1 << 20}
        spec = {"label": "tiny native acceptance", "authorization_ref": "explicit manual native acceptance",
                "argv": [str(args.probe), mode, "$HOME;literal", str(seconds)], "cwd": str(work), "env": {},
                "estimate": estimate, "limits": limits, "timeout_seconds": timeout,
                "exclusive_keys": [key] if key else []}
        job_id = int(call("submit", "--spec", write(f"job-{Path(prefix[2]).name}-{len(known)}.json", spec)))
        known.append(job_id)
        return job_id

    def snapshot():
        jobs = json.loads(call("status"))["jobs"]
        held = [j for j in jobs if j["phase"] in ("starting", "running", "cleaning")]
        assert len(held) <= config["max_parallel"]
        for resource, budget in config["budget"].items():
            assert sum(j["spec"]["limits"][resource] for j in held) <= budget, resource
        keys = [key for job in held for key in job["spec"]["exclusive_keys"]]
        assert len(keys) == len(set(keys))
        evidence["snapshots"].append({"state": prefix[2], "time_ns": time.time_ns(), "held": [j["id"] for j in held],
                                      "phases": {j["id"]: j["phase"] for j in jobs}})
        return {j["id"]: j for j in jobs}

    def wait(ids, phases, admit=True, seconds=40):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            call("run", "--once") if admit else call("reconcile")
            jobs = snapshot()
            if all(jobs[i]["phase"] in phases for i in ids):
                return jobs
            time.sleep(0.25)
        raise RuntimeError("job phases did not converge")

    def events(job):
        raw = subprocess.check_output(["/usr/bin/journalctl", "--user", "--no-pager", "-o", "cat", "-u", job["unit"]],
                                      text=True, timeout=10)
        evidence["journal"][job["id"]] = raw
        parsed = []
        for line in raw.splitlines():
            try:
                item = json.loads(line)
                if isinstance(item, dict) and "time_ns" in item:
                    parsed.append(item)
            except json.JSONDecodeError:
                pass
        return parsed

    def interval(job):
        items = events(job)
        start = next(x for x in items if x["phase"] == "start")
        assert sum(x["phase"] == "start" for x in items) == 1, "duplicate command execution"
        end = next(x for x in items if x["phase"] == "end")
        caps = start["extra"]["caps"]
        assert int(caps["memory.max"]) == 64 << 20
        assert caps["memory.swap.max"] == "0"
        assert int(caps["pids.max"]) == 16
        quota, period = map(int, caps["cpu.max"].split())
        assert quota * 1000 <= period * job["spec"]["limits"]["cpu_millis"]
        assert start["extra"]["argv"][1] == "$HOME;literal"
        return int(start["monotonic_ns"]), int(end["monotonic_ns"])

    def empty(job):
        group = Path("/sys/fs/cgroup") / job["cgroup"].lstrip("/")
        if group.exists():
            assert "populated 0" in (group / "cgroup.events").read_text().splitlines()

    try:
        call("doctor")
        call("init", "--config", write("config.json", config))
        a, b, c = submit(), submit(), submit()
        call("run", "--once")
        jobs = snapshot()
        assert jobs[a]["phase"] == jobs[b]["phase"] == "starting"
        assert jobs[c]["phase"] == "queued"
        jobs = wait([a, b, c], {"succeeded"})
        ia, ib, ic = (interval(jobs[i]) for i in (a, b, c))
        assert max(ia[0], ib[0]) < min(ia[1], ib[1]), "actual process lifetimes did not overlap"
        assert ic[0] >= min(ia[1], ib[1]), "third job started before a slot was released"
        for job_id in (a, b, c):
            empty(jobs[job_id])

        d, e = submit(key="native-exclusive"), submit(key="native-exclusive")
        jobs = wait([d, e], {"succeeded"})
        assert interval(jobs[e])[0] >= interval(jobs[d])[1], "exclusive jobs overlapped"

        f = submit(mode="fork")
        wait([f], {"running"})
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            job = snapshot()[f]
            if any(item["phase"] == "child" for item in events(job)):
                break
            time.sleep(0.1)
        else:
            raise RuntimeError("descendant probe was not observed before cancellation")
        # Kill only the dispatcher, then adopt the same native processes.
        group = Path("/sys/fs/cgroup") / job["cgroup"].lstrip("/")
        original_pids = set((group / "cgroup.procs").read_text().split())
        dispatcher = subprocess.Popen(prefix + ["run"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.3)
        dispatcher.kill()
        dispatcher.wait(timeout=5)
        call("reconcile")
        recovered = snapshot()[f]
        assert recovered["unit"] == job["unit"] and recovered["phase"] == "running"
        assert set((group / "cgroup.procs").read_text().split()) == original_pids
        assert sum(item["phase"] == "start" for item in events(recovered)) == 1
        call("cancel", str(f))
        jobs = wait([f], {"cancelled"}, admit=False)
        empty(jobs[f])

        g = submit(mode="fork", timeout=2)
        call("run", "--once")
        job = snapshot()[g]
        # Observe native timeout before allowing the engine's wall-clock check.
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            result = subprocess.check_output(["/usr/bin/systemctl", "--user", "show", job["unit"],
                                               "--property=Result", "--value"], text=True, timeout=5).strip()
            if result == "timeout":
                break
            time.sleep(0.1)
        else:
            raise RuntimeError("native RuntimeMaxSec did not fire")
        jobs = wait([g], {"timed_out"}, admit=False)
        assert jobs[g]["exit"]["result"] == "timeout"
        empty(jobs[g])
        events(jobs[g])

        cpu_job = submit(mode="cpu")
        jobs = wait([cpu_job], {"succeeded"})
        interval(jobs[cpu_job])
        cpu_event = next(item for item in events(jobs[cpu_job]) if item["phase"] == "cpu")["extra"]
        before = dict(line.split() for line in cpu_event["before"].splitlines())
        after = dict(line.split() for line in cpu_event["after"].splitlines())
        assert int(after["nr_throttled"]) > int(before["nr_throttled"])
        elapsed_us = int(cpu_event["elapsed_ns"]) / 1000
        assert int(after["usage_usec"]) - int(before["usage_usec"]) <= elapsed_us * 0.1 + 30000
        evidence["cpu_throttle"] = cpu_event

        memory_job = submit(mode="memory")
        jobs = wait([memory_job], {"failed"})
        assert jobs[memory_job]["exit"]["result"] == "oom-kill"
        assert any(item["phase"] == "memory_attempt" for item in events(jobs[memory_job]))
        empty(jobs[memory_job])
        evidence["memory_oom"] = jobs[memory_job]["exit"]

        occupant = submit(seconds=18)
        head = submit(seconds=2, cpu=200)
        small_a, small_b, small_c = (submit(seconds=2) for _ in range(3))
        deadline = time.monotonic() + 40
        saw_barrier = False
        while time.monotonic() < deadline:
            call("run", "--once")
            jobs = snapshot()
            if (jobs[head]["phase"] == "queued" and jobs[head]["bypasses"] >= 2
                    and jobs[small_c]["phase"] == "queued"
                    and (jobs[small_c]["blocked_reason"] or "").startswith("fairness barrier")):
                saw_barrier = True
            if all(jobs[i]["phase"] == "succeeded" for i in [occupant, head, small_a, small_b, small_c]):
                break
            time.sleep(0.25)
        else:
            raise RuntimeError("fairness jobs did not converge")
        assert saw_barrier, "bounded backfill barrier was not observed"
        assert interval(jobs[head])[0] >= interval(jobs[occupant])[1]
        assert interval(jobs[small_c])[0] >= interval(jobs[head])[1]
        evidence["fairness_barrier_observed"] = True

        # No active first-state unit may overlap a separately configured state.
        for item in snapshot().values():
            assert item["phase"] not in ("starting", "running", "cleaning")
            empty(item)
        first_prefix, first_known = prefix, known
        floor_state = work / "floor-state"
        prefix = [str(args.dispatcher), "--state-dir", str(floor_state)]
        known = []
        states.append((prefix, known))
        floor_config = json.loads(json.dumps(config))
        space = os.statvfs(work)
        initial_free = space.f_bavail * space.f_frsize
        assert initial_free > args.minimum_free_bytes + (64 << 20)
        floor_config["disk_free_floor_bytes"] = initial_free - (17 << 20)
        call("init", "--config", write("floor-config.json", floor_config))
        floor_active, floor_waiting = submit(), submit()
        call("run", "--once")
        floor_before = snapshot()
        assert floor_before[floor_active]["phase"] == "starting" and floor_before[floor_waiting]["phase"] == "queued"
        ballast = work / "floor-ballast.bin"
        with ballast.open("wb") as output:
            for _ in range(18):
                output.write(b"x" * (1 << 20))
            output.flush()
            os.fsync(output.fileno())
        space = os.statvfs(work)
        final_free = space.f_bavail * space.f_frsize
        assert args.minimum_free_bytes < final_free < floor_config["disk_free_floor_bytes"], "test threshold was not crossed safely"
        call("run", "--once")
        floor_after = snapshot()
        assert floor_after[floor_active]["phase"] == "failed"
        assert floor_after[floor_waiting]["phase"] == "queued"
        assert "disk free-space floor" in floor_after[floor_active]["last_error"]
        empty(floor_after[floor_active])
        call("cancel", str(floor_waiting))
        ballast.unlink()
        evidence["disk_floor"] = {"before": initial_free, "after": final_free,
                                  "test_floor": floor_config["disk_free_floor_bytes"], "ballast_bytes": 18 << 20}
        prefix, known = first_prefix, first_known
        evidence["passed"] = ["real overlap", "hard-limit ledger", "native caps", "literal argv",
                              "exclusive serialization", "descendant SIGKILL cancellation", "native timeout",
                              "restart adoption", "CPU throttling", "memory OOM cap", "fairness", "disk floor"]
    except BaseException as error:
        evidence["failure"] = repr(error)
        raise
    finally:
        # Cancellation only addresses job IDs created in this isolated state.
        cleanup_errors = []
        pending = False
        for state_prefix, state_ids in states:
            if not (Path(state_prefix[2]) / "registry.json").exists():
                continue
            for job_id in state_ids:
                try:
                    subprocess.check_output(state_prefix + ["cancel", str(job_id)], text=True, timeout=30)
                except Exception as error:
                    cleanup_errors.append(repr(error))
            try:
                subprocess.check_output(state_prefix + ["reconcile"], text=True, timeout=30)
                state_jobs = json.loads(subprocess.check_output(state_prefix + ["status"], text=True, timeout=30))["jobs"]
                pending |= any(j["phase"] in ("starting", "running", "cleaning") for j in state_jobs)
            except Exception as error:
                cleanup_errors.append(repr(error))
                pending = True
        evidence["cleanup_errors"] = cleanup_errors
        write("evidence.json", evidence)
        print("Evidence and state retained at " + str(work))
        if pending or cleanup_errors:
            raise RuntimeError("cleanup remains unresolved; preserve state for inspection")


if __name__ == "__main__":
    main()
