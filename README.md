# Agent Toolkit

**Give the next agent the evidence it needs to continue.**

Agent Toolkit is a local Rust CLI and MCP server for work that spans many experiments, jobs, and agent sessions. An agent can find an earlier decision, check the exact source lines behind it, and branch from the setup that produced the result. It can also reconnect to a running job or recover a recorded request after a context reset.

**[Adopt an existing project or start a new one](docs/adopt-a-project.md)** · [Run a decision replay](docs/decision-replay.md) · [Architecture](docs/architecture.md) · [Présentation en français](docs/fr.md)

## What an agent can do

| When an agent needs to… | Agent Toolkit gives it… |
| --- | --- |
| Explain why an earlier decision was made | **Research Relay** finds indexed evidence and rechecks original excerpts against their recorded digests. |
| Try one change to a previous experiment | **Experiment lineage** stores the change against an exact parent. An agent can inspect the diff, reconstruct the setup, or preview which results a rebase would need to rerun. |
| Check whether a patch changes a specific behavior | **Research Relay** runs the same check against a pinned baseline and candidate, then records observations and source hashes. [Replay a hypothesis check](docs/probe-replay.md) |
| Continue an implementation draft | **Research Relay** verifies the saved Git patch and cited evidence. The CLI can apply the verified patch on request and return the recorded test command. [Draft handoff](docs/research-relay.md) |
| Run a build, simulation, or test that could outlive the chat | **Agent Dispatcher** admits jobs within resource limits and records durable completion. Linux job execution uses separate systemd cgroups for native workers. |
| Resume a request and recover its working files | **Goal Ledger** persists the request, next action, and evidence references. **tmp-ttl** lets agents register scratch directories with an expiry and inspect existing leases from a read-only sandbox. |

The [decision replay](docs/decision-replay.md) follows a four-worker batch test from a one-field revision to a source-verified MCP answer. Change the input and the rebase marks the variation for rerun. Edit the original report and the proof detects the change.

## Resume the latest request after compaction

Codex can surface an older request again after it compacts the conversation. Goal Ledger gives it the latest recorded request and status before it resumes.

| User request | Recorded status |
| --- | --- |
| “Run the full test suite.” | Superseded |
| “Run only the recovery test.” | Completed, with the test result saved |

The `SessionStart` hook for compaction puts the latest request ID and status first. Codex can see that the recovery test is done and leave the full suite closed. The agent records status as it works. An `observed` request has an ID and an unknown outcome. [Set up Goal Ledger and see the recovery flow](crates/goal-ledger/README.md)

## Benchmarks

**R35 held-out hypothesis comparison.** Toolkit and manual Git test-first each solved **6 of 10 tasks** at 4 GiB. Toolkit used **19.939% fewer uncached tokens** and **8.932% less model time**. The comparison cleared the token cap and missed the extra-solve target. [Per-task grades, costs, and method](docs/benchmarks/r35.md)

**R34 hypothesis pilot.** After iterative workflow tuning, the checked arm solved one of two tasks and the control solved none, with 3.578% more uncached tokens. One control grade timed out. [Grades, costs, method, and source pins](docs/benchmarks/r34.md)

**Continue an implementation draft.** Fresh agents completed the same three SWE-bench Pro V2 tasks under a 4 GiB Dispatcher allocation. The file workflow handed off a Git patch and a runnable check. Toolkit saved, verified, and applied the patch through its CLI. All six patches passed their pinned official checks, and both workflows had zero direct source rereads.

![File draft and check versus Toolkit across three tasks. Uncached tokens fell from 151,913 to 123,494 and agent time from 209.1 to 194.8 seconds. Total model tokens rose from 911,465 to 944,614.](docs/benchmarks/swe-bench-pro-handoffs.png)

Toolkit used **18.7% fewer uncached tokens** and **6.9% less agent time** in this run. **Total model tokens rose 3.6%.** Toolkit received more cached input, and uncached usage rose on the Open Library CLI task. [Per-task counts, method, and earlier comparison](docs/benchmarks/README.md#verified-implementation-handoffs)

**Recover evidence across sessions.** Fresh agents answered the same open-ended questions from the same original project sources, without an attached brief. All scored Toolkit phases earned 8/8 in blind review. The cold chart covers the reader alone. The full chart includes the writer and reader.

![Cold recovery with and without Toolkit. Speaker grille used 35.3% fewer total tokens, 32.4% more uncached input plus output, and 18.5% less time. Artifact Scout used 19.2% fewer total tokens, 37.1% fewer uncached input plus output tokens, and 1.4% less time.](docs/benchmarks/standalone-discovery-cold.png)

![Full workflow with and without Toolkit. Speaker grille used 23.9% fewer total tokens, 10.8% more uncached input plus output, and 10.4% less time. Artifact Scout used 8.9% fewer total tokens, 15.4% fewer uncached input plus output tokens, and 8.7% more time.](docs/benchmarks/standalone-discovery-full.png)

Both standalone discovery tasks used fewer total model tokens with Toolkit. Both saw larger percentage savings during cold recovery than across the full workflow. End to end, the speaker task finished faster with higher uncached usage. Artifact Scout used fewer uncached tokens and took longer. [Method, exact counts, and earlier pilots](docs/benchmarks/README.md#standalone-discovery-with-and-without-toolkit)

**Record one experiment variation.** The baseline wrote a complete setup per revision. The linked workflow recorded the original once, then stored the variation against its parent. Both used the same run evidence. The variation and its result took **1,879 → 365 tool-input tokens**, an **80.6% reduction**. Stored setup bytes across the two revisions fell **48.6%**.

![Complete records used 1,879 tool-input tokens and 8,938 stored setup bytes. Linked revisions used 365 tokens and 4,597 stored setup bytes.](docs/benchmarks/experiment-records.png)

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
