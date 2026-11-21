# Codex skill and MCP integration

The optional Python stdio adapter delegates state, validation, resource admission,
execution and cleanup to an existing dispatcher binary. It uses the MCP Python SDK
1.26.0 and opens no listener. Loading the MCP server does not initialize state,
start a runner or execute queued work.

## Install

Use Python 3.10+, its venv/pip support, a Codex CLI on PATH, and a previously
validated dispatcher binary. From the workspace root:

```sh
python3 crates/agent-dispatcher/integrations/codex/install.py --dispatcher /absolute/validated/agent-dispatcher
codex mcp get agent-dispatcher
```

The installer copies a content-addressed binary into
`~/.local/share/agent-dispatcher/bin/`, creates the `~/.local/bin/agent-dispatcher`
pointer, installs SDK dependencies in `~/.local/share/agent-dispatcher/integration-venv`,
copies the adapter into that share directory, and copies the skill into
`${CODEX_HOME:-~/.codex}/skills/agent-dispatcher`. It registers `agent-dispatcher`
by updating only its TOML entry with absolute runtime and binary paths and this
user's XDG runtime directory/session bus address so systemd remains reachable under
an MCP host's filtered environment. The TOML writer preserves comments, unknown
settings, other servers, and existing dispatcher tool/approval policy. An existing
registration requires `--update`. The installer preserves the
source tree and active state. `--prefix` and `--codex-home` customize destinations;
`--update` refreshes this integration while retaining old immutable binaries.

Start a new Codex chat or restart the app to load the new MCP tools. The skill is
discoverable on the next turn as `$agent-dispatcher`.

## Tool contract

All queue operations require an explicit absolute `state_dir`. `dispatcher_init`
requires the complete [CLI config](../examples/config.json), including an explicitly
allocated budget and execution setting. No default queue or host allocation is created.

| Tool | Behavior |
| --- | --- |
| `dispatcher_doctor` | Read host capabilities |
| `dispatcher_init` | Initialize new private state with supplied config |
| `dispatcher_status` | Read unfinished jobs or one exact job; `include_completed=true` includes full history |
| `dispatcher_submit` | Queue supplied JobSpec with required stable request ID |
| `dispatcher_wait` | Observe cleanup/completion, at most 30 seconds per call |
| `dispatcher_ack` | Acknowledge exact completion for a named consumer |
| `dispatcher_release_reservation_exact` | Release one retained reservation using an exact typed request |
| `dispatcher_cancel` | Record cancellation intent |
| `dispatcher_run_once` | Explicitly admit/reconcile one pass; may launch multiple jobs |
| `dispatcher_run_exact_once` | Admit or reconcile one exact target in one pass |
| `dispatcher_reconcile` | Reconcile/cancel existing jobs without new admission |
| `dispatcher_logs` | Return the journal reference; CLI `logs ID --show` reads output |
| `dispatcher_usage` | Read retained systemd accounting for one exact job after cleanup |

Use the exact-target tool when the caller is authorized to advance one specific
queue item. Its equivalent CLI command is:

```sh
agent-dispatcher --state-dir /absolute/private/state run-job --once --request /path/to/expected.json
```

`--once` is mandatory. The JSON request is a strict typed object with these six
complete values; unknown fields are rejected:

| Field | Required binding |
| --- | --- |
| `job_id` | Positive `u64` job ID |
| `expected_namespace` | Exact 32-character ASCII hexadecimal namespace |
| `expected_request_id` | Exact stored request ID: 1–128 ASCII letters, digits, or `-_:./` |
| `expected_spec` | Full existing typed `JobSpec` |
| `expected_config` | Complete existing typed `Config` |
| `admission_until_unix` | Finite, nonzero absolute Unix epoch deadline in seconds |

The MCP signature is
`dispatcher_run_exact_once(state_dir, job_id, expected_namespace, expected_request_id, expected_spec, expected_config, admission_until_unix)`.
Spec and config values use the existing typed schemas and equality; there is no
new raw-JSON hash protocol. This tool is additive: existing tool names and
behavior, including queue-wide `dispatcher_run_once`, remain unchanged. The
registry format version and file layout do not change; ordinary jobs omit inactive
optional retention and host-limit fields. No dependency or migration is introduced. Older strict
readers may reject opted-in jobs; upgrade readers and controllers before submitting
these fields. Never strip retention fields or clear a
hold to make an older reader accept the state. `authorization_ref` remains
metadata. The caller must independently authorize the exact command, resources,
and lifecycle and apply its own policy to the current source and command.

