# Search round 3

## Accuracy

Each cell gives top-one count, top-five count, and MRR@25. NL received the natural query, while keyword and rg received the same curated terms on the local fixtures. RepoQA baseline terms are derived from query text using corpus frequencies as in round 2. Symbol matching requires the answer path, name and line span. The line-oriented rg baseline uses the answer path and span.

| Split | Questions | NL | Keyword | rg |
|---|---:|---|---|---|
| Tuning | 67 | 21 / 38 / .421 | 7 / 18 / .175 | 10 / 22 / .240 |
| Old holdout | 33 | 11 / 25 / .502 | 1 / 1 / .043 | 8 / 14 / .322 |
| Fresh holdout | 30 | 14 / 23 / .621 | 7 / 14 / .318 | 8 / 17 / .391 |
| RepoQA | 600 | 285 / 397 / .561 | 10 / 30 / .034 | 3 / 18 / .018 |

Click and gofrs/uuid each contributed 15 source-checked questions. The label file and fixture commits were frozen and committed before tuning at f4e3f96. The label SHA-256 is 6dbe7befa7fa8d752c5c818d92ba43a78f22f7cb86964dc33e339fc7012f065a. The release binary built from 4e1ba69 scored the fresh split once with default ranking and no ablation. Its SHA-256 is f882bd673e0f1802dfe2a58f7fb872389fe42b93f2839883bd8ffef4ba67aa54.

The body lane uses ranked matches from the existing source_text postings with up to 16 non-stopword query terms. The reciprocal-rank parameters k=5 and body weight 1.8 maximize MRR among 12 tuning-only combinations. With the body lane disabled, code-model NL returned 7 / 24 / .219 on tuning and 5 / 16 / .301 on the old holdout. Always-on fusion scored 112 / 260 / .309 on RepoQA, compared with 285 / 397 / .561 with the lane disabled. After observing the regression, we limited literal fusion to queries up to 200 bytes. RepoQA informs that fallback decision and is a regression check. The fresh split is the independent test of the final settings.

A single warm probe with the terms dispatch, callback and resource measured median FTS candidate selection of 0.714 ms on Django and 44.06 ms on Kubernetes. A live rg search returning matching paths took 20.873 ms and 141.927 ms respectively. The operations return different units. The FTS path returns symbol IDs directly and requires no schema migration or live file walk. Tokenizer stemming applies to the body postings.

## Cold index

Release code ingest into empty index directories with five Rayon threads, systemd MemoryMax=2G and MemorySwapMax=0. Django had 3,242 indexed files and 48,919 symbols. Kubernetes had 27,276 indexed files and 642,364 symbols. Use the adjacent pairs below for the timing comparison. The shared machine had parallel fleet work, so both CPU and wall time varied across runs.

| Fixture | Base s | F16 s | Wall change | Base peak KiB | F16 peak KiB |
|---|---:|---:|---:|---:|---:|
| Django | 24.58 | 26.20 | +6.6% | 190,668 | 178,000 |
| Kubernetes | 207.41 | 190.19 | −8.3% | 267,100 | 292,016 |
| Django confirmation | 13.93 | 11.79 | −15.4% | 191,040 | 176,052 |

Cold comparisons use pre-references integration snapshots to isolate the model change. The first unpaired base runs were 18.57 s and 189.75 s. The scalar-only F16 prototype took 22.55 s and 294.35 s. The shipped path on this host uses F16C, with scalar decoding on other targets. First-index overhead on other architectures remains unmeasured. The standalone tokenizer and F32 pooled vectors matched 1,030 reference cases, with exact token IDs and zero measured vector error. Model source and MIT license are recorded in NOTICE.

Run the scorer with bench/search-set/round2-score --round3 --binary <release-binary> --scratch <scratch> --label final --split <tune|heldout|fresh|repoqa>. Raw JSON, timings and test logs are under ~/scratch/symslice-fleet/search-r3/. The worktree passed 1,438 workspace tests and Clippy on v0.3 c414c6c. The shape gate reports four generic sites inherited from the references merge.
