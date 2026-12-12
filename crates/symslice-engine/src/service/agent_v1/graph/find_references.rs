use serde_json::{Value, json};
use symslice_core::ref_flags;
use symslice_language_support::is_non_code_reference_path;

use super::reference_index::{self, Hit, Quality, Resolution};
use crate::service::CodeService;
use crate::service::agent_v1::args::InspectGraphArgs;
use crate::service::helpers::{ToolError, ToolErrorCategory, add_graph_coverage};
use crate::service::require_store;
use crate::service::savings::{Confidence, MetaBuilder};

pub(super) struct RefFilter<'a> {
    scope: symslice_storage::scope::ScopeMatcher,
    exclude: &'a [String],
    include_non_code: bool,
    include_vendored: bool,
}

impl<'a> RefFilter<'a> {
    fn from_args(args: &'a InspectGraphArgs) -> Self {
        let scope = args.scope.as_deref();
        // If the caller scopes into an excluded segment they've clearly
        // opted in; don't re-exclude the same paths from under them.
        let scope_opts_in = scope
            .map(symslice_language_support::scope_opts_in)
            .unwrap_or(false);
        Self {
            scope: symslice_storage::scope::ScopeMatcher::new(scope),
            exclude: args.exclude.as_deref().unwrap_or(&[]),
            include_non_code: args.include_non_code.unwrap_or(false),
            include_vendored: args.include_vendored.unwrap_or(false) || scope_opts_in,
        }
    }

    pub(super) fn admits(&self, path: &str) -> bool {
        if !self.include_non_code && is_non_code_reference_path(path) {
            return false;
        }
        if !self.include_vendored && symslice_language_support::is_vendored_path(path) {
            return false;
        }
        if !self.scope.matches(path) {
            return false;
        }
        for pattern in self.exclude {
            if path.starts_with(pattern) || path.contains(pattern) {
                return false;
            }
        }
        true
    }
}

fn hit_json(resolution: &Resolution, hit: &Hit) -> Value {
    let row = &hit.row;
    let kind = if row.flags & ref_flags::IMPORT != 0 {
        "import"
    } else if row.flags & ref_flags::CALL != 0 {
        "call"
    } else {
        "reference"
    };
    let mut m = serde_json::Map::new();
    m.insert("file".into(), json!(hit.file));
    m.insert("line".into(), json!(row.line));
    m.insert("column".into(), json!(row.column));
    m.insert("name".into(), json!(row.name));
    m.insert("kind".into(), json!(kind));
    m.insert("quality".into(), json!(hit.quality.as_str()));
    m.insert("evidence".into(), json!(hit.evidence(resolution)));
    if let Some(id) = &row.enclosing {
        // The caller's qualified path; compaction appends `#kind`.
        let symbol = symslice_core::SymbolIdRef::new(id);
        let qualified = id.split_once("::").map_or(id.as_str(), |(_, rest)| rest);
        let qualified = qualified
            .split_once('#')
            .map_or(qualified, |(name, _)| name);
        m.insert("enclosing_symbol".into(), json!(qualified));
        m.insert("enclosing_kind".into(), json!(symbol.kind()));
    }
    if let Some(qualifier) = &row.qualifier {
        m.insert("qualifier".into(), json!(qualifier));
    }
    if resolution.targets.len() > 1
        && let Some(target) = hit.target
    {
        m.insert("target".into(), json!(resolution.definitions[target].id));
    }
    Value::Object(m)
}

fn definition_json(resolution: &Resolution, index: usize) -> Value {
    let symbol = &resolution.definitions[index];
    json!({
        "file": symbol.file_path,
        "line": symbol.start_line,
        "name": symbol.qualified_name,
        "kind": "definition",
        "quality": "resolved",
        "enclosing_symbol": symbol.id,
    })
}

