# Benchmark scope and measurements

## R35 held-out hypothesis comparison

Ten matched DeepSWE tasks compared manual Git test-first with Toolkit's `research probe`. Both workflows solved 6/10. Toolkit used 490,687 uncached tokens versus 612,891 for manual Git. The run cleared the token cap and missed the extra-solve target. See the [per-task results and method](r35.md) and [machine-readable measurements](r35.json).

## R34 matched hypothesis pilot

R34 compares one checked and one unchecked agent run on each of two pinned public tasks. This was a two-task exploratory comparison after iterative workflow tuning. See the [grades, attempt counts, model limits, usage, and public source pins](r34.md) and the [machine-readable summary](r34.json).

## Verified implementation handoffs

Three matched SWE-bench Pro V2 tasks used the same issue, pinned source and official verifier, model, shell tool inventory, and sandbox. Each writer prepared an unapplied Git patch and a runnable check. Each fresh reader started with the issue and the workflow entry point. The file workflow used a note and Git. The Toolkit workflow used `research save-draft` and `research resume --apply`. Both readers ran the saved check. Dispatcher allocated 4 GiB to the benchmark lane.

The table reads file draft and check → Toolkit. Tokens and agent time sum the writer and reader. Uncached tokens count uncached input plus output using provider cache receipts. Total tokens also count cached input. Agent time excludes queueing, image setup, and official grading. A direct reread is one source or test path directly read in both phases.

| Task | Official checks passed | Uncached tokens | Total model tokens | Agent seconds | Direct rereads |
| --- | ---: | ---: | ---: | ---: | ---: |
| Ansible distribution detection | 14/14 → 14/14 | 56,987 → 33,142 | 328,731 → 324,598 | 81.791 → 73.976 | 0 → 0 |
| Open Library CLI list and path arguments | 6/6 → 6/6 | 35,198 → 49,446 | 242,174 → 244,134 | 51.474 → 51.212 | 0 → 0 |
| Open Library Solr updater return value | 33/33 → 33/33 | 59,728 → 40,906 | 340,560 → 375,882 | 75.844 → 69.567 | 0 → 0 |
| **All tasks** | **53/53 → 53/53** | **151,913 → 123,494 (−18.7%)** | **911,465 → 944,614 (+3.6%)** | **209.109 → 194.755 (−6.9%)** | **0 → 0** |

Toolkit recorded 61,568 additional cached input tokens. The uncached savings depend on that cache reuse. Writers took 16.443 fewer seconds and readers took 2.089 more seconds across the three tasks.

An earlier matched run used the same three tasks with a separate save and apply workflow. Toolkit used 130,920 uncached tokens in 273.643 agent seconds, compared with 125,029 in 249.315 seconds for the file draft-and-check control. Total tokens were 1,156,328 with Toolkit and 1,152,741 with the file control. Both workflows passed all official checks and had zero direct rereads. The earlier run also included a note-only arm with 156,413 uncached tokens, 231.970 agent seconds, and seven direct rereads.

[Per-task counts for both draft-and-check runs](swe-bench-pro-handoffs.csv) · [Latest comparison chart](swe-bench-pro-handoffs.png)

## Standalone discovery with and without Toolkit

The speaker grille task requires an agent to recover a modeled design decision and the retention checks needed before adoption. Artifact Scout asks an agent to choose a filesystem walker from measured benchmarks and propose the next validation. Two trials per workflow used the same open-ended questions and original sources. Each cold reader started without an attached brief and could recover the handoff its writer left. Both workflows reused completed experiments.

The file workflow used the project files. The Toolkit workflow used project-scoped discovery and saved experiment records. The Toolkit readers were replayed from the exact measured writer handoffs after a reader-only fix. The writer-facing discovery response was byte-for-byte identical before and after that fix. Blind review scored all eight Toolkit phases 8/8.

The charts use arithmetic means. Total model tokens count cached input, uncached input, and output. The uncached column counts uncached input plus output. Elapsed time measures the successful agent phases. The full workflow sums the writer and reader. Index preparation, queue time, and failures before the first model turn are outside these means. Results describe these two tasks on one Linux workstation.

| Task and phase | Total model tokens, without → with | Uncached input + output, without → with | Elapsed seconds, without → with |
| --- | ---: | ---: | ---: |
| Speaker grille, cold recovery | 166,556.5 → 107,768 (−35.3%) | 19,868.5 → 26,296 (+32.4%) | 40.97 → 33.385 (−18.5%) |
| Speaker grille, full workflow | 518,900.5 → 394,965.5 (−23.9%) | 68,084.5 → 75,413.5 (+10.8%) | 108.34 → 97.11 (−10.4%) |
| Artifact Scout, cold recovery | 139,302 → 112,486.5 (−19.2%) | 35,494 → 22,310.5 (−37.1%) | 29.225 → 28.82 (−1.4%) |
| Artifact Scout, full workflow | 300,947.5 → 274,263 (−8.9%) | 72,531.5 → 61,335 (−15.4%) | 66.41 → 72.17 (+8.7%) |

[Per-trial counts](standalone-discovery.csv) · [Cold recovery chart](standalone-discovery-cold.png) · [Full workflow chart](standalone-discovery-full.png)

## Recording a variation

The baseline recorded a full setup for each revision. The linked workflow stored the initial setup once and recorded the one-field change against its parent. Both used the same run evidence. The token count measures the tool inputs required to record the variation and verdict. The byte count measures stored setup data for both revisions. The reduction is `1 - linked / full`. This is one pilot.

## Earlier pilot on returned evidence

For each of two topics, two fresh agents per workflow received the same open-ended question, could use the same underlying source evidence, and started without an attached brief. The baseline used the previous lookup entry point. The Toolkit workflow used proof lookup. Each answer had to pass evidence and citation review before the comparison qualified.

Each chart point is the number of tokens returned by tool and shell calls for one agent. The percentage compares the arithmetic mean for each workflow within one topic. It describes returned evidence volume for those indexed tasks. Total model tokens, latency, cost, and retrieval quality on other corpora require their own measurements.

[Measurements (CSV)](measurements.csv) · [Recording chart](experiment-records.png) · [Recovery chart](evidence-recovery.png)

The [decision replay](../decision-replay.md) provides a public synthetic test of source verification and experiment reuse. Benchmark source corpora and agent transcripts are outside this distribution.
