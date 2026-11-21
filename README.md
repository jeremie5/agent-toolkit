# Agent Toolkit

Agent Toolkit is a Rust workspace and a local CLI for agent job dispatch, request continuity, expiring scratch directories, and research evidence. It builds four library crates and one unified executable. Each crate also builds its own command for existing scripts.

## Benchmarks

**Recording an experiment.** In a one-variable pilot, the baseline stored a complete setup for each revision. Agent Toolkit stored the original setup once and recorded the variation against its parent. Both used the same run evidence. Recording the variation and result took **80.6% fewer tool-input tokens**. The stored setup data for the two revisions used **48.6% fewer bytes**.

![Recording one variation and its result took 1,879 tokens with full records and 365 with linked revisions. Storing both setups took 8,938 and 4,597 bytes, respectively.](docs/benchmarks/experiment-records.png)

**Finding evidence from a fresh session.** For each of two indexed topics, two fresh agents per workflow received the same open-ended question, access to the same original sources, and a lookup entry point. They received no attached brief. The baseline used the previous evidence lookup. Agent Toolkit returned verified excerpts and citations. All eight answers passed review for evidence and citations.

![Returned evidence tokens per agent. Standby power: 3,639 and 4,452 with the previous lookup, 966 and 1,719 with Toolkit. Dispatcher cleanup: 3,378 and 2,694 with the previous lookup, 995 for both Toolkit agents.](docs/benchmarks/evidence-recovery.png)

Each dot represents one agent, with coincident results marked × 2. In these two qualifying comparisons, the mean number of tokens returned by tools and shell commands fell by **66.8%** for the standby power decision and **67.2%** for Dispatcher cleanup. [Benchmark data (CSV)](docs/benchmarks/measurements.csv)

## Getting started

Build with Rust 1.88 or later and a platform C compiler for bundled SQLite.