The adapter sends this mutating EXECUTE tool through the existing serialized CLI
gate, literal argv, and anonymous-memory-file transport for the typed request.

The pass returns `admitted: bool`, `held_reason: null|string`, and `job` for the
exact target. It applies the ordinary resource, headroom, exclusive-key, deadline,
window, FIFO, and bounded-backfill rules. If those rules would select a different
queued job or encounter a barrier, the exact target is held; the pass does not admit
an alternative or change peer records. For an already `starting`, `running`, or
`cleaning` target, it runs only that target's existing guarded reconciliation and
cleanup. A terminal target returns its stable completion without replay or implicit
ACK. The admission window limits queued admission only; same-target cleanup
continues after it expires.

Even when ordinary selection would choose this target, exact mode holds if
backfilling would require changing an earlier peer's bypass counter; see
[the fairness rule](DESIGN.md).

This is one pass, not a background runner. A caller retains finite
custody and separately authorized same-target follow-ups until verified cleanup.
`dispatcher_wait` only observes and does not drive cleanup. Never replace a held or
unavailable exact-target call with `dispatcher_run_once`.

### Release a retained reservation

Set `retention: {"acceptor":"<stable-key>"}` in the submitted `JobSpec` to keep
its admitted reservation after terminal completion. A stable `request_id` is
required. Completion, ACK, cancellation, recovery, and reconciliation do not
release this hold. After independently accepting the exact job's ownership,
closure, usage, and result evidence, use:

```sh
agent-dispatcher --state-dir /absolute/private/state release-reservation --request /path/to/release.json
```

The MCP signature is
`dispatcher_release_reservation_exact(state_dir, request)`. `request` is a strict
typed object with these 13 fields; unknown fields are rejected:

| Field | Required binding |
| --- | --- |
| `job_id` | Positive `u64` job ID |
| `expected_namespace` | Exact 32-character ASCII hexadecimal namespace |
| `expected_request_id` | Exact stored request ID |
| `expected_spec` | Full existing typed `JobSpec`, including its retention policy |
| `expected_config` | Complete config snapshot for the held job |
| `expected_hold_id` | Exact immutable reservation ID |
| `expected_completion` | Canonical terminal `Completion` with no acknowledgements |
| `expected_boot_id` | Exact boot identity recorded for the job |
| `expected_unit` | Exact owned unit name |
| `expected_cgroup` | Exact owned cgroup path |
| `evidence_id` | Stable identity for the caller's accepted evidence |
| `evidence_sha256` | 64-character ASCII hexadecimal SHA-256 digest |
| `accepted_by` | Key matching `expected_spec.retention.acceptor` |

These fields check typed consistency; they do not prove that evidence is acceptable
or that the caller actually verified it. ACK records consumer bookkeeping and
never releases capacity. Wrong or stale bindings are refused, and there is no
global or force-release path. An identical already durable request observes the
same release receipt, even if the current config later changes. If a call fails
after file replacement, the release may have committed: inspect the exact job or
retry the identical request, never a new identity.
The exact release operation refuses writer contention and can run while the
foreground coordinator retains the runner lock. The writer-locked transaction
serializes its exact terminal bindings and durable release with admission and
reconciliation. External resource capacity remains reserved until independently
accepted closure and durable release. A terminal held job is accounted but is not
active work to restart.

Successful tool results wrap the CLI output as `{"exit_code": 0, "result": ...}`.
Wait exit 124/130 remains a structured pending/interrupted result, not a tool error.
Other CLI failures are MCP tool errors. Execution outcome remains inside the CLI
completion; reading completion is not proof of job success.

Queue-wide status omits completed historical jobs by default and reports their
count as `completed_jobs_omitted`. Exact `job_id` lookups and explicit
`include_completed=true` responses retain the full completion records. Queued,
running, cleaning, terminal jobs with pending retained reservations, and unknown
job states remain visible. This bounds routine
tool responses as the persistent job history grows; history is not deleted.
The adapter requests `status --unfinished` from the CLI so completed history is
filtered before serialization and never transferred to Python in the default
queue view. It requires a dispatcher binary supporting that flag.

Usage reports retained systemd manager accounting for one exact job after
cleanup, including peak memory/swap bytes and CPU nanoseconds when available.
Pending, unavailable, and null metrics are not zero; retention and accounting
may omit evidence. Usage does not observe current process RAM or infer OOM,
cleanup, or success from statistics.

