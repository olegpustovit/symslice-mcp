//! Per-connection memory of what outline and read already returned. A repeat request for
//! identical content gets a one-line stub instead of the text; changed items come back in
//! full. Clients that ignore it lose nothing: the stub says how to get the text again
//! (`fresh=true`), and engine callers outside a stdio session never see stubs.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

/// One stdio connection's memory: key (path or ref) -> (content hash, call number).
pub struct SessionMemory {
    enabled: bool,
    state: State,
}

#[derive(Default)]
struct State {
    calls: u64,
    seen: HashMap<String, ([u8; 32], u64)>,
}

pub(crate) struct PendingMemory {
    call: u64,
    updates: Vec<(String, [u8; 32])>,
}

const NOTE: &str = "unchanged_since N: same content as in your call N of this session; pass fresh=true to get it again";

impl SessionMemory {
    /// `SYMSLICE_SESSION_MEMORY=off` (or 0/false) disables stubs for ablation runs.
    pub(crate) fn from_env() -> Self {
        let off = std::env::var("SYMSLICE_SESSION_MEMORY")
            .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "0" | "off" | "false"));
        Self::new(!off)
    }

    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            state: State::default(),
        }
    }

    /// Shape a reply against delivered content and stage new hashes for after the flush.
    pub(crate) fn prepare(
        &self,
        tool: &str,
        fresh: bool,
        value: &mut Value,
    ) -> Option<PendingMemory> {
        if !self.enabled || value["ok"] != true {
            return None;
        }
        let call = self.state.calls + 1;
        let mut updates = Vec::new();
        let mut stubbed = false;
        // Read items are compared by position and text only: drift flags describe the index, not the content.
        let mut remember = |key: String, item: &mut Value, stub: &dyn Fn(u64) -> Value| {
            if item["truncated"] == true {
                return;
            }
            let content = if tool == "read" {
                json!([item["lines"], item["text"]])
            } else {
                item.clone()
            };
            let hash = *blake3::hash(content.to_string().as_bytes()).as_bytes();
            match self.state.seen.get(&key) {
                Some((old, at)) if *old == hash && !fresh => {
                    *item = stub(*at);
                    stubbed = true;
                }
                _ => {
                    updates.push((key, hash));
                }
            }
        };
        let data = value.get_mut("data")?;
        if tool == "outline" {
            let files: Vec<&mut Value> = if data.get("files").is_some() {
                data["files"].as_array_mut().into_iter().flatten().collect()
            } else {
                vec![data]
            };
            for file in files {
                if file.get("error").is_some() {
                    continue;
                }
                let path = file["path"].clone();
                let key = format!("outline:{}", path.as_str().unwrap_or_default());
                remember(
                    key,
                    file,
                    &|at| json!({"path": path, "unchanged_since": at}),
                );
            }
        } else if let Some(Value::Array(items)) = data.get_mut("items") {
            for item in items.iter_mut().filter(|i| i.get("text").is_some()) {
                let id = item
                    .get("id")
                    .or_else(|| item.get("path"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let lines = item.get("lines").cloned();
                let key = format!(
                    "read:{}:{}",
                    id,
                    lines.as_ref().map_or(String::new(), Value::to_string)
                );
                let key = if item.get("id").is_some() {
                    format!("read:{id}")
                } else {
                    key
                };
                remember(key, item, &|at| {
                    let mut stub = Map::new();
                    stub.insert(
                        if id.as_str().is_some_and(|s| s.contains("::")) {
                            "id"
                        } else {
                            "path"
                        }
                        .into(),
                        id.clone(),
                    );
                    if let Some(lines) = &lines {
                        stub.insert("lines".into(), lines.clone());
                    }
                    stub.insert("unchanged_since".into(), json!(at));
                    Value::Object(stub)
                });
            }
        }
        let body = value.as_object_mut()?;
        body.insert("call".into(), json!(call));
        if stubbed {
            body.insert("note".into(), json!(NOTE));
        }
        Some(PendingMemory { call, updates })
    }

    pub(crate) fn commit(&mut self, pending: PendingMemory) {
        self.state.calls = pending.call;
        self.state.seen.extend(
            pending
                .updates
                .into_iter()
                .map(|(key, hash)| (key, (hash, pending.call))),
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::SessionMemory;
    use crate::config::AppConfig;
    use crate::service::CodeService;

    fn indexed(body: &str) -> (tempfile::TempDir, std::path::PathBuf, CodeService) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), body).unwrap();
        let svc = CodeService::new(AppConfig::new(dir.path().join("index"))).unwrap();
        svc.set_workspace(Some(root.clone()));
        svc.warm_selected_workspace();
        (dir, root, svc)
    }

    fn call(svc: &CodeService, memory: &mut SessionMemory, tool: &str, args: Value) -> Value {
        let fresh = args["fresh"] == true;
        let mut reply = svc.dispatch(tool, args).unwrap();
        if let Some(pending) = memory.prepare(tool, fresh, &mut reply) {
            memory.commit(pending);
        }
        reply
    }

    const TWO: &str = "pub fn alpha() -> u32 {\n    1\n}\n\npub fn beta() -> u32 {\n    2\n}\n";
    fn read_both() -> Value {
        json!({"refs": ["src/lib.rs::alpha#function", "src/lib.rs::beta#function"]})
    }

    #[test]
    fn a_repeat_read_returns_stubs_and_fresh_returns_text() {
        let (_dir, _root, svc) = indexed(TWO);
        let mut memory = SessionMemory::new(true);
        let first = call(&svc, &mut memory, "read", read_both());
        assert_eq!(first["call"], 1, "{first}");
        assert!(
            first["data"]["items"][0]["text"]
                .as_str()
                .unwrap()
                .contains("alpha"),
            "{first}"
        );
        let again = call(&svc, &mut memory, "read", read_both());
        assert_eq!(
            again["data"]["items"][0],
            json!({"id": "src/lib.rs::alpha#function", "lines": [1, 3], "unchanged_since": 1}),
            "{again}"
        );
        assert!(again["note"].as_str().unwrap().contains("fresh=true"));
        let fresh = call(
            &svc,
            &mut memory,
            "read",
            json!({"refs": ["src/lib.rs::alpha#function"], "fresh": true}),
        );
        assert!(fresh["data"]["items"][0]["text"].is_string(), "{fresh}");
        assert!(fresh.get("note").is_none());
    }

    #[test]
    fn an_edit_between_reads_returns_only_the_changed_body() {
        let (_dir, root, svc) = indexed(TWO);
        let mut memory = SessionMemory::new(true);
        call(&svc, &mut memory, "read", read_both());
        std::fs::write(root.join("src/lib.rs"), TWO.replace("    2", "    22")).unwrap();
        let after = call(&svc, &mut memory, "read", read_both());
        let items = &after["data"]["items"];
        assert_eq!(items[0]["unchanged_since"], 1, "{after}");
        assert!(items[0].get("text").is_none());
        assert!(items[1]["text"].as_str().unwrap().contains("22"), "{after}");
        // The changed body is now the remembered one.
        let third = call(&svc, &mut memory, "read", read_both());
        assert_eq!(third["data"]["items"][1]["unchanged_since"], 2, "{third}");
    }

    #[test]
    fn a_renamed_symbol_is_read_in_full_and_the_old_name_is_not_stubbed() {
        let (_dir, root, svc) = indexed(TWO);
        let mut memory = SessionMemory::new(true);
        call(&svc, &mut memory, "read", read_both());
        std::fs::write(root.join("src/lib.rs"), TWO.replace("beta", "gamma")).unwrap();
        svc.do_index_folder_with_warnings(&root, false).unwrap();
        let renamed = call(
            &svc,
            &mut memory,
            "read",
            json!({"refs": ["src/lib.rs::gamma#function", "src/lib.rs::beta#function"]}),
        );
        assert!(
            renamed["data"]["items"][0]["text"]
                .as_str()
                .unwrap()
                .contains("gamma"),
            "{renamed}"
        );
        assert_eq!(
            renamed["data"]["errors"][0]["ref"], "src/lib.rs::beta#function",
            "{renamed}"
        );
        assert!(renamed.get("note").is_none(), "{renamed}");
    }

    #[test]
    fn connections_and_engine_callers_do_not_share_memory() {
        let (_dir, _root, svc) = indexed(TWO);
        let (mut one, mut two) = (SessionMemory::new(true), SessionMemory::new(true));
        call(
            &svc,
            &mut one,
            "outline",
            json!({"view": "file", "path": "src/lib.rs"}),
        );
        let repeat = call(
            &svc,
            &mut one,
            "outline",
            json!({"view": "file", "path": "src/lib.rs"}),
        );
        assert_eq!(
            repeat["data"],
            json!({"path": "src/lib.rs", "unchanged_since": 1}),
            "{repeat}"
        );
        let other = call(
            &svc,
            &mut two,
            "outline",
            json!({"view": "file", "path": "src/lib.rs"}),
        );
        assert_eq!(other["data"]["symbols"][0][2], "alpha#function", "{other}");
        let plain = svc
            .dispatch("outline", json!({"view": "file", "path": "src/lib.rs"}))
            .unwrap();
        assert!(
            plain.get("call").is_none() && plain["data"]["symbols"].is_array(),
            "{plain}"
        );
        let mut off = SessionMemory::new(false);
        call(&svc, &mut off, "read", read_both());
        let again = call(&svc, &mut off, "read", read_both());
        assert!(
            again["data"]["items"][0]["text"].is_string() && again.get("call").is_none(),
            "{again}"
        );
    }
}
