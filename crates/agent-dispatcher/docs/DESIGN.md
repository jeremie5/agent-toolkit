# MVP design

## Ownership and scope

One local Unix user, one state directory, one foreground dispatcher, and transient user services per job. State has a random 128-bit namespace; monotonically increasing IDs derive unique unit names. Unit descriptions contain the namespace and job ID. Unit and cgroup identities are checked before adoption and again before any stop. A reboot changes the boot identity, allowing verified lost executions to finish as `lost`.

The queue is a durable JSON ledger, not a generic workflow engine. There are no DAGs, retries, remote workers, network MCP endpoints, resource-policy daemons, metrics exporters, deployments, or autostart installation. The optional [Codex stdio adapter](CODEX.md) delegates to the CLI and adds no scheduling authority. `systemd` supplies the native execution/timeout/descendant-control substrate. No privileged controller setup is attempted.

## Module boundaries

- `model`: strict versioned schemas and validation; job/resource/ownership identities.
- `scheduler`: pure FIFO/backfill admission using full limits, keys, and live headroom.
- `store`: owned private state, fsync/atomic replacement, client lock and runner lock.
- `engine`: durable transition ordering, admission, recovery, cancellation, cleanup.
- `systemd`: read-only capability checks, bounded control calls, native cgroup verification, literal exec.
- `main`: CLI operations; the internal exec entry runs only with an existing live intent in the expected native cgroup.

Systemd calls occur outside the registry lock. Starting intent is persisted before the start call. Cancellation is merged into a freshly locked state during transitions. The engine never retries `start` for a recorded intent. Errors fail closed for admission; other owned jobs still receive reconciliation attempts.

The store validates the durable registry and compares the complete fields and normalized format version before encoding a replacement. Writable opens and unchanged saves avoid allocating a serialized copy of the history. Changed state still uses file sync, atomic rename, and directory sync. Opening a store establishes the recovery directory barrier. A failed save requires a successful durable replacement before another save on the same store can return without writing.

Launch validation and the internal exec guard hold a validated, directory-synced registry under the writer lock without allocating a serialized history cache. Recovery reads use the same lightweight guard, move the registry instead of cloning it, and release old snapshots before writable opens. These read-only guards cannot save state.

Protected-transition checks use ordered job-ID lookups in validated registries rather than rescanning history for each prior job. Removing ordinary records leaves protected identities and bindings unchanged, even when IDs have gaps.

Admission retains only the initial active job IDs and required configuration values across reconciliation. Full registry snapshots used for headroom and finite-window selection are released before the next load or persistence step. Reconciliation releases each ownership-check snapshot before opening a transition store or resuming launch recovery; only the completion namespace is retained for the final write. After a successful save, the complete registry moves to the launch call without another clone. Retained history and durable transition ordering are unchanged; memory still scales with the ledger and serialization buffers. The optional retained reservation is boxed so its potentially large release receipt does not occupy inline space in every historical job. This changes Rust allocation layout without changing the JSON representation. Unchanged saves compare the canonical serialization with the durable byte snapshot through a streaming writer, avoiding a second full serialized buffer. The byte cache is released before decoding the durable prior and rebuilt afterward, so those large allocations do not overlap. Prior-state validation and protected-transition checks still precede every no-op return or replacement; a cache match alone never accepts a save.

## Admission invariants

For every start, all jobs for which `Job::reserves_resources()` is true—including terminal jobs with an unreleased retained reservation—plus the new job must fit every configured budget dimension and `max_parallel`. Their exclusive keys must be disjoint. Admission charges the new job's full hard limits, not average estimates. Overflow blocks admission. Resource reservation and active execution are separate: a terminal held job consumes capacity but is not rerun or reconciled as an active unit.

Live memory availability is the minimum of host `MemAvailable` and finite ancestor cgroup memory headroom. The interactive reserve and total held memory reservations are charged against that value. This double-counts resident dispatched memory conservatively rather than trying to infer precisely reclaimable memory. Live disk availability similarly charges all declared reservations and preserves the floor. Neither check guarantees a reservation against unrelated external processes; they supplement the operator's allocation budget.

## Retained reservations

