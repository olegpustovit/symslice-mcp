//! CUTPLAN P4: reliability probe — replays the 6-tool surface against a
//! small fixture and asserts:
//!   1. Tier compliance (wall time of each call ≤ AGENTS.md tier).
//!   2. Compact envelope shape (`{ok, data, _meta?:{confidence}, warnings?}`;
//!      no timings unless asked, no `actionable_next`, no `*_effective`
//!      re-narration, no verbose meta echo fields).
//!   3. Confidence honesty (`confidence: safe` rows must be structurally
//!      grounded — e.g. references rows carry `identifier` equal to the
//!      searched name; rename_safety never pairs `complete=false` with
//!      `confidence=high`).
//!   4. No regression in `tokens_saved` between probe revisions (the
//!      assertion threshold is intentionally loose; CI tightens it).
//!
//! Run via:
//!   cargo nextest run --test integration -E 'test(reliability_probe)'

use std::collections::BTreeSet;
use std::fs;

use serde_json::{Value, json};
use symslice_engine::config::AppConfig;
use symslice_engine::service::CodeService;
use tempfile::tempdir;
#[path = "reliability_probe/go_references.rs"]
mod go_references;
#[path = "reliability_probe/rust_references.rs"]
mod rust_references;

// ── Tier budgets (mirror AGENTS.md) ─────────────────────────────────────────

const TIER_FAST_READ_WARM_MS: f64 = 50.0;
// Cold budgets are 4–5× warm; we don't separate cold/warm here but bound
// each call by its cold budget to avoid flakiness.
const TIER_FAST_READ_COLD_MS: f64 = 200.0;
const TIER_DEFAULT_COLD_MS: f64 = 500.0;
const TIER_HEAVY_COLD_MS: f64 = 5_000.0;

// ── Setup ────────────────────────────────────────────────────────────────────

/// The CUTPLAN adapters resolve `source_id` from the process cwd, which is
/// global state. `cargo test` runs tests on parallel threads in one process,
/// so every probe holds this lock for as long as it has the cwd changed.
static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct ProbeEnv {
    svc: std::sync::Arc<CodeService>,
    _cwd_guard: std::sync::MutexGuard<'static, ()>,
    _ws: tempfile::TempDir,
    _repo: std::path::PathBuf,
    _saved_cwd: std::path::PathBuf,
}

fn write(root: &std::path::Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }
}

fn build_env() -> ProbeEnv {
    build_env_with_preindex(false)
}

fn build_env_with_preindex(preindex: bool) -> ProbeEnv {
    build_env_from(preindex, &[])
}

fn build_env_from(preindex: bool, extra: &[(&str, &str)]) -> ProbeEnv {
    let ws = tempdir().unwrap();
    let repo = ws.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    write(
        &repo,
        &[
            (
                "src/lib.rs",
                "pub fn main() { let f = FactQuality::High; let _ = f; }\n\
                 pub enum FactQuality { High, Low }\n\
                 pub struct Fact { pub q: FactQuality }\n",
            ),
            (
                "src/util.rs",
                "use crate::FactQuality;\n\
                 pub fn upgrade(q: FactQuality) -> FactQuality { q }\n",
            ),
            ("target.py", "def target():\n    return 1\n"),
            (
                "caller.py",
                "from target import target\ndef caller():\n    return target()\n",
            ),
            (
                "caller2.py",
                "from target import target\nvalue = target()\n",
            ),
            (
                "mentions.py",
                "# target()\ndef mention():\n    return \"target\"\n",
            ),
            ("lines.py", "# NEEDLE\n# NEEDLE\n# NEEDLE\n"),
            (
                "convert.dart",
                "List<num> rgb(List<num> xyz)\n{\n  return [xyz[0] + 1];\n}\n",
            ),
            ("sample.ml", "module M = struct\nlet inc x = x + 1\nend\n"),
            ("sample.mli", "module M : sig\n val inc : int -> int\nend\n"),
            (
                "main.go",
                "package main\nimport \"errors\"\nfunc fail() error { return errors.New(\"x\") }\n",
            ),
            ("httpx/errors.go", "package httpx\nfunc LocalError() {}\n"),
            ("mix.ts", "import './ui';\nimport 'errors';\n"),
            (
                "keys.json",
                r#"{"plain":1,"quote\"key":2,"slash\\key":3,"":4,"\u03b2":5}"#,
            ),
            ("theme.css", ".button { color: red; }\n"),
            (
                "ui.ts",
                "import \"./theme.css\";\nexport function render() {}\n",
            ),
            ("README.md", "# Probe fixture\n\nDescribes regex routing.\n"),
        ],
    );
    write(&repo, extra);

    // The CUTPLAN adapters resolve source_id from cwd. Use a guard pattern.
    let cwd_guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let saved_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(&repo).unwrap();

    if preindex {
        let r = std::process::Command::new(env!("CARGO_BIN_EXE_symslice-mcp"))
            .env("SYMSLICE_INDEX_DIR", ws.path().join("idx"))
            .args([
                "ingest",
                repo.to_str().unwrap(),
                "--domains",
                "code",
                "--full",
            ])
            .output()
            .unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        assert_eq!(
            serde_json::from_slice::<Value>(&r.stdout).unwrap()["ok"],
            true
        );
    }
    let svc = std::sync::Arc::new(
        symslice_mcp::test_support::make_service_from_config(AppConfig::new(ws.path().join("idx")))
            .unwrap(),
    );
    svc.install_arc_handle();

    // Pre-warm: ingest under an explicit source_id matching cwd-derived id.
    if !preindex {
        svc.dispatch(
            "ingest_sources",
            json!({
                "path": repo.to_string_lossy(),
                "domains": "code",
                "incremental": true,
            }),
        )
        .unwrap();
    }

    ProbeEnv {
        svc,
        _cwd_guard: cwd_guard,
        _ws: ws,
        _repo: repo,
        _saved_cwd: saved_cwd,
    }
}

