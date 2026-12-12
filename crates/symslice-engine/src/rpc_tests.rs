//! Transport tests: real `serve` over in-memory pipes.

use std::io::{BufRead, BufReader, PipeWriter, Write, pipe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{MAX_FRAME_BYTES, ToolProfile, check_cancelled, registry, serve};
use crate::config::AppConfig;
use crate::service::CodeService;

/// (tag, stopped by cancellation, when the handler returned)
static EXITS: Mutex<Vec<(String, bool, Instant)>> = Mutex::new(Vec::new());

pub(super) fn dispatch(service: &CodeService, tool: &str, args: Value) -> anyhow::Result<Value> {
    match tool {
        "test_block" => {
            let until =
                Instant::now() + Duration::from_millis(args["ms"].as_u64().unwrap_or(3_000));
            let result = loop {
                if let Err(err) = check_cancelled() {
                    break Err(err);
                }
                if Instant::now() >= until {
                    break Ok(json!({"ok": true}));
                }
                thread::sleep(Duration::from_millis(5));
            };
            EXITS.lock().unwrap().push((
                args["tag"].as_str().unwrap_or_default().into(),
                result.is_err(),
                Instant::now(),
            ));
            result
        }
        "search" if args["test_block"] == true => {
            EXITS.lock().unwrap().push((
                format!("{}-entered", args["tag"].as_str().unwrap()),
                false,
                Instant::now(),
            ));
            dispatch(service, "test_block", args)
        }
        "test_panic" => panic!("boom"),
        "read" if args["test_delay_reply"] == true => {
            let response = service.dispatch("read", json!({"refs": args["refs"]}))?;
            EXITS
                .lock()
                .unwrap()
                .push(("read-ready".into(), false, Instant::now()));
            let _ = dispatch(
                service,
                "test_block",
                json!({"tag":"read-released","ms":1000}),
            );
            Ok(response)
        }
        _ => super::dispatch_public(service, tool, args),
    }
}

pub(super) fn budget(tool: &str, args: &Value) -> u64 {
    args["budget_ms"]
        .as_u64()
        .unwrap_or_else(|| registry::timeout_ms(tool))
}

fn exit_of(tag: &str) -> Option<(bool, Instant)> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some((_, cancelled, at)) = EXITS.lock().unwrap().iter().find(|(t, ..)| t == tag) {
            return Some((*cancelled, *at));
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

struct Client {
    input: Option<PipeWriter>,
    output: mpsc::Receiver<Value>,
    stash: Vec<Value>,
    server: Option<thread::JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

#[test]
fn round4_read_batch_has_a_bounded_reply() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"src/lib.rs"}),
    );
    assert_eq!(client.payload(1)["ok"], true);
    let refs: Vec<_> = (0..160).map(|i| format!("missing_{i:03}.py:1-4")).collect();
    client.call(2, "read", json!({"refs":refs}));
    let payload = client.payload(2);
    assert!(
        payload.to_string().len() <= 32 * 1024,
        "{} bytes",
        payload.to_string().len()
    );
    assert_eq!(payload["data"]["truncated"], true, "{payload}");
    assert!(
        payload["warnings"].to_string().contains("LIMIT_CAPPED"),
        "{payload}"
    );
}

#[test]
fn round4_goal_is_honored_or_disclosed_on_large_previews() {
    let mut client = start(None, "a");
    let source = format!(
        "def body():\n{}    return UNIQUE_SECRET_MARKER\n",
        "    value = 'repeated neutral body text'\n".repeat(180)
    );
    std::fs::write(client.root().join("a/example.py"), source).unwrap();
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"example.py"}),
    );
    assert_eq!(client.payload(1)["ok"], true);
    client.call(
        2,
        "read",
        json!({"refs":["example.py::body#function"], "goal":"UNIQUE_SECRET_MARKER"}),
    );
    let payload = client.payload(2);
    assert!(
        payload["data"]["items"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("UNIQUE_SECRET_MARKER"))
            || payload["warnings"].to_string().contains("GOAL_NOT_APPLIED"),
        "{payload}"
    );
}

#[test]
fn round6_cursors_reject_changed_source_and_noncanonical_positions() {
    let mut client = start(None, "a");
    let path = client.root().join("a/example.txt");
    std::fs::write(&path, "\"".repeat(35_000)).unwrap();
    client.init(json!({}));
    client.call(1, "read", json!({"refs":["example.txt:1"],"full":true}));
    let first = client.payload(1);
    let next = first["data"]["follow_up"]["args"].clone();
    let cursor = next["reply_cursor"].as_str().unwrap();
    client.call(2, "read", next.clone());
    assert_eq!(client.payload(2)["ok"], true);

    std::fs::write(&path, "\\".repeat(35_000)).unwrap();
    client.call(3, "read", next.clone());
    let stale = client.payload(3);
    assert_eq!(stale["error"]["code"], "STALE_REPLY_CURSOR");
    assert!(!stale["data"]["items"].is_array());

    std::fs::write(&path, "\"".repeat(35_000)).unwrap();
    let (snapshot, position) = cursor.split_once('.').unwrap();
    for (id, position) in [(4, format!("0{position}")), (5, format!("+{position}"))] {
        client.call(
            id,
            "read",
            json!({"reply_cursor":format!("{snapshot}.{position}")}),
        );
        assert_eq!(client.payload(id)["error"]["code"], "STALE_REPLY_CURSOR");
    }
}

