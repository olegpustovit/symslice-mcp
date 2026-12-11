//! One-shot shell access to the six public tools.

use std::ffi::OsString;
use std::io::{self, Write};

use serde_json::{Value, json};
use symslice_engine::{config::AppConfig, service::CodeService};

use super::{LogFormat, arg_string, init_tracing, option_string, take_flag};

#[path = "query_output.rs"]
mod output;

const HELP: &str = "Usage: symslice [--json] COMMAND
  search QUERY [--mode keyword|nl|regex] [--scope GLOB] [--limit N] [--cursor CURSOR]
  outline PATH | --repo
  read REF... [--full]     path::Name, path:Name, path:line or path:start-end
  refs NAME_OR_REF [--limit N] [--scope GLOB]
  impact REF [--rename NEW]
  health [ANALYSIS] [--top-n N] [--scope GLOB]
Paths are relative to the workspace root. Put -- before a positional argument starting with '-'.";

pub(super) fn run() -> i32 {
    match run_query() {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(err) => {
            eprintln!("symslice: {err:#}");
            2
        }
    }
}

fn run_query() -> anyhow::Result<bool> {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let envelope = take_flag(&mut args, "--json");
    if matches!(
        args.first().and_then(|arg| arg.to_str()),
        Some("--version" | "-V")
    ) {
        println!("symslice {}", env!("CARGO_PKG_VERSION"));
        return Ok(true);
    }
    if args.is_empty() || take_flag(&mut args, "--help") || take_flag(&mut args, "-h") {
        println!("{HELP}");
        return Ok(true);
    }
    let command = arg_string(args.remove(0))?;
    let (tool, arguments) = parse(&command, args)?;
    init_tracing(LogFormat::Pretty);
    let service =
        CodeService::new_for_cli(AppConfig::load(), &std::env::current_dir()?.canonicalize()?)?;
    let answer = service.dispatch_cli(tool, arguments.clone())?;
    let mut stdout = io::stdout().lock();
    if envelope {
        serde_json::to_writer(&mut stdout, &answer)?;
        writeln!(stdout)?;
    } else {
        let rendered = output::render(tool, &arguments, &answer);
        stdout.write_all(rendered.as_bytes())?;
    }
    stdout.flush()?;
    Ok(answer["ok"] == true)
}

fn parse(command: &str, mut args: Vec<OsString>) -> anyhow::Result<(&str, Value)> {
    let mut arguments = json!({});
    let options: &[&str] = match command {
        "search" => &["mode", "scope", "limit", "cursor"],
        "refs" => &["scope", "limit"],
        "impact" => &["rename"],
        "health" => &["scope", "top-n"],
        "read" | "outline" => &[],
        _ => anyhow::bail!("unknown command {command:?}. Use --help for usage."),
    };
    for key in options {
        if let Some(value) = option_string(&mut args, &format!("--{key}"))? {
            match *key {
                "limit" | "top-n" => {
                    let n = value.parse::<usize>().ok().filter(|n| *n > 0);
                    anyhow::ensure!(n.is_some(), "--{key} requires a positive integer");
                    arguments[if *key == "limit" { "limit" } else { "top_n" }] = json!(n);
                }
                "rename" => arguments["new_name"] = json!(value),
                _ => arguments[key] = json!(value),
            }
        }
    }
    let repo = command == "outline" && take_flag(&mut args, "--repo");
    if command == "read" && take_flag(&mut args, "--full") {
        arguments["full"] = json!(true);
    }
    let mut positionals = Vec::new();
    let mut literal = false;
    for arg in args {
        let arg = arg_string(arg)?;
        if arg == "--" && !literal {
            literal = true;
            continue;
        }
        anyhow::ensure!(
            literal || !arg.starts_with('-'),
            "unexpected option {arg:?}"
        );
        positionals.push(arg);
    }
    match (command, positionals.as_slice()) {
        ("search", [query]) => arguments["query"] = json!(query),
        ("outline", []) if repo => arguments["view"] = json!("repo"),
        ("outline", [path]) if !repo => arguments["path"] = json!(path),
        ("read", [_, ..]) => arguments["refs"] = json!(positionals),
        ("refs" | "impact", [reference]) => {
            arguments["ref"] = json!(reference);
            if arguments.get("new_name").is_some() {
                arguments["analysis"] = json!("rename_safety");
            }
        }
        ("health", []) => arguments["analysis"] = json!("repo_health"),
        ("health", [analysis]) => arguments["analysis"] = json!(analysis),
        _ => anyhow::bail!("invalid arguments for {command}. Use --help for usage."),
    }
    Ok((
        if command == "refs" {
            "references"
        } else {
            command
        },
        arguments,
    ))
}
