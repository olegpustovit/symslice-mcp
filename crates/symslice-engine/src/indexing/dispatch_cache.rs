//! Rebuild string-dispatch roots without retaining the workspace's bodies.

use rustc_hash::{FxHashMap, FxHashSet};
use symslice_storage::source_file::read_source;
use symslice_storage::storage::{
    IndexStore,
    dispatch_roots::{DispatchRoot, DispatchStrength},
};

#[tracing::instrument(level = "debug", name = "index_dispatch_cache", skip_all)]
pub(super) fn populate(
    store: &IndexStore,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    checkpoint()?;
    let symbols = store.dispatch_definitions()?;
    let mut definitions: FxHashMap<&str, FxHashSet<&str>> = FxHashMap::default();
    let is_test = symslice_language_support::is_test_file;
    for (name, path) in &symbols {
        if !is_test(path) {
            definitions.entry(name).or_default().insert(path);
        }
    }
    let mut counts: FxHashMap<(&str, &str), u8> = FxHashMap::default();
    if !definitions.is_empty() {
        let root = store.root_path()?;
        for (path, fingerprint) in store.file_fingerprints()? {
            checkpoint()?;
            if is_test(&path) {
                continue;
            }
            let Ok((source, _)) = read_source(&root, &path) else {
                continue;
            };
            if blake3::hash(source.as_bytes()).to_hex().as_str() != fingerprint.content_hash {
                continue;
            }
            let tokens: FxHashSet<_> = iter_string_literal_identifiers_local(&source)
                .into_iter()
                .collect();
            for token in tokens {
                if let Some((name, files)) = definitions.get_key_value(token) {
                    for &file in files {
                        if file != path {
                            let count = counts.entry((file, name)).or_default();
                            *count = (*count + 1).min(2);
                        }
                    }
                }
            }
        }
    }
    let roots: Vec<_> = counts
        .into_iter()
        .map(|((file, name), count)| DispatchRoot {
            file_path: file.to_owned(),
            symbol_name: name.to_owned(),
            strength: if count == 2 {
                DispatchStrength::Strong
            } else {
                DispatchStrength::Weak
            },
        })
        .collect();
    store.replace_dispatch_roots(&roots)
}

/// Local copy of the string-literal identifier scanner. Mirrors
/// `symslice_analysis::dead_code::reachability::iter_string_literal_identifiers`
/// — kept private here to avoid a dep cycle (engine → analysis → engine).
/// False negatives are fine; the heuristic is additive.
fn iter_string_literal_identifiers_local(source: &str) -> Vec<&str> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != quote {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\n' {
                    break;
                }
                i += 1;
            }
            let literal = &source[start..i.min(bytes.len())];
            // Walk runs of `[A-Za-z0-9_]` inside the literal.
            let lb = literal.as_bytes();
            let mut j = 0;
            while j < lb.len() {
                let c = lb[j];
                let is_id_start = c.is_ascii_alphabetic() || c == b'_';
                if is_id_start {
                    let s = j;
                    while j < lb.len() && (lb[j].is_ascii_alphanumeric() || lb[j] == b'_') {
                        j += 1;
                    }
                    if j - s >= 3 {
                        out.push(&literal[s..j]);
                    }
                } else {
                    j += 1;
                }
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}