impl ProbeEnv {
    /// Dispatch and record the call's wall time under `_probe_ms` for tier checks.
    fn call(&self, tool: &str, args: Value) -> anyhow::Result<Value> {
        let started = std::time::Instant::now();
        let mut value = self.svc.dispatch(tool, args)?;
        value["_probe_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
        Ok(value)
    }
}

impl Drop for ProbeEnv {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self._saved_cwd);
    }
}

// ── Frozen-envelope checks ──────────────────────────────────────────────────

const FROZEN_META_KEYS: &[&str] = &["confidence", "timing_ms", "tokens_saved", "error_category"];

/// Assert that `_meta`, when present, carries only the frozen keys and no timings.
fn assert_envelope_frozen(label: &str, response: &Value) {
    let empty = serde_json::Map::new();
    let meta = response
        .get("_meta")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let allowed: BTreeSet<&str> = FROZEN_META_KEYS.iter().copied().collect();
    let actual: BTreeSet<String> = meta.keys().cloned().collect();
    for key in &actual {
        assert!(
            allowed.contains(key.as_str()),
            "{label}: _meta carries non-frozen key '{key}'. Allowed: {allowed:?}. Got: {actual:?}",
        );
    }
    // search keeps its own envelope; the other five drop timings and the default confidence.
    if !label.starts_with("search") {
        assert!(
            !meta.contains_key("timing_ms") && !meta.contains_key("tokens_saved"),
            "{label}: timings and savings estimates are diagnostics only: {meta:?}"
        );
        assert!(
            meta.get("confidence").is_none_or(|c| c != "safe"),
            "{label}: the default confidence is implied: {meta:?}"
        );
    }
    assert!(
        response.get("actionable_next").is_none(),
        "{label}: response carries body-level actionable_next; tools must answer, not coach"
    );
}

fn assert_tier(label: &str, response: &Value, budget_ms: f64) {
    let timing = response["_probe_ms"]
        .as_f64()
        .unwrap_or_else(|| panic!("{label}: call was not timed"));
    assert!(
        timing <= budget_ms,
        "{label}: timing_ms {timing} exceeded tier budget {budget_ms} ms",
    );
}

fn data(response: &Value) -> &Value {
    response.get("data").unwrap_or(&Value::Null)
}

// ── Probes ──────────────────────────────────────────────────────────────────

#[test]
fn probe_search_keyword_returns_well_formed_items() {
    let env = build_env();
    let r = env
        .call(
            "search",
            json!({ "query": "FactQuality", "diagnostics": true }),
        )
        .unwrap();
    assert!(r["ok"].as_bool().unwrap(), "search failed: {r:?}");
    assert_envelope_frozen("search", &r);
    assert_tier("search", &r, TIER_DEFAULT_COLD_MS);
    let items = data(&r)
        .get("rows")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("search: data.rows missing: {r:?}"));
    assert!(!items.is_empty(), "search: expected at least one hit");
}

#[test]
fn probe_search_fuzzy_merges_into_items() {
    let env = build_env();
    let r = env
        .call(
            "search",
            json!({ "query": "FactQwality", "fuzzy": true, "diagnostics": true }),
        )
        .unwrap();
    assert!(r["ok"].as_bool().unwrap(), "search fuzzy failed: {r:?}");
    assert_envelope_frozen("search.fuzzy", &r);
    // P2.6: fuzzy hits live in items[], no side-channel data.fuzzy.
    assert!(
        data(&r).get("fuzzy").is_none(),
        "search.fuzzy: side-channel data.fuzzy lane must be merged into items[]: {r:?}"
    );
}

#[test]
fn probe_outline_repo_meets_perf_budget() {
    let env = build_env();
    // Cold call.
    let r1 = env.call("outline", json!({ "view": "repo" })).unwrap();
    assert!(r1["ok"].as_bool().unwrap(), "outline cold failed: {r1:?}");
    assert_envelope_frozen("outline.repo.cold", &r1);
    // Warm call — must hit the cache (P2.4).
    let r2 = env.call("outline", json!({ "view": "repo" })).unwrap();
    assert!(r2["ok"].as_bool().unwrap(), "outline warm failed: {r2:?}");
    let t = r2["_probe_ms"].as_f64().unwrap();
    assert!(
        t <= TIER_FAST_READ_WARM_MS,
        "outline.repo warm call timing {t} exceeded warm budget {TIER_FAST_READ_WARM_MS} ms — cache miss?"
    );
}

#[test]
fn probe_outline_file_returns_symbols() {
    let env = build_env();
    let r = env
        .call("outline", json!({ "view": "file", "path": "src/lib.rs" }))
        .unwrap();
    assert!(r["ok"].as_bool().unwrap(), "outline file failed: {r:?}");
    assert_envelope_frozen("outline.file", &r);
    assert_tier("outline.file", &r, TIER_FAST_READ_COLD_MS);
}

#[test]
fn probe_read_string_refs() {
    let env = build_env();
    let r = env
        .call(
            "read",
            json!({ "refs": ["src/lib.rs:1-5", "src/lib.rs::FactQuality#enum"] }),
        )
        .unwrap();
    assert!(r["ok"].as_bool().unwrap(), "read failed: {r:?}");
    assert_envelope_frozen("read", &r);
    assert_tier("read", &r, TIER_FAST_READ_COLD_MS);
}