An opt-in `JobSpec.retention` policy contains an `acceptor` key and requires a
stable `request_id`. Omitted retention fields preserve the ordinary serialized
job shape and automatic release after verified cleanup. A queued opt-in job holds
no capacity. When its `queued → starting` intent is durably admitted, the job gets
an immutable reservation identity. That hold is distinct from `phase`: it remains
counted after a terminal result, including `lost`, and through cancellation,
recovery, completion observation, and ACK. It still charges full limits,
`max_parallel`, and exclusive keys, while active reconciliation uses the phase
predicate and does not restart a terminal job.

`Store::save` compares protected updates against the current durable prior record
under the registry lock. Public edits to `Store.registry` cannot delete the hold,
change its identity or accepted spec/request/config, roll it back, or forge a
release receipt. Only crate-internal scheduler admission can publish a new hold;
retained execution-phase transitions use the engine/recovery paths after their
owned lifecycle checks. Ordinary saves cannot mint retained admission or persist
cleanup progression or a terminal result for an admitted retained job. Job completion and ordinary cancellation, recovery, ACK, or
configuration paths cannot release it. Configuration is blocked while any job is
active or a retained reservation is pending. After release, later configuration
changes do not alter the config snapshot kept in the immutable release receipt.

Release is a separate exact operation through `store::release_reservation_exact`,
the CLI, or the MCP tool, using the typed `ReleaseRequest` documented in
[the Codex tool contract](CODEX.md). It binds the current namespace, job,
request, spec, config, reservation, canonical terminal completion, boot/unit/cgroup,
evidence identity and digest, and acceptor key. The framework checks consistency;
the caller independently verifies ownership, closure, usage, and result evidence
before requesting release. An evidence ID, digest, or acceptor key is not proof of
acceptance. There is no ACK alias, global release, or force-clear path.

The first release must pass exact current-state checks and its durable persistence
barrier. Repeating the identical already durable request observes the saved receipt,
including after later config changes; a different or stale request is refused. A
failure after file replacement can mean release committed. Observe the exact job
or retry the identical request; the caller must not assume rollback or create a
new identity. The immutable receipt and canonical completion remain saved; ACK
bookkeeping can only advance monotonically.

The exact terminal release uses the same registry writer lock as admission and
reconciliation; it does not require stopping the foreground runner. Admission
therefore observes the pending hold or the committed release. A stale ordinary
save cannot remove or restore a release receipt, and writer contention leaves the
release unattempted rather than partially accepting different bindings.

Optional `JobSpec.host_limits` supplies the native CPU, memory, and task caps
inside the aggregate `limits` reservation. It requires retention and cannot
exceed the aggregate or fall below native minima. Both manager enqueue and the
final execution wrapper use these host caps. Scheduling and retained accounting
continue to charge the aggregate, including cooperative disk. The caller owns
external resource limits and independent closure evidence.

Optional fields are omitted when inactive, but opted-in records may be rejected by
older strict readers. That fail-closed response is not operational compatibility.
Never strip retention fields or clear a hold to pass state through an older reader;
no format version, layout, reset, or migration is introduced for this feature.

## Exact-target pass

`run-job --once` and `dispatcher_run_exact_once` perform one admission or
reconciliation pass for a caller-selected job. The caller supplies a positive job
ID, exact namespace and stored request ID, the full typed `JobSpec`, the complete
typed `Config`, and a finite absolute Unix admission deadline. Under the existing
registry lock, the store checks the target and every binding before effects; typed
equality uses the existing schemas rather than a new hash protocol. The pass holds
the existing runner lock for its full duration.

For a queued target, execution-enabled state, full hard-limit reservations, live
headroom, exclusive keys, deadline, admission window, and normal FIFO/bounded-
backfill barriers still apply. The target starts only if ordinary selection would
choose that same job. If selection would choose a peer or a fairness barrier blocks
it, the pass returns the requested target held. It does not admit an alternative
or mutate peer records or invoke peer manager hooks; expired queued peers may be
excluded from selection without changing their records.

Because this pass cannot update peer bypass counters, it conservatively holds if
admitting the target would require advancing any earlier live, uncancelled queued
peer whose job deadline has not expired, even if that peer falls outside this
pass's admission window. Deadline-expired, cancelled, terminal, and active peers
do not create this fairness barrier.

For a bound `starting`, `running`, or `cleaning` target, the pass performs only that
target's existing ownership, boot, cgroup, recovery, and cleanup checks. An
uncertain start retains its reservation and is never replayed automatically. A
terminal target returns its stable completion without implicit ACK. The finite
admission window applies only to queued admission, so same-target cleanup continues
after it expires. Each call ends after one pass: it is not a supervisor, and the
caller retains finite custody and separately authorized same-target follow-ups
until cleanup is verified. `wait` is observational only. Exact-target mode must not
fall back to the queue-wide `run` or `run --once` path.

