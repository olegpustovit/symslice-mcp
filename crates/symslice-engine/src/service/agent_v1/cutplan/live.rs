//! Answers from the current files while the workspace index is building.
//! search walks the tree; outline and read parse only the files they touch.

use std::path::{Component, Path};

use serde_json::{Value, json};

use super::{OutlineArgs, ReadArgs, SearchArgs, checked_read_ref, extract_identifier_from_ref};
use crate::service::CodeService;
use crate::service::agent_v1::validate::coerce_and_validate;
use crate::service::helpers::{ToolError, ToolErrorCategory};
use crate::service::savings::MetaBuilder;
use symslice_core::StoredSymbol;

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "how", "does", "where", "what", "when", "which", "with", "from", "into",
    "that", "this", "are", "under", "code", "function", "many",
];

/// `None` means the tool needs the finished index.
pub(in crate::service) fn dispatch_live(
    svc: &CodeService,
    root: &Path,
    tool: &str,
    args: Value,
) -> anyhow::Result<Option<Value>> {
    let args = coerce_and_validate(tool, args)?;
    if tool == "health" && args["analysis"] == "repo_health" {
        let mut response = svc.repo_health_pending(&crate::repo_id::normalize_repo_id(root))?;
        response["index"] = json!("building");
        return Ok(Some(response));
    }
    if tool == "search" {
        let search_args: SearchArgs = serde_json::from_value(args.clone())?;
        let (data, warnings) = search(svc, root, &search_args, true)?;
        let mut response =
            svc.success_response_with_warnings(&MetaBuilder::new(0), data, warnings)?;
        if response["data"]["truncated"] == true {
            response["_meta"]["confidence"] = json!("partial");
        }
        response["index"] = json!("building");
        return Ok(Some(super::search_output::render(
            response,
            &search_args,
            args,
        )));
    }
    let mut partial = true;
    let mut warnings = Vec::new();
    let data = match tool {
        "outline" if args["view"] == "file" => {
            partial = false;
            outline(svc, root, serde_json::from_value(args)?)?
        }
        "outline" => top_level(root)?,
        "read" => {
            partial = false;
            read(svc, root, serde_json::from_value(args)?)?
        }
        "references" if args["kind"] == "symbol" => {
            let (data, notices) = mentions(svc, root, &args, false)?;
            warnings = notices;
            data
        }
        "impact" if args["analysis"] == "blast_radius" => {
            let (data, notices) = mentions(svc, root, &args, true)?;
            warnings = notices;
            data
        }
        _ => return Ok(None),
    };
    let mut value = svc.success_response_with_warnings(&MetaBuilder::new(0), data, warnings)?;
    value["index"] = json!("building");
    if partial {
        value["_meta"]["confidence"] = json!("partial");
    }
    Ok(Some(value))
}