#[test]
fn round5_wire_cap_pages_an_oversized_full_read() {
    let mut client = start(None, "a");
    std::fs::write(client.root().join("a/example.txt"), "\"".repeat(35_000)).unwrap();
    client.init(json!({}));
    client.call(1, "read", json!({"refs":["example.txt:1"],"full":true}));
    let reply = client.reply(json!(1));
    assert!(
        reply.to_string().len() < 64 * 1024,
        "{} bytes",
        reply.to_string().len()
    );
    let payload: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["data"]["truncated"], true, "{payload}");
    assert_eq!(payload["ok"], true);
    let mut page = payload;
    let mut reconstructed = String::new();
    for id in 2..=10 {
        let text = page["data"]["items"][0]["text"].as_str().unwrap();
        assert!(!text.is_empty() && text.len() < 35_000);
        reconstructed.push_str(text);
        let Some(next) = page.pointer("/data/follow_up/args") else {
            break;
        };
        client.call(id, "read", next.clone());
        page = client.payload(id);
        assert_eq!(page["ok"], true);
    }
    assert_eq!(reconstructed, "\"".repeat(35_000));
}

#[test]
fn round4_read_context_and_range_validation_work_in_both_states() {
    let mut client = start(None, "a");
    client.init(json!({}));
    for id in [1, 10] {
        if id == 10 {
            client.call(
                9,
                "references",
                json!({"kind":"imports","path":"src/lib.rs"}),
            );
            assert_eq!(client.payload(9)["ok"], true);
        }
        client.call(
            id,
            "read",
            json!({"refs":["src/lib.rs:2"],"context_lines":1,"fresh":true}),
        );
        assert_eq!(
            client.payload(id)["data"]["items"][0]["lines"],
            json!([1, 3])
        );
        for (offset, suffix) in [":1-2-3", ":a-b", ":-5", ":3:4"].into_iter().enumerate() {
            client.call(
                id + offset as u64 + 1,
                "read",
                json!({"refs":[format!("src/lib.rs{suffix}")]}),
            );
            assert_eq!(
                client.payload(id + offset as u64 + 1)["error"]["code"],
                "INVALID_ARGUMENT"
            );
        }
    }
}

#[test]
fn round4_invalid_scope_globs_are_rejected() {
    let mut client = start(None, "a");
    client.init(json!({}));
    for (id, scope) in [(1, "src/["), (2, "src/\\[x\\].py")] {
        client.call(id, "search", json!({"query":"needle_alpha","scope":scope}));
        assert_eq!(client.payload(id)["error"]["code"], "INVALID_ARGUMENT");
    }
}

#[test]
fn round4_impact_discloses_a_capped_limit() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"src/lib.rs"}),
    );
    assert_eq!(client.payload(1)["ok"], true);
    client.call(
        2,
        "impact",
        json!({"ref":"src/lib.rs::needle_alpha#function","limit":100000}),
    );
    let payload = client.payload(2);
    assert_eq!(payload["ok"], true, "{payload}");
    assert!(
        payload["warnings"].to_string().contains("LIMIT_CAPPED"),
        "{payload}"
    );
}

/// Temp tree: a/.git, a/src/lib.rs (needle_alpha), a/sub/, b/.git, b/src/lib.rs (needle_beta).
fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (repo, name) in [("a", "needle_alpha"), ("b", "needle_beta")] {
        let root = dir.path().join(repo);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            format!("pub fn {name}() -> u32 {{\n    7\n}}\n"),
        )
        .unwrap();
    }
    dir
}

fn start(explicit: Option<PathBuf>, start_in: &str) -> Client {
    start_with_profile(explicit, start_in, ToolProfile::Direct)
}

fn start_with_profile(explicit: Option<PathBuf>, start_in: &str, profile: ToolProfile) -> Client {
    let dir = tree();
    let root = dir.path().canonicalize().unwrap();
    let service = Arc::new(CodeService::new(AppConfig::new(root.join("index"))).unwrap());
    let (in_r, in_w) = pipe().unwrap();
    let (out_r, out_w) = pipe().unwrap();
    let start_dir = root.join(start_in);
    let server = thread::spawn(move || {
        serve(
            service,
            Box::new(BufReader::new(in_r)),
            Box::new(out_w),
            explicit,
            start_dir,
            profile,
            profile == ToolProfile::Both,
        )
    });
    let (tx, output) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(out_r).lines() {
            let Ok(line) = line else { break };
            if tx
                .send(serde_json::from_str::<Value>(&line).unwrap())
                .is_err()
            {
                break;
            }
        }
    });
    Client {
        input: Some(in_w),
        output,
        stash: Vec::new(),
        server: Some(server),
        _dir: dir,
    }
}

impl Client {
    fn root(&self) -> PathBuf {
        self._dir.path().canonicalize().unwrap()
    }

