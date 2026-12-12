# Changelog

## Unreleased

### Added

- `symslice grep` takes ripgrep's flags and prints rg's `path:line:text` lines and exit codes, with a
  `## path > Foo.bar Lstart-end` line when matches enter a symbol whose def line is not among them.
- A transparent `rg`/`grep` shim: the binary invoked as `rg` or `grep` runs the real tool and adds symbol
  header lines only to output read directly by the calling agent; everything else is the real tool unchanged.
  It also annotates Claude Code's Bash capture files (`.../claude-*/.../tasks/*.output`), and any regular file
  or terminal when `SYMSLICE_SHIM_HEADERS=1`, the setting for agent harnesses.
- `symslice show` prints numbered lines for ranges, line numbers, `path:Name` and bare names, several per call.

### Changed

- `symslice refs` and `impact` print `path:line: enclosing: text`; name-only matches collapse into a count (`--all` lists them).
- CLI errors, warnings and freshness notes go to stderr; stdout carries only results.
- The agent snippets no longer ask for Symslice first; an MCP variant is in `docs/agent-snippet-mcp.md`.

## v0.3.2

### Added

- Code-mode symslice helpers accept a main string argument plus an optional options object,
  matching positional calls such as symslice.search("foo") and symslice.read("src/a.py:Foo").

### Fixed

- Code-mode graph helpers report caller ambiguity, validate refs, and honour script memory and output limits.
- The query CLI refreshes workspace indexes before answering, matching MCP freshness checks.

## v0.3.1

### Added

- Start the MCP server with `serve --code` to batch code graph queries in one bounded JavaScript
  script. Use `describe` for a function index or declarations for specific functions.
- The installer adds the `symslice` shell command for search, outline, read, references, impact and health.
  It uses the same workspace index and supports plain text or the MCP envelope with `--json`.
- The CLI and MCP read tool accept `path:Name` alongside `path::Name` and line ranges.
- Per-file ingest diagnostics use debug logging.
- Shell queries check workspace changes before answering and flag an index refresh that could not finish.

## v0.3.0

### Changed

- The MCP server uses blocking stdio (rmcp, tokio, jsonschema and clap removed), negotiates the protocol
  version and sends short usage instructions. Heavy scans and analyses stop cooperatively on cancellation
  or a deadline. Separate worker pools keep cheap calls responsive, and heavy calls that expire in the queue
  return `BUSY` with a retry hint.
- With no `--workspace`, the server takes the workspace from the client's MCP root or detects it from the
  start folder. Git worktrees get separate indexes. The index builds in the background at connect. Search,
  outlines, reads, references and impact can use current files while it builds. Live scans cut short by their
  time budget report `LIVE_SCAN_TRUNCATED`, partial confidence and file counts.
- `install.sh` registers the binary with Claude Code and Codex by absolute path (`SYMSLICE_NO_REGISTER=1` skips it).
- Tool argument checks are hand-written against `tools.json`; legacy internal tools no longer expand shorthand
  ref strings into objects. All CLI subcommands and flags are kept.

- Keyword search checks exact declarations first and falls back to literal text when there is no exact hit.
  Name and literal matches use Unicode simple case folding. Natural-language search uses bundled Potion code
  embeddings and can blend source-text matches for short questions.
- Tool paths are normalized within the workspace. Scope globs are anchored at the workspace root, and scopes
  that match no files return an explicit warning. Markdown scopes can search current files.
- Tool replies group paths and use compact rows. Repeat reads and file outlines can point to an earlier reply on the same connection. Pass `fresh=true` for a complete reply or `diagnostics=true` for detailed metadata.
- By default, reads over 6 KB return a truncated preview with available signatures and docstrings, an outline
  and a follow-up call. Reads honor explicit `max_tokens`, and partial batches identify missing refs.
- Large replies are paged under the stdio byte cap. `LIMIT_CAPPED` marks capped replies and argument limits.
  Reply cursors check source content hashes and return `STALE_REPLY_CURSOR` after a source edit.
- Health analyses run in the background with bounded memory. Concurrent work and result sizes are limited
  to bound memory use during heavy requests.
- Symbol references and impact use indexed syntax and import evidence. Ambiguous and lexical matches remain distinguishable from resolved references.
- Initial builds stage their writes before publication. Watcher edits reconcile through the same writer, and processes sharing an index coordinate creation and updates.
- The index schema changed. Symslice refreshes existing indexes from the workspace automatically.

