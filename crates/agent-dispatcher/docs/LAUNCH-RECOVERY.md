# Recovering an unresolved launch

`recover-launch` is available for an unresolved same-boot launch whose exact unit
is absent. It records an unknown outcome after durable revocation, an acknowledged
unit-name fence, and verified cleanup. It never reruns the original command.
Use a binary that supports registry version 3 for every reader and controller of
the recovered state.

A typed, known refusal before manager enqueue can finish through normal failed-job
cleanup after verified absence; it needs no launch recovery once terminal. This
procedure is for an unresolved launch whose enqueue outcome is uncertain,
including interruption before a known refusal was durably recorded. Do not infer
that an absent unit or a diagnostic string proves no enqueue happened.

## The race and the proof

The dispatcher fsyncs `starting` before sending `systemd-run`. The control client
may die before sending, or after sending but before receiving acknowledgment.
Checking an absent unit/cgroup/process is insufficient: a request already in
D-Bus can still reach the manager. Replaying the job is unsafe.

The `recover-launch` operation takes the existing lifetime runner FLOCK and
requires the exact namespace, job unit and boot ID. It rejects another live
coordinator, other active jobs, existing job units at entry, unproved process
quiescence, target mismatch and manager/boot changes. No alternate lock,
admission path, duplicate submission or permission bypass is introduced.

It first fsyncs a permanent `launch_recovery` revocation in state version3 while
retaining the reservation. Legacy version1/2 binaries fail to read this state;
a compatible `__exec` rejects the revoked job. The intent is not a success, cancellation
receipt, or evidence that execution never occurred.

Next it installs `/run/user/UID/systemd/user/EXACT_JOB_UNIT -> /dev/null`, without
overwriting another file. It fsyncs the directory and asks the user manager to
reload. The mask remains in place on errors, completion and repeat recovery.
An identical user-owned exact runtime mask can be reused; arbitrary files,
symlink targets, ownership or manager properties cannot.

The manager must acknowledge `LoadState=masked`, `UnitFileState=masked-runtime`,
`Transient=no`, no ExecStart, MainPID0, no ControlGroup and Job0. The exact saved
cgroup must be absent, and `/proc` must show no same-user descendant, matching
old `systemd-run` client, `__exec` worker or exact job argv. Read errors other than
a disappearing process retain the reservation. These checks repeat across the
durable `cleaning` transition before a `lost` receipt is fsynced. No exit code is
invented, and the original journal reference remains.

If a delayed original request wins before the name fence, recovery may stop and
reset only that exact namespace-owned unit, then must prove the mask and whole
cgroup/process absence. A foreign unit or uncertain stop is never adopted or
overwritten. Failure leaves the revocation and reservation intact for restart.

This relies on reviewed systemd259 behavior: `transient_unit_from_message`
loads the unit and requires `unit_is_pristine`; that predicate excludes
`UNIT_MASKED` and units with a fragment/job. A late transient creation is rejected
even if it requested replacement. See the primary source:
[dbus-manager.c](https://github.com/systemd/systemd/blob/v259/src/core/dbus-manager.c)
and [unit.c](https://github.com/systemd/systemd/blob/v259/src/core/unit.c).
Other systemd major versions are refused until reviewed/tested. The durable
worker revocation also remains after a manager restart or runtime-directory
removal; it is not dependent only on the lifetime of the mask. A real boot change
retains the existing conservative reconciliation rules and unknown outcome.

This is a same-user trusted control plane, not an adversarial execution sandbox.
Removing/editing masks, registry or moving processes around outside this protocol
invalidates its assumptions. No code automatically unmarks or requeues a recovered
job. A future retry requires a separate authorized source-owned submission after
the source owner inspects any uncertain effects and pins the actual files.

## Recover one launch

Use the existing operator-authorized allocation and custody arrangement. Stop
new admission, let other active jobs finish, then stop the foreground coordinator
and verify its complete control cgroup has closed. Recovery takes the existing
runner lock itself and refuses a competing coordinator or another active job.
Preserve the selected job's identity and compact failure evidence.

```sh
agent-dispatcher --state-dir "$state_dir" recover-launch "$job_id" \
  --expected-namespace "$namespace" \
  --expected-boot-id "$boot_id" \
  --expected-unit "$unit"
```

Read these exact values from the current queue and host, rather than reusing an
old attempt's identifiers. The command verifies them before changing state. Do
not edit the registry, substitute another lock, or reset the queue to release a
reservation. Recovery performs a user-manager reload to acknowledge the exact
runtime mask; it does not restart the manager.

After success, inspect the same job's stable `lost` completion, retained mask,
and cleanup facts. Have the source owner review possible effects before
acknowledging the result. A later attempt is a fresh authorized submission, not a
replay of an unknown launch. Restore one compatible finite controller with the
same allocated limits and existing shared locks. Preserve unrelated queued work.

If recovery is interrupted, its durable revocation and reservation remain. Read
the same job and resume its recovery under the same custody protocol. Repeating
a completed recovery preserves its existing completion. Do not remove a live
recovery mask or declare the original command successful.

## Verification

The Rust recovery suite covers target/boot rejection, coordinator contention,
delayed launches, mask acknowledgment, process/cgroup uncertainty, foreign-unit
races, interrupted durable transitions, and stable unknown outcomes. Run the
normal bounded checks in one reusable task-owned target:

```sh
cargo fmt --all --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked --all-targets -- --test-threads=1
```

`tests/native_launch_recovery.py` additionally exercises both request/fence
orderings in fresh synthetic namespaces with pinned binaries and an owned task
directory. Its internal fixture creates launch intent through the actual
admission transition. Run this native probe only within an allocation authorized
for transient units and exact runtime-mask operations; never target a real queue
or restart the live user manager as a test. See the script's argument parser for
its binary, hash, test executable, and task-directory inputs.

Keep source and compact results. Retire obsolete test targets, copied runtimes,
and executables once their producers and consumers have closed. Historical
host-specific allocation examples do not define requirements for ordinary jobs
or for recovery of an already authorized queue.
