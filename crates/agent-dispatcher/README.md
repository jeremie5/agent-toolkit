# agent-dispatcher

A small Linux CLI that queues already authorized agent commands and runs compatible jobs concurrently within an explicit resource budget. Agents submit an estimate, hard limits, literal argv, a working directory, timeout, and optional exclusive keys. A foreground dispatcher handles admission and recovery.

The example configuration keeps execution disabled. An optional [Codex skill and local MCP adapter](docs/CODEX.md) can be installed separately. Installing the adapter does not initialize state, start a runner, or execute queued work.

## Resource model

| Resource | Admission | Enforcement |
| --- | --- | --- |
| CPU | Sum of declared quota limits, in millicpus (1000 = one CPU) | systemd `CPUQuota` / cgroup `cpu.max` |
| RAM | Sum of declared memory limits; live availability must also leave the interactive reserve | `MemoryMax`, `MemorySwapMax=0`, group OOM behavior |
| Processes/threads | Sum of declared task limits | `TasksMax` / cgroup `pids.max` |
| Disk | Sum of declared output reservations plus a live free-space floor on one filesystem | Cooperative declarations; floor monitoring stops owned jobs |
| Exclusive keys | One holder per key within this state | Durable queue ownership |

Admission reserves **full hard limits**, even when estimates are smaller. Estimates are retained as planning metadata, with `estimate <= limits` required. This deliberately prevents optimistic estimates from allowing jobs whose combined worst-case native limits exceed the budget. CPU quotas constrain CPU time; they do not assign physical cores. There is no CPU pinning, GPU allocation, network policy, I/O throttling, or hard disk quota in this MVP.

A submitted `JobSpec` may opt into a retained reservation with `retention: {"acceptor":"<stable-key>"}` and a stable `request_id`. The hold begins only when the job is durably admitted as `starting`; a queued job does not reserve capacity. An unreleased hold remains charged against full limits, `max_parallel`, and exclusive keys after the job reaches a terminal phase. Jobs without `retention` keep the existing automatic release after verified cleanup.

For caller-owned work in an external service, `limits` can reserve the complete
host-plus-external envelope while optional `host_limits` sets smaller native
process caps. It contains `cpu_millis`, `memory_bytes`, and `tasks`; each must meet
the normal native minimum and fit within `limits`. This option requires
`retention` so capacity stays charged until external cleanup is independently
accepted. The dispatcher applies and verifies the host caps before payload
execution. The caller must enforce the remaining external budget and verify its
cleanup; external service processes do not become descendants of the job.
Disk remains a cooperative aggregate declaration. Without `host_limits`, native
caps and serialized jobs keep their previous behavior.

The scheduler scans FIFO and backfills compatible jobs. Each skipped older job accumulates a bypass count. Once that count reaches the configured limit, it forms a barrier until it can run, preventing a stream of smaller jobs from starving it. A job larger than the configured budget is rejected at submission.

Unrelated external workloads remain outside the queue's ledger. Set the budget after subtracting their allocations, retain their existing leases, and use the live RAM/disk checks as additional safeguards. Exclusive keys coordinate jobs in **one dispatcher state only**; they do not acquire existing applications' file locks. Multiple dispatcher states have separate budgets and must be allocated disjoint host capacity by their operator. A state initialized with execution disabled can still accept and cancel queued work.

## Requirements and boundaries

- Linux with unified cgroup v2, systemd **254+**, and a regular user's accessible systemd manager.
- CPU, memory, and PID controllers delegated and enabled at the user manager. `doctor` checks this read-only and fails if support is unavailable.
- A private, owned `0700` state directory; owned `0600` files. State paths and canonical working directories reject symlink components and systemd path specifiers.
- An explicitly chosen budget, interactive RAM reserve, output filesystem, free-space floor, and existing authorization for each command.
- Rust/Cargo to build later. Runtime uses `/usr/bin/systemd-run`, `/usr/bin/systemctl`, and optionally `/usr/bin/journalctl`.