fn overrides(resolution: &Resolution, filter: &RefFilter<'_>) -> Vec<Value> {
    let mut rows: Vec<_> = resolution
        .overrides
        .iter()
        .copied()
        .filter(|&index| filter.admits(&resolution.definitions[index].file_path))
        .map(|index| {
            let mut row = definition_json(resolution, index);
            row["evidence"] = row["name"].clone();
            row
        })
        .collect();
    rows.extend(
        resolution
            .hits
            .iter()
            .filter(|hit| {
                hit.row.flags & ref_flags::RUST_TRAIT_LINK != 0 && filter.admits(&hit.file)
            })
            .map(|hit| {
                let mut row = hit_json(resolution, hit);
                row["kind"] = json!("definition");
                row
            }),
    );
    rows
}

/// Rows split by evidence: resolved (definitions first), ambiguous, lexical.
pub(crate) struct Grouped {
    pub resolved: Vec<Value>,
    pub ambiguous: Vec<Value>,
    pub lexical: Vec<Value>,
}

fn group(
    resolution: &Resolution,
    filter: &RefFilter<'_>,
    definitions: bool,
    separate_name_only: bool,
) -> anyhow::Result<Grouped> {
    let mut grouped = Grouped {
        resolved: Vec::new(),
        ambiguous: Vec::new(),
        lexical: Vec::new(),
    };
    if definitions {
        for &target in &resolution.targets {
            if filter.admits(&resolution.definitions[target].file_path) {
                grouped.resolved.push(definition_json(resolution, target));
            }
        }
    }
    for hit in &resolution.hits {
        crate::rpc::check_cancelled()?;
        if !filter.admits(&hit.file) || hit.row.flags & ref_flags::RUST_TRAIT_LINK != 0 {
            continue;
        }
        let rows = match hit.quality {
            Quality::Resolved => &mut grouped.resolved,
            Quality::Ambiguous if separate_name_only && !has_context(resolution, hit) => {
                &mut grouped.lexical
            }
            Quality::Ambiguous => &mut grouped.ambiguous,
            Quality::Lexical => &mut grouped.lexical,
        };
        rows.push(hit_json(resolution, hit));
    }
    Ok(grouped)
}

fn has_context(resolution: &Resolution, hit: &Hit) -> bool {
    let row = &hit.row;
    if row.specifier.is_some() {
        return true;
    }
    row.flags & ref_flags::CALL != 0
        && row.enclosing.is_some()
        && (row.qualifier.is_some()
            || resolution.targets.iter().any(|&i| {
                std::path::Path::new(&hit.file).parent()
                    == std::path::Path::new(&resolution.definitions[i].file_path).parent()
            }))
}

fn truncate_resolved_by_file(rows: &mut Vec<Value>, limit: usize) {
    let mut files = std::collections::HashSet::new();
    let mut first = Vec::new();
    let mut repeated = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        // A definition should not displace a reference in the same file.
        let key = (row["file"].as_str(), row["kind"] == "definition");
        if files.insert(key) {
            first.push(index);
            if first.len() == limit {
                break;
            }
        } else if repeated.len() < limit {
            repeated.push(index);
        }
    }
    first.extend(repeated.into_iter().take(limit - first.len()));
    first.sort_unstable();
    let mut keep = first.into_iter().peekable();
    let mut index = 0;
    rows.retain(|_| {
        let selected = keep.next_if_eq(&index).is_some();
        index += 1;
        selected
    });
}

#[cfg(test)]
mod truncation_tests {
    use super::*;

    #[test]
    fn default_reference_limit_preserves_definition_and_file_coverage() {
        let rows = vec![
            json!({"file": "a.go", "line": 1, "kind": "definition"}),
            json!({"file": "a.go", "line": 2, "kind": "reference"}),
            json!({"file": "a.go", "line": 3, "kind": "reference"}),
            json!({"file": "z.go", "line": 4, "kind": "reference"}),
            json!({"file": "z.go", "line": 5, "kind": "reference"}),
        ];
        let mut capped = rows.clone();
        truncate_resolved_by_file(&mut capped, 3);
        assert_eq!(capped, [rows[0].clone(), rows[1].clone(), rows[3].clone()]);

        let mut capped = rows.clone();
        truncate_resolved_by_file(&mut capped, 4);
        assert_eq!(capped, rows[..4]);
    }
}