    fn send(&mut self, value: Value) {
        writeln!(self.input.as_mut().unwrap(), "{value}").unwrap();
    }

    fn next(&mut self) -> Value {
        self.output
            .recv_timeout(Duration::from_secs(4))
            .expect("server reply")
    }

    fn reply(&mut self, id: Value) -> Value {
        if let Some(i) = self.stash.iter().position(|m| m["id"] == id) {
            return self.stash.remove(i);
        }
        loop {
            let message = self.next();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
            self.stash.push(message);
        }
    }

    fn init(&mut self, capabilities: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":capabilities,"clientInfo":{"name":"t","version":"0"}}}));
        let reply = self.reply(json!(0));
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        reply
    }

    fn call(&mut self, id: u64, tool: &str, args: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}}));
    }

    fn payload(&mut self, id: u64) -> Value {
        let reply = self.reply(json!(id));
        serde_json::from_str(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("no tool result: {reply}")),
        )
        .unwrap()
    }

    fn close(&mut self) -> anyhow::Result<()> {
        drop(self.input.take());
        self.server.take().unwrap().join().unwrap()
    }
}

#[test]
fn initialize_negotiates_version_and_lists_six_tools() {
    let mut client = start(None, "a");
    let reply = client.init(json!({}));
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    let words = reply["result"]["instructions"]
        .as_str()
        .unwrap()
        .split_whitespace()
        .count();
    assert!(words < 80, "instructions have {words} words");
    client.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}));
    assert_eq!(client.reply(json!(1))["error"]["code"], -32600);
    client.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let reply = client.reply(json!(2));
    let names: Vec<String> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            assert!(t.get("outputSchema").is_none());
            t["name"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        names,
        [
            "search",
            "outline",
            "read",
            "references",
            "impact",
            "health"
        ]
    );
    client.send(json!({"jsonrpc":"2.0","id":3,"method":"ping"}));
    assert_eq!(client.reply(json!(3))["result"], json!({}));
    client.close().unwrap();

    let mut old = start(None, "a");
    old.send(json!({"jsonrpc":"2.0","id":0,"method":"tools/list"}));
    assert_eq!(old.reply(json!(0))["error"]["code"], -32002);
    old.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01","capabilities":{}}}));
    assert_eq!(
        old.reply(json!(1))["result"]["protocolVersion"],
        super::PROTOCOLS[0]
    );
    old.close().unwrap();
}

#[test]
fn cancelled_notification_stops_the_handler_without_a_reply() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(7, "test_block", json!({"tag":"cancel-7","ms":3_000}));
    thread::sleep(Duration::from_millis(50));
    let sent = Instant::now();
    client
        .send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}));
    let (cancelled, at) = exit_of("cancel-7").expect("handler returned");
    assert!(cancelled && at.duration_since(sent) < Duration::from_millis(500));
    client.send(json!({"jsonrpc":"2.0","id":8,"method":"ping"}));
    let next = client.next();
    assert_eq!(next["id"], 8, "no reply for a cancelled request: {next}");
    client.close().unwrap();
}

#[test]
fn deadline_cancels_the_running_job() {
    let mut client = start(None, "a");
    client.init(json!({}));
    let sent = Instant::now();
    client.call(
        1,
        "test_block",
        json!({"tag":"deadline-run","ms":3_000,"budget_ms":200}),
    );
    let payload = client.payload(1);
    assert_eq!(payload["error"]["code"], "TIMEOUT");
    assert!(sent.elapsed() < Duration::from_millis(1_000));
    let (cancelled, at) = exit_of("deadline-run").expect("handler returned");
    assert!(cancelled && at.duration_since(sent) < Duration::from_millis(1_000));
    client.close().unwrap();
}

#[test]
fn deadline_counts_queue_wait_and_the_slot_stays_held() {
    let mut client = start(None, "a");
    client.init(json!({}));
    for id in 0..crate::config::defaults::DISPATCH_CONCURRENCY as u64 {
        client.call(
            10 + id,
            "test_block",
            json!({"tag":format!("busy-{id}"),"ms":450}),
        );
    }
    let sent = Instant::now();
    client.call(
        1,
        "test_block",
        json!({"tag":"queued","ms":10,"budget_ms":300}),
    );
    assert_eq!(client.payload(1)["error"]["code"], "BUSY");
    let waited = sent.elapsed();
    assert!(
        waited >= Duration::from_millis(250) && waited < Duration::from_millis(1_200),
        "{waited:?}"
    );
    for id in 0..crate::config::defaults::DISPATCH_CONCURRENCY as u64 {
        assert_eq!(client.payload(10 + id)["ok"], true);
    }
    thread::sleep(Duration::from_millis(50));
    assert!(
        EXITS.lock().unwrap().iter().all(|(t, ..)| t != "queued"),
        "an expired queued job must not run"
    );
    client.close().unwrap();
}

#[test]
fn release_limits_and_lane_cost_are_explicit() {
    assert!(super::cheap_call(
        "search",
        &json!({"query":"needle_alpha"})
    ));
    assert!(!super::cheap_call("search", &json!({"query":"e"})));
    assert!(!super::cheap_call(
        "search",
        &json!({"query":"needle_alpha","limit":100000,"compact":false})
    ));
    assert!(!super::cheap_call(
        "search",
        &json!({"query":"needle_alpha","compact":false})
    ));
}

