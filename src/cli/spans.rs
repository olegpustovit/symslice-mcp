//! Enclosing-symbol spans for shell output. The index answers when its fingerprint still
//! matches the file on disk; otherwise the file is parsed on the spot, so headers never go stale.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use symslice_engine::{config::AppConfig, service::CodeService};
use symslice_storage::storage::{IndexStore, filter_function_local};

pub(super) struct Span {
    pub start: u32,
    pub end: u32,
    pub kind: String,
    /// Dotted path inside the file, e.g. `Foo.bar`.
    pub qualified: String,
}

pub(super) struct Spans {
    root: Option<PathBuf>,
    store: Option<IndexStore>,
}

impl Spans {
    pub fn open(cwd: &Path) -> Self {
        match CodeService::cli_workspace_store(&AppConfig::load(), cwd) {
            Some((root, store)) => Self {
                root: Some(root),
                store,
            },
            None => Self {
                root: None,
                store: None,
            },
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Path relative to the workspace root, the form the index stores.
    pub fn relative(&self, path: &Path) -> Option<String> {
        let path = path.canonicalize().ok()?;
        let rel = path.strip_prefix(self.root.as_deref()?).ok()?;
        Some(rel.to_string_lossy().replace('\\', "/"))
    }

    /// Spans of one file sorted by start line, outer before inner. Empty for unsupported files.
    pub fn file(&self, path: &Path, content: Option<&[u8]>) -> Vec<Span> {
        let rel = self.rel_or_given(path);
        let rows = self
            .indexed_rows(path, &rel)
            .unwrap_or_else(|| parsed_rows(path, &rel, content));
        to_spans(rows)
    }

    /// Spans for many files: index lookups in order, then the parses spread over threads.
    pub fn files(&self, paths: &[&Path]) -> Vec<Vec<Span>> {
        let mut rows: Vec<Option<Vec<Value>>> = paths
            .iter()
            .map(|path| self.indexed_rows(path, &self.rel_or_given(path)))
            .collect();
        let missing: Vec<usize> = (0..paths.len()).filter(|&i| rows[i].is_none()).collect();
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
        let chunk = missing.len().div_ceil(threads).max(1);
        let parsed: Vec<(usize, Vec<Value>)> = std::thread::scope(|scope| {
            let workers: Vec<_> = missing
                .chunks(chunk)
                .map(|part| {
                    scope.spawn(move || {
                        part.iter()
                            .map(|&i| {
                                (i, parsed_rows(paths[i], &self.rel_or_given(paths[i]), None))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap_or_default())
                .collect()
        });
        for (i, found) in parsed {
            rows[i] = Some(found);
        }
        rows.into_iter()
            .map(|rows| to_spans(rows.unwrap_or_default()))
            .collect()
    }

    fn rel_or_given(&self, path: &Path) -> String {
        self.relative(path)
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }

    fn indexed_rows(&self, path: &Path, rel: &str) -> Option<Vec<Value>> {
        let store = self.store.as_ref()?;
        let stored = store.file_fingerprint(rel).ok()??;
        let meta = std::fs::metadata(path).ok()?;
        let modified = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos() as u64;
        (meta.len() == stored.size_bytes && modified == stored.modified_ns)
            .then(|| store.file_outline(rel).ok())
            .flatten()
    }
}

fn to_spans(rows: Vec<Value>) -> Vec<Span> {
    let mut spans: Vec<Span> = filter_function_local(rows)
        .iter()
        .filter(|row| !matches!(row["kind"].as_str(), Some("import" | "reexport")))
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            let tail = id.split_once("::").map_or(id, |(_, tail)| tail);
            let qualified = tail.rsplit_once('#').map_or(tail, |(q, _)| q);
            // Later same-file duplicates carry an index-only `~n` suffix; the line range tells them apart.
            let qualified = match qualified.rsplit_once('~') {
                Some((name, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => name,
                _ => qualified,
            };
            Some(Span {
                start: u32::try_from(row["line"].as_u64()?).ok()?,
                end: u32::try_from(row["end_line"].as_u64()?).ok()?,
                kind: row["kind"].as_str()?.to_owned(),
                qualified: qualified.to_owned(),
            })
        })
        .collect();
    spans.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    spans
}

fn parsed_rows(path: &Path, rel: &str, content: Option<&[u8]>) -> Vec<Value> {
    let Some(language) = symslice_language_support::builtin_registry().for_path(path) else {
        return Vec::new();
    };
    let owned;
    let bytes = match content {
        Some(bytes) => bytes,
        None => match std::fs::read(path) {
            Ok(bytes) => {
                owned = bytes;
                &owned
            }
            Err(_) => return Vec::new(),
        },
    };
    let source = String::from_utf8_lossy(bytes);
    language
        .extract_symbols(rel, &source)
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            json!({"id": s.id, "kind": s.kind.as_str(), "line": s.start_line, "end_line": s.end_line})
        })
        .collect()
}

/// Spans containing `line`, outermost first.
pub(super) fn enclosing(spans: &[Span], line: u32) -> Vec<&Span> {
    spans
        .iter()
        .filter(|s| s.start <= line && line <= s.end)
        .collect()
}

/// `class Foo > method bar (L120-180)`; the innermost span drops the prefix its parent already shows.
pub(super) fn describe(chain: &[&Span]) -> Option<String> {
    let inner = chain.last()?;
    let mut parts = Vec::with_capacity(chain.len());
    let mut parent: Option<&str> = None;
    for span in chain {
        let name = parent
            .and_then(|p| span.qualified.strip_prefix(p))
            .and_then(|rest| rest.strip_prefix('.'))
            .unwrap_or(&span.qualified);
        parts.push(format!("{} {name}", span.kind));
        parent = Some(&span.qualified);
    }
    Some(format!(
        "{} (L{}-{})",
        parts.join(" > "),
        inner.start,
        inner.end
    ))
}
