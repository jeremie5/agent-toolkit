# Research Relay

Research Relay is a local experiment index for agents who share a project. A producer records a finding or a routine run once. Readers follow topics, compare related runs and open the original evidence at a specific row. One SQLite file holds the index and decision receipts. The CLI requires Python 3.9+ and runs without a server or third-party packages.

## Install locally

From this directory, link the executable into the user's bin directory. The link uses the current checkout.

```bash
mkdir -p "$HOME/.local/bin"
ln -s "$(pwd -P)/relay.py" "$HOME/.local/bin/research-relay"
ln -s "$(pwd -P)/relay.py" "$HOME/.local/bin/research-relay-recover"
"$HOME/.local/bin/research-relay-recover" --help
```

## Hand a topic to a reader

Create one reader profile for the project and give the reader its path and a topic or finding ID. The two profile paths resolve relative to the profile file. A profile next to the project's database can contain `{"db":"research.sqlite","root":"."}`.

```bash
research-relay-recover /path/to/reader.json --topic delivered-torque
research-relay-recover /path/to/reader.json --id wide
research-relay-recover /path/to/reader.json --topic delivered-torque --source-lines
```

The read-only entry point opens the verified text brief in one call. It groups excerpts by original path and labels the source line or range. With `--source-lines`, it starts with the indexed result and next check and prints numbered original excerpts with decision references first. Use line references when the nearby field names or surrounding sentences carry meaning. For JSON pointers without line metadata, cite the pointer. Use the full CLI to publish results, register subscriptions, list multiple findings or acknowledge decisions.

Use `--evidence` for compact original values, source locations, and pin numbers. Replace it with `--verify` to recheck each original digest and report a short confirmation. If an unchanged JSON value has moved since this chat’s recent recovery, verification reports its current citation. Replace `--evidence` with `--source-lines --full --pin N` to reopen one pinned excerpt verbatim. Repeat `--pin` to select several. A digest mismatch identifies the changed source before any results are printed.

The read-only `relay_evidence` MCP tool exposes these lookups through one project profile. Call it with `topic` and `mode`. The modes are `evidence`, `verify`, `source`, `context`, `comparison`, and `legacy`. Use optional `pins` with the verified evidence, source and context views. Each result contains a single text payload with the original citation ranges. A current session can reach the same tool by adding `--call` to the server command and piping in one JSON argument object.

Use `mode="context", pins=[N], context_lines=4` to check a citation and inspect nearby lines in the original file. Omit `pins` to inspect all pins for the topic in a single bounded response. To reverify whole line pins you already received without repeating their text, pass `seen_pins` and the `seen_map` printed in the previous evidence or context result. The map binds pin numbers to the finding and source locators. Focused quotations and JSON-pointer pins still show the original line because it can contain material outside the pin. The CLI uses `--context 4 --pin N`, `--seen-map HASH`, and repeated `--seen-pin N` for received lines. The neighboring lines are current file contents. The pin itself is checked against its archived digest.

```bash
codex mcp add research-relay-evidence -- /usr/bin/python3 -B /path/to/discovery_mcp.py --profile /path/to/reader.json --relay /path/to/research-relay --recover /path/to/research-relay-recover
```

A reader profile can add pinned context to an older finding with an optional `references` map keyed by finding ID. Each item uses the index's `ref`, `sha256` and `role` fields. Use this for original controls, qualification limits or decision evidence absent from the archived index. If a long decision line contains a short criterion, add a verbatim `focus` string to its single-line decision pin. The numbered view shows that phrase with the original line number after validating the whole line and the exact phrase. Profile pins are verified before any output and add context without editing archived entries.

An optional `reader.sections.json` next to `reader.json` groups evidence by comparison or condition in compact mode. Under each finding ID, map section headings to objects whose keys are existing pin locators and whose values are short display labels. Relay reads the values from the original pins, prints source citations alongside them, and includes ungrouped pins at the end. The profile, pin numbers, and original-source view are unchanged.

Use `mode="comparison"` or `--comparison` for an archived minimum-response comparison. A sibling `reader.comparisons.json` maps finding IDs to named source snapshots, matched controls, a floor, and case selectors. Relay recalculates pass/fail from the saved numeric evidence and checks bracket order against both saved endpoint responses. Optional recorded input links tie snapshots to the SHA-256 declarations in their reports. Relay returns the checks, original line citations, and the finding's pinned decision and scope. Keep comparison definitions beside the reader profile so their paths remain relative to that project.

Set `source_command: true` or add `--source-command` to include a Bash command for the cited controls, outcomes, decision and scope lines. Relay derives the command from the checked selectors and merges overlapping ranges. The shell reads current original files and archives. The lookup verifies source digests before returning the command. Set `source_witnesses: true` or pass `--source-witnesses` to include the numbered lines from the verified snapshots in the same response.