#[test]
fn probe_references_kind_symbol_uses_identifier_field() {
    let env = build_env();
    let r = env
        .call(
            "references",
            json!({ "kind": "symbol", "ref": "src/lib.rs::FactQuality#enum" }),
        )
        .unwrap();
    assert!(r["ok"].as_bool().unwrap(), "references failed: {r:?}");
    assert_envelope_frozen("references.symbol", &r);
    assert_tier("references.symbol", &r, TIER_DEFAULT_COLD_MS);
    // P2.1: the answer names the searched identifier once; rows are grouped by file.
    assert_eq!(data(&r)["identifier"], "FactQuality", "{r}");
    let files = data(&r)["files"]
        .as_object()
        .unwrap_or_else(|| panic!("{r}"));
    for rows in files.values() {
        for row in rows.as_array().unwrap() {
            assert!(
                row[0].is_u64()
                    && matches!(row[2].as_str(), Some("def" | "use" | "call" | "import")),
                "{row}"
            );
        }
    }
    // Weak hits appear only with include_weak=true.
    assert!(data(&r).get("weak").is_none(), "{r}");
}

#[test]
fn probe_impact_blast_radius_is_symbol_scoped() {
    let env = build_env();
    let r = env
        .call(
            "impact",
            json!({ "analysis": "blast_radius", "ref": "src/lib.rs::FactQuality#enum" }),
        )
        .unwrap();
    assert!(
        r["ok"].as_bool().unwrap(),
        "impact.blast_radius failed: {r:?}"
    );
    assert_envelope_frozen("impact.blast_radius", &r);
    assert_tier("impact.blast_radius", &r, TIER_HEAVY_COLD_MS);
    // P2.2: walks symbol references, not file importers.
    assert!(
        data(&r)["files"].is_object(),
        "impact.blast_radius: must report symbol-scoped files (not file importers): {r:?}"
    );
    assert!(
        data(&r).get("direct_importers").is_none(),
        "impact.blast_radius: must not return file-importer counts: {r:?}"
    );
}

#[test]
fn probe_impact_unresolved_structured_ref_is_not_found() {
    let env = build_env();
    // A structured ref whose file is not indexed, a ref to a real file with
    // a symbol that does not exist, and the same via `id:`. None of these may
    // fall back to a bare-name search and report `confidence: safe`.
    for r#ref in [
        "this/path/does/not/exist.rs::FactQuality#enum",
        "src/lib.rs::DefinitelyNotASymbol#struct",
        "id:src/missing.rs::FactQuality#enum",
    ] {
        for analysis in ["blast_radius", "rename_safety"] {
            let r = env
                .call(
                    "impact",
                    json!({ "analysis": analysis, "ref": r#ref, "new_name": "Renamed" }),
                )
                .unwrap();
            assert_eq!(
                r["ok"].as_bool(),
                Some(false),
                "impact.{analysis} must refuse unresolved ref {ref}: {r:?}"
            );
            assert_eq!(
                r["error"]["code"].as_str(),
                Some("NOT_FOUND"),
                "impact.{analysis} {ref}: {r:?}"
            );
        }
    }
    // A bare identifier is still a name search, not a strict ref.
    let r = env
        .call(
            "impact",
            json!({ "analysis": "blast_radius", "ref": "FactQuality" }),
        )
        .unwrap();
    assert_eq!(r["ok"].as_bool(), Some(true), "{r:?}");
}

#[test]
fn diagnostic_empty_impact_never_establishes_safety() {
    let env = build_env();
    let known = env
        .call(
            "impact",
            json!({"analysis":"blast_radius", "ref":"target.py::target#function"}),
        )
        .unwrap();
    assert!(
        !known["data"]["files"].as_object().unwrap().is_empty(),
        "{known}"
    );
    for args in [
        json!({"analysis":"blast_radius", "ref":"no_such_identifier_anywhere"}),
        json!({"analysis":"blast_radius", "ref":"target.py::target#function", "limit":0}),
    ] {
        let response = env.call("impact", args).unwrap();
        eprintln!("empty impact: {} ms", response["_probe_ms"]);
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["data"]["files"], json!({}), "{response}");
        assert_eq!(response["_meta"]["confidence"], "partial", "{response}");
        assert_eq!(response["data"]["status"], "incomplete", "{response}");
    }
}

#[test]
fn probe_impact_rename_safety_invariants() {
    let env = build_env();
    let r = env
        .call(
            "impact",
            json!({
                "analysis": "rename_safety",
                "ref": "src/lib.rs::FactQuality#enum",
                "new_name": "FactGrade",
            }),
        )
        .unwrap();
    assert!(
        r["ok"].as_bool().unwrap(),
        "impact.rename_safety failed: {r:?}"
    );
    assert_envelope_frozen("impact.rename_safety", &r);
    let safe = data(&r).get("safe");
    let cov = data(&r).get("identifier_match_pct").and_then(Value::as_f64);
    assert!(
        cov.is_some(),
        "impact.rename_safety: identifier_match_pct mandatory (P2.3): {r:?}"
    );
    assert!(safe.is_some_and(Value::is_null), "{r}");
    assert_eq!(data(&r)["status"], "undecided");
}

#[test]
fn probe_health_repo_health_returns_aggregate() {
    let env = build_env();
    let r = env
        .call("health", json!({ "analysis": "repo_health" }))
        .unwrap();
    assert!(
        r["ok"].as_bool().unwrap(),
        "health.repo_health failed: {r:?}"
    );
    assert_envelope_frozen("health.repo_health", &r);
    assert_tier("health.repo_health", &r, TIER_HEAVY_COLD_MS);
}

