//! CUTPLAN adapter handlers — the 6-tool MCP surface.
//!
//! Each adapter parses the new arg shape, resolves an implicit source_id from
//! the cwd when omitted, translates to the underlying handler's argument
//! shape, calls the existing handler, then post-processes the response to
//! enforce the frozen envelope and the 8 reliability invariants.

mod live;
mod search_output;
#[cfg(test)]
mod search_tests;
pub(in crate::service) use live::dispatch_live;

use serde::Deserialize;
use serde_json::{Value, json};
use symslice_storage::storage::IndexStore;

use crate::repo_id::normalize_repo_id;
use crate::service::CodeService;
use crate::service::helpers::{ToolError, ToolErrorCategory, add_graph_coverage};
use crate::service::savings::MetaBuilder;

// ── Arg structs ─────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    #[serde(default)]
    pub per_file_limit: Option<usize>,
    pub query: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub fuzzy: Option<bool>,
    pub exact_names: Option<bool>,
    pub identifier_matching: Option<bool>,
    pub nl_ranking: Option<bool>,
    pub literal_text: Option<bool>,
    pub trace_frames: Option<bool>,
    pub score_gap: Option<bool>,
    pub compact: Option<bool>,
    pub diagnostics: Option<bool>,
    pub with_neighbors: Option<bool>,
    pub include_body: Option<bool>,
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct OutlineArgs {
    pub view: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct ReadArgs {
    pub refs: Vec<String>,
    #[serde(default)]
    pub context_lines: Option<i64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub full: Option<bool>,
    #[serde(default)]
    pub with_neighbors: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ReferencesArgs {
    pub kind: String,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub include_weak: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ImpactArgs {
    pub analysis: String,
    pub r#ref: String,
    #[serde(default)]
    pub new_name: Option<String>,
    pub include_weak: Option<bool>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct HealthArgs {
    pub analysis: String,
    #[serde(default)]
    pub fresh: bool,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub top_n: Option<usize>,
    #[serde(default)]
    pub min_confidence: Option<f64>,
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

// ── Source resolution (P1.3) ────────────────────────────────────────────────

/// A stdio session fixes the root before dispatch. Direct engine callers
/// still get synchronous indexing and the real store-open error.
fn resolve_implicit_source_id(svc: &CodeService) -> Result<(String, String), ToolError> {
    let (root, managed) = svc.workspace_root()?;
    let source_id = normalize_repo_id(&root);
    let path = root.to_string_lossy().into_owned();
    if !managed {
        svc.ensure_repo_store(&source_id, Some(&path))?;
    }
    Ok((source_id, path))
}

// ── Envelope normalization (P3) ─────────────────────────────────────────────

/// Strip non-frozen `_meta` keys. Keeps only `confidence`, `timing_ms`,
/// `tokens_saved`. Drops verbose echo fields, `actionable_next`, and any
/// `*_effective` re-narration.
fn freeze_envelope(value: &mut Value) {
    let Value::Object(body) = value else {
        return;
    };
    if let Some(Value::Object(meta)) = body.get_mut("_meta") {
        meta.retain(|k, _| {
            matches!(
                k.as_str(),
                "confidence" | "timing_ms" | "tokens_saved" | "error_category"
            )
        });
    }
    body.remove("session");
    body.remove("actionable_next");
}

// ── search adapter ──────────────────────────────────────────────────────────

pub(super) fn markdown_scope(scope: Option<&str>) -> bool {
    scope.is_some_and(|scope| {
        let scope = scope.to_ascii_lowercase();
        scope.ends_with(".md") || scope.ends_with(".markdown")
    })
}

impl CodeService {
    pub(in crate::service) fn cutplan_search(&self, v: Value) -> anyhow::Result<Value> {
        let started = std::time::Instant::now();
        let args: SearchArgs = match serde_json::from_value(v.clone()) {
            Ok(a) => a,
            Err(e) => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("invalid search args: {e}"),
                        json!({}),
                    ),
                );
            }
        };

        let (sid, path) = match resolve_implicit_source_id(self) {
            Ok(p) => p,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };

        let mode = args.mode.as_deref().unwrap_or("keyword");
        // P2.5: nl mode defaults to code-only. Markdown only enters via scope.
        let scope_is_markdown = markdown_scope(args.scope.as_deref());
        let (query_mode, domain, unit_kinds): (&str, &str, Option<Vec<&str>>) = match mode {
            "regex" => ("regex", "code", None),
            "nl" => (
                "natural_language",
                if scope_is_markdown { "docs" } else { "code" },
                None,
            ),
            _ => (
                "keyword",
                if scope_is_markdown { "docs" } else { "code" },
                if scope_is_markdown {
                    Some(vec!["section"])
                } else {
                    None
                },
            ),
        };

        // Translate scope glob → file_pattern when it contains '/' or '*',
        // else use as plain prefix scope.
        let mut translated = json!({
            "source_id": sid,
            "query": args.query,
            "query_mode": query_mode,
            "domain": domain,
            "limit": search_output::SEARCH_RESULT_CAP,
            "fuzzy": args.fuzzy.unwrap_or(false),
            "exact_names": args.exact_names.unwrap_or(true),
            "identifier_matching": args.identifier_matching.unwrap_or(true),
            "nl_ranking": args.nl_ranking.unwrap_or(false),
            "literal_text": args.literal_text.unwrap_or(true),
            "trace_frames": args.trace_frames.unwrap_or(true),
            "search_neighbors": args.with_neighbors.unwrap_or(false),
            "search_generation": true,
        });
        if let Some(uk) = unit_kinds {
            translated["unit_kinds"] = json!(uk);
        }
        if let Some(scope) = args.scope.as_deref() {
            if scope.contains('*') || scope.contains('?') {
                translated["file_pattern"] = json!(scope);
            } else {
                translated["scope"] = json!(scope);
            }
        }
        if let Some(cap) = args.per_file_limit {
            translated["per_file_limit"] = json!(cap);
        }
        let mut result = self.search_catalog(translated)?;
        let indexed_declaration = result
            .as_object_mut()
            .and_then(|body| body.remove("_indexed_declaration"))
            .is_some();
        if scope_is_markdown && result["error"]["code"] == "NOT_INDEXED" {
            result = json!({"ok":true,"data":{"items":[]},"live":true,"warnings":[]});
            live::extend_search(self, std::path::Path::new(&path), &args, &mut result)?;
        } else if query_mode == "keyword"
            && result["ok"] == true
            && !indexed_declaration
            && !args.query.trim().is_empty()
            && !result["data"]["items"]
                .as_array()
                .is_some_and(|hits| hits.iter().any(|hit| hit["match_type"] == "exact"))
        {
            live::extend_search(self, std::path::Path::new(&path), &args, &mut result)?;
        }
        if args.include_body == Some(true)
            && let Some(hit) = result["data"]["items"]
                .as_array_mut()
                .and_then(|hits| hits.first_mut())
            && hit["ref"]["id"]
                .as_str()
                .is_some_and(|id| id.contains("::") && id.contains('#'))
            && let Ok(store) = self.open_repo_store(&sid)
            && let Ok(symbol) =
                self.retrieve_symbol(&store, hit["ref"]["id"].as_str().unwrap(), true, 0)
        {
            let end = symbol
                .source
                .floor_char_boundary(symbol.source.len().min(1600));
            hit["body"] = json!(&symbol.source[..end]);
        }
        freeze_envelope(&mut result);
        // P2.6: fuzzy hits already merge into items[] in the underlying
        // handler when `fuzzy=true`, but defensive: if a side-channel
        // `data.fuzzy` lane is present, fold it in and drop the lane.
        if let Value::Object(ref mut body) = result
            && let Some(Value::Object(data)) = body.get_mut("data")
            && let Some(fuzzy_lane) = data.remove("fuzzy")
            && let Some(Value::Array(items)) = data.get_mut("items")
            && let Some(arr) = fuzzy_lane.as_array()
        {
            for hit in arr {
                let mut tagged = hit.clone();
                if let Some(o) = tagged.as_object_mut() {
                    o.insert("match_type".to_string(), json!("fuzzy"));
                }
                items.push(tagged);
            }
        }
        if args.diagnostics.unwrap_or(false) {
            result["_meta"]["timing_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
        }
        Ok(search_output::render(result, &args, v))
    }

    // ── outline adapter ────────────────────────────────────────────────────

    pub(in crate::service) fn cutplan_outline(&self, v: Value) -> anyhow::Result<Value> {
        let args: OutlineArgs = match serde_json::from_value(v) {
            Ok(a) => a,
            Err(e) => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("invalid outline args: {e}"),
                        json!({}),
                    ),
                );
            }
        };

        let (sid, _) = match resolve_implicit_source_id(self) {
            Ok(p) => p,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };

        let view = match args.view.as_str() {
            "file" => "file_outline",
            "repo" => "repo_outline",
            other => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("outline view must be 'file' or 'repo', got '{other}'"),
                        json!({ "view": other }),
                    ),
                );
            }
        };

        let mut translated = json!({ "source_id": sid, "view": view });
        if let Some(p) = args.path {
            translated["file_path"] = json!(p);
        }
        if let Some(ps) = args.paths {
            translated["file_paths"] = json!(ps);
        }
        if let Some(t) = args.max_tokens {
            translated["max_tokens"] = json!(t);
        }

        let mut result = self.inspect_structure(translated)?;
        if args.view == "repo" {
            self.annotate_indexed_scope(&sid, &mut result);
        }
        freeze_envelope(&mut result);
        Ok(result)
    }

    // ── read adapter ───────────────────────────────────────────────────────

    pub(in crate::service) fn cutplan_read(&self, v: Value) -> anyhow::Result<Value> {
        let args: ReadArgs = match serde_json::from_value(v) {
            Ok(a) => a,
            Err(e) => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("invalid read args: {e}"),
                        json!({}),
                    ),
                );
            }
        };

        let (sid, _) = match resolve_implicit_source_id(self) {
            Ok(p) => p,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };

        // Translate string refs into the legacy form. Support these patterns:
        //   "path:N-M", "path:N", "path::Name#kind", "id:<stable_id>",
        //   "section:path::heading"
        let object_refs = args
            .refs
            .iter()
            .map(|reference| {
                let mut parsed = checked_read_ref(reference, args.context_lines)?;
                parsed["requested_ref"] = json!(reference);
                Ok::<_, ToolError>(parsed)
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mut translated = json!({
            "source_id": sid,
            "refs": object_refs,
            "verify": true,
            "preview_large_symbols": args.max_tokens.is_none() && !args.full.unwrap_or(false),
        });
        if let Some(c) = args.context_lines {
            translated["context_lines"] = json!(c);
        }
        if let Some(t) = args.max_tokens {
            translated["max_tokens"] = json!(t);
        }

        let mut result = self.read_content(translated)?;

        // P2.7: with_neighbors=true — append structural neighbors via the
        // import + reference graph, no string-match. Implemented as a thin
        // sweep that calls inspect_graph for each symbol ref's host file.
        if args.with_neighbors.unwrap_or(false) {
            self.attach_structural_neighbors(&mut result, &args.refs);
        }

        freeze_envelope(&mut result);
        // Ensure whole-file read confidence semantics (P3 + plan §3 read
        // contract): downgrade overall to "partial" when a ref is a bare path
        // with no slice or symbol, so callers know to outline first.
        let any_full_file = args.refs.iter().any(|r| !r.contains(':'));
        if any_full_file && let Value::Object(ref mut body) = result {
            if let Some(Value::Object(meta)) = body.get_mut("_meta") {
                meta.insert("confidence".to_string(), json!("partial"));
            }
            if let Some(Value::Array(warnings)) = body.get_mut("warnings") {
                warnings.push(json!({
                    "code": "OUTLINE_FIRST",
                    "message": "whole-file read — call outline view=file path=… first then read specific symbols.",
                }));
            }
        }
        Ok(result)
    }

    /// Tier 3.2: append structural neighbors (import + reference graph) for
    /// `read` requests with `with_neighbors=true`. Dispatches by ref form so
    /// symbol and range refs no longer silently no-op:
    /// - `path::Name#kind` / `id:<sid>` → file imports + symbol references
    /// - `path:N-M` / `path:N` / `path` → file imports
    /// - `section:…` → no neighbors (documented in `tools.json`)
    fn attach_structural_neighbors(&self, response: &mut Value, refs: &[String]) {
        let Value::Object(body) = response else {
            return;
        };
        let Some(Value::Object(data)) = body.get_mut("data") else {
            return;
        };

        let mut neighbors: Vec<Value> = Vec::new();
        let mut seen_paths: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
        let mut seen_symbols: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();

        let (sid, _) = match resolve_implicit_source_id(self) {
            Ok(p) => p,
            Err(_) => return,
        };

        for ref_str in refs {
            let parsed = parse_ref_string(ref_str);
            let kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");

            // Determine host file path for imports lookup.
            let host_path = parsed
                .get("path")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .or_else(|| {
                    parsed
                        .get("stable_id")
                        .and_then(Value::as_str)
                        .and_then(|s| s.split("::").next())
                        .map(|s| s.to_string())
                })
                .filter(|p| !p.is_empty());

            // For symbol refs, attach reference-graph neighbors keyed by the
            // bare identifier (last segment of the qualified name).
            if kind == "symbol"
                && let Some(ident) = extract_identifier_from_ref(ref_str)
                && seen_symbols.insert(ident.clone())
                && let Ok(refs_resp) = self.inspect_graph(json!({
                    "source_id": sid,
                    "graph": "find_references",
                    "identifier": ident,
                    "limit": 5,
                }))
                && let Some(items) = refs_resp
                    .pointer("/data/identifier_references")
                    .and_then(Value::as_array)
            {
                for item in items.iter().take(5) {
                    neighbors.push(json!({
                        "kind": "reference",
                        "to_symbol": ident,
                        "from": item,
                    }));
                }
            }

            // Outgoing imports for the host file (skip section refs — there
            // is no host file at the symbol layer for doc sections).
            if kind == "section" {
                continue;
            }
            if let Some(path) = host_path
                && seen_paths.insert(path.clone())
                && let Ok(imp_resp) = self.inspect_graph(json!({
                    "source_id": sid,
                    "graph": "imports",
                    "file_path": path,
                }))
                && let Some(items) = imp_resp.pointer("/data/edges").and_then(Value::as_array)
            {
                for item in items.iter().take(10) {
                    neighbors.push(json!({
                        "kind": "import",
                        "from": path,
                        "to": item,
                    }));
                }
            }
        }

        if !neighbors.is_empty() {
            data.insert("structural_neighbors".to_string(), Value::Array(neighbors));
        }
    }

    // ── references adapter ─────────────────────────────────────────────────

    pub(in crate::service) fn cutplan_references(&self, v: Value) -> anyhow::Result<Value> {
        let mut args: ReferencesArgs = match serde_json::from_value(v) {
            Ok(a) => a,
            Err(e) => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("invalid references args: {e}"),
                        json!({}),
                    ),
                );
            }
        };

        let (sid, _) = match resolve_implicit_source_id(self) {
            Ok(p) => p,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };

        if args.kind == "symbol"
            && let Some(reference) = args.r#ref.as_mut()
            && let Err(error) = self.resolve_declaration_location(&sid, reference)
        {
            return self.error_response(&MetaBuilder::new(0), error);
        }
        let translated = match args.kind.as_str() {
            "symbol" => {
                let Some(ref_str) = args.r#ref.as_deref() else {
                    return self.error_response(
                        &MetaBuilder::new(0),
                        ToolError::new(
                            ToolErrorCategory::InvalidArgument,
                            "INVALID_ARGUMENT",
                            "kind=symbol requires `ref` (string)",
                            json!({}),
                        ),
                    );
                };
                // Extract identifier name from ref string (path::Name#kind or id:<stable>).
                let identifier =
                    extract_identifier_from_ref(ref_str).unwrap_or_else(|| ref_str.to_string());
                let mut t = json!({
                    "source_id": sid,
                    "graph": "find_references",
                    "separate_name_only": true,
                    "residual_all": args.include_weak.unwrap_or(false),
                    "identifier": identifier,
                    "target_id": self.resolve_structured_ref(&sid, ref_str, &identifier).ok().flatten(),
                });
                if let Some(s) = args.scope.as_deref() {
                    t["scope"] = json!(s);
                }
                if let Some(l) = args.limit {
                    t["limit"] = json!(l);
                }
                t
            }
            "imports" | "importers" => {
                let Some(ref path) = args.path else {
                    return self.error_response(
                        &MetaBuilder::new(0),
                        ToolError::new(
                            ToolErrorCategory::InvalidArgument,
                            "INVALID_ARGUMENT",
                            format!("kind={} requires `path`", args.kind),
                            json!({}),
                        ),
                    );
                };
                json!({
                    "source_id": sid,
                    "graph": args.kind,
                    "file_path": path,
                    "limit": args.limit.unwrap_or(50),
                    "scope": args.scope,
                })
            }
            other => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("kind must be 'symbol', 'imports', or 'importers', got '{other}'"),
                        json!({ "kind": other }),
                    ),
                );
            }
        };

        let mut result = self.inspect_graph(translated)?;

        // P2.1: rewrite `name` → `identifier` on symbol-reference rows. Move
        // candidate text hits into `weak_hits[]` (opt-in via include_weak).
        if args.kind == "symbol" {
            reshape_references_symbol(
                &mut result,
                args.r#ref.as_deref(),
                args.include_weak.unwrap_or(false),
            );
        }

        freeze_envelope(&mut result);
        Ok(result)
    }

    // ── impact adapter ─────────────────────────────────────────────────────

    pub(in crate::service) fn cutplan_impact(&self, v: Value) -> anyhow::Result<Value> {
        let mut args: ImpactArgs = match serde_json::from_value(v) {
            Ok(a) => a,
            Err(e) => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("invalid impact args: {e}"),
                        json!({}),
                    ),
                );
            }
        };

        let (sid, _) = match resolve_implicit_source_id(self) {
            Ok(p) => p,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };

        if let Err(error) = self.resolve_declaration_location(&sid, &mut args.r#ref) {
            return self.error_response(&MetaBuilder::new(0), error);
        }
        match args.analysis.as_str() {
            // P2.2: blast_radius is symbol-scoped — bypass the legacy
            // file-importer path entirely. Walk symbol references, dedupe
            // by file. Refuse with `unreliable` when the references graph
            // can't produce identifier-syntax candidates.
            "blast_radius" => self.cutplan_impact_blast_radius(&sid, &args),
            "rename_safety" => self.cutplan_impact_rename_safety(&sid, &args),
            other => self.error_response(
                &MetaBuilder::new(0),
                ToolError::new(
                    ToolErrorCategory::InvalidArgument,
                    "INVALID_ARGUMENT",
                    format!("analysis must be 'blast_radius' or 'rename_safety', got '{other}'"),
                    json!({ "analysis": other }),
                ),
            ),
        }
    }

    fn resolve_declaration_location(
        &self,
        sid: &str,
        reference: &mut String,
    ) -> Result<(), ToolError> {
        let Some((path, line)) = declaration_location(reference) else {
            return Ok(());
        };
        let error = |code, reason: &str| {
            ToolError::new(
                if code == "NOT_FOUND" {
                    ToolErrorCategory::NotFound
                } else {
                    ToolErrorCategory::InvalidArgument
                },
                code,
                format!("Declaration at '{reference}': {reason}"),
                json!({"ref":reference}),
            )
        };
        let outline = self
            .open_repo_store(sid)?
            .file_outline(path)
            .map_err(|_| error("NOT_FOUND", "could not read indexed declarations"))?;
        let mut matching = outline
            .iter()
            .filter(|row| row["line"].as_u64() == Some(u64::from(line)))
            .filter_map(|row| row["id"].as_str());
        *reference = match (matching.next(), matching.next()) {
            (Some(id), None) => id.to_owned(),
            (None, _) => {
                return Err(error(
                    "NOT_FOUND",
                    "no indexed declaration starts on this line",
                ));
            }
            _ => {
                return Err(error(
                    "INVALID_ARGUMENT",
                    "multiple declarations start here; pass a symbol ref",
                ));
            }
        };
        Ok(())
    }

    /// Strict-ref check. A structured ref (`path::Name#kind` or
    /// `id:<stable_id>`) names one specific symbol, so it must resolve to an
    /// indexed symbol; a typo'd or deleted path never falls back to a
    /// name-only search. Returns the symbol id, or `None` for a bare
    /// identifier (every definition with the name is a target).
    fn resolve_structured_ref(
        &self,
        sid: &str,
        ref_str: &str,
        identifier: &str,
    ) -> Result<Option<String>, ToolError> {
        let trimmed = ref_str.trim();
        let stable_id = trimmed.strip_prefix("id:").unwrap_or(trimmed);
        let Some((path, name)) = stable_id.split_once("::") else {
            return Ok(None);
        };
        let not_found = |reason: &str| {
            ToolError::new(
                ToolErrorCategory::NotFound,
                "NOT_FOUND",
                format!("ref '{ref_str}' does not resolve to an indexed symbol: {reason}"),
                json!({ "ref": ref_str, "path": path, "identifier": identifier }),
            )
        };
        let store = self.open_repo_store(sid)?;
        if matches!(store.symbol_record(stable_id), Ok(Some(_))) {
            return Ok(Some(stable_id.to_owned()));
        }
        match store.file_exists(path) {
            Ok(true) => {}
            Ok(false) => return Err(not_found("file is not in the index")),
            Err(e) => return Err(not_found(&format!("index lookup failed: {e}"))),
        }
        if name.contains('#') {
            return Err(not_found("no symbol with that name and kind in the file"));
        }
        match store.symbol_id_at_name(path, name) {
            Ok(Some(id)) => Ok(Some(id)),
            Ok(None) => Err(not_found("no symbol with that name in the file")),
            Err(e) => Err(not_found(&format!("index lookup failed: {e}"))),
        }
    }

    /// Reference evidence for an impact ref, refusing unresolved structured refs.
    fn impact_sets(
        &self,
        sid: &str,
        args: &ImpactArgs,
        identifier: &str,
    ) -> anyhow::Result<Result<(super::graph::find_references::ImpactSets, IndexStore), ToolError>>
    {
        let target = match self.resolve_structured_ref(sid, &args.r#ref, identifier) {
            Ok(target) => target,
            Err(e) => return Ok(Err(e)),
        };
        let store = match self.open_repo_store(sid) {
            Ok(store) => store,
            Err(e) => return Ok(Err(e)),
        };
        let site_limit = if args.analysis == "blast_radius" {
            args.limit.unwrap_or(10).min(10)
        } else {
            0
        };
        let sets = super::graph::find_references::impact_sets(
            &store,
            identifier,
            target.as_deref(),
            args.scope.as_deref(),
            site_limit,
            args.include_weak.unwrap_or(false),
        )?;
        Ok(Ok((sets, store)))
    }

    fn cutplan_impact_blast_radius(&self, sid: &str, args: &ImpactArgs) -> anyhow::Result<Value> {
        let identifier = match extract_identifier_from_ref(&args.r#ref) {
            Some(id) => id,
            None => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!(
                            "blast_radius: could not parse identifier from ref '{}'",
                            args.r#ref
                        ),
                        json!({ "ref": args.r#ref }),
                    ),
                );
            }
        };

        let (sets, store) = match self.impact_sets(sid, args, &identifier)? {
            Ok(result) => result,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };
        let mut sorted = sets.resolved;
        let mut ambiguous = sets.ambiguous;
        let mut weak_sorted = sets.lexical;
        // An empty resolved set cannot establish that a change has no impact.
        let confidence = if sorted.is_empty() && !(ambiguous.is_empty() && weak_sorted.is_empty()) {
            "unreliable"
        } else {
            "partial"
        };
        let limit = args
            .limit
            .unwrap_or(crate::service::compact::IMPACT_FILE_CAP);
        let ambiguous_count = ambiguous.len();
        let weak_count = weak_sorted.len();
        let include_weak = args.include_weak.unwrap_or(false);
        let truncated = sorted.len()
            + if include_weak {
                ambiguous_count + weak_count
            } else {
                0
            }
            > limit;
        sorted.truncate(limit);
        ambiguous.truncate(if include_weak {
            (limit - sorted.len()).min(10)
        } else {
            0
        });
        weak_sorted.truncate(if include_weak {
            (limit - sorted.len() - ambiguous.len()).min(10)
        } else {
            0
        });
        let count = sorted.len();

        let mut body = json!({
            "analysis": "blast_radius",
            "status": "incomplete",
            "complete": false,
            "identifier": identifier,
            "symbol_scoped_files": sorted,
            "symbol_scoped_file_count": count,
            "text_matches": sets.text_matches,
        });
        if !sets.resolved_sites.is_empty() {
            body["resolved_sites"] = json!(sets.resolved_sites);
            body["reference_count"] = json!(sets.counts.0);
        }
        if !sets.ambiguous_sites.is_empty() {
            body["ambiguous_sites"] = json!(sets.ambiguous_sites);
        }
        if !sets.overrides.is_empty() {
            body["overrides"] = json!(sets.overrides);
        }
        if sets.counts.1 + sets.counts.2 > 0 {
            body["ambiguous_count"] = json!(sets.counts.1);
            body["weak_count"] = json!(sets.counts.2);
            if !include_weak {
                body["follow_up"] = json!({"tool":"impact","args":{"ref":args.r#ref,"analysis":"blast_radius","include_weak":true,"scope":args.scope,"limit":limit}});
            }
        }
        if !ambiguous.is_empty() {
            body["ambiguous_files"] = json!(ambiguous);
        }
        if !weak_sorted.is_empty() {
            body["weak_files_text_mentions"] = json!(weak_sorted);
        }
        let mut warnings = vec![
            json!({"code": "PARTIAL_REFERENCES", "message": "Files come from resolved syntactic bindings; ambiguous_files and weak_files_text_mentions are unconfirmed name matches."}),
        ];
        if truncated {
            body["truncated"] = json!(true);
            warnings.push(
                json!({"code":"LIMIT_CAPPED","message":format!("Showing at most {limit} files.")}),
            );
        }
        add_graph_coverage(&store, args.scope.as_deref(), true, &mut warnings)?;
        let mut response = self.success_response_with_meta_extra(
            &MetaBuilder::new(0),
            body,
            warnings,
            [("confidence".to_string(), json!(confidence))],
        )?;
        freeze_envelope(&mut response);
        Ok(response)
    }

    fn cutplan_impact_rename_safety(&self, sid: &str, args: &ImpactArgs) -> anyhow::Result<Value> {
        let new_name = match args.new_name.as_deref() {
            Some(n) if !n.is_empty() => n,
            _ => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        "rename_safety requires `new_name`",
                        json!({}),
                    ),
                );
            }
        };
        let identifier = match extract_identifier_from_ref(&args.r#ref) {
            Some(id) => id,
            None => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!(
                            "rename_safety: could not parse identifier from ref '{}'",
                            args.r#ref
                        ),
                        json!({ "ref": args.r#ref }),
                    ),
                );
            }
        };

        let (sets, store) = match self.impact_sets(sid, args, &identifier)? {
            Ok(result) => result,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };
        let identifier_count = sets.counts.0 as u64;
        let ambiguous_count = sets.counts.1 as u64;
        let lexical_count = sets.counts.2 as u64;
        let candidate_count = ambiguous_count + lexical_count;
        // A collision is an existing definition of the new name in a file the
        // rename would touch.
        let mut collision_files: Vec<String> = store
            .symbols_named(new_name)?
            .into_iter()
            .map(|symbol| symbol.file_path)
            .filter(|file| sets.resolved.binary_search(file).is_ok())
            .collect();
        collision_files.dedup();
        let collisions = collision_files.len();

        // Syntax coverage is not binding completeness or rename safety.
        let total = identifier_count + candidate_count;
        let identifier_match_pct = if total == 0 {
            0.0
        } else {
            (identifier_count as f64 / total as f64 * 10000.0).round() / 100.0
        };
        let body = json!({
            "analysis": "rename_safety",
            "identifier": identifier,
            "new_name": new_name,
            "safe": null,
            "status": "undecided",
            "complete": false,
            "identifier_match_pct": identifier_match_pct,
            "scanned_identifier_references": identifier_count,
            "ambiguous_references": ambiguous_count,
            "candidate_text_hits": lexical_count,
            "collision_count_with_new_name": collisions,
            "collision_files": collision_files,
            "text_matches": sets.text_matches,
        });
        let mut warnings = vec![
            json!({"code": "PARTIAL_REFERENCES", "message": "Resolved references come from syntactic bindings (imports, qualifiers, same-file definitions), not type inference; ambiguous and lexical hits are unconfirmed, so rename safety stays undecided."}),
        ];
        add_graph_coverage(&store, args.scope.as_deref(), true, &mut warnings)?;
        let mut response = self.success_response_with_meta_extra(
            &MetaBuilder::new(0),
            body,
            warnings,
            [("confidence".to_string(), json!("partial"))],
        )?;
        freeze_envelope(&mut response);
        Ok(response)
    }

    // ── health adapter ─────────────────────────────────────────────────────

    pub(in crate::service) fn cutplan_health(&self, v: Value) -> anyhow::Result<Value> {
        let args: HealthArgs = match serde_json::from_value(v) {
            Ok(a) => a,
            Err(e) => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("invalid health args: {e}"),
                        json!({}),
                    ),
                );
            }
        };

        let (sid, _) = match resolve_implicit_source_id(self) {
            Ok(p) => p,
            Err(e) => return self.error_response(&MetaBuilder::new(0), e),
        };

        let analysis = match args.analysis.as_str() {
            "quality_signal" | "hotspots" | "dead_code" | "repo_health" | "test_gaps" => {
                &args.analysis
            }
            other => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "INVALID_ARGUMENT",
                        format!("analysis must be 'quality_signal', 'hotspots', 'dead_code', 'repo_health', or 'test_gaps', got '{other}'"),
                        json!({ "analysis": other }),
                    ),
                );
            }
        };

        let mut translated = json!({ "source_id": sid, "analysis": analysis, "fresh": args.fresh });
        if let Some(s) = args.scope {
            translated["scope"] = json!(s);
        }
        if let Some(t) = args.top_n {
            translated["top_n"] = json!(t);
        }
        if let Some(c) = args.min_confidence {
            translated["min_confidence"] = json!(c);
        }
        if let Some(t) = args.include_tests {
            translated["include_tests"] = json!(t);
        }
        if let Some(t) = args.max_tokens {
            translated["max_tokens"] = json!(t);
        }

        let mut result = self.evaluate_quality(translated)?;
        self.annotate_indexed_scope(&sid, &mut result);
        freeze_envelope(&mut result);
        Ok(result)
    }
}

