//! Per-connection memory of what outline and read already returned. A repeat request for
//! identical content gets a one-line stub instead of the text; changed items come back in
//! full. Clients that ignore it lose nothing: the stub says how to get the text again
//! (`fresh=true`), and engine callers outside a stdio session never see stubs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value, json};

/// One stdio connection's memory: key (path or ref) -> (content hash, call number).
pub struct SessionMemory {
    enabled: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    calls: u64,
    seen: HashMap<String, ([u8; 32], u64)>,
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<SessionMemory>>> = const { RefCell::new(None) };
}

/// Restores the previous memory scope when dropped.
pub struct MemoryScope(Option<Arc<SessionMemory>>);

impl Drop for MemoryScope {
    fn drop(&mut self) {
        CURRENT.with(|slot| slot.replace(self.0.take()));
    }
}

const NOTE: &str = "unchanged_since N: same content as in your call N of this session; pass fresh=true to get it again";

impl SessionMemory {
    /// `SYMSLICE_SESSION_MEMORY=off` (or 0/false) disables stubs for ablation runs.
    pub fn from_env() -> Arc<Self> {
        let off = std::env::var("SYMSLICE_SESSION_MEMORY")
            .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "0" | "off" | "false"));
        Self::new(!off)
    }

    pub fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            state: Mutex::new(State::default()),
        })
    }

    /// Make this memory current on the calling thread until the scope drops.
    pub fn enter(self: &Arc<Self>) -> MemoryScope {
        MemoryScope(CURRENT.with(|slot| slot.replace(Some(self.clone()))))
    }
}

/// Replace items the current connection already received unchanged with stubs, and number
/// the call so later stubs can point at it. No-op outside a session or when disabled.
pub(super) fn apply(tool: &str, args: &Value, value: &mut Value) {
    let Some(memory) = CURRENT
        .with(|slot| slot.borrow().clone())
        .filter(|m| m.enabled)
    else {
        return;
    };
    if value["ok"] != true || !(tool == "read" || (tool == "outline" && args["view"] == "file")) {
        return;
    }
    let fresh = args["fresh"] == true;
    let mut state = memory.state.lock().unwrap_or_else(PoisonError::into_inner);
    state.calls += 1;
    let call = state.calls;
    let mut stubbed = false;
    // Read items are compared by position and text only: drift flags describe the index, not the content.
    let mut remember = |key: String, item: &mut Value, stub: &dyn Fn(u64) -> Value| {
        let content = if tool == "read" {
            json!([item["lines"], item["text"]])
        } else {
            item.clone()
        };
        let hash = *blake3::hash(content.to_string().as_bytes()).as_bytes();
        match state.seen.get(&key) {
            Some((old, at)) if *old == hash && !fresh => {
                *item = stub(*at);
                stubbed = true;
            }
            _ => {
                state.seen.insert(key, (hash, call));
            }
        }
    };
    let Some(data) = value.get_mut("data") else {
        return;
    };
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
    let Value::Object(body) = value else { return };
    body.insert("call".into(), json!(call));
    if stubbed {
        body.insert("note".into(), json!(NOTE));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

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
        svc.set_workspace(root.clone());
        svc.warm_selected_workspace();
        (dir, root, svc)
    }

    fn call(svc: &CodeService, memory: &Arc<SessionMemory>, tool: &str, args: Value) -> Value {
        let _scope = memory.enter();
        svc.dispatch(tool, args).unwrap()
    }

    const TWO: &str = "pub fn alpha() -> u32 {\n    1\n}\n\npub fn beta() -> u32 {\n    2\n}\n";
    fn read_both() -> Value {
        json!({"refs": ["src/lib.rs::alpha#function", "src/lib.rs::beta#function"]})
    }

    #[test]
    fn a_repeat_read_returns_stubs_and_fresh_returns_text() {
        let (_dir, _root, svc) = indexed(TWO);
        let memory = SessionMemory::new(true);
        let first = call(&svc, &memory, "read", read_both());
        assert_eq!(first["call"], 1, "{first}");
        assert!(
            first["data"]["items"][0]["text"]
                .as_str()
                .unwrap()
                .contains("alpha"),
            "{first}"
        );
        let again = call(&svc, &memory, "read", read_both());
        assert_eq!(
            again["data"]["items"][0],
            json!({"id": "src/lib.rs::alpha#function", "lines": [1, 3], "unchanged_since": 1}),
            "{again}"
        );
        assert!(again["note"].as_str().unwrap().contains("fresh=true"));
        let fresh = call(
            &svc,
            &memory,
            "read",
            json!({"refs": ["src/lib.rs::alpha#function"], "fresh": true}),
        );
        assert!(fresh["data"]["items"][0]["text"].is_string(), "{fresh}");
        assert!(fresh.get("note").is_none());
    }

    #[test]
    fn an_edit_between_reads_returns_only_the_changed_body() {
        let (_dir, root, svc) = indexed(TWO);
        let memory = SessionMemory::new(true);
        call(&svc, &memory, "read", read_both());
        std::fs::write(root.join("src/lib.rs"), TWO.replace("    2", "    22")).unwrap();
        let after = call(&svc, &memory, "read", read_both());
        let items = &after["data"]["items"];
        assert_eq!(items[0]["unchanged_since"], 1, "{after}");
        assert!(items[0].get("text").is_none());
        assert!(items[1]["text"].as_str().unwrap().contains("22"), "{after}");
        // The changed body is now the remembered one.
        let third = call(&svc, &memory, "read", read_both());
        assert_eq!(third["data"]["items"][1]["unchanged_since"], 2, "{third}");
    }

    #[test]
    fn a_renamed_symbol_is_read_in_full_and_the_old_name_is_not_stubbed() {
        let (_dir, root, svc) = indexed(TWO);
        let memory = SessionMemory::new(true);
        call(&svc, &memory, "read", read_both());
        std::fs::write(root.join("src/lib.rs"), TWO.replace("beta", "gamma")).unwrap();
        svc.do_index_folder_with_warnings(&root, false).unwrap();
        let renamed = call(
            &svc,
            &memory,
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
        let (one, two) = (SessionMemory::new(true), SessionMemory::new(true));
        call(
            &svc,
            &one,
            "outline",
            json!({"view": "file", "path": "src/lib.rs"}),
        );
        let repeat = call(
            &svc,
            &one,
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
            &two,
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
        let off = SessionMemory::new(false);
        call(&svc, &off, "read", read_both());
        let again = call(&svc, &off, "read", read_both());
        assert!(
            again["data"]["items"][0]["text"].is_string() && again.get("call").is_none(),
            "{again}"
        );
    }
}
