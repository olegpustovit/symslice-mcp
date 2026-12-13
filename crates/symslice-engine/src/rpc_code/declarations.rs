//! Progressive declarations generated from the direct tool schemas.

use std::fmt::Write;

use serde_json::{Value, json};

use super::tool_definitions;

#[cfg(test)]
#[path = "graph_tests.rs"]
mod graph_tests;

const EXPLORATION: &[(&str, &str)] = &[
    (
        "grep",
        "function grep(pattern: string, opts?: {i?: boolean; w?: boolean; F?: boolean; glob?: string | string[]; type?: string | string[]; context?: number; max?: number; all?: boolean; path?: string | string[]; paths?: string | string[]; dir?: string | string[]; cwd?: string | string[]}): {path: string; line: number; text: string; symbol: {name: string; kind: string; lines: [number, number]} | null; matched: boolean}[];",
    ),
    (
        "show",
        "function show(targets: string | string[] | {targets?: string | string[]; path?: string | string[]; paths?: string | string[]}): {path: string; line: number; lines: [number, number]; body: string; imports?: string; header: string; more: string | null}[];",
    ),
    (
        "files",
        "function files(glob?: string | string[] | {glob?: string | string[]; path?: string | string[]; paths?: string | string[]; dir?: string | string[]; cwd?: string | string[]}): string[];",
    ),
];

const GRAPH: &[(&str, &str, &str, &str)] = &[
    (
        "callers",
        "ref",
        "{file: string; line: number; column: number | null; ref: string; ambiguous: boolean; evidence?: string}",
        "Call sites with enclosing refs and ambiguity.",
    ),
    (
        "callees",
        "ref",
        "{line: number; column: number; ref: string; signature: string}",
        "Resolved outgoing calls.",
    ),
    ("importers", "path", "string", "Files importing this file."),
    ("imports", "path", "string", "Files imported by this file."),
    (
        "symbols",
        "path",
        "{path: string; ref: string; line: number; end: number; name: string; signature: string}",
        "Symbols and signatures.",
    ),
];

pub(super) fn describe(query: &str) -> Value {
    if query.trim().is_empty() {
        return json!({"format":"ts","text":index()});
    }
    if query.len() > 256 {
        return super::failed(
            "INVALID_ARGUMENT",
            "The describe query exceeds 256 bytes.",
            "Pass only comma-separated function names.",
        );
    }
    let names: Vec<_> = query
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() || names.iter().any(|name| !known(name)) {
        return super::failed(
            "UNKNOWN_FUNCTION",
            "The query contains an unknown function name.",
            "Call describe without a query for available names.",
        );
    }
    json!({"format":"ts","text":declarations(&names)})
}

fn known(name: &str) -> bool {
    matches!(name, "call" | "refs" | "compact" | "text")
        || EXPLORATION.iter().any(|(helper, _)| *helper == name)
        || GRAPH.iter().any(|g| g.0 == name)
        || tool_definitions().iter().any(|tool| tool["name"] == name)
}

fn positional_overload(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "search" => Some(("query", "query")),
        "outline" => Some(("path", "path")),
        "read" => Some(("ref", "refs")),
        "references" => Some(("ref", "ref")),
        "impact" => Some(("ref", "ref")),
        "health" => Some(("analysis", "analysis")),
        _ => None,
    }
}

