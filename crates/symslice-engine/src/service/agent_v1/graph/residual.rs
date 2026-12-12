//! Literal source mentions alongside the indexed reference results.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use serde_json::{Value, json};
use symslice_core::ref_flags;
use symslice_language_support::{builtin_registry, extract_tree_sitter::parse_tree};
use symslice_storage::scope::ScopeMatcher;

use super::find_references::RefFilter;
use super::reference_index::{Quality, Resolution};

const ROW_CAP: usize = 400;
const OTHER_CAP: usize = 8;
const FILE_CAP: usize = 12;

pub(super) fn mentions(
    root: &Path,
    identifier: &str,
    resolution: &Resolution,
    scope: Option<&str>,
    all: bool,
    filter: &RefFilter<'_>,
) -> anyhow::Result<Value> {
    let registry = builtin_registry();
    let languages: BTreeSet<_> = resolution
        .targets
        .iter()
        .map(|&i| {
            registry
                .identify_path(Path::new(&resolution.definitions[i].file_path))
                .as_str()
        })
        .collect();
    let mut occupied: HashSet<_> = resolution
        .targets
        .iter()
        .map(|&i| {
            let def = &resolution.definitions[i];
            (def.file_path.as_str(), def.start_line)
        })
        .collect();
    let mut bound_files = BTreeSet::new();
    let mut reexport_modules = BTreeSet::new();
    for hit in &resolution.hits {
        let site = (hit.file.as_str(), hit.row.line);
        if hit.quality == Quality::Resolved || hit.row.flags & ref_flags::RUST_TRAIT_LINK != 0 {
            occupied.insert(site);
        }
        if hit.quality == Quality::Resolved
            && hit.row.flags & (ref_flags::CALL | ref_flags::IMPORT) != 0
        {
            bound_files.insert(hit.file.as_str());
        }
        if hit.quality == Quality::Resolved
            && hit.row.flags & ref_flags::IMPORT != 0
            && let Some(module) = rust_module(&hit.file)
        {
            reexport_modules.insert(module);
        }
    }
    let owners: BTreeSet<_> = resolution
        .targets
        .iter()
        .filter_map(|&i| {
            let mut names = resolution.definitions[i]
                .qualified_name
                .rsplit(['.', ':'])
                .filter(|name| !name.is_empty());
            names.next();
            names.next()
        })
        .collect();
    let target_files: BTreeSet<_> = resolution
        .targets
        .iter()
        .map(|&i| resolution.definitions[i].file_path.as_str())
        .collect();
    let modules: BTreeSet<_> = target_files
        .iter()
        .filter_map(|file| {
            let path = Path::new(file);
            let stem = path.file_stem()?.to_str()?;
            let module = if matches!(stem, "mod" | "lib" | "__init__")
                || path.extension().is_some_and(|ext| ext == "go")
            {
                path.parent()?.file_name()?.to_str()?
            } else {
                stem
            };
            (module != identifier).then_some(module)
        })
        .collect();
    let scope = ScopeMatcher::new(scope);
    let mut scanned = 0;
    let mut docs = 0;
    let mut skipped = 0;
    let mut candidates = Vec::new();
    for entry in ignore::WalkBuilder::new(root).require_git(false).build() {
        crate::rpc::check_cancelled()?;
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let Some(path) = relative.to_str() else {
            skipped += 1;
            continue;
        };
        let language = registry.identify_path(relative);
        let extractor = registry.extractor_for_language(language.as_str());
        let doc = relative
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(symslice_language_support::extensions::is_doc_extension);
        if !scope.matches(path)
            || !doc
                && if languages.is_empty() {
                    extractor.is_none()
                } else {
                    !languages.contains(language.as_str())
                }
        {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(entry.path()) else {
            skipped += 1;
            continue;
        };
        if doc {
            docs += 1;
        } else {
            scanned += 1;
        }
        if !source.contains(identifier) {
            continue;
        }
        let has_context = target_files.contains(path)
            || bound_files.contains(path)
            || reexport_modules
                .iter()
                .any(|module| contains_word(&source, module))
            || owners.iter().any(|name| contains_word(&source, name))
            || modules.iter().any(|name| {
                if name.len() > 2 {
                    contains_word(&source, name)
                } else {
                    source.lines().any(|line| {
                        matches!(
                            line.split_whitespace().next(),
                            Some("import" | "from" | "use")
                        ) && contains_word(line, name)
                    })
                }
            });
        let tree = extractor
            .and_then(|lang| lang.manifest().grammar)
            .and_then(|grammar| parse_tree(grammar.language(), &source).ok());
        let mut start = 0;
        for (index, line) in source.split_inclusive('\n').enumerate() {
            let offset = start;
            start += line.len();
            let number = index as u32 + 1;
            if occupied.contains(&(path, number)) {
                continue;
            }
            let mut best = None;
            for (column, _) in line.match_indices(identifier) {
                let end = column + identifier.len();
                if !word_at(line, column, end) {
                    continue;
                }
                let mut node = tree.as_ref().and_then(|tree| {
                    tree.root_node()
                        .descendant_for_byte_range(offset + column, offset + end)
                });
                let mut tag = if doc {
                    "doc"
                } else if node.is_some() {
                    ""
                } else {
                    "unclassified"
                };
                if let Some(name) = node
                    && let Some(parent) = name.parent()
                    && parent.child_by_field_name("name") == Some(name)
                    && ["definition", "declaration", "item", "signature", "method"]
                        .iter()
                        .any(|part| parent.kind().contains(part))
                {
                    tag = "definition";
                }
                while !doc && let Some(current) = node {
                    let kind = current.kind();
                    if kind.contains("comment") {
                        tag = "comment";
                        break;
                    }
                    if kind.contains("string") && !kind.ends_with("expression") {
                        tag = "string";
                        break;
                    }
                    node = current.parent();
                }
                let call = tag.is_empty() && line[end..].trim_start().starts_with('(');
                let rank = if call && has_context {
                    0
                } else if call {
                    1
                } else if tag.is_empty() {
                    2
                } else {
                    3
                };
                if best.is_none_or(|(prev, _, _)| rank < prev) {
                    best = Some((rank, column, tag));
                }
            }
            if let Some((rank, column, tag)) = best {
                candidates.push((
                    rank,
                    path.to_owned(),
                    number,
                    excerpt(line, column, identifier.len()),
                    tag,
                ));
            }
        }
    }
    candidates.sort_unstable_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    let mut quantities = BTreeMap::new();
    for (rank, path, _, _, _) in &candidates {
        if *rank > 0 {
            *quantities.entry(path.as_str()).or_insert(0usize) += 1;
        }
    }
    let mut likely = BTreeMap::<_, Vec<_>>::new();
    let mut other = BTreeMap::<_, Vec<_>>::new();
    let mut counts = BTreeMap::<_, BTreeMap<_, usize>>::new();
    let mut occupied_rows = 0;
    let mut remaining = 0;
    let mut overflow = BTreeSet::new();
    for (rank, path, line, excerpt, tag) in &candidates {
        let collapse = !all && *rank > 0 && quantities[path.as_str()] > OTHER_CAP;
        if collapse {
            *counts
                .entry(path)
                .or_default()
                .entry(if tag.is_empty() { "code" } else { tag })
                .or_default() += 1;
        } else if all || occupied_rows < ROW_CAP {
            let group = if *rank == 0 { &mut likely } else { &mut other };
            let text = if tag.is_empty() {
                excerpt.clone()
            } else {
                format!("{excerpt} [{tag}]")
            };
            group.entry(path).or_default().push((line, text));
            occupied_rows += 1;
        } else {
            remaining += 1;
            overflow.insert(path.as_str());
        }
    }
    for group in [&mut likely, &mut other] {
        group
            .values_mut()
            .for_each(|rows| rows.sort_unstable_by_key(|row| row.0));
    }
    let bound = resolution.hits.iter().filter(|hit| {
        hit.quality == Quality::Resolved
            && hit.row.flags & ref_flags::CALL != 0
            && hit.row.flags & ref_flags::RUST_TRAIT_LINK == 0
            && filter.admits(&hit.file)
    });
    let calls = bound.clone().count();
    let files = bound.map(|hit| &hit.file).collect::<HashSet<_>>().len();
    let languages = if languages.is_empty() {
        "supported languages".to_owned()
    } else {
        languages.into_iter().collect::<Vec<_>>().join(", ")
    };
    let mut coverage = format!(
        "{calls} bound call sites in {files} files; {occupied_rows} unbound text mentions listed below; searched {scanned} {languages} files and {docs} docs in scope (gitignore respected)"
    );
    if skipped > 0 {
        coverage.push_str(&format!("; {skipped} unreadable paths skipped"));
    }
    let overflow = (remaining > 0).then(|| {
        let files = overflow
            .iter()
            .take(FILE_CAP)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let extra = overflow.len().saturating_sub(FILE_CAP);
        let tail = if extra == 0 {
            String::new()
        } else {
            format!(", and {extra} other files")
        };
        format!(
            "{} more in {} files: {files}{tail}",
            remaining,
            overflow.len()
        )
    });
    Ok(
        json!({"coverage": coverage, "likely_calls": likely, "residual": other, "other_counts": counts, "residual_overflow": overflow}),
    )
}

// A resolved Rust re-export identifies a public route to the target, even when
// callers never mention the implementation module.
fn rust_module(file: &str) -> Option<String> {
    let (package, relative) = file.rsplit_once("/src/")?;
    let package = package.rsplit('/').next()?.replace('-', "_");
    let module = relative
        .strip_suffix("/mod.rs")
        .or_else(|| relative.strip_suffix(".rs"))?;
    if matches!(module, "lib" | "main" | "mod") {
        return None;
    }
    Some(format!("{package}::{}", module.replace('/', "::")))
}

fn word_at(line: &str, start: usize, end: usize) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    !line[..start].ends_with(word) && !line[end..].starts_with(word)
}

fn contains_word(source: &str, name: &str) -> bool {
    source
        .match_indices(name)
        .any(|(start, _)| word_at(source, start, start + name.len()))
}

fn excerpt(line: &str, column: usize, length: usize) -> String {
    let trimmed = line.trim_start();
    let column = column.saturating_sub(line.len() - trimmed.len());
    let line = trimmed.trim_end();
    let limit = 80usize.max(length);
    let max_start = line.len().saturating_sub(limit);
    let start = line.floor_char_boundary(column.saturating_sub(28).min(max_start));
    let end = line.floor_char_boundary((start + limit).max(column + length).min(line.len()));
    let head = if start > 0 { "…" } else { "" };
    let tail = if end < line.len() { "…" } else { "" };
    format!("{head}{}{tail}", &line[start..end])
}
