# Research Relay reference

Use the [decision replay](decision-replay.md) to try linked revisions and verified citations with synthetic data.

## CLI reference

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

See the [MCP setup and migration guide](app-mcp.md) for a combined app registration, tool permissions, and component state paths. Run the same executable with the `mcp` argument. For a Codex stdio configuration, use the absolute executable path and set the working directory or experiment source root to the project containing the evidence.

```toml
[mcp_servers.agent-toolkit]
command = "/absolute/path/to/agent-toolkit"
args = ["--state-dir", "/absolute/path/to/agent-toolkit-state", "mcp"]
```

The server publishes Goal Ledger's named tools and the `experiment_*` operations. Individual experiment operations return JSON as text and in MCP `structuredContent`. The batch save returns one compact JSON receipt. The experiment tools use the shared research database and resolve pins under the working directory by default. Set `RESEARCH_RELAY_EXPERIMENT_DB` and `RESEARCH_RELAY_ROOT` in the server environment to use an existing project.

### Discover and save work in a project

Run the server with `agent-toolkit --project PROJECT mcp` to select an isolated project store. Start a fresh question with `relay_discover` and the full question. It checks original evidence from indexed findings, shows measured revisions with their inherited setup, and includes recent saved decision claims and short originals for cited files outside the index excerpts. Source status checks whether the cited bytes still match. Cite the original paths and line ranges from the reply. Supply exact IDs in `findings` for a narrower follow-up. Use the original project files for evidence outside the index.

When continuing the latest saved change, call `relay_discover` with `mode: "resume"` and the current task as `question`. Resume mode puts the decision first and returns bounded, contiguous copies of its verified line ranges with their original indentation. Save focused citations that cover the edit anchor and the relevant test so the next agent can use those ranges directly. Open missing context as needed for the change and run the proposed checks. Resume mode falls back to evidence discovery when there is no saved decision.

To open the same verified handoff from a shell, run `agent-toolkit --project ROOT research resume` with the state directory used to save the decision.

To apply a verified draft from the Git worktree root, add `--apply`. Toolkit verifies the saved evidence and submits the same checked patch bytes to Git. The command reports the saved verification for the agent to run separately. Use plain `resume` to inspect evidence if the draft is stale or Git rejects it.

For a source draft that needs no new experiment revision, send `experiment_save` an empty `variants` array and a decision with `draft_patch`. Set `base` to link the decision to an existing revision. From a shell, pass the same decision object as JSON on standard input to `agent-toolkit --project ROOT research save-draft`. The shell command accepts `--base REVISION` for the same link.

For an existing unapplied patch, `save-draft --patch draft.patch --summary 'Change' --coverage 'Focused check passed' --check 'python3 check.py' --check-file check.py --ref 'source.py#L12-L18'` checks applicability and saves the handoff. `--check-file` pins the entire script. Omit it for a check that uses existing project files. Repeat `--ref` for any other relevant source spans.

An implementation handoff can set `decision.draft_patch` in `experiment_save` to a project-relative `.patch` file containing an unapplied Git diff. The decision pins the whole file by digest. When the patch and its cited source still match, resume returns the verified path and the saved check. In `decision.next_check`, give the runnable command and what must pass. If the command uses a temporary validation script, cite it as `path/to/check.py#file` in `decision.evidence`. The `#file` selector pins the full UTF-8 file, up to 64 KiB. Use `decision.limits` to record the checks already run and what they covered. Run `git apply --check` before applying the candidate, then run the saved check. Resume continues to show verified source ranges when the patch is unavailable or a cited file changed.

## Test a hypothesis against two revisions

Choose a check whose observations would lead to different decisions. State the expected observation for each revision before running it. The runner starts in each exported source tree. Resolve project paths from the working directory. Print one JSON object and exit successfully when the script produced a valid observation. Use a JSON boolean for `control` and an optional string for `witness`.

```json
{"observed":"incorrect_result","control":true,"witness":"Empty input produced one row"}
```

Before editing, run the script from the unchanged source root and confirm that it reports the predicted base observation with a passing control. For a change that affects an existing code path, the script can also run a focused public regression test for behavior that must still work. Reuse the same script for the final comparison.

Run from the Git worktree root after finishing the candidate edits. The example compares an exported `HEAD` with a pinned patch of the current worktree, including new unignored files.

```sh
agent-toolkit --project . research probe --base HEAD --capture-patch .probe.patch \
  --check .probe.py --runner /usr/bin/python3 \
  --expect-base incorrect_result --expect-candidate corrected \
  --budget-seconds 45 \
  --receipt .probe-receipt.json
```

The capture uses a disposable Git index. It saves the diff and excludes the check, receipt, and patch files supplied to the command. If the worktree changes during the check, the receipt marks the comparison inconclusive and still pins the tested patch. Use `--patch FILE` to probe a saved diff or `--candidate REVISION` to compare two commits.