fn search(
    svc: &CodeService,
    root: &Path,
    args: &SearchArgs,
    enclosing_symbols: bool,
) -> anyhow::Result<(Value, Vec<Value>)> {
    let mode = args.mode.as_deref().unwrap_or("keyword");
    let (query, query_mode) = match mode {
        "regex" => (args.query.clone(), "regex"),
        "nl" if super::markdown_scope(args.scope.as_deref()) => {
            let terms: Vec<_> = args
                .query
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|word| {
                    word.len() > 2 && !STOPWORDS.contains(&word.to_ascii_lowercase().as_str())
                })
                .map(|word| {
                    let word = word.to_lowercase();
                    if let Some(stem) = word.strip_suffix("ies").filter(|stem| stem.len() > 2) {
                        format!("{}(?:y|ies)", regex::escape(stem))
                    } else {
                        regex::escape(&word)
                    }
                })
                .collect();
            if terms.is_empty() {
                (args.query.clone(), "keyword")
            } else {
                (format!(r"(?i:\b(?:{})\b)", terms.join("|")), "regex")
            }
        }
        "nl" => {
            let words: Vec<String> = args
                .query
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|w| w.len() > 2)
                .map(regex::escape)
                .collect();
            // Without the index, lines that mention two of the question's words rank first.
            let words: Vec<String> = words
                .into_iter()
                .filter(|w| !STOPWORDS.contains(&w.to_ascii_lowercase().as_str()))
                .collect();
            let alt = words.join("|");
            match words.len() {
                0 => (args.query.clone(), "keyword"),
                1 => (format!("(?i){alt}"), "regex"),
                _ => (format!("(?i)({alt}).*({alt})"), "regex"),
            }
        }
        _ => (args.query.trim().to_owned(), "keyword"),
    };
    let limit = args.limit.unwrap_or(25);
    let found = svc.search_code_files_text(
        root,
        "live",
        &query,
        args.scope.clone(),
        &[],
        limit,
        query_mode,
        0,
        args.per_file_limit,
        true,
    )?;
    let mut items = found.items;
    let mut parsed: Option<(String, Vec<StoredSymbol>)> = None;
    for item in items.iter_mut().filter(|_| enclosing_symbols) {
        let (Some(path), Some(line)) = (
            item["ref"]["path"].as_str().map(str::to_owned),
            item["line"].as_u64(),
        ) else {
            continue;
        };
        if parsed.as_ref().is_none_or(|(p, _)| *p != path) {
            crate::rpc::check_cancelled()?;
            parsed = Some((path.clone(), symbols(svc, root, &path).unwrap_or_default()));
        }
        let line = line as u32;
        let enclosing = parsed
            .as_ref()
            .into_iter()
            .flat_map(|(_, s)| s)
            .filter(|s| s.start_line <= line && line <= s.end_line)
            .min_by_key(|s| s.end_line - s.start_line);
        if let Some(sym) = enclosing {
            item["symbol"] = json!(sym.id);
        }
    }
    let mut warnings: Vec<_> = args
        .scope
        .as_deref()
        .filter(|_| found.files_total == Some(0))
        .map(crate::service::helpers::unknown_scope_warning)
        .into_iter()
        .collect();
    if found.skipped_code {
        warnings.push(crate::service::helpers::skipped_warning());
    }
    if found.unread_files > 0
        && (super::markdown_scope(args.scope.as_deref())
            || !enclosing_symbols && !found.skipped_code)
    {
        warnings.push(crate::service::helpers::skipped_text_warning(
            found.unread_files,
        ));
    }
    let mut data = json!({"items": items, "total_matches": found.total_matches, "total_files_with_matches": found.files_with_matches});
    if found.more_file_hits {
        data["truncated"] = json!(true);
    }
    if found.budget_exhausted {
        data["scan"] =
            json!({"files_scanned":found.files_scanned, "files_total":found.files_total});
        warnings.push(crate::service::helpers::scan_budget_warning());
    }
    Ok((data, warnings))
}

