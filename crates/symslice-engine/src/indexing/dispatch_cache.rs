//! Per-file string literals used to detect string-dispatch roots.

use rustc_hash::FxHashSet;

pub(super) fn mentions(source: &str) -> Vec<String> {
    iter_string_literal_identifiers_local(source)
        .into_iter()
        .collect::<FxHashSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect()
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