#[test]
fn probe_no_legacy_tools_in_public_list() {
    // CUTPLAN §Acceptance: tools.json lists exactly 6 tools.
    let raw = include_str!("../crates/symslice-engine/src/tools.json");
    let parsed: Value = serde_json::from_str(raw).unwrap();
    let arr = parsed.as_array().unwrap();
    assert_eq!(arr.len(), 6, "tools.json must list exactly 6 tools");
    let names: BTreeSet<String> = arr
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    let expected: BTreeSet<String> = [
        "search",
        "outline",
        "read",
        "references",
        "impact",
        "health",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(
        names, expected,
        "tools.json must list exactly: search, outline, read, references, impact, health"
    );
}

#[test]
fn diagnostic_regex_limits_preserve_matching_lines() {
    let env = build_env();
    for (cap, expected) in [(2, 2), (3, 3)] {
        let r = env
            .call(
                "search",
                json!({"mode":"regex", "query":"NEEDLE", "per_file_limit":cap, "limit":20, "compact":false, "diagnostics":true}),
            )
            .unwrap();
        assert_tier("diagnostic.regex", &r, 150.0);
        eprintln!("regex cap {cap}: {} ms", r["_probe_ms"]);
        assert_eq!(
            r["data"]["items"].as_array().unwrap().len(),
            expected,
            "{r}"
        );
        assert_eq!(
            r["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["code"] == "TRUNCATED"),
            cap == 2,
            "{r}"
        );
    }
}

#[test]
fn diagnostic_importers_caps_heuristic_guesses_without_resolved_claims() {
    let env = build_env();
    let r = env
        .call(
            "references",
            json!({"kind":"importers", "path":"target.py", "limit":1}),
        )
        .unwrap();
    // `from target import target` names target.py exactly: resolved, capped.
    let importers: usize = r["data"]["importers"]
        .as_object()
        .unwrap()
        .values()
        .map(|names| names.as_array().unwrap().len())
        .sum();
    assert_eq!(importers, 1, "{r}");
    assert_tier("diagnostic.importers", &r, 100.0);
    eprintln!("importers: {} ms", r["_probe_ms"]);
    assert_eq!(r["data"]["total_importers"], 2, "{r}");
    assert!(
        r["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "TRUNCATED"),
        "{r}"
    );
    let r = env
        .call(
            "references",
            json!({"kind":"importers", "path":"target.py", "limit":20}),
        )
        .unwrap();
    assert!(
        !r["data"]["importers"].to_string().contains("mentions.py"),
        "{r}"
    );
}

#[test]
fn diagnostic_reference_and_impact_exclude_comment_string_only_files() {
    let env = build_env();
    let r = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"target.py::target#function", "include_weak":true}),
        )
        .unwrap();
    assert_tier("diagnostic.references", &r, 100.0);
    eprintln!("references: {} ms", r["_probe_ms"]);
    assert!(r["data"]["files"].get("mentions.py").is_none(), "{r}");
    assert!(r["data"]["weak"].get("mentions.py").is_none(), "{r}");
    let residual = json!([
        [1, "# target() [comment]"],
        [3, "return \"target\" [string]"]
    ]);
    assert_eq!(
        r["data"]["text_matches"]["residual"]["mentions.py"],
        residual
    );
    assert!(
        !r["warnings"].to_string().contains("candidate_text_hits"),
        "public warning names an internal-only field: {r}"
    );
    let files = r["data"]["files"].as_object().unwrap();
    assert!(files.contains_key("caller.py"), "{r}");
    assert!(
        files.contains_key("caller2.py"),
        "top-level code missing: {r}"
    );
    let r = env
        .call(
            "impact",
            json!({"analysis":"blast_radius", "ref":"target.py::target#function"}),
        )
        .unwrap();
    assert_tier("diagnostic.impact", &r, 250.0);
    eprintln!("impact: {} ms", r["_probe_ms"]);
    // Root-level files are grouped under "".
    let files = r["data"]["files"][""].as_array().unwrap();
    assert!(!files.iter().any(|v| v == "mentions.py"), "{r}");
    assert_eq!(
        r["data"]["text_matches"]["residual"]["mentions.py"],
        residual
    );
    assert!(files.iter().any(|v| v == "caller.py"), "{r}");
    assert!(files.iter().any(|v| v == "caller2.py"), "{r}");
    assert_eq!(r["_meta"]["confidence"], "partial", "{r}");
    let weak = env
        .call("impact", json!({"analysis":"blast_radius", "ref":"NEEDLE"}))
        .unwrap();
    assert_eq!(weak["data"]["files"], json!({}), "{weak}");
    assert!(weak["data"].get("weak_files").is_none(), "{weak}");
    assert_eq!(weak["data"]["status"], "incomplete", "{weak}");
}

#[test]
fn diagnostic_rename_safety_never_infers_bindings_from_syntax_ratio() {
    let env = build_env();
    let r = env.call("impact", json!({"analysis":"rename_safety", "ref":"target.py::target#function", "new_name":"unused_name"})).unwrap();
    assert!(r["data"]["safe"].is_null(), "{r}");
    assert_eq!(r["data"]["status"], "undecided", "{r}");
    assert_eq!(r["_meta"]["confidence"], "partial", "{r}");
}

