use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use symslice_storage::storage::IndexStore;

use crate::service::CodeService;
use crate::service::agent_v1::args::EvaluateQualityArgs;
use crate::service::require_store;
use crate::service::savings::{Confidence, MetaBuilder};
use symslice_analysis::{agent_readiness::AgentReadinessInputs, quality, quality_signal};

use super::cached_default_dead_code_count;

/// One published generation's health body, computed once.
#[derive(Default)]
struct HealthSlot {
    generation: (u32, String),
    body: OnceLock<Result<Value, String>>,
    started: AtomicBool,
}

/// The slot for the store's current generation, replacing an older one.
fn health_slot(store: &IndexStore, fresh: bool) -> anyhow::Result<Option<Arc<HealthSlot>>> {
    static SLOTS: OnceLock<Mutex<FxHashMap<PathBuf, Arc<HealthSlot>>>> = OnceLock::new();
    let generation = store.index_generation()?;
    let mut slots = SLOTS
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| anyhow::anyhow!("health cache poisoned"))?;
    let slot = slots.entry(store.db_path().to_path_buf()).or_default();
    if slot.generation != generation || (fresh && slot.body.get().is_some()) {
        if slot.started.load(Ordering::Acquire) && slot.body.get().is_none() {
            return Ok(None);
        }
        *slot = Arc::new(HealthSlot {
            generation,
            ..Default::default()
        });
    }
    Ok(Some(slot.clone()))
}

