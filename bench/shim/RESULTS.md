# Shim corpus replay (2026-12-12)

794 unique read-only grep/rg commands extracted from the dev-i0/i1 agent-pilot transcripts (40 SWE-bench
instances, local images, --network none). Each command ran under `bash -c` from a Python parent (standing in
for the agent harness) with the real tools, then with the shim (glibc-2.17 release build) first on PATH.
Real rg is static ripgrep 14.1.1 wrapped with `--sort=path` in both arms (SORTED_RG=1) so its output order is
deterministic; without it 136 commands differed only in line order between runs.

- Pass (stdout minus `## path > Symbol Lstart-end` lines, stderr and exit code identical): 785 / 794.
- The 9 others are nondeterministic in the real tools: 8 `ps ... | rg` (process IDs), 1 two concurrent rg
  writing interleaved stderr. A second real run also differs on these.
- Headers: 1,151 lines on 243 commands; output bytes +3.8% (2,116,731 -> 2,197,799).
- Whole-command wall time (one run each, host load 13-20 from other jobs): median 98.8 ms real vs 109.0 ms
  shim (median delta +8.3 ms, p90 +41.9 ms); with headers +18.7 ms median, +55.7 ms p90; without +2.7 ms median.
- A host build linked against glibc 2.39 printed a loader warning (weak `pidfd_spawnp`) on every run in these
  glibc-2.35 images; build with `cargo zigbuild --target x86_64-unknown-linux-gnu.2.17` for containers.

Reproduce: `SORTED_RG=1 bench/shim/run_corpus.py BINARY bench/shim/corpus.json out.json 4`, then
`python3 bench/shim/analyze.py out.json`.

## Capture-file mode (2026-12-12, shim5)

Claude Code's Bash tool sends stdout to a file (`/tmp/claude-<uid>/<project>/<session>/tasks/<id>.output`),
not a pipe. With `CAPTURE=1` the replay sends each command's stdout to such a file and sets
`SYMSLICE_SHIM_HEADERS=1` (both arms; the real tools ignore it).

- Pass: 785 / 794; the same 9 real-tool nondeterministic commands (8 `ps | rg`, 1 interleaved rg stderr).
- Headers: 1,151 lines on 243 commands; bytes +3.8% (2,116,803 -> 2,197,789).
- Whole-command wall time (one run each): median 87.5 ms real vs 96.3 ms shim; delta median +9.9 ms,
  p90 +39.7 ms; with headers +18.3 ms median, +46.0 ms p90.

Smoke in the astropy-12907 image (`rg -n '_coord_matrix\(' astropy/modeling/separable.py`): headers appear
in a Claude-style capture file without any setting and in `> /tmp/x.output` with `SYMSLICE_SHIM_HEADERS=1`;
the same redirect without the setting and `| head -2` with it are the real output.

Reproduce: `CAPTURE=1 SORTED_RG=1 bench/shim/run_corpus.py BINARY bench/shim/corpus.json out.json 4`.