#[test]
fn diagnostic_cli_preindexed_service_refreshes_without_safe_stale_reads() {
    let env = build_env_with_preindex(true);
    let args = json!({"refs":["target.py::target#function"]});
    let initial = env.call("read", args.clone()).unwrap();
    assert!(initial.to_string().contains("return 1"), "{initial}");
    fs::write(env._repo.join("target.py"), "def target():\n    return 2\n").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let r = env.call("read", args.clone()).unwrap();
        if r.to_string().contains("return 2") {
            break;
        }
        assert_ne!(
            r["_meta"]["confidence"], "safe",
            "stale response mislabeled safe: {r}"
        );
        assert!(
            r["warnings"].as_array().is_some_and(|w| !w.is_empty()),
            "stale response lacks warning: {r}"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "refresh did not converge: {r}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn diagnostic_index_scope_and_failed_reads_are_explicit() {
    let env = build_env();
    // A real unsupported extension stays outside the index, even when it exists.
    fs::write(env._repo.join("program.rays"), "module Program\n").unwrap();
    for kind in ["imports", "importers"] {
        let r = env
            .call("references", json!({"kind":kind,"path":"program.rays"}))
            .unwrap();
        assert_eq!(r["ok"], false, "{r}");
        assert!(r.to_string().contains("FILE_NOT_INDEXED"), "{r}");
        assert_ne!(r["_meta"]["confidence"], "safe", "{r}");
    }
    let r = env
        .call(
            "read",
            json!({"refs":["target.py::target#function", "program.rays::missing#function"]}),
        )
        .unwrap();
    assert_eq!(r["data"]["items"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["data"]["errors"].as_array().unwrap().len(), 1, "{r}");
    assert_ne!(r["_meta"]["confidence"], "safe", "{r}");
    assert!(r["warnings"].to_string().contains("PARTIAL_BATCH"), "{r}");
    let r = env.call("outline", json!({"view":"repo"})).unwrap();
    assert_eq!(r["data"]["coverage"]["scope"], "indexed_files_only", "{r}");
    assert_eq!(
        r["data"]["coverage"]["repository_coverage_complete"], false,
        "{r}"
    );
    assert!(r["data"]["coverage"]["omitted_file_count"].is_null(), "{r}");
    assert!(
        r["warnings"].to_string().contains("INDEX_SCOPE_ONLY"),
        "{r}"
    );
    assert_eq!(r["_meta"]["confidence"], "partial", "{r}");
}

#[test]
fn diagnostic_test_gaps_describes_static_proxy_not_test_absence() {
    let env = build_env();
    let dead = env.call("health", json!({"analysis":"dead_code"})).unwrap();
    assert_eq!(
        dead["_meta"]["confidence"], "heuristic",
        "coverage annotation upgraded evidence: {dead}"
    );
    assert!(
        dead["warnings"].to_string().contains("INDEX_SCOPE_ONLY"),
        "{dead}"
    );
    let r = env.call("health", json!({"analysis":"test_gaps"})).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(
        r["data"]["evidence"]["basis"], "heuristic_test_file_dependency_graph",
        "{r}"
    );
    assert_eq!(
        r["data"]["evidence"]["executed_test_coverage"], false,
        "{r}"
    );
    assert_eq!(
        r["data"]["evidence"]["total_untested_functions_is_proxy"], true,
        "{r}"
    );
    assert!(
        r["data"]["coverage"]["index_file_count"].as_u64().unwrap() > 0,
        "{r}"
    );
    assert_eq!(r["_meta"]["confidence"], "partial", "{r}");
}

#[test]
fn diagnostic_importer_target_needs_no_outgoing_extractor() {
    let env = build_env();
    let r = env
        .call("references", json!({"kind":"imports","path":"theme.css"}))
        .unwrap();
    assert_eq!(r["ok"], false, "{r}");
    assert!(
        r.to_string().contains("IMPORT_EXTRACTION_UNSUPPORTED"),
        "{r}"
    );
    let r = env
        .call("references", json!({"kind":"importers","path":"theme.css"}))
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert!(
        r["data"]["importers"][""]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "ui.ts"),
        "{r}"
    );
    assert_eq!(r["_meta"]["confidence"], "partial", "{r}");
}

#[test]
fn diagnostic_import_resolution_guesses_stay_out_of_resolved_and_strict_graphs() {
    let env = build_env();
    let outgoing = env
        .call("references", json!({"kind":"imports","path":"main.go"}))
        .unwrap();
    assert_eq!(outgoing["ok"], true, "{outgoing}");
    assert_eq!(outgoing["data"]["imports"], json!({}), "{outgoing}");
    assert_eq!(
        outgoing["data"]["candidate_imports"],
        json!({"httpx": ["errors.go"]}),
        "{outgoing}"
    );
    assert_eq!(outgoing["_meta"]["confidence"], "partial", "{outgoing}");
    let capped = env
        .call(
            "references",
            json!({"kind":"imports","path":"mix.ts","limit":1}),
        )
        .unwrap();
    assert_eq!(
        capped["data"]["imports"],
        json!({"": ["ui.ts"]}),
        "{capped}"
    );
    assert!(
        capped["data"].get("candidate_imports").is_none(),
        "{capped}"
    );
    assert_eq!(capped["data"]["total_candidate_imports"], 1, "{capped}");
    assert_eq!(capped["data"]["truncated"], true, "{capped}");
    assert_eq!(capped["warnings"][0], "TRUNCATED", "{capped}");
    let incoming = env
        .call(
            "references",
            json!({"kind":"importers","path":"httpx/errors.go"}),
        )
        .unwrap();
    assert_eq!(incoming["data"]["importers"], json!({}), "{incoming}");
    assert!(
        incoming["data"]["candidate_usage_importers"][""]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "main.go"),
        "{incoming}"
    );
    let config = AppConfig::new(env._ws.path().join("idx"));
    let sid = symslice_engine::repo_id::normalize_repo_id(&env._repo);
    let store = symslice_storage::storage::IndexStore::open_existing(config.repo_db_path(&sid))
        .unwrap()
        .unwrap();
    assert!(
        !store
            .dependency_graph_strict()
            .unwrap()
            .get("main.go")
            .is_some_and(|targets| targets.iter().any(|path| path == "httpx/errors.go"))
    );
}

