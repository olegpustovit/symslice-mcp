use serde_json::{Value, json};

use super::*;

#[test]
fn outline_rows_carry_ref_tail_and_drop_repeated_keys() {
    let mut answer = json!({"ok": true, "_meta": {"confidence": "safe", "timing_ms": 0.5, "tokens_saved": 4134}, "warnings": [], "data": {
    "view": "file_outline", "path": "src/main.rs", "language": "rust", "symbol_count": 2, "items": [
        {"id": "src/main.rs::main#function", "kind": "function", "name": "main", "signature": "fn main() -> ExitCode {", "line": 43, "end_line": 66},
        {"id": "src/main.rs::Args.new#function", "kind": "function", "name": "new", "signature": "pub fn new() -> Args", "line": 70, "end_line": 72},
    ]}});
    compact_tool("outline", &json!({"view": "file"}), &mut answer);
    compact_envelope(&mut answer, false);
    assert_eq!(
        answer,
        json!({"ok": true, "data": {"path": "src/main.rs", "language": "rust", "symbols": [
            [43, 66, "main#function", "fn main() -> ExitCode"],
            [70, 72, "Args.new#function", "pub fn new() -> Args"],
        ]}})
    );
}

#[test]
fn live_and_batch_outlines_share_the_file_shape() {
    let mut live = json!({"ok": true, "data": {"items": [
        {"path": "a.py", "symbols": [{"id": "a.py::f#function", "name": "f", "kind": "function", "start_line": 1, "end_line": 2, "signature": "def f():"}]},
        {"path": "b.py", "error": "missing"},
    ]}});
    compact_tool("outline", &json!({"view": "file"}), &mut live);
    assert_eq!(
        live["data"],
        json!({"files": [
            {"path": "a.py", "symbols": [[1, 2, "f#function", "def f():"]]},
            {"path": "b.py", "error": "missing"},
        ]})
    );
}

#[test]
fn read_items_keep_id_lines_and_text_only() {
    let mut answer = json!({"ok": true, "data": {"items": [
        {"id": "src/a.rs::f#function", "file": "src/a.rs", "kind": "function", "line": 3, "end_line": 5, "read_scope": "symbol",
         "ref": {"domain": "code", "id": "src/a.rs::f#function", "kind": "symbol", "path": "src/a.rs", "source_id": "x", "stable_id": "src/a.rs::f#function"}, "source": "fn f() {}"},
        {"content": "line", "start_line": 1, "end_line": 1, "file": "src/a.rs", "line_count": 9, "language": "rust", "read_scope": "file_range",
         "ref": {"kind": "file", "path": "src/a.rs"}, "size_bytes": 99, "source_drift": false, "warnings": []},
    ], "errors": [{"error": {"code": "NOT_FOUND", "message": "no such symbol"}, "ref_id": "src/a.rs::g#function", "ref_path": "src/a.rs"}]}});
    compact_tool("read", &json!({}), &mut answer);
    assert_eq!(
        answer["data"],
        json!({
            "items": [
                {"id": "src/a.rs::f#function", "lines": [3, 5], "text": "fn f() {}"},
                {"path": "src/a.rs", "file_range": true, "lines": [1, 1], "line_count": 9, "text": "line"},
            ],
            "errors": [{"ref": "src/a.rs::g#function", "code": "NOT_FOUND", "message": "no such symbol"}],
        })
    );
}

#[test]
fn references_group_by_file_with_enclosing_refs() {
    let mut answer = json!({"ok": true, "data": {"identifier": "build", "items": [
        {"body_match_kind": "identifier_syntax", "call_chain": ["AhoCorasick", "new"], "column": 35, "enclosing_kind": "function",
         "enclosing_symbol": "new", "file": "src/a.rs", "identifier": "build", "kind": "symbol_body_match", "line": 248},
        {"call_chain": ["Builder"], "column": 8, "file": "src/a.rs", "identifier": "build", "kind": "definition", "line": 2171},
        {"body_match_kind": "identifier_syntax", "call_chain": ["main"], "column": 5, "enclosing_kind": "function", "file": "b.rs", "kind": "symbol_body_match", "line": 9},
    ]}});
    compact_tool("references", &json!({"kind": "symbol"}), &mut answer);
    assert_eq!(
        answer["data"],
        json!({"identifier": "build", "files": {
            "src/a.rs": [[248, 35, "use", "AhoCorasick.new#function"], [2171, 8, "def"]],
            "b.rs": [[9, 5, "use", "main#function"]],
        }})
    );
}

#[test]
fn import_lists_and_impact_files_group_by_directory() {
    let mut imports = json!({"ok": true, "data": {"graph": "importers", "file_path": "src/a.rs", "importers": ["src/b.rs", "src/c.rs", "main.rs"],
        "candidate_usage_importers": [], "total_importers": 3, "truncated": false, "complete": false, "has_importers": true}});
    compact_tool("references", &json!({"kind": "importers"}), &mut imports);
    assert_eq!(
        imports["data"],
        json!({"importers": {"src": ["b.rs", "c.rs"], "": ["main.rs"]}})
    );

    let mut impact = json!({"ok": true, "data": {"analysis": "blast_radius", "status": "incomplete", "complete": false, "identifier": "f",
        "symbol_scoped_files": ["src/a.rs"], "symbol_scoped_file_count": 1}});
    compact_tool("impact", &json!({}), &mut impact);
    assert_eq!(
        impact["data"],
        json!({"identifier": "f", "status": "incomplete", "files": {"src": ["a.rs"]}})
    );
}

