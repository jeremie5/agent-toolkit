# Architecture and trust boundaries

Agent Toolkit keeps a local record of the work an agent can resume. The CLI and MCP server can use the same stores, so a new session can pick up an exact request, evidence reference, revision, job ID, or lease. [MCP registration and state paths](app-mcp.md)

Project mode derives a separate research store for each canonical root. It exposes only research and experiment tools over MCP and can run alongside a combined server used for Dispatcher, Goal Ledger, and tmp-ttl. The project connection uses literal search over indexed findings, then checks original excerpts only when an agent opens a finding. [Project adoption](adopt-a-project.md)

| Component | Durable state | What it verifies |
| --- | --- | --- |
| Research Relay | SQLite findings, source pins, experiment parents and changes, and result references | Proof rechecks recorded source digests. Checking out a revision reconstructs its setup. Rebase previews flag conflicts and mark changed setups for rerun unless they already have verified evidence. |
| Goal Ledger | SQLite requests and updates | Request IDs, revisions, and progress survive agent and client restarts. Completion notes and evidence references come from the caller. |
| Agent Dispatcher | Queue registry, job and completion IDs, and retained reservations | The Linux runner admits jobs against configured budgets and verifies native descendant cleanup before finalizing an admitted job. |
| tmp-ttl | Lease registry and cleanup recovery state | Inspection reads a published snapshot. On Linux, cleanup checks the owned lease and path before removing expired scratch data. |

## Evidence scope

A source pin records a selector and a digest from a file under the configured evidence root. A proof verifies the pinned content and cites the original location. The digest establishes that the selected content still matches the pin. A reviewer still decides whether the source supports the conclusion. Topic coverage depends on the index and reader profile, and an experiment’s setup includes the input fields its author records. [Replay a decision](decision-replay.md) · [Research Relay reference](research-relay.md)

## Execution and access

The stdio server runs as the launching OS user. Configure project-specific evidence roots and databases. Use OS permissions to isolate projects and the client tool allowlist to limit the operations available to an agent. Treat mutation tools and Dispatcher submission as write or execution capabilities. An authorization reference records the caller’s reason for running a job. The operator and tool client establish permission to execute it.

Dispatcher’s native limits cover processes inside the job cgroup. Work launched by external daemons, such as Docker containers, needs its own enforced caps and a retained reservation until cleanup is verified. Disk reservations coordinate admission. They are cooperative. [Dispatcher design](../crates/agent-dispatcher/docs/DESIGN.md) · [External reservation workflow](../.agents/skills/agent-dispatcher/SKILL.md#retained-reservations)

An organization sharing this pattern across teams would provide identity, per-user source permissions, ingestion and retention controls, and authorization around execution. The local toolkit provides the evidence and workflow building blocks for that deployment.