// ── Ref string parsing ──────────────────────────────────────────────────────

/// Parse a string ref into a content-ref object. Recognized forms:
///   "path:N-M"            → { kind: "file", path, start_line: N, end_line: M }
///   "path:N"              → { kind: "file", path, start_line: N, end_line: N }
///   "path:Name"           → { kind: "symbol", path, symbol_name: Name }
///   "path::Name#kind"     → { kind: "symbol", path, stable_id: "path::Name#kind" }
///   "id:<stable_id>"      → { kind: "symbol", stable_id }
///   "section:path::head"  → { kind: "section", stable_id: "section:path::head" }
fn checked_read_ref(reference: &str, context: Option<i64>) -> Result<Value, ToolError> {
    let mut parsed = parse_ref_string(reference);
    let range = parsed["start_line"]
        .as_u64()
        .zip(parsed["end_line"].as_u64());
    let path = parsed["path"].as_str().unwrap_or_default();
    let malformed = parsed["kind"] == "file"
        && path.rsplit_once(':').is_some_and(|(prefix, tail)| {
            // A Windows drive prefix is part of the path, not a range delimiter.
            !(prefix.len() == 1
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && tail.starts_with(['/', '\\']))
        });
    if malformed || range.is_some_and(|(start, end)| start == 0 || end < start) {
        return Err(ToolError::new(
            ToolErrorCategory::InvalidArgument,
            "INVALID_ARGUMENT",
            "Read ranges use path:line or path:start-end with positive, ascending line numbers.",
            json!({"ref":reference}),
        ));
    }
    if let Some((start, end)) = range {
        let context = context.unwrap_or_default().clamp(0, 50) as u64;
        parsed["start_line"] = json!(start.saturating_sub(context).max(1));
        parsed["end_line"] = json!((end + context).min(u64::from(u32::MAX)));
    }
    Ok(parsed)
}