#[test]
fn large_reads_preview_and_missing_refs_are_named_in_live_and_indexed_results() {
    let mut client = start(None, "a");
    let file = client.root().join("a/large.py");
    let mut source = String::from(
        "class Large:\n    \"\"\"Top-level API documentation.\"\"\"\n    def initialize(self):\n        return 1\n\n",
    );
    source.push_str("    def other(self):\n");
    for i in 0..180 {
        source.push_str(&format!(
            "        item_{i} = 'deliberately long source text in the fixture'\n"
        ));
    }
    std::fs::write(&file, &source).unwrap();
    client.init(json!({}));
    for offset in [0, 10] {
        if offset == 10 {
            client.call(9, "references", json!({"kind":"imports","path":"large.py"}));
            assert_eq!(client.payload(9)["ok"], true);
        }
        let absent = "missing.py:7-8";
        client.call(
            offset + 1,
            "read",
            json!({"refs":["large.py::Large#class",absent]}),
        );
        let result = client.payload(offset + 1);
        let preview = &result["data"]["items"][0];
        assert_eq!(preview["truncated"], true, "{preview}");
        assert_eq!(preview["signature"], "class Large:");
        assert!(
            preview["docstring"]
                .as_str()
                .unwrap_or_default()
                .contains("API documentation"),
            "{preview}"
        );
        assert!(
            preview["outline"].to_string().contains("Large.other"),
            "{preview}"
        );
        assert_eq!(preview["follow_up"]["tool"], "read");
        assert!(preview["text"].as_str().unwrap().len() < 1_500);
        let missing = result["data"]["missing"].as_str().unwrap_or_default();
        assert!(
            missing.contains(absent) && missing.contains("NOT_FOUND") && !missing.contains('\n'),
            "{result}"
        );
        client.call(offset + 2, "read", preview["follow_up"]["args"].clone());
        let rest = client.payload(offset + 2);
        assert!(
            rest["data"]["items"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("item_179")),
            "{rest}"
        );
        client.call(
            offset + 3,
            "read",
            json!({"refs":["large.py:1-186"],"full":true}),
        );
        let full = client.payload(offset + 3);
        assert!(
            full["data"]["items"][0]["text"]
                .as_str()
                .is_some_and(|text| text.len() > 6000),
            "{full}"
        );
        client.call(
            offset + 4,
            "read",
            json!({"refs":["large.py:1-186"],"fresh":true}),
        );
        let range = client.payload(offset + 4);
        assert_eq!(
            range["data"]["items"][0]["text"], full["data"]["items"][0]["text"],
            "{range}"
        );
    }
    client.close().unwrap();
}

#[test]
fn health_caps_top_n_explicitly() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(1, "health", json!({"analysis":"hotspots", "top_n":100000}));
    let body = client.payload(1);
    assert!(
        body["warnings"].as_array().is_some_and(|warnings| warnings
            .iter()
            .any(|w| w == "LIMIT_CAPPED" || w["code"] == "LIMIT_CAPPED")),
        "{body}"
    );
    client.close().unwrap();
}

#[test]
fn detached_analysis_has_no_hidden_deadline() {
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        super::run_background_analysis(Box::new(move || {
            let bounded = super::CURRENT
                .with(|p| p.borrow().as_ref().is_some_and(|c| c.deadline().is_some()));
            tx.send(bounded).unwrap();
        }))
    });
    assert!(!rx.recv_timeout(Duration::from_secs(1)).unwrap());
    worker.join().unwrap();
}

#[test]
fn anchored_scope_agrees_across_search_modes() {
    let mut client = start(None, "a");
    let root = client.root().join("a");
    for path in [
        "src/a.py",
        "src/b.py",
        "src/a.pyi",
        "lib/src/a.py",
        "tools/calibrate.py",
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "def target():\n    return 'find target'\n").unwrap();
    }
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"src/lib.rs"}),
    );
    assert_eq!(client.payload(1)["ok"], true);
    for (id, (mode, scope, expected)) in [
        ("keyword", "src/a.py", vec!["src/a.py"]),
        ("regex", "src/a.py", vec!["src/a.py"]),
        ("nl", "src/a.py", vec!["src/a.py"]),
        ("keyword", "lib", vec!["lib/src/a.py"]),
        ("regex", "src/{a,b}.py", vec!["src/a.py", "src/b.py"]),
        ("keyword", "src/{a,b}.py", vec!["src/a.py", "src/b.py"]),
        ("keyword", "**/a.py", vec!["lib/src/a.py", "src/a.py"]),
    ]
    .into_iter()
    .enumerate()
    {
        let id = id as u64 + 2;
        client.call(
            id,
            "search",
            json!({"mode":mode,"scope":scope,"query":"target","limit":100000}),
        );
        let body = client.payload(id);
        let mut files: Vec<_> = body["data"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        files.sort_unstable();
        assert_eq!(files, expected, "{mode} {scope} {body}");
        assert!(
            body["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w == "LIMIT_CAPPED" || w["code"] == "LIMIT_CAPPED"),
            "{body}"
        );
    }
    client.close().unwrap();
}

#[test]
fn a_directory_outline_returns_a_clear_error() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(10, "outline", json!({"path":"src"}));
    let answer = client.payload(10);
    assert_eq!(answer["error"]["code"], "NOT_A_FILE", "{answer}");
    client.close().unwrap();
}