pub(super) fn extend_search(
    svc: &CodeService,
    root: &Path,
    args: &SearchArgs,
    response: &mut Value,
) -> anyhow::Result<()> {
    use crate::service::agent_v1::warnings::push;
    let (mut text, notices) = search(svc, root, args, false)?;
    let hits = text["items"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default();
    let found = !hits.is_empty();
    let mut empty = true;
    if let Some(items) = response["data"]["items"].as_array_mut() {
        if has_declared_prefix(items, args.query.trim()) {
            items.extend(hits);
        } else {
            items.splice(..0, hits);
        }
        empty = items.is_empty();
    }
    let scanned_scope = !notices
        .iter()
        .any(|w| w["code"] == "SCOPE_NOT_INDEXED" || w["code"] == "LIVE_SCAN_TRUNCATED");
    if let Some(warnings) = response.get_mut("warnings").and_then(Value::as_array_mut) {
        warnings.retain(|w| {
            let code = w["code"].as_str().or_else(|| w.as_str());
            !(code == Some("SCOPE_NOT_INDEXED") && scanned_scope
                || code == Some("NO_MATCH") && found)
        });
    }
    for notice in notices {
        if response["warnings"]
            .as_array()
            .is_some_and(|items| items.iter().any(|w| w["code"] == notice["code"]))
        {
            continue;
        }
        response["_meta"]["confidence"] = json!("partial");
        push(response, notice);
    }
    if found {
        response["_meta"]["confidence"] = json!("partial");
        push(
            response,
            json!({"code":"TEXT_MATCHES", "message":"Fallback matches are literal lines from current files."}),
        );
    } else if empty
        && scanned_scope
        && !response["warnings"].as_array().is_some_and(|warnings| {
            warnings
                .iter()
                .any(|w| w["code"] == "NO_MATCH" || w == "NO_MATCH")
        })
    {
        push(response, json!({"code":"NO_MATCH"}));
    }
    for key in ["scan", "truncated"] {
        if let Some(value) = text.get(key) {
            response["data"][key] = value.clone();
        }
    }
    Ok(())
}

fn has_declared_prefix(items: &[Value], query: &str) -> bool {
    if query.split_whitespace().nth(1).is_some() {
        return false;
    }
    let mut folded = None;
    items.iter().any(|hit| {
        let Some(name) = hit.pointer("/ref/title").and_then(Value::as_str) else {
            return false;
        };
        if query.is_ascii() && name.is_ascii() {
            return name
                .get(..query.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(query));
        }
        folded
            .get_or_insert_with(|| {
                regex::Regex::new(&format!(r"(?i:\A{})", regex::escape(query))).ok()
            })
            .as_ref()
            .is_some_and(|pattern| pattern.is_match(name))
    })
}

/// Whole-word mentions of a ref's name in current files, each with its enclosing symbol:
/// reference rows of kind "text", or for impact the files that mention it.
fn mentions(
    svc: &CodeService,
    root: &Path,
    args: &Value,
    files_only: bool,
) -> anyhow::Result<(Value, Vec<Value>)> {
    let reference = args["ref"].as_str().unwrap_or_default();
    let name = extract_identifier_from_ref(reference).unwrap_or_else(|| reference.to_string());
    let query: SearchArgs = serde_json::from_value(json!({
        "query": format!(r"\b{}\b", regex::escape(&name)), "mode": "regex", "limit": 50, "scope": args["scope"],
    }))?;
    let (found, warnings) = search(svc, root, &query, true)?;
    let mut data = found
        .get("scan")
        .map_or_else(|| json!({}), |scan| json!({"truncated":true,"scan":scan}));
    data["identifier"] = json!(name);
    let hits = found["items"].as_array().cloned().unwrap_or_default();
    if files_only {
        let mut files: Vec<String> = hits
            .iter()
            .filter_map(|h| h["ref"]["path"].as_str().map(str::to_owned))
            .collect();
        files.sort();
        files.dedup();
        data["status"] = json!("incomplete");
        data["weak_files_text_mentions"] = json!(files);
        return Ok((data, warnings));
    }
    let rows: Vec<Value> = hits.iter().map(|h| {
        let path = h["ref"]["path"].as_str().unwrap_or_default();
        let enclosing = h["symbol"].as_str().and_then(|id| id.strip_prefix(path)?.strip_prefix("::")?.split_once('#'));
        json!({
            "file": path, "line": h["line"], "column": h.get("column").cloned().unwrap_or(Value::Null),
            "kind": "symbol_body_match", "body_match_kind": "text",
            "enclosing_kind": enclosing.map(|(_, kind)| kind), "call_chain": enclosing.map(|(qual, _)| vec![qual]),
        })
    }).collect();
    data["items"] = json!(rows);
    Ok((data, warnings))
}

/// The repository's top-level folders and files, until the index can summarise it.
fn top_level(root: &Path) -> anyhow::Result<Value> {
    let mut entries: Vec<String> = std::fs::read_dir(root)?
        .filter_map(Result::ok)
        .map_while(|e| crate::rpc::check_cancelled().ok().map(|()| e))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let dir = e.file_type().is_ok_and(|t| t.is_dir());
            (!name.starts_with('.')).then(|| if dir { format!("{name}/") } else { name })
        })
        .collect();
    crate::rpc::check_cancelled()?;
    entries.sort();
    Ok(json!({"top_level": entries}))
}

fn outline(svc: &CodeService, root: &Path, args: OutlineArgs) -> anyhow::Result<Value> {
    let mut items = Vec::new();
    for path in args.path.into_iter().chain(args.paths.unwrap_or_default()) {
        crate::rpc::check_cancelled()?;
        items.push(match symbols(svc, root, &path) {
            Ok(found) => json!({"path": path, "symbols": found.iter().map(|s| json!({
                "id": s.id, "name": s.qualified_name, "kind": s.kind, "start_line": s.start_line, "end_line": s.end_line, "signature": s.signature,
            })).collect::<Vec<_>>()}),
            Err(err) => json!({"path": path, "error": err.message}),
        });
    }
    Ok(json!({"items": items}))
}

