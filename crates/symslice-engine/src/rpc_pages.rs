//! Session-scoped continuation of public tool replies that exceed the wire cap.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{MAX_REPLY_BYTES, tool_error, tool_result};

const MAX_SNAPSHOTS: usize = 4;
const MAX_PAGES: usize = 32;
const RESERVED_WIRE_BYTES: usize = 1_024;

#[derive(Default)]
pub(super) struct ReplyPages {
    next_id: u64,
    snapshots: VecDeque<Snapshot>,
}

struct Snapshot {
    id: u64,
    tool: String,
    pages: Vec<Value>,
    complete: bool,
    sources: Vec<ReplySource>,
}

#[derive(PartialEq, Eq)]
pub(super) struct ReplySource {
    root: PathBuf,
    path: String,
    hash: blake3::Hash,
}

thread_local! {
    static SOURCE_HASHES: RefCell<Option<Vec<ReplySource>>> = const { RefCell::new(None) };
}

pub(super) fn capture_sources(enabled: bool) {
    SOURCE_HASHES.with(|slot| *slot.borrow_mut() = enabled.then(Vec::new));
}

pub(super) fn take_sources() -> Vec<ReplySource> {
    SOURCE_HASHES.with(|slot| slot.borrow_mut().take().unwrap_or_default())
}

