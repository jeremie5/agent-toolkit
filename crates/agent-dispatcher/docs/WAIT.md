# Submit, wait, and acknowledge

Bounded local compilation, all 39 tests, CLI checks, strict Clippy, and formatting
passed after repairing the reviewed durability races and wait lock contention.
Six deterministic regressions reproduced the durability failures before repair;
the fixed suite also checks zero/short deadlines and real CLI SIGINT while a
writer retains its lock. Independent review found no remaining actionable
findings in this scope. The reviewed binary is installed separately for future
migration jobs using fresh state; existing pilot binaries and version-1 states
remain preserved. No persistent service or automatic state migration is installed.

An agent submits already authorized work with a stable request key, then waits on
the returned job ID. A repeated key with an identical parsed spec returns the
existing job ID, even after a lost submit reply or a completed job. Reusing the
key for different work fails without changing state. A retry without a key still
creates a new job; the key is scoped to one dispatcher state namespace.
Request lookup reloads the snapshot under the registry lock and reestablishes
its directory-sync barrier before returning a recovered ID. A failed write
cannot turn an unsaved in-memory entry or an unconfirmed visible rename into a
successful retry response. Acknowledgement likewise requires a successful
recovery barrier before mutating completion, then syncs the new ack before reply.

```sh
agent-dispatcher --state-dir "$DISPATCH_STATE" submit \
  --spec job.json --request-id thread/task/request-1
agent-dispatcher --state-dir "$DISPATCH_STATE" wait 42 --timeout-seconds 1800
agent-dispatcher --state-dir "$DISPATCH_STATE" ack 42 \
  --completion-id NAMESPACE:42:completion:1 --consumer thread/task
```

`wait` tries the registry lock without blocking and validates each acquired snapshot, including
the directory-sync persistence barrier, then releases the lock before sleeping.
Readers recover an interrupted post-rename barrier before delivering completion;
a failed recovery sync returns an error. It does not dispatch, retry, or cancel
work. A disconnected waiter can
run `wait` again using the same ID. If the submit reply was lost, resubmit with
the same key to recover that ID. A wait timeout returns JSON `wait_timed_out`
and process exit 124; SIGINT/SIGTERM returns `wait_interrupted` and exit 130.
Both reports include the requested `job_id` and the last acquired `job` snapshot,
or `job: null` when contention prevented a snapshot. A zero-second wait makes
one nonblocking snapshot attempt; a busy writer immediately yields a timeout.
After contention, positive waits retry lock acquisition within the smaller of
the requested poll interval and 10 ms, bounded by the remaining deadline. A
successfully observed pending job retains the requested poll interval. This
reduces missed observation windows after brief writer locks; it does not
guarantee lock fairness or a snapshot before the deadline.
Positive deadlines and interruption checks remain responsive while a writer is
paused. No contended read bypasses the persistence barrier. The retry deadline does not preempt an acquired snapshot's decode or filesystem
sync, so an observation can finish after its requested timeout budget. This does
not extend the job's execution limits. The job continues under its existing
dispatcher/controller policy.

Within one CLI `wait` command, an already-durable pending job is cached between
polls. Each poll still acquires the writer lock nonblocking and compares the
pinned registry and directory identities and metadata. An unchanged snapshot
needs no further decode or directory sync. A changed snapshot must be read,
validated and directory-synced before its result is reported. The cache is bound
to the requested state path and job ID and retains one job rather than the
decoded registry. Its descriptors can keep a replaced registry inode open until
the next refresh or the command returns.

The cache is process-local. A new CLI invocation, including each zero-timeout
poll used by the current MCP adapter, establishes its own durable snapshot.
That adapter releases its shared CLI slot between polls so status, acknowledgement,
and submission calls can make progress during a wait. Passing the whole wait
duration through while holding that slot would change this behavior; the CLI
cache alone does not optimize MCP polling.
Status reads and native launch guards retain their existing persistence checks.
Synthetic polling measurements are workload-specific and do not establish a
general latency guarantee; see [validation guidance](VALIDATION.md) for the
current test procedure.

The MCP adapter's observation budget also includes waiting for its shared CLI
slot. A timed-out reply with `job: null` means no snapshot was obtained; the job
may already be complete. A non-null snapshot records the last observed state,
not a guarantee that it remains current. Reconnect to the same ID or request
exact status rather than resubmitting execution.

JSON-producing CLI commands emit their result directly: `status ID`, for example,
emits the job object. The MCP adapter wraps that value as
`{"exit_code": 0, "result": ...}`. Account for this boundary when consuming or
comparing the two interfaces.

Every completed wait returns JSON with the completion ID, final outcome, finish
timestamp, exit facts, log reference, and acknowledged consumers. Process exit 0
means a completion was read; inspect `outcome` to distinguish success, failure,
cancellation, timeout, and lost execution. Read references while their retention
permits; durable exit facts do not make journal output permanent. No command
executes a result reference or fetches private session data.

An execution completion is recorded in the same fsynced transition that publishes
the terminal phase, after dispatcher-owned descendant cleanup is verified.
Cancellation before launch produces a completion immediately. Running cancellation
and `cleaning` remain pending while ownership or descendants are unresolved.
Starting intents still retain reservations until existing reconciliation resolves
them; waiting does not start the job a second time after a restart.

External services allocated by a job remain outside the generic job cgroup. A
consumer must use the external owner's cleanup evidence before acknowledging a
result that depends on that allocation. Job completion alone does not prove
external cleanup.

Completion retrieval is at least once. The ID is stable across reconnects and
repeated waits. `ack` requires the exact completion ID and a named consumer, and
persists repeated acknowledgements idempotently. Different consumers acknowledge
independently. Acknowledgement means the consumer has accepted the result, not
that it was merely printed or a notification was attempted. A crash after
consumption but before acknowledgement may deliver the same ID again; consumers
must use that ID to deduplicate any downstream action. Acknowledgement never
deletes completion facts or releases still-held resources.

New source reads state versions 1 and 2 and writes version 2. Version 1 terminal
facts yield a deterministic completion without a read-side write; acknowledgement
materializes that record. Upgrade a state only after its prior controller is
drained/stopped, retaining a backup. Do not mix the current version-1 pilot binary
with writers of version 2. No active pilot state is upgraded by this preparation.

A blocking CLI/tool return can let an agent that is still waiting receive the
result. It cannot wake an agent whose turn has already ended. A completed-agent
notification requires a documented, authorized platform callback that can accept
a durable completion ID and acknowledge successful delivery. No such integration
is installed or claimed here; no guessed API, private session lookup, nested
agent execution, credentials, MCP registration, or persistent access change is
part of these source changes.

Finite runner custody is producer-owned: `run --until-unix EPOCH --drain-file /absolute/request.json` keeps the existing lifetime lock while reconciling jobs. A signal, drain file, or the UTC boundary stops admission; the process exits only after active execution and cleanup have released their reservations. A drain does not cancel queued jobs. An unresolved launch or failed cleanup retains custody and reports the existing error.

Optional JobSpec `deadline_unix` is an absolute UTC completion boundary. Admission and the native pre-exec guard require `timeout_seconds + cleanup_seconds + stop_grace_seconds` to fit it. An unstarted expired request completes as `timed_out`, retaining its spec and completion for inspection/ACK. Jobs too large for a runner's finite window stay queued for a successor; their source deadline remains binding. Existing specs default to no absolute deadline and zero additional cleanup reserve.
