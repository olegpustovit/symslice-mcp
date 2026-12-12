use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use symslice_engine::{config::AppConfig, rpc::ToolProfile, service::CodeService};
use symslice_mcp::cli::{check, hooks, init};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

#[path = "cli/query.rs"]
mod query;
#[path = "cli/shim.rs"]
mod shim;
mod stdio_io;

#[derive(Clone, Copy)]
enum LogFormat {
    Pretty,
    Json,
}

struct Args {
    log_format: LogFormat,
    command: Option<Command>,
}

enum Command {
    Serve {
        workspace: Option<PathBuf>,
        profile: ToolProfile,
        output_schema: bool,
    },
    Check {
        workspace: Option<PathBuf>,
        savings: bool,
        premium_gate: bool,
    },
    Ingest {
        path: PathBuf,
        domains: String,
        full: bool,
    },
    Search {
        source_id: String,
        query: String,
        limit: usize,
        domain: Option<String>,
    },
    SelfCheck {
        workspace: Option<PathBuf>,
    },
    HookPreToolUse,
    HookPostToolUse,
    HookPreCompact,
    Init {
        workspace: bool,
        claude_code: bool,
        force: bool,
    },
}

const HELP: &str = "Usage: symslice-mcp [--log-format pretty|json] [COMMAND]\n\
  serve [--workspace PATH] [--profile tools|code|both] [--output-schema]  Start the MCP server (default)\n\
  check [--workspace PATH] [--savings|--premium-gate]\n\
  self-check [--workspace PATH]\n\
  ingest PATH [--domains code|docs|auto] [--full]\n\
  search SOURCE_ID QUERY [--limit N] [--domain DOMAIN]\n\
  init [--workspace] [--claude-code] [--force]\n\
  hook-pretooluse | hook-posttooluse | hook-precompact";

