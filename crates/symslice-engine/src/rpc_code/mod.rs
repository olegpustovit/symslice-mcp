//! Bounded JavaScript over the workspace's public MCP tools.
mod declarations;

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use quickjs_sys::{Failure, Kind, Limits};
use serde_json::{Value, json};

use super::{dispatch, request_stopped, tool_definitions};
use crate::service::{CodeService, helpers::ToolError};

pub(super) const INSTRUCTIONS: &str = "Use code.run when one script replaces several calls, for example to find callers outside test files and read their signatures. Batch narrow reads and return only the fields you need.";
pub(super) const REQUEST_MS: u64 = 10_000;

const LIMITS: Limits = Limits {
    memory: 32 << 20,
    stack: 1 << 20,
    cpu: Duration::from_secs(2),
    calls: 200,
    source: 64 << 10,
    output: 32 << 10,
};
const OUTPUT_HINT: &str = "Return fewer fields or split the query across runs.";

pub(super) static TOOLS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("valid code profile schemas")
});
static PRELUDE: LazyLock<String> = LazyLock::new(|| {
    let names: Vec<_> = tool_definitions()
        .iter()
        .map(|tool| &tool["name"])
        .collect();
    include_str!("prelude.js").replace("__TOOLS__", &json!(names).to_string())
});

pub(super) fn call(service: &CodeService, name: &str, args: &Value) -> Value {
    match name {
        "code.run" => match args["code"]
            .as_str()
            .filter(|_| args.as_object().is_some_and(|o| o.len() == 1))
        {
            Some(code) => run(service, code),
            None => failed(
                "INVALID_ARGUMENT",
                "code.run requires a code string.",
                "Pass {code: string}.",
            ),
        },
        "describe"
            if args
                .as_object()
                .is_some_and(|o| o.is_empty() || (o.len() == 1 && args["query"].is_string())) =>
        {
            declarations::describe(args["query"].as_str().unwrap_or(""))
        }
        _ => failed(
            "INVALID_ARGUMENT",
            "describe expects an optional query string.",
            "Pass {} or {query: \"search,read\"}.",
        ),
    }
}

pub(super) fn failed(code: &str, message: &str, fix: &str) -> Value {
    json!({"result":null,"logs":[],"calls":[],"error":{"code":code,"message":message,"fix":fix,"line":null}})
}

fn run(service: &CodeService, source: &str) -> Value {
    let mut calls = Vec::new();
    let mut partial = Vec::new();
    let mut partial_bytes = 0;
    let outcome = quickjs_sys::run(
        &PRELUDE,
        source,
        &LIMITS,
        request_stopped,
        &mut |name, args| {
            let began = Instant::now();
            let result = host_call(service, name, args);
            let tool = if known(name)
                || matches!(name, "callees" | "callers" | "grep" | "show" | "files")
            {
                name
            } else {
                "unknown"
            };
            calls.push(
                json!({"tool":tool,"ok":result.is_ok(),"ms":began.elapsed().as_millis() as u64}),
            );
            match result {
                Ok(value) => {
                    let encoded = value.to_string();
                    if partial_bytes + encoded.len() < 8 * 1024 {
                        partial_bytes += encoded.len();
                        partial.push(json!({"tool":tool,"reply":value}));
                    }
                    Ok(encoded)
                }
                Err(value) => Err(value.to_string()),
            }
        },
    );
    let result = serde_json::from_str::<Value>(&outcome.result);
    let result_error = result.as_ref().err().map(|error| error.to_string());
    let mut reply = json!({"result":result.unwrap_or_default(),"logs":[],"calls":calls});
    let mut truncated = outcome.logs_truncated;
    if let Some(failure) = outcome.error {
        truncated |= failure.kind == Kind::Output;
        reply["error"] = script_error(&failure);
        if failure.kind == Kind::Exception && !partial.is_empty() {
            reply["partial"] = json!(partial);
        }
    } else if let Some(error) = result_error {
        reply["error"] = if error.starts_with("recursion limit exceeded") {
            failed(
                "CODE_DEPTH",
                "The result is nested too deeply.",
                "Return a shallower result.",
            )
        } else {
            failed(
                "CODE_ERROR",
                "The result contains invalid Unicode.",
                "Return JSON with valid Unicode strings.",
            )
        }["error"]
            .take();
    }
    if reply.get("error").is_none() {
        return json!({"result": reply["result"].take()});
    }
    // Budget the whole payload and leave room for JSON-RPC's escaped text envelope.
    let budget = LIMITS.output - 1024;
    let reserve = 160;
    let mut size = reply.to_string().len() + reserve;
    if size > budget {
        reply["result"] = Value::Null;
        reply["error"] = script_error(&Failure {
            kind: Kind::Output,
            message: "The result and call trace exceed the reply limit.".into(),
            line: None,
            data: String::new(),
        });
        truncated = true;
        size = reply.to_string().len() + reserve;
    }
    let logs = reply["logs"].as_array_mut().expect("logs array");
    for line in outcome.logs {
        let line = Value::String(line);
        size += line.to_string().len() + 1;
        if size > budget {
            truncated = true;
            break;
        }
        logs.push(line);
    }
    if truncated {
        reply["truncated"] = Value::Bool(true);
        reply["hint"] = json!(OUTPUT_HINT);
    }
    reply
}