fn index() -> String {
    let mut text = String::from(concat!(
        "declare namespace symslice {\n",
        "  type ToolReply = {ok: true; data?: unknown};\n",
        "  type GraphResult = {items: unknown[]; truncated: boolean; warnings: string[]; confidence?: string};\n",
    ));
    for tool in tool_definitions() {
        let name = tool["name"].as_str().unwrap_or_default();
        let required = tool["inputSchema"]["required"].is_array();
        let optional = if required { "" } else { "?" };
        let summary = tool["description"]
            .as_str()
            .unwrap_or_default()
            .split(". ")
            .next()
            .unwrap_or_default();
        let output = if matches!(name, "search" | "read") {
            "object[]"
        } else {
            "ToolReply"
        };
        let _ = writeln!(
            text,
            "  function {name}(args{optional}: object): {output}; // {summary}"
        );
        if let Some((param, _)) = positional_overload(name) {
            let main_optional = if name == "outline" { "?" } else { "" };
            let main = if name == "read" {
                "string | string[]"
            } else {
                "string"
            };
            let _ = writeln!(
                text,
                "  function {name}({param}{main_optional}: {main}, options?: object): {output};"
            );
        }
    }
    for (name, arg, _, description) in GRAPH {
        let (options, extra) = graph_details(name);
        let extra = if *name == "callers" {
            " & {overrides: object}"
        } else {
            extra
        };
        let _ = writeln!(
            text,
            "  function {name}({arg}: string{options}): GraphResult{extra}; // {description}"
        );
    }
    text.push_str("  function grep(pattern: string, opts?: object): object[];\n  function show(targets: string | string[]): object[];\n  function files(glob?: string | string[]): string[];\n");
    text.push_str("  function refs(ref: string | object, options?: object): object[];\n  function compact(rows: object[]): string;\n  function text(result: unknown): string;\n  function call(name: string, args?: object): ToolReply; // Dispatch by name\n}\n");
    text
}

fn declarations(names: &[&str]) -> String {
    let mut text = String::from("declare namespace symslice {\n");
    let call = names.contains(&"call");
    let refs = names.contains(&"refs");
    let has_tool = call
        || refs
        || tool_definitions()
            .iter()
            .any(|t| t["name"].as_str().is_some_and(|name| names.contains(&name)));
    if has_tool {
        text.push_str("  type ToolReply<T> = {ok: true; data?: T; status?: string; warnings?: string[]; _meta?: {confidence?: string}};\n");
    }
    for tool in tool_definitions() {
        let name = tool["name"].as_str().unwrap_or_default();
        if names.contains(&name) || (refs && name == "references") {
            tool_declaration(&mut text, name, tool);
            if refs && name == "references" {
                text.push_str("  function refs(ref: string | referencesArgs, options?: Omit<referencesArgs, \"ref\">): {path: string; line: number; column: number | null; kind: string; name?: string; ambiguous: boolean; evidence?: string}[];\n");
            }
        }
    }
    if GRAPH.iter().any(|g| names.contains(&g.0)) {
        text.push_str(
            "  type GraphResult<T> = {items: T[]; truncated: boolean; warnings: string[]; confidence?: string};\n",
        );
        for (name, arg, ty, description) in GRAPH {
            if names.contains(name) {
                let (options, extra) = graph_details(name);
                let _ = writeln!(
                    text,
                    "  // {description}\n  function {name}({arg}: string{options}): GraphResult<{ty}>{extra};"
                );
            }
        }
    }
    for (name, declaration) in EXPLORATION {
        if names.contains(name) {
            let _ = writeln!(text, "  {declaration}");
        }
    }
    if names.contains(&"compact") {
        text.push_str("  // Show signatures, one grep hit per enclosing symbol, or short excerpts of requested bodies.\n  function compact(rows: {path?: string; file?: string; line?: number; signature?: string; name?: string; body?: string; text?: string}[]): string;\n");
    }
    if names.contains(&"text") {
        text.push_str("  function text(result: unknown): string;\n");
    }
    if call {
        text.push_str("  function call(name: \"search\" | \"outline\" | \"read\" | \"references\" | \"impact\" | \"health\", args?: Record<string, unknown>): ToolReply<unknown>;\n");
    }
    text.push_str("}\n");
    text
}

fn graph_details(name: &str) -> (&'static str, &'static str) {
    match name {
        "callers" => (
            ", options?: {limit?: number; scope?: string}",
            " & {overrides: Record<string, [line: number, column: number | null, kind: string, enclosing: string | null, evidence: string][]>}",
        ),
        "callees" => ("", " & {unresolved: number}"),
        _ => ("", ""),
    }
}

