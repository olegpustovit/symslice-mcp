use std::fmt::Write;
use std::path::Path;

use serde_json::Value;

/// Renders an answer as (stdout, stderr): results on stdout, errors and warnings on stderr.
pub(super) fn render(
    tool: &str,
    args: &Value,
    answer: &Value,
    root: Option<&Path>,
) -> (String, String) {
    let mut out = String::new();
    let mut err = String::new();
    let data = &answer["data"];
    if answer["ok"] != true {
        let error = &answer["error"];
        let _ = writeln!(err, "{} {}", text(&error["code"]), text(&error["message"]));
    } else {
        match tool {
            "search" if data["files"].is_array() => search(&mut out, data),
            "outline" if data["symbols"].is_array() => outline(&mut out, data),
            "read" => read(&mut out, &mut err, data, args),
            "references" if data["files"].is_object() => references(&mut out, data, root),
            "references" if super::no_result(tool, args, answer) => {}
            "impact" => impact(&mut out, data),
            _ => summary(&mut out, data, ""),
        }
        follow_up(&mut out, tool, args, answer);
        if out.is_empty() && err.is_empty() {
            err.push_str("No results.\n");
        }
    }
    let mut warnings = Vec::new();
    if answer["stale"] == true {
        const SHOWN_PATHS: usize = 5;
        let paths = answer["stale_files"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let shown = paths
            .iter()
            .take(SHOWN_PATHS)
            .map(display)
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(match paths.len() {
            0 => "index may be stale (freshness check incomplete)".into(),
            n if n > SHOWN_PATHS => format!("index stale ({n} files remaining, including {shown})"),
            n => format!("index stale ({n} remaining: {shown})"),
        });
    }
    for (field, key) in [("index", "index"), ("_meta", "confidence")] {
        let value = if field == key {
            &answer[field]
        } else {
            &answer[field][key]
        };
        if let Some(value) = value
            .as_str()
            .filter(|value| key != "confidence" || *value != "safe")
        {
            warnings.push(format!("{key}={value}"));
        }
    }
    if let Some(notices) = answer["warnings"].as_array() {
        warnings.extend(notices.iter().filter_map(|warning| {
            warning
                .as_str()
                .or_else(|| warning["code"].as_str())
                .map(str::to_owned)
        }));
    }
    if !warnings.is_empty() {
        let _ = writeln!(err, "Warning: {}", warnings.join(", "));
    }
    (out, err)
}

/// `path:line: enclosing: text`, resolved rows first; name-only rows collapse into a count.
fn references(out: &mut String, data: &Value, root: Option<&Path>) {
    if let Some(coverage) = data["text_matches"]["coverage"].as_str() {
        let _ = writeln!(out, "{coverage}");
    }
    reference_rows(out, &data["files"], root);
    if data["overrides"].is_object() {
        let _ = writeln!(out, "overrides:");
        reference_rows(out, &data["overrides"], root);
    }
    let matches = &data["text_matches"];
    text_rows(out, "likely calls (unbound)", &matches["likely_calls"]);
    text_rows(out, "other mentions", &matches["residual"]);
    if let Some(counts) = matches["other_counts"]
        .as_object()
        .filter(|counts| !counts.is_empty())
    {
        let _ = writeln!(
            out,
            "## other mentions summarized by file (use symslice refs --all)"
        );
        for (file, tags) in counts {
            let tags = tags
                .as_object()
                .into_iter()
                .flatten()
                .map(|(tag, count)| format!("{count} {tag}"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "{file}: {tags}");
        }
    }
    if let Some(overflow) = matches["residual_overflow"].as_str() {
        let _ = writeln!(out, "{overflow} (use symslice refs --all)");
    }
}

fn text_rows(out: &mut String, title: &str, groups: &Value) {
    let Some(groups) = groups.as_object().filter(|groups| !groups.is_empty()) else {
        return;
    };
    let _ = writeln!(out, "## {title}");
    for (file, rows) in groups {
        let _ = writeln!(out, "{file}");
        for row in rows.as_array().into_iter().flatten() {
            let _ = writeln!(out, "  L{}: {}", row[0], text(&row[1]));
        }
    }
}

fn reference_rows(out: &mut String, group: &Value, root: Option<&Path>) {
    for (path, rows) in group.as_object().into_iter().flatten() {
        let Some(rows) = rows.as_array() else {
            continue;
        };
        let source = root
            .and_then(|root| std::fs::read(root.join(path)).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let lines: Vec<&str> = source.lines().collect();
        let mut rows: Vec<&Value> = rows.iter().collect();
        rows.sort_by_key(|row| row[0].as_u64());
        for row in rows {
            let line = row[0].as_u64().unwrap_or(0);
            let label = match (row[3].as_str(), text(&row[2])) {
                (Some(enclosing), _) => enclosing
                    .rsplit_once('#')
                    .map_or(enclosing, |(name, _)| name),
                (None, "def") => "(definition)",
                (None, "import") => "(import)",
                (None, _) => "(top level)",
            };
            let code = lines
                .get((line as usize).wrapping_sub(1))
                .map_or("", |l| l.trim());
            let code = &code[..code.floor_char_boundary(code.len().min(200))];
            let _ = write!(out, "{path}:{line}: {label}: {code}");
            if let Some(evidence) = row[4].as_str() {
                let _ = write!(out, " [{evidence}]");
            }
            out.push('\n');
        }
    }
}

/// One summary line; the CLI appends the reference rows for the same symbol.
fn impact(out: &mut String, data: &Value) {
    let mut parts = Vec::new();
    for (key, value) in data.as_object().into_iter().flatten() {
        if key == "text_matches" {
            continue;
        }
        match value {
            Value::Null => {}
            Value::Object(groups) => {
                let n: usize = groups
                    .values()
                    .map(|v| v.as_array().map_or(1, Vec::len))
                    .sum();
                parts.push(format!("{key}={n}"));
            }
            Value::Array(items) if items.is_empty() => {}
            Value::Array(items) => parts.push(format!(
                "{key}=[{}]",
                items.iter().map(display).collect::<Vec<_>>().join(", ")
            )),
            _ if key == "identifier" => {}
            _ => parts.push(format!("{key}={}", display(value))),
        }
    }
    let _ = writeln!(
        out,
        "## impact {}: {}",
        text(&data["identifier"]),
        parts.join(", ")
    );
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn display(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().replace(['\n', '\r'], " "),
        Value::Null => String::new(),
        _ => value.to_string(),
    }
}

fn search(out: &mut String, data: &Value) {
    let Some(files) = data["files"].as_array() else {
        return;
    };
    let mut groups = vec![Vec::new(); files.len()];
    if let Some(rows) = data["rows"].as_array() {
        for row in rows {
            if let Some(group) = row[0].as_u64().and_then(|i| groups.get_mut(i as usize)) {
                group.push(row);
            }
        }
    }
    for (path, rows) in files.iter().zip(groups) {
        let _ = writeln!(out, "{}", display(path));
        for row in rows {
            let signature = display(&row[4]);
            let signature = if signature.is_empty() {
                display(&row[3])
            } else {
                signature
            };
            let _ = writeln!(
                out,
                "  {}",
                declaration(&display(&row[1]), text(&row[2]), &signature)
            );
        }
    }
}

fn outline(out: &mut String, data: &Value) {
    let _ = writeln!(out, "{}", display(&data["path"]));
    if let Some(rows) = data["symbols"].as_array() {
        for row in rows {
            let symbol = text(&row[2]);
            let (name, kind) = symbol.rsplit_once('#').unwrap_or((symbol, ""));
            let signature = display(&row[3]);
            let signature = if signature.is_empty() {
                name
            } else {
                &signature
            };
            let lines = format!("{}-{}", display(&row[0]), display(&row[1]));
            let _ = writeln!(out, "  {}", declaration(&lines, kind, signature));
        }
    }
}

fn declaration(lines: &str, kind: &str, signature: &str) -> String {
    let kind = if signature.starts_with(&format!("{kind} ")) {
        ""
    } else {
        kind
    };
    [lines, kind, signature]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn read(out: &mut String, err: &mut String, data: &Value, args: &Value) {
    let mut groups: Vec<(&str, Vec<(&str, &Value)>)> = Vec::new();
    if let Some(items) = data["items"].as_array() {
        for item in items.iter().filter(|item| item["code"].is_null()) {
            let id = text(&item["id"]).trim_start_matches("section:");
            let (path, symbol) = id.split_once("::").unwrap_or((text(&item["path"]), ""));
            if let Some((_, group)) = groups.iter_mut().find(|(key, _)| *key == path) {
                group.push((symbol, item));
            } else {
                groups.push((path, vec![(symbol, item)]));
            }
        }
    }
    for (path, items) in groups {
        let _ = writeln!(out, "{path}");
        for (symbol, item) in items {
            let (name, kind) = symbol.rsplit_once('#').unwrap_or((symbol, ""));
            let lines = format!(
                "{}-{}",
                display(&item["lines"][0]),
                display(&item["lines"][1])
            );
            let header = [lines.as_str(), kind, name].join(" ");
            let _ = writeln!(
                out,
                "  {}
{}",
                header.trim_end(),
                text(&item["text"])
            );
            if let Some(docstring) = item["docstring"].as_str() {
                let _ = writeln!(out, "  Docstring: {}", docstring.trim().replace('\n', " "));
            }
            if let Some(reference) = item["follow_up"]["args"]["refs"][0].as_str() {
                let _ = writeln!(out, "Next: symslice read --full -- {}", quote(reference));
            }
        }
    }
    if let Some(missing) = data["missing"].as_str() {
        let _ = writeln!(err, "{missing}");
    }
    if let Some(refs) = args["refs"].as_array().filter(|refs| refs.len() > 64) {
        let rest = refs[64..]
            .iter()
            .map(|reference| quote(text(reference)))
            .collect::<Vec<_>>();
        let full = if args["full"] == true { " --full" } else { "" };
        let _ = writeln!(out, "Next: symslice read{full} -- {}", rest.join(" "));
    }
}

fn follow_up(out: &mut String, tool: &str, args: &Value, answer: &Value) {
    let data = &answer["data"];
    let cursor = data["cursor"].as_str();
    let truncated = data["truncated"] == true
        || cursor.is_some()
        || answer["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|w| w == "TRUNCATED"));
    let (mut command, options, positional, default_limit, max_limit) = match tool {
        "search" if truncated => (
            "symslice search".to_owned(),
            &["mode", "scope"][..],
            "query",
            25,
            50,
        ),
        "references" if truncated => ("symslice refs".to_owned(), &["scope"][..], "ref", 50, 500),
        "impact" if truncated => {
            let _ = writeln!(
                out,
                "Inspect reference evidence: symslice refs --limit=500 -- {}",
                quote(text(&args["ref"]))
            );
            return;
        }
        _ => return,
    };
    for key in options {
        if let Some(value) = args[key].as_str() {
            let _ = write!(command, " --{key}={}", quote(value));
        }
    }
    if let Some(cursor) = cursor {
        if let Some(limit) = args["limit"].as_u64() {
            let _ = write!(command, " --limit={limit}");
        }
        let _ = write!(command, " --cursor={}", quote(cursor));
    } else {
        let limit = args["limit"].as_u64().unwrap_or(default_limit);
        if limit >= max_limit {
            out.push_str("Narrow --scope for more results.\n");
            return;
        }
        let _ = write!(command, " --limit={}", (limit * 2).min(max_limit));
    }
    let _ = writeln!(out, "Next: {command} -- {}", quote(text(&args[positional])));
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn summary(out: &mut String, value: &Value, indent: &str) {
    match value {
        Value::Object(object) => {
            for (key, child) in object.iter().filter(|(_, child)| !child.is_null()) {
                if child.is_object()
                    || child.is_array()
                        && child.as_array().is_some_and(|rows| {
                            rows.iter().any(|row| row.is_array() || row.is_object())
                        })
                {
                    let _ = writeln!(out, "{indent}{key}:");
                    summary(out, child, &format!("{indent}  "));
                } else {
                    let _ = writeln!(out, "{indent}{key}: {}", cells(child));
                }
            }
        }
        Value::Array(rows) => {
            for row in rows {
                if row.is_object() {
                    out.push_str(indent);
                    for (key, value) in row
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter(|(_, v)| !v.is_null())
                    {
                        let _ = write!(out, "{key}={} ", cells(value));
                    }
                    out.push('\n');
                } else {
                    let _ = writeln!(out, "{indent}{}", cells(row));
                }
            }
        }
        _ => {
            let _ = writeln!(out, "{indent}{}", display(value));
        }
    }
}

fn cells(value: &Value) -> String {
    value.as_array().map_or_else(
        || display(value),
        |values| {
            values
                .iter()
                .filter(|v| !v.is_null())
                .map(display)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}