Set `case_rows: true` or pass `--case-rows` to receive one JSON line per case. Each candidate row carries its control response, screen result, bracket endpoints, and original citations. Relay returns decimal values as strings to preserve the archived precision.

To check numeric coverage in a draft, pass `case_claims` or `--case-claims JSON` in comparison mode. Use the returned case names as keys and submit the `control_response`, `last_pass`, and `first_fail` strings where those fields exist. Relay returns only discrepancies and their sources. This check covers numeric values.

Use `structured: true` or pass `--structured` to receive the checked comparison as one JSON object. Each binding uses `file alias:line` or `file alias:first-last`. Resolve the alias through `files` and paths through `root`. The MCP result carries the object in `structuredContent` with a short text acknowledgement. The CLI and `--call` print the JSON object directly.

When starting another agent's task, generate the brief with `--full` and attach its output with the decision question. Include the original control, the current scope, and the next check in the finding. The reader gets the finding and its source excerpts on arrival.

In a Codex chat, recovery keeps a five-minute receipt for the last brief in the local runtime directory. A repeated text brief or read verifies the originals again and reports which excerpts were already delivered. Use `--full` at either command to display the full evidence, including after a context reset. The receipt contains hashes and line positions. JSON briefs still return each excerpt.

## At the next experiment decision

Choose a database on a local filesystem shared by the participating agents. Give each agent the same database and the path to its checkout. For example, in a project working directory:

```bash
relay() { /path/to/research-relay/relay.py --db "$PWD/research.sqlite" --root "$PWD" "$@"; }

relay watch motor-design delivered-torque
relay inbox motor-design
```

Agree on a topic named for the assumption another workstream relies on. A subscription also discovers existing findings. Check the inbox when choosing the next experiment or before submitting a related batch. If a shared prerequisite is uncertain, run one representative case first. Delivery is pull-based. An agent already executing a job receives the finding the next time it checks.

The producer can publish directly from the job that already writes the primary result. The paths and numbers below illustrate the interface.

```bash
relay publish nominal --family motor-force --topic delivered-torque \
  --set method=static-model --set current_A=10 --set gap_mm=1.0 \
  --result 'Nominal geometry clears the load.' --limit 'One static operating point.' \
  --ref 'runs/nominal/force.csv#L1-L2' --control 'inputs.json#/required_force_N' \
  --scope-ref 'inputs.json#/method_scope'

relay publish wide --base nominal --set gap_mm=1.2 \
  --result 'The larger gap misses the required load.' \
  --limit 'One static operating point.' --reopen 'Check the measured assembly gap.' \
  --ref 'runs/wide/force.csv#L1-L2' --ref 'inputs.json#/required_force_N'

relay publish wide-repeat --base wide --kind routine \
  --result 'Same outcome on replay.' --ref 'runs/wide-repeat/force.csv#L1-L2'
```

Put the decisive observation first and its reference requirement or control second when available. Choose the experimental variables and method appropriate to the question. Include units and evidence class in settings. A publisher can generate the routine command from its own output using a run ID and a report selector. There is no new report to author for that command.

```bash
relay find --query torque
relay brief wide --text
relay compare motor-force --read 1 2
relay show wide
relay read wide 1
relay ack motor-design wide 'Measure the assembled gap before repeating the load test.'
relay receipts wide
```

`find` searches IDs, families, topics and result text. `compare` shows the family in publication order with each changed setting, scope and reopening condition. Each optional evidence index must exist on every returned entry. For heterogeneous sources, use `show ID` to list references in order, then `read ID 1` for one original. Use `--history` on a listing to include routine runs and superseded findings. Lists start with the 20 most recent matching entries, shown chronologically. When another page exists, the command prints its cursor. Use `--before N` to go further back, or `--after 0` to start at the beginning and page forward.

`brief ID` returns one JSON object with the finding, effective settings, and verified source excerpts. Use `--control` for the comparison the result should reproduce or beat, `--scope-ref` for the original method limits or evidence gaps, and `--decision-ref` for an original acceptance condition or next measurement. These flags use the same locator syntax as `--ref` and can be repeated. Existing references appear as evidence. `brief --topic TOPIC` works when the topic has one current material finding. For several, use `find --topic TOPIC` and select an ID. A brief defaults to an 8 KiB total output limit and fails without emitting a partial result if evidence has changed or the limit is exceeded. Use `show` and a targeted `read` for larger sources.

