# Replay an engineering decision

A team tests a batch worker with eight workers, then tries four. The four-worker run exceeds the latency budget. Later, another engineer changes the input and wants to reuse the worker-count variation. They need the original evidence and a clear signal that the new case needs measuring.

This walkthrough uses synthetic timings, a fresh local SQLite store, and the same CLI and MCP server used by agents. It needs the `agent-toolkit` binary on your PATH, Bash, and Python 3. Run it from any directory after [building or installing the binary](../README.md#run-locally).

```bash
(
  set -euo pipefail
  demo="$(mktemp -d)"
  trap 'rm -rf -- "$demo"' EXIT
  mkdir "$demo/project"
  toolkit() {
    agent-toolkit --state-dir "$demo/state" --project "$demo/project" "$@"
  }
  research() {
    toolkit research "$@"
  }
  revision_id() {
    python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])'
  }

  printf '%s\n' 'Input: events-v1, 4 workers' 'p95: 132 ms' 'Budget: 120 ms' > "$demo/project/run.txt"
  base="$(research lineage commit --set '{"dataset":"events-v1","workers":8,"budget_ms":120}' | revision_id)"
  variant="$(research lineage commit --parent "$base" --set '{"workers":4}' | revision_id)"
  research lineage diff "$variant"
  research lineage record "$variant" --verdict fail --metrics '{"p95_ms":132}' --ref 'run.txt#L1-L3'

  # Index a finding so another agent can discover it by topic.
  research publish worker-count --family batch-worker --topic worker-count \
    --result 'Four workers exceeded the p95 budget' --ref 'run.txt#L1-L3'
  mcp_call() {
    {
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"decision-replay","version":"1"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
      python3 -c '
import json, sys
print(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                  "params": {"name": sys.argv[1], "arguments": {sys.argv[2]: sys.argv[3]}}}))
' "$@"
    } | toolkit mcp |
      python3 -c '
import json, sys
replies = map(json.loads, sys.stdin)
reply = next(item for item in replies if item.get("id") == 2)
if "error" in reply:
    sys.exit(reply["error"]["message"])
result = reply["result"]
message = result["content"][0]["text"]
if result.get("isError"):
    sys.exit(message)
print(json.dumps(result["structuredContent"]) if "structuredContent" in result else message)
'
  }

  # The reader receives a search phrase and discovers the exact finding ID.
  finding="$(mcp_call relay_search query 'p95 budget' |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["findings"][0]["id"])')"
  proof="$(mcp_call relay_prove_finding id "$finding")"
  [[ "$proof" == *"p95: 132 ms"* && "$proof" == *"run.txt"* ]]
  printf '%s\n' "$proof"

  # Replay the parameter variation against a different input, without applying it.
  new_base="$(research lineage commit --parent "$base" --set '{"dataset":"events-v2"}' | revision_id)"
  research lineage rebase --base "$base" --tip "$variant" --onto "$new_base" |
    python3 -c '
import json, sys
plan = json.load(sys.stdin)
if plan["applied"] or [step["status"] for step in plan["steps"]] != ["rerun"]:
    sys.exit("Expected the preview to require one rerun")
print(json.dumps(plan))
'

  # Editing a pinned source must invalidate the proof.
  printf '%s\n' 'Input: events-v1, 4 workers' 'p95: 99 ms' 'Budget: 120 ms' > "$demo/project/run.txt"
  if stale="$(mcp_call relay_prove_finding id "$finding" 2>&1)"; then
    echo 'Unexpectedly accepted changed evidence' >&2
    exit 1
  fi
  case "$stale" in
    *"evidence changed: run.txt#L1-L3"*) printf '%s\n' "$stale" ;;
    *) printf 'Unexpected proof error: %s\n' "$stale" >&2; exit 1 ;;
  esac
)
```

The diff shows the worker-count change. The MCP proof includes `132 ms`, the `120 ms` budget, and the original line citations. The rebase plan marks the carried variation `rerun` because the input changed. The last command reports that the pinned source changed.

The finding and the lineage record serve different lookups. An agent can discover the finding by topic, or follow the experiment revision back to its full setup and recorded result. Both reference the original report. For a Codex registration and existing-state migration, see the [MCP guide](app-mcp.md).
