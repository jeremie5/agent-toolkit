# Adopt Agent Toolkit in a project

Use an existing checkout or any directory where you keep source and measurement results. Run commands with `--project ROOT` and use the same argument in your MCP registration. Toolkit stores the SQLite database outside the project by default. `agent-toolkit --project ROOT platform` prints its location. Separate roots get separate stores, even when findings share a name. Use the same canonical root and optional `--state-dir` across CLI and MCP.

## Start with one decision in an existing project

Find a small set of original lines that explain a decision or capture a measurement. Publish a pointer to them from the project root. The example assumes that `docs/runtime.md` already contains the worker decision.

```sh
agent-toolkit --project . research publish worker-default \
  --family batch-worker --topic worker-count \
  --result 'Eight workers met the p95 latency budget' \
  --ref 'docs/runtime.md#L15-L21'
```

A fresh agent can call `relay_search` with a phrase such as `latency budget`, then call `relay_prove_finding` with the returned finding ID to check and cite the source. Search matches literal text in the indexed summary, labels, family, or ID. Index another decision when it is useful to future work. Source code, Markdown, and application configuration can all be cited by line range. A finding records the citation and digest without copying the source file.

## Start an experiment and keep the result reproducible

1. Set the baseline to the inputs you need to reproduce. Include the data revision, tool version, or fixture identifier when it can change the outcome. Choose the metric and budget before measuring trials.
2. Run the project’s existing command, such as a benchmark, test, build, or simulation. Write the output to a versioned report under the project root. On Linux, use the [Dispatcher workflow](../.agents/skills/agent-dispatcher/SKILL.md) if the run needs resource admission.
3. Commit a variation against the baseline. Record the verdict, metric, and source reference against the returned revision. Compare equal setups and retain the reports behind decisions. Use `lineage checkout` to reproduce the setup or `lineage rebase` to preview which variations need a rerun after an input changes.

```sh
# Save the returned baseline revision ID.
agent-toolkit --project . research lineage commit \
  --set '{"dataset":"events-v1","workers":8,"budget_ms":120}'

# Replace BASE and TIP with the IDs printed by the corresponding commits.
agent-toolkit --project . research lineage commit --parent BASE --set '{"workers":4}'
agent-toolkit --project . research lineage record TIP --verdict fail \
  --metrics '{"p95_ms":132}' --ref 'runs/four-workers.json#/p95_ms'
```

The [decision replay](decision-replay.md) runs search, proof, and rebase with synthetic data.

## Bring an existing Toolkit index

Project mode opens its own database on first use. To keep an existing profile, custom comparisons, or an index shared across several source roots, keep using its [combined MCP configuration](app-mcp.md#connect-existing-components).

For a database dedicated to this project, print the new path with `agent-toolkit --project ROOT platform`. If `research_db` is unused, take a consistent SQLite backup of the old database and place the copy at that path. Keep the original store available. Open a known finding with `relay_prove_finding` and check out an existing revision before updating an agent’s registration. A moved checkout can use the same procedure if its relative source paths and pinned content are still valid.
