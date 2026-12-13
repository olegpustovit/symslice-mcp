use super::*;

fn fixture(client: &Client) {
    let src = client.root().join("a/src");
    std::fs::write(src.join("lib.rs"),
        "mod dep;\npub fn needle_alpha() -> u32 {\n    helper() + dep::other()\n}\nfn helper() -> u32 { 7 }\n").unwrap();
    std::fs::write(src.join("dep.rs"), "pub fn other() -> u32 { 3 }\n").unwrap();
}

const ALPHA: &str = "src/lib.rs::needle_alpha#function";
const HELPER: &str = "src/lib.rs::helper#function";

#[test]
fn code_profile_tools_and_graph_helpers() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    fixture(&client);
    assert!(
        client.init(json!({}))["result"]["instructions"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .count()
            < 100
    );
    client.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
    let list = client.reply(json!(1));
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["code.run", "describe"]);
    client.call(2, "unknown", json!({}));
    assert_eq!(client.payload(2)["error"]["code"], "NOT_FOUND");
    client.call(20, "search", json!({"query":"needle_alpha"}));
    assert_eq!(client.payload(20)["error"]["code"], "NOT_FOUND");
    client.call(
        3,
        "code.run",
        json!({"code":format!(r#"
        const callers = symslice.callers({HELPER:?});
        const callees = symslice.callees({ALPHA:?});
        const symbols = symslice.symbols('src/lib.rs');
        return {{callers,callees,symbols, imports:symslice.imports('src/lib.rs'),
                  importers:symslice.importers('src/dep.rs')}};
    "#)}),
    );
    let reply = client.payload(3);
    assert!(reply.get("error").is_none(), "{reply}");
    let value = &reply["result"];
    assert_eq!(value["callers"][0]["ref"], ALPHA, "{reply}");
    assert!(
        value["callees"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["ref"] == HELPER),
        "{reply}"
    );
    assert!(
        value["symbols"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["ref"] == ALPHA),
        "{reply}"
    );
    assert_eq!(value["imports"]["items"], json!(["src/dep.rs"]), "{reply}");
    assert_eq!(
        value["importers"]["items"],
        json!(["src/lib.rs"]),
        "{reply}"
    );
    client.close().unwrap();
}

#[test]
fn code_host_tool_results_match_direct_and_keep_memory_local() {
    let mut direct = start(None, "a");
    let mut code = start_with_profile(None, "a", ToolProfile::Code);
    for client in [&mut direct, &mut code] {
        fixture(client);
        client.init(json!({}));
    }
    direct.call(1, "health", json!({"analysis":"hotspots","top_n":1}));
    code.call(
        1,
        "code.run",
        json!({"code":"return symslice.health({analysis: 'hotspots', top_n:1});"}),
    );
    assert_eq!(code.payload(1)["result"]["ok"], direct.payload(1)["ok"]);
    for (i, tool, args) in [
        (2, "search", json!({"query":"needle_alpha","limit":1})),
        (3, "outline", json!({"view":"file","path":"src/lib.rs"})),
        (4, "read", json!({"refs":[ALPHA]})),
        (5, "references", json!({"ref":HELPER})),
        (6, "impact", json!({"ref":HELPER})),
        (7, "health", json!({"analysis":"hotspots","top_n":2})),
    ] {
        direct.call(i, tool, args.clone());
        let want = direct.payload(i);
        assert_eq!(want["ok"], true, "direct {tool} {want}");
        let expression = match tool {
            "search" | "read" => format!("symslice.{tool}({args}).data"),
            _ => format!("symslice.{tool}({args})"),
        };
        let expression = if matches!(tool, "search" | "read") {
            format!("({{ok: true, data: {expression}}})")
        } else {
            expression
        };
        let script =
            format!("return [{expression}, {expression}, symslice.call({tool:?}, {args})];");
        code.call(i, "code.run", json!({"code":script}));
        let result = code.payload(i);
        assert_eq!(result.as_object().unwrap().len(), 1, "{result}");
        for item in result["result"].as_array().unwrap() {
            assert_eq!(item["ok"], true, "{tool} {result}");
            let mut item_data = item["data"].clone();
            // JS has one Number representation; JSON.stringify writes 0.0 as 0.
            if tool == "health" {
                for hotspot in item_data["hotspots"].as_array_mut().unwrap() {
                    hotspot["hotspot_score"] = json!(hotspot["hotspot_score"].as_f64().unwrap());
                }
            }
            assert_eq!(item_data, want["data"], "{tool} {result}");
            assert!(!item.to_string().contains("unchanged_since"));
        }
        if matches!(tool, "read" | "outline") {
            code.call(
                i + 10,
                "code.run",
                json!({"code":format!("return {expression};")}),
            );
            let repeat = code.payload(i + 10);
            assert_eq!(repeat["result"]["data"], want["data"], "{repeat}");
        }
    }
    direct.close().unwrap();
    code.close().unwrap();
}

#[test]
fn code_error_keeps_fix_and_line_and_bounds_output() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    client.init(json!({}));
    client.call(
        1,
        "code.run",
        json!({"code":"console.log('before');\nsymslice.search({mode:'nl'});"}),
    );
    let wire = client.reply(json!(1));
    assert_eq!(wire["result"]["isError"], true);
    let value: Value =
        serde_json::from_str(wire["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT", "{value}");
    assert_eq!(
        value["error"]["fix"], "'query' is a required property",
        "{value}"
    );
    assert_eq!(value["error"]["line"], 2, "{value}");
    assert_eq!(value["logs"], json!(["before"]));
    assert_eq!(value["calls"][0]["ok"], false);
    client.call(
        2,
        "code.run",
        json!({"code":"return symslice.call('manage_indexes', {});"}),
    );
    assert_eq!(client.payload(2)["error"]["code"], "UNKNOWN_TOOL");
    client.call(3,"code.run",json!({"code":"console.log('first'); console.log('x'.repeat(100000)); return 'x'.repeat(100000);"}));
    let big = client.payload(3);
    assert_eq!(big["error"]["code"], "CODE_OUTPUT", "{big}");
    assert_eq!(big["truncated"], true);
    assert_eq!(big["logs"][0], "first");
    assert!(big.to_string().len() <= 32 * 1024);
    client.close().unwrap();
}

#[test]
fn code_notification_stops_an_active_host_call() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    client.init(json!({}));
    let script = r#"symslice.search({query:'x', test_block:true, tag:'code-cancel', ms:3000});"#;
    client.call(1, "code.run", json!({"code":script}));
    assert!(exit_of("code-cancel-entered").is_some());
    client
        .send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    assert!(exit_of("code-cancel").unwrap().0);
    client.close().unwrap();
    assert!(!client.output.try_iter().any(|message| message["id"] == 1));
}

#[test]
fn code_admission_preserves_direct_tool_capacity() {
    let mut client = start_with_profile(None, "a", ToolProfile::Both);
    client.init(json!({}));
    for (id, tag) in [(1, "admission-first"), (2, "admission-second")] {
        client.call(
            id,
            "code.run",
            json!({"code":format!(
                "symslice.search({{query:'x', test_block:true, tag:{tag:?}, ms:3000}});"
            )}),
        );
        assert!(exit_of(&format!("{tag}-entered")).is_some());
    }
    client.call(3, "code.run", json!({"code":"return 1;"}));
    assert_eq!(client.payload(3)["error"]["code"], "BUSY");
    client.call(4, "health", json!({"analysis":"hotspots","top_n":1}));
    assert_eq!(client.payload(4)["ok"], true);
    for id in [1, 2] {
        client.send(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}),
        );
    }
    assert!(exit_of("admission-first").unwrap().0);
    assert!(exit_of("admission-second").unwrap().0);
    client.close().unwrap();
}