/// Calling symbols per file, from resolved records' enclosing symbols.
fn callers(resolution: &Resolution, filter: &RefFilter<'_>) -> anyhow::Result<Value> {
    let mut per_file: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for hit in &resolution.hits {
        crate::rpc::check_cancelled()?;
        if hit.quality != Quality::Resolved || !filter.admits(&hit.file) {
            continue;
        }
        if let Some(id) = hit.row.enclosing.as_deref() {
            let callers = per_file.entry(hit.file.as_str()).or_default();
            if !callers.contains(&id) {
                callers.push(id);
            }
        }
    }
    Ok(Value::Array(
        per_file
            .into_iter()
            .map(|(file, callers)| json!({ "file": file, "calling_symbols": callers }))
            .collect(),
    ))
}

/// File-level evidence for `impact`, with the default reference filter and
/// no row limit.
pub(crate) struct ImpactSets {
    /// Files with resolved references plus the target definitions' files.
    pub resolved: Vec<String>,
    pub ambiguous: Vec<String>,
    pub lexical: Vec<String>,
    pub counts: (usize, usize, usize),
    pub resolved_sites: Vec<Value>,
    pub ambiguous_sites: Vec<Value>,
    pub overrides: Vec<Value>,
    pub text_matches: Value,
}

pub(crate) fn impact_sets(
    store: &symslice_storage::storage::IndexStore,
    identifier: &str,
    target_id: Option<&str>,
    scope: Option<&str>,
    site_limit: usize,
    include_weak: bool,
) -> anyhow::Result<ImpactSets> {
    let args = InspectGraphArgs {
        scope: scope.map(str::to_owned),
        ..Default::default()
    };
    let filter = RefFilter::from_args(&args);
    let resolution = reference_index::resolve(store, identifier, target_id)?;
    let mut files: [Vec<String>; 3] = Default::default();
    let mut counts = [0usize; 3];
    let mut resolved_sites = Vec::new();
    let mut ambiguous_sites = Vec::new();
    for &target in &resolution.targets {
        files[0].push(resolution.definitions[target].file_path.clone());
    }
    for hit in resolution
        .hits
        .iter()
        .filter(|hit| filter.admits(&hit.file))
    {
        crate::rpc::check_cancelled()?;
        let slot = match hit.quality {
            Quality::Resolved => 0,
            Quality::Ambiguous => 1,
            Quality::Lexical => 2,
        };
        counts[slot] += 1;
        files[slot].push(hit.file.clone());
        if hit.row.flags & ref_flags::RUST_TRAIT_LINK != 0 {
            continue;
        }
        if slot == 0 && resolved_sites.len() < site_limit {
            resolved_sites.push(hit_json(&resolution, hit));
        } else if include_weak && slot == 1 && ambiguous_sites.len() < site_limit {
            ambiguous_sites.push(hit_json(&resolution, hit));
        }
    }
    for list in &mut files {
        list.sort();
        list.dedup();
    }
    let [resolved, ambiguous, lexical] = files;
    let ambiguous = ambiguous
        .into_iter()
        .filter(|file| resolved.binary_search(file).is_err())
        .collect();
    let text_matches = super::residual::mentions(
        &store.root_path()?,
        identifier,
        &resolution,
        scope,
        include_weak,
        &filter,
    )?;
    Ok(ImpactSets {
        resolved,
        ambiguous,
        lexical,
        counts: (counts[0], counts[1], counts[2]),
        resolved_sites,
        ambiguous_sites,
        overrides: overrides(&resolution, &filter),
        text_matches,
    })
}

fn weak_warning(ambiguous: usize, lexical: usize) -> Vec<Value> {
    if ambiguous + lexical == 0 {
        return Vec::new();
    }
    vec![json!({
        "code": "PARTIAL_REFERENCES",
        "message": format!(
            "{ambiguous} ambiguous name match(es) and {lexical} lexical hit(s) are not confirmed bindings; \
             they are listed separately from resolved references."
        ),
    })]
}