The control plane and jobs run under the same Unix user and rely on cooperative processes. Commands can access that user's files and services, and a malicious same-user process could tamper with state or escape a cgroup through another service. This is **not a security sandbox**. `NoNewPrivileges` prevents gaining privileges through setuid/file capabilities, but it does not replace permission review, connector authorization, or an agent's execution policy. `authorization_ref` records an existing approval/task reference; it cannot approve a command, obtain escalations, or bypass a blocked action.

There is no public listener. Local CLI users and the optional stdio MCP adapter submit commands through the same CLI validation and explicit state access. Preserve state while any reservation is active. Production state must not sit under an expiring scratch lease. Controlled acceptance uses a task lease much longer than its native runtime limits; retain or renew that lease if cleanup remains unresolved.

## Build and inspect, when a resource lane is available

Dependencies are defined by the workspace manifest and pinned in the workspace `Cargo.lock`.

Registry JSON reads use buffered I/O so large job histories do not require a separate file read for every byte.

```sh
# Run from the workspace root. CARGO_TARGET_DIR selects the shared output path.
CARGO_BUILD_JOBS=1 cargo test --offline --locked -p agent-dispatcher --all-targets
CARGO_BUILD_JOBS=1 cargo clippy --offline --locked -p agent-dispatcher --all-targets -- -D warnings
cargo fmt --check -p agent-dispatcher
CARGO_BUILD_JOBS=1 cargo build --offline --locked -p agent-dispatcher --bins

target_dir="${CARGO_TARGET_DIR:-target}"
"$target_dir/debug/agent-dispatcher" doctor
```

`cargo test` uses simulated backends and isolated temporary state. It does not launch systemd services or execute submitted user commands. The `dispatch-probe` binary is an explicit manual acceptance fixture.

## Use

Copy and edit [examples/config.json](examples/config.json). Choose an existing canonical `disk_path` on the filesystem where jobs will write their output. Its resource values are placeholders, not a host-wide allocation policy. Set `execution_enabled` to `true` only for a scoped, authorized resource allocation before initializing a new state.

```sh
agent-dispatcher --state-dir /absolute/private/state init --config /path/to/config.json
agent-dispatcher --state-dir /absolute/private/state configure --config /path/to/updated-config.json
agent-dispatcher --state-dir /absolute/private/state submit --spec /path/to/job.json
agent-dispatcher --state-dir /absolute/private/state status
agent-dispatcher --state-dir /absolute/private/state status --unfinished
agent-dispatcher --state-dir /absolute/private/state run
```

During quiet polls, a long-lived `run` checks the identity and metadata of its
last verified idle snapshot instead of repeatedly decoding the retained history.
The token comes from a successful locked read and directory-sync barrier, pins
the directory and registry files, and is checked under the writer lock. A changed
snapshot, queued job or held reservation requires normal reconciliation. A
post-rename interrupted write therefore still goes through the existing durable
read before reuse. Signal, drain-file and finite-deadline checks continue on
every poll. Single-pass commands keep their ordinary full validation path.

### Run one exact target

When a caller is authorized to advance only one known queue item, use the
single-target pass instead of a queue-wide pass:

```sh
agent-dispatcher --state-dir /absolute/private/state run-job --once --request /path/to/expected.json
```

`--once` is required. The typed request binds the positive `job_id`, exact
32-character namespace, stored request ID, complete existing `JobSpec`, complete
existing `Config`, and a finite absolute Unix admission deadline. The pass compares
those bindings under the state lock and uses the existing runner lock and ordinary
admission rules. It admits only that target when normal FIFO/backfill selection
would choose it; otherwise it returns the target held and leaves peer records and
manager hooks untouched. A held or unavailable exact-target request must not fall
back to `run` or `run --once`, which can select other jobs.
Even when ordinary selection would choose the target, exact mode holds if backfilling
would change an earlier peer's bypass counter; see [the fairness rule](docs/DESIGN.md).

Each call is one pass. Active exact-target work follows the existing guarded
reconciliation and cleanup path, including after the queued-admission deadline;
callers retain finite custody and independently authorized same-target follow-ups
until cleanup is verified. `wait` observes a job and does not drive cleanup. See
[the Codex tool contract](docs/CODEX.md) and [the target lifecycle](docs/DESIGN.md).