fn parse_args() -> anyhow::Result<Option<Args>> {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if matches!(
        args.first().and_then(|s| s.to_str()),
        Some("-V" | "--version")
    ) {
        println!("symslice-mcp {}", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    let log_format =
        take_option(&mut args, "--log-format")?.or_else(|| std::env::var_os("SYMSLICE_LOG_FORMAT"));
    let log_format = match log_format.as_deref().map(|s| s.to_str()) {
        None | Some(Some("pretty")) => LogFormat::Pretty,
        Some(Some("json")) => LogFormat::Json,
        _ => anyhow::bail!("--log-format must be pretty or json"),
    };
    if matches!(
        args.first().and_then(|s| s.to_str()),
        Some("help" | "-h" | "--help")
    ) || matches!(args.get(1).and_then(|s| s.to_str()), Some("-h" | "--help"))
    {
        println!("{HELP}");
        return Ok(None);
    }
    let subcommand = if args.is_empty() {
        OsString::from("serve")
    } else {
        args.remove(0)
    };
    let command = match subcommand.to_str() {
        Some("serve") => Command::Serve {
            output_schema: take_flag(&mut args, "--output-schema"),
            profile: {
                let code = take_flag(&mut args, "--code");
                let profile = take_option(&mut args, "--profile")?;
                match (profile.as_deref().map(|value| value.to_str()), code) {
                    (None | Some(Some("code")), true) | (Some(Some("code")), false) => {
                        ToolProfile::Code
                    }
                    (None | Some(Some("tools")), false) => ToolProfile::Direct,
                    (Some(Some("both")), false) => ToolProfile::Both,
                    _ => anyhow::bail!(
                        "--profile must be tools, code or both; --code aliases --profile code"
                    ),
                }
            },
            workspace: take_option(&mut args, "--workspace")?.map(PathBuf::from),
        },
        Some("check") => Command::Check {
            workspace: take_option(&mut args, "--workspace")?.map(PathBuf::from),
            savings: take_flag(&mut args, "--savings"),
            premium_gate: take_flag(&mut args, "--premium-gate"),
        },
        Some("self-check") => Command::SelfCheck {
            workspace: take_option(&mut args, "--workspace")?.map(PathBuf::from),
        },
        Some("ingest") => {
            let domains = option_string(&mut args, "--domains")?.unwrap_or_else(|| "auto".into());
            let full = take_flag(&mut args, "--full");
            anyhow::ensure!(args.len() == 1, "ingest requires PATH");
            Command::Ingest {
                path: args.remove(0).into(),
                domains,
                full,
            }
        }
        Some("search") => {
            let limit = option_string(&mut args, "--limit")?
                .map(|s| s.parse::<usize>())
                .transpose()?
                .unwrap_or(10);
            let domain = option_string(&mut args, "--domain")?;
            anyhow::ensure!(args.len() == 2, "search requires SOURCE_ID and QUERY");
            let source_id = arg_string(args.remove(0))?;
            let query = arg_string(args.remove(0))?;
            Command::Search {
                source_id,
                query,
                limit,
                domain,
            }
        }
        Some("init") => Command::Init {
            workspace: take_flag(&mut args, "--workspace"),
            claude_code: take_flag(&mut args, "--claude-code"),
            force: take_flag(&mut args, "--force"),
        },
        Some("hook-pretooluse") => Command::HookPreToolUse,
        Some("hook-posttooluse") => Command::HookPostToolUse,
        Some("hook-precompact") => Command::HookPreCompact,
        _ => anyhow::bail!("unknown command {:?}", subcommand),
    };
    anyhow::ensure!(args.is_empty(), "unexpected arguments: {:?}", args);
    Ok(Some(Args {
        log_format,
        command: Some(command),
    }))
}

fn take_flag(args: &mut Vec<OsString>, name: &str) -> bool {
    if let Some(i) = args
        .iter()
        .take_while(|arg| *arg != "--")
        .position(|arg| arg == name)
    {
        args.remove(i);
        true
    } else {
        false
    }
}

fn take_option(args: &mut Vec<OsString>, name: &str) -> anyhow::Result<Option<OsString>> {
    let equals = format!("{name}=");
    let Some(i) = args
        .iter()
        .take_while(|arg| *arg != "--")
        .position(|arg| arg == name || arg.as_encoded_bytes().starts_with(equals.as_bytes()))
    else {
        return Ok(None);
    };
    let arg = args.remove(i);
    if arg == name {
        anyhow::ensure!(
            args.get(i)
                .is_some_and(|s| !s.as_encoded_bytes().starts_with(b"-")),
            "{name} requires a value"
        );
        return Ok(Some(args.remove(i)));
    }
    let arg = arg_string(arg)?;
    Ok(Some(arg[equals.len()..].into()))
}

fn option_string(args: &mut Vec<OsString>, name: &str) -> anyhow::Result<Option<String>> {
    take_option(args, name)?.map(arg_string).transpose()
}

fn arg_string(arg: OsString) -> anyhow::Result<String> {
    arg.into_string()
        .map_err(|arg| anyhow::anyhow!("expected a UTF-8 argument, got {arg:?}"))
}

fn main() {
    let invoked = std::env::args_os().next();
    match invoked
        .as_deref()
        .and_then(|arg| Path::new(arg).file_stem())
        .and_then(|n| n.to_str())
    {
        Some("symslice") => std::process::exit(query::run()),
        Some(tool @ ("rg" | "grep")) => std::process::exit(shim::run(tool)),
        _ => {}
    }
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => return,
        Err(err) => {
            eprintln!("symslice-mcp: {err:#}\nUse --help for usage.");
            std::process::exit(2);
        }
    };
    init_tracing(args.log_format);
    let exit_code = match args.command.unwrap_or(Command::Serve {
        workspace: None,
        profile: ToolProfile::Direct,
        output_schema: false,
    }) {
        Command::Serve {
            workspace,
            profile,
            output_schema,
        } => match run(workspace.as_deref(), profile, output_schema) {
            Ok(()) => 0,
            Err(error) => {
                tracing::error!(error = %error, "symslice-mcp startup or runtime failed");
                eprintln!("symslice-mcp: {error:#}");
                1
            }
        },
        Command::Check {
            workspace,
            savings,
            premium_gate,
        } => {
            let result = if premium_gate {
                check::run_premium_gate(workspace)
            } else {
                check::run(workspace, savings)
            };
            match result {
                Ok(true) => 0,
                Ok(false) => 1,
                Err(error) => {
                    eprintln!("symslice-mcp check: {error:#}");
                    1
                }
            }
        }
        Command::SelfCheck { workspace } => match check::run_premium_gate(workspace) {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(error) => {
                eprintln!("symslice-mcp self-check: {error:#}");
                1
            }
        },
        Command::Ingest {
            path,
            domains,
            full,
        } => match run_ingest(&path, &domains, full) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("symslice-mcp ingest: {error:#}");
                1
            }
        },
        Command::Search {
            source_id,
            query,
            limit,
            domain,
        } => match run_search(&source_id, &query, limit, domain.as_deref()) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("symslice-mcp search: {error:#}");
                1
            }
        },
        Command::HookPreToolUse => hooks::run_pretooluse(),
        Command::HookPostToolUse => hooks::run_posttooluse(),
        Command::HookPreCompact => hooks::run_precompact(),
        Command::Init {
            workspace,
            claude_code,
            force,
        } => match init::run(workspace, claude_code, force) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("symslice-mcp init: {error:#}");
                1
            }
        },
    };
    std::process::exit(exit_code);
}

