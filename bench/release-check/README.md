# v0.3.0 release check

Tested the Linux x86_64 release binary built from `1ff2fdc` with Rust 1.100.0. [Breadth results](breadth.json) record the exact fixture revisions, binary checksum, tool arguments, response evidence and timing. [Real-client results](clients.json) and [interrupted-build results](recovery.json) use the same binary.

## Breadth

All ten fixtures across six languages passed the six-tool session and edit check. Each fixture used a clean checkout and its own index directory. Cold measurements used code-only ingest. A fresh stdio session used that index for exact and natural-language search, outline, read, references, impact and health. The edit test added a definition, waited for the watcher to publish it and verified it through search. The Kubernetes health summary was ready after 53.23 s and its measured ready reply took 2.27 ms.

| Repository | Language | Cold ingest (s) | Peak RSS (MiB) | Index (MiB) | Edit visible (ms) |
| --- | --- | ---: | ---: | ---: | ---: |
| aho-corasick | Rust | 0.66 | 63.1 | 4.81 | 74 |
| ripgrep | Rust | 0.95 | 99.5 | 12.26 | 52 |
| click | Python | 0.51 | 81.3 | 8.39 | 123 |
| pflag | Go | 0.28 | 59.4 | 3.78 | 63 |
| uuid | Go | 0.16 | 50.7 | 1.74 | 42 |
| ky | TypeScript | 0.97 | 88.7 | 10.60 | 114 |
| jsoup | Java | 1.17 | 98.9 | 17.96 | 53 |
| cjson | C | 0.46 | 75.0 | 3.57 | 114 |
| django | Python | 13.95 | 265.1 | 139.30 | 207 |
| kubernetes | Go | 117.37 | 756.4 | 1884.99 | 288 |

The largest files here are the largest tracked files in each fixture's primary language. Kubernetes's generated OpenAPI file exceeded the source cap. cJSON's test fixture matched its gitignore rule. The outline reported those exclusions and returned source-checked outlines for the largest indexed files. Reference samples were checked against the pinned source, including Django's imported `URLResolver`, Ky's constructor call, jsoup's `List<Node>` and cJSON's call in `cJSON.c:101`.

## Client and restart checks

Claude Code 2.1.334 and Codex CLI 0.169.0 registered Symslice in temporary config directories. Both worked from a ripgrep subdirectory against the same index, recovered from an interrupted tool turn and a killed server, and returned the current main function after a branch switch and rebase across 171 changed paths. The old checkout returned `fn main()` at line 48. The new checkout returned `fn main() -> ExitCode` at line 43. Claude Code reported its interrupted turn as `error_during_execution` and then answered correctly in the same session.

Three Django builds were killed at 2,599 of 3,243 input files. After restart, outline, search, read and references matched the clean build in all three trials.

## Performance gate

The [release ladder](../results/1ff2fdc734f11b7a5606453981ebd0cd3bce9d02.json) used four Rayon threads, a 2 GiB systemd memory cap with swap disabled, and the ladder's 4 GiB Kubernetes address-space cap. It exceeded the 10% limit against the [committed baseline](../results/06a3d7a971ec145aee0b9b290b9489a4b2e7e624.json). Kubernetes cold ingest was 86.64 → 129.43 s, edit visibility was 0.215 → 0.264 s and NL p95 was 29.95 → 34.29 ms. The candidate's warm Kubernetes NL median was 25.59 ms, compared with 27.43 ms in the baseline.

A [control rerun](ladder-control.json) used the byte-identical baseline binary and the same ladder configuration. Its Kubernetes cold ingest took 166.59 s, so the historical 86.64 s result did not reproduce. The candidate still exceeded the control on Kubernetes edit visibility (0.194 → 0.264 s) and exact-search median (0.51 → 0.65 ms). The historical gate remains open. See [comparison.json](comparison.json) for every threshold miss against each baseline.

### Final release candidate A/B

The release builds of `0e470e3` and `6a44d01` ran on Django and ripgrep with three paired trials per repository, alternating which build ran first. No metric was more than 10% slower in all three pairs.

The ladder's median-based gate flagged sub-millisecond p95s for Django health, impact, reads and references, and for ripgrep impact and reads. It also flagged Django edit visibility (51 → 61 ms), ripgrep natural-language search p95 (9 → 13 ms), and ripgrep cold indexing (0.631 → 0.703 s).

## Reproduction

Clone the public origins and check out the commits listed in `breadth.json` under `~/scratch/symslice-perf-repos`, or pass `--repos`. The ripgrep fixture also needs its `13.0.0` tag for the client check. The client script uses local sign-ins when available and copies only their credentials into temporary private folders for the run.

```sh
export CARGO_BUILD_JOBS=5 RAYON_NUM_THREADS=4
cargo +1.100.0 build --release --locked
uv run --script bench/release-check/run.py target/release/symslice-mcp /path/to/breadth.json
uv run --script bench/release-check/clients.py target/release/symslice-mcp /path/to/clients.json
uv run --script bench/release-check/recover.py target/release/symslice-mcp /path/to/recovery.json
```
