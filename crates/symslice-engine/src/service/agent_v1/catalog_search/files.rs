//! File-level text search used by `search_catalog`.
//!
//! Walks the repo once per call and returns both the capped item list and the
//! exact pre-cap counts. Uses `ignore::WalkBuilder` so it respects
//! `.gitignore` + SKIP_DIRS exactly like the ingest walker — the regex path
//! must never descend into vendored code, build output, or the symslice
//! index dir. Skips binary files (large or null-byte-containing) before
//! reading them into memory so a 30 MB `model.safetensors` doesn't cost us
//! 100 ms on every regex query.

use std::path::Path;

use ignore::WalkBuilder;
use regex::Regex;
use serde_json::{Value, json};

use crate::service::CodeService;
use crate::service::helpers::{ToolError, ToolErrorCategory};
use symslice_storage::scope::ScopeMatcher;
use symslice_storage::source_file::{read_source_limited, relative_path};

/// Wall-clock budget for one text scan; requests time out at 3-5 s.
const TEXT_SCAN_BUDGET: std::time::Duration = std::time::Duration::from_millis(2_000);

#[cfg(test)]
thread_local! {
    pub(in crate::service) static TEXT_SCAN_TEST_BUDGET: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(TEXT_SCAN_BUDGET) };
}

/// Hard cap on individual file size for text search. Anything above this is
/// treated as binary regardless of contents: loading a multi-MB blob into a
/// `String` just to scan one regex over it is a dispatch-budget black hole.
/// 2 MB comfortably covers every source/doc file we index and still excludes
/// vendored snapshots, model weights, and generated artifacts.
const MAX_TEXT_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Leading bytes we inspect for a NUL byte before trusting a file as text.
/// Chosen to cover the header of typical binary formats (PNG, safetensors,
/// wasm, etc.) without reading far into a large file on the unhappy path.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

fn path_is_excluded(path: &str, exclude: &[String]) -> bool {
    exclude
        .iter()
        .any(|pattern| path.starts_with(pattern) || path.contains(pattern))
}

fn build_walker(root: &Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !symslice_storage::db::SKIP_DIRS
                    .iter()
                    .any(|skip| *skip == name);
            }
            true
        })
        .build()
}

/// Pre-cap result aggregated across one full walk.
pub(in crate::service) struct FileTextSearchResult {
    pub items: Vec<Value>,
    pub total_matches: usize,
    pub files_with_matches: usize,
    /// Matched paths with no returned line, sampled from the same scan.
    pub omitted_paths: Vec<String>,
    /// True when we observed more file-level hits than the caller's cap.
    /// Used to annotate `truncated_by=limit` without a second pass.
    pub more_file_hits: bool,
    /// Tier 1.3: total bytes of file content actually read for matching
    /// (sum of `content.len()` across files that survived all filters).
    pub bytes_scanned: u64,
    /// Tier 1.3: number of files whose content was actually scanned (after
    /// scope/exclude/binary-sniff/size filters).
    pub files_scanned: usize,
    pub skipped_code: bool,
    pub budget_exhausted: bool,
    pub files_total: Option<usize>,
    pub unread_files: usize,
}

