use std::{path::Path, sync::LazyLock};

use regex::Regex;
use rustc_hash::FxHashSet;
use serde_json::{Value, json};

use super::{FileClass, item_file_class};

pub(super) fn terms(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let mut start = 0;
        let mut previous = None::<char>;
        let mut chars = word.char_indices().peekable();
        while let Some((index, c)) = chars.next() {
            if previous.is_some_and(|p| {
                p.is_ascii_digit() != c.is_ascii_digit()
                    || c.is_uppercase()
                        && (p.is_lowercase()
                            || chars.peek().is_some_and(|(_, next)| next.is_lowercase()))
            }) {
                result.push(word[start..index].to_lowercase());
                start = index;
            }
            previous = Some(c);
        }
        result.push(word[start..].to_lowercase());
    }
    result
}

pub(super) fn query_terms(query: &str, nl: bool) -> Vec<String> {
    let mut seen = FxHashSet::default();
    terms(query)
        .into_iter()
        .filter(|word| {
            (!nl || !matches!(
                word.as_str(),
                "a" | "an"
                    | "the"
                    | "of"
                    | "for"
                    | "to"
                    | "with"
                    | "and"
                    | "or"
                    | "in"
                    | "on"
                    | "by"
                    | "is"
                    | "are"
                    | "does"
                    | "do"
                    | "how"
                    | "where"
                    | "which"
                    | "what"
                    | "this"
                    | "that"
                    | "it"
                    | "its"
                    | "from"
                    | "when"
                    | "be"
                    | "can"
                    | "you"
                    | "function"
                    | "method"
                    | "code"
            )) && seen.insert(word.clone())
        })
        .take(48)
        .collect()
}

pub(super) fn prioritize(items: &mut [Value], query: &[String], nl: bool) {
    if query.is_empty() {
        return;
    }
    let mentions_tests = query
        .iter()
        .any(|term| matches!(term.as_str(), "test" | "tests"));
    for (rank, item) in items.iter_mut().enumerate() {
        let overlaps = |text: Option<&str>| {
            let words = terms(text.unwrap_or_default());
            query
                .iter()
                .filter(|q| {
                    words.iter().any(|w| {
                        w == *q
                            || (q.len() > 3 && w.trim_end_matches('s') == q.trim_end_matches('s'))
                    })
                })
                .count() as f64
                / query.len() as f64
        };
        let score = 0.55 * overlaps(item.pointer("/ref/title").and_then(Value::as_str))
            + 0.25 * overlaps(item["snippet"].as_str())
            + 0.10 * overlaps(item.pointer("/ref/path").and_then(Value::as_str))
            + 0.20 * item["score"].as_f64().unwrap_or_default()
            + 0.10 / (1.0 + rank as f64 / 8.0);
        let path = item
            .pointer("/ref/path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let generated = path.split('/').any(|part| part == "generated")
            || path.contains(".generated.")
            || path.contains("_generated.");
        let penalty: f64 = match item_file_class(item) {
            _ if generated => 0.35,
            FileClass::Vendored | FileClass::Fixture => 0.35,
            FileClass::Test | FileClass::Bench if !mentions_tests => 0.72,
            _ if path.starts_with("docs/") => 0.8,
            _ => 1.0,
        };
        item["score"] = json!(score * if nl { penalty } else { penalty.max(0.9) });
    }
    items.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or_default()
            .total_cmp(&a["score"].as_f64().unwrap_or_default())
    });
}

pub(super) fn identifier(query: &str) -> bool {
    let query = query.trim();
    !query.is_empty()
        && query.chars().any(char::is_alphabetic)
        && query
            .split([':', '.'])
            .filter(|segment| !segment.is_empty())
            .all(|segment| {
                segment.starts_with(|c: char| c.is_alphabetic() || c == '_')
                    && segment.chars().all(|c| c.is_alphanumeric() || c == '_')
            })
        && !query.starts_with([':', '.'])
        && !query.ends_with([':', '.'])
}

pub(super) fn frames(query: &str, root: &Path) -> Vec<(String, u32)> {
    static FRAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?P<path>[\w./\\-]+\.[\w]+)(?::|["']\s*,\s*line\s+)\s*(?P<line>[0-9]+)"#)
            .expect("valid stack frame regex")
    });
    FRAME
        .captures_iter(query)
        .take(16)
        .filter_map(|capture| {
            let raw = capture.name("path")?.as_str().replace('\\', "/");
            let path = Path::new(&raw);
            let path = if path.is_absolute() {
                path.strip_prefix(root).ok()?
            } else {
                path.strip_prefix(".").unwrap_or(path)
            };
            if path
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return None;
            }
            Some((
                path.to_str()?.to_owned(),
                capture.name("line")?.as_str().parse().ok()?,
            ))
        })
        .collect()
}

/// Siblings share an indexed declaration parent in the same file.
pub(super) fn neighbors(
    store: &symslice_storage::storage::IndexStore,
    items: &[Value],
) -> Vec<Value> {
    let Some(top) = items.first() else {
        return Vec::new();
    };
    let Some(file) = top.pointer("/ref/path").and_then(Value::as_str) else {
        return Vec::new();
    };
    let Some(id) = top.pointer("/ref/id").and_then(Value::as_str) else {
        return Vec::new();
    };
    let parent = |id: &str| {
        id.split_once("::").and_then(|(_, symbol)| {
            let (name, _) = symbol.rsplit_once('#')?;
            name.rsplit_once('.')
                .or_else(|| name.rsplit_once("::"))
                .map(|(parent, _)| parent.to_owned())
        })
    };
    let Some(owner) = parent(id) else {
        return Vec::new();
    };
    store
        .file_outline(file)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let other = row["id"].as_str()?;
            let signature = row["signature"].as_str()?.trim();
            (other != id && !signature.is_empty() && parent(other).as_deref() == Some(&owner))
                .then(|| json!(signature))
        })
        .take(3)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_acronyms_camel_snake_and_digits() {
        assert_eq!(
            terms("HTTP2Client read_file CamelCase32"),
            ["http", "2", "client", "read", "file", "camel", "case", "32"]
        );
    }

    #[test]
    fn parses_python_rust_go_and_js_frames() {
        let trace = "  File \"src/main.py\", line 12, in main\n at src/lib.rs:55:2\n pkg.Do()\n /repo/pkg/main.go:99 +0x20\n at run (js/app.js:7:2)\n at /other/src/main.py:21";
        assert_eq!(
            frames(trace, Path::new("/repo")),
            [
                ("src/main.py".into(), 12),
                ("src/lib.rs".into(), 55),
                ("pkg/main.go".into(), 99),
                ("js/app.js".into(), 7)
            ]
        );
    }
}