```sh
cargo build --locked
cargo test --workspace --locked -- --test-threads=1
cargo run --locked -- --help
cargo run --locked -- platform
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the Python test commands and contribution guidance.

### Agent skills

Codex discovers the skills in this checkout under [`.agents/skills`](.agents/skills). They use the [configured MCP server](docs/app-mcp.md) or the component CLI.

| Skill | Use it to |
| --- | --- |
| [`$agent-toolkit`](.agents/skills/agent-toolkit/SKILL.md) | Resume a recorded request, branch or rebase an experiment, and recover evidence for a new question. |
| [`$agent-dispatcher`](.agents/skills/agent-dispatcher/SKILL.md) | Submit an authorized job, reconnect to its completion, and verify cleanup. |
| [`$tmp-ttl`](.agents/skills/tmp-ttl/SKILL.md) | Create, renew, and retire leased scratch directories. |

For agents working in another repository, copy the desired skill folders into that project's `.agents/skills/` directory, or install them under `$CODEX_HOME/skills/` for user-wide discovery. The default user directory is `~/.codex/skills/`.

### State directories

The following paths are relative to the toolkit state directory.

| Command | Owns | State |
| --- | --- | --- |
| `dispatch` | Job admission, reservations, logs, and execution | `dispatcher/` |
| `ledger` | Request and goal recovery, Codex hooks, and request status | `ledger/tasks.sqlite3` |
| `lease` | Scratch directory registration and renewal | `leases/` |
| `research` | Research findings, experiment ancestry, and verified evidence references | `research/evidence.sqlite3` |
| `mcp` | One stdio MCP server for the four commands | Uses the same component state |

Set the state directory with `--state-dir PATH` before the command or with `AGENT_TOOLKIT_STATE_DIR`. The default is `$XDG_STATE_HOME/agent-toolkit` when set to an absolute path. Otherwise it is `~/.local/state/agent-toolkit` on Linux, `~/Library/Application Support/agent-toolkit` on macOS, and `%LOCALAPPDATA%\agent-toolkit` on Windows.

## Research

Record a baseline once and branch from its returned revision ID. Keep a run's setup and verdict independent so a rebase can identify results with verified evidence for the exact same setup.

```sh
agent-toolkit research lineage commit --set '{"ring_mm":27,"remanence":1.31}'
agent-toolkit research lineage commit --parent BASE --set '{"remanence":1.2707}'
agent-toolkit research lineage diff TIP
agent-toolkit research lineage checkout TIP
agent-toolkit research --root PROJECT lineage record TIP --verdict fail --ref 'runs/low-remanence.json#/force'
agent-toolkit research lineage rebase --base BASE --tip TIP --onto REVISED_BASE
```

`rebase` previews by default. Use `--apply` to insert revisions when the plan is conflict-free. Result pins resolve under the supplied project root. A changed setup requires a separate result unless another revision already has verified evidence for the same setup digest.

For findings, use `publish`, `find`, `brief`, and `read`. `recover PROFILE --topic TOPIC --comparison --structured` uses a configured recovery profile, corresponding comparison definitions, and original pinned evidence.

Use `--comparison --primary-lines` to read the checked comparison as original line-numbered excerpts, grouped by candidate, controls and decision evidence.

For a comparison with an authored selection, `--comparison --claims` returns the measured selection criterion, next measurement, exact modeled results and scope with their original citations. The comparison's `selection` maps a case to two existing decision pins using `case`, `criterion` and `measurement`. Add `--source-lines` to include the literal checked report lines in the same result.

Use `--proof` or the `relay_evidence` mode `proof` for verified facts with local links to the original file and line ranges. For comparisons, the view binds the fixture settings to the relevant reports and keeps each resistance bracket alongside its endpoint citations. When one recorded setup and result form a short contiguous range, the proof places the covered fixture values under that citation and retains the matched source locations. Relay remembers the displayed setup lines for replay. Archived members retain their archive locator and line range.

Add `--compact` to `--proof`, or pass `compact: true` in MCP proof mode, to get short line citations. Comparisons include one copyable link per original file when the links fit the response. Cases with the same bracket can share a table that keeps the exact values and source ranges on each row. Source locators still work with the original and verify modes.

Add `--literal` to `--proof`, or pass `literal: true` in MCP proof mode, to get original lines and copyable source ranges beside each result and decision. Projected text proofs show contiguous excerpts. Compact literal proof groups the covered ranges into one original link per file. Each link opens at its first cited line. When a later literal proof requests reuse for the same topic and profile, Relay rechecks the sources and skips verified rows the reader has already seen. Set `reuse: false` for a complete proof. Subsequent original reads after compact literal proof with reuse return pinned lines by default. Use `context: true` for neighboring original lines. Verification after a compact proof uses short source references when reuse is enabled. MCP original and verify calls also accept carried-over proof layout flags.

A comparison can set `compact_decision_excerpts: true` in its `.comparisons.json` entry. Compact literal proofs then show an exact focus already registered on a single-line decision pin. The proof labels it as an excerpt and links to the original line. Use `relay_read_source` or a noncompact literal proof to read that line in full. Set `scope_heading` to name the model assumptions beside their cited original rows in the literal proof.

Pass `cover_proof: true` with explicit `citations` in MCP verify mode to check coverage of the preceding proof in the same connection. Relay checks the supplied citations and returns original links for proof ranges they omit.

After a proof opts into reuse, original reads start with a short page that gives priority to the proof ranges in the request. When the links fit, the page lists copyable citations for verified rows it returned or rechecked. A complete single-page read touching every proof file can also list proof ranges outside the request. The cursor continues the same source selection at the regular page size. Use `reuse: false` to read in original order at the regular page size.

Use `relay_find_source` with a topic and literal search terms to locate original evidence by text. It returns short excerpts with visible file and line citations. Optional `citations` narrow the search to exact ranges. Search inherits proof reuse and groups citations for already shown excerpts by original file. Set `reuse: false` to read complete matches again. `context: true` includes neighboring lines outside the verified pins and marks them with `~`. Excerpts are capped at two neighboring lines on each side and four hits per term.

For findings without a comparison definition, proof verifies the registered source pins and returns their original excerpts. A profile's optional `.sections.json` companion supplies headings and pin labels. Labeled full line excerpts display the original line numbers. Focused excerpts must match the pinned source bytes.

Use `--comparison --witness` to read the original comparison and decision lines once, with source locations for the modeled outcomes, bracket endpoints, selection criterion, and next measurement.

Reopen the exact comparison citations with `--original`. To inspect fewer lines, pass comma-separated source aliases and ranges such as `--original B:22,B:40-48`. Replay deduplicates overlaps and checks archive hashes. With `--context`, replay can also open explicitly requested neighboring lines. The output marks verified lines with `|` and context outside the pin with `~`.

## MCP

See the [MCP setup and migration guide](docs/app-mcp.md) for a combined app registration, tool permissions, and component state paths. Run the same executable with the `mcp` argument. For a Codex stdio configuration, use the absolute executable path and set the working directory or experiment source root to the project containing the evidence.

```toml
[mcp_servers.agent-toolkit]
command = "/absolute/path/to/agent-toolkit"
args = ["--state-dir", "/absolute/path/to/agent-toolkit-state", "mcp"]
```

The server publishes Goal Ledger's named tools and the eight `experiment_*` operations. Experiment results return the same JSON as text and in MCP `structuredContent`. The experiment tools use the shared research database and resolve pins under the working directory by default. Set `RESEARCH_RELAY_EXPERIMENT_DB` and `RESEARCH_RELAY_ROOT` in the server environment to use an existing project.

Set `RESEARCH_RELAY_PROFILE` to an absolute reader profile path to publish `relay_evidence`. It supports focused evidence, pin verification, original source excerpts and structured comparison. Use `mode: "primary"` for grouped original comparison lines and `mode: "original"` for citation replay. The `citations` array narrows the replay to selected ranges. `toolkit_dispatch`, `toolkit_lease`, and `toolkit_research` accept a command and an array of arguments. The server caps captured command output and reports truncation.

Use `mode: "claims"` for the authored selection and verified comparison claims. Set `source_lines: true` in claims mode to include checked report lines. Set `context: true` in original mode to permit requested neighboring lines.

Call `relay_read_source` with a `topic` to open its pinned excerpts. Use `citations` to select `setup`, `cases`, `decision`, `scope`, or `cited` for all. Use a relative range such as `docs/notes.md:40-48` or a comparison alias such as `B:40-48`. Follow-ups recheck the source and omit unchanged lines already shown in the same connection. Add `context: true` to include requested neighboring lines, marked with `~`. Replay reports omitted neighboring lines separately from verified lines.

For explicit ranges, use `relay_evidence` with `mode: "verify"` and `citations`, or set `verify_only: true` in `relay_read_source`. The reply separates digest-verified ranges from neighboring context. Long ranges are paged automatically, including full reads with `reuse: false`. When a page returns a cursor, pass it by itself to `relay_read_source` in the same connection. The cursor carries the original range selection, context and reuse settings. Each page rechecks the source pins. The numeric `page_offset` interface also accepts the original topic, ranges and context. Paged replies list skipped verified locations when they fit.

Set `reuse: true` in `relay_evidence` proof mode to enable this behavior for the topic's subsequent original calls in the same connection. Explicit ranges then include requested neighboring lines by default, with `~` marking the extra context. Set `context: false` to request verified lines only. Original mode accepts `reuse: false` for a full reread of the selected range, or `reuse: true` to opt in for one call.

A reader profile can use a `.claims.json` companion to show shorter exact excerpts in the proof for a finding. Map the finding ID to ordered sections with a `label` and `refs`. Each reference names an existing line `pin` and gives inclusive source `lines` as pairs. Relay verifies the entire pin and displays the selected original lines. Each link shows a contiguous citation from the first through the last selected line. When the proof omits lines inside a displayed range, the noncompact view points readers to the original source read.

If the excerpts exceed the proof response size, Relay returns the verified claim headings and exact source ranges when they fit. Open the original rows with `relay_read_source`. The outline records citation coverage, and a subsequent source read can still return the raw rows.

## Existing state

The unified executable defaults to a fresh state directory. Use the component-specific paths to inspect or reuse prior stores when appropriate. For a migration, use a consistent SQLite backup and test against that copy. Keep source roots with their archived evidence so relative pins still resolve.

```sh
agent-toolkit dispatch --state-dir /path/to/dispatcher-state status
GOAL_LEDGER_DB=/path/to/copied-ledger.sqlite3 agent-toolkit ledger mcp
agent-toolkit lease --state-dir /path/to/ttl-state list
agent-toolkit research --db /path/to/copied-relay.sqlite3 --root PROJECT lineage heads
```

The dispatcher and lease directories include local process locks and host-specific paths. Review pending reservations and leases before moving either store, and avoid moving a database while another process is writing to it.

Build the standalone Linux Dispatcher with `cargo build --release --locked -p agent-dispatcher --bin agent-dispatcher`. The unified executable is also available for dispatcher commands.

On Linux, pass `daemon --hold-quarantine CLEANUP_PATH` to preserve an already recorded quarantine during automatic expiry. Use the absolute `cleanup_path` reported by `tmp-ttl list`. This option applies only to that daemon. An explicit `sweep` still uses the normal cleanup rules.

## Platform coverage

| Capability | Linux | macOS and Windows |
| --- | --- | --- |
| Goal Ledger, Research Relay, unified stdio MCP | Native | Native Rust workspace targets |
| Dispatcher | Queue and systemd/cgroup execution | Job validation and read-only registry inspection |
| Temporary leases | Lifecycle, safe sweep, and daemon | Lifecycle and registry, with sweep and daemon disabled |

The Linux dispatcher requires a user systemd manager and supported cgroup controls for execution. Automatic scratch deletion requires the Linux backend's filesystem guarantees. Native CI is configured for all three operating systems.

CI runs the Rust workspace tests on Linux, macOS, and Windows, and the Python compatibility and SDK tests on Linux. The Goal Ledger desktop compaction scripts are separate integration checks: they require a compatible Codex CLI installation and use a local loopback fixture instead of a live model service. They are not part of the default CI run.

## License

The workspace is MIT licensed; see [LICENSE](LICENSE). The `agent-dispatcher` and `goal-ledger` crates retain their original MIT copyright notices in their crate-specific `LICENSE` files.