fn tool_declaration(text: &mut String, name: &str, tool: &Value) {
    let schema = &tool["inputSchema"];
    let args = format!("{name}Args");
    let required = schema["required"].as_array();
    let description = tool["description"].as_str().unwrap_or_default();
    let _ = writeln!(text, "  // {description}\n  interface {args} {{");
    if let Some(fields) = schema["properties"].as_object() {
        for (key, field) in fields {
            let optional = if required.is_some_and(|keys| keys.iter().any(|k| k == key)) {
                ""
            } else {
                "?"
            };
            let _ = writeln!(text, "    {key}{optional}: {};", type_for(field));
        }
    }
    // The compact wire schemas intentionally advertise only common fields.
    let (extra, data) = tool_details(name);
    let output = match name {
        "search" => format!(
            "Array<{{path: string; line: number; name: string; kind: string; signature: string; ref: string; body?: string}}> & ToolReply<{data}>"
        ),
        "read" => format!(
            "Array<{{path?: string; line?: number; ref?: string; signature?: string; body?: string}}> & ToolReply<{data}>"
        ),
        _ => format!("ToolReply<{data}>"),
    };
    for field in extra {
        let _ = writeln!(text, "    {field};");
    }
    let skip = if required.is_some() { "" } else { "?" };
    let _ = writeln!(text, "  }}");
    if let Some((param, omit)) = positional_overload(name) {
        let main_optional = if name == "outline" { "?" } else { "" };
        let main = if name == "read" {
            "string | string[]"
        } else {
            "string"
        };
        let _ = writeln!(
            text,
            "  function {name}({param}{main_optional}: {main}, options?: Omit<{args}, \"{omit}\">): {output};"
        );
    }
    let _ = writeln!(text, "  function {name}(args{skip}: {args}): {output};");
}

fn type_for(field: &Value) -> String {
    if let Some(values) = field["enum"].as_array() {
        return values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(" | ");
    }
    match field["type"].as_str().unwrap_or_default() {
        "string" => "string".into(),
        "integer" | "number" => "number".into(),
        "boolean" => "boolean".into(),
        "array" => format!("Array<{}>", type_for(&field["items"])),
        _ => "unknown".into(),
    }
}

fn tool_details(name: &str) -> (&'static [&'static str], &'static str) {
    match name {
        "search" => (
            &[
                "limit?: number",
                "max_tokens?: number",
                "fuzzy?: boolean",
                "compact?: boolean",
                "diagnostics?: boolean",
                "with_neighbors?: boolean",
            ],
            "{files?: string[]; rows?: [file: number, line: number, kind: string, name: string, signature: string, id: string, body?: string][]; items?: unknown[]; cursor?: string; truncated?: boolean; more_paths?: string[]; hint?: string}",
        ),
        "outline" => (
            &["paths?: string[]", "view?: string", "max_tokens?: number"],
            "{path?: string; symbols?: [start: number, end: number, name: string, signature: string][]; files?: unknown[]}",
        ),
        "read" => (
            &["context_lines?: number", "with_neighbors?: boolean"],
            "{items?: {id?: string; path?: string; lines?: [number, number]; text?: string; signature?: string; truncated?: boolean}[]; errors?: {ref: string; code: string; message: string}[]}",
        ),
        "references" => (
            &["limit?: number", "scope?: string", "include_weak?: boolean"],
            "{identifier?: string; files?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string | null, evidence?: string][]>; ambiguous?: Record<string, [line: number, column: number | null, kind: string, enclosing?: string | null, evidence?: string][]>; overrides?: Record<string, [number, number | null, string, string | null, string][]>; name_only_count?: number; imports?: Record<string, string[]>; importers?: Record<string, string[]>; truncated?: boolean}",
        ),
        "impact" => (
            &["limit?: number", "scope?: string", "max_tokens?: number"],
            "{status?: string; safe?: boolean; files?: Record<string, string[]>; sites?: Record<string, [number, number | null, string, (string | null)?, string?][]>; overrides?: Record<string, [number, number | null, string, string | null, string][]>}",
        ),
        "health" => (
            &[
                "scope?: string",
                "top_n?: number",
                "max_tokens?: number",
                "min_confidence?: number",
                "include_tests?: boolean",
                "fresh?: boolean",
            ],
            "Record<string, unknown>",
        ),
        _ => (&[], "unknown"),
    }
}
