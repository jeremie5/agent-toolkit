# One app registration

The `agent-toolkit mcp` command serves Goal Ledger, experiment revisions, evidence lookups and temporary leases over stdio. It can also forward typed Dispatcher calls to an existing authenticated loopback service. The service continues to own job execution. Queue paths and job IDs stay valid.

The example below is for an installation that already uses all four components. Substitute absolute paths from the existing registrations. Keep the credentials in the local app configuration, with permissions restricted to its owner.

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
