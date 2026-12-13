//! Compact public answers for outline, read, references, impact and health:
//! paths once per group, rows instead of repeated keys, warnings as codes,
//! timings and savings estimates only with `_meta_verbose`.
//! Keys are inserted in a fixed order so identical answers serialize identically.

use serde_json::{Map, Value, json};

const READ_REF_CAP: usize = 64;
pub(super) const IMPACT_FILE_CAP: usize = 200;

pub(super) fn cap_args(tool: &str, args: &mut Value) -> Option<String> {
    if tool == "read"
        && let Some(refs) = args.get_mut("refs").and_then(Value::as_array_mut)
        && refs.len() > READ_REF_CAP
    {
        refs.truncate(READ_REF_CAP);
        return Some(format!(
            "Batch capped at {READ_REF_CAP} refs. Send the remaining refs separately."
        ));
    }
    if tool == "impact"
        && args["limit"]
            .as_u64()
            .is_some_and(|n| n > IMPACT_FILE_CAP as u64)
    {
        args["limit"] = json!(IMPACT_FILE_CAP);
        return Some(format!("limit capped at {IMPACT_FILE_CAP} files"));
    }
    None
}

/// Tools whose answers this module reshapes. search owns its own rows.
pub(super) fn compacts(tool: &str) -> bool {
    matches!(
        tool,
        "outline" | "read" | "references" | "impact" | "health"
    )
}