Use [examples/job.json](examples/job.json) as the job format. An absolute executable path is required. Each argument is passed literally without a shell or environment expansion. Environment variables are explicit; the final command receives no inherited user-manager environment, so supply necessary `PATH`, `HOME`, toolchain, offline mode, or application variables yourself. Working-directory device/inode identity is checked again inside the job cgroup before executing the command. Job output must stay on the configured filesystem; the dispatcher cannot infer arbitrary output paths.

`configure` updates resource policy in an existing version-2 or version-3 state after its dispatcher has stopped. Jobs must be queued or terminal, and no active job or unreleased retained reservation may remain; each queued job must fit the proposed budget. Terminal history without a pending hold does not reserve capacity. After an exact release, configuration may change without changing the config snapshot in the durable release receipt. The command cannot change `disk_path` or `execution_enabled`; it does not relocate state or enable execution. The response contains the config and state counters, not job history. Before increasing a budget, the operator must allocate the additional host capacity and update external reservations so the queue's declared limits remain disjoint from other workloads. Configuration changes update the queue ledger only; they do not allocate host resources.

Update all runners and clients before reducing a budget below historical job limits. Older clients validate completed jobs against the current budget and can reject the retained history after such a reduction.

```sh
agent-dispatcher --state-dir /absolute/private/state status 1
agent-dispatcher --state-dir /absolute/private/state logs 1
agent-dispatcher --state-dir /absolute/private/state logs 1 --show
agent-dispatcher --state-dir /absolute/private/state usage 1
agent-dispatcher --state-dir /absolute/private/state cancel 1
agent-dispatcher --state-dir /absolute/private/state reconcile
```

`cancel` immediately terminates a queued job's state. For an active job it durably records a request; `run` or `reconcile` then stops that job's entire owned cgroup and verifies descendant cleanup. `reconcile` handles existing jobs without admitting new work. `run --once` performs one pass and may launch multiple compatible jobs; future passes are needed to observe completion and release ordinary phase-based reservations. An opted-in retained reservation remains after terminal completion until explicitly released.

`cleanup_outcome` stores the intended terminal **job phase** before cleanup. For
example, `cleanup_outcome: "failed"` records a failed job; it does not report a
cleanup failure. An admitted job receives its durable completion after verified
descendant cleanup. Unresolved work retains a resource-holding phase and can
report details in `last_error`. Read `phase` and `completion` to determine the
dispatcher lifecycle, and verify any external services owned by the job separately.

### Retained reservations

An opted-in reservation remains counted through completion, cancellation, recovery,
and ACK. After independently accepting the exact job's ownership, closure, usage,
and result evidence, release it with a typed `ReleaseRequest`:

```sh
agent-dispatcher --state-dir /absolute/private/state release-reservation --request /path/to/release.json
```

The equivalent MCP tool is `dispatcher_release_reservation_exact`. The request
binds the job, namespace, request ID, full spec and config, hold ID, canonical
terminal completion, boot/unit/cgroup identity, evidence ID and digest, and the
acceptor key. This is a consistency check: the framework does not decide whether
the evidence proves acceptance. See the complete field contract in
[the Codex tool contract](docs/CODEX.md). ACK is consumer bookkeeping and never
releases a retained reservation. A failed response after durable replacement may
mean release committed; inspect the exact job or retry the identical request.
Release takes the registry writer lock without waiting and can run while the
foreground coordinator keeps its runner custody. A busy writer leaves the request
unattempted; retry the identical request. Admission sees either the pending hold
or its durable release under that same lock. Keep the external allocation
reserved through acceptance and durable release.

### Retained resource accounting

`usage ID` reads structured systemd manager accounting for that exact job's unit
and boot. It does not launch work, change queue state or alter reservations.
The response uses `format: "agent-dispatcher.usage.v1"`, with `status`, `reason`,
the job identity and these nullable measurements:

