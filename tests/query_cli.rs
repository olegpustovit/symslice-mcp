use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Output, Stdio};

use serde_json::{Value, json};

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
    assert!(fixture.follow(&output).contains("return 17"));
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