fn known(name: &str) -> bool {
    tool_definitions().iter().any(|tool| tool["name"] == name)
}

fn host_call(service: &CodeService, name: &str, args: &str) -> Result<Value, Value> {
    if !known(name) && !matches!(name, "callees" | "callers" | "grep" | "show" | "files") {
        return Err(
            json!({"code":"UNKNOWN_TOOL","message":"Unknown symslice function.","fix":"Call describe for the available functions."}),
        );
    }
    let args: Value = serde_json::from_str(args).map_err(|error: serde_json::Error| {
        if error.to_string().starts_with("recursion limit exceeded") {
            json!({"code":"CODE_DEPTH","message":"Tool arguments are nested too deeply.","fix":"Pass a shallower argument object."})
        } else {
            json!({"code":"INVALID_ARGUMENT","message":"Tool arguments must be valid JSON.","fix":"Pass valid JSON strings and values."})
        }
    })?;
    if !args.is_object() {
        return Err(
            json!({"code":"INVALID_ARGUMENT","message":"Tool arguments must be an object.","fix":"Pass the function a single argument object."}),
        );
    }
    if request_stopped() {
        return Err(
            json!({"code":"CANCELLED","message":"Request cancelled or expired.","fix":"Retry with a smaller script."}),
        );
    }
    let value = match name {
        "callees" => service.script_callees(args),
        "callers" => service.script_callers(args),
        "grep" | "show" | "files" => explore(service, name, args),
        _ => dispatch(service, name, args),
    }.map_err(|error| {
    let default = "Check the function arguments and retry.";
    match error.downcast_ref::<ToolError>() {
        Some(error) => json!({"code":error.code,"message":error.message,"fix":error.detail["fix"].as_str().unwrap_or(default)}),
        None => json!({"code":"TOOL_ERROR","message":error.to_string(),"fix":default}),
    }
})?;
    if let Some(error) = value.get("error") {
        let fix = error["fix"]
            .as_str()
            .or_else(|| error.pointer("/detail/fix").and_then(Value::as_str))
            .or_else(|| error.pointer("/detail/hint").and_then(Value::as_str))
            .or_else(|| error.pointer("/detail/reason").and_then(Value::as_str))
            .unwrap_or("Check the arguments with describe and retry.");
        return Err(json!({"code":error["code"],"message":error["message"],"fix":fix}));
    }
    Ok(value)
}

fn explore(service: &CodeService, name: &str, args: Value) -> anyhow::Result<Value> {
    use crate::explore::{grep::code, show};
    let (root, _) = service.workspace_root()?;
    match name {
        "grep" => code::grep(&root, args),
        "show" => show::script_show(service, &root, args),
        _ => code::files(&root, args),
    }
}

fn script_error(failure: &Failure) -> Value {
    let (code, fix) = match failure.kind {
        Kind::Timeout => ("CODE_TIMEOUT", "Keep JavaScript under 2 s of CPU time."),
        Kind::Cancelled => ("CANCELLED", "Retry with a smaller script."),
        Kind::Memory => (
            "OUT_OF_MEMORY",
            "Stay under 32 MiB by processing less data at once.",
        ),
        Kind::Stack => ("CODE_STACK", "Use a loop or reduce recursion depth."),
        Kind::Async => (
            "CODE_ASYNC",
            "Resolve the returned promise using at most 1024 microtasks, or return a synchronous value.",
        ),
        Kind::Calls => ("CODE_CALLS", "Batch reads and use at most 200 tool calls."),
        Kind::Source => ("CODE_TOO_LARGE", "Limit the script source to 64 KiB."),
        Kind::Output => ("CODE_OUTPUT", OUTPUT_HINT),
        Kind::Runtime => ("CODE_RUNTIME", "Retry the script."),
        Kind::Exception => ("CODE_ERROR", "Fix the JavaScript at the reported line."),
    };
    let details: Value = serde_json::from_str(&failure.data).unwrap_or_default();
    let message = failure
        .message
        .strip_prefix("SymsliceError: ")
        .unwrap_or(&failure.message);
    json!({"code":details["code"].as_str().unwrap_or(code),"message":message,"fix":details["fix"].as_str().unwrap_or(fix),"line":failure.line})
}
