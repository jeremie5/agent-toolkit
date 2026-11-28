# Agent Toolkit

**Give the next agent the evidence it needs to continue.**

Agent Toolkit is a local Rust CLI and MCP server for work that spans many experiments, jobs, and agent sessions. An agent can find an earlier decision, check the exact source lines behind it, and branch from the setup that produced the result. It can also reconnect to a running job or recover a recorded request after a context reset.

**[Adopt an existing project or start a new one](docs/adopt-a-project.md)** · [Run a decision replay](docs/decision-replay.md) · [Architecture](docs/architecture.md) · [Présentation en français](docs/fr.md)

## What an agent can do

| When an agent needs to… | Agent Toolkit gives it… |
| --- | --- |
| Explain why an earlier decision was made | **Research Relay** finds indexed evidence and rechecks original excerpts against their recorded digests. |
| Try one change to a previous experiment | **Experiment lineage** stores the change against an exact parent. An agent can inspect the diff, reconstruct the setup, or preview which results a rebase would need to rerun. |
| Run a build, simulation, or test that could outlive the chat | **Agent Dispatcher** admits jobs within resource limits and records durable completion. Linux job execution uses separate systemd cgroups for native workers. |
| Resume a request and recover its working files | **Goal Ledger** persists the request, next action, and evidence references. **tmp-ttl** lets agents register scratch directories with an expiry and inspect existing leases from a read-only sandbox. |

The [decision replay](docs/decision-replay.md) follows a four-worker batch test from a one-field revision to a source-verified MCP answer. Change the input and the rebase marks the variation for rerun. Edit the original report and the proof detects the change.

## Benchmarks

**Record one experiment variation.** The baseline wrote a complete setup per revision. The linked workflow recorded the original once, then stored the variation against its parent. Both used the same run evidence. The variation and its result took **1,879 → 365 tool-input tokens**, an **80.6% reduction**. Stored setup bytes across the two revisions fell **48.6%**.

![Complete records used 1,879 tool-input tokens and 8,938 stored setup bytes. Linked revisions used 365 tokens and 4,597 stored setup bytes.](docs/benchmarks/experiment-records.png)

**Recover evidence in a fresh session.** On each of two indexed topics, two fresh agents per workflow received the same open-ended question and could consult the same original sources. Each started without an attached brief. All eight answers passed the review for evidence and citations. Mean tool and shell output fell **66.8%** for the standby power decision and **67.2%** for Dispatcher cleanup.

![Returned evidence tokens per agent. Standby power: 3,639 and 4,452 with the previous lookup, 966 and 1,719 with Toolkit. Dispatcher cleanup: 3,378 and 2,694 with the previous lookup, 995 for both Toolkit agents.](docs/benchmarks/evidence-recovery.png)

The recording pilot counts tool input and setup bytes. The recovery comparison counts returned evidence tokens. These small, scoped evaluations measure workflow costs at the tool boundary. [Method and underlying counts](docs/benchmarks/README.md)

## Run locally

Install from this checkout with Rust 1.88 or later and a platform C compiler for bundled SQLite.

```sh
cargo install --path . --locked
agent-toolkit platform
```

Choose a project directory and see where Toolkit will store its index and experiment history.

```sh
agent-toolkit --project /path/to/project platform
```

Use that same directory in your MCP configuration. This mode exposes project search, source proof, and experiment tools without a reader profile. The [adoption guide](docs/adopt-a-project.md) shows how to index an existing decision, define a baseline, and compare a trial.

```toml
[mcp_servers.project-research]
command = "/absolute/path/to/agent-toolkit"
args = ["--project", "/absolute/path/to/project", "mcp"]
```

See the [MCP guide](docs/app-mcp.md) for combined service setup, allowlists, and migration of existing Toolkit stores. Codex can discover repository skills in [`.agents/skills`](.agents/skills). Copy desired skill folders into another project's `.agents/skills/` or into `$CODEX_HOME/skills/` for user-wide discovery.

## Platform support

| Capability | Linux | macOS and Windows |
| --- | --- | --- |
| Goal Ledger, Research Relay, and unified stdio MCP | Native | Native |
| Dispatcher | Queue and native job execution | Validation and read-only registry inspection |
| Temporary leases | Lease lifecycle, sweep, and expiry daemon | Lease lifecycle and registry inspection |

Linux job execution requires a user systemd manager and supported cgroup controls. Automatic scratch deletion uses Linux filesystem guarantees. The [architecture guide](docs/architecture.md) describes what the components verify and where deployment controls belong.

The workspace includes four standalone component binaries for existing scripts. See the [MCP guide](docs/app-mcp.md) for state paths and migration. CI runs the locked Rust workspace on Linux, macOS, and Windows and the Python compatibility suites on Linux. [Contributing and validation](CONTRIBUTING.md) · [MIT License](LICENSE)