#[cfg(unix)]
#[test]
fn local_paths_accept_backslashes_and_an_absolute_workspace_alias() {
    let mut client = start(None, "a");
    let alias = client.root().join("alias");
    std::os::unix::fs::symlink(client.root().join("a"), &alias).unwrap();
    client.init(json!({}));
    for (id, reference) in [
        (1, r"src\lib.rs:1-3".to_owned()),
        (2, format!("{}/src/lib.rs:1-3", alias.display())),
    ] {
        client.call(id, "read", json!({"refs":[reference],"fresh":true}));
        let answer = client.payload(id);
        assert!(
            answer["data"]["items"][0]["text"]
                .as_str()
                .is_some_and(|s| s.contains("needle_alpha")),
            "{answer}"
        );
    }
    client.close().unwrap();
}

#[test]
fn eof_with_work_outstanding_shuts_down_and_stops_it() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(1, "test_block", json!({"tag":"eof","ms":4_000}));
    thread::sleep(Duration::from_millis(50));
    let closed = Instant::now();
    client.close().unwrap();
    assert!(closed.elapsed() < Duration::from_millis(1_000));
    assert!(exit_of("eof").expect("handler returned").0);
}

#[test]
fn handler_panic_is_reported_and_the_server_keeps_serving() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(1, "test_panic", json!({}));
    assert_eq!(client.payload(1)["error"]["code"], "HANDLER_PANIC");
    client.send(json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
    assert_eq!(client.reply(json!(2))["result"], json!({}));
    client.close().unwrap();
}

#[test]
fn subfolder_start_uses_the_git_root() {
    let mut client = start(None, "a/sub");
    client.init(json!({}));
    client.call(1, "search", json!({"query":"needle_alpha"}));
    let text = client.payload(1).to_string();
    assert!(text.contains("src/lib.rs"), "{text}");
    client.close().unwrap();
}

#[test]
fn simultaneous_first_calls_all_answer() {
    let mut client = start(None, "a");
    client.init(json!({}));
    for id in 1..=3 {
        client.call(id, "search", json!({"query":"needle_alpha"}));
    }
    client.call(4, "outline", json!({"view":"file","path":"src/lib.rs"}));
    client.call(
        5,
        "references",
        json!({"kind":"importers","path":"src/lib.rs"}),
    );
    for id in 1..=4 {
        let payload = client.payload(id);
        assert_eq!(payload["ok"], true, "{payload}");
        assert!(payload.to_string().contains("needle_alpha"), "{payload}");
    }
    let graph = client.payload(5);
    assert_eq!(graph["ok"], true, "{graph}");
    assert!(
        graph.get("index").is_none(),
        "graph tools answer from the finished index"
    );
    client.close().unwrap();
}

#[test]
fn workspace_error_is_shown_on_every_call() {
    let mut client = start(Some(PathBuf::from("/tmp")), "a");
    client.init(json!({}));
    for id in 1..=2 {
        client.call(id, "search", json!({"query":"x"}));
        let payload = client.payload(id);
        assert_eq!(payload["error"]["code"], "PATH_UNTRUSTED", "{payload}");
    }
    client.close().unwrap();
}

#[test]
fn client_roots_choose_the_workspace() {
    let mut client = start(None, "a/sub");
    client.init(json!({"roots":{"listChanged":false}}));
    let request = client.next();
    assert_eq!(request["method"], "roots/list");
    let other = client.root().join("b/sub");
    client.call(1, "search", json!({"query":"needle_beta"}));
    client.send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"roots":[{"uri":format!("file://{}", other.display())}]}}));
    let text = client.payload(1).to_string();
    assert!(text.contains("src/lib.rs"), "{text}");
    client.call(2, "search", json!({"query":"needle_alpha"}));
    let text = client.payload(2).to_string();
    assert!(!text.contains("src/lib.rs"), "{text}");
    client.close().unwrap();
}

#[test]
fn file_uris_decode() {
    assert_eq!(
        super::file_uri("file:///a%20b/c"),
        Some(PathBuf::from("/a b/c"))
    );
    assert_eq!(
        super::file_uri("file://localhost/x"),
        Some(PathBuf::from("/x"))
    );
    assert_eq!(super::file_uri("https://x/y"), None);
}

#[test]
fn stdio_rejects_internal_tool_names() {
    let mut client = start(None, "a/sub");
    client.init(json!({}));
    for (n, tool) in [
        "catalog_sources",
        "manage_indexes",
        "ingest_sources",
        "read_content",
    ]
    .into_iter()
    .enumerate()
    {
        let id = (n + 1) as u64;
        client.call(id, tool, json!({"release_check_invalid_arg": true}));
        assert_eq!(client.payload(id)["error"]["code"], "NOT_FOUND", "{tool}");
    }
}

