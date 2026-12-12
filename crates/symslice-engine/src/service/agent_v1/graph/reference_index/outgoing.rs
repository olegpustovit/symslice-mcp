use std::collections::BTreeMap;

use serde_json::{Value, json};
use symslice_storage::storage::SymbolRecord;

use super::{FxHashMap, IndexStore, Quality, Resolver};

const LIMIT: u32 = 200;

pub(crate) fn callees(store: &IndexStore, symbol: &SymbolRecord) -> anyhow::Result<Value> {
    let rows = store.outgoing_calls(symbol, LIMIT + 1)?;
    let truncated = rows.len() > LIMIT as usize;
    let mut by_name: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for row in rows.iter().take(LIMIT as usize) {
        by_name.entry(&row.name).or_default().push(row);
    }
    let mut items = Vec::new();
    let mut unresolved = 0;
    let rust_globs = if std::path::Path::new(&symbol.file_path)
        .extension()
        .is_some_and(|ext| ext == "rs")
    {
        store.references_named("@rust-glob")?
    } else {
        Vec::new()
    };
    for (name, rows) in by_name {
        crate::rpc::check_cancelled()?;
        let definitions = store.symbols_named(name)?;
        let targets: Vec<_> = (0..definitions.len()).collect();
        let mut resolver = Resolver {
            store,
            name,
            definitions: &definitions,
            targets: &targets,
            cache: FxHashMap::default(),
            python: super::python::PythonClasses::default(),
            go: super::go::GoFacts::default(),
            rust_globs: &rust_globs,
            reach: definitions
                .iter()
                .map(|def| std::iter::once(def.file_path.clone()).collect())
                .collect(),
        };
        if !definitions.is_empty() {
            resolver.follow_reexports(&store.imports_named(name)?)?;
        }
        for row in rows {
            crate::rpc::check_cancelled()?;
            if let Some((Quality::Resolved, Some(target))) =
                resolver.classify(&symbol.file_path, row)?
            {
                items.push((
                    row.line,
                    row.column,
                    definitions[target].id.clone(),
                    definitions[target].signature.clone(),
                ));
            } else {
                unresolved += 1;
            }
        }
    }
    items.sort_unstable_by_key(|&(line, column, ..)| (line, column));
    let items: Vec<_> = items.into_iter().map(|(line, column, reference, signature)|
        json!({"line":line,"column":column,"ref":reference,"signature":signature})).collect();
    let warnings: Vec<_> = [
        (truncated, "TRUNCATED"),
        (unresolved > 0, "UNRESOLVED_CALLS"),
    ]
    .into_iter()
    .filter_map(|(included, warning)| included.then_some(warning))
    .collect();
    let confidence = if warnings.is_empty() {
        "safe"
    } else {
        "partial"
    };
    Ok(
        json!({"items":items,"truncated":truncated,"warnings":warnings,"confidence":confidence,"unresolved":unresolved}),
    )
}
