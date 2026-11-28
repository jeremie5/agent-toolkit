# One app registration

The `agent-toolkit mcp` command serves Goal Ledger, experiment revisions, evidence lookups and temporary leases over stdio. It can also forward typed Dispatcher calls to an existing authenticated loopback service. The service continues to own job execution. Queue paths and job IDs stay valid.

## Start with a local evidence reader

Use a project-specific stdio connection for the same index and revisions as the project CLI. Start with this Codex allowlist if the agent only needs evidence reads:

```toml
[mcp_servers.project-research]
command = "/absolute/path/to/agent-toolkit"
args = ["--project", "/absolute/path/to/project", "mcp"]
enabled_tools = ["relay_recover", "relay_search", "relay_prove_finding", "relay_evidence", "relay_read_source", "relay_find_source"]
```

Use `relay_recover` with a few literal search phrases to see recent experiment changes, recorded results, and verified excerpts in one response. Use `relay_search` for a list of candidates and `relay_prove_finding` for the evidence of one exact result. Use `relay_evidence` with `mode = "proof"` when you know the topic of a single current finding. Allow the typed `experiment_*` tools where the agent needs to inspect or extend experiment history.

Project mode serves Research Relay and experiment tools. The CLI and server derive the same store from the canonical source path. `--state-dir BASE` changes the parent of all those stores and must match across clients. Moving a checkout changes its derived store. Use the migration instructions below to keep an existing database or multi-component registration.

## Connect existing components

The example below is for an installation that already uses all four components. Substitute absolute paths from the existing registrations. Keep the credentials in the local app configuration, with permissions restricted to its owner.

A custom reader profile can be as small as `{"db":"research/evidence.sqlite3","root":"."}`. Paths in the profile resolve relative to its directory. Custom comparison definitions and proof projections live alongside the profile. [Research Relay reference](research-relay.md)

```toml
[mcp_servers.agent-toolkit]
command = "/absolute/path/to/agent-toolkit"
args = ["mcp"]
enabled_tools = [
  "request_latest", "requests_list", "request_get", "request_update",
  "experiment_commit", "experiment_checkout", "experiment_diff", "experiment_results",
  "experiment_record", "experiment_rebase", "experiment_log", "experiment_heads",
  "relay_evidence", "relay_read_source", "relay_find_source", "research_relay_discovery",
  "dispatcher_doctor", "dispatcher_init", "dispatcher_status", "dispatcher_submit",
  "dispatcher_wait", "dispatcher_ack", "dispatcher_cancel", "dispatcher_run_once",
  "dispatcher_reconcile", "dispatcher_logs", "dispatcher_usage", "toolkit_lease",
]

[mcp_servers.agent-toolkit.env]
GOAL_LEDGER_DB = "/absolute/path/to/existing/tasks.sqlite3"
TMP_TTL_STATE_DIR = "/absolute/path/to/existing/lease-state"
RESEARCH_RELAY_EXPERIMENT_DB = "/absolute/path/to/existing/experiments.sqlite"
RESEARCH_RELAY_ROOT = "/absolute/path/to/original/evidence-root"
RESEARCH_RELAY_PROFILE = "/absolute/path/to/proof-reader.json"

RESEARCH_RELAY_DISCOVERY_PROFILE = "/absolute/path/to/legacy-reader.json"
RESEARCH_RELAY_DISCOVERY_SCRIPT = "/absolute/path/to/agent-toolkit/compat/research-relay/discovery_mcp.py"
RESEARCH_RELAY_DISCOVERY_RELAY = "/absolute/path/to/research-relay"
RESEARCH_RELAY_DISCOVERY_RECOVER = "/absolute/path/to/research-relay-recover"

AGENT_TOOLKIT_PYTHON = "/absolute/path/to/python3"
AGENT_DISPATCHER_ADAPTER = "/absolute/path/to/agent-toolkit/compat/dispatcher_http.py"
AGENT_DISPATCHER_URL = "http://127.0.0.1:18764/mcp"
AGENT_DISPATCHER_AUTHORIZATION = "Bearer REPLACE_WITH_EXISTING_LOCAL_TOKEN"
```

The two evidence profiles can point to different indexes. `relay_evidence` reads proof from the configured project. `research_relay_discovery` retains the older context receipts and comparison draft checks. The discovery adapter uses the two executable aliases from the [compatibility installation](../compat/research-relay/README.md). The typed Dispatcher bridge accepts the eleven calls listed above and preserves the service's tool schemas and annotations. The compatibility helpers use Python's standard library.

When migrating, match the prior tool permissions in the app. Check the combined registration from a fresh session with a known request ID, experiment revision, source citation, existing job ID and lease registry. Once these reads reach their original stores, remove the component registrations. Existing Goal Ledger hooks, Dispatcher runners and lease expiry services can keep using their respective commands.

## State directories and migration

Without explicit overrides, Toolkit stores state under the platform state directory for `agent-toolkit`. Set its root with `--state-dir PATH` before the command or with `AGENT_TOOLKIT_STATE_DIR`. The defaults are `$XDG_STATE_HOME/agent-toolkit` if `XDG_STATE_HOME` is absolute, then `~/.local/state/agent-toolkit` on Linux, `~/Library/Application Support/agent-toolkit` on macOS, or `%LOCALAPPDATA%\agent-toolkit` on Windows.

| Command | Path under the Toolkit state directory |
| --- | --- |
| `dispatch` | `dispatcher/` |
| `ledger` | `ledger/tasks.sqlite3` |
| `lease` | `leases/` |
| `research` | `research/evidence.sqlite3` |

When moving SQLite state, take and test a consistent backup. Keep the original evidence roots or archive locators available to resolve source pins. Dispatcher and lease states can contain host-specific paths and locks. Check running jobs, retained reservations, and active leases before cutover.

The component commands can inspect or reuse prior stores explicitly:

```sh
agent-toolkit dispatch --state-dir /path/to/dispatcher-state status
GOAL_LEDGER_DB=/path/to/copied-ledger.sqlite3 agent-toolkit ledger mcp
agent-toolkit lease --state-dir /path/to/ttl-state list
agent-toolkit research --db /path/to/copied-relay.sqlite3 --root PROJECT lineage heads
```

On Linux, `lease daemon --hold-quarantine CLEANUP_PATH` can preserve a recorded quarantine during daemon expiry runs. Use the absolute `cleanup_path` reported by `lease list`. An explicit sweep follows the normal cleanup rules.
