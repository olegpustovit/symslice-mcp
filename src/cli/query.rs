//! One-shot shell access to the six public tools.

use std::ffi::OsString;
use std::io::{self, Write};

use serde_json::{Value, json};
use symslice_engine::explore::{grep, show};
use symslice_engine::{config::AppConfig, service::CodeService};

use super::{LogFormat, arg_string, init_tracing, option_string, take_flag};

#[path = "query_output.rs"]
mod output;

const HELP: &str = "Usage: symslice [--json] COMMAND
  grep [OPTIONS] PATTERN [PATH...]  Search text with enclosing symbols
  show TARGET...  Print numbered symbol bodies or line ranges
  search QUERY [--mode keyword|nl|regex] [--scope GLOB] [--limit N] [--cursor CURSOR]
  outline PATH | --repo
  read REF... [--full]     path::Name, path:Name, path:line or path:start-end
  refs NAME_OR_REF [--limit N] [--scope GLOB] [--all]   path:line: enclosing: text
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
    let mut envelope = false;
    while take_flag(&mut args, "--json") {
        envelope = true;
    }
    if args.first().is_some_and(|arg| arg == "grep") {
        std::process::exit(grep::run(args.split_off(1)));
    }
    if args.first().is_some_and(|arg| arg == "show") {
        init_tracing(LogFormat::Pretty);
        std::process::exit(show::run(args.split_off(1)));
    }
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
    let all = command == "refs" && take_flag(&mut args, "--all");
    let (tool, mut arguments) = parse(&command, args)?;
    if tool == "references" && all {
        arguments["include_weak"] = json!(true);
    }
    init_tracing(LogFormat::Pretty);
    let cwd = std::env::current_dir()?.canonicalize()?;
    let config = AppConfig::load();
    let root = CodeService::cli_workspace_store(&config, &cwd).map(|(root, _)| root);
    let service = CodeService::new_for_cli(config, &cwd)?;
    let answer = service.dispatch_cli(tool, arguments.clone())?;
    let mut stdout = io::stdout().lock();
    if envelope {
        serde_json::to_writer(&mut stdout, &answer)?;
        writeln!(stdout)?;
        stdout.flush()?;
        return Ok(answer["ok"] == true && !no_result(tool, &arguments, &answer));
    }
    let (mut rendered, errors) = output::render(tool, &arguments, &answer, root.as_deref());
    if tool == "impact" && answer["ok"] == true {
        let refs_args = json!({"ref": arguments["ref"], "scope": arguments["scope"]});
        // The impact call above already refreshed the index.
        let refs = service.dispatch("references", refs_args.clone())?;
        let (rows, _) = output::render("references", &refs_args, &refs, root.as_deref());
        rendered.push_str(&rows);
    }
    match stdout
        .write_all(rendered.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {}
        result => result?,
    }
    eprint!("{errors}");
    Ok(answer["ok"] == true && !no_result(tool, &arguments, &answer))
}

fn no_result(tool: &str, args: &Value, answer: &Value) -> bool {
    let data = &answer["data"];
    match tool {
        "read" => {
            data["missing"].is_string()
                && !data["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["code"].is_null()))
        }
        "references" if args["scope"].is_null() => {
            data["name_only_count"].is_null()
                && ["residual", "likely_calls", "other_counts"]
                    .iter()
                    .all(|key| {
                        data["text_matches"][key]
                            .as_object()
                            .is_none_or(serde_json::Map::is_empty)
                    })
                && ["files", "ambiguous", "weak"]
                    .iter()
                    .all(|key| data[key].as_object().is_none_or(serde_json::Map::is_empty))
        }
        "outline" => {
            !data["error"].is_null()
                || answer["warnings"].as_array().is_some_and(|warnings| {
                    warnings
                        .iter()
                        .any(|w| w == "NOT_INDEXED_PATH" || w["code"] == "NOT_INDEXED_PATH")
                })
        }
        _ => false,
    }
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
        let name = format!("--{key}");
        if matches!(*key, "limit" | "top-n")
            && args
                .iter()
                .take_while(|arg| *arg != "--")
                .zip(args.iter().skip(1))
                .any(|(arg, value)| {
                    arg == name.as_str()
                        && value
                            .to_str()
                            .is_some_and(|s| s.starts_with('-') && s.parse::<i128>().is_ok())
                })
        {
            anyhow::bail!("{name} requires a positive integer");
        }
        if let Some(value) = option_string(&mut args, &name)? {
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
        ("search", [query]) => {
            anyhow::ensure!(
                !query.trim().is_empty(),
                "search requires a non-empty query"
            );
            arguments["query"] = json!(query);
        }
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