#[test]
fn code_reports_excessive_json_depth() {
    let index = tempfile::tempdir().unwrap();
    let service = CodeService::new(AppConfig::new(index.path().to_path_buf())).unwrap();
    let setup = "let value = {}; for (let i = 0; i < 140; i++) value = {value};";
    for expression in ["value", "symslice.search(value)"] {
        let payload = crate::rpc::code::call(
            &service,
            "code.run",
            &json!({"code":format!("{setup} return {expression};")}),
        );
        assert_eq!(payload["error"]["code"], "CODE_DEPTH", "{payload}");
    }
}

#[test]
fn code_reports_out_of_memory_at_the_rpc_boundary() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    client.init(json!({}));
    client.call(
        1,
        "code.run",
        json!({"code":"return new ArrayBuffer(1 << 30);"}),
    );
    assert_eq!(client.payload(1)["error"]["code"], "OUT_OF_MEMORY");
    client.close().unwrap();
}

#[test]
fn code_deadline_is_visible_inside_a_host_call() {
    use super::super::{Cancellation, Job, run_job};
    let index = tempfile::tempdir().unwrap();
    let service = CodeService::new(AppConfig::new(index.path().to_path_buf())).unwrap();
    let job = Job {
        profile: ToolProfile::Code,
        id: json!(1),
        tool: "code.run".into(),
        args: json!({"code":"symslice.search({query:'x', test_block:true, tag:'code-deadline', ms:3000});"}),
        cancel: Arc::new(Cancellation::new(Some(
            Instant::now() + Duration::from_millis(150),
        ))),
    };
    assert!(run_job(&service, &job).is_none());
    assert!(exit_of("code-deadline").unwrap().0);
}

