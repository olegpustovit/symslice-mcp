//! Transparent `rg`/`grep` shim. Installed as a symlink named `rg` or `grep` ahead of the real
//! tools on PATH, it runs the real tool. When the output goes straight to the calling agent (a pipe
//! the agent reads, a harness capture file, or with `SYMSLICE_SHIM_HEADERS=1` any file or terminal;
//! never another program or a `$(...)`), it groups matching lines by enclosing symbol.
//! Claude's native Grep receives annotations in its JSON match text when opted in.
//! SYMSLICE_SHIM_PRESERVE=1 keeps duplicates and limits shell annotations to short replies.
//! SYMSLICE_SHIM_COMPACT=1 summarizes broad shell replies with exact match locations and a rerun.
//! Any other case, `SYMSLICE_SHIM=off`, stdin input, a path outside the workspace or a flag it does
//! not know replaces itself with the real tool.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use symslice_engine::explore::headers::{SymbolHeaders, workspace_root};

#[path = "shim/compact.rs"]
mod compact;

#[cfg(target_os = "macos")]
#[path = "shim/macos.rs"]
mod macos;

/// Total time spent finding symbols before the rest of the output passes through bare.
const HEADER_BUDGET: Duration = Duration::from_millis(300);
const SHORT_REPLY_BYTES: u64 = 8 * 1024;

const SHELLS: &[&str] = &[
    "sh", "bash", "dash", "zsh", "ksh", "fish", "busybox", "mksh",
];

struct Tool {
    /// Short flags that take a value.
    short_values: &'static str,
    /// Short flags whose output is not `path:line:text` lines.
    short_plain: &'static str,
    long_values: &'static [&'static str],
    long_flags: &'static [&'static str],
    long_plain: &'static [&'static str],
}

const GREP: Tool = Tool {
    short_values: "efmABCdDX",
    short_plain: "lLcqoZzV",
    long_values: &[
        "regexp",
        "file",
        "max-count",
        "after-context",
        "before-context",
        "context",
        "include",
        "exclude",
        "exclude-from",
        "exclude-dir",
        "directories",
        "devices",
        "binary-files",
        "label",
        "group-separator",
    ],
    long_flags: &[
        "line-number",
        "ignore-case",
        "no-ignore-case",
        "word-regexp",
        "line-regexp",
        "fixed-strings",
        "extended-regexp",
        "basic-regexp",
        "perl-regexp",
        "invert-match",
        "with-filename",
        "no-filename",
        "recursive",
        "dereference-recursive",
        "no-messages",
        "text",
        "initial-tab",
        "byte-offset",
        "line-buffered",
        "no-group-separator",
        "color",
        "colour",
    ],
    long_plain: &[
        "null",
        "null-data",
        "files-with-matches",
        "files-without-match",
        "count",
        "quiet",
        "silent",
        "only-matching",
        "help",
        "version",
    ],
};

