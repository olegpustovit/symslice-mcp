# Release performance on the pinned fixtures

## Query profile

The 642,364-symbol Kubernetes fixture exposed a keyword lookup bottleneck. A
warm exact-name search spent 23.25 ms of 24.45 ms in the name-postings SQL.
B-tree equality for names and qualified names cut that to 0.062 ms in a
2.655 ms handler. Median per-request SQL share fell from 95.3% to 2.7%.
Measured SQL shares for outline and read were 8.8% and 0.7%. Median stdio
round trips were 5.46, 2.38 and 1.75 ms, respectively. These profiles predate
the typed-reference integration.

A separate profile of the release ladder build, with 667,660 Kubernetes
symbols, measured named SQL spans at 12.2% of keyword handler time, 16.2% of
outline and 21.2% of read. The respective profiled warm stdio medians were
4.04, 3.18 and 2.32 ms. SQLite accounts for a minority of these warm handlers
and a majority of measured cold indexing time.

On the Django stage baseline, connection opening was 24.3% of keyword search,
37.6% of outline and 35.3% of read. The respective SQL shares were 27.8%,
12.0% and 3.6%. Search ranking was 6.4%. Search-specific formatting and
response serialization were 11.4% and 9.7%. Repository freshness overhead on
those paths was 0.1% each. The fleet's scratch profile directory has the Django
search, read and references flame graphs. The samplers record activity on
both request and worker threads.

## Cold indexing profile

Instrumented Kubernetes code ingest took 207.0 s inside the handler under a
2 GiB cap. SQLite symbol and vector writes took 47.8 s (23.1%) and 58.6 s
(28.3%). Embedding took 34.6 s (16.7%), dispatch refresh 24.2 s (11.7%) and
walking 0.28 s (0.13%). Median per-file read and parse spans were 0.487 ms
and 3.09 ms. Per-file work overlaps across threads and read time also falls
inside the parse span. Under the same cap, an intermediate build before typed
references took 167.0 s in the handler, with 91.9 s in the two write stages,
9.7 s in embedding and 11.1 s in dispatch refresh. The shared machine's load
varied between samples.

The instrumented release ladder build took 152.0 s inside the handler under
the same cap, with 40.8 s of symbol and reference writes and 54.5 s of vector
writes. Those stages accounted for 62.7% of handler time together. Embedding
took 6.9 s, dispatch refresh 7.6 s and walking 0.25 s. It used 276.9 MiB peak
RSS and committed 27,276 files and 667,660 symbols.

## Django storage

Decimal MB, measured with SQLite dbstat. The pre-optimization index stored
36.0 MB of raw symbol bodies. The combined build obtains bodies from live,
hash-checked source and retains body terms in contentless FTS.

| Component | Before optimization | Refs-only | Combined |
| --- | ---: | ---: | ---: |
| Main database | 147.68 | 183.02 | 146.12 |
| Symbols and lookup indexes | 73.27 | 74.80 | 34.41 |
| FTS | 14.87 | 14.87 | 15.55 |
| Vectors | 51.55 | 51.55 | 51.55 |
| Graph edges | 6.72 | 8.68 | 8.68 |
| Dispatch | 0.59 | 0.59 | 2.91 |
| Typed reference tables and indexes | 0 | 32.42 | 32.36 |

The refs-only build had 441,600 reference records. The SQLite database and
retained WAL together used 367.44 MB on disk. Combined footprint was 146.16 MB.
Component sizes for the combined build were sampled after the ladder's edit.

## Scoped edits

SQLite's dispatch aggregation originally scanned the full dispatch input name
index. Grouping by the edited names makes SQLite look up just those names.
Across two separate sets of five profiled Django edits, median dispatch
refresh fell from 53.3 ms to 8.37 ms and median edit-to-commit fell from
0.467 s to 0.285 s. Both runs shared the machine with other jobs.

## Release ladder

The [four-fixture run](results/c7a9b589756b3417abd6ac8ad2ffd4837e118d8b.json)
used four Rayon threads and a 2 GiB systemd memory cap. Kubernetes also ran
with the ladder's 4 GiB address-space cap. Kubernetes cold ingest took
131.27 s at 270.6 MiB peak RSS. Its 2,029.50 MB database included 498.16 MB of
typed-reference pages. Django used 147.84 MB of database space, including
32.42 MB of reference pages. The Django edit committed in 0.172 s.

The keyword, outline and read medians were 1.87, 0.70 and 0.62 ms on Django
and 1.98, 2.15 and 1.24 ms on Kubernetes. Kubernetes NL search and health
hit their request deadlines, and its watcher edit exceeded the 15 s
observation window. The comparison gate flagged Aho-Corasick NL search and
ripgrep disk footprint.