#[test]
fn health_drops_language_list_and_rounds_scores() {
    let mut answer = json!({"ok": true, "data": {"analysis": "test_gaps", "coverage": {"builtin_languages": ["rust"], "index_file_count": 3, "omitted_file_count": null},
        "gaps": [{"symbol_id": "a.rs::f#function", "file": "a.rs", "name": "f", "line": 1, "reason": "cc=60", "risk_score": 203.17766166719343}]}});
    compact_tool("health", &json!({}), &mut answer);
    assert_eq!(
        answer["data"],
        json!({"coverage": {"index_file_count": 3}, "gaps": [{"symbol_id": "a.rs::f#function", "line": 1, "risk_score": 203.178}]})
    );
}

#[test]
fn envelope_keeps_partial_confidence_and_unique_warning_codes() {
    let mut answer = json!({"ok": true, "_meta": {"confidence": "partial", "timing_ms": 1.0}, "data": {},
        "warnings": [{"code": "PARTIAL_REFERENCES", "message": "x"}, {"code": "PARTIAL_REFERENCES", "message": "y"}, {"code": "TRUNCATED"}]});
    compact_envelope(&mut answer, false);
    assert_eq!(
        answer,
        json!({"ok": true, "_meta": {"confidence": "partial"}, "data": {}, "warnings": ["PARTIAL_REFERENCES", "TRUNCATED"]})
    );
    let mut failed = json!({"ok": false, "_meta": {"error_category": "not_found", "timing_ms": 0.1}, "data": {"detail": {}}, "warnings": [], "error": {"code": "NOT_FOUND"}});
    compact_envelope(&mut failed, false);
    assert_eq!(
        failed,
        json!({"ok": false, "_meta": {"error_category": "not_found"}, "error": {"code": "NOT_FOUND"}})
    );
}

#[test]
fn a_goal_keeps_matching_lines_of_long_bodies_with_elision_markers() {
    let body: Vec<String> = (1..=40)
        .map(|i| match i {
            1 => "fn run(args: &Args) -> Result<()> {".to_string(),
            20 => "    let stats = print_stats(&args)?;".to_string(),
            40 => "}".to_string(),
            n => format!("    step_{n}();"),
        })
        .collect();
    let mut answer = json!({"ok": true, "data": {"items": [{"id": "a.rs::run#function", "line": 1, "end_line": 40, "source": body.join("\n")}]}});
    compact_tool("read", &json!({"goal": "printStats"}), &mut answer);
    let item = &answer["data"]["items"][0];
    assert_eq!(
        item["text"],
        "fn run(args: &Args) -> Result<()> {\n    step_2();\n… 16 lines\n    step_19();\n    let stats = print_stats(&args)?;\n    step_21();\n… 18 lines\n}"
    );
    assert_eq!(item["elided"], 34);
    // Short bodies and goals that match nothing come back whole.
    let mut miss = json!({"ok": true, "data": {"items": [{"id": "a.rs::run#function", "line": 1, "end_line": 40, "source": body.join("\n")}]}});
    compact_tool("read", &json!({"goal": "zzz_absent"}), &mut miss);
    assert!(miss["data"]["items"][0].get("elided").is_none());
}

#[test]
fn repo_outline_lists_entrypoints_per_role_with_a_cap() {
    let mut entries: Vec<Value> = (0..25).map(|i| json!({"language": "python", "path": format!("p{i}/__init__.py"), "role": "package_init"})).collect();
    entries.push(json!({"language": "python", "path": "pkg/__main__.py", "role": "package_main"}));
    let mut answer = json!({"ok": true, "data": {"view": "repo_outline", "entrypoints": entries}});
    compact_tool("outline", &json!({"view": "repo"}), &mut answer);
    let data = &answer["data"];
    assert_eq!(
        data["entrypoints"]["package_init"]
            .as_array()
            .unwrap()
            .len(),
        20
    );
    assert_eq!(
        data["entrypoints"]["package_main"],
        json!(["pkg/__main__.py"])
    );
    assert_eq!(data["entrypoints_total"], json!({"package_init": 25}));
    assert!(data.get("view").is_none());
}

#[test]
fn diagnostics_keep_the_whole_envelope() {
    let original = json!({"ok": true, "_meta": {"confidence": "safe", "timing_ms": 1.0}, "data": {}, "warnings": [{"code": "X", "message": "m"}]});
    let mut answer = original.clone();
    compact_envelope(&mut answer, true);
    assert_eq!(answer, original);
}

#[test]
fn default_function_preview_pages_the_docstring_and_middle_by_exact_lines() {
    let mut lines = vec!["def run():".to_owned(), "    '''Overview".to_owned()];
    lines.extend((0..4).map(|_| "    Introductory words for the function.".to_owned()));
    lines.push("    '''".to_owned());
    lines.extend((0..25).map(|i| format!("    result_{i} = compute_some_value({i})")));
    let mut item = json!({"id":"a.py::run#function", "lines":[11,42], "text":lines.join("\n")});
    assert!(preview_symbol(&mut item));
    assert_eq!(
        item["follow_up"]["args"]["refs"],
        json!(["a.py:12-17", "a.py:19-37"])
    );
    let body = item["text"].as_str().unwrap();
    assert!(body.starts_with("def run():\n… lines 12-17 omitted …"));
    assert!(body.contains("result_24"));
    assert!(!body.contains("result_12"));
}