## Execution invariants

The job unit has CPU quota, memory limit, zero swap, OOM grouping, task limit, no privilege gain, no restart, native runtime timeout, cgroup-wide kill, bounded stop grace, and disabled core dumps. Its initial command is the dispatcher's internal wrapper. The wrapper checks actual native limits and cwd inode identity, then uses `Command::exec` with exact argv and an explicit environment.

Before the no-block manager enqueue and again before final payload execution, the
backend checks current durable intent instead of trusting a caller's older
Registry/Job snapshot. Start retries brief writer contention for five seconds;
the native launcher supplies the job's admitted runtime as final exec's finite
writer retry window. A slow durable disk commit must not impose an unrelated
five-second payload-start limit. Native `RuntimeMaxSec` includes this waiting:
acquiring the guard does not restart or extend the job timer. The internal CLI's
legacy invocation without the explicit window retains its five-second default.
A successfully acquired,
validated snapshot is accepted even when reading and validating it takes longer
than that window. Snapshot loading remains inside the native job timeout, and
the absolute execution deadline is checked before payload execution. The wrapper
checks identity and native limits,
linearizes the launch/cancel decision under that guard, then releases it before
executing user argv. A cancellation recorded after that decision proceeds through
ordinary owned-unit reconciliation; it is not guaranteed to precede exec. The
original deadline includes guard waiting, with no added attempt or time window.

Native preparation retries brief writer contention. Only preparation errors
before any manager enqueue are typed `StartNotAttempted`. The engine records the
cause and checks same-boot saved identity, unit absence, and whole-cgroup absence
before durably entering ordinary failed/cancelled cleanup. It then repeats the
normal ownership and descendant checks before terminal completion. A retained
reservation remains held. Enqueue errors and uncertain observations keep their
original conservative launch state; a crash before the known cleanup transition
does too. Error-message text alone never selects the known-refusal path.

Terminal success requires main-process exit success plus verified descendant cleanup. Failed native verification becomes a failed unit and is reconciled normally. No PID-only or process-group fallback exists. Missing controls or permissions stop execution.

The ledger field `cleanup_outcome` retains the pending terminal job result when a job enters `cleaning`. For example, an uncancelled command that exits unsuccessfully can record `cleanup_outcome: failed` before its descendants are retired. Once the owned unit is stopped and its cgroup is empty or absent, the engine publishes `phase: failed` and the failed completion. The field does not indicate whether cleanup itself succeeded. A cleanup error leaves the job in `cleaning` with its reservation retained; inspect `last_error` and native unit/cgroup evidence when investigating that state.

## Known limits

- Same-user cooperation; an executable can interact with other user services or deliberately close/escape resource controls. Strong sandboxing needs a separate security design.
- Host CPU allocation and existing external lease keys are operator-managed. Configured keys are not external file-lock bridges. Multiple states require disjoint operator allocations.
- Disk declarations are cooperative and single-filesystem. Monitoring cannot prevent a rapid allocation or redirected output between samples. Journal storage may live on a different filesystem; the operator must account for it separately.
- An absent uncertain launch on the same boot retains its reservation until the original unit appears or the machine reboots. This intentionally avoids retrying or prematurely releasing a possibly accepted command.
- Units can finish while the dispatcher is offline. Native caps/timeouts remain effective, but cleanup accounting and new admissions resume only on `run`/`reconcile`.
- Memory admission is conservative; it may temporarily leave CPU capacity unused while RAM headroom is constrained. Resource prediction/adaptive overcommit is outside the MVP.
- JSON state grows with retained job history; there is no automatic purge. Job history/log references preserve inspectability. A future bounded archive command can be added after runtime validation.
- Output files belong to callers and are never deleted by the dispatcher. Use separate, sufficiently long tmp-ttl leases for disposable output.

## Later extensions

After native evidence passes, consider a narrowly scoped user service for the foreground dispatcher, explicit external lease integration, and a local MCP adapter exposing submit/status/cancel only to an authorized client. Each requires scoped approval and keeps the execution-policy boundary intact. Remote execution/public listeners and privileged host policy remain outside this project.
