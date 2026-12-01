# Verified implementation handoffs

![Draft handoff comparison across three tasks. Toolkit used fewer uncached tokens and less agent time. Total tokens rose.](swe-bench-pro-handoffs.png)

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