fn read(svc: &CodeService, root: &Path, args: ReadArgs) -> anyhow::Result<Value> {
    let mut items = Vec::new();
    for text in &args.refs {
        crate::rpc::check_cancelled()?;
        let parsed = checked_read_ref(text, args.context_lines)?;
        let item = match (parsed["kind"].as_str(), parsed["path"].as_str()) {
            (Some("file"), Some(path)) => file_slice(root, path, parsed["start_line"].as_u64(), parsed["end_line"].as_u64()),
            (Some("symbol"), Some(path)) => symbols(svc, root, path).and_then(|found| {
                let want = parsed["stable_id"].as_str().or(parsed["symbol_name"].as_str()).unwrap_or_default();
                let guess = parsed["symbol_name"].as_str().or_else(|| {
                    let (_, tail) = want.split_once("::")?;
                    let (name, _) = tail.split_once('#')?;
                    (name.contains('.') && !name.contains('~')).then_some(name)
                });
                let rank = |symbol: &StoredSymbol| {
                    if symbol.qualified_name == want || symbol.id == want || symbol.name == want {
                        3
                    } else if guess.is_some_and(|name| symbol.qualified_name.strip_suffix(name).is_some_and(|prefix| prefix.ends_with('.'))) {
                        2
                    } else if guess.and_then(|name| name.rsplit('.').next()) == Some(symbol.name.as_str()) {
                        1
                    } else {
                        0
                    }
                };
                let mut candidates: Vec<_> = found.iter().filter(|s| rank(s) > 0).collect();
                candidates.sort_by_key(|s| std::cmp::Reverse((rank(s), s.end_line - s.start_line, s.start_line)));
                let Some(symbol) = candidates.first() else {
                    return Err(not_found(format!("symbol '{want}' not found in current file")));
                };
                let mut item = json!({"ref": {"path": path, "start_line": symbol.start_line, "end_line": symbol.end_line, "stable_id": symbol.id}, "text": symbol.source_text});
                if rank(symbol) < 3 {
                    item["resolved_as"] = json!(symbol.id);
                    if candidates.len() > 1 {
                        item["alternatives"] = json!(candidates.iter().skip(1).take(3).map(|s| &s.id).collect::<Vec<_>>());
                    }
                }
                Ok(item)
            }),
            _ => Err(ToolError::new(ToolErrorCategory::Transient, "INDEX_BUILDING", "this ref needs the index; retry shortly", json!({}))),
        };
        items.push(item.unwrap_or_else(
            |err| json!({"ref": text, "error": {"code": err.code, "message": err.message}}),
        ));
    }
    Ok(json!({"items": items}))
}

fn file_slice(
    root: &Path,
    rel: &str,
    start: Option<u64>,
    end: Option<u64>,
) -> Result<Value, ToolError> {
    let text = current_source(root, rel)?;
    let start = start.unwrap_or(1).max(1) as usize;
    let end = end.map_or(usize::MAX, |e| e as usize);
    let lines: Vec<&str> = text
        .lines()
        .skip(start - 1)
        .take(end.saturating_add(1).saturating_sub(start))
        .collect();
    let last = start + lines.len().saturating_sub(1);
    Ok(
        json!({"ref": {"path": rel, "start_line": start, "end_line": last}, "text": lines.join("\n"), "read_scope": if end == usize::MAX { "file_full" } else { "file_range" }}),
    )
}

fn symbols(svc: &CodeService, root: &Path, rel: &str) -> Result<Vec<StoredSymbol>, ToolError> {
    let source = current_source(root, rel)?;
    let registry = svc.indexer().registry_for(root);
    let Some(language) = registry.for_path(Path::new(rel)) else {
        return Ok(Vec::new());
    };
    let mut symbols = language
        .extract_symbols(rel, &source)
        .map_err(crate::service::helpers::index_error)?;
    symslice_core::disambiguate_ids(&mut symbols);
    Ok(symbols)
}

fn current_source(root: &Path, rel: &str) -> Result<String, ToolError> {
    if Path::new(rel).components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::Prefix(_) | Component::RootDir
        )
    }) {
        return Err(ToolError::new(
            ToolErrorCategory::InvalidArgument,
            "PATH_OUTSIDE_WORKSPACE",
            format!("'{rel}' is outside the workspace"),
            json!({"path": rel}),
        ));
    }
    symslice_storage::source_file::read_source(root, rel)
        .map(|(source, _)| {
            crate::rpc::record_reply_source(root, rel, source.as_bytes(), None);
            source
        })
        .map_err(|error| crate::service::code_tools::source_read_error(rel, error))
}