The runner receives the pinned script as its sole argument. The command runs both legs in disposable Git exports without changing the worktree. Exports follow `git archive` rules for excluded files and submodules. An observation that matches the candidate prediction supports the change when the base prediction and both controls hold. Identical observations or an unusable run are inconclusive. A valid base paired with a failed candidate control or a different outcome contradicts the prediction. A failed runner or invalid observation includes a short diagnostic when available.

Add `--reject-patch incomplete.patch` to run the same check against a competing change on the same base. Choose a plausible implementation that handles an ordinary case, then check a nearby input where it and the candidate predict different results. The check supports the candidate when it reports a different observation for the competing patch and that patch's control holds. If the check accepts both patches, the result is inconclusive. The receipt pins the competing patch and its observation alongside the candidate.

Keep the patch and script alongside the optional receipt for replay. The receipt records the resolved Git commits or base plus patch digest, the check digest, runner, predictions, observed results, and any shared time budget. Cite it as `.probe-receipt.json#file` in an experiment result. `--timeout-seconds` caps each check execution. `--budget-seconds` sets one allowance across all checks, including a competing patch. Time spent preparing snapshots counts toward it. Snapshot I/O and cleanup finish before the command returns. A leg that runs out of time reports `timeout` and any remaining legs skip execution. Linux and macOS stop the runner's process group on exit or timeout. Windows starts a native executable such as `python.exe` in a Job Object before its first instruction and retires the job on exit or timeout. Snapshot paths isolate the input trees. The executable still runs with the caller's permissions, so use your normal sandbox for untrusted code and Dispatcher for resource-intensive checks. [Run a probe replay](probe-replay.md)

This Codex registration exposes the bounded read path. Add `experiment_save` to the allowlist for an agent authorized to write a decision.

```toml
[mcp_servers.project_research]
command = "/absolute/path/to/agent-toolkit"
args = ["--project", "/absolute/path/to/project", "mcp"]
enabled_tools = ["relay_discover"]
```

Use `experiment_save` to save a comparison in one transaction. Set `base` to an exact revision. By default, each row in `variants` uses that base and records only the changed settings. A row can use `from` with the zero-based index of an earlier row. Give completed variants a `result` with a verdict, metrics, and source locators. A row without a result remains a proposal. The optional decision keeps the summary, limits, proposed check, and cited claims together. Record the conditions the evidence covers and what still matters for adoption. A useful proposed check names the inherited conditions, the change under test, and a pass criterion for the combined setup.

Set `RESEARCH_RELAY_PROFILE` to an absolute reader profile path to publish `relay_evidence`. It supports focused evidence, pin verification, original source excerpts and structured comparison. Use `mode: "primary"` for grouped original comparison lines and `mode: "original"` for citation replay. The `citations` array narrows the replay to selected ranges. `toolkit_dispatch`, `toolkit_lease`, and `toolkit_research` accept a command and an array of arguments. The server caps captured command output and reports truncation.

Use `mode: "claims"` for the authored selection and verified comparison claims. Set `source_lines: true` in claims mode to include checked report lines. Set `context: true` in original mode to permit requested neighboring lines.

Call `relay_read_source` with a `topic` to open its pinned excerpts. Use `citations` to select `setup`, `cases`, `decision`, `scope`, or `cited` for all. Use a relative range such as `docs/notes.md:40-48` or a comparison alias such as `B:40-48`. Follow-ups recheck the source and omit unchanged lines already shown in the same connection. Add `context: true` to include requested neighboring lines, marked with `~`. Replay reports omitted neighboring lines separately from verified lines.

For explicit ranges, use `relay_evidence` with `mode: "verify"` and `citations`, or set `verify_only: true` in `relay_read_source`. The reply separates digest-verified ranges from neighboring context. Long ranges are paged automatically, including full reads with `reuse: false`. When a page returns a cursor, pass it by itself to `relay_read_source` in the same connection. The cursor carries the original range selection, context and reuse settings. Each page rechecks the source pins. The numeric `page_offset` interface also accepts the original topic, ranges and context. Paged replies list skipped verified locations when they fit.

Set `reuse: true` in `relay_evidence` proof mode to enable this behavior for the topic's subsequent original calls in the same connection. Explicit ranges then include requested neighboring lines by default, with `~` marking the extra context. Set `context: false` to request verified lines only. Original mode accepts `reuse: false` for a full reread of the selected range, or `reuse: true` to opt in for one call.

A reader profile can use a `.claims.json` companion to show shorter exact excerpts in the proof for a finding. Map the finding ID to ordered sections with a `label` and `refs`. Each reference names an existing line `pin` and gives inclusive source `lines` as pairs. Relay verifies the entire pin and displays the selected original lines. Each link shows a contiguous citation from the first through the last selected line. When the proof omits lines inside a displayed range, the noncompact view points readers to the original source read.

If the excerpts exceed the proof response size, Relay returns the verified claim headings and exact source ranges when they fit. Open the original rows with `relay_read_source`. The outline records citation coverage, and a subsequent source read can still return the raw rows.
