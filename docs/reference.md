# Installation and tool reference

## Install a prebuilt release

Linux and macOS users do not need Rust. The quickest way installs the latest
release in `~/.local/bin`:

```sh
curl -fsSL https://github.com/olegpustovit/symslice-mcp/releases/latest/download/install.sh | sh
```

To pin a version, download that release's installer and run it with the version:

```sh
curl -fL https://github.com/olegpustovit/symslice-mcp/releases/download/v0.3.0/install.sh -o /tmp/symslice-install.sh
sh /tmp/symslice-install.sh v0.3.0
"$HOME/.local/bin/symslice-mcp" --version
```

The installer detects your OS and architecture, downloads the matching archive,
verifies its SHA-256 checksum, and checks the binary version before replacing an
existing installation. It requires `curl`, `tar`, and `sha256sum` or `shasum`.
Set `SYMSLICE_INSTALL_DIR=/absolute/directory` to choose another location.
Add `export PATH="$HOME/.local/bin:$PATH"` to your shell profile for CLI use;
the client examples below use the absolute path and do not depend on `PATH`.

| Platform | Release archive suffix | Compatibility |
|---|---|---|
| Linux x86_64 | `x86_64-unknown-linux-gnu` | Ubuntu 22.04 baseline, glibc 2.35 or newer, standard C/C++ runtime libraries |
| Linux arm64 | `aarch64-unknown-linux-gnu` | Ubuntu 22.04 baseline, glibc 2.35 or newer, standard C/C++ runtime libraries |
| macOS Intel | `x86_64-apple-darwin` | Built and smoke-tested on macOS 15 |
| macOS Apple Silicon | `aarch64-apple-darwin` | Built and smoke-tested on macOS 15 |

macOS binaries are unsigned and not notarized. Earlier macOS versions and
Windows are not supported by these prebuilt releases. Alpine Linux uses musl
and cannot run these glibc builds directly.

### Manual download and updates