#[test]
fn diagnostic_ingest_phase_logging_is_opt_in_and_omits_source_text() {
    let workspace = tempdir().unwrap();
    let repo = workspace.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("probe.rs"),
        "pub fn private_source_marker() -> i32 { 7 }\n",
    )
    .unwrap();
    for (enabled, log_level) in [(false, "debug"), (true, "info"), (true, "debug")] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_symslice-mcp"))
            .env(
                "SYMSLICE_INDEX_DIR",
                workspace
                    .path()
                    .join(format!("index-{enabled}-{log_level}")),
            )
            .env(
                "SYMSLICE_INGEST_DIAGNOSTICS",
                if enabled { "1" } else { "0" },
            )
            .env("RUST_LOG", log_level)
            .args([
                "--log-format",
                "json",
                "ingest",
                repo.to_str().unwrap(),
                "--domains",
                "code",
                "--full",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events: Vec<Value> = String::from_utf8(output.stderr)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|event| {
                event["fields"]["message"] == "ingest diagnostic"
                    || event["fields"]["message"] == "SCM ingest diagnostic"
            })
            .collect();
        if !enabled || log_level != "debug" {
            assert!(events.is_empty());
            continue;
        }
        assert!(events.iter().all(|event| event["level"] == "DEBUG"));
        for phase in [
            "extraction",
            "dependency_graph",
            "reachability",
            "vectors",
            "store",
            "dispatch_roots",
            "extract_file",
            "scm_parse",
            "scm_capture",
            "scm_dedupe",
            "scm_docs",
            "scm_finalize",
            "scm_postprocess",
            "scm_injections",
        ] {
            for suffix in ["start", "end"] {
                assert!(
                    events
                        .iter()
                        .any(|event| event["fields"]["phase"] == format!("{phase}_{suffix}")),
                    "{events:?}"
                );
            }
        }
        assert!(
            events
                .iter()
                .any(|event| event["fields"]["symbols"].as_u64().unwrap_or(0) > 0)
        );
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("private_source_marker")
        );
    }
}

#[test]
fn diagnostic_json_key_outline_ids_round_trip_reads() {
    let env = build_env();
    let outline = env
        .call("outline", json!({"view":"file","path":"keys.json"}))
        .unwrap();
    assert_eq!(outline["ok"], true, "{outline}");
    let symbols = outline["data"]["symbols"].as_array().unwrap();
    assert_eq!(symbols.len(), 5, "{outline}");
    let mut refs = Vec::new();
    for name in ["plain", "quote\"key", "slash\\key", "", "β"] {
        // Rows are [line, end_line, ref after "path::", signature].
        let tail = format!("{name}#constant");
        let matches: Vec<_> = symbols
            .iter()
            .filter(|symbol| symbol[2] == tail.as_str())
            .collect();
        assert_eq!(matches.len(), 1, "{outline}");
        refs.push(format!("keys.json::{tail}"));
    }
    let read = env.call("read", json!({"refs":refs})).unwrap();
    assert_eq!(read["ok"], true, "{read}");
    assert!(read["data"]["errors"].is_null(), "{read}");
    let items = read["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 5, "{read}");
    let actual: std::collections::BTreeSet<_> = items
        .iter()
        .map(|item| {
            let pair: serde_json::Map<String, Value> =
                serde_json::from_str(&format!("{{{}}}", item["text"].as_str().unwrap())).unwrap();
            assert_eq!(pair.len(), 1);
            pair.into_iter().next().unwrap().0
        })
        .collect();
    assert_eq!(
        actual,
        ["plain", "quote\"key", "slash\\key", "", "β"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
}

#[test]
fn diagnostic_stamp_change_removes_deleted_paths_and_regrades_old_guesses() {
    use symslice_core::symbols::FactQuality;
    use symslice_engine::indexing::{Indexer, code_index::index_workspace};
    use symslice_storage::storage::IndexStore;
    let workspace = tempdir().unwrap();
    let repo = workspace.path().join("repo");
    fs::create_dir_all(repo.join("httpx")).unwrap();
    fs::write(repo.join("main.go"), "package main\nimport \"errors\"\n").unwrap();
    fs::write(
        repo.join("httpx/errors.go"),
        "package httpx\nfunc LocalError() {}\n",
    )
    .unwrap();
    fs::write(repo.join("gone.go"), "package main\nfunc Gone() {}\n").unwrap();
    let config = AppConfig::new(workspace.path().join("index"));
    config.ensure_layout().unwrap();
    let indexer = std::sync::Arc::new(Indexer::new());
    let first = index_workspace(&config, &repo, &indexer).unwrap();
    let database = config.repo_db_path(&first.summary.repo);
    let store = IndexStore::open_existing(database.clone())
        .unwrap()
        .unwrap();
    {
        let connection = symslice_storage::db::open_rw(&database).unwrap();
        connection
            .execute(
                "UPDATE repo_info SET extractor_version = 'old-resolution-semantics'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE dependency_edges SET import_fact_quality = ?1",
                [FactQuality::BaselineStructural.as_str()],
            )
            .unwrap();
    }
    assert!(
        store.dependency_graph_strict().unwrap()["main.go"]
            .contains(&"httpx/errors.go".to_string())
    );
    fs::remove_file(repo.join("gone.go")).unwrap();
    let refreshed = index_workspace(&config, &repo, &indexer).unwrap();
    assert_eq!(refreshed.delta.files_removed, 1);
    assert!(!store.file_exists("gone.go").unwrap());
    assert!(
        store
            .symbol_record("gone.go::Gone#function")
            .unwrap()
            .is_none()
    );
    assert!(
        !store.dependency_graph_strict().unwrap()["main.go"]
            .contains(&"httpx/errors.go".to_string())
    );
    assert!(
        store.dependency_graph_with_import_quality().unwrap()["main.go"]
            .contains(&("httpx/errors.go".to_string(), FactQuality::Heuristic))
    );
    assert_eq!(
        store.stored_extractor_version().unwrap(),
        indexer.version_stamp()
    );
}

#[test]
fn diagnostic_dart_and_ocaml_public_symbol_reads_include_complete_spans() {
    let env = build_env();
    for (path, name, body) in [
        ("convert.dart", "rgb", "return [xyz[0] + 1];"),
        ("sample.ml", "inc", "x + 1"),
        ("sample.mli", "inc", "int -> int"),
    ] {
        let outline = env
            .call("outline", json!({"view":"file","path":path}))
            .unwrap();
        assert_eq!(outline["ok"], true, "{outline}");
        let tail = format!("{name}#function");
        let symbols: Vec<_> = outline["data"]["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|symbol| {
                symbol[2]
                    .as_str()
                    .is_some_and(|t| t == tail || t.ends_with(&format!(".{tail}")))
            })
            .collect();
        assert_eq!(symbols.len(), 1, "{outline}");
        let id = format!("{path}::{}", symbols[0][2].as_str().unwrap());
        let r = env
            .call("read", json!({"refs":[format!("id:{id}")]}))
            .unwrap();
        assert_eq!(r["ok"], true, "{r}");
        assert!(
            r["data"]["errors"].is_null()
                || r["data"]["errors"].as_array().is_some_and(Vec::is_empty),
            "{r}"
        );
        assert!(r["data"]["items"].to_string().contains(body), "{r}");
    }
}

// ── Reference records ───────────────────────────────────────────────────────

fn reference_env() -> ProbeEnv {
    let many = format!("from .pinger import ping\n{}", "ping()\n".repeat(4_100));
    let files: Vec<(&str, &str)> = vec![
        ("refs/__init__.py", ""),
        (
            "refs/alpha.py",
            "def helper():\n    return 1\n\ndef same_file_caller():\n    return helper()\n",
        ),
        ("refs/beta.py", "def helper():\n    return 2\n"),
        (
            "refs/use_alpha.py",
            "from .alpha import helper\n\ndef run():\n    return helper()\n",
        ),
        (
            "refs/use_beta.py",
            "from .beta import helper\n\ndef run():\n    return helper()\n",
        ),
        (
            "refs/alias.py",
            "from .alpha import helper as assist\n\ndef run():\n    return assist()\n",
        ),
        (
            "refs/shadow.py",
            "from .alpha import helper\n\ndef run(helper):\n    return helper\n\ndef local():\n    helper = 3\n    return helper\n",
        ),
        ("refs/text.py", "# helper()\nNOTE = 'helper'\n"),
        (
            "refs/shapes.py",
            "class Circle:\n    def area(self):\n        return self.scale()\n    def scale(self):\n        return 1\n\nclass Square:\n    def scale(self):\n        return 2\n\ndef measure(shape):\n    return shape.scale()\n",
        ),
        ("refs/pinger.py", "def ping():\n    pass\n"),
        ("refs/many.py", many.leak()),
    ];
    build_env_from(false, &files)
}

#[test]
fn references_resolve_unqualified_go_calls_within_the_declared_package() {
    let env = build_env_from(
        false,
        &[
            ("go.mod", "module example.test/sample\n\ngo 1.24\n"),
            ("target.go", "package sample\nfunc Target() {}\n"),
            ("caller.go", "package sample\nfunc Caller() { Target() }\n"),
            (
                "caller_test.go",
                "package sample_test\nfunc Caller() { Target() }\n",
            ),
            (
                "sub/caller.go",
                "package sample\nfunc Caller() { Target() }\n",
            ),
            (
                "shadow.go",
                "package sample\nfunc Shadow(other, Target func()) { Target() }\n",
            ),
        ],
    );
    let r = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"target.go::Target#function"}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&r, "files"),
        owned(&[("caller.go", 2)]),
        "{r}"
    );
}