fn push_hit(
    rel: &str,
    source_id: &str,
    lines: &[&str],
    idx: usize,
    found: regex::Match<'_>,
    ctx: usize,
) -> Value {
    const SNIPPET_BYTES: usize = 320;
    let line_num = idx + 1;
    let line = lines[idx];
    let from = line.floor_char_boundary(found.start().saturating_sub(32));
    let (snippet, clipped) = if line.len() > SNIPPET_BYTES {
        let to = line.floor_char_boundary((from + SNIPPET_BYTES).min(line.len()));
        (line[from..to].trim(), true)
    } else {
        (line.trim(), false)
    };
    let mut row = json!({
        "ref": {
            "id": rel,
            "stable_id": rel,
            "source_id": source_id,
            "domain": "code",
            "kind": "file",
            "path": rel,
            "start_line": line_num,
            "title": format!("line {}", line_num),
            "summary": snippet.chars().take(200).collect::<String>(),
        },
        "snippet": snippet,
        "score": 1.0,
        "line": line_num,
    });
    if clipped {
        row["snippet_truncated"] = json!(true);
    }
    if ctx > 0 {
        let start = idx.saturating_sub(ctx);
        let end = (idx + ctx + 1).min(lines.len());
        let mut clip = |s: &&str| {
            if s.len() > SNIPPET_BYTES {
                row["snippet_truncated"] = json!(true);
            }
            s[..s.floor_char_boundary(s.len().min(SNIPPET_BYTES))].to_owned()
        };
        let before: Vec<_> = lines[start..idx].iter().map(&mut clip).collect();
        let after: Vec<_> = lines[idx + 1..end].iter().map(clip).collect();
        row["text"] = json!(snippet);
        row["before"] = json!(before);
        row["after"] = json!(after);
    }
    row
}