/// Trim the frozen envelope (left whole with `_meta_verbose` or `diagnostics`): confidence only when it is not `safe`, warnings as
/// unique code strings, no echo of the error detail under data.
pub(crate) fn compact_envelope(value: &mut Value, verbose: bool) {
    let Value::Object(body) = value else { return };
    if verbose {
        return;
    }
    let keep = body
        .get("_meta")
        .and_then(|m| m.get("confidence"))
        .filter(|c| *c != "safe")
        .cloned();
    let category = body
        .get("_meta")
        .and_then(|m| m.get("error_category"))
        .cloned();
    body.remove("_meta");
    let mut meta = Map::new();
    if let Some(c) = keep {
        meta.insert("confidence".into(), c);
    }
    if let Some(c) = category {
        meta.insert("error_category".into(), c);
    }
    if !meta.is_empty() {
        body.insert("_meta".into(), Value::Object(meta));
    }
    if body.contains_key("error") {
        body.remove("data");
    }
    if let Some(Value::Array(warnings)) = body.remove("warnings") {
        let mut codes: Vec<Value> = Vec::new();
        for w in warnings {
            let code = match &w {
                Value::String(_) => w,
                other => other.get("code").cloned().unwrap_or_else(|| other.clone()),
            };
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
        if !codes.is_empty() {
            body.insert("warnings".into(), Value::Array(codes));
        }
    }
}

/// Reshape a successful answer's data for one public tool.
pub(super) fn compact_tool(tool: &str, args: &Value, value: &mut Value) {
    let Some(data) = value.get_mut("data") else {
        return;
    };
    match tool {
        "outline" if args["view"] == "repo" => {
            slim(data);
            entrypoints(data);
        }
        "outline" => outline(data),
        "read" => read(data, args),
        "references" if args["kind"] == "symbol" => references(data, args),
        "references" => imports(data),
        "impact" => impact(data),
        _ => {
            slim(data);
            health(data);
        }
    }
}

// ── outline ─────────────────────────────────────────────────────────────────

fn outline(data: &mut Value) {
    // Indexed single file: {path, language, items}; batch: {results:[{file, language, items}]};
    // live (index building): {items:[{path, symbols|error}]}.
    let files: Vec<Value> = if let Some(Value::Array(results)) = data.get("results") {
        results
            .iter()
            .map(|f| outline_file(f, f.get("file")))
            .collect()
    } else if data.get("path").is_some() {
        vec![outline_file(data, data.get("path"))]
    } else if let Some(Value::Array(items)) = data.get("items") {
        items
            .iter()
            .map(|f| outline_file(f, f.get("path")))
            .collect()
    } else {
        return;
    };
    *data = match <[Value; 1]>::try_from(files) {
        Ok([single]) => single,
        Err(many) => json!({ "files": many }),
    };
}

fn outline_file(file: &Value, path: Option<&Value>) -> Value {
    let path = path.and_then(Value::as_str).unwrap_or_default();
    let mut out = Map::new();
    out.insert("path".into(), json!(path));
    if let Some(lang) = file
        .get("language")
        .filter(|l| l.as_str().is_some_and(|s| !s.is_empty()))
    {
        out.insert("language".into(), lang.clone());
    }
    if let Some(error) = file.get("error") {
        out.insert("error".into(), error.clone());
        return Value::Object(out);
    }
    let rows = file
        .get("items")
        .or_else(|| file.get("symbols"))
        .and_then(Value::as_array);
    let rows: Vec<Value> = rows
        .into_iter()
        .flatten()
        .map(|s| {
            let line = s
                .get("line")
                .or_else(|| s.get("start_line"))
                .cloned()
                .unwrap_or(Value::Null);
            let id = s["id"].as_str().unwrap_or_default();
            let tail = id
                .strip_prefix(path)
                .and_then(|t| t.strip_prefix("::"))
                .unwrap_or(id);
            json!([
                line,
                s["end_line"],
                tail,
                signature(s["signature"].as_str().unwrap_or_default())
            ])
        })
        .collect();
    out.insert("symbols".into(), Value::Array(rows));
    Value::Object(out)
}

/// Signatures without the opening brace that ends most of them.
fn signature(sig: &str) -> &str {
    let sig = sig.trim_end();
    sig.strip_suffix('{').map_or(sig, str::trim_end)
}

// ── read ────────────────────────────────────────────────────────────────────

fn read(data: &mut Value, args: &Value) {
    let Value::Object(obj) = data else { return };
    let goal = args["goal"].as_str();
    let mut remaining = args["max_tokens"]
        .as_u64()
        .or_else(|| args["max_tokens"].as_str().and_then(|n| n.parse().ok()))
        .map_or(usize::MAX, |n| {
            n.saturating_mul(symslice_storage::config::BYTES_PER_TOKEN)
                .min(usize::MAX as u64) as usize
        });
    if let Some(Value::Array(items)) = obj.get_mut("items") {
        for item in items.iter_mut() {
            *item = read_item(item);
            let short = goal
                .zip(item["text"].as_str().filter(|_| !wants_preview(args, item)))
                .and_then(|(goal, text)| goal_lines(text, goal));
            if let Some((text, elided)) = short {
                item["text"] = json!(text);
                item["elided"] = json!(elided);
            }
            if let Some(Value::String(text)) = item.get_mut("text") {
                let cap = text.floor_char_boundary(remaining.min(text.len()));
                let truncated = text.len() > cap;
                text.truncate(cap);
                remaining -= cap;
                if truncated {
                    let shown_lines = text.bytes().filter(|&b| b == b'\n').count() as u64;
                    item["truncated"] = json!(true);
                    if let Some(path) = item["path"].as_str().or_else(|| {
                        item["id"]
                            .as_str()?
                            .trim_start_matches("section:")
                            .split_once("::")
                            .map(|(path, _)| path)
                    }) && let Some((start, end)) =
                        item["lines"][0].as_u64().zip(item["lines"][1].as_u64())
                    {
                        let next = (start + shown_lines).min(end);
                        item["follow_up"] = json!({"tool":"read","args":{"refs":[format!("{path}:{next}-{end}")],"full":true}});
                    }
                }
            }
        }
    }
    if let Some(Value::Array(errors)) = obj.get_mut("errors") {
        for e in errors.iter_mut() {
            let reference = e
                .get("requested_ref")
                .or_else(|| e.get("ref_id"))
                .or_else(|| e.get("ref_path"))
                .or_else(|| e.get("ref"))
                .cloned()
                .unwrap_or(Value::Null);
            let err = e.get("error").cloned().unwrap_or(Value::Null);
            *e = json!({ "ref": reference, "code": err["code"], "message": err["message"] });
        }
    }
    obj.retain(|k, v| {
        matches!(k.as_str(), "items" | "errors" | "structural_neighbors")
            && !v.as_array().is_some_and(Vec::is_empty)
    });
}

pub(super) const READ_PREVIEW_THRESHOLD: usize = 6_000;

fn wants_preview(args: &Value, item: &Value) -> bool {
    args["max_tokens"].is_null()
        && item["file_range"] != true
        && args["full"] != true
        && item["text"]
            .as_str()
            .is_some_and(|text| text.len() > READ_PREVIEW_THRESHOLD)
}

pub(super) fn finish_read(svc: &super::CodeService, args: &Value, value: &mut Value) {
    let data = &mut value["data"];
    let missing: Vec<_> = data["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(
            data["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item.get("code").is_some()),
        )
        .filter_map(|error| {
            let reference = error["ref"].as_str()?;
            let code = error["code"].as_str().unwrap_or("READ_FAILED");
            let message = error["message"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default();
            let end = message.floor_char_boundary(message.len().min(120));
            let reference = reference.replace(['\n', '\r'], " ");
            Some(format!("{reference} ({code}: {})", &message[..end]))
        })
        .collect();
    if !missing.is_empty() {
        data["missing"] = json!(format!("Missing refs: {}", missing.join(", ")));
    }
    let mut previewed = false;
    if let Some(items) = data["items"].as_array_mut() {
        for item in items {
            if crate::rpc::check_cancelled().is_err() {
                break;
            }
            if args["full"] != true
                && args["max_tokens"].is_null()
                && args["goal"].is_null()
                && !wants_preview(args, item)
                && preview_symbol(item)
            {
                previewed = true;
            } else if wants_preview(args, item) {
                previewed |= preview_read(svc, item);
            }
            if let Some(fields) = item.as_object_mut() {
                fields.remove("file_range");
            }
        }
    }
    if !missing.is_empty() || previewed {
        value["_meta"]["confidence"] = json!("partial");
    }
    if previewed
        && args["goal"]
            .as_str()
            .is_some_and(|goal| !goal.trim().is_empty())
    {
        crate::service::agent_v1::warnings::push(
            value,
            json!({"code":"GOAL_NOT_APPLIED", "message":"Large items use a preview. Pass goal with full=true or a narrower range to filter the body."}),
        );
    }
    if !missing.is_empty()
        && !value["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|w| w["code"] == "PARTIAL_BATCH"))
    {
        crate::service::agent_v1::warnings::push(value, json!({"code":"PARTIAL_BATCH"}));
    }
}

fn preview_symbol(item: &mut Value) -> bool {
    let Some((path, kind)) = item["id"].as_str().and_then(|id| {
        let (path, tail) = id.split_once("::")?;
        Some((path, tail.rsplit_once('#')?.1))
    }) else {
        return false;
    };
    if !matches!(kind, "function" | "method") || path.starts_with("section:") {
        return false;
    }
    let Some(start) = item["lines"][0].as_u64() else {
        return false;
    };
    let text = item["text"].as_str().unwrap_or_default();
    if text.len() <= 800 {
        return false;
    }
    let lines: Vec<_> = text.lines().collect();
    if lines.len() < 21 {
        return false;
    }
    let head = if lines.len() >= 100 {
        lines.len().div_ceil(2)
    } else {
        8
    };
    let tail = lines.len() - 5;
    let mut omitted = Vec::new();
    if let Some((first, quote)) = lines.iter().take(head).enumerate().find_map(|(i, line)| {
        let line = line.trim_start();
        ["\"\"\"", "'''"]
            .into_iter()
            .find(|quote| {
                line.strip_prefix(quote)
                    .is_some_and(|rest| !rest.contains(quote))
            })
            .map(|quote| (i, quote))
    }) && first > 0
        && let Some(last) = lines[first + 1..]
            .iter()
            .position(|line| line.trim_end().ends_with(quote))
            .map(|i| first + 1 + i)
        && last >= first + 3
        && last < head
    {
        omitted.push((first, last + 1));
    }
    omitted.push((head, tail));
    let mut body = Vec::new();
    let mut refs = Vec::new();
    let mut next = 0;
    for (first, last) in omitted {
        body.extend(lines[next..first].iter().map(|line| (*line).to_owned()));
        let (start, end) = (start + first as u64, start + last as u64 - 1);
        body.push(format!("… lines {start}-{end} omitted …"));
        refs.push(format!("{path}:{start}-{end}"));
        next = last;
    }
    body.extend(lines[next..].iter().map(|line| (*line).to_owned()));
    let body = body.join("\n");
    if body.len() + 150 >= text.len() {
        return false;
    }
    item["text"] = json!(body);
    item["truncated"] = json!(true);
    item["follow_up"] = json!({"tool":"read","args":{"refs":refs,"full":true}});
    true
}

fn preview_read(svc: &super::CodeService, item: &mut Value) -> bool {
    let id = item["id"].as_str();
    let section = id.is_some_and(|id| id.starts_with("section:"));
    let Some(path) = item["path"].as_str().or_else(|| {
        id?.trim_start_matches("section:")
            .split_once("::")
            .map(|(path, _)| path)
    }) else {
        return false;
    };
    let Some((start, end)) = item["lines"][0].as_u64().zip(item["lines"][1].as_u64()) else {
        return false;
    };
    let text = item["text"].as_str().unwrap_or_default();
    let line_cap: usize = text.split_inclusive('\n').take(12).map(str::len).sum();
    let bytes = text.floor_char_boundary(line_cap.min(1_200));
    let shown = &text[..bytes];
    let next = start + shown.bytes().filter(|&b| b == b'\n').count() as u64;
    let tail_start = text
        .trim_end_matches('\n')
        .rmatch_indices('\n')
        .nth(4)
        .map(|(i, _)| i + 1);
    let mut omitted_end = end;
    let mut preview = shown.trim_end_matches('\n').to_owned();
    if id.is_some()
        && let Some(tail_start) = tail_start.filter(|&i| i > bytes && text.len() - i <= 220)
    {
        omitted_end = start + text[..tail_start].bytes().filter(|&b| b == b'\n').count() as u64 - 1;
        preview.push_str(&format!(
            "\n… lines {}-{omitted_end} omitted …\n",
            next.min(omitted_end)
        ));
        preview.push_str(&text[tail_start..]);
    }
    let follow_up = json!({"tool":"read","args":{"refs":[format!("{path}:{}-{omitted_end}", next.min(omitted_end))],"full":true}});
    if section {
        item["signature"] = json!(preview.lines().next().unwrap_or_default());
        item["outline"] = json!([]);
    } else if !item["outline"].is_array() {
        let (signature, docstring, outline) = preview_structure(svc, path, start, end);
        if let Some(signature) = signature {
            item["signature"] = json!(signature);
        }
        if let Some(docstring) = docstring {
            item["docstring"] = json!(docstring);
        }
        item["outline"] = json!(outline);
    }
    item["text"] = json!(preview);
    item["truncated"] = json!(true);
    item["follow_up"] = follow_up;
    true
}

#[tracing::instrument(level = "debug", name = "read_preview_parse", skip_all)]
fn preview_structure(
    svc: &super::CodeService,
    path: &str,
    start: u64,
    end: u64,
) -> (Option<String>, Option<String>, Vec<Value>) {
    let empty = (None, None, Vec::new());
    let Ok((root, _)) = svc.workspace_root() else {
        return empty;
    };
    let Ok((source, _)) = symslice_storage::source_file::read_source(&root, path) else {
        return empty;
    };
    let symbols = svc
        .indexer()
        .extract_symbols(&root, &root.join(path), &source);
    let enclosing = symbols
        .iter()
        .filter(|s| u64::from(s.start_line) <= start && u64::from(s.end_line) >= end)
        .min_by_key(|s| s.source_text.len());
    let head = enclosing.map(|s| s.signature.clone());
    let docs = enclosing
        .filter(|s| !s.summary.is_empty() && s.summary != s.signature)
        .map(|s| s.summary[..s.summary.floor_char_boundary(s.summary.len().min(600))].to_owned());
    let outline = symbols
        .iter()
        .filter(|s| {
            u64::from(s.start_line) >= start
                && u64::from(s.end_line) <= end
                && enclosing.is_none_or(|outer| s.id != outer.id)
                && matches!(
                    <&str>::from(s.kind),
                    "function"
                        | "method"
                        | "class"
                        | "struct"
                        | "enum"
                        | "trait"
                        | "interface"
                        | "type"
                        | "module"
                )
        })
        .take(12)
        .map(|s| json!([s.qualified_name, s.start_line, s.end_line]))
        .collect();
    (head, docs, outline)
}

fn read_item(item: &Value) -> Value {
    if let Some(error) = item.get("error") {
        return json!({ "ref": item.get("ref").cloned().unwrap_or(Value::Null), "code": error["code"], "message": error["message"] });
    }
    let r = &item["ref"];
    let id = item
        .get("id")
        .or_else(|| r.get("stable_id"))
        .or_else(|| r.get("id"))
        .and_then(Value::as_str);
    let mut out = Map::new();
    if item["read_scope"] == "file_range" {
        out.insert("file_range".into(), json!(true));
    }
    match id {
        Some(id) if r["kind"] == "section" => {
            out.insert("id".into(), json!(format!("section:{id}")));
        }
        Some(id) => {
            out.insert("id".into(), json!(id));
        }
        None => {
            let path = item
                .get("file")
                .or_else(|| r.get("path"))
                .cloned()
                .unwrap_or(Value::Null);
            out.insert("path".into(), path);
        }
    }
    let start = item
        .get("line")
        .or_else(|| item.get("start_line"))
        .or_else(|| r.get("start_line"));
    let end = item.get("end_line").or_else(|| r.get("end_line"));
    if let (Some(s), Some(e)) = (start, end) {
        out.insert("lines".into(), json!([s, e]));
    }
    if let Some(n) = item.get("line_count") {
        out.insert("line_count".into(), n.clone());
    }
    for flag in [
        "source_drift",
        "truncated",
        "start_line_clamped",
        "end_line_clamped",
    ] {
        if item.get(flag) == Some(&Value::Bool(true)) {
            out.insert(flag.into(), json!(true));
        }
    }
    if let Some(hint) = item.get("next_step_hint").or_else(|| item.get("hint")) {
        out.insert("hint".into(), hint.clone());
    }
    let text = item
        .get("source")
        .or_else(|| item.get("content"))
        .or_else(|| item.get("text"));
    if let Some(text) = text {
        out.insert("text".into(), text.clone());
    }
    for field in ["resolved_as", "alternatives"] {
        if let Some(value) = item.get(field) {
            out.insert(field.into(), value.clone());
        }
    }
    if item["outline"].is_array() && item["signature"].is_string() {
        for field in ["signature", "docstring", "outline"] {
            if let Some(value) = item.get(field) {
                out.insert(field.into(), value.clone());
            }
        }
    }
    Value::Object(out)
}

// ── goal-guided read ────────────────────────────────────────────────────────

/// Bodies shorter than this are returned whole even with a goal.
const GOAL_MIN_LINES: usize = 25;

/// Keep the lines of a long body that mention the goal's words, plus the first two lines,
/// the last line and one line of context; runs of other lines become "… N lines" markers.
/// Returns None when nothing matches or nothing would be cut.
fn goal_lines(text: &str, goal: &str) -> Option<(String, usize)> {
    let words: Vec<String> = goal
        .split(|c: char| !c.is_alphanumeric())
        .flat_map(split_identifier)
        .filter(|w| w.len() >= 3)
        .collect();
    let lines: Vec<&str> = text.lines().collect();
    if words.is_empty() || lines.len() < GOAL_MIN_LINES {
        return None;
    }
    let hits: Vec<usize> = (0..lines.len())
        .filter(|&i| {
            let line = lines[i].to_lowercase();
            words.iter().any(|w| line.contains(w.as_str()))
        })
        .collect();
    if hits.is_empty() {
        return None;
    }
    let mut keep = vec![false; lines.len()];
    for i in [0, 1, lines.len() - 1] {
        keep[i] = true;
    }
    for &i in &hits {
        let last = (i + 1).min(lines.len() - 1);
        keep[i.saturating_sub(1)..=last].fill(true);
    }
    let mut out: Vec<String> = Vec::new();
    let (mut skipped, mut elided) = (0, 0);
    for (i, line) in lines.iter().enumerate() {
        if keep[i] {
            if skipped > 0 {
                out.push(format!("… {skipped} lines"));
            }
            skipped = 0;
            out.push((*line).to_string());
        } else {
            skipped += 1;
            elided += 1;
        }
    }
    (elided > 0).then(|| (out.join("\n"), elided))
}

/// Lowercase words of an identifier: "parseExcludes_file" -> parse, excludes, file.
fn split_identifier(word: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for c in word.chars() {
        if (c == '_' || (c.is_uppercase() && prev_lower)) && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        }
        if c != '_' {
            current.extend(c.to_lowercase());
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

// ── references ──────────────────────────────────────────────────────────────

/// Symbol references grouped by file: rows [line, column, kind, enclosing], where kind is
/// def, use or the weak evidence label and enclosing is the caller's ref after `path::`.
fn references(data: &mut Value, args: &Value) {
    let Value::Object(obj) = data else { return };
    let mut out = Map::new();
    if let Some(id) = obj.get("identifier") {
        out.insert("identifier".into(), id.clone());
    }
    out.insert("files".into(), group_rows(obj.get("items")));
    if obj.contains_key("overrides") {
        out.insert(
            "overrides".into(),
            group_reference_rows(obj.get("overrides"), true),
        );
    }
    if let Some(count) = obj
        .get("ambiguous_reference_count")
        .filter(|n| n.as_u64().unwrap_or(0) > 0)
    {
        out.insert("ambiguous_count".into(), count.clone());
        out.insert("ambiguous".into(), group_rows(obj.get("ambiguous")));
    }
    if let Some(count) = obj.get("name_only_count") {
        out.insert("name_only_count".into(), count.clone());
        if args["include_weak"] != true {
            let mut next = args.clone();
            next["include_weak"] = json!(true);
            out.insert("follow_up".into(), json!({"tool":"references","args":next}));
        }
    }
    if obj.contains_key("weak_hits") {
        out.insert("weak".into(), group_rows(obj.get("weak_hits")));
    }
    for key in ["truncated", "scan", "total", "total_count", "text_matches"] {
        if let Some(v) = obj.get(key).filter(|v| **v != Value::Bool(false)) {
            out.insert(key.into(), v.clone());
        }
    }
    *data = Value::Object(out);
}

fn group_rows(rows: Option<&Value>) -> Value {
    group_reference_rows(rows, false)
}

fn group_reference_rows(rows: Option<&Value>, implementation_names: bool) -> Value {
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for row in rows.and_then(Value::as_array).into_iter().flatten() {
        let file = row["file"].as_str().unwrap_or_default().to_string();
        let kind = match (row["kind"].as_str(), row["body_match_kind"].as_str()) {
            (Some("definition"), _) => "def",
            (Some("reference"), _) => "use",
            (_, Some("identifier_syntax")) => "use",
            (_, Some(other)) => other,
            (Some(other), None) => other,
            (None, None) => "text",
        };
        let mut cells = vec![
            row["line"].clone(),
            row.get("column").cloned().unwrap_or(Value::Null),
            json!(kind),
        ];
        if kind == "def" && implementation_names {
            let name = if row["enclosing_kind"].is_string() {
                row["enclosing_symbol"].as_str()
            } else {
                row["name"].as_str()
            };
            if let Some(name) = name {
                cells.push(json!(name));
            }
        } else if kind != "def"
            && let Some(kind_of) = row["enclosing_kind"].as_str()
        {
            let chain: Vec<&str> = row["call_chain"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let name = if chain.is_empty() {
                row["enclosing_symbol"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            } else {
                chain.join(".")
            };
            if !name.is_empty() {
                cells.push(json!(format!("{name}#{kind_of}")));
            }
        }
        if let Some(evidence) = row.get("evidence") {
            cells.resize(4, Value::Null);
            cells.push(evidence.clone());
        }
        match groups.iter_mut().find(|(f, _)| *f == file) {
            Some((_, list)) => list.push(Value::Array(cells)),
            None => groups.push((file, vec![Value::Array(cells)])),
        }
    }
    Value::Object(
        groups
            .into_iter()
            .map(|(f, rows)| (f, Value::Array(rows)))
            .collect(),
    )
}

/// Path lists grouped by directory: {"dir": ["a.rs", "b.rs"]}; root files under "".
fn group_paths(paths: &Value) -> Value {
    let mut groups: Map<String, Value> = Map::new();
    for p in paths
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
        if let Value::Array(list) = groups.entry(dir.to_string()).or_insert_with(|| json!([])) {
            list.push(json!(name));
        }
    }
    Value::Object(groups)
}

fn imports(data: &mut Value) {
    let Value::Object(obj) = data else { return };
    let mut out = Map::new();
    for key in [
        "imports",
        "importers",
        "candidate_imports",
        "candidate_usage_importers",
    ] {
        let Some(list) = obj.get(key) else { continue };
        let shown = list.as_array().map_or(0, Vec::len) as u64;
        // Empty candidate lists are omitted; their totals still show what a limit cut.
        if !(key.starts_with("candidate") && shown == 0) {
            out.insert(key.into(), group_paths(list));
        }
        if let Some(total) = obj
            .get(&format!("total_{key}"))
            .and_then(Value::as_u64)
            .filter(|t| *t > shown)
        {
            out.insert(format!("total_{key}"), json!(total));
        }
    }
    if obj.get("truncated") == Some(&Value::Bool(true)) {
        out.insert("truncated".into(), json!(true));
    }
    *data = Value::Object(out);
}

// ── impact ──────────────────────────────────────────────────────────────────

fn impact(data: &mut Value) {
    let Value::Object(obj) = data else { return };
    let mut out = Map::new();
    for key in [
        "identifier",
        "new_name",
        "status",
        "ambiguous_count",
        "weak_count",
        "reference_count",
        "follow_up",
        "safe",
        "truncated",
        "scan",
        "text_matches",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    for (field, output) in [
        ("resolved_sites", "sites"),
        ("ambiguous_sites", "ambiguous_sites"),
        ("overrides", "overrides"),
    ] {
        if obj.contains_key(field) {
            out.insert(output.into(), group_rows(obj.get(field)));
        }
    }
    if let Some(files) = obj.get("symbol_scoped_files") {
        out.insert("files".into(), group_paths(files));
    }
    if let Some(files) = obj.get("ambiguous_files") {
        out.insert("ambiguous_files".into(), group_paths(files));
    }
    if let Some(files) = obj.get("weak_files_text_mentions") {
        out.insert("weak_files".into(), group_paths(files));
    }
    for (from, to) in [
        ("scanned_identifier_references", "references"),
        ("ambiguous_references", "ambiguous"),
        ("candidate_text_hits", "text_hits"),
        ("identifier_match_pct", "identifier_match_pct"),
        ("collision_count_with_new_name", "collisions"),
        ("collision_files", "collision_files"),
    ] {
        if let Some(v) = obj.get(from) {
            out.insert(to.into(), v.clone());
        }
    }
    *data = Value::Object(out);
}

// ── health and repo outline ─────────────────────────────────────────────────

/// Entry points listed per role; a role with more than ENTRY_CAP files (django has 661
/// package __init__.py files) shows the first ENTRY_CAP and its total.
const ENTRY_CAP: usize = 20;

fn entrypoints(data: &mut Value) {
    let Some(Value::Array(entries)) = data.get_mut("entrypoints").map(Value::take) else {
        return;
    };
    let mut roles: Map<String, Value> = Map::new();
    let mut totals: Map<String, Value> = Map::new();
    for entry in &entries {
        let role = entry["role"].as_str().unwrap_or("entry").to_string();
        let Value::Array(list) = roles.entry(role.clone()).or_insert_with(|| json!([])) else {
            continue;
        };
        if list.len() < ENTRY_CAP {
            list.push(entry["path"].clone());
        }
        let total = totals.entry(role).or_insert_with(|| json!(0));
        *total = json!(total.as_u64().unwrap_or(0) + 1);
    }
    totals.retain(|_, n| n.as_u64().unwrap_or(0) > ENTRY_CAP as u64);
    data["entrypoints"] = Value::Object(roles);
    if !totals.is_empty() {
        data["entrypoints_total"] = Value::Object(totals);
    }
}

fn health(data: &mut Value) {
    let Value::Object(obj) = data else { return };
    obj.remove("analysis_notes");
    if let Some(Value::Object(evidence)) = obj.get_mut("evidence") {
        evidence.remove("meaning");
    }
    if let Some(Value::Array(gaps)) = obj.get_mut("gaps") {
        for gap in gaps.iter_mut().filter_map(Value::as_object_mut) {
            gap.remove("reason");
            if gap.contains_key("symbol_id") {
                gap.remove("name");
                gap.remove("file");
            }
        }
    }
}

/// Generic trims: no echoed analysis/view, no built-in language list, no nulls, floats to 3 places.
fn slim(value: &mut Value) {
    if let Value::Object(obj) = value {
        obj.remove("analysis");
        obj.remove("view");
        if let Some(Value::Object(coverage)) = obj.get_mut("coverage") {
            coverage.remove("builtin_languages");
        }
    }
    round(value);
}

fn round(value: &mut Value) {
    match value {
        Value::Number(n) if n.is_f64() => {
            if let Some(f) = n.as_f64() {
                *value = json!((f * 1000.0).round() / 1000.0);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(round),
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(round);
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;
