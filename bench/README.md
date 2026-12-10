# Symslice benchmarks

On Linux, run `bench/ladder` from a committed checkout. It builds once and uses
the four clones in `~/scratch/symslice-perf-repos`. It makes disposable shared
clones for edits and writes `bench/results/<git-sha>.json`. To check for >10%
regressions, add `--compare bench/results/42eb40cf756961cea51930839a762c3f6f0ac558.json`.

Cold timings cover a separate CLI code ingest with an empty index. Peak RSS
comes from GNU time. The Kubernetes process has a 4 GiB address-space cap.
Each cold ingest has a 180-second timeout. Set `--cold-timeout` to collect a
measurement beyond that budget. The JSON records the chosen timeout.
The one-file timing runs from writing an edit until its fingerprint appears in
SQLite, including the watcher debounce and up to 10 ms of observation lag.
Tool timing covers 20 sequential stdio MCP round trips after index publication
and one warm-up per tool. Session-memory stubs are disabled.
The p95 is the nearest-rank sample. Comparisons require matching fixture commits.
Component sizes use SQLite dbstat after the timed calls and edit. The main
database size and total on-disk footprint are recorded immediately after ingest.
A killed run has no completed performance sample. Tool errors report their
sample count and reason. A comparison fails if a previously measured metric
is missing.

Set `RUST_LOG=warn,symslice_engine=debug,symslice_storage=debug`,
`SYMSLICE_TIMINGS=1`, and `SYMSLICE_LOG_FORMAT=json` when serving or ingesting
to emit stage timings on stderr. Parse and read spans run concurrently, so
their per-file elapsed times overlap and should stand apart from the wall-time
share spent in sequential writer stages.

Run `bench/search-set/score --binary target/release/symslice-mcp --output scores.json`
against the pinned checkouts. The scorer uses the full question for NL and the same
manually selected terms for keyword and grep. Grep candidates are matching lines
ordered by number of distinct terms, then path and line. Symslice candidates are
symbols ordered by the tool. Both are scored at a cutoff of 25 candidates. The
RepoQA experiment uses four Rust needles from the release pinned in
`search-set/repoqa.json`. The two question sets have separate scores.

## Parity checks

```sh
SYMSLICE_PARITY=1 scripts/cargo-t --test integration -E 'test(parity::)'
```

The reference starts with an empty database at each step and creates one fixture
vector per extracted symbol. The test compares row counts, source hashes and
ranges, and dependency edges. The live path uses a watcher commit barrier
observable in the database.

The extended seeded delta/ingest campaign uses Cargo directly so it can exceed
the wrapper’s per-case deadline. Each route compares every step with a clean
rebuild. The seeded mutations touch disjoint paths, so the extended mode
reuses the clean rebuild for repeated fixture states. It also runs one
complete seeded watcher sequence. The short strict run covers a two-step
sequence and all mutations individually.

```sh
scripts/parity-long
```
