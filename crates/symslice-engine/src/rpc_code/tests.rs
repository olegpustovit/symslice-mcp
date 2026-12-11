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
    client.call(2, "search", json!({"query":"needle_alpha"}));
    assert_eq!(client.payload(2)["error"]["code"], "NOT_FOUND");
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
    assert_eq!(value["callers"]["items"][0]["ref"], ALPHA, "{reply}");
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
        let expression = format!("symslice.{tool}({args})");
        let script =
            format!("return [{expression}, {expression}, symslice.call({tool:?}, {args})];");
        code.call(i, "code.run", json!({"code":script}));
        let result = code.payload(i);
        assert_eq!(result["calls"].as_array().unwrap().len(), 3, "{result}");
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
fn code_declarations_are_progressive_and_match_the_golden() {
    let mut client = start_with_profile(None, "a", ToolProfile::Code);
    client.init(json!({}));
    client.call(1, "describe", json!({}));
    let index = client.payload(1);
    assert_eq!(index["text"], include_str!("symslice-index.d.ts"));
    assert!(index["text"].as_str().unwrap().len() < 1700);
    client.call(2, "describe", json!({"query":"search,read"}));
    let subset = client.payload(2);
    let subset = subset["text"].as_str().unwrap();
    assert!(subset.contains("interface searchArgs") && subset.contains("function read("));
    assert!(!subset.contains("function outline(") && !subset.contains("type GraphResult"));
    client.call(3, "describe", json!({"query":"search,outline,read,references,impact,health,callers,callees,imports,importers,symbols,refs,call"}));
    assert_eq!(client.payload(3)["text"], include_str!("symslice.d.ts"));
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
        let got = &script_answer["result"]["data"]["items"][0]["text"];
        assert!(
            want.as_str().is_some_and(|text| text.contains(body)),
            "{direct_answer}"
        );
        assert_eq!(got, want, "{script_answer}");
    }
    direct.close().unwrap();
    code.close().unwrap();
}