fn parse_ref_string(s: &str) -> Value {
    let trimmed = s.trim();
    if let Some(stable_id) = trimmed.strip_prefix("id:") {
        return json!({ "kind": "symbol", "stable_id": stable_id });
    }
    if let Some(rest) = trimmed.strip_prefix("section:") {
        return json!({ "kind": "section", "stable_id": rest });
    }
    if let Some((path, name)) = single_colon_symbol(trimmed).or_else(|| trimmed.split_once("::"))
        && !path.is_empty()
    {
        // Agents often omit `#kind`; resolve those by name within the file.
        if !name.contains('#') {
            return json!({ "kind": "symbol", "path": path, "symbol_name": name });
        }
        return json!({ "kind": "symbol", "path": path, "stable_id": format!("{path}::{name}") });
    }
    if let Some((path, range)) = trimmed.rsplit_once(':')
        && !path.is_empty()
    {
        let (start, end) = if let Some((a, b)) = range.split_once('-') {
            (a.parse::<u32>().ok(), b.parse::<u32>().ok())
        } else {
            let n = range.parse::<u32>().ok();
            (n, n)
        };
        if let (Some(s_line), Some(e_line)) = (start, end) {
            return json!({
                "kind": "file",
                "path": path,
                "start_line": s_line,
                "end_line": e_line,
            });
        }
    }
    // Bare path — whole file read. The adapter will downgrade confidence.
    json!({ "kind": "file", "path": trimmed })
}