#[test]
fn code_queue_time_is_separate_from_execution_deadline() {
    use super::super::{Active, Cancellation};
    use serde_json::Value;

    let started = Instant::now();
    let cancel = Arc::new(Cancellation::new(None));
    let mut call = Active {
        id: json!(1),
        tool: "code.run".into(),
        budget_ms: 10_000,
        received_at: started - Duration::from_secs(12),
        remember_fresh: None,
        cancel: cancel.clone(),
        answered: false,
        cheap: false,
        keyword: false,
    };
    assert!(call.expire(started).is_none());
    cancel
        .started
        .store(true, std::sync::atomic::Ordering::Release);
    cancel
        .deadline
        .set(started + Duration::from_secs(10))
        .unwrap();
    let mut payload = json!({});
    call.report_queue_wait(&mut payload);
    assert_eq!(payload["queue_wait_ms"], 12_000);
    assert!(call.expire(started + Duration::from_secs(9)).is_none());
    let reply: Value = serde_json::from_str(
        call.expire(started + Duration::from_secs(10)).unwrap()["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply["error"]["code"], "TIMEOUT");
    assert_eq!(reply["queue_wait_ms"], 12_000);
}

#[test]
fn code_declarations_are_progressive_and_match_the_golden() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    client.init(json!({}));
    client.call(1, "describe", json!({}));
    let index = client.payload(1);
    assert_eq!(index["text"], include_str!("symslice-index.d.ts"));
    assert!(index["text"].as_str().unwrap().len() < 2000);
    client.call(2, "describe", json!({"query":"search,read"}));
    let subset = client.payload(2);
    let subset = subset["text"].as_str().unwrap();
    assert!(subset.contains("interface searchArgs") && subset.contains("function read("));
    assert!(!subset.contains("function outline(") && !subset.contains("type GraphResult"));
    client.call(3, "describe", json!({"query":"search,outline,read,references,impact,health,callers,callees,imports,importers,symbols,refs,compact,text,call"}));
    assert_eq!(client.payload(3)["text"], include_str!("symslice.d.ts"));
    client.close().unwrap();
}

#[test]
fn code_helpers_accept_positional_args_and_reject_bad_types() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    fixture(&client);
    client.init(json!({}));
    const ALPHA: &str = "src/lib.rs::needle_alpha#function";
    const HELPER: &str = "src/lib.rs::helper#function";
    let script = format!(
        r#"
        const object = symslice.search({{query:'needle_alpha', limit:1}});
        const positional = symslice.search('needle_alpha', {{limit:1}});
        const readPos = symslice.read({ALPHA:?});
        const outlinePos = symslice.outline('src/lib.rs');
        const refPos = symslice.references({HELPER:?});
        const impactPos = symslice.impact({HELPER:?});
        const healthPos = symslice.health('hotspots', {{top_n:1}});
        const callersPos = symslice.callers({HELPER:?});
        const calleesPos = symslice.callees({ALPHA:?});
        const symbolsPos = symslice.symbols('src/lib.rs');
        const importsPos = symslice.imports('src/lib.rs');
        const importersPos = symslice.importers('src/dep.rs');
        const refsPos = symslice.refs({HELPER:?});
        const bad = (expr) => {{ try {{ eval(expr); return null; }} catch (e) {{ return e.code + ':' + e.message; }} }};
        return {{
          object, positional, readPos, outlinePos, refPos, impactPos, healthPos,
          callersPos, calleesPos, symbolsPos, importsPos, importersPos, refsPos,
          searchBad: bad('symslice.search(1)'),
          outlineBad: bad('symslice.outline(1)'),
          readBad: bad('symslice.read(1)'),
          referencesBad: bad('symslice.references(1)'),
          impactBad: bad('symslice.impact(1)'),
          healthBad: bad('symslice.health(1)'),
          callersBad: bad('symslice.callers(1)'),
          symbolsBad: bad('symslice.symbols(1)'),
        }};
    "#
    );
    client.call(1, "code.run", json!({"code": script}));
    let reply = client.payload(1);
    assert!(reply.get("error").is_none(), "{reply}");
    let result = &reply["result"];
    assert!(
        result["object"][0]["signature"]
            .as_str()
            .unwrap_or_default()
            .contains("needle_alpha"),
        "{reply}"
    );
    assert_eq!(result["object"], result["positional"], "{reply}");
    assert_eq!(result["readPos"][0]["path"], "src/lib.rs", "{reply}");
    assert_eq!(result["outlinePos"]["ok"], true, "{reply}");
    assert_eq!(result["refPos"]["ok"], true, "{reply}");
    assert_eq!(result["impactPos"]["ok"], true, "{reply}");
    assert_eq!(result["healthPos"]["ok"], true, "{reply}");
    assert!(!result["refsPos"].as_array().unwrap().is_empty(), "{reply}");
    assert!(
        !result["callersPos"].as_array().unwrap().is_empty(),
        "{reply}"
    );
    assert!(
        !result["symbolsPos"]["items"].as_array().unwrap().is_empty(),
        "{reply}"
    );
    for key in [
        "searchBad",
        "outlineBad",
        "readBad",
        "referencesBad",
        "impactBad",
        "healthBad",
        "callersBad",
        "symbolsBad",
    ] {
        let msg = result[key].as_str().unwrap_or("");
        assert!(msg.starts_with("INVALID_ARGUMENT:"), "{key} {msg} {reply}");
        assert!(msg.contains("expects"), "{key} {msg}");
    }
    client.close().unwrap();
}