const RG: Tool = Tool {
    short_values: "efgtTmABCjMdEr",
    short_plain: "lcqo0hVp",
    long_values: &[
        "regexp",
        "file",
        "glob",
        "iglob",
        "type",
        "type-not",
        "type-add",
        "type-clear",
        "max-count",
        "after-context",
        "before-context",
        "context",
        "threads",
        "max-columns",
        "max-depth",
        "encoding",
        "replace",
        "max-filesize",
        "sort",
        "sortr",
        "colors",
        "context-separator",
        "field-match-separator",
        "field-context-separator",
        "path-separator",
        "pre",
        "pre-glob",
        "ignore-file",
        "engine",
        "dfa-size-limit",
        "regex-size-limit",
    ],
    long_flags: &[
        "line-number",
        "no-line-number",
        "ignore-case",
        "case-sensitive",
        "smart-case",
        "word-regexp",
        "line-regexp",
        "fixed-strings",
        "invert-match",
        "with-filename",
        "no-filename",
        "hidden",
        "no-hidden",
        "no-ignore",
        "no-ignore-vcs",
        "no-ignore-parent",
        "no-ignore-dot",
        "no-ignore-global",
        "no-ignore-exclude",
        "no-ignore-files",
        "no-ignore-messages",
        "follow",
        "no-follow",
        "search-zip",
        "text",
        "binary",
        "no-heading",
        "trim",
        "no-messages",
        "multiline",
        "multiline-dotall",
        "pcre2",
        "no-pcre2",
        "unrestricted",
        "crlf",
        "no-config",
        "sort-files",
        "column",
        "no-column",
        "vimgrep",
        "line-buffered",
        "block-buffered",
        "byte-offset",
        "one-file-system",
        "mmap",
        "no-mmap",
        "no-unicode",
        "max-columns-preview",
        "color",
        "colour",
        "stats",
    ],
    long_plain: &[
        "files-with-matches",
        "files-without-match",
        "count",
        "count-matches",
        "quiet",
        "only-matching",
        "json",
        "files",
        "type-list",
        "null",
        "null-data",
        "heading",
        "pretty",
        "help",
        "version",
        "passthru",
    ],
};

pub(super) fn run(tool: &str) -> i32 {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(real) = find_real(tool) else {
        eprintln!("{tool}: the symslice shim found no other {tool} on PATH");
        return 127;
    };
    // An rg config file can add flags (--json, --count, ...) that this shim never sees.
    let off = std::env::var_os("SYMSLICE_SHIM").is_some_and(|v| v == "off")
        || (tool == "rg" && std::env::var_os("RIPGREP_CONFIG_PATH").is_some());
    match (!off).then(|| plan(tool, &args)).flatten() {
        Some(plan) => annotate(&real, tool, &args, plan),
        None => {
            let err = Command::new(&real).arg0(tool).args(&args).exec();
            eprintln!("{tool}: could not run {}: {err}", real.display());
            126
        }
    }
}

/// The next `tool` on PATH that is not this binary.
fn find_real(tool: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let me = std::env::current_exe().ok()?.canonicalize().ok()?;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(tool))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                && candidate.canonicalize().is_ok_and(|path| path != me)
        })
}

struct Plan {
    single_file: Option<PathBuf>,
    claude_json: bool,
}

fn plan(tool: &str, args: &[OsString]) -> Option<Plan> {
    let table = if tool == "rg" { &RG } else { &GREP };
    let claude_json = tool == "rg"
        && std::env::var_os("SYMSLICE_SHIM_CLAUDE_GREP").is_some_and(|v| v == "1")
        && args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--json")
        && parent_is_claude();
    let (operands, recursive) = operands(table, args, claude_json)?;
    let cwd = std::env::current_dir().ok()?;
    let root = workspace_root(&cwd)?;
    if operands.is_empty() {
        let stdin_input = if tool == "rg" {
            stdin_is_readable()
        } else {
            !recursive
        };
        if stdin_input {
            return None;
        }
    }
    for operand in &operands {
        if operand == "-" || !Path::new(operand).canonicalize().ok()?.starts_with(&root) {
            return None;
        }
    }
    if !claude_json && !stdout_for_headers() {
        return None;
    }
    let single = match operands.as_slice() {
        [only] if Path::new(only).is_file() => Some(PathBuf::from(only)),
        _ => None,
    };
    Some(Plan {
        single_file: single,
        claude_json,
    })
}