#[test]
fn stdio_invalid_utf8_reports_parse_error_and_continues() {
    let mut client = start(None, "a/sub");
    client.init(json!({}));
    client.input.as_mut().unwrap().write_all(b"\xff\n").unwrap();
    client.send(json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
    assert_eq!(client.reply(Value::Null)["error"]["code"], -32700);
    assert_eq!(client.reply(json!(1))["result"], json!({}));
    // JSON containing a lone surrogate is a parse error rather than a stream error.
    let input = client.input.as_mut().unwrap();
    let malformed = r#"{"jsonrpc":"2.0","id":2,"method":"ping","text":"\ud800"}"#;
    writeln!(input, "{malformed}").unwrap();
    client.send(json!({"jsonrpc":"2.0","id":3,"method":"ping"}));
    assert_eq!(client.reply(Value::Null)["error"]["code"], -32700);
    assert_eq!(client.reply(json!(3))["result"], json!({}));
}

#[test]
fn stdio_cancelled_read_does_not_seed_stubs() {
    let mut client = start(None, "a");
    client.init(json!({}));
    let refs = json!(["src/lib.rs:1-3"]);
    client.call(1, "read", json!({"refs":refs,"test_delay_reply":true}));
    assert!(exit_of("read-ready").is_some());
    client
        .send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    assert!(exit_of("read-released").unwrap().0);
    client.call(2, "read", json!({"refs":refs}));
    let first = client.payload(2);
    assert!(first["data"]["items"][0]["text"].is_string(), "{first}");
    client.call(3, "read", json!({"refs":refs}));
    assert_eq!(
        client.payload(3)["data"]["items"][0]["unchanged_since"],
        first["call"]
    );
}

#[test]
fn stdio_invalid_regex_and_range_are_invalid_arguments() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(1, "search", json!({"mode":"regex","query":"("}));
    client.call(2, "read", json!({"refs":["src/lib.rs:3-1"]}));
    client.call(3, "read", json!({"refs":["src/lib.rs:0"]}));
    for id in 1..=3 {
        let response = client.payload(id);
        assert_eq!(response["error"]["code"], "INVALID_ARGUMENT", "{response}");
    }
}

#[test]
fn stdio_start_without_project_requires_a_workspace() {
    let mut client = start(None, "");
    client.init(json!({}));
    client.call(1, "search", json!({"query":"needle_alpha"}));
    let response = client.payload(1);
    assert_eq!(response["error"]["code"], "NO_WORKSPACE", "{response}");
}

#[test]
fn stdio_drains_tool_reply_after_end_of_input() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(1, "test_block", json!({"tag":"eof-drained","ms":40}));
    drop(client.input.take());
    assert_eq!(client.payload(1)["ok"], true);
    client.close().unwrap();
}

#[test]
fn stdio_search_discloses_skipped_files_in_scope() {
    let mut client = start(None, "a");
    let root = client.root().join("a");
    std::fs::write(root.join("src/latin.rs"), b"fn undecodable() {} // \xff\n").unwrap();
    std::fs::File::create(root.join("src/large.rs"))
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"src/lib.rs"}),
    );
    assert_eq!(client.payload(1)["ok"], true);
    for (id, scope) in [(2, "**/latin.rs"), (3, "src/large.rs"), (4, "src/lib.rs")] {
        client.call(
            id,
            "search",
            json!({"query":"missingSymbol", "scope":scope}),
        );
        let response = client.payload(id);
        assert_eq!(
            response["warnings"]
                .as_array()
                .is_some_and(|warnings| warnings
                    .iter()
                    .any(|w| w["code"] == "INDEX_FILES_SKIPPED")),
            id != 4,
            "{response}"
        );
    }
}

#[test]
fn stdio_unusable_index_falls_back_to_live_files() {
    let mut client = start(None, "a");
    let index = client.root().join("index");
    // Replace the empty fixture layout with a regular file so the failure works for root as well.
    std::fs::remove_dir_all(&index).unwrap();
    std::fs::write(&index, "unusable as a directory").unwrap();
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"src/lib.rs"}),
    );
    let error = client.payload(1);
    assert_eq!(error["error"]["code"], "INDEX_UNAVAILABLE", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains(index.to_str().unwrap())
    );
    client.call(2, "outline", json!({"view":"file","path":"src/lib.rs"}));
    let live = client.payload(2);
    assert_eq!(live["index"], "unavailable", "{live}");
    assert_eq!(live["data"]["symbols"][0][2], "needle_alpha#function");
}

#[test]
fn index_startup_retries_after_storage_is_available_again() {
    let mut client = start(None, "a");
    let index = client.root().join("index");
    std::fs::remove_dir_all(&index).unwrap();
    std::fs::write(&index, "unavailable until removed").unwrap();
    client.init(json!({}));
    let args = json!({"kind":"imports","path":"src/lib.rs"});
    client.call(1, "references", args.clone());
    assert_eq!(client.payload(1)["error"]["code"], "INDEX_UNAVAILABLE");
    std::fs::remove_file(index).unwrap();
    thread::sleep(Duration::from_millis(2100));
    client.call(2, "references", args);
    let answer = client.payload(2);
    assert_eq!(answer["ok"], true, "{answer}");
    client.close().unwrap();
}