### Fixed

- Reads and outlines check indexed source against current files.
- MCP only dispatches the six advertised tools and keeps the connection open after malformed UTF-8 input.
- Cancelled or timed-out replies cannot seed unchanged-content stubs.
- Invalid regex, scope globs and read ranges return actionable errors. Search, references and impact warn
  when skipped files could affect the result. The watcher removes stale symbols when a tracked file becomes
  invalid UTF-8.
- Python member calls through import aliases preserve their original type and module. C declarations are excluded from uses.
- Stdio rejects oversized request lines and briefly drains pending replies when stdin closes. Automatic workspace
  selection rejects broad roots such as the home directory, including roots supplied by clients, and requires
  a project marker for a non-Git start directory.
- An unusable index directory is reported by path, and fallback answers are labeled as live. Index builds retry
  with backoff after a disk-full failure so indexing can recover once space is available.

## v0.2.0 — 2026-10-23

### Changed

- Renamed the project to Symslice. The package and binary are now `symslice-mcp`,
  environment variables use the `SYMSLICE_*` prefix, and configuration and index
  paths (`.symslice.toml`, `.symslice/`, the platform data directory `symslice-mcp`)
  and the MCP server name changed accordingly. Existing indexes must be rebuilt
  and MCP client configurations updated to the new binary and server name.

## v0.1.1 — 2026-10-22

- Capture whole JSON keys once and decode names/IDs, including escaped and empty keys, while preserving pair spans and custom scope prefixes.
- Remove deleted files and symbols when an extractor-version refresh disables fingerprint reuse.

- Propagate import resolution quality separately from extraction quality. Keep unique basename guesses in heuristic candidate lists, reject ambiguous guesses and exclude them from strict graphs; invalidate prior cached resolution on refresh.

- Add structural OCaml implementation/interface symbols; binding and import resolution remain unsupported.
- Include Dart function bodies in symbol ranges, and disclose index scope and static test-gap limits without upgrading weaker confidence.
- Stop and join background file watchers when their service is dropped.

- Upgrade rmcp to 3.6 and use its maintained nonblocking Linux pipe transport; retain upstream stdio fallback on other inputs/platforms.

- Regex search honors per-file limits, preserves matching lines and discloses truncation.
- Importers cap results and distinguish resolved import edges from heuristic usage candidates.
- Symbol references and blast radius exclude comment/string-only mentions from primary evidence; grammar identifier syntax remains explicitly name-based and partial.

## v0.1.0 — 2026-10-20

First tagged release.

### Added

- MCP stdio server with six tools: `search`, `outline`, `read`, `references`,
  `impact`, `health` (schema in `crates/symslice-engine/src/tools.json`).
- Per-response trust label `_meta.confidence` (`safe`, `partial`,
  `heuristic`, `unreliable`).
- `self-check` command that probes the trust invariants against a workspace.
- `serve --workspace PATH` for MCP clients that don't start servers from the
  project root (for example Cursor).
- Apache-2.0 `LICENSE` and `NOTICE`. CI on Linux and macOS.

### Fixed

- `impact` (`blast_radius`, `rename_safety`) with a structured ref
  (`path::Name#kind` or `id:...`) that doesn't resolve to an indexed symbol
  now returns `NOT_FOUND`. It used to fall back to a bare-name search and
  could report `confidence: safe` for a symbol that doesn't exist.
  Covered by `reliability_probe::probe_impact_unresolved_structured_ref_is_not_found`.
- The build no longer forces `/usr/bin/clang` and `lld`. The repo-level
  `.cargo/config.toml` broke Linux builds and stock macOS installs.
- Claude Code hook suggestions and the dev plugin's rules pointed at retired
  tool names (`search_catalog`, `inspect_structure`, `read_content`,
  `evaluate_quality`). They now use the six public tools.
- `tools.json` examples used `#enum` refs, but the index stores Rust enums
  as `#type`.
- The reliability-probe tests changed the process working directory without
  a lock, so `cargo test` (threads in one process) failed them randomly.
- New clippy lints (`useless_borrows_in_formatting`, plus one in the
  catalog search).

### Removed

- Planning and worklog files (`CUTPLAN.md`, `FIXUP_PLAN.md`, `PLAN.md`,
  `ROADMAP.md`), one-off scripts, scratch examples, a committed `__pycache__`,
  generated stress-test reports, a machine-specific `pack.lock`, and a
  `.cursor/agents` symlink into `/tmp`.
