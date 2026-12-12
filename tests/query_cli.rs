use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Output, Stdio};

use serde_json::{Value, json};
use symslice_engine::{config::AppConfig, server_support::repo_id::normalize_repo_id};
use symslice_storage::storage::IndexStore;

const BINARY: &str = env!("CARGO_BIN_EXE_symslice-mcp");

struct Fixture {
    root: tempfile::TempDir,
    workspace: PathBuf,
    cli: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("project");
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::create_dir(workspace.join("nested")).unwrap();
        std::fs::write(
            workspace.join("code.py"),
            "def greeting(name):\n    return 'Hello, ' + name\n\ndef entry():\n    return greeting('Ada')\n",
        )
        .unwrap();
        let cli = root.path().join("symslice");
        symlink(BINARY, &cli).unwrap();
        Self {
            root,
            workspace,
            cli,
        }
    }

    fn command(&self, binary: &std::path::Path) -> Command {
        let mut command = Command::new(binary);
        command
            .current_dir(self.workspace.join("nested"))
            .env("SYMSLICE_INDEX_DIR", self.root.path().join("index"))
            .env("RAYON_NUM_THREADS", "2")
            .env_remove("RUST_LOG");
        command
    }

    fn query(&self, args: &[&str]) -> Output {
        let output = self.command(&self.cli).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        output
    }

    fn search(&self, query: &str) -> Value {
        serde_json::from_slice(&self.query(&["--json", "search", query]).stdout).unwrap()
    }

    fn store(&self) -> IndexStore {
        let config = AppConfig::new(self.root.path().join("index"));
        IndexStore::open_existing(config.repo_db_path(&normalize_repo_id(&self.workspace)))
            .unwrap()
            .unwrap()
    }

    fn follow(&self, output: &str) -> String {
        let next = output
            .lines()
            .find_map(|line| line.strip_prefix("Next: "))
            .unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let path =
            std::iter::once(self.root.path().to_path_buf()).chain(std::env::split_paths(&path));
        let result = self
            .command(std::path::Path::new("sh"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .args(["-c", next])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap()
    }
}

struct Mcp {
    child: Child,
    reader: BufReader<ChildStdout>,
    id: u32,
}

impl Mcp {
    fn start(fixture: &Fixture) -> Self {
        let mut child = fixture
            .command(std::path::Path::new(BINARY))
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let mut server = Self {
            child,
            reader,
            id: 0,
        };
        server.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{}}),
        );
        server.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        server.tool("health", json!({"analysis":"hotspots"}));
        server
    }

    fn send(&mut self, message: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        let mut line = String::new();
        loop {
            assert!(self.reader.read_line(&mut line).unwrap() > 0);
            let response: Value = serde_json::from_str(&line).unwrap();
            if response["id"] == self.id {
                assert!(response.get("error").is_none(), "{response}");
                return response["result"].clone();
            }
            line.clear();
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request("tools/call", json!({"name":name,"arguments":arguments}));
        let mut answer: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        // The MCP connection adds a call number for session-memory stubs.
        answer.as_object_mut().unwrap().remove("call");
        assert_eq!(answer["ok"], true, "{name}: {answer}");
        answer
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn six_cli_commands_match_mcp() {
    let fixture = Fixture::new();
    let cold = fixture.query(&["--json", "search", "greeting"]);
    let progress = String::from_utf8(cold.stderr).unwrap();
    assert_eq!(
        progress.matches("Building index for").count(),
        1,
        "{progress}"
    );
    let mut mcp = Mcp::start(&fixture);
    let cases: &[(&[&str], &str, Value)] = &[
        (
            &[
                "search", "greeting", "--mode", "keyword", "--scope", "*.py", "--limit", "1",
            ],
            "search",
            json!({"query":"greeting","mode":"keyword","scope":"*.py","limit":1}),
        ),
        (
            &["search", "greet.*name", "--mode", "regex"],
            "search",
            json!({"query":"greet.*name","mode":"regex"}),
        ),
        (
            &["search", "say hello to a person", "--mode", "nl"],
            "search",
            json!({"query":"say hello to a person","mode":"nl"}),
        ),
        (
            &["outline", "code.py"],
            "outline",
            json!({"path":"code.py"}),
        ),
        (&["outline", "--repo"], "outline", json!({})),
        (
            &["read", "code.py:greeting", "code.py:4-5"],
            "read",
            json!({"refs":["code.py::greeting","code.py:4-5"],"fresh":true}),
        ),
        (
            &["refs", "greeting"],
            "references",
            json!({"ref":"greeting"}),
        ),
        (
            &["refs", "code.py::greeting"],
            "references",
            json!({"ref":"code.py::greeting"}),
        ),
        (
            &["impact", "code.py::greeting"],
            "impact",
            json!({"ref":"code.py::greeting"}),
        ),
        (
            &["impact", "code.py::greeting", "--rename", "entry"],
            "impact",
            json!({"ref":"code.py::greeting","analysis":"rename_safety","new_name":"entry"}),
        ),
        (
            &["health", "hotspots"],
            "health",
            json!({"analysis":"hotspots"}),
        ),
    ];
    for (argv, name, args) in cases {
        let mut cmd = vec!["--json"];
        cmd.extend(*argv);
        let result = fixture.query(&cmd);
        assert!(result.stderr.is_empty(), "{argv:?}: {result:?}");
        let cli: Value = serde_json::from_slice(&result.stdout).unwrap();
        let mcp_result = mcp.tool(name, args.clone());
        assert_eq!(cli, mcp_result, "{argv:?}");
        assert!(cli.get("index").is_none(), "{cli}");
    }
    let default_health: Value =
        serde_json::from_slice(&fixture.query(&["health", "--json"]).stdout).unwrap();
    assert_eq!(default_health["ok"], true, "{default_health}");
}

#[test]
fn mcp_read_accepts_single_colon_and_preserves_line_ranges() {
    let fixture = Fixture::new();
    let mut mcp = Mcp::start(&fixture);
    let absolute = fixture.workspace.join("code.py");
    let single = mcp.tool(
        "read",
        json!({"refs":[format!("{}:greeting", absolute.display()),"code.py:4-5"],"fresh":true}),
    );
    let double = mcp.tool(
        "read",
        json!({"refs":["code.py::greeting","code.py:4-5"],"fresh":true}),
    );
    assert_eq!(single, double);
    assert_eq!(single["data"]["items"][1]["lines"], json!([4, 5]));
    assert!(
        single["data"]["items"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Hello, ")
    );
}

#[test]
fn plain_read_groups_paths_and_prints_a_runnable_continuation() {
    let fixture = Fixture::new();
    let path = "long's.py";
    std::fs::write(
        fixture.workspace.join(path),
        format!(
            "def body():\n{}    return 17\n",
            "    value = 'something that takes some room'\n".repeat(150)
        ),
    )
    .unwrap();
    let output = fixture.query(&["read", "long's.py:body", "long's.py:1-1"]);
    let output = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.lines().filter(|line| *line == path).count(),
        1,
        "{output}"
    );
    assert!(output.contains("return 17"), "{output}");
    assert!(fixture.follow(&output).contains("value ="));
}

#[test]
fn plain_search_continues_at_the_next_hit() {
    let fixture = Fixture::new();
    let output = fixture.query(&["search", "greeting", "--mode", "regex", "--limit", "1"]);
    let output = String::from_utf8(output.stdout).unwrap();
    assert!(output.contains("def greeting"), "{output}");
    assert!(output.contains("--cursor="), "{output}");
    let page = fixture.follow(&output);
    assert!(page.contains("return greeting('Ada')"), "{page}");
}

fn assert_declaration(answer: &Value, id: &str) {
    assert_eq!(answer["ok"], true, "{answer}");
    assert!(answer.get("stale").is_none(), "{answer}");
    assert!(
        answer["data"]["rows"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row[5] == id)),
        "{answer}"
    );
}

#[test]
fn shell_search_updates_edits_renames_deletions_and_new_untracked_files() {
    let fixture = Fixture::new();
    assert_declaration(&fixture.search("greeting"), "code.py::greeting#function");
    std::fs::write(
        fixture.workspace.join("code.py"),
        "def publisher_marker():\n    return 17\n",
    )
    .unwrap();
    assert_declaration(
        &fixture.search("publisher_marker"),
        "code.py::publisher_marker#function",
    );
    let store = fixture.store();
    assert!(store.symbols_named("greeting").unwrap().is_empty());

    std::fs::rename(
        fixture.workspace.join("code.py"),
        fixture.workspace.join("nested/moved.py"),
    )
    .unwrap();
    assert_declaration(
        &fixture.search("publisher_marker"),
        "nested/moved.py::publisher_marker#function",
    );
    assert!(!store.file_exists("code.py").unwrap());

    std::fs::remove_file(fixture.workspace.join("nested/moved.py")).unwrap();
    let answer = fixture.search("publisher_marker");
    assert_eq!(answer["data"]["status"], "NO_MATCH", "{answer}");
    assert!(answer.get("stale").is_none());
    assert!(!store.file_exists("nested/moved.py").unwrap());

    std::fs::write(
        fixture.workspace.join("nested/raw.py"),
        "def untracked_marker():\n    return 1\n",
    )
    .unwrap();
    assert_declaration(
        &fixture.search("untracked_marker"),
        "nested/raw.py::untracked_marker#function",
    );
}

#[test]
fn concurrent_shell_searches_publish_one_generation() {
    let fixture = Fixture::new();
    fixture.search("greeting");
    let store = fixture.store();
    let generation = store.index_generation().unwrap().0;
    std::fs::write(
        fixture.workspace.join("code.py"),
        "def concurrency_marker():\n    return 17\n",
    )
    .unwrap();
    let mut command = fixture.command(&fixture.cli);
    command
        .args(["--json", "search", "concurrency_marker"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let first = command.spawn().unwrap();
    let second = command.spawn().unwrap();
    for child in [first, second] {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_declaration(
            &serde_json::from_slice(&output.stdout).unwrap(),
            "code.py::concurrency_marker#function",
        );
    }
    assert_eq!(store.index_generation().unwrap().0, generation + 1);
}

#[test]
fn same_size_edit_with_restored_mtime_refreshes_the_index() {
    let fixture = Fixture::new();
    fixture.search("greeting");
    let path = fixture.workspace.join("code.py");
    let modified = path.metadata().unwrap().modified().unwrap();
    let source = std::fs::read_to_string(&path)
        .unwrap()
        .replace("greeting", "goodbyes");
    std::fs::write(&path, source).unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    assert_declaration(&fixture.search("goodbyes"), "code.py::goodbyes#function");
    assert!(
        fixture
            .store()
            .symbols_named("greeting")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn shell_search_and_mcp_watcher_share_the_updated_index() {
    let fixture = Fixture::new();
    let mut mcp = Mcp::start(&fixture);
    let store = fixture.store();
    let generation = store.index_generation().unwrap().0;
    std::fs::write(
        fixture.workspace.join("code.py"),
        "def watched_marker():\n    return 17\n",
    )
    .unwrap();
    assert_declaration(
        &fixture.search("watched_marker"),
        "code.py::watched_marker#function",
    );
    let answer = mcp.tool("search", json!({"query":"watched_marker"}));
    assert_declaration(&answer, "code.py::watched_marker#function");
    assert_eq!(store.index_generation().unwrap().0, generation + 1);
}

#[test]
fn exhausted_refresh_budget_lists_stale_files_in_both_formats() {
    let fixture = Fixture::new();
    fixture.search("greeting");
    let store = fixture.store();
    let old = store.index_generation().unwrap();
    let writer = IndexStore::lock_writer(store.db_path(), &|| Ok(())).unwrap();
    std::fs::write(
        fixture.workspace.join("code.py"),
        "def delayed_marker():\n    return 17\n",
    )
    .unwrap();
    for i in 0..6 {
        std::fs::write(
            fixture.workspace.join(format!("new{i}.py")),
            "def new(): pass
",
        )
        .unwrap();
    }
    let answer = fixture.search("greeting");
    assert_eq!(answer["stale"], true, "{answer}");
    assert_eq!(
        answer["stale_files"],
        json!([
            "code.py", "new0.py", "new1.py", "new2.py", "new3.py", "new4.py", "new5.py"
        ])
    );
    let output = fixture.query(&["search", "greeting"]);
    // Freshness notes go to stderr; stdout keeps only results for pipes.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "index stale (7 files remaining, including code.py, new0.py, new1.py, new2.py, new3.py)"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("new5.py"), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("index stale"));
    assert_eq!(store.index_generation().unwrap(), old);
    drop(writer);
    assert_declaration(
        &fixture.search("delayed_marker"),
        "code.py::delayed_marker#function",
    );
}

#[test]
fn shell_reports_missing_results_without_changing_the_json_envelope() {
    let fixture = Fixture::new();
    for args in [
        ["read", "code.py::absent"],
        ["outline", "missing.py"],
        ["refs", "absent"],
    ] {
        let output = fixture
            .command(&fixture.cli)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
    }
    fixture.query(&["read", "code.py::absent", "code.py::greeting"]);
    fixture.query(&["refs", "greeting"]);
    fixture.query(&["refs", "entry"]);
    fixture.query(&["refs", "entry", "--scope", "nested/**"]);
    std::fs::remove_file(fixture.workspace.join("code.py")).unwrap();
    let output = fixture
        .command(&fixture.cli)
        .args(["read", "code.py::greeting"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NOT_FOUND: Could not read 'code.py'"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[test]
fn shell_validates_options_and_omits_safe_confidence() {
    let fixture = Fixture::new();
    for (args, message) in [
        (&["search", ""][..], "non-empty query"),
        (&["search", "   "][..], "non-empty query"),
        (
            &["search", "greeting", "--limit", "-1"][..],
            "--limit requires a positive integer",
        ),
    ] {
        let output = fixture.command(&fixture.cli).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
    }
    let output = fixture.query(&["--json", "--json", "search", "greeting"]);
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["ok"], true);
    let output = fixture.query(&["search", "greeting"]);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("confidence=safe"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("confidence=safe"));
}

#[test]
fn bulk_shell_refresh_converges_with_same_size_edits_and_restored_mtimes() {
    let fixture = Fixture::new();
    for i in 0..300 {
        std::fs::write(
            fixture.workspace.join(format!("bulk{i:03}.py")),
            "def before(): pass
",
        )
        .unwrap();
    }
    fixture.search("greeting");
    let store = fixture.store();
    let generation = store.index_generation().unwrap().0;
    for i in 0..300 {
        let path = fixture.workspace.join(format!("bulk{i:03}.py"));
        let modified = path.metadata().unwrap().modified().unwrap();
        std::fs::write(
            &path,
            "def edited(): pass
",
        )
        .unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }
    let mut previous = 300;
    for _ in 0..300 {
        let answer = fixture.search("greeting");
        let pending = answer["stale_files"].as_array().map_or(0, Vec::len);
        assert!(pending < previous, "{previous} -> {pending}");
        assert_eq!(store.symbols_named("edited").unwrap().len(), 300 - pending);
        if pending == 0 {
            break;
        }
        previous = pending;
    }
    assert_eq!(store.symbols_named("edited").unwrap().len(), 300);
    assert!(store.index_generation().unwrap().0 > generation + 1);
}

#[test]
fn shell_refresh_publishes_topology_changes_in_one_generation() {
    let fixture = Fixture::new();
    let branch = fixture.workspace.join("branch");
    let parked = fixture.root.path().join("parked");
    std::fs::create_dir(&branch).unwrap();
    for i in 0..20 {
        std::fs::write(
            branch.join(format!("module{i}.py")),
            "def branch_symbol(): pass
",
        )
        .unwrap();
    }
    fixture.search("greeting");
    let store = fixture.store();
    let generation = store.index_generation().unwrap().0;
    std::fs::rename(&branch, &parked).unwrap();
    let answer = fixture.search("branch_symbol");
    assert!(answer.get("stale").is_none(), "{answer}");
    assert!(store.symbols_named("branch_symbol").unwrap().is_empty());
    assert_eq!(store.index_generation().unwrap().0, generation + 1);
    std::fs::rename(&parked, &branch).unwrap();
    let answer = fixture.search("branch_symbol");
    assert!(answer.get("stale").is_none(), "{answer}");
    assert_eq!(store.symbols_named("branch_symbol").unwrap().len(), 20);
    assert_eq!(store.index_generation().unwrap().0, generation + 2);
}