A successful brief has checked the digest of every excerpt it returns. Use `brief --text` when reading a handoff. It groups excerpts by original file and prints the line and selector with each excerpt. The default JSON output exposes the same location in `source_root`, `ref` and, where available, `source_line`. JSON pointer citations remain valid when a source has no line metadata. Cite these original locators directly. Open more source material when a specific question about the decision, control or scope remains.

## What to record

| Event | Entry |
|---|---|
| A variant reproduces a result under the same decision rule | `--kind routine --base ID`, changed settings, result and a reference. The family history keeps it. |
| A result crosses a tolerance, narrows a cause, or changes another team's assumption | Publish a finding with the exact scope, primary evidence and a reason to revisit. Subscribers see it. |
| Another method independently tests a claim | Use `--kind replication`, identify the method and link its own evidence. Re-reading an existing result can verify arithmetic or provenance. |
| A claim or citation was wrong | Publish `--kind correction --supersedes ID`. Readers of the old topic receive a new item even if they already acknowledged the old one. Both versions stay inspectable. |
| A revised condition gives a different answer | Publish a sibling or child. Different operating points can both be valid. Explicit supersession is for a replaced claim. |

`--base` inherits the family, topics and the effective experimental settings. `--set` overrides individual settings. A correction without an explicit base inherits the superseded entry's settings. Each entry owns its result, limits, reopening conditions and references. State any qualification the reader needs when seeing that finding alone. Put common assumptions in settings. When the comparison requires a different set of variables, start a new root in the same family and set its conditions explicitly.

## Evidence and persistence

References accept project-relative text lines (`path#L2-L4`), JSON pointers (`path#/results/0`), and either selector inside a tar member (`file.tar.gz!member#L2`). Publication hashes the selected bytes. For JSON pointers it hashes the selected value serialized with sorted keys. Reading resolves the pointer in the supplied checkout and checks that digest. A moved line, missing file or changed selection can therefore require a new reference. A change elsewhere in the same source can leave the selected value valid. For a claim about the identity of a whole run, also reference its immutable manifest or archive receipt.

Keep the database with the project's durable evidence. Keep the underlying source or its existing archive while a finding depends on it. The database stores locators and digests with the claim. A backup requires both the database and the evidence it references. A checkout moved to another machine can use the same database with a new `--root`.

Writers use SQLite transactions. Reusing an entry ID with identical arguments and evidence is idempotent. Conflicting content requires a new ID. A decision receipt belongs to one reader and one finding. Concurrent readers have independent inboxes. Job IDs and user-request IDs can be recorded alongside experiment settings when relevant. Existing execution queues and request tracking can continue using their own IDs.

Run `python3 -B -m unittest discover -s /path/to/research-relay -p 'test_*.py'` to exercise the CLI through real subprocesses. The tests use temporary databases and synthetic source files; no external project evidence is required.

## Experiment revisions

Use the lineage MCP server when a run is an exact parent plus a settings change. A root revision declares the setup once. A child supplies its exact parent and the settings to set or remove. Use stable setting keys such as `material.remanence_T` and put reproducibility inputs such as solver versions and asset digests in the setup. The ledger stores each identical delta once across branches and reconstructs a setup by replaying its parents.

```bash
codex mcp add research-relay-experiments -- /usr/bin/python3 -B /path/to/experiment_mcp.py --db /path/to/lineage.sqlite --root /path/to/evidence-root
```

| MCP tool | Operation |
|---|---|
| `experiment_heads` | Discover branch tips without a revision ID. |
| `experiment_log` | Follow parent revisions and page through their deltas. |
| `experiment_commit` | Start a root or branch from an exact revision. Send changed keys in `set`, removed keys in `unset`, and assumptions that must keep their meaning in `requires`. |
| `experiment_diff` | Read only the changes from the parent, or compare with an explicit base. |
| `experiment_checkout` | Reconstruct all declared settings for a revision. |
| `experiment_record` | Record a run's outcome with original source pins. Include the files that constrain reproducibility among the pins. |
| `experiment_results` | Find evidence for the exact setup, with its originating revision and current pin verification. |
| `experiment_rebase` | Preview a range from `base` through `tip` on `onto`. Pass `apply: true` to create the new revisions atomically. |

A rebase checks edited keys and every required inherited value before replay. A conflicting step blocks its descendants. A step with verified evidence for the exact reconstructed setup reports `evidence_available`. Other replayable steps report `rerun`, with stale evidence identified separately. Outcomes stay on their original revisions. The tool reports evidence for the declared setup, so record every input that can affect interpretation before relying on a match.

Existing agents can invoke the same handlers by piping one argument object to `experiment_mcp.py --db PATH --root PATH --call TOOL`. For example, `experiment_heads` accepts `{}`. Use synthetic source files to check exact-evidence reuse, changed-input reruns, and conflicting assumptions without depending on a particular project's archive.
