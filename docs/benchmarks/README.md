# Benchmark scope and measurements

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