#[test]
fn stdio_rejects_an_overlimit_frame_and_accepts_the_next() {
    let mut client = start(None, "a");
    client.init(json!({}));
    let input = client.input.as_mut().unwrap();
    input.write_all(&vec![b' '; MAX_FRAME_BYTES + 2]).unwrap();
    input.write_all(b"\n").unwrap();
    client.send(json!({"jsonrpc":"2.0","id":1,"method":"ping"}));
    let error = client.reply(Value::Null);
    assert_eq!(error["error"]["code"], -32700);
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("exceeds")
    );
    assert_eq!(client.reply(json!(1))["result"], json!({}));
}

#[test]
fn stdio_resolves_python_method_of_aliased_import() {
    let mut client = start(None, "a");
    let root = client.root().join("a");
    std::fs::create_dir(root.join("pkg")).unwrap();
    for (name, body) in [
        (
            "a.py",
            "class Alpha:\n    def run(self):\n        return 1\n",
        ),
        (
            "b.py",
            "class Beta:\n    def run(self):\n        return 2\n",
        ),
        (
            "caller.py",
            "from pkg.a import Alpha as Beta\n\ndef caller():\n    return Beta().run()\n",
        ),
    ] {
        std::fs::write(root.join("pkg").join(name), body).unwrap();
    }
    client.init(json!({}));
    // References answer from live text while the index builds; health waits for the index.
    client.call(3, "health", json!({"analysis":"hotspots"}));
    client.payload(3);
    client.call(
        1,
        "references",
        json!({"kind":"symbol","ref":"pkg/a.py::Alpha.run#method"}),
    );
    let right = client.payload(1);
    client.call(
        2,
        "references",
        json!({"kind":"symbol","ref":"pkg/b.py::Beta.run#method"}),
    );
    assert_eq!(
        right["data"]["files"]["pkg/caller.py"][0][2], "call",
        "{right}"
    );
    let wrong = client.payload(2);
    assert!(
        wrong["data"]["files"].get("pkg/caller.py").is_none(),
        "{wrong}"
    );
}

#[test]
fn round6_keyword_burst_answers_while_analysis_is_queued() {
    let mut client = start(None, "a");
    client.init(json!({}));
    for id in 10..14 {
        client.call(id, "test_block", json!({"ms":900}));
    }
    for id in 1..=8 {
        let query = if id % 2 == 0 {
            format!("missing_name_{id}")
        } else {
            format!("missing phrase {id}")
        };
        client.call(id, "search", json!({"query":query,"budget_ms":400}));
    }
    client.call(9, "read", json!({"refs":["src/lib.rs:1-3"]}));
    assert_eq!(client.payload(9)["ok"], true);
    for id in 1..=8 {
        let answer = client.payload(id);
        assert_eq!(answer["ok"], true, "{answer}");
    }
    client.close().unwrap();
}

#[test]
fn a_file_read_can_finish_while_analysis_is_queued() {
    let mut client = start(None, "a");
    client.init(json!({}));
    for id in 10..14 {
        client.call(id, "test_block", json!({"ms":500}));
    }
    client.call(1, "read", json!({"refs":["src/lib.rs:1-3"]}));
    let response = client.next();
    assert_eq!(response["id"], 1, "{response}");
    assert_eq!(response["result"]["isError"], false);
    client.close().unwrap();
}

#[test]
fn client_root_selection_excludes_broad_directories() {
    let fixture = tree();
    let project = fixture.path().join("a");
    let Some(home) = dirs::home_dir() else { return };
    let roots = json!([
        {"uri":format!("file://{}",home.display())},
        {"uri":format!("file://{}",project.display())}
    ]);
    assert_eq!(
        super::pick_root(roots.as_array().unwrap(), fixture.path()),
        Some(project)
    );
}