#[test]
fn scripts_and_direct_read_see_edits_with_single_colon_refs() {
    let mut direct = start(None, "a");
    let mut code = start_with_profile(None, "a", ToolProfile::Code);
    for client in [&mut direct, &mut code] {
        client.init(json!({}));
    }
    direct.call(2, "health", json!({"analysis":"hotspots"}));
    code.call(
        2,
        "code.run",
        json!({"code":"return symslice.health({analysis:'hotspots'});"}),
    );
    assert_eq!(direct.payload(2)["ok"], true);
    assert_eq!(code.payload(2)["result"]["ok"], true);
    for (id, body) in [(3, "7"), (4, "8192")] {
        if id == 4 {
            for client in [&direct, &code] {
                let file = client.root().join("a/src/lib.rs");
                std::fs::write(
                    file,
                    "pub fn needle_alpha() -> u32 {
    8192
}
",
                )
                .unwrap();
            }
        }
        direct.call(
            id,
            "read",
            json!({"refs":["src/lib.rs:needle_alpha"],"fresh":true}),
        );
        code.call(
            id,
            "code.run",
            json!({"code":"return symslice.read({refs:['src/lib.rs:needle_alpha']});"}),
        );
        let direct_answer = direct.payload(id);
        let script_answer = code.payload(id);
        let want = &direct_answer["data"]["items"][0]["text"];
        let got = &script_answer["result"][0]["text"];
        assert!(
            want.as_str().is_some_and(|text| text.contains(body)),
            "{direct_answer}"
        );
        assert_eq!(got, want, "{script_answer}");
    }
    direct.close().unwrap();
    code.close().unwrap();
}