impl CodeService {
    pub(super) fn quality_repo_health(
        &self,
        args: &EvaluateQualityArgs,
        timer: &MetaBuilder,
    ) -> anyhow::Result<Value> {
        let store = require_store!(repo: self, &args.source_id, args.repo_path.as_deref(), timer);
        let Some(slot) = health_slot(&store, args.fresh)? else {
            return self.repo_health_pending(&args.source_id);
        };
        let body = &slot.body;
        let ready = if let Some(service) = self.shared_handle() {
            if body.get().is_none() && !slot.started.swap(true, Ordering::AcqRel) {
                let reader = store.background_reader();
                let destination = slot.clone();
                let worker = super::start_health_worker(Box::new(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        service
                            .repo_health_body(&reader)
                            .map_err(|e| format!("{e:#}"))
                    }))
                    .unwrap_or_else(|_| Err("repo health computation panicked".to_owned()));
                    let _ = destination.body.set(result);
                }));
                match worker {
                    Ok(started) => {
                        if !started {
                            slot.started.store(false, Ordering::Release);
                        }
                        return self.repo_health_pending(&args.source_id);
                    }
                    Err(error) => {
                        let _ = body.set(Err(error.to_string()));
                    }
                }
            }
            let Some(ready) = body.get() else {
                return self.repo_health_pending(&args.source_id);
            };
            ready
        } else {
            body.get_or_init(|| self.repo_health_body(&store).map_err(|e| format!("{e:#}")))
        };
        let mut data = ready.clone().map_err(anyhow::Error::msg)?;
        // The dead-code count has its own cache and may arrive later.
        let file_count = data["total_files"].as_u64().unwrap_or(0);
        let cached_dead = cached_default_dead_code_count(self, &args.source_id);
        let dead_count = cached_dead.unwrap_or(0);
        let dead_count_pending = cached_dead.is_none();
        let dead_code_pct = if file_count == 0 || dead_count_pending {
            0.0
        } else {
            (dead_count as f64 / file_count as f64) * 100.0
        };
        let finding = if dead_count_pending {
            Some(json!({
                "finding_id": "repo_health:dead_code",
                "analysis": "repo_health",
                "severity": "info",
                "confidence": 0.0,
                "summary": "dead-code count not in cache — run `health analysis=dead_code` for a fresh figure",
                "evidence": { "pending": true },
                "related_refs": [],
            }))
        } else if dead_code_pct >= 20.0 {
            let severity = if dead_code_pct >= 50.0 {
                "error"
            } else {
                "warning"
            };
            Some(json!({
                "finding_id": "repo_health:dead_code",
                "analysis": "repo_health",
                "severity": severity,
                "confidence": 0.6,
                "summary": format!(
                    "{dead_code_pct:.1}% of files ({dead_count}/{file_count}) unreachable from live roots — detector may be missing entry points (check Cargo [[test]]/[[example]]/[[bench]] targets) or mod-declaration edges"
                ),
                "evidence": { "dead_code_pct": dead_code_pct, "dead_count": dead_count, "file_count": file_count },
                "related_refs": [],
            }))
        } else {
            None
        };
        data["dead_count"] = json!(dead_count);
        data["dead_count_pending"] = json!(dead_count_pending);
        data["dead_code_pct"] = json!(dead_code_pct);
        if let (Some(finding), Some(findings)) = (finding, data["findings"].as_array_mut()) {
            let at = findings.len().min(2);
            findings.insert(at, finding);
        }
        // ROADMAP P1.1: repo_health combines authoritative index lookups with
        // heuristic dead_code + hotspot signals — partial.
        self.success_response(
            &MetaBuilder::new(0).with_confidence(Confidence::Partial),
            data,
        )
    }

    pub(in crate::service) fn repo_health_pending(&self, source_id: &str) -> anyhow::Result<Value> {
        self.success_response(
            &MetaBuilder::new(0).with_confidence(Confidence::Partial),
            json!({"analysis":"repo_health", "repo":source_id, "status":"computing"}),
        )
    }

    /// Generation-dependent part of `repo_health`: everything except the
    /// separately cached dead-code count.
    fn repo_health_body(&self, store: &IndexStore) -> anyhow::Result<Value> {
        let mut meta = store.repo_metadata()?;
        if let Ok(root) = store.root_path() {
            let indexer = self.indexer();
            meta.is_stale = store
                .is_stale(&root, |p| indexer.detect_language(&root, p).is_some())
                .ok();
        }
        let fn_method = store.fn_method_symbol_count().unwrap_or(0);
        let avg_complexity = store.avg_line_span_fn_methods().unwrap_or(0.0);
        let index_stale = meta.is_stale.unwrap_or(false);

        let adj = store.dependency_graph_strict()?;
        let cycles = symslice_analysis::graph::find_cycles(&adj);
        let cycle_count = cycles.len();
        let cycles_sample: Vec<_> = cycles.iter().take(5).cloned().collect();

        let symbols = store.all_symbols_for_analysis()?;
        let root = store.root_path().ok();
        let inputs = AgentReadinessInputs::build(&symbols, &adj, root.as_deref());
        let hotspots_data = quality::hotspots_payload_from_cached(
            &symbols,
            inputs.churn(),
            root.is_some_and(|p| p.join(".git").exists()),
            1,
            5,
            false,
        )?;
        let top_hotspots = hotspots_data
            .get("hotspots")
            .cloned()
            .unwrap_or_else(|| json!([]));

        let summary = format!(
            "{} indexed files, {} symbols ({} functions/methods); index v{}",
            meta.file_count, meta.symbol_count, fn_method, meta.index_version
        );
        let evidence = serde_json::to_value(&meta)?;
        let mut findings = vec![json!({
            "finding_id": "repo_health:summary",
            "analysis": "repo_health",
            "severity": "info",
            "confidence": 1.0,
            "summary": "index metadata snapshot",
            "evidence": evidence,
            "related_refs": [],
        })];

        // Embed full governance signal (structural + agent readiness).
        // FIXUP T2.6: gov.{score,structural_score,agent_readiness_score} are
        // already normalized to `[0.0, 1.0]` — render them as percents and
        // drop the fabricated `/10000` composite that was never meaningful.
        if let Ok(gov) =
            quality_signal::compute_governance_signal_precomputed(store, &cycles, &inputs)
        {
            let suggestion =
                quality_signal::suggestion_for_bottleneck(gov.bottleneck, &gov.structural.coverage);
            let evidence = quality_signal::governance_signal_json(&gov, &suggestion);
            findings.push(json!({
                "finding_id": "repo_health:quality_signal",
                "analysis": "repo_health",
                "severity": "info",
                "confidence": 1.0,
                "summary": format!(
                    "Structural: {:.0}%. Agent readiness: {:.0}%. Bottleneck: {} ({}).",
                    gov.structural_score * 100.0,
                    gov.agent_readiness_score * 100.0,
                    gov.bottleneck,
                    gov.bottleneck_layer,
                ),
                "evidence": evidence,
                "related_refs": [],
            }));
        }

        if cycle_count > 0 {
            findings.push(json!({
                "finding_id": "repo_health:cycles",
                "analysis": "repo_health",
                "severity": "warning",
                "confidence": 0.8,
                "summary": format!("{cycle_count} dependency cycle(s) detected"),
                "evidence": { "cycle_count": cycle_count },
                "related_refs": [],
            }));
        }
        if index_stale {
            findings.push(json!({
                "finding_id": "repo_health:index_stale",
                "analysis": "repo_health",
                "severity": "warning",
                "confidence": 1.0,
                "summary": "index is stale compared to the filesystem; re-run ingest_sources",
                "evidence": { "indexed_at": meta.indexed_at },
                "related_refs": [],
            }));
        }
        Ok(json!({
            "analysis": "repo_health",
            "repo": meta.repo,
            "summary": summary,
            "total_files": meta.file_count,
            "total_symbols": meta.symbol_count,
            "fn_method_count": fn_method,
            "avg_complexity": avg_complexity,
            "cycle_count": cycle_count,
            "cycles_sample": cycles_sample,
            "top_hotspots": top_hotspots,
            "index_stale": index_stale,
            "findings": findings,
        }))
    }
}
