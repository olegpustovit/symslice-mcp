# Search benchmark, round 2

The frozen corpus contains 100 source-checked questions across aho-corasick, ripgrep, Django, Ky and pflag. The 30 previously scored questions stayed in tuning. SHA-256 order of the 70 new repository/answer pairs assigned 33 to holdout before scoring. The fixture commits and split are in round2-fixtures.json and round2.tsv. RepoQA is a separate evaluation of all 600 needles across the six languages in the pinned 2024-06-23 archive, using the released source snapshots. Its keyword and grep queries use up to three low-frequency terms from each description, chosen without reading the answer. The 100-question set uses author-selected keywords.

| Method | Tune (67) | Held out (33) | RepoQA (600) |
| --- | ---: | ---: | ---: |
| Existing NL, Potion base | 7 / 27 / .222 | 7 / 12 / .280 | 151 / 284 / .348 |
| Previous ranker, Potion base | 8 / 22 / .215 | 5 / 11 / .240 | 119 / 227 / .281 |
| Frozen candidate ranker, Potion base | 16 / 27 / .311 | 3 / 12 / .213 | 118 / 252 / .298 |
| Frozen candidate ranker, Potion code | 10 / 28 / .273 | 2 / 13 / .222 | 191 / 373 / .451 |
| Previous ranker, Potion code | 7 / 24 / .219 | 5 / 16 / .301 | 285 / 397 / .561 |
| Keyword | 7 / 18 / .175 | 1 / 1 / .043 | 10 / 30 / .034 |
| rg | 10 / 22 / .240 | 8 / 14 / .322 | 3 / 18 / .018 |

Each cell gives top-one count, top-five count, and MRR@25. The previous ranker is the nl_ranking=false switch. The candidate combined independent lexical and vector ranks and dense similarity with overlap in names, signatures, summaries, and paths. The grid contained 11,100 configurations, selected by tuning-set MRR subject to preserving top-five and improving top-one. We froze the weights before scoring the holdout. The held-out and RepoQA regressions rule out replacing the current ranker. Further tuning needs a fresh test split.

## Model comparison

The alternative was Minishlab's MIT-licensed potion-code-16M-v2 at e9d2a44ca6a05ac6685f3b23709ea57eb7352d5b. Its weights occupy 32,490,072 bytes in F16, compared with 30,236,760 bytes for the bundled base weights. Both use 256-dimensional vectors. The experiment converted F16 values exactly to F32 to run through the existing Rust loader. The conversion was outside the timers. The loader read the alternate from disk, including the 64,980,062-byte expanded weights, while the base remained bundled. Timing measures this tested loading path.

| Fresh index, median of three per model | Base (s) | Code (s) |
| --- | ---: | ---: |
| aho-corasick | .313 | .484 |
| ripgrep | .886 | .905 |
| Django | 18.589 | 20.038 |
| Ky | 2.132 | 2.185 |
| pflag | .595 | .482 |

Each timing used a fresh index directory. Alternating model order reduced drift. The model exceeded the 20% limit on aho-corasick, and neither code ranker improved held-out top-one over existing NL. Production retains the bundled model and existing ranking defaults.

Model card and files: https://huggingface.co/minishlab/potion-code-16M-v2/tree/e9d2a44ca6a05ac6685f3b23709ea57eb7352d5b

## Rerunning

Use round2-score with --split tune, --split heldout, or --split repoqa, a binary, a scratch directory, and a distinct --label. The RepoQA archive is checked against repoqa.json. The scorer records both ranking-switch settings for NL and waits for index publication. Its --features and --model options require the experimental binary. Raw captures, model timing, the frozen experiment patch, and the tuning script are under ~/scratch/symslice-fleet/search-r2.
