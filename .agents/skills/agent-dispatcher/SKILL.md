---
name: agent-dispatcher
description: Run substantial agent builds, test suites, simulations, and QA on Linux through Dispatcher with resource limits, reconnectable completion, and verified cleanup.
---

# Agent dispatcher

Use the typed `dispatcher_*` tools on Agent Toolkit or the standalone Dispatcher service. The equivalent CLI is
`agent-dispatcher --state-dir /absolute/private/state COMMAND`. Run `dispatcher_doctor`
before new host setup. Every queue operation takes an explicit absolute state path.

Submit the outer command that starts the expensive work, including an npm
script, a test runner, or a release coordinator. Its native children inherit
the job's cgroup. Starting that command in a desktop shell charges the work
to the desktop. A hand-made systemd scope can cap a process but bypasses the
queue's admission and reservations.

## Resource allocation and state

Inspect existing state with `agent-dispatcher --state-dir "$state" status --unfinished`
and check whether its standing runner is active. Use its installed
binary and state version consistently. Do not migrate, reset, or replace an active
state. For a new state, use `dispatcher_init` with the full operator-allocated config
from [config.json](references/config.json). Resolve its disk_path and resource values
against live host capacity and existing allocations. Example values are illustrative.
Initialization and skill/MCP installation do not authorize job execution.

Admission reserves full hard limits, not estimates. CPU millicpus are quota units
(1000 = one CPU). RAM and task limits are native; disk reservations are cooperative.
Exclusive keys apply within one state only. Subtract external workloads from a new
allocation and retain existing resource leases. Keep persistent state outside tmp-ttl.

For jobs that also own external resources, `host_limits` can cap the native
process below the total admitted `limits`. This requires a retained reservation.
Admission charges the full allocation. The caller enforces the external caps
and verifies external cleanup. All readers and runners sharing the state must
support these fields before a job uses them.

## Submit and run

Use [job.json](references/job.json) as the CLI JobSpec shape. Supply an existing
authorization reference, absolute executable, literal argv, canonical cwd, explicit
environment, estimate <= limits, finite timeout, and relevant exclusive keys. Shell
expansion is absent; explicitly supply required PATH/HOME/toolchain variables.
Put disposable outputs in a task-owned lease that outlives execution and recovery.

Submit with a stable request_id. If its response is lost, submit the identical spec
with the same key to retrieve the original ID; do not invent another request key.
On a standing lane, submit and wait for that job. For an owner-driven lane,
use the authorized runner or the exact-target operation below. If capacity
is unavailable, keep the same job ID while resolving admission.
Submission only queues. `dispatcher_run_once` explicitly admits compatible jobs and
reconciles them; it can start multiple queued jobs. Keep the allocated lane and
runner custody while active work still needs cleanup. An opted-in retained
reservation can continue consuming capacity after active work ends. For sustained
execution use the CLI foreground runner in a supervised tool session:

```sh
agent-dispatcher --state-dir /absolute/private/state run \
  --until-unix EPOCH --drain-file /absolute/custody/drain.json
```

Choose the finite UTC boundary from the authorized resource lease. A signal or drain
stops new admission; the runner drains active jobs before exit. A one-pass MCP call
needs later passes or a foreground runner to finish reconciliation. `reconcile` admits
no new jobs. `cancel` records intent; active cancellation is complete only after
verified descendant cleanup. Unknown launches retain reservations: inspect the state
and recover under the CLI recovery contract; never automatically replay a command.

### When only one target is authorized

Use the exact-target pass when the caller may advance one specific queue item:

```sh
agent-dispatcher --state-dir /absolute/private/state run-job --once --request /path/to/expected.json
```

The request binds the target ID, namespace, stored request ID, complete existing
`JobSpec` and `Config`, plus a finite Unix admission deadline. Use
`dispatcher_run_exact_once` with the same bindings when that tool is exposed; see the
[tool contract](https://github.com/jeremie5/agent-toolkit/blob/main/crates/agent-dispatcher/docs/CODEX.md) for its fields. The caller independently
authorizes the exact command, resources, and lifecycle; `authorization_ref` is
metadata, not approval. If the exact target is held or the capability is unavailable,
do not switch to queue-wide `run` or `dispatcher_run_once`.
Even when ordinary selection would choose the target, exact mode holds if backfilling
would change an earlier peer's bypass counter; see the [fairness rule](https://github.com/jeremie5/agent-toolkit/blob/main/crates/agent-dispatcher/docs/DESIGN.md).

Each call is one pass. A bound active target can continue guarded reconciliation and
cleanup after the queued-admission deadline; keep finite custody and only the
separately authorized same-target follow-ups until cleanup is verified. `dispatcher_wait`
observes completion but does not drive cleanup.

## Retained reservations

When capacity must remain held for post-run result acceptance, set
`retention: {"acceptor":"<stable-key>"}` in the submitted `JobSpec` and use a
stable `request_id`. The hold begins on admission and remains counted after
terminal completion. Completion, ACK, cancellation, recovery, and `wait` do not
release it. After independently verifying the exact job's ownership, closure,
usage, and result evidence, use the exact CLI `release-reservation` command or
`dispatcher_release_reservation_exact`; see the [typed request](https://github.com/jeremie5/agent-toolkit/blob/main/crates/agent-dispatcher/docs/CODEX.md).
Keep the external allocation reserved until acceptance and durable release.
Exact release takes the registry writer lock while the foreground runner keeps
custody. On writer contention or an uncertain reply, inspect the job and retry
the identical release request as needed. Use the CLI when the MCP tool is absent.

## Consume completion

`dispatcher_wait` accepts an observation budget of 0..30 seconds. Exit 124 means
completion was not observed; it does not establish that the job is still pending.
In a timed-out reply, `result.job: null` means no snapshot was obtained, including
when the shared CLI slot or registry lock was busy. A non-null job is the last
acquired snapshot and may already be stale. Reconnect to the same ID with a longer
wait or read its exact status; do not replay the job because observation timed out.
An in-progress snapshot read/sync may finish after the observation budget.
Exit 0 means completion was read: inspect its outcome, exit facts and log reference.
A disconnected waiter does not cancel the job or wake an agent whose turn ended.
Retrieve journal output with CLI `logs ID --show` while retention permits.

When diagnosing resource failures, prefer `dispatcher_usage(state_dir, job_id)`
or CLI `usage ID` before adding a custom observer. It reads retained manager
accounting for the exact job after cleanup, including peak cgroup memory/swap
bytes and accumulated CPU nanoseconds. Memory includes charged cache and
descendants, not just process RSS. Pending/unavailable reports and null counters
are not zero. Accounting does not establish job success, OOM cause or cleanup;
keep using the exit and completion facts for those decisions. Use the installed
CLI if an existing chat's tool catalog has not refreshed.

Deduplicate downstream effects by completion_id, accept the result, then `dispatcher_ack`
with that exact ID and a stable consumer. If the job owned external services, also
verify their cleanup before acknowledging the overall work. ACK does not delete
facts or release a retained reservation.

`cleanup_outcome` is the intended terminal job phase saved before cleanup.
Its value `failed` describes the job outcome. For an admitted job, a durable
completion follows descendant cleanup verification; unresolved work retains a
resource-holding phase. Use `phase`, `completion` and `last_error` to read this
lifecycle rather than treating `cleanup_outcome` as a cleanup-success flag.
