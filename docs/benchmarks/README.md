# Benchmark scope and measurements

## Recording a variation

The baseline recorded a full setup for each revision. The linked workflow stored the initial setup once and recorded the one-field change against its parent. Both used the same run evidence. The token count measures the tool inputs required to record the variation and verdict. The byte count measures stored setup data for both revisions. The reduction is `1 - linked / full`. This is one pilot.

## Recovering evidence

For each of two topics, two fresh agents per workflow received the same open-ended question, could use the same underlying source evidence, and started without an attached brief. The baseline used the previous lookup entry point. The Toolkit workflow used proof lookup. Each answer had to pass evidence and citation review before the comparison qualified.

Each chart point is the number of tokens returned by tool and shell calls for one agent. The percentage compares the arithmetic mean for each workflow within one topic. It describes returned evidence volume for those indexed tasks. Total model tokens, latency, cost, and retrieval quality on other corpora require their own measurements.

[Measurements (CSV)](measurements.csv) · [Recording chart](experiment-records.png) · [Recovery chart](evidence-recovery.png)

The [decision replay](../decision-replay.md) provides a public synthetic test of source verification and experiment reuse. Benchmark source corpora and agent transcripts are outside this distribution.
