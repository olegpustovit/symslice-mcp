use rustc_hash::FxHashMap;
use serde_json::{Value, json};

use super::{FileClass, SearchCatalogArgs, SearchPlan, classify_path, drop_tests, ranking};
use crate::service::CodeService;
use symslice_storage::storage::IndexStore;

pub(super) fn fuse(
    service: &CodeService,
    store: &IndexStore,
    args: &SearchCatalogArgs,
    plan: &SearchPlan,
    items: &mut Vec<Value>,
) -> anyhow::Result<()> {
    // Short queries tend to state one intent. Longer descriptions scatter
    // literal evidence across several parts of the implementation.
    if args.query.len() > 200 {
        return Ok(());
    }
    let terms = distinctive_terms(&args.query);
    let mut literal: Vec<_> = store
        .search_symbol_text(
            &terms,
            args.kind.as_deref(),
            plan.scope.as_deref(),
            args.exclude.as_deref().unwrap_or(&[]),
            plan.lim * 2,
        )?
        .into_iter()
        .filter(|row| {
            args.include_vendored.unwrap_or(false)
                || classify_path(&row.file) != FileClass::Vendored
        })
        .map(|row| {
            service.checked_symbol_hit(
                store,
                &args.source_id,
                &row,
                args.include_body.unwrap_or(false),
                args.context_lines.unwrap_or(0).min(50),
            )
        })
        .collect();
    if !args.include_tests.unwrap_or(false) {
        drop_tests(&mut literal);
    }
    fuse_ranked(items, literal, 1.8, 5.0);
    Ok(())
}

fn distinctive_terms(query: &str) -> Vec<String> {
    ranking::query_terms(query, true)
        .into_iter()
        .filter(|word| {
            word.len() > 2
                && !matches!(
                    word.as_str(),
                    "after"
                        | "before"
                        | "could"
                        | "should"
                        | "would"
                        | "will"
                        | "were"
                        | "was"
                        | "has"
                        | "have"
                        | "had"
                        | "been"
                        | "but"
                        | "not"
                        | "into"
                        | "also"
                        | "then"
                        | "than"
                        | "there"
                        | "their"
                        | "them"
                        | "these"
                        | "they"
                        | "your"
                )
        })
        .take(16)
        .collect()
}

fn fuse_ranked(items: &mut Vec<Value>, literal: Vec<Value>, weight: f64, k: f64) {
    if literal.is_empty() {
        return;
    }
    let reciprocal = |rank: usize| 1.0 / (k + (rank + 1) as f64);
    let mut existing = FxHashMap::default();
    for (rank, item) in items.iter_mut().enumerate() {
        if let Some(id) = item.pointer("/ref/id").and_then(Value::as_str) {
            existing.insert(id.to_owned(), rank);
        }
        item["score"] = json!(reciprocal(rank));
    }
    for (rank, mut item) in literal.into_iter().enumerate() {
        let score = weight * reciprocal(rank);
        if let Some(at) = item
            .pointer("/ref/id")
            .and_then(Value::as_str)
            .and_then(|id| existing.get(id))
        {
            items[*at]["score"] = json!(score + items[*at]["score"].as_f64().unwrap_or_default());
        } else {
            item["score"] = json!(score);
            items.push(item);
        }
    }
    items.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or_default()
            .total_cmp(&a["score"].as_f64().unwrap_or_default())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_terms_skip_prose_and_fusion_rewards_agreement() {
        assert_eq!(
            distinctive_terms("Where would retryRetry parse the checksum?"),
            ["retry", "parse", "checksum"]
        );
        let hit = |id: &str| json!({"ref":{"id":id}});
        let mut items = vec![hit("one"), hit("two")];
        fuse_ranked(&mut items, vec![hit("two"), hit("three")], 0.5, 10.0);
        assert_eq!(
            items
                .iter()
                .map(|item| item["ref"]["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["two", "one", "three"]
        );
    }
}
