use crate::{config::AppConfig, service::CodeService};
use serde_json::{Value, json};

fn fixture() -> (tempfile::TempDir, CodeService) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("example.py"),
        "class HTTP2Client:
    def read_packet(self):
        return 'first'
    def send_packet(self):
        return 'second'

def parse_packet():
    return 'third'
",
    )
    .unwrap();
    for (path, code) in [
        (
            "worker.rs",
            "pub fn rust_worker() {\n    println!(\"worker\");\n}\n",
        ),
        ("worker.go", "package worker\nfunc GoWorker() {\n}\n"),
        (
            "worker.js",
            "function jsWorker() {\n    return 'worker';\n}\n",
        ),
    ] {
        std::fs::write(root.join(path), code).unwrap();
    }
    let service = CodeService::new(AppConfig::new(tmp.path().join("index"))).unwrap();
    let ingested = service
        .dispatch("ingest_sources", json!({"path": root, "domains": "code"}))
        .unwrap();
    assert_eq!(ingested["ok"], true, "{ingested}");
    service.set_workspace(Some(root));
    service.warm_selected_workspace();
    (tmp, service)
}

fn search(service: &CodeService, args: Value) -> Value {
    let response = service.dispatch("search", args).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    response
}

#[test]
fn round4_keyword_finds_literal_occurrences_without_a_declaration() {
    let (_tmp, service) = fixture();
    for (query, snippet) in [
        ("read_pack", "def read_packet"),
        ("'third'", "return 'third'"),
    ] {
        let response = search(&service, json!({"query":query,"scope":"*.py"}));
        assert_eq!(response["_meta"]["confidence"], "partial", "{response}");
        assert!(
            response["warnings"].to_string().contains("TEXT_MATCHES"),
            "{response}"
        );
        assert!(
            response["data"]["rows"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|r| r[4].as_str().is_some_and(|s| s.contains(snippet)))),
            "{response}"
        );
    }
}

#[test]
fn round4_keyword_budget_cannot_be_a_definitive_miss() {
    let (_tmp, service) = fixture();
    let budget = &crate::service::agent_v1::catalog_search::TEXT_SCAN_TEST_BUDGET;
    let old = budget.replace(std::time::Duration::ZERO);
    let response = search(&service, json!({"query":"read_pack"}));
    budget.set(old);
    assert_eq!(response["data"]["truncated"], true, "{response}");
    assert_eq!(response["_meta"]["confidence"], "partial", "{response}");
    assert!(
        response["warnings"]
            .to_string()
            .contains("LIVE_SCAN_TRUNCATED"),
        "{response}"
    );
}

#[test]
fn round4_markdown_scope_works_without_a_docs_index() {
    let (tmp, service) = fixture();
    std::fs::write(
        tmp.path().join("repo/README.md"),
        "# Retry policy\nWait before retrying.\n",
    )
    .unwrap();
    for mode in ["keyword", "nl"] {
        let response = search(
            &service,
            json!({"query":"Retry policy","mode":mode,"scope":"*.md"}),
        );
        assert_eq!(
            response["data"]["files"],
            json!(["README.md"]),
            "{response}"
        );
        assert!(
            response["data"]["rows"]
                .to_string()
                .contains("# Retry policy"),
            "{response}"
        );
    }
}

#[test]
fn exact_qualified_body_miss_and_neighbors() {
    let (_tmp, service) = fixture();
    let found = search(
        &service,
        json!({"query":"HTTP2Client::read_packet","with_neighbors":true}),
    );
    assert_eq!(found["data"]["files"], json!(["example.py"]));
    let rows = found["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][3], "read_packet");
    assert!(rows[0][6].as_str().unwrap().contains("return 'first'"));
    assert!(
        found["data"]["neighbors"][0]
            .as_str()
            .unwrap()
            .contains("send_packet")
    );
    assert!(found.pointer("/_meta/timing_ms").is_none());

    let no_neighbors = search(&service, json!({"query":"HTTP2Client::read_packet"}));
    assert!(no_neighbors.pointer("/data/neighbors").is_none());
    let miss = search(&service, json!({"query":"nonexistent_packet_404"}));
    assert_eq!(miss["data"]["status"], "NO_MATCH");
    let other = search(
        &service,
        json!({"query":"nonexistent_packet_404", "exact_names":false}),
    );
    assert!(
        other["data"]["rows"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{other}"
    );
}

#[test]
fn literal_lane_promotes_matches_in_symbol_bodies() {
    let (_tmp, service) = fixture();
    let response = search(
        &service,
        json!({
            "query":"Where does the code return third?", "mode":"nl", "scope":"*.py", "compact":false
        }),
    );
    assert_eq!(
        response["data"]["items"][0]["ref"]["title"], "parse_packet",
        "{response}"
    );
    let disabled = search(
        &service,
        json!({
            "query":"Where does the code return third?", "mode":"nl", "scope":"*.py", "compact":false, "literal_text":false
        }),
    );
    assert_ne!(
        response["data"]["items"][0]["score"],
        disabled["data"]["items"][0]["score"]
    );
}

#[test]
fn frame_candidates_precede_text_and_obey_switch() {
    let (_tmp, service) = fixture();
    let query = "parse_packet crashed at example.py:3:9";
    let found = search(&service, json!({"query":query,"mode":"nl"}));
    assert_eq!(found["data"]["rows"][0][3], "read_packet", "{found}");
    let other = search(
        &service,
        json!({"query":query,"mode":"nl","trace_frames":false}),
    );
    assert_ne!(other["data"]["rows"][0][3], "read_packet", "{other}");
    for (query, target) in [
        ("panic: invalid packet\n   at worker.rs:2:5", "rust_worker"),
        ("worker.GoWorker()\n   worker.go:2 +0x23", "GoWorker"),
        ("Error: bad packet\n   at run (worker.js:2:8)", "jsWorker"),
    ] {
        let found = search(&service, json!({"query":query,"mode":"keyword"}));
        assert_eq!(found["data"]["rows"][0][3], target, "{found}");
    }
}

#[test]
fn cursor_resumes_rank_order_and_rejects_another_query() {
    let (tmp, service) = fixture();
    let args = json!({"query":"packet returns", "limit":1, "max_tokens":80});
    let first = search(&service, args.clone());
    assert!(first.to_string().len() <= 320);
    let cursor = first["data"]["cursor"].clone();
    assert!(cursor.is_string(), "{first}");
    let mut next = args;
    next["cursor"] = cursor;
    let second = search(&service, next.clone());
    assert_ne!(first["data"]["rows"][0][5], second["data"]["rows"][0][5]);
    let root = tmp.path().join("repo");
    std::fs::write(
        root.join("another.py"),
        "def nothing_relevant():\n    return 17\n",
    )
    .unwrap();
    let ingested = service
        .dispatch(
            "ingest_sources",
            json!({"path": root, "domains": "code", "incremental":true}),
        )
        .unwrap();
    assert_eq!(ingested["ok"], true, "{ingested}");
    let previous_generation = service.dispatch("search", next.clone()).unwrap();
    assert_eq!(
        previous_generation["error"]["code"], "STALE_SEARCH_CURSOR",
        "{previous_generation}"
    );
    next["query"] = json!("packet body");
    let stale = service.dispatch("search", next).unwrap();
    assert_eq!(stale["error"]["code"], "STALE_SEARCH_CURSOR", "{stale}");
}