fn init_tracing(log_format: LogFormat) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,symslice_cli=info"));
    let timings = if std::env::var_os("SYMSLICE_TIMINGS").is_some() {
        fmt::format::FmtSpan::CLOSE
    } else {
        fmt::format::FmtSpan::NONE
    };
    let stderr = std::io::stderr;
    match log_format {
        LogFormat::Pretty => {
            tracing_subscriber::registry()
                .with(filter)
                .with(fmt::layer().with_writer(stderr).with_span_events(timings))
                .init();
        }
        LogFormat::Json => {
            tracing_subscriber::registry()
                .with(filter)
                .with(
                    fmt::layer()
                        .json()
                        .with_writer(stderr)
                        .with_span_events(timings),
                )
                .init();
        }
    }
}

fn run(workspace: Option<&Path>, profile: ToolProfile, output_schema: bool) -> anyhow::Result<()> {
    let start = std::env::current_dir()?.canonicalize()?;
    let workspace = workspace
        .map(|dir| {
            let resolved = dir.canonicalize().map_err(|err| {
                anyhow::anyhow!("cannot use --workspace {}: {err}", dir.display())
            })?;
            anyhow::ensure!(
                resolved.is_dir(),
                "--workspace {} is not a directory",
                dir.display()
            );
            Ok::<PathBuf, anyhow::Error>(resolved)
        })
        .transpose()?;
    tracing::info!(
        version = symslice_engine::config::BUILD_VERSION,
        "symslice-mcp starting"
    );
    let service = Arc::new(CodeService::new_for_stdio(AppConfig::load())?);
    stdio_io::run(service, workspace, start, profile, output_schema)
}

fn build_service() -> anyhow::Result<CodeService> {
    CodeService::new(AppConfig::load())
}

fn print_envelope(value: &serde_json::Value) -> anyhow::Result<()> {
    let s = serde_json::to_string_pretty(value)?;
    println!("{s}");
    Ok(())
}

fn run_ingest(path: &std::path::Path, domains: &str, full: bool) -> anyhow::Result<()> {
    let svc = build_service()?;
    let args = serde_json::json!({
        "path": path.to_string_lossy(),
        "domains": domains,
        "incremental": !full,
    });
    let response = svc.dispatch("ingest_sources", args)?;
    print_envelope(&response)?;
    if response.get("ok").and_then(|b| b.as_bool()) != Some(true) {
        anyhow::bail!("ingest_sources returned ok=false");
    }
    Ok(())
}

fn run_search(
    source_id: &str,
    query: &str,
    limit: usize,
    domain: Option<&str>,
) -> anyhow::Result<()> {
    let svc = build_service()?;
    let mut args = serde_json::json!({
        "source_id": source_id,
        "query": query,
        "limit": limit,
    });
    if let Some(d) = domain {
        args["domain"] = serde_json::json!(d);
    }
    let response = svc.dispatch("search_catalog", args)?;
    print_envelope(&response)?;
    if response.get("ok").and_then(|b| b.as_bool()) != Some(true) {
        anyhow::bail!("search_catalog returned ok=false");
    }
    Ok(())
}
