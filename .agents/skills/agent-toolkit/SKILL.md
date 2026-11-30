---
name: agent-toolkit
description: Resume an agent's recorded request, branch or rebase an experiment, or recover cited evidence from an indexed project using the Agent Toolkit MCP.
---

# Agent Toolkit

## Resume a request

If a recovery packet already gives the current request and status, use it. Otherwise call `request_latest` with the ledger session ID. A completed request can supply evidence for the next step. Use `requests_list` for earlier unfinished work and `request_get` for its details. An `observed` request has no recorded decision yet.

Update the admitted request with `request_update`. Keep the next unverified action, any active job ID, and a reference to the result. If another agent may update the same request, pass its `expected_revision`. On a conflict, read the current record before changing it.

## Change one experiment

If the revision ID is missing, use `experiment_heads` and follow a candidate’s history with `experiment_log`. Start the variation from its exact parent revision. Use `experiment_commit` with `parent` and only the fields that changed in `set` or `unset`. Put an inherited field in `requires` if the change depends on its value. For example, lowering a material parameter by a percentage depends on the reference value used in the calculation.

`experiment_diff` shows the recorded change. `experiment_checkout` resolves the complete setup for a rerun. Once a run has evidence, use `experiment_record` with its revision, verdict, metrics and original source references such as `runs/load.csv#L2-L4`. Keep a failed result when it answers the question.

When the baseline changes, preview `experiment_rebase` with the original `base`, branch `tip`, and new baseline `onto`. For each step:

- `evidence_available` means verified evidence exists for that setup. Check that its conditions cover the new question.
- `rerun` means the edit carries over and the resulting setup needs evidence.
- `conflict` means a changed field or dependency needs a decision before replay.

Apply a conflict-free plan with `apply: true` when the new revisions are wanted. Keep the original results attached to their original setups.

For an implementation handoff, save the decision with `experiment_save`. Pin small contiguous source ranges for the edit and the relevant test. A fresh agent can call project-scoped `relay_discover` with `mode: "resume"` to use those verified ranges directly and inspect missing context when needed.

If you have prepared an unapplied Git diff, save its project-relative path as `decision.draft_patch`. Save the runnable check in `decision.next_check` and what it covered in `decision.limits`. If the check needed a temporary script, keep it beside the patch and cite it as `path#file` in `decision.evidence` so a fresh agent can rerun the same check after `git apply --check` and application. Keep independent verification for any gap the saved check leaves.

For a source-only draft, use `variants: []` and attach the decision to `base` when the exact existing revision is known. In a shell, `agent-toolkit --project ROOT research save-draft` takes the decision object on standard input, with optional `--base REVISION`. Use `agent-toolkit --project ROOT research resume` with the same state directory to open the verified handoff.

For a saved patch at the Git worktree root, `save-draft --patch PATCH --summary CHANGE --coverage RESULT --check COMMAND` checks applicability and records the handoff. Add `--check-file PATH` to pin a saved script and repeat `--ref PATH#LSTART-LEND` for original source. `research resume --apply` checks and applies the verified draft. Run the saved check separately.

When a decision depends on an uncertain behavior, predict what one focused check should observe on the base and candidate. Run the check on the unchanged source before editing. Confirm that it sees the predicted baseline behavior and that the control passes. Use `research probe` to run the same script on both pinned revisions. Finish edits before running `--capture-patch` to pin the current candidate. Set `--budget-seconds` to leave time to act on an inconclusive result. For `--reject-patch`, check an input where the candidate and a plausible alternative predict different results. Resolve project paths from the check's working directory. Emit `{"observed":"label","control":true}` with the actual label and control result. Add a short string `witness` if useful. Use the diagnostic to fix an unusable check. Pin the optional receipt as `path#file` when recording the result. Route substantial checks through Dispatcher.

Use the `agent-dispatcher` skill for queued execution and the `tmp-ttl` skill for disposable run directories. Save durable evidence before a lease expires.

## Answer a new question

When `relay_recover` is available, start with short phrases for the decision, its measurements, and any failed alternative. The reply includes recent experiment changes and source-checked findings. Open an exact finding or revision if you need additional evidence. Treat a proposed revision as a plan until it has a recorded result with verified references.

On a project-scoped MCP server, use `relay_search` when you know the question but lack an exact finding. Search for a short literal phrase and open the selected ID with `relay_prove_finding` before using the result.

For an indexed topic, start with `relay_evidence` in `proof` mode. Use `relay_read_source` to open relevant original lines. Cite those lines and preserve the conditions on the result. If search has no evidence, inspect the primary sources. To make a verified decision discoverable for the next agent, index its original lines with `agent-toolkit --project ROOT research publish`. The separate `research_relay_discovery` tool handles legacy context receipts and comparison draft checks.
