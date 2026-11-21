"""Explicitly approved isolated name-fence probe. Never targets the live queue.

Run only after the pure bounded Rust suite, with a fresh owned task directory,
new pinned binary/test executable and legacy immutable binary. Uses generated
namespace units, /usr/bin/true,32MiB/swap0/CPU0.1/pids8/15s; no app/network.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import time


def run(argv, *, success=True, timeout=30, env=None):
    result = subprocess.run(argv, capture_output=True, text=True, timeout=timeout, env=env)
    if success and result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}): {result.stderr[-1500:]}")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--binary-sha256', required=True)
    parser.add_argument('--legacy-binary', required=True, type=Path)
    parser.add_argument('--legacy-sha256', required=True)
    parser.add_argument('--recovery-test-executable', required=True, type=Path)
    parser.add_argument('--test-sha256', required=True)
    parser.add_argument('--task-root', required=True, type=Path)
    parser.add_argument('--interactive-memory-reserve-bytes', required=True, type=int)
    parser.add_argument('--minimum-free-bytes', required=True, type=int)
    args = parser.parse_args()
    os.umask(0o077)
    if args.interactive_memory_reserve_bytes < 1 or args.minimum_free_bytes < 1:
        raise ValueError('memory reserve and minimum free space must be positive')
    root = args.task_root.resolve(strict=True)
    assert root == args.task_root and root.stat().st_uid == os.getuid()
    assert root.stat().st_mode & 0o077 == 0
    assert not (root / 'native-fence-probes').exists()
    space = os.statvfs(root)
    available = space.f_bavail * space.f_frsize
    assert available > args.minimum_free_bytes, 'task root is below the requested free-space floor'
    for path, digest in [(args.binary, args.binary_sha256),
                         (args.legacy_binary, args.legacy_sha256),
                         (args.recovery_test_executable, args.test_sha256)]:
        assert path.resolve(strict=True) == path
        assert hashlib.sha256(path.read_bytes()).hexdigest() == digest
    base = root / 'native-fence-probes'
    base.mkdir(mode=0o700)
    proof = []

    for ordering in ['fence-first', 'original-first']:
        case = base / ordering
        case.mkdir(mode=0o700)
        state = case / 'state'
        cli = [str(args.binary), '--state-dir', str(state)]
        resources = dict(cpu_millis=100, memory_bytes=33554432, tasks=8, disk_bytes=1048576)
        config = dict(
            budget=resources,
            interactive_memory_reserve_bytes=args.interactive_memory_reserve_bytes,
            disk_free_floor_bytes=args.minimum_free_bytes,
            disk_path=str(root),
            max_parallel=1,
            bypass_limit=1,
            poll_seconds=1,
            stop_grace_seconds=1,
            execution_enabled=True,
        )
        spec = dict(label='isolated launch fence probe', authorization_ref='explicit native recovery validation',
                    argv=['/usr/bin/true'], cwd=str(root), env={'PATH': '/usr/bin:/bin'},
                    estimate=resources, limits=resources, timeout_seconds=15, exclusive_keys=[])
        for name, value in [('config.json', config), ('job.json', spec)]:
            (case / name).write_text(json.dumps(value))
        run(cli + ['init', '--config', str(case / 'config.json')])
        assert run(cli + ['submit', '--spec', str(case / 'job.json')]).stdout.strip() == '1'
        fixture_env = dict(os.environ, AD_NATIVE_INTENT_STATE=str(state))
        intent = run([str(args.recovery_test_executable), '--exact',
                      'native_unacknowledged_launch_fixture', '--ignored'], success=False, env=fixture_env)
        assert intent.returncode == 74, intent.stderr
        registry = json.loads((state / 'registry.json').read_text())
        job = registry['jobs'][0]
        assert job['phase'] == 'starting' and job['unit'] == f"ad{registry['namespace']}j1.service"
        unit = job['unit']
        owner = f"agent-dispatcher:{registry['namespace']}:1"
        recover = cli + ['recover-launch', '1', '--expected-namespace', registry['namespace'],
                         '--expected-boot-id', job['boot_id'], '--expected-unit', unit]
        start = ['/usr/bin/systemd-run', '--user', '--no-ask-password', '--no-block',
                 '--expand-environment=no', '--service-type=exec', '--remain-after-exit',
                 '--unit=' + unit, '--description=' + owner, '--slice=ad' + registry['namespace'] + '.slice',
                 '--working-directory=' + str(root)]
        start += ['--property=' + p for p in ['MemoryMax=33554432', 'MemorySwapMax=0', 'CPUQuota=10%',
                  'CPUQuotaPeriodSec=100ms', 'TasksMax=8', 'RuntimeMaxSec=15s', 'TimeoutStopSec=1s',
                  'OOMPolicy=kill', 'KillMode=control-group', 'Restart=no', 'NoNewPrivileges=yes',
                  'LimitCORE=0', 'UMask=0077', 'StandardInput=null']]
        start += ['--', str(args.legacy_binary), '--state-dir', str(state), '__exec', '1']
        mask = Path(f'/run/user/{os.getuid()}/systemd/user/{unit}')
        assert not mask.exists() and not mask.is_symlink()
        if ordering == 'fence-first':
            result = run(recover)
            assert json.loads(result.stdout)['phase'] == 'lost'
            late = run(start, success=False)
            assert late.returncode != 0, 'late transient unexpectedly accepted'
            old = run([str(args.legacy_binary), '--state-dir', str(state), '__exec', '1'], success=False)
            assert old.returncode != 0 and ('launch_recovery' in old.stderr or 'unsupported state version' in old.stderr)
        else:
            run(start)
            rejected = run(recover, success=False)
            assert rejected.returncode != 0, 'recovery must not abandon an existing unit'
            saved = json.loads((state / 'registry.json').read_text())
            assert saved['version'] == 2 and 'launch_recovery' not in saved['jobs'][0]
            deadline = time.monotonic() + 20
            while True:
                run(cli + ['reconcile'])
                saved = json.loads((state / 'registry.json').read_text())['jobs'][0]
                if saved['phase'] == 'succeeded':
                    break
                assert time.monotonic() < deadline, 'owned original did not complete and clean'
                time.sleep(.2)
        saved = json.loads((state / 'registry.json').read_text())['jobs'][0]
        assert saved['phase'] == ('lost' if ordering == 'fence-first' else 'succeeded')
        assert not (Path('/sys/fs/cgroup') / job['cgroup'].lstrip('/')).exists()
        if ordering == 'fence-first':
            properties = run(['/usr/bin/systemctl', '--user', 'show', unit,
                              '-p', 'LoadState', '-p', 'MainPID', '-p', 'ControlGroup', '-p', 'Job']).stdout
            assert 'LoadState=masked' in properties and 'MainPID=0' in properties and any(line in ['Job=', 'Job=0'] for line in properties.splitlines())
            assert mask.is_symlink() and os.readlink(mask) == '/dev/null'
            # Only this isolated test mask, after both launch clients are reaped
            # and its exact kernel cgroup absent. Live recovery never unmarks.
            mask.unlink()
            fd = os.open(mask.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
            run(['/usr/bin/systemctl', '--user', 'daemon-reload'])
        proof.append(dict(ordering=ordering, namespace=registry['namespace'], unit=unit,
                          outcome=saved['phase'], cgroup_absent=True, test_mask_removed=not mask.is_symlink()))
        (base / 'proof.json').write_text(json.dumps(proof, indent=2))
    print(json.dumps({'passed': True, 'proof': proof}))


if __name__ == '__main__':
    main()