impl CodeService {
    pub(super) fn graph_find_references(&self, args: &InspectGraphArgs) -> anyhow::Result<Value> {
        let store = require_store!(repo: self, &args.source_id, args.repo_path.as_deref(), &MetaBuilder::new(0));

        if let Some(identifiers) = &args.identifiers {
            return self.find_references_batch(&store, identifiers, args);
        }

        let Some(identifier) = args.identifier.as_deref() else {
            return self.error_response(
                &MetaBuilder::new(0),
                ToolError {
                    category: ToolErrorCategory::InvalidArgument,
                    code: "INVALID_REQUEST",
                    message: "find_references mode requires identifier.".into(),
                    detail: json!({}),
                },
            );
        };

        self.find_references_single(&store, identifier, args)
    }

    fn find_references_batch(
        &self,
        store: &symslice_storage::storage::IndexStore,
        identifiers: &[String],
        args: &InspectGraphArgs,
    ) -> anyhow::Result<Value> {
        let filter = RefFilter::from_args(args);
        let mut results = Vec::new();
        let (mut total_resolved, mut total_ambiguous, mut total_lexical) = (0, 0, 0);
        for ident in identifiers {
            let resolution = reference_index::resolve(store, ident, None)?;
            let grouped = group(&resolution, &filter, false, false)?;
            total_resolved += grouped.resolved.len();
            total_ambiguous += grouped.ambiguous.len();
            total_lexical += grouped.lexical.len();
            results.push(json!({
                "identifier": ident,
                "identifier_reference_count": grouped.resolved.len(),
                "ambiguous_reference_count": grouped.ambiguous.len(),
                "candidate_text_hit_count": grouped.lexical.len(),
                "identifier_references": grouped.resolved,
                "ambiguous_references": grouped.ambiguous,
                "candidate_text_hits": grouped.lexical,
                "overrides": overrides(&resolution, &filter),
            }));
        }
        self.success_response_with_warnings(
            &MetaBuilder::new(0).with_confidence(Confidence::Partial),
            json!({
                "graph": "find_references",
                "total_identifier_references": total_resolved,
                "total_ambiguous_references": total_ambiguous,
                "total_candidate_text_hits": total_lexical,
                "results": results,
            }),
            weak_warning(total_ambiguous, total_lexical),
        )
    }