/// Capture the original bytes' fingerprint while constructing a file-backed reply.
pub(crate) fn record_reply_source(
    root: &Path,
    path: &str,
    bytes: &[u8],
    hash: Option<blake3::Hash>,
) {
    SOURCE_HASHES.with(|slot| {
        if let Some(sources) = slot.borrow_mut().as_mut() {
            let source = ReplySource {
                root: root.to_path_buf(),
                path: path.into(),
                hash: hash.unwrap_or_else(|| blake3::hash(bytes)),
            };
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
    });
}

impl ReplySource {
    fn is_current(&self) -> bool {
        symslice_storage::source_file::read_source(&self.root, &self.path)
            .is_ok_and(|(source, _)| blake3::hash(source.as_bytes()) == self.hash)
    }
}

impl ReplyPages {
    pub(super) fn start(
        &mut self,
        id: &Value,
        tool: String,
        mut payload: Value,
        sources: Vec<ReplySource>,
    ) -> Option<Value> {
        let data = payload.as_object_mut()?.remove("data")?;
        let envelope = payload;
        let envelope = if envelope.to_string().len() <= 4_096 {
            envelope
        } else {
            json!({"ok":true})
        };
        let mut pages = Vec::new();
        let complete = collect(id, &envelope, data, &mut pages);
        if pages.is_empty() {
            return None;
        }
        self.next_id += 1;
        let snapshot = Snapshot {
            id: self.next_id,
            tool,
            pages,
            complete,
            sources,
        };
        let first = snapshot.page(0)?;
        if self.snapshots.len() == MAX_SNAPSHOTS {
            self.snapshots.pop_front();
        }
        self.snapshots.push_back(snapshot);
        Some(first)
    }

    pub(super) fn resume(&self, tool: &str, cursor: &Value) -> Value {
        let page = cursor.as_str().and_then(|cursor| {
            let (id, offset) = cursor.split_once('.')?;
            let id: u64 = id.parse().ok()?;
            let offset = offset.parse::<usize>().ok().filter(|offset| *offset > 0)?;
            if format!("{id}.{offset}") != cursor {
                return None;
            }
            let snapshot = self
                .snapshots
                .iter()
                .find(|row| row.id == id && row.tool == tool)?;
            if offset >= snapshot.pages.len()
                || !snapshot.sources.iter().all(ReplySource::is_current)
            {
                return None;
            }
            snapshot.page(offset)
        });
        page.unwrap_or_else(|| {
            tool_error(
                tool,
                "STALE_REPLY_CURSOR",
                "Reply page is unavailable or its source changed. Repeat the original call.".into(),
                json!({}),
            )
        })
    }
}

impl Snapshot {
    fn page(&self, index: usize) -> Option<Value> {
        let mut answer = self.pages.get(index)?.clone();
        answer["data"]["page"] = json!(index + 1);
        if index + 1 < self.pages.len() {
            let mut args = json!({"reply_cursor": format!("{}.{}", self.id, index + 1)});
            // Supply the required keys for clients that validate calls against tools/list.
            match self.tool.as_str() {
                "read" => args["refs"] = json!([]),
                "search" => args["query"] = json!(""),
                "impact" => args["ref"] = json!(""),
                "health" => args["analysis"] = json!("repo_health"),
                _ => {}
            }
            answer["data"]["truncated"] = json!(true);
            answer["data"]["follow_up"] = json!({"tool": self.tool, "args": args});
        } else if !self.complete {
            answer["data"]["truncated"] = json!(true);
            crate::service::agent_v1::warnings::push(
                &mut answer,
                json!({"code":"LIMIT_CAPPED", "message":"Reply snapshot reached its page limit. Narrow the original request for the remaining results."}),
            );
        }
        Some(answer)
    }
}

fn collect(id: &Value, envelope: &Value, data: Value, pages: &mut Vec<Value>) -> bool {
    if pages.len() == MAX_PAGES {
        return false;
    }
    let mut payload = envelope.clone();
    payload["data"] = data;
    crate::service::agent_v1::warnings::push(&mut payload, json!("LIMIT_CAPPED"));
    if serde_json::to_vec(&tool_result(id, &payload))
        .is_ok_and(|bytes| bytes.len() < MAX_REPLY_BYTES - RESERVED_WIRE_BYTES)
    {
        pages.push(payload);
        return true;
    }
    let Some((head, tail)) = bisect(std::mem::take(&mut payload["data"])) else {
        return false;
    };
    let complete_head = collect(id, envelope, head, pages);
    let complete_tail = collect(id, envelope, tail, pages);
    complete_head && complete_tail
}

/// Split lists between rows, and keep the path and range when splitting a
/// single read item's text or a file's symbol list across pages.
fn bisect(value: Value) -> Option<(Value, Value)> {
    match value {
        Value::Array(mut rows) if rows.len() == 1 => {
            let (left, right) = bisect(rows.pop()?)?;
            Some((json!([left]), json!([right])))
        }
        Value::Array(mut rows) if rows.len() > 1 => {
            let tail = rows.split_off(rows.len() / 2);
            Some((Value::Array(rows), Value::Array(tail)))
        }
        Value::Object(mut object) => {
            let (key, size) = object
                .iter()
                .map(|(key, value)| (key, value.to_string().len()))
                .max_by_key(|(_, size)| *size)
                .map(|(key, size)| (key.clone(), size))?;
            let mut tail = object.clone();
            // Preserve small sibling metadata on each page. If large fields
            // jointly make up the reply, put them on separate pages first.
            tail.remove(&key);
            if size > 1_024 && Value::Object(tail.clone()).to_string().len() <= 4_096 {
                let (left, right) = bisect(object.remove(&key)?)?;
                tail.insert(key.clone(), right);
                object.insert(key, left);
            } else if object.len() > 1 {
                let keys: Vec<_> = object.keys().skip(object.len() / 2).cloned().collect();
                tail = keys
                    .into_iter()
                    .filter_map(|key| object.remove(&key).map(|value| (key, value)))
                    .collect();
            } else {
                return None;
            }
            Some((Value::Object(object), Value::Object(tail)))
        }
        Value::String(mut text) if text.len() > 1 => {
            let middle = text.floor_char_boundary(text.len() / 2);
            let split = text[..middle]
                .rfind('\n')
                .map(|index| index + 1)
                .filter(|index| *index >= middle / 2)
                .unwrap_or(middle);
            if split == 0 {
                return None;
            }
            let tail = text.split_off(split);
            Some((Value::String(text), Value::String(tail)))
        }
        _ => None,
    }
}
