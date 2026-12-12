//! Enclosing symbols for lines another tool printed, used by the rg/grep shim.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::spans::{self, Span, Spans};

/// Workspace root containing `cwd`, the same root the index uses.
pub fn workspace_root(cwd: &Path) -> Option<PathBuf> {
    crate::rpc::project_workspace(cwd)?.canonicalize().ok()
}

/// Per-file symbol spans, looked up once per file.
pub struct SymbolHeaders {
    spans: Spans,
    files: HashMap<PathBuf, Vec<Span>>,
}

impl SymbolHeaders {
    pub fn open(cwd: &Path) -> Self {
        Self {
            spans: Spans::open(cwd),
            files: HashMap::new(),
        }
    }

    /// Innermost symbol around `line`: (dotted name, first line, last line).
    pub fn enclosing(&mut self, path: &Path, line: u32) -> Option<(String, u32, u32)> {
        let Self { spans, files } = self;
        let found = files
            .entry(path.to_path_buf())
            .or_insert_with(|| spans.file(path, None));
        let inner = *spans::enclosing(found, line).last()?;
        Some((inner.qualified.clone(), inner.start, inner.end))
    }
}