/// File operands and whether the search recurses, or `None` for flags that change the line format
/// or that this table does not know.
fn operands(table: &Tool, args: &[OsString], claude_json: bool) -> Option<(Vec<OsString>, bool)> {
    let mut positionals = Vec::new();
    let mut pattern_given = false;
    let mut recursive = false;
    let mut args = args.iter();
    let mut literal = false;
    while let Some(arg) = args.next() {
        let text = arg.to_str()?;
        if literal || text == "-" || !text.starts_with('-') {
            positionals.push(arg.clone());
            continue;
        }
        if text == "--" {
            literal = true;
            continue;
        }
        if let Some(long) = text.strip_prefix("--") {
            let (name, inline) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            if name == "json" && claude_json && inline.is_none() {
                continue;
            }
            if table.long_plain.contains(&name) {
                return None;
            }
            if matches!(name, "color" | "colour") && inline.is_some_and(|v| v != "never") {
                return None;
            }
            if table.long_values.contains(&name) {
                if inline.is_none() {
                    args.next()?;
                }
                pattern_given |= matches!(name, "regexp" | "file");
            } else if !table.long_flags.contains(&name) {
                return None;
            }
            recursive |= matches!(name, "recursive" | "dereference-recursive");
            continue;
        }
        for (i, flag) in text[1..].char_indices() {
            if table.short_plain.contains(flag) {
                return None;
            }
            recursive |= matches!(flag, 'r' | 'R');
            if table.short_values.contains(flag) {
                if text.len() == i + 2 {
                    args.next()?;
                }
                pattern_given |= matches!(flag, 'e' | 'f');
                break;
            }
        }
    }
    if !pattern_given {
        if positionals.is_empty() {
            return None;
        }
        positionals.remove(0);
    }
    Some((positionals, recursive))
}

/// rg reads stdin when no path is given and stdin is a file, pipe or socket.
fn stdin_is_readable() -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata("/dev/stdin")
        .map(|m| m.file_type().is_fifo() || m.file_type().is_file() || m.file_type().is_socket())
        .unwrap_or(false)
}

fn stdout_for_headers() -> bool {
    use std::io::IsTerminal;
    #[cfg(target_os = "macos")]
    let (pipe, file) = (macos::stdout_pipe(), macos::stdout_file());
    #[cfg(not(target_os = "macos"))]
    let (pipe, file) = {
        let target = std::fs::read_link("/proc/self/fd/1").ok();
        let pipe = target
            .as_deref()
            .and_then(Path::to_str)
            .filter(|t| t.starts_with("pipe:["))
            .map(output_goes_to_agent);
        let file =
            target.filter(|_| std::fs::metadata("/proc/self/fd/1").is_ok_and(|m| m.is_file()));
        (pipe, file)
    };
    if let Some(allowed) = pipe {
        return allowed;
    }
    let forced = std::env::var_os("SYMSLICE_SHIM_HEADERS").is_some_and(|v| v == "1");
    (forced && io::stdout().is_terminal())
        || file.is_some_and(|path| path.is_file() && (forced || is_capture_file(&path)))
}

fn parent_is_claude() -> bool {
    #[cfg(target_os = "macos")]
    let exe = macos::parent_executable();
    #[cfg(not(target_os = "macos"))]
    let exe = parent_of(std::process::id())
        .and_then(|pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok());
    let Some(exe) = exe else { return false };
    exe.file_name() == Some(OsStr::new("claude"))
        || std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| {
                dir.join("claude")
                    .canonicalize()
                    .is_ok_and(|bin| bin == exe)
            })
        })
}

/// Claude Code's Bash tool sends output to `.../claude-<uid>/.../tasks/<id>.output`.
fn is_capture_file(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("output"))
        && path.parent().and_then(Path::file_name) == Some(OsStr::new("tasks"))
        && path
            .components()
            .any(|c| c.as_os_str().as_bytes().starts_with(b"claude-"))
}