| Field | Unit and scope |
| --- | --- |
| `memory_peak_bytes` | Peak memory charged to the unit's cgroup, including descendants and charged cache; not one process's RSS |
| `memory_swap_peak_bytes` | Peak swap charged to the unit's cgroup |
| `cpu_usage_ns` | Accumulated CPU nanoseconds, which can exceed elapsed wall time across multiple CPUs |
| `recorded_at_unix_micros` | Timestamp of the retained accounting record |

Started, unfinished jobs report `pending`. Jobs that never started, absent
accounting records, and records without usable counters report `unavailable`
with a reason. Missing counters are `null`; an observed zero remains `0`.
Journal retention, systemd version, enabled accounting and the manager's log
level can affect availability. Retry the same read if a just-finished job's
accounting record has not appeared yet.

A short or small job may never produce a retained summary. Some systemd
versions start resource-summary messages at debug level and raise their level
only when resource counters exceed thresholds. An info-level manager
can therefore omit a summary even with accounting enabled. Repeated reads
cannot recover a record that was never logged. Worker-collected cgroup counters
are separate evidence and must not be substituted for missing manager counters.

Only the manager's accounting event for the saved unit, boot and current user is
accepted. Ordinary job log messages are excluded, and raw log content is not
returned. The systemd [resource accounting implementation](https://github.com/systemd/systemd/blob/v259/src/core/unit.c)
emits these counters as structured fields; underscore-prefixed origin fields are
[journal-supplied metadata](https://www.freedesktop.org/software/systemd/man/258/systemd.journal-fields.html).
Availability does not establish job success, OOM cause or descendant cleanup;
use the job's exit/completion facts for those decisions. The command reads
existing version-2 and version-3 registries without migrating them.

An unresolved same-boot `starting` intent deliberately retains its reservation
when its unit is absent. `recover-launch` provides durable execution revocation
and an acknowledged exact-unit runtime mask;
it reports unknown outcomes as `lost`, without replay. It requires reviewed
systemd259 behavior and migrates recovery state to version3, incompatible with
binaries limited to older registry versions. See the
[launch recovery procedure](docs/LAUNCH-RECOVERY.md).

A known refusal before any manager enqueue follows ordinary failed-job cleanup:
the backend reports typed `StartNotAttempted`, and the engine verifies the saved
boot/cgroup identity, absent unit, and empty cgroup before publishing a terminal
result. Brief registry-writer contention is retried first. Errors during or after
enqueue remain uncertain and retain their launch intent. No case automatically
replays a command. Retained reservations still require independent acceptance
and exact release after a known pre-enqueue failure.

`status --unfinished` returns all nonterminal jobs, including queued work, plus terminal jobs with a pending retained reservation or no completion record; it also reports `completed_jobs_omitted`. Filtering happens before serialization; the persisted history is retained. Plain `status` includes full history and `status ID` returns one complete job. The flag cannot be combined with an ID.

Job stdout/stderr goes to the user's journal; status records a stable `journal:user-unit:…` reference plus the exit result. Logs are subject to journald retention and rate limits. This project does not install or change journal settings. Include output and log volume in disk declarations; log references do not guarantee perpetual log retention.

The CLI supports `submit --request-id`, reconnectable `wait`, and consumer-scoped `ack`. See [the wait/result contract](docs/WAIT.md) for delivery, disconnect, cleanup, and state-version behavior. Select compatible binaries for the existing state; routine jobs do not require a new queue or a copy of the complete build tree.

Interrupting the foreground dispatcher stops admission and leaves job units managed by systemd. Their native limits and `RuntimeMaxSec` continue to apply. Restart `run` or invoke `reconcile` against the same state to finish cleanup. Runtime timeout is native/monotonic; stored timestamps use Unix wall-clock seconds for reporting and an additional conservative timeout check.

## Durability and recovery

Registry mutations use an advisory file lock, atomic JSON replacement, file fsync, and directory fsync. A separate lifetime lock permits one dispatcher per state while keeping clients responsive during systemd calls. Invalid state is preserved and reported, never reset silently.

The transition is `queued → starting → running → cleaning → terminal`. Before launching, the dispatcher persists a unique unit name, ownership description, boot ID, cgroup identity, and reservation. A wrapper inside that cgroup reads the atomic intent and verifies finite kernel CPU, RAM, swap, and PID limits plus effective `NoNewPrivileges` before replacing itself with the exact user command.

`cleanup_outcome` stores the intended terminal job result during cleanup; it is not a cleanup-success flag. A failed command can therefore retain `cleanup_outcome: failed` after verified cleanup. Unresolved cleanup remains `phase: cleaning`, retains reservations, and has no terminal completion. Read the terminal `phase` and `completion` for the durable job result.

The original unit is adopted after restart; commands are never automatically retried. Cleanup intent is persisted before stopping the unit. `KillMode=control-group`, a bounded TERM grace, and SIGKILL handle descendants. A unit must be inactive/failed and its exact cgroup must report `populated 0` or be absent before the terminal transition releases the ordinary phase-based reservation. An opted-in retained reservation remains charged independently of the terminal phase until its exact release is durably recorded. Failed or uncertain cleanup keeps its reservation and blocks new admissions while still attempting other owned jobs' reconciliation.

An uncertain `starting` intent whose unit is absent on the same boot remains reserved. This covers a crash around an asynchronous D-Bus start request without assuming absence means execution never occurred. It resolves when the unit appears, or after a changed boot ID and verified absence of both unit and cgroup. There is no unsafe force-release command. Preserve state and inspect its `last_error`; a reboot is the conservative recovery for an absent unresolved start. Replacing a running state/configuration manually is unsupported.

The disk floor is sampled before admission and each reconciliation pass. Crossing it stops owned jobs and prevents new admissions. A job can exhaust disk between samples or write elsewhere; the cooperative reservation is not an enforceable disk quota. Workspace/output deletion is outside this tool: verified cleanup means **process descendants**, not removal of user files. Use independently authorized tmp-ttl leases for disposable output with deadlines longer than the job and recovery window.

## Validation

Tests cover concurrent admission at full limits, overflow, independent resource constraints, exclusive keys, bounded backfill, live reserves, durable literal argv/cancellation, corruption preservation, one-runner locking, restart adoption, uncertain starts, foreign-unit rejection, successful-main descendant cleanup, timeout, and disk-floor cancellation. A subprocess crash after fsynced admission and before backend launch confirms that the original intent survives without duplicate execution. The subprocess fixture is ignored as a standalone test and invoked by its parent test.

The manual [native acceptance runner](tests/native_acceptance.py) is deliberately separate. Once both a build lane and tiny-job execution are authorized, run it with previously built binaries and a dedicated tmp-ttl scratch directory. Do not run it while another task owns the shared build/resource lane.

```sh
target_dir="${CARGO_TARGET_DIR:-target}"
python3 crates/agent-dispatcher/tests/native_acceptance.py \
  --dispatcher "$target_dir/debug/agent-dispatcher" \
  --probe "$target_dir/debug/dispatch-probe" \
  --scratch /absolute/task-owned/registered-scratch \
  --interactive-memory-reserve-bytes "$INTERACTIVE_MEMORY_RESERVE_BYTES" \
  --minimum-free-bytes "$MINIMUM_FREE_BYTES" \
  --execute-authorized
```

Set the two values from the current host and authorized allocation before running the command. The runner creates real systemd user units and includes CPU, memory-pressure, and free-space fixtures. Review its configured limits and free-space checks before use; run only when they fit an explicitly authorized controller and the current host reserve. Do not run a compiler concurrently with native probes.

The runner exercises process overlap, kernel caps, admission accounting, exclusive serialization, literal arguments, restart adoption, descendant cleanup, native timeout, CPU throttling, memory pressure, fairness, and disk-floor cancellation. It writes evidence under the supplied scratch directory and uses isolated state. It does not install a global policy.

Native acceptance evidence applies only to the exact binary, state, and environment recorded by that run. Test definitions or ordinary Rust results do not establish that an installed binary or a production workload has the same behavior.

See [docs/VALIDATION.md](docs/VALIDATION.md) for the test procedure and evidence boundaries, and [docs/DESIGN.md](docs/DESIGN.md) for implementation boundaries.