#[test]
fn references_distinguish_annotated_methods_from_module_functions() {
    let env = build_env_from(
        false,
        &[
            ("pkg/__init__.py", ""),
            (
                "pkg/model.py",
                "def target():\n    pass\n\nclass Shape:\n    def target(self):\n        pass\n",
            ),
            (
                "pkg/caller.py",
                "from .model import Shape as S\ndef caller(x: S):\n    x.target()\n",
            ),
        ],
    );
    let method = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"pkg/model.py::Shape.target#method"}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&method, "files"),
        owned(&[("pkg/caller.py", 3)]),
        "{method}"
    );
    let function = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"pkg/model.py::target#function"}),
        )
        .unwrap();
    assert!(reference_rows(&function, "files").is_empty(), "{function}");
}

#[test]
fn references_follow_python_c3_and_stop_at_unknown_bases() {
    let env = build_env_from(
        false,
        &[
            ("pkg/__init__.py", ""),
            (
                "pkg/models/__init__.py",
                "from .root import *\nfrom .branch import *\n",
            ),
            (
                "pkg/models/root.py",
                "class Root:\n    def render(self):\n        return 0\n",
            ),
            (
                "pkg/models/branch.py",
                "from .root import Root\nclass Left(Root):\n    pass\nclass Right(Root):\n    def render(self):\n        return 1\n",
            ),
            (
                "pkg/client.py",
                "from . import models\nfrom .models.branch import Right as R\nclass Diamond(models.Left, R):\n    @classmethod\n    def via_class(cls):\n        return cls.render()\n    def via_self(self):\n        return self.render()\n    def via_super(self):\n        return super().render()\n\ndef via_type(value: Diamond):\n    return value.render()\n\ndef via_constructor():\n    instance = Diamond()\n    return instance.render()\n",
            ),
            (
                "pkg/unknown.py",
                "from external import Unknown\nfrom .models.branch import Right\nclass Mixed(Unknown, Right):\n    def go(self):\n        return super().render()\n\ndef maybe_rebound(value, condition):\n    if condition:\n        value = Right()\n        return value.render()\n    return value.render()\n",
            ),
        ],
    );
    let right = env.call("references", json!({"kind":"symbol", "ref":"pkg/models/branch.py::Right.render#method", "include_weak":true})).unwrap();
    assert_eq!(
        reference_rows(&right, "files"),
        owned(&[
            ("pkg/client.py", 6),
            ("pkg/client.py", 8),
            ("pkg/client.py", 10),
            ("pkg/client.py", 13),
            ("pkg/client.py", 17),
            ("pkg/unknown.py", 10)
        ]),
        "{right}"
    );
    assert!(
        reference_rows(&right, "ambiguous").contains(&("pkg/unknown.py".to_owned(), 5)),
        "{right}"
    );
    assert!(
        reference_rows(&right, "ambiguous").contains(&("pkg/unknown.py".to_owned(), 11)),
        "{right}"
    );
    let root = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"pkg/models/root.py::Root.render#method"}),
        )
        .unwrap();
    assert!(reference_rows(&root, "files").is_empty(), "{root}");
    assert_eq!(
        root["data"]["overrides"]["pkg/models/branch.py"][0][4],
        "Right.render"
    );
    let rows = right["data"]["files"]["pkg/client.py"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row[0] == 10 && row[4] == "via super() in Diamond(Right)"),
        "{right}"
    );
}