/// True when the pipe's reader is the non-shell parent of the topmost process writing to it: the
/// agent harness. A pipeline consumer, `$(...)` or shell redirection is someone else.
#[cfg(not(target_os = "macos"))]
fn output_goes_to_agent(pipe: &str) -> bool {
    let mut parent = parent_of(std::process::id());
    while let Some(p) = parent {
        let writes_same_pipe = std::fs::read_link(format!("/proc/{p}/fd/1"))
            .is_ok_and(|t| t.as_os_str() == OsStr::new(pipe));
        if !writes_same_pipe {
            break;
        }
        parent = parent_of(p);
    }
    let Some(reader) = parent else {
        return false;
    };
    let comm = std::fs::read_to_string(format!("/proc/{reader}/comm")).unwrap_or_default();
    if SHELLS.contains(&comm.trim()) {
        return false;
    }
    holds_read_end(reader, pipe)
}

#[cfg(not(target_os = "macos"))]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split(' ').nth(1)?.parse().ok().filter(|p| *p > 0)
}

#[cfg(not(target_os = "macos"))]
fn holds_read_end(pid: u32, pipe: &str) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    fds.flatten().any(|fd| {
        std::fs::read_link(fd.path()).is_ok_and(|t| t.as_os_str() == OsStr::new(pipe))
            && std::fs::read_to_string(format!(
                "/proc/{pid}/fdinfo/{}",
                fd.file_name().to_string_lossy()
            ))
            .ok()
            .and_then(|info| {
                let flags = info
                    .lines()
                    .find_map(|l| l.strip_prefix("flags:"))?
                    .trim()
                    .to_owned();
                u32::from_str_radix(&flags, 8).ok()
            })
            .is_some_and(|flags| flags & 3 == 0)
    })
}

/// Runs the real tool and copies its output, inserting symbol lines before matches.
fn annotate(real: &Path, tool: &str, args: &[OsString], plan: Plan) -> i32 {
    let mut child = match Command::new(real)
        .arg0(tool)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("{tool}: could not run {}: {err}", real.display());
            return 126;
        }
    };
    let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let preserve = std::env::var_os("SYMSLICE_SHIM_PRESERVE").is_some_and(|value| value == "1");
    let mut annotator = Annotator {
        headers: None,
        is_file: HashMap::new(),
        single_file: plan.single_file,
        spent: Duration::ZERO,
        file: Vec::new(),
        current: None,
        matches: (!preserve).then(HashSet::new),
    };
    let copied = if plan.claude_json {
        annotator.copy_claude_json(reader, &mut out)
    } else if std::env::var_os("SYMSLICE_SHIM_COMPACT").is_some_and(|value| value == "1") {
        compact::copy(&mut annotator, reader, &mut out, tool, args)
    } else if preserve {
        let mut prefix = Vec::new();
        (&mut reader)
            .take(SHORT_REPLY_BYTES + 1)
            .read_to_end(&mut prefix)
            .and_then(|_| {
                if prefix.len() as u64 > SHORT_REPLY_BYTES {
                    out.write_all(&prefix)?;
                    io::copy(&mut reader, &mut out).map(|_| ())
                } else {
                    annotator.copy(prefix.as_slice(), &mut out)
                }
            })
    } else {
        annotator.copy(reader, &mut out)
    }
    .and_then(|()| out.flush());
    if let Err(err) = copied {
        let _ = child.kill();
        let _ = child.wait();
        return if err.kind() == io::ErrorKind::BrokenPipe {
            141
        } else {
            2
        };
    }
    match child.wait() {
        Ok(status) => status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        Err(_) => 2,
    }
}

struct Annotator {
    headers: Option<SymbolHeaders>,
    is_file: HashMap<Vec<u8>, bool>,
    single_file: Option<PathBuf>,
    spent: Duration,
    /// Path of the file the last match came from.
    file: Vec<u8>,
    /// Innermost symbol of the last match; `Some(None)` at top level.
    current: Option<Option<(u32, u32)>>,
    matches: Option<HashSet<Vec<u8>>>,
}