impl CodeService {
    /// Single-walk file text search. Produces the capped item list and the
    /// pre-cap match totals the caller needs for
    /// `total_matches` / `total_files_with_matches` without a second pass
    /// over the filesystem.
    ///
    /// Tier 2.1: `per_file_limit` is an optional ripgrep-style per-file cap
    /// applied *before* `max` (the global item cap). When `None`, the global
    /// cap behaves as a flat top-N over all matches.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::service) fn search_code_files_text(
        &self,
        root: &Path,
        source_id: &str,
        query: &str,
        scope: Option<String>,
        exclude: &[String],
        max_results: usize,
        query_mode: &str,
        context_lines: usize,
        per_file_limit: Option<usize>,
        prioritize: bool,
        enclosing_symbols: bool,
    ) -> anyhow::Result<FileTextSearchResult> {
        let max = max_results.clamp(1, 50);
        let ctx = context_lines.min(50);
        let per_file = per_file_limit.unwrap_or(usize::MAX);

        crate::rpc::require_heavy_worker()?;
        let pattern = if query_mode == "regex" {
            std::borrow::Cow::Borrowed(query)
        } else {
            std::borrow::Cow::Owned(format!("(?i:{})", regex::escape(query)))
        };
        let regex = Regex::new(&pattern).map_err(|error| {
            ToolError::new(
                ToolErrorCategory::InvalidArgument,
                "INVALID_ARGUMENT",
                format!("Search pattern failed to compile: {error}"),
                json!({"argument":"query"}),
            )
        })?;
        let mut items: Vec<Value> = Vec::new();
        let mut total_matches = 0usize;
        let mut files_with_matches = 0usize;
        let mut omitted_paths = Vec::new();
        let mut more_file_hits = false;
        let mut bytes_scanned: u64 = 0;
        let mut files_scanned: usize = 0;
        let mut skipped_code = false;
        let mut unread_files = 0;
        let mut budget_exhausted = false;
        let scope = ScopeMatcher::new(scope.as_deref());

        // Deterministic path order — matches prior retrieval-test ordering
        // (e.g. `include/` before `src/`). `ignore::Walk` itself is not
        // guaranteed to be sorted, so we collect-then-sort rather than stream.
        let mut files = Vec::new();
        let terms = if prioritize {
            super::ranking::query_terms(query, true)
        } else {
            Vec::new()
        };
        let now = std::time::SystemTime::now();
        for entry in build_walker(root).flatten() {
            crate::rpc::check_cancelled()?;
            if crate::rpc::scan_deadline_near() {
                budget_exhausted = true;
                break;
            }
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            let rel = match relative_path(root, path) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if !scope.matches(&rel) {
                continue;
            }
            if path_is_excluded(&rel, exclude) {
                continue;
            }
            let priority = prioritize.then(|| {
                let basename = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let matched = terms
                    .iter()
                    .filter(|term| term.len() >= 3 && basename.contains(term.as_str()))
                    .count();
                let recent = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .is_some_and(|age| age < std::time::Duration::from_secs(86_400));
                (std::cmp::Reverse(matched), std::cmp::Reverse(recent))
            });
            files.push((priority, rel));
        }
        files.sort_unstable();
        let files_total = (!budget_exhausted).then_some(files.len());

        // A huge tree answers with what a soft budget found (marked truncated) instead of
        // running into the request deadline with nothing.
        let started = std::time::Instant::now();
        let registry = std::cell::OnceCell::new();
        #[cfg(test)]
        let budget = TEXT_SCAN_TEST_BUDGET.get();
        #[cfg(not(test))]
        let budget = TEXT_SCAN_BUDGET;
        for (_, rel) in files {
            crate::rpc::check_cancelled()?;
            if started.elapsed() >= budget || crate::rpc::scan_deadline_near() {
                budget_exhausted = true;
                break;
            }
            let source = read_source_limited(root, &rel, MAX_TEXT_FILE_BYTES).ok();
            let Some((content, _)) = source.filter(|(text, _)| {
                !text.as_bytes()[..text.len().min(BINARY_SNIFF_BYTES)].contains(&0)
            }) else {
                unread_files += 1;
                skipped_code |= !symslice_language_support::is_non_code_reference_path(&rel)
                    && self
                        .indexer()
                        .detect_language(root, Path::new(&rel))
                        .is_some();
                continue;
            };
            bytes_scanned = bytes_scanned.saturating_add(content.len() as u64);
            files_scanned += 1;
            let lines: Vec<&str> = content.lines().collect();
            let mut file_hits = 0usize;
            let mut file_pushed = 0usize;
            for (idx, line) in lines.iter().enumerate() {
                if idx % 256 == 0 {
                    crate::rpc::check_cancelled()?;
                    if started.elapsed() >= budget || crate::rpc::scan_deadline_near() {
                        budget_exhausted = true;
                        break;
                    }
                }
                let Some(found) = regex.find(line) else {
                    continue;
                };
                file_hits += 1;
                total_matches += 1;
                // Tier 2.1: respect both the optional per-file cap (ripgrep
                // semantics) and the global cap. Either being hit flips
                // `more_file_hits` so the caller surfaces a `TRUNCATED`.
                if file_pushed < per_file && items.len() < max {
                    items.push(push_hit(&rel, source_id, &lines, idx, found, ctx));
                    file_pushed += 1;
                } else {
                    more_file_hits = true;
                }
            }
            if file_hits > 0 {
                files_with_matches += 1;
                if file_pushed == 0 && omitted_paths.len() < 12 {
                    omitted_paths.push(rel);
                } else if file_pushed > 0
                    && enclosing_symbols
                    && let Some(language) = registry
                        .get_or_init(|| self.indexer().registry_for(root))
                        .for_path(Path::new(&rel))
                    && let Ok(mut symbols) = language.extract_symbols(&rel, &content)
                {
                    crate::rpc::record_reply_source(root, &rel, content.as_bytes(), None);
                    symslice_core::disambiguate_ids(&mut symbols);
                    let start = items.len() - file_pushed;
                    for hit in &mut items[start..] {
                        let line = hit["line"].as_u64().unwrap_or_default() as u32;
                        if let Some(symbol) = symbols
                            .iter()
                            .filter(|s| s.start_line <= line && line <= s.end_line)
                            .min_by_key(|s| s.end_line - s.start_line)
                        {
                            hit["symbol"] = json!(symbol.id);
                        }
                    }
                }
            }
            if budget_exhausted {
                break;
            }
        }

        Ok(FileTextSearchResult {
            items,
            total_matches,
            files_with_matches,
            omitted_paths,
            more_file_hits: more_file_hits || budget_exhausted,
            bytes_scanned,
            files_scanned,
            skipped_code,
            budget_exhausted,
            files_total,
            unread_files,
        })
    }
}
