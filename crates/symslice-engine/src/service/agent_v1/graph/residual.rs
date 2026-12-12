//! Literal source mentions alongside the indexed reference results.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use serde_json::{Value, json};
use symslice_core::ref_flags;
use symslice_language_support::{builtin_registry, extract_tree_sitter::parse_tree};
use symslice_storage::scope::ScopeMatcher;

use super::find_references::RefFilter;
use super::reference_index::{Quality, Resolution};

const ROW_CAP: usize = 40;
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
    let mut ambiguous = HashSet::new();
    for hit in &resolution.hits {
        let site = (hit.file.as_str(), hit.row.line);
        if hit.quality == Quality::Resolved || hit.row.flags & ref_flags::RUST_TRAIT_LINK != 0 {
            occupied.insert(site);
        } else if hit.quality == Quality::Ambiguous {
            ambiguous.insert(site);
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
    let scope = ScopeMatcher::new(scope);
    let mut scanned = 0;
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
        if !scope.matches(path)
            || if languages.is_empty() {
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
        scanned += 1;
        if !source.contains(identifier) {
            continue;
        }
        let mentions_owner = owners.iter().any(|owner| source.contains(owner));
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
                let word = |c: char| c.is_alphanumeric() || c == '_';
                if line[..column].ends_with(word) || line[end..].starts_with(word) {
                    continue;
                }
                let mut node = tree.as_ref().and_then(|tree| {
                    tree.root_node()
                        .descendant_for_byte_range(offset + column, offset + end)
                });
                let mut tag = if node.is_some() {
                    ""
                } else {
                    " [syntax unclassified]"
                };
                while let Some(current) = node {
                    let kind = current.kind();
                    if kind.contains("comment") {
                        tag = " [comment]";
                        break;
                    }
                    if kind.contains("string") && !kind.ends_with("expression") {
                        tag = " [string]";
                        break;
                    }
                    node = current.parent();
                }
                let suffix = line[end..].trim_start();
                let priority = if !tag.is_empty() {
                    4
                } else if ambiguous.contains(&(path, number)) || suffix.starts_with(['(', '!']) {
                    u8::from(!mentions_owner)
                } else {
                    2 + u8::from(!mentions_owner)
                };
                if best.is_none_or(|(rank, _)| priority < rank) {
                    best = Some((priority, tag));
                }
            }
            if let Some((rank, tag)) = best {
                let excerpt = line.trim();
                let excerpt = &excerpt[..excerpt.floor_char_boundary(excerpt.len().min(140))];
                candidates.push((rank, path.to_owned(), number, format!("{excerpt}{tag}")));
            }
        }
    }
    candidates.sort_unstable_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    let listed = if all {
        candidates.len()
    } else {
        candidates.len().min(ROW_CAP)
    };
    let more = &candidates[listed..];
    let overflow: BTreeSet<_> = more.iter().map(|(_, path, _, _)| path.as_str()).collect();
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (_, path, line, excerpt) in &candidates[..listed] {
        groups.entry(path).or_default().push((line, excerpt));
    }
    groups
        .values_mut()
        .for_each(|rows| rows.sort_unstable_by_key(|row| row.0));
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
        "{calls} bound call sites in {files} files; {listed} unbound text mentions listed below; searched {scanned} {languages} files in scope (gitignore respected)"
    );
    if skipped > 0 {
        coverage.push_str(&format!("; {skipped} unreadable paths skipped"));
    }
    let overflow = (!more.is_empty()).then(|| {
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
            more.len(),
            overflow.len()
        )
    });
    Ok(json!({"coverage": coverage, "residual": groups, "residual_overflow": overflow}))
}