MCP dispatch admits one synchronous CLI-backed tool body at a time in AnyIO's
bounded worker pool, limiting simultaneous registry loads and response decoding.
A registered wait polls the same job with zero-timeout CLI observations and yields
between polls, releasing that slot for status and submission requests. Its time
budget includes slot admission; an expired wait with no observation reports a
null job. That null means no snapshot was obtained, not that the job is missing
or still running; it can already be complete. Reconnect to the same job ID with
wait or exact status instead of resubmitting it. CLI state locks still serialize
mutations where required.
Cancellation of an MCP request does not establish the outcome of its CLI call;
inspect the same job or request ID before taking another action.

Submission uses an anonymous Linux memory file for the JSON spec/config and passes
literal arguments without a shell. No payload is left on disk. If a control-plane
call times out, inspect the same state and recover submit using the same request ID;
the adapter cannot infer that a launch failed or replay it safely.

Use the foreground CLI runner for sustained supervision and finite custody. A
`run_once` call needs later reconciliation to release ordinary phase-based
reservations; it is not a background supervisor. Retained reservations require
their separate exact release request after terminal completion. Active cancellations
and uncertain launches keep the CLI's cleanup and recovery semantics. MCP
disconnection does not cancel launched jobs.
The adapter uses no nested agent execution, platform wakeup callback or automatic ACK.
Existing task authorization and host resource leases apply to every submitted job.

## Shared local transport

For many simultaneous chats, the optional shared adapter avoids loading a separate
Python MCP SDK process in each chat. It uses the installed SDK's Streamable HTTP
transport in stateless mode. All tools still call the same pinned dispatcher CLI;
queue allocation, execution authorization, and cleanup rules remain unchanged.

After installing the stdio integration and allocating 256 MiB RAM, zero swap,
500 CPU millicpus and 96 tasks for the shared service, run:

```sh
~/.local/share/agent-dispatcher/integration-venv/bin/python \
  crates/agent-dispatcher/integrations/codex/install_http.py \
  --dispatcher /absolute/validated/agent-dispatcher
```

The installer starts `agent-dispatcher-mcp.service`, checks MCP initialization,
then updates only the dispatcher's transport entry. It binds `127.0.0.1:18764`
and requires a private bearer credential on every request. `--port` changes the
port; `--enable` also starts the service at user login. The credential and prior
configuration backup are private files in the existing installation directory.
No dependency installation, queue initialization, or job launch occurs.

The service has a 256 MiB hard memory limit, zero swap, 50% of one CPU and 96 tasks.
HTTP concurrency is bounded to 16; saturation returns 503. Do not automatically
retry a mutation after a lost response. Service failure leaves dispatched jobs
under their existing runner's custody; reconnect and inspect the same queue.
Existing stdio connections remain alive until their host closes them, so savings
appear as new connections use the shared service. The adapter does not terminate
other chats' processes.

To return to stdio, use `register.py --update` with the original dispatcher entry
from the private backup, preserving any newer unrelated configuration changes.
Switch clients before stopping the shared service. Once no client uses HTTP,
`systemctl --user disable --now agent-dispatcher-mcp.service` stops it. Inspect and
remove the service file and private HTTP installation files only after that.

The shared transport adds `test_http.py` and `test_install_http.py` to the same
unittest discovery command below. Tests check authentication, independent clients,
SDK tool schemas and results, token file handling, and service command escaping.

## Verify

The SDK tests use isolated, execution-disabled queues. They never start
submitted jobs. From the workspace root, run:

```sh
target_dir="${CARGO_TARGET_DIR:-target}"
AGENT_DISPATCHER_TEST_BINARY="$target_dir/debug/agent-dispatcher" \
  PYTHONDONTWRITEBYTECODE=1 \
  ~/.local/share/agent-dispatcher/integration-venv/bin/python \
  -m unittest discover -s crates/agent-dispatcher/integrations/codex -p 'test_*.py' -v
```

Place TMPDIR in a task-owned lease when running tests. To verify the installed
adapter, also set `AGENT_DISPATCHER_TEST_SERVER` to its absolute installed path.

Validation covers SDK initialization/discovery and structured results, literal
argument preservation, idempotent submit/conflict handling, pending/completed wait,
disabled execution, cancellation and exact/repeated ACK. Registration tests cover
name collision rejection and preservation of unrelated TOML and dispatcher policy.

To unlink the integration, use `codex mcp remove agent-dispatcher` and remove its
installed skill. Keep immutable binaries and dispatcher state while active jobs or
recovery reservations reference them.