#[test]
fn workspace_exploration_matches_shell_flags_and_show_targets() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    fixture(&client);
    let root = client.root().join("a");
    std::fs::write(root.join(".rgignore"), "ignored.rs\n").unwrap();
    std::fs::write(root.join("ignored.rs"), "token.a").unwrap();
    std::fs::write(
        root.join("src/flags.rs"),
        "fn flags() {\n    // TOKEN.a\n    // token.a\n    // pretoken.a\n    // tokenXa\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("src/flags.txt"), "token.a").unwrap();
    client.init(json!({}));
    client.call(
        1,
        "code.run",
        json!({"code":r#"
        const s = symslice;
        return {
          hits: s.grep('token.a', {i:true,w:true,F:true,type:'rust',glob:'src/*.rs',context:1,max:1}),
          exact: s.grep('token.a',{w:true,F:true,glob:'src/flags.rs'}).map(x=>x.line),
          files: s.files(['src/*.rs','!dep.rs']),
          ignored: s.files().includes('ignored.rs'),
          typed: s.grep('TOKEN.a',{F:true,i:true,type:'rust'}).every(x=>x.path.endsWith('.rs')),
          show: s.show(['src/lib.rs:3-4','src/lib.rs:3','src/lib.rs:helper','helper'])
        };
    "#}),
    );
    let reply = client.payload(1);
    let r = &reply["result"];
    assert_eq!(r["hits"].as_array().map(Vec::len), Some(3), "{reply}");
    assert_eq!(r["hits"][0]["matched"], false);
    assert_eq!(
        r["hits"][1],
        json!({"path":"src/flags.rs","line":2,"text":"    // TOKEN.a","symbol":{"name":"flags","kind":"function","lines":[1,6]},"matched":true})
    );
    assert_eq!(r["exact"], json!([3]));
    assert_eq!(r["files"], json!(["src/flags.rs", "src/lib.rs"]));
    assert_eq!(r["ignored"], false);
    assert_eq!(r["typed"], true);
    assert_eq!(r["show"][0]["lines"], json!([3, 4]));
    assert_eq!(r["show"][1]["lines"], json!([2, 4]));
    assert_eq!(r["show"][2], r["show"][3]);
    assert_eq!(r["show"][3]["body"], "fn helper() -> u32 { 7 }");
    std::fs::write(root.join("000.po"), "msgid \"unique_call\"\n").unwrap();
    std::fs::write(
        root.join("src/context.py"),
        "import os\n\ndef unique_call():\n    return os.getcwd()\n",
    )
    .unwrap();
    client.call(
        3,
        "code.run",
        json!({"code":r#"
        const s = symslice;
        return {
          grep: s.text(s.grep('unique_call')),
          all: s.grep('unique_call', {all:true}).map(h=>h.path),
          absent: s.grep('absent_query'),
          invalid: (() => { try { s.grep('('); } catch (e) { return e.message; } })(),
          show: s.text(s.show('src/context.py:unique_call'))
        };
    "#}),
    );
    let reply = client.reply(json!(3));
    let structured = &reply["result"]["structuredContent"];
    let result = &structured["result"];
    assert_eq!(
        result["grep"], "src/context.py:3:def unique_call():",
        "{reply}"
    );
    assert_eq!(
        result["all"],
        json!(["src/context.py", "000.po"]),
        "{reply}"
    );
    assert_eq!(result["absent"], json!([]), "{reply}");
    assert!(
        result["invalid"]
            .as_str()
            .unwrap()
            .contains("unclosed group; try -F for a literal"),
        "{reply}"
    );
    assert!(
        result["show"]
            .as_str()
            .unwrap()
            .contains("## imports\n     1\timport os"),
        "{reply}"
    );
    let warnings = structured["warnings"].as_array().unwrap();
    assert_eq!(
        warnings[0],
        "1 matches in 1 non-code files (*.po); use all: true to show"
    );
    assert!(
        warnings[1]
            .as_str()
            .unwrap()
            .contains("files searched; try -F for a literal"),
        "{reply}"
    );
    client.call(
        2,
        "code.run",
        json!({"code":"console.log('unrequested'); return 'just the answer';"}),
    );
    let wire = client.reply(json!(2));
    assert_eq!(wire["result"]["content"][0]["text"], "just the answer");
    assert_eq!(
        wire["result"]["structuredContent"],
        json!({"result":"just the answer"})
    );
    client.close().unwrap();
}

#[test]
fn code_helpers_accept_path_operands_and_report_ignored_options() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    fixture(&client);
    let root = client.root().join("a");
    std::fs::write(root.join("file.py"), "def helper(): pass\n").unwrap();
    client.init(json!({}));
    client.call(
        1,
        "code.run",
        json!({"code":r#"
        const s = symslice;
        const file = s.grep('helper', {path: 'file.py'});
        const paths = s.grep('helper', {paths:['file.py','src/lib.rs'], typo:true});
        const directory = s.grep('helper', {dir:'src'});
        const files = s.files({cwd:'src', hiddenn:true});
        const shown = s.show({path:'file.py:1-1', ignored:true});
        const outline = s.outline('file.py', {singatures:true});
        return {file, paths, directory, files, shown, outline};
    "#}),
    );
    let reply = client.reply(json!(1));
    let wire = &reply["result"];
    assert_eq!(wire["isError"], false, "{reply}");
    let result = &wire["structuredContent"]["result"];
    assert_eq!(result["file"].as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(result["file"][0]["path"], "file.py");
    assert_eq!(result["paths"].as_array().unwrap().len(), 3, "{reply}");
    assert_eq!(result["directory"].as_array().unwrap().len(), 2, "{reply}");
    assert_eq!(result["files"], json!(["src/dep.rs", "src/lib.rs"]));
    assert_eq!(result["shown"][0]["path"], "file.py");
    assert_eq!(result["outline"]["ok"], true);
    let warnings = wire["structuredContent"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 4, "{reply}");
    let text = wire["content"][1]["text"].as_str().unwrap();
    for key in ["typo", "hiddenn", "ignored", "singatures"] {
        assert!(
            text.contains(&format!("ignored option {key:?}; known:")),
            "{text}"
        );
    }
    client.call(
        2,
        "code.run",
        json!({"code":"return symslice.grep('helper', {path:'/etc/passwd'});"}),
    );
    let denied = client.payload(2);
    assert_eq!(denied["error"]["code"], "TOOL_ERROR", "{denied}");
    client.close().unwrap();
}

#[test]
fn code_text_preserves_numbered_bodies_and_bare_show_keeps_distinct_blocks() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    fixture(&client);
    std::fs::write(
        client.root().join("a/src/dupes.py"),
        "def twice():\n    return 'first'\n\ndef twice():\n    return 'second'\n",
    )
    .unwrap();
    let long = (1..=40).map(|i| format!("line {i}\n")).collect::<String>();
    std::fs::write(client.root().join("a/long.txt"), long).unwrap();
    client.init(json!({}));
    client.call(
        1,
        "code.run",
        json!({"code":r#"
        const s = symslice;
        const two = s.show('twice');
        const symbol = s.symbols('src/dupes.py').items[0];
        const range = s.show('long.txt:1-40');
        return {two: two.map(x => x.line), symbol, shown: s.text(two),
                compact: s.compact(range), full: s.text(range),
                overlap: s.text([...s.show('long.txt:1-4'), ...s.show('long.txt:3-6')]),
                grep: s.text(s.grep('second', {glob:'src/dupes.py'})),
                compactGrep: s.compact(s.grep("def twice|first|second", {glob:'src/dupes.py'}))};
    "#}),
    );
    let reply = client.payload(1);
    let result = &reply["result"];
    assert_eq!(result["two"], json!([1, 4]), "{reply}");
    assert_eq!(result["symbol"]["line"], 1, "{reply}");
    assert!(result["symbol"].get("start").is_none());
    let shown = result["shown"].as_str().unwrap();
    assert!(shown.contains("     2\t    return 'first'"), "{shown}");
    assert!(shown.contains("     5\t    return 'second'"), "{shown}");
    let compact = result["compact"].as_str().unwrap();
    assert!(
        compact.contains("lines 21-32 omitted") && compact.contains("    40\tline 40"),
        "{compact}"
    );
    assert!(result["full"].as_str().unwrap().contains("    25\tline 25"));
    let overlap = result["overlap"].as_str().unwrap();
    assert_eq!(overlap.matches("     3\tline 3").count(), 1, "{overlap}");
    assert_eq!(overlap.matches("     6\tline 6").count(), 1, "{overlap}");
    assert_eq!(
        result["grep"],
        "## src/dupes.py > twice L4-5\nsrc/dupes.py:5:    return 'second'"
    );
    assert_eq!(
        result["compactGrep"],
        "src/dupes.py:1 twice L1-2\nsrc/dupes.py:4 twice L4-5"
    );
    client.close().unwrap();
}

#[cfg(unix)]
#[test]
fn exploration_does_not_read_through_workspace_symlinks() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    let parent = client.root();
    let outside = parent.join("outside.txt");
    std::fs::write(&outside, "outside fixture text").unwrap();
    std::os::unix::fs::symlink(&outside, parent.join("a/src/link.txt")).unwrap();
    client.init(json!({}));
    client.call(
        1,
        "code.run",
        json!({"code":"return symslice.grep('outside fixture text');"}),
    );
    assert_eq!(client.payload(1)["result"], json!([]));
    for (id, name) in [(2, "../outside.txt"), (3, "src/link.txt")] {
        client.call(
            id,
            "code.run",
            json!({"code":format!("return symslice.show({name:?});")}),
        );
        let payload = client.payload(id);
        assert_eq!(payload["error"]["code"], "TOOL_ERROR", "{payload}");
        assert!(!payload.to_string().contains("outside fixture text"));
    }
    client.close().unwrap();
}

#[test]
fn documented_chain_runs_verbatim_and_errors_keep_partial_results() {
    let mut client = start_with_profile(None, "a", ToolProfile::Both);
    fixture(&client);
    std::fs::write(client.root().join("a/src/ports.rs"),
        "pub fn parse_port() -> &'static str {\n    \"invalid port\"\n}\npub fn configure() -> &'static str {\n    parse_port()\n}\n").unwrap();
    client.init(json!({}));
    client.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
    let list = client.reply(json!(1));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 7);
    assert!(
        tools
            .iter()
            .all(|tool| tool["outputSchema"]["type"] == "object")
    );
    let validate = |name: &str, data: &Value| {
        let definition = tools.iter().find(|tool| tool["name"] == name).unwrap();
        crate::service::agent_v1::validate::assert_output_schema(data, &definition["outputSchema"]);
    };
    let description = tools
        .iter()
        .find(|tool| tool["name"] == "code.run")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    let (_, example) = description.split_once("Example: ").unwrap();
    client.call(2, "code.run", json!({"code":example}));
    let wire = client.reply(json!(2));
    let reply = &wire["result"]["structuredContent"];
    assert!(
        reply["result"][0]
            .as_str()
            .unwrap_or_default()
            .contains("pub fn parse_port"),
        "{wire}"
    );
    assert!(
        reply["result"][1]
            .as_str()
            .unwrap_or_default()
            .contains("src/ports.rs:5"),
        "{wire}"
    );
    assert_eq!(
        wire["result"]["content"][0]["text"],
        reply["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        "{wire}"
    );
    client.call(
        3,
        "code.run",
        json!({"code":"symslice.search('needle_alpha'); throw Error('after search');"}),
    );
    let reply = client.payload(3);
    assert_eq!(reply["error"]["code"], "CODE_ERROR", "{reply}");
    assert!(
        reply["partial"][0]["reply"]["data"]["rows"].is_array(),
        "{reply}"
    );
    client.call(
        4,
        "search",
        json!({"query":"fn needle_alpha","include_body":true}),
    );
    let wire = client.reply(json!(4));
    let result = &wire["result"];
    validate("search", &result["structuredContent"]);
    assert_eq!(
        result["structuredContent"],
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
    );
    let row = &result["structuredContent"]["data"]["rows"][0];
    assert_eq!(row[3], "needle_alpha", "{wire}");
    assert!(
        row[6].as_str().unwrap_or_default().contains("dep::other"),
        "{wire}"
    );
    for (id, name, args) in [
        (5, "outline", json!({"path":"src/lib.rs"})),
        (6, "read", json!({"refs":[ALPHA]})),
        (7, "references", json!({"ref":HELPER})),
        (8, "impact", json!({"ref":HELPER})),
        (9, "health", json!({"analysis":"hotspots"})),
        (10, "search", json!({"query":"neeldeAlpha"})),
    ] {
        client.call(id, name, args);
        let wire = client.reply(json!(id));
        let data = &wire["result"]["structuredContent"];
        validate(name, data);
        assert_eq!(data["ok"], true, "{wire}");
        if id == 10 {
            assert_eq!(data["data"]["suggestions"][0], "needle_alpha", "{wire}");
        }
    }
    client.close().unwrap();
}

#[test]
fn read_recovers_guessed_qualifiers_and_batches_explicit_ranges() {
    let mut client = start_with_profile(None, "a", ToolProfile::Direct);
    fixture(&client);
    client.init(json!({}));
    client.call(1, "references", json!({"ref":HELPER}));
    assert_eq!(client.payload(1)["ok"], true);
    client.call(
        2,
        "read",
        json!({"refs":["src/lib.rs::Wrong.helper", "src/lib.rs:2-3", "src/dep.rs:1-1"]}),
    );
    let response = client.payload(2);
    let items = response["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{response}");
    assert_eq!(items[0]["resolved_as"], HELPER, "{response}");
    assert_eq!(items[1]["lines"], json!([2, 3]), "{response}");
    assert_eq!(items[2]["lines"], json!([1, 1]), "{response}");
    client.close().unwrap();
}