All archives, per-file checksums and `SHA256SUMS` are on the
[v0.3.0 release page](https://github.com/olegpustovit/symslice-mcp/releases/tag/v0.3.0).
For example, on Linux x86_64:

```sh
archive=symslice-mcp-v0.3.0-x86_64-unknown-linux-gnu.tar.gz
base=https://github.com/olegpustovit/symslice-mcp/releases/download/v0.3.0
curl -fLO "$base/$archive"
curl -fLO "$base/$archive.sha256"
sha256sum -c "$archive.sha256"   # macOS: shasum -a 256 -c "$archive.sha256"
tar -xzf "$archive" symslice-mcp
mkdir -p "$HOME/.local/bin"
install -m 755 symslice-mcp "$HOME/.local/bin/symslice-mcp"
```

There is no automatic update. To update, download the installer from the desired
release and run it with that same version. Running the commands above again
reinstalls v0.3.0. Restart your MCP client after an update. Archives include the
license, third-party notices and `BUILD-INFO.txt` with the exact source commit.

## Add Symslice to your coding agent

Open your coding agent from a checkout or one of its subfolders. The installer
registers Symslice with Claude Code and Codex. The server uses the client's MCP
root or finds the git root above its start folder, then builds the index in the
background. While indexing, search, file outlines and reads can answer from
current files. For an explicit workspace, start the server with `serve --workspace PATH`.

The SQLite index lives outside the repository. The server makes no network or
model API calls. By default, index files live under `~/.local/share/symslice-mcp`
on Linux and `~/Library/Application Support/symslice-mcp` on macOS.
`SYMSLICE_INDEX_DIR` overrides that location.

### Claude Code

To register manually, run:

```sh
claude mcp add --transport stdio --scope user symslice -- "$HOME/.local/bin/symslice-mcp"
```

Restart Claude Code and check `/mcp`. Optional routing hooks are in
[`plugins/symslice-hooks`](../plugins/symslice-hooks/README.md).

### Codex

To register manually, run:

```sh
codex mcp add symslice -- "$HOME/.local/bin/symslice-mcp"
codex mcp list
```

Restart Codex after adding it.


### Cursor

Create `.cursor/mcp.json` in the target repository. Replace the executable path
with the absolute path printed by the installer:

```json
{
  "mcpServers": {
    "symslice": {
      "command": "/absolute/path/to/.local/bin/symslice-mcp",
      "args": ["serve", "--workspace", "${workspaceFolder}"]
    }
  }
}
```

Restart Cursor, then check the server under MCP settings. See
[Cursor's MCP documentation](https://cursor.com/docs/mcp).
`serve --workspace PATH` makes the workspace explicit for any MCP client.

## Build from source

Requirements: the pinned Rust toolchain from `rust-toolchain.toml`, a C and C++ compiler
(`cc`/`c++`, for tree-sitter grammars), and `git` on `PATH`.
SQLite is bundled. From a checkout of this repository:

```sh
cargo install --locked --path .   # installs ~/.cargo/bin/symslice-mcp
# or
cargo build --locked --release --bin symslice-mcp
```

The release profile uses thin LTO with 16 codegen units. No profile overrides are
applied to the prebuilt releases. Native release builds run in GitHub Actions;
each binary must pass version, fresh-index, MCP handshake, six-tool discovery,
outline/read content and installer checks before publication.

## Paper and reproduction package

The [SANER 2027 Tool Demo paper and artifact release](https://github.com/olegpustovit/symslice-mcp/releases/tag/saner-2027-artifact-v2)
contains the paper PDF, LaTeX manuscript source (`symslice-source.zip`),
reproduction archive and checksums. The reported study uses revision
`5d0f620adda96e2d39b2259e188a48e318ad4208`. GitHub’s automatic **Source code**
downloads on that release, and the tag `evaluated-5d0f620`, contain that revision
with only the project's names changed to their current form. Later fixes, v0.1.1
and v0.3.0 have not been reevaluated in that study. This is a submission
candidate, with no claim of submission or acceptance. Use that release’s source
download to reproduce the paper and v0.3.0 for the current installable tool.

## Tools

The authoritative schema is
[`crates/symslice-engine/src/tools.json`](../crates/symslice-engine/src/tools.json).
Every tool returns `{ok, data, _meta?, warnings?}`. `_meta.confidence` appears when it is not
`safe`; `warnings` is a list of codes and is omitted when empty. Timings and savings
estimates, and warning messages, appear only with `diagnostics: true` (or `_meta_verbose: true`). On failure the shape is
`{ok: false, error: {category, code, message, detail}}`.

Answers are compact and keep a fixed key order:

- `outline view=file`: `{path, language, symbols: [[line, end_line, ref, signature], …]}`, where
  `path::ref` is the symbol id (for example `main#function` in `src/main.rs` reads as
  `src/main.rs::main#function`). Several paths give `{files: [...]}`.
- `read`: `{items: [{id | path, lines: [start, end], text}], errors?}`.
- `references kind=symbol`: `{identifier, files: {path: [[line, column, kind, enclosing ref?], …]}}`. Definition rows have `kind="def"` and `column=null`. Other rows can be `use`, `call`, or `import`.
  `kind=imports|importers` and `impact` file lists are grouped by directory: `{"src": ["a.rs", "b.rs"]}`.

**Session memory.** Over stdio the server remembers, per connection, the content hash of every
outline and read item it sent. Repeating a request for unchanged content returns
`{id | path, lines?, unchanged_since: N}` plus a `note`, where `N` is the `call` number of the
answer that carried the text; changed items come back in full. `fresh: true` forces full text.
`SYMSLICE_SESSION_MEMORY=off` disables it (for comparisons); direct engine callers never get stubs.

Symbol refs are strings in the form `path::QualifiedName#kind`. Kinds come
from the index, so a Rust enum is `#type` (for example
`crates/symslice-core/src/core/symbols.rs::FactQuality#type`) and a method is
`path::Type.method#function`. To find exact ids, call `outline view=file` or
`search`.

| Tool | Required | Optional | What it returns |
|---|---|---|---|
| `search` | `query` | `mode` = `keyword` (default) \| `regex` \| `nl`; `scope` (glob); `limit` (25); `per_file_limit` (regex); `max_tokens`; `fuzzy` | Ranked symbols, doc sections, or text hits |
| `outline` | — (`view` = `file` \| `repo`, inferred from `path`) | `path` or `paths[]` (file view); `max_tokens` (repo view); `fresh` | Symbol list for a file, or a workspace summary (entrypoints, languages, modules by centrality) |
| `read` | `refs[]` | `context_lines` (0); `max_tokens`; `with_neighbors`; `fresh` | Content for `path:N-M`, `path:N`, `path::Name#kind`, `path::Name` or `path:Name` (kind optional; overloads resolve to the implementation), `id:<stable_id>`, `section:path::heading` |
| `references` | `ref` or `path` (`kind` = `symbol` (default with `ref`) \| `imports` \| `importers`) | `ref` (symbol); `path` (imports/importers); `limit` (50); `scope`; `include_weak` | Reference sites with enclosing symbol, or import edges for a file |
| `impact` | `ref` (`analysis` = `blast_radius` (default) \| `rename_safety`) | `new_name` (rename); `limit` (50) | Files that use a symbol; rename coverage and name collisions |
| `health` | `analysis` = `quality_signal` \| `hotspots` \| `dead_code` \| `repo_health` \| `test_gaps` | `scope`; `top_n`; `min_confidence`; `include_tests`; `max_tokens` | Agent-readiness dimensions, churn × complexity hotspots, dead-code and heuristic test-gap candidates |

Workspace paths may be relative or absolute within the workspace. Scopes are
case-insensitive and anchored at the workspace root. Use `src/a.py` for one
file, `src` for a directory, and `**/*.md` to match Markdown at any depth.
A scope without matching indexed paths or live files returns `SCOPE_NOT_INDEXED`. Invalid globs return `INVALID_ARGUMENT`.

Read items over 6,000 bytes return a preview with available signatures and
docstrings, an outline, `truncated: true`, and a `follow_up` call. Set
`full: true` for the whole item or supply `max_tokens` for a byte-limited
read. A preview with `goal` reports `GOAL_NOT_APPLIED`. Partial batches report missing refs in `data.missing`. A batch can include up to 64 refs.

A live scan that reaches its deadline reports `LIVE_SCAN_TRUNCATED`,
partial confidence, and scanned and total file counts. While an index is
unavailable, live answers carry `index: "unavailable"` and `live: true`.
Search `limit` is capped at 50. Impact file results and health `top_n` are capped at 200. Requests above those caps receive `LIMIT_CAPPED`. Heavy requests that expire in the
worker queue return `BUSY` with a retry hint.

`health` can return `status: "computing"` while a background result is being
prepared or another health analysis is running. Pass `fresh: true` to
refresh a completed analysis and omit `fresh` when polling for the result.

MCP stdio frames have an 8 MiB limit. An oversized frame returns a parse
error with a complete top-level id recovered from the prefix, or `null`
when the prefix contains no readable id. The 64 KiB stdio reply limit includes
JSON escaping and framing. An oversized result returns its first page, a
`LIMIT_CAPPED` warning, and a `data.follow_up` call when more pages are
available. Send its `args` to the indicated tool in the same MCP session.
A cursor can expire after a source edit, subsequent large replies, or a server restart. If a file changed, retry the original call.

Keyword search checks exact declarations first, including `Type::method` and `Type.method`. A unique declaration includes its body when it fits. When there is no exact declaration, keyword search also scans current files for the literal text. `TEXT_MATCHES` identifies this fallback. A scan that could not finish reports partial coverage. Markdown scopes can scan live text without a separate documentation index. Use `fuzzy=true` for approximate names. Natural-language search ranks code candidates and promotes indexed locations named in a stack trace.

Natural-language search combines semantic results with source-body matches for queries up to 200 bytes. Pass `literal_text=false` to use the previous ranker with the current model, or `nl_ranking=true` to enable identifier-aware reranking.

Search lists each path in `data.files` and preserves result rank in `data.rows`. Each row contains the file index, line, kind, name, signature and ID, then an optional body and flags. Pass `compact=false` for object rows in `data.items`, `diagnostics=true` for timing and savings estimates, or `with_neighbors=true` for related signatures. Send the cursor with the original arguments to continue through the candidate list. Restart the query if the index changes and the tool returns `STALE_SEARCH_CURSOR`.

Regex search returns matching lines. `per_file_limit` caps each file and `limit` caps the total. Omitted lines produce `TRUNCATED`.

## Trust contract

`_meta.confidence` is one of:

| Value | Meaning | Examples |
|---|---|---|
| `safe` | Derived from index lookups or structurally resolved references | `read` of a symbol id; `references kind=imports` |
| `partial` | Incomplete or suggestive; candidates can be false positives and bindings may be unresolved. The response says why | name-based symbol references and blast radius; whole-file `read`; `search` with `NO_EXACT_MATCH` / `AMBIGUOUS_IDENTIFIER` / `OVERBROAD_QUERY`; `rename_safety` without binding resolution |
| `heuristic` | Best-effort string/regex/dispatch analysis | `health analysis=dead_code` |
| `unreliable` | No structural evidence. Primary results are empty and text mentions are only in a separate weak list | `impact blast_radius` when only text mentions exist (`weak_files`) |

Hard rules enforced in code and tests:

- `impact` with a structured ref (`path::Name#kind` or `id:...`) that does not
  resolve to an indexed symbol returns `ok: false` with `error.code =
  "NOT_FOUND"`. It never falls back to a bare-name search. A bare identifier
  (`"FactQuality"`) is still treated as a name search.
- `rename_safety` returns `safe: null`, `status: "undecided"`,
  `complete: false` and partial confidence. `identifier_match_pct` describes
  syntax versus text candidates; it does not establish reference completeness
  or rename safety.
- `blast_radius` returns symbol-scoped files, never file-importer counts.

Example from this repository:

```text
impact {"analysis":"blast_radius","ref":"crates/symslice-core/src/core/symbols.rs::FactQuality#type"}
→ historical v0.1.0 output: confidence=safe, symbol_scoped_file_count=10,
  weak_files_text_mentions=[crates/symslice-core/src/lib.rs, crates/symslice-language-support/src/traits.rs]

impact {"analysis":"blast_radius","ref":"no/such/file.rs::FactQuality#enum"}
→ ok=false, error.code=NOT_FOUND ("file is not in the index")

references {"kind":"importers","path":"crates/symslice-core/src/lib.rs"}
→ ok, confidence=partial, importer_count=76
```

## Self-check

`self-check` indexes a workspace and probes the trust invariants against it.
It exits non-zero if any probe fails.

```sh
symslice-mcp self-check --workspace .
```

Output on this repository for v0.1.0 (release build; `tool_latency` was 807.5 ms with a debug build):

```text
  ok    module_tree_reachability     dead_code_pct=0.00 count=0 (cap 2.00)
  ok    analysis_health              unresolved_use=0 roots=12
  ok    reference_provenance         split fields present; 0 line:0 or text_match rows across 50 results
  ok    strict_ref_not_found         unresolved structured ref → NOT_FOUND (as required)
  ok    tool_latency                 worst_timing_ms=301.6 (cap 2500)
  ok    agent_readiness              agent_readiness=0.684 (floor 0.65)
```

That historical `analysis_health` line used a mislabeled heuristic-edge counter;
it did not measure unresolved Rust uses. The current `import_evidence_integrity`
probe instead checks nonzero roots and zero heuristic edges in the strict graph.
It reports stored `heuristic_import_edges` and explicitly marks
`unresolved_import_coverage` as `not_measured`; a pass establishes evidence
separation, not import-resolution completeness.

The probes are tuned for this repository: the dead-code cap, the readiness
floor, and the `CodeService` reference probe all assume this codebase. On
other repositories, use `check` for operator health and treat `self-check`
results as indicative only.

## Other commands

| Command | Purpose |
|---|---|
| `symslice-mcp serve [--workspace PATH]` | MCP over stdio (default when no subcommand is given) |
| `symslice-mcp ingest PATH [--domains code\|docs\|auto] [--full]` | Index a path and print the envelope |
| `symslice-mcp search SOURCE_ID QUERY [--limit N] [--domain code\|docs\|hybrid]` | Diagnostic search against an indexed source (`source_id` is printed by `ingest`) |
| `symslice-mcp check [--workspace PATH] [--savings]` | Storage, schema, query packs, `.symslice.toml`; `--savings` prints the token-savings ledger |
| `symslice-mcp init [--workspace] [--claude-code] [--force]` | Write a commented `.symslice.toml`, or a `.mcp.json` entry |
| `symslice-mcp hook-pretooluse` / `hook-posttooluse` / `hook-precompact` | Claude Code hook entry points |

Environment: `SYMSLICE_INDEX_DIR` (index location), `SYMSLICE_LOG_FORMAT`
(`pretty` or `json`; logs go to stderr), `SYMSLICE_PATH_MAP` (path-prefix
remapping for Docker or remote dev), and `RUST_LOG` (standard `EnvFilter`).

Set `SYMSLICE_CODE_VECTORS=0` on ingest and server processes for a smaller new
code index. Keyword and regex lookup, outlines, references, and source reads
still use the same index data. Natural-language code search uses lexical
ranking in this mode. Existing vectors remain on disk. Unset the variable and
run ingest to populate vectors later.

## Limitations

These were observed on this repository while preparing v0.1.0:

- **Cold first call.** If the repository isn't indexed, the first tool call
  starts indexing. In one run, `outline view=repo` hit its 5 s timeout and
  returned `TIMEOUT`, and the next `search` returned no items. Run
  `symslice-mcp ingest .` first. Timeout budgets: `read` 3 s, `search` /
  `outline` / `references` 5 s, `impact` / `health` 15 s.
- **Name-based references, not resolved bindings.** Primary reference and
  blast-radius results use definitions and grammar identifier tokens. Comments
  and string contents are weak mentions; interpolated expressions remain code.
  Aliases, shadowing and dynamic dispatch are not resolved. Unsupported or
  malformed source produces weak text evidence. These results remain partial.
- **Import extraction is uneven.** On this repository, `ingest` reported
  `languages_without_import_extractor` for al, blade, c, cpp, csharp, elixir,
  java, json, markdown, perl, php, razor, ruby, toml, and xml. Outgoing imports
  for languages without an extractor return an explicit unsupported error.
  Incoming edges from supported importers can still target those files.
- **OCaml scope.** `.ml` and `.mli` use the maintained tree-sitter OCaml
  implementation/interface grammars for structural functions, modules, types
  and function signatures. Imports, binding resolution and arbitrary PPX
  extensions are not implemented. `.rays` remains a separate unsupported DSL.
- **Test-gap evidence.** Candidates lack a recognized test-file dependency
  in the index. The count is a static proxy, not executed coverage or proof
  that tests are absent; same-package calls and indirect test protection can
  be missed.
- **Index coverage.** Repository outlines and health describe indexed files,
  with `INDEX_SCOPE_ONLY`, partial or weaker confidence and a built-in language
  registry list. Unsupported, ignored and unindexed files can be absent; no omitted-file
  count is inferred. Import graph requests reject unindexed targets. Failed read
  references appear in `data.errors[]` with `PARTIAL_BATCH`.
- **Import evidence.** `imports` and `importers` contain structural import
  resolution. `candidate_imports` retains unique basename guesses;
  `candidate_usage_importers` retains heuristic resolution and name-usage
  candidates, including text mentions. Each query shares its requested cap
  between structural and candidate lists, exposes totals and reports truncation.
  Duplicate basename guesses remain unresolved. These bounded local graphs have
  partial confidence and `complete: false`; an empty list does not prove that
  no dependency exists. Strict analyses exclude heuristic resolution.
  `has_imports` describes the structural list only; check `candidate_imports`
  and `complete` before interpreting an empty structural list.
- **Stale index.** Reopened preindexed workspaces activate background watching.
  Overlapping in-flight reindexes immediately emit `STALE_DATA_WARNING` and partial
  confidence. Symbol reads verify disk contents and reject drifted offsets with
  `STALE_ID` until reindex completes; retry the read. This check reads the source
  file and adds I/O compared with an unchecked cached body.

- **Platforms.** The older validation described above ran on Linux arm64.
  Native release smoke checks cover the four platforms in the installation
  table; those smoke checks do not replace the paper study or establish
  complete behavior on every platform.

## Repository layout

See [`ARCHITECTURE.md`](../ARCHITECTURE.md) for crate boundaries and data flow,
[`CONTRIBUTING.md`](../CONTRIBUTING.md) for the dev loop, and
[`AGENTS.md`](../AGENTS.md) for the conventions coding agents follow in this repo.

## License

Apache-2.0. See [`LICENSE`](../LICENSE) and [`NOTICE`](../NOTICE).

## MCP code profile

Start the server with `symslice-mcp serve --code` to expose `code.run` and `describe`.
Use `describe {}` for a function index or pass a comma-separated query such as
`{"query":"search,callers,read"}` for TypeScript declarations.

`code.run` takes a `code` string containing a synchronous JavaScript function body.
The six direct tools are available as synchronous functions on `symslice`.
`search`, `read`, and `refs` return arrays. `symslice.call(name, args)` returns
the direct tool payload. Graph helpers
`callers`, `callees`, `importers`, `imports` and `symbols` return compact results
with `items`, `warnings`, `confidence` and `truncated`. Call helpers use indexed
reference records. `callers` marks ambiguous call sites and accepts the same
`limit` as `references` to retrieve more sites. Both call helpers require a
resolvable symbol ref. `callees` also counts unresolved outgoing sites among
the sites examined.

```js
const sites = symslice.callers("src/lib.rs::parse#function");
const refs = [...new Set(sites.items.filter(s => !s.file.startsWith("tests/")).map(s => s.ref))];
return {refs: refs.slice(0, 10), warnings: sites.warnings, truncated: sites.truncated || refs.length > 10};
```

- `grep(pattern, opts)` returns matched lines and enclosing symbols from live files. It accepts rg-style `i`, `w`, `F`, `glob`, `type`, `context` and per-file `max`. With context, `matched` distinguishes matches from surrounding lines.
- `show(targets)` accepts one target or an array of file paths, `path:N-M`, `path:N`, `path:Name`, and bare names. Each block contains `path`, `line`, `lines`, `body` and a continuation target in `more` when capped.
- `files(glob)` lists workspace-relative paths with the same ignore rules as grep. Both helpers that accept globs support a string or an array of patterns.

A top-level return sets `result`. Returned promises are resolved by draining up
to 1,024 microtasks. Unfinished asynchronous work returns `CODE_ASYNC`. The
success reply carries only the returned value. Strings are plain text, and arrays
of strings are joined with newlines. The typed value is in `structuredContent.result`.
An uncaught error sets MCP `isError` and carries its code, message, fix and line,
along with logs, call timing and any retained partial results. Oversized
output sets `truncated` and includes a hint. Each run gets a fresh QuickJS
runtime, a fixed Date with UTC as the local timezone, and seeded Math.random.

Two scripts can run concurrently. Further scripts receive `BUSY` immediately.
Direct MCP calls use separate workers. The 10 s request deadline starts when
a script begins execution. Error replies report `queue_wait_ms` separately.
Other limits are 64 KiB of source, 2 s of JavaScript CPU time excluding tool
calls, a 32 MiB heap, a 1 MiB stack, 200 host calls and a 32 KiB reply budget.