#[test]
fn references_bind_python_loop_only_when_all_classes_inherit_one_method() {
    let env = build_env_from(
        false,
        &[(
            "app.py",
            "class Base:\n    def run(self):\n        pass\nclass A(Base):\n    pass\nclass B(Base):\n    pass\nclass C(Base):\n    def run(self):\n        pass\ndef example():\n    for value, expected in ((A(), 1), (B(), 2)):\n        value.run()\n    for value, expected in ((A(), 1), (C(), 2)):\n        value.run()\n",
        )],
    );
    let response = env.call("references", json!({"ref":"app.py:2"})).unwrap();
    assert_eq!(
        reference_rows(&response, "files"),
        owned(&[("app.py", 13)]),
        "{response}"
    );
}

/// (file, line) of grouped reference rows, definitions excluded.
fn reference_rows(r: &Value, key: &str) -> Vec<(String, u64)> {
    let mut rows = Vec::new();
    for (file, list) in r["data"][key].as_object().into_iter().flatten() {
        for row in list.as_array().unwrap() {
            if row[2] != "def" {
                rows.push((file.clone(), row[0].as_u64().unwrap()));
            }
        }
    }
    rows.sort();
    rows
}

fn owned(rows: &[(&str, u64)]) -> Vec<(String, u64)> {
    rows.iter().map(|(f, l)| (f.to_string(), *l)).collect()
}

#[test]
fn references_resolve_homonyms_aliases_shadowing_and_same_file_callers() {
    let env = reference_env();
    let r = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"refs/alpha.py::helper#function", "include_weak":true}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&r, "files"),
        owned(&[
            ("refs/alias.py", 1),
            ("refs/alias.py", 4),
            ("refs/alpha.py", 5),
            ("refs/shadow.py", 1),
            ("refs/use_alpha.py", 1),
            ("refs/use_alpha.py", 4),
        ]),
        "{r}"
    );
    assert!(r["data"].get("ambiguous").is_none(), "{r}");
    assert!(r["data"]["weak"].get("refs/text.py").is_none(), "{r}");
    let residual = &r["data"]["text_matches"]["residual"];
    assert_eq!(
        residual["refs/text.py"][0],
        json!([1, "# helper() [comment]"])
    );
    assert_eq!(
        residual["refs/beta.py"][0],
        json!([1, "def helper(): [definition]"])
    );
}

#[test]
fn references_label_unresolved_receivers_ambiguous() {
    let env = reference_env();
    let r = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"refs/shapes.py::Circle.scale#method"}),
        )
        .unwrap();
    assert_eq!(
        reference_rows(&r, "files"),
        owned(&[("refs/shapes.py", 3)]),
        "{r}"
    );
    assert_eq!(r["data"]["ambiguous_count"], 1, "{r}");
    assert_eq!(
        reference_rows(&r, "ambiguous"),
        owned(&[("refs/shapes.py", 12)]),
        "{r}"
    );
    let square = env
        .call(
            "references",
            json!({"kind":"symbol", "ref":"refs/shapes.py::Square.scale#method"}),
        )
        .unwrap();
    assert!(reference_rows(&square, "files").is_empty(), "{square}");

    let impact = env
        .call(
            "impact",
            json!({"ref":"refs/shapes.py::Circle.scale#method"}),
        )
        .unwrap();
    assert_eq!(impact["data"]["ambiguous_count"], 1, "{impact}");
    assert_eq!(
        reference_rows(&impact, "sites"),
        owned(&[("refs/shapes.py", 3)]),
        "{impact}"
    );
    let expanded = env
        .call("impact", impact["data"]["follow_up"]["args"].clone())
        .unwrap();
    assert_eq!(
        reference_rows(&expanded, "ambiguous_sites"),
        owned(&[("refs/shapes.py", 12)]),
        "{expanded}"
    );
}

#[test]
fn impact_counts_every_reference_without_a_row_cap() {
    let env = reference_env();
    let r = env
        .call(
            "impact",
            json!({"analysis":"rename_safety", "ref":"refs/pinger.py::ping#function", "new_name":"pong"}),
        )
        .unwrap();
    assert_eq!(r["data"]["references"], 4_101, "{r}");
    let r = env
        .call(
            "impact",
            json!({"analysis":"blast_radius", "ref":"refs/alpha.py::helper#function"}),
        )
        .unwrap();
    assert_eq!(
        r["data"]["files"]["refs"],
        json!(["alias.py", "alpha.py", "shadow.py", "use_alpha.py"]),
        "{r}"
    );
}