impl Annotator {
    fn copy(&mut self, mut reader: impl BufRead, out: &mut dyn Write) -> io::Result<()> {
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let Some((path, number)) = self.parse(&line, b':') else {
                out.write_all(&line)?;
                continue;
            };
            self.select_file(&path);
            if self
                .matches
                .as_mut()
                .is_some_and(|seen| seen.len() < 4096 && !seen.insert(line.clone()))
            {
                continue;
            }
            if let Some(header) = self.header(&path, number) {
                writeln!(out, "## {header}")?;
            }
            out.write_all(&line)?;
        }
        Ok(())
    }

    fn select_file(&mut self, path: &[u8]) {
        if self.file != path {
            self.file = path.to_vec();
            self.current = None;
            if let Some(matches) = &mut self.matches {
                matches.clear();
            }
        }
    }

    fn copy_claude_json(
        &mut self,
        mut reader: impl BufRead,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            if let Some(event) = self.claude_match(&line) {
                serde_json::to_writer(&mut *out, &event)?;
                out.write_all(b"\n")?;
            } else {
                out.write_all(&line)?;
            }
            line.clear();
        }
        Ok(())
    }

    fn claude_match(&mut self, line: &[u8]) -> Option<serde_json::Value> {
        let mut event: serde_json::Value = serde_json::from_slice(line).ok()?;
        if event["type"] != "match" {
            return None;
        }
        let data = &mut event["data"];
        let path = data["path"]["text"].as_str()?.as_bytes();
        let number = u32::try_from(data["line_number"].as_u64()?).ok()?;
        let text = data["lines"]["text"].as_str()?;
        self.select_file(path);
        let header = self.header(path, number)?;
        let prefix = format!("## {header} | ");
        data["lines"]["text"] = format!("{prefix}{text}").into();
        if let Some(matches) = data["submatches"].as_array_mut() {
            for matched in matches {
                for key in ["start", "end"] {
                    if let Some(offset) = matched[key].as_u64() {
                        matched[key] = (offset + prefix.len() as u64).into();
                    }
                }
            }
        }
        Some(event)
    }

    /// Path and line prefixes in matches (colon) and context (hyphen).
    fn parse(&mut self, line: &[u8], separator: u8) -> Option<(Vec<u8>, u32)> {
        for (i, _) in line.iter().enumerate().filter(|(_, b)| **b == separator) {
            let digits = line[i + 1..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if i == 0 || digits == 0 || line.get(i + 1 + digits) != Some(&separator) {
                continue;
            }
            let path = &line[..i];
            let exists = *self
                .is_file
                .entry(path.to_vec())
                .or_insert_with(|| Path::new(OsStr::from_bytes(path)).is_file());
            if exists {
                return Some((path.to_vec(), number(&line[i + 1..i + 1 + digits])?));
            }
        }
        let single = self.single_file.as_ref()?;
        let digits = line.iter().take_while(|b| b.is_ascii_digit()).count();
        (digits > 0 && line.get(digits) == Some(&separator))
            .then(|| number(&line[..digits]))
            .flatten()
            .map(|n| (single.as_os_str().as_bytes().to_vec(), n))
    }

    fn header(&mut self, path: &[u8], number: u32) -> Option<String> {
        let found = self.symbol(path, number);
        let key = found.as_ref().map(|(_, start, end)| (*start, *end));
        if self.current == Some(key) {
            return None;
        }
        self.current = Some(key);
        let (name, start, end) = found?;
        (number != start).then(|| format!("{name} L{start}-{end}"))
    }

    fn symbol(&mut self, path: &[u8], number: u32) -> Option<(String, u32, u32)> {
        if self.spent >= HEADER_BUDGET {
            return None;
        }
        let started = Instant::now();
        let headers = self.headers.get_or_insert_with(|| {
            SymbolHeaders::open(&std::env::current_dir().unwrap_or_default())
        });
        let found = headers.enclosing(Path::new(OsStr::from_bytes(path)), number);
        self.spent += started.elapsed();
        found
    }
}

fn number(digits: &[u8]) -> Option<u32> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}