    fn find_references_single(
        &self,
        store: &symslice_storage::storage::IndexStore,
        identifier: &str,
        args: &InspectGraphArgs,
    ) -> anyhow::Result<Value> {
        let filter = RefFilter::from_args(args);
        let resolution = reference_index::resolve(store, identifier, args.target_id.as_deref())?;
        let Grouped {
            mut resolved,
            mut ambiguous,
            mut lexical,
        } = group(&resolution, &filter, true, args.separate_name_only)?;
        let totals = (resolved.len(), ambiguous.len(), lexical.len());
        let limit = args.limit.unwrap_or(50).clamp(1, 500);
        let diversify =
            resolution.targets.len() == 1 && args.limit.is_none() && resolved.len() > limit;
        if diversify {
            truncate_resolved_by_file(&mut resolved, limit);
        }
        let mut remaining = limit;
        let mut truncated = diversify;
        for rows in [&mut resolved, &mut ambiguous, &mut lexical] {
            if rows.len() > remaining {
                rows.truncate(remaining);
                truncated = true;
            }
            remaining -= rows.len();
        }
        let definitions: Vec<Value> = resolution
            .targets
            .iter()
            .map(|&target| definition_json(&resolution, target))
            .collect();
        let definition_count = definitions.len();
        let mut data = json!({
            "graph": "find_references",
            "identifier": identifier,
            "identifier_reference_count": totals.0,
            "ambiguous_reference_count": totals.1,
            "candidate_text_hit_count": totals.2,
            "definition_count": definition_count,
            "definitions": definitions,
            "identifier_references": resolved,
            "ambiguous_references": ambiguous,
            "candidate_text_hits": lexical,
        });
        if args.separate_name_only {
            data["text_matches"] = super::residual::mentions(
                &store.root_path()?,
                identifier,
                &resolution,
                args.scope.as_deref(),
                args.residual_all,
                &filter,
            )?;
        }
        let overrides = overrides(&resolution, &filter);
        if !overrides.is_empty() {
            data["overrides"] = json!(overrides);
        }
        if args.include_call_chain.unwrap_or(false) {
            data["call_chain"] = callers(&resolution, &filter)?;
        }
        let mut warnings = weak_warning(totals.1, totals.2);
        if definition_count > 1 {
            warnings.push(json!({
                "code": "AMBIGUOUS_DEFINITION",
                "message": format!(
                    "{definition_count} definitions of '{identifier}' exist; pass a path::Name#kind ref to pick one."
                ),
                "detail": { "definition_count": definition_count },
            }));
        }
        if truncated {
            warnings.push(json!({
                "code": "TRUNCATED",
                "message": format!(
                    "results truncated to limit {limit} (resolved, then ambiguous, then lexical); {} total rows exist.",
                    totals.0 + totals.1 + totals.2
                ),
                "detail": {
                    "limit": limit,
                    "total_identifier_references": totals.0,
                    "total_ambiguous_references": totals.1,
                    "total_candidate_text_hits": totals.2,
                },
            }));
        }
        add_graph_coverage(store, args.scope.as_deref(), true, &mut warnings)?;
        self.success_response_with_warnings(
            &MetaBuilder::new(0).with_confidence(Confidence::Partial),
            data,
            warnings,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_code_path_classifier() {
        assert!(is_non_code_reference_path("scripts/stress/x.json"));
        assert!(is_non_code_reference_path("docs/README.md"));
        assert!(is_non_code_reference_path("Cargo.lock"));
        assert!(!is_non_code_reference_path("src/main.rs"));
        assert!(!is_non_code_reference_path("foo.py"));
        assert!(!is_non_code_reference_path("no-extension"));
    }

    #[test]
    fn filter_rejects_non_code_by_default() {
        let args = InspectGraphArgs::default();
        let f = RefFilter::from_args(&args);
        assert!(!f.admits("fixture.json"));
        assert!(f.admits("src/lib.rs"));
    }

    #[test]
    fn filter_scope_and_exclude() {
        let args = InspectGraphArgs {
            scope: Some("src/service/".into()),
            exclude: Some(vec!["tests/".into()]),
            ..InspectGraphArgs::default()
        };
        let f = RefFilter::from_args(&args);
        assert!(f.admits("src/service/foo.rs"));
        assert!(!f.admits("src/cli/foo.rs"));
        assert!(!f.admits("tests/unit.rs"));
    }

    #[test]
    fn filter_include_non_code_opts_in() {
        let args = InspectGraphArgs {
            include_non_code: Some(true),
            ..InspectGraphArgs::default()
        };
        let f = RefFilter::from_args(&args);
        assert!(f.admits("scripts/stress/x.json"));
    }

    #[test]
    fn filter_rejects_vendored_by_default() {
        let args = InspectGraphArgs {
            include_non_code: Some(true),
            ..InspectGraphArgs::default()
        };
        let f = RefFilter::from_args(&args);
        assert!(!f.admits("crates/x/tests/fixtures/sample.cs"));
        assert!(!f.admits("crates/symslice-retrieval/assets/embedder/tokenizer.json"));
        assert!(f.admits("src/lib.rs"));
    }

    #[test]
    fn filter_scope_into_excluded_segment_opts_in() {
        let args = InspectGraphArgs {
            scope: Some("crates/symslice-language-support/tests/fixtures/".into()),
            include_non_code: Some(true),
            ..InspectGraphArgs::default()
        };
        let f = RefFilter::from_args(&args);
        assert!(f.admits("crates/symslice-language-support/tests/fixtures/csharp/sample.cs"));
    }
}