#[test]
fn path_spellings_select_the_same_workspace_files() {
    let mut client = start(None, "a");
    let path = client.root().join("a/src/lib.rs");
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"src/lib.rs"}),
    );
    assert_eq!(client.payload(1)["ok"], true);
    for (id, path) in [(2, "./src//./lib.rs/"), (3, path.to_str().unwrap())] {
        client.call(
            id,
            "outline",
            json!({"view":"file","path":path,"fresh":true}),
        );
        let answer = client.payload(id);
        assert_eq!(
            answer["data"]["symbols"][0][2], "needle_alpha#function",
            "{answer}"
        );
        client.call(
            id + 10,
            "read",
            json!({"refs":[format!("{path}:1-3")],"fresh":true}),
        );
        assert!(
            client.payload(id + 10)["data"]["items"][0]["text"]
                .as_str()
                .unwrap()
                .contains("needle_alpha")
        );
    }
    for (id, mode, scope) in [(4, "keyword", "./src/*.rs"), (5, "regex", "./SRC/")] {
        client.call(
            id,
            "search",
            json!({"mode":mode,"query":"needle_alpha","scope":scope}),
        );
        let answer = client.payload(id);
        assert!(
            answer["data"]["rows"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "{answer}"
        );
    }
    client.call(
        6,
        "search",
        json!({"query":"needle_alpha","scope":"./does-not-exist"}),
    );
    let answer = client.payload(6);
    assert!(
        answer["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "SCOPE_NOT_INDEXED" || w["code"] == "SCOPE_NOT_INDEXED"),
        "{answer}"
    );
}

#[test]
fn skipped_code_is_disclosed_by_graph_tools_and_data_does_not_affect_names() {
    for (skipped, affects_code) in [("src/bad.rs", true), ("src/data.json", false)] {
        let mut client = start(None, "a");
        let root = client.root().join("a");
        std::fs::write(
            root.join(skipped),
            b"fn calls_needle() { needle_alpha(); } // \xff\n",
        )
        .unwrap();
        client.init(json!({}));
        client.call(
            9,
            "references",
            json!({"kind":"imports","path":"src/lib.rs"}),
        );
        assert_eq!(client.payload(9)["ok"], true);
        let reference = "src/lib.rs::needle_alpha#function";
        client.call(1, "references", json!({"kind":"symbol","ref":reference}));
        client.call(
            2,
            "impact",
            json!({"analysis":"blast_radius","ref":reference}),
        );
        for id in 1..=2 {
            let answer = client.payload(id);
            let warned = answer["warnings"].as_array().is_some_and(|warnings| {
                warnings
                    .iter()
                    .any(|w| w == "INDEX_FILES_SKIPPED" || w["code"] == "INDEX_FILES_SKIPPED")
            });
            assert_eq!(warned, affects_code, "{answer}");
        }
        client.call(3, "search", json!({"query":"needle_alpha"}));
        let answer = client.payload(3);
        let warned = answer["warnings"].as_array().is_some_and(|warnings| {
            warnings
                .iter()
                .any(|w| w == "INDEX_FILES_SKIPPED" || w["code"] == "INDEX_FILES_SKIPPED")
        });
        assert_eq!(warned, affects_code, "{answer}");
        client.close().unwrap();
    }
}

#[test]
fn read_budget_covers_a_single_large_symbol() {
    let mut client = start(None, "a");
    let root = client.root().join("a");
    let body = format!(
        "def long_example():\n{}",
        "    value = 'a repeated line in this example'\n".repeat(500)
    );
    std::fs::write(root.join("src/long.py"), body).unwrap();
    client.init(json!({}));
    // Cover both startup file reads and indexed reads.
    let args =
        json!({"refs":["src/long.py::long_example#function"], "max_tokens":200, "fresh":true});
    client.call(1, "read", args.clone());
    client.call(
        2,
        "references",
        json!({"kind":"imports","path":"src/long.py"}),
    );
    assert_eq!(client.payload(2)["ok"], true);
    client.call(3, "read", args);
    for id in [1, 3] {
        let answer = client.payload(id);
        assert_eq!(answer["ok"], true, "{answer}");
        assert!(
            answer.to_string().len() < 2000,
            "oversized read {}",
            answer.to_string().len()
        );
        assert!(
            answer["data"]["items"][0]["truncated"] == true
                || answer["warnings"]
                    .as_array()
                    .is_some_and(|warnings| warnings
                        .iter()
                        .any(|w| w["code"] == "TOKEN_BUDGET_EXCEEDED")),
            "{answer}"
        );
    }
}

#[test]
fn quality_signal_reports_pending_then_returns_the_completed_analysis() {
    let mut client = start(None, "a");
    client.init(json!({}));
    client.call(
        1,
        "references",
        json!({"kind":"imports","path":"src/lib.rs"}),
    );
    assert_eq!(client.payload(1)["ok"], true);
    let args = json!({"analysis":"quality_signal", "scope":"src"});
    client.call(2, "health", args.clone());
    let first = client.payload(2);
    assert_eq!(first["data"]["status"], "computing", "{first}");
    for id in 3..103 {
        client.call(id, "health", args.clone());
        let answer = client.payload(id);
        if answer["data"]["status"] != "computing" {
            assert_eq!(answer["ok"], true, "{answer}");
            assert!(answer["data"]["structural_score"].is_number(), "{answer}");
            client.call(
                103,
                "health",
                json!({"analysis":"quality_signal", "scope":"src", "fresh":true}),
            );
            let refresh = client.payload(103);
            assert_eq!(refresh["data"]["status"], "computing", "{refresh}");
            client.close().unwrap();
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("quality analysis did not finish");
}

#[test]
fn an_overlimit_frame_keeps_an_id_already_read() {
    let mut client = start(None, "a");
    client.init(json!({}));
    let input = client.input.as_mut().unwrap();
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"example\",\"method\":\"ping\",\"data\":\"")
        .unwrap();
    input.write_all(&vec![b'a'; MAX_FRAME_BYTES]).unwrap();
    input.write_all(b"\"}\n").unwrap();
    assert_eq!(client.next()["id"], "example");
}

#[path = "rpc_code/tests.rs"]
mod code_profile;