fn not_found(message: String) -> ToolError {
    ToolError::new(ToolErrorCategory::NotFound, "NOT_FOUND", message, json!({}))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::config::AppConfig;
    use crate::service::CodeService;

    #[test]
    fn live_scan_budget_is_reported_by_all_text_tools() {
        use crate::service::agent_v1::catalog_search::TEXT_SCAN_TEST_BUDGET;
        TEXT_SCAN_TEST_BUDGET.set(std::time::Duration::ZERO);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("fixture.py"), "def target(): pass\n").unwrap();
        let svc = CodeService::new(AppConfig::new(dir.path().join("index"))).unwrap();
        svc.set_workspace(Some(root));
        for (tool, args) in [
            ("search", json!({"query":"target"})),
            ("references", json!({"ref":"fixture.py::target#function"})),
            ("impact", json!({"ref":"fixture.py::target#function"})),
        ] {
            let body = svc.dispatch(tool, args).unwrap();
            assert_eq!(body["data"]["truncated"], true, "{body}");
            assert_eq!(
                body["data"]["scan"],
                json!({"files_scanned":0,"files_total":1}),
                "{body}"
            );
            assert_eq!(body["_meta"]["confidence"], "partial", "{body}");
            assert!(
                body["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|w| w == "LIVE_SCAN_TRUNCATED" || w["code"] == "LIVE_SCAN_TRUNCATED"),
                "{body}"
            );
        }
    }

    #[test]
    fn reads_a_symbol_named_without_its_kind_live_and_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("m.py"),
            "from typing import overload\n\nclass C:\n    @overload\n    def run(self, x: int) -> int: ...\n    def run(self, x):\n        return 1\n\ndef run():\n    return 2\n",
        )
        .unwrap();
        let svc = CodeService::new(AppConfig::new(dir.path().join("index"))).unwrap();
        svc.set_workspace(Some(root));
        let refs = json!({"refs": ["m.py::C.run", "m.py::run"]});
        let live = svc.dispatch("read", refs.clone()).unwrap();
        assert_eq!(live["index"], "building", "{live}");
        svc.warm_selected_workspace();
        let indexed = svc.dispatch("read", refs).unwrap();
        for answer in [live, indexed] {
            let items = &answer["data"]["items"];
            assert!(
                items[0]["text"].as_str().unwrap().contains("return 1"),
                "{answer}"
            );
            assert!(
                items[1]["text"].as_str().unwrap().contains("return"),
                "{answer}"
            );
        }
    }

    #[test]
    fn answers_from_current_files_before_the_index_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn needle_live() -> u32 {
    7
}
",
        )
        .unwrap();
        std::fs::write(dir.path().join("secret.rs"), "x").unwrap();
        std::fs::write(root.join("src/bad.rs"), [0xff]).unwrap();
        std::fs::write(root.join("src/data.json"), [0xff]).unwrap();
        let svc = CodeService::new(AppConfig::new(dir.path().join("index"))).unwrap();
        svc.set_workspace(Some(root));

        let health = svc
            .dispatch("health", json!({"analysis":"repo_health"}))
            .unwrap();
        assert_eq!(health["index"], "building");
        assert_eq!(health["data"]["status"], "computing");

        let found = svc
            .dispatch("search", json!({"query": "needle_live", "compact": false}))
            .unwrap();
        assert_eq!(found["index"], "building");
        assert_eq!(
            found["data"]["items"][0]["symbol"], "src/lib.rs::needle_live#function",
            "{found}"
        );

        let outline = svc
            .dispatch("outline", json!({"view": "file", "path": "src/lib.rs"}))
            .unwrap();
        assert_eq!(
            outline["data"]["symbols"][0][2], "needle_live#function",
            "{outline}"
        );

        let read = svc.dispatch("read", json!({"refs": ["src/lib.rs::needle_live#function", "src/lib.rs:2", "../secret.rs"]})).unwrap();
        let items = &read["data"]["items"];
        assert!(
            items[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("pub fn needle_live"),
            "{read}"
        );
        assert_eq!(items[1]["text"], "    7");
        assert_eq!(items[2]["code"], "PATH_OUTSIDE_WORKSPACE", "{read}");

        // Graph tools answer from current files too, marked partial, instead of waiting.
        let refs = svc
            .dispatch(
                "references",
                json!({"ref": "src/lib.rs::needle_live#function"}),
            )
            .unwrap();
        assert_eq!(refs["index"], "building", "{refs}");
        assert_eq!(refs["_meta"]["confidence"], "partial", "{refs}");
        assert_eq!(refs["data"]["files"]["src/lib.rs"][0][2], "text", "{refs}");
        assert_eq!(refs["warnings"][0], "INDEX_FILES_SKIPPED", "{refs}");
        let miss = svc
            .dispatch(
                "references",
                json!({
                    "ref": "src/lib.rs::needle_live#function", "scope": "./absent/"
                }),
            )
            .unwrap();
        assert_eq!(miss["index"], "building", "{miss}");
        assert_eq!(miss["warnings"][0], "SCOPE_NOT_INDEXED", "{miss}");
        let impact = svc
            .dispatch("impact", json!({"ref": "src/lib.rs::needle_live#function"}))
            .unwrap();
        assert_eq!(
            impact["data"]["weak_files"]["src"],
            json!(["lib.rs"]),
            "{impact}"
        );
        assert_eq!(impact["warnings"][0], "INDEX_FILES_SKIPPED", "{impact}");
        let repo = svc.dispatch("outline", json!({})).unwrap();
        assert_eq!(repo["data"]["top_level"], json!(["src/"]), "{repo}");
    }
}