pub(in crate::service) fn declaration_location(reference: &str) -> Option<(&str, u32)> {
    let (path, line) = reference.rsplit_once(':')?;
    if path.is_empty()
        || path.contains("::")
        || line.is_empty()
        || !line.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((path, line.parse().unwrap_or(0)))
}

pub(in crate::service) fn single_colon_symbol(reference: &str) -> Option<(&str, &str)> {
    let start = match reference.as_bytes() {
        [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic() => 2,
        _ => 0,
    };
    let delimiter = start + reference[start..].find(':')?;
    let path = &reference[..delimiter];
    let name = &reference[delimiter + 1..];
    let identifier = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    let qualified = if let Some((qualified, kind)) = name.split_once('#') {
        if kind.is_empty() || !kind.chars().all(|c| identifier(c) || c == '-') {
            return None;
        }
        qualified
    } else {
        name
    };
    let qualified = if let Some((base, suffix)) = qualified.rsplit_once('~') {
        if suffix.is_empty() || !suffix.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        base
    } else {
        qualified
    };
    let valid = qualified
        .split("::")
        .flat_map(|part| part.split('.'))
        .all(|part| {
            part.starts_with(|c: char| identifier(c) && !c.is_numeric())
                && part.chars().all(identifier)
        });
    (!path.is_empty() && valid).then_some((path, name))
}

/// Pull the bare identifier (symbol name) out of a ref string for the
/// `find_references` legacy handler. `path::Name#kind` → "Name".
pub(super) fn extract_identifier_from_ref(s: &str) -> Option<String> {
    let trimmed = s.trim();
    let after = if let Some(rest) = trimmed.strip_prefix("id:") {
        rest
    } else {
        trimmed
    };
    let after_path = match after.split_once("::") {
        Some((_, rest)) => rest,
        None => after,
    };
    let bare = match after_path.split_once('#') {
        Some((name, _kind)) => name,
        None => after_path,
    };
    if bare.is_empty() {
        None
    } else {
        // Last segment of the qualified name (e.g. `Foo.bar` → "bar").
        let name = bare.rsplit(['.', ':']).next().unwrap_or(bare);
        Some(
            name.split_once('~')
                .map_or(name, |(name, _)| name)
                .to_string(),
        )
    }
}

// ── Reliability fix post-processors ─────────────────────────────────────────

/// P2.1: rewrite the find_references payload into the new
/// `references kind=symbol` shape:
///   - `name` field becomes `identifier` (= searched name)
///   - `enclosing_symbol`/`enclosing_kind` already populated by the legacy
///     handler — kept as-is.
///   - `body_match_kind` already populated for symbol_body_match rows.
///   - candidate_text_hits move to `weak_hits[]`. They appear only when
///     `include_weak=true`; otherwise dropped.
fn reshape_references_symbol(value: &mut Value, ref_str: Option<&str>, include_weak: bool) {
    let identifier = ref_str
        .and_then(extract_identifier_from_ref)
        .unwrap_or_default();

    let Value::Object(body) = value else {
        return;
    };
    let Some(Value::Object(data)) = body.get_mut("data") else {
        return;
    };

    // Rewrite identifier_references rows: name → identifier (= searched name).
    if let Some(Value::Array(items)) = data.get_mut("identifier_references") {
        for item in items.iter_mut() {
            if let Some(o) = item.as_object_mut() {
                o.insert("identifier".to_string(), json!(identifier));
                o.remove("name");
            }
        }
        let items = data.remove("identifier_references").unwrap();
        data.insert("items".to_string(), items);
    }

    // Ambiguous name matches stay apart from resolved items.
    if let Some(Value::Array(mut ambiguous)) = data.remove("ambiguous_references") {
        for item in ambiguous.iter_mut() {
            if let Some(o) = item.as_object_mut() {
                o.insert("identifier".to_string(), json!(identifier));
                o.remove("name");
            }
        }
        if !ambiguous.is_empty() {
            data.insert("ambiguous".to_string(), Value::Array(ambiguous));
        }
    }

    // Move candidate_text_hits to weak_hits[] (opt-in only).
    if let Some(weak) = data.remove("candidate_text_hits")
        && include_weak
    {
        // Tag each weak hit with identifier too.
        let mut tagged = weak;
        if let Value::Array(arr) = &mut tagged {
            for item in arr.iter_mut() {
                if let Some(o) = item.as_object_mut() {
                    o.insert("identifier".to_string(), json!(identifier));
                    o.remove("name");
                }
            }
        }
        data.insert("weak_hits".to_string(), tagged);
    }
    data.remove("definitions");
    data.remove("definition_count");
    data.remove("graph");
    data.remove("identifier_reference_count");
    let name_only_count = data.remove("candidate_text_hit_count");
    if let Some(count) = name_only_count.filter(|v| v.as_u64().unwrap_or_default() > 0) {
        data.insert("name_only_count".into(), count);
    }
}

// P2.2/P2.3 implementations live inline in `cutplan_impact_blast_radius` and
// `cutplan_impact_rename_safety` above — the legacy `evaluate_impact` handler
// is bypassed for those analyses.

impl CodeService {
    pub(crate) fn script_callers(&self, mut args: Value) -> anyhow::Result<Value> {
        if !args["ref"].is_string() {
            return Err(ToolError::new(
                ToolErrorCategory::InvalidArgument,
                "INVALID_ARGUMENT",
                "callers requires a symbol ref string.",
                json!({"fix":"Pass a ref from symslice.search or symslice.symbols."}),
            )
            .into());
        }
        let (root, _) = self.workspace_root()?;
        super::super::workspace::normalize_ref(&root, &mut args["ref"], false)?;
        self.wait_workspace_index()?;
        let reference = args["ref"].as_str().unwrap_or_default();
        if reference.contains("::") {
            let (sid, _) = resolve_implicit_source_id(self)?;
            let name = extract_identifier_from_ref(reference).unwrap_or_default();
            self.resolve_structured_ref(&sid, reference, &name)?;
        }
        if args.get("limit").is_none() {
            args["limit"] = json!(200);
        }
        self.dispatch("references", args)
    }

    pub(crate) fn script_callees(&self, mut args: Value) -> anyhow::Result<Value> {
        let (root, _) = self.workspace_root()?;
        super::super::workspace::normalize_ref(&root, &mut args["ref"], false)?;
        let reference = args["ref"].as_str().unwrap_or_default();
        let invalid = || {
            ToolError::new(
                ToolErrorCategory::InvalidArgument,
                "INVALID_ARGUMENT",
                "callees requires a path::Name ref or a stable symbol id.",
                json!({"fix":"Use a ref from symslice.search or symslice.symbols."}),
            )
        };
        let name = extract_identifier_from_ref(reference).ok_or_else(invalid)?;
        let (sid, _) = resolve_implicit_source_id(self)?;
        self.wait_workspace_index()?;
        let id = self
            .resolve_structured_ref(&sid, reference, &name)?
            .ok_or_else(invalid)?;
        let store = self.open_repo_store(&sid)?;
        let symbol = store.symbol_record(&id)?.ok_or_else(|| {
            ToolError::new(
                ToolErrorCategory::NotFound,
                "NOT_FOUND",
                "The symbol was removed from the index.",
                json!({"fix":"Find the current ref with symslice.search."}),
            )
        })?;
        super::graph::reference_index::callees(&store, &symbol)
    }
}
