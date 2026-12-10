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

## Kubernetes scale follow-up

The 667,660-vector profile measured 2.49 s for a warm SQLite vec0 scan.
An unrestricted weighted FTS query for the ladder's NL terms took 5.45 s.
Large NL indexes now cap conjunctive lexical candidates and report lower-bound
match counts. The SIMD int8 scan reads only the winning symbol IDs from
SQLite. In a capped probe the scan took 21.85 ms median and the ID reads
0.108 ms. The full warm request took 41.61 ms median. Matrix loading runs in
the background, with a degradation warning until it finishes. Health returns
"computing" while indexing or analysis runs and caches the result by generation.

A capped profile over the pinned Kubernetes checkout took 81.30 s wall at
677.2 MiB peak RSS. The bulk writer spent 10.20 s in symbol and reference
writes and 1.12 s in vector writes, compared with 40.8 s and 54.5 s in the
previous instrumented release. Rebuilding secondary indexes took 8.29 s and
building FTS took 4.51 s. First builds use a private staged database, batches of
up to 1,024 files, a larger page cache and synchronous writes disabled. The
final database is synchronized and published by rename. An abandoned staging
file is discarded before another first build. Incremental writes use normal
WAL settings.

The watcher yields periodic scans when an edit arrives. Existing-file edits
reuse manifest resolution inputs and avoid rewriting unchanged symbol bodies,
embeddings and dispatch inputs. The previous missed Kubernetes update arrived
during a full sweep. Its single-file writer also spent time refreshing
dispatch roots for unchanged names.

| Search split | Prior NL top one / top five / MRR@25 | Follow-up |
| --- | --- | --- |
| Tuning, 67 | 21 / 38 / .421 | 21 / 36 / .419 |
| Old holdout, 33 | 11 / 25 / .502 | 11 / 25 / .506 |
| Fresh holdout, 30 | 14 / 23 / .621 | 14 / 22 / .620 |
| RepoQA, 600 | 285 / 397 / .561 | 283 / 393 / .557 |

The largest scored index contained 49,775 symbols. The label sets exercise
the existing small-index search path. The Kubernetes probe exercises the
large-index path, with latency measured separately from ranking accuracy.

The [follow-up ladder](results/06a3d7a971ec145aee0b9b290b9489a4b2e7e624.json)
used four Rayon threads, a 2 GiB systemd memory cap with swap disabled and a
4 GiB Kubernetes address-space cap. Kubernetes cold ingest took 86.64 s at
790.1 MiB peak process RSS, compared with 131.27 s at 270.6 MiB in the
original ladder. The preceding bulk implementation took 92.24 s in the same
ladder. The follow-up deferred the structural edge index and enabled two SQLite
sort workers for secondary index creation. Shared disk load varied across runs.

Kubernetes warm NL took 27.43 ms median and 29.95 ms p95. The first call took
20.22 ms and the vector matrix was ready in 6.01 s. The separate instrumented
probe above encountered one warm-up timeout under shared I/O pressure. The
follow-up ladder recorded zero warm-up timeouts. First health returned
"computing" in 84.65 ms, the result was ready after 24.30 s and cached calls
had a 1.22 ms median. The single-file edit committed in 0.215 s on Kubernetes
and 0.051 s on Django. Five additional Django edits with the preceding bulk
build took 0.051 s median.
