//! `symslice show`: `sed -n` and `cat -n` for code, addressed by line range or symbol name.
//! Several targets per call; each block starts with a `## path  enclosing symbol` line.

use std::cell::OnceCell;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::{config::AppConfig, service::CodeService};
use serde_json::{Value, json};

use super::spans::{self, Span, Spans};

const HELP: &str = "Usage: symslice show TARGET...
Prints numbered lines (cat -n format) for each target:
  path:120-180  path:120,180   a line range (like sed -n '120,180p')
  path:120                     the symbol that encloses line 120
  path:Name  path::Class.method  a symbol in that file (unique trailing name is enough)
  Name  Class.method           a symbol anywhere in the workspace
  path                         the whole file
Paths are relative to the current directory or the workspace root.
Exit status: 0 if every target was shown, 1 if one was not found, 2 on error.";

/// Longest symbol or file printed before a continuation line.
const SYMBOL_CAP: u32 = 400;
const FILE_CAP: u32 = 2000;
/// Exact-name matches shown in full before listing them instead.
const MAX_BODIES: usize = 3;

enum Target {
    File(PathBuf, String),
    Range(PathBuf, String, u32, Option<u32>),
    Line(PathBuf, String, u32),
    Symbol(PathBuf, String, String),
    Name(String),
}

/// The engine starts only for targets the file spans cannot resolve.
struct Engine<'a> {
    existing: Option<&'a CodeService>,
    cwd: PathBuf,
    service: OnceCell<CodeService>,
}

impl Engine<'_> {
    fn get(&self) -> anyhow::Result<&CodeService> {
        if let Some(service) = self.existing {
            return Ok(service);
        }
        if self.service.get().is_none() {
            let service = CodeService::new_for_cli(AppConfig::load(), &self.cwd.canonicalize()?)?;
            let _ = self.service.set(service);
        }
        Ok(self.service.get().expect("just set"))
    }
}

/// A resolved block to print.
struct Block {
    path: PathBuf,
    display: String,
    start: u32,
    end: Option<u32>,
    cap: Option<u32>,
}

pub fn run(args: Vec<OsString>) -> i32 {
    let mut targets = Vec::new();
    let mut literal = false;
    for arg in args {
        let Ok(arg) = super::utf8(arg) else {
            eprintln!("symslice show: arguments must be UTF-8");
            return 2;
        };
        match arg.as_str() {
            "--" if !literal => literal = true,
            "--help" | "-h" if !literal => {
                println!("{HELP}");
                return 0;
            }
            _ if !literal && arg.starts_with('-') => {
                eprintln!("symslice show: unexpected option {arg:?}. Use symslice show --help.");
                return 2;
            }
            _ => targets.push(arg),
        }
    }
    if targets.is_empty() {
        eprintln!("symslice show: no target given. Use symslice show --help.");
        return 2;
    }
    match show(&targets) {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            0
        }
        Err(err) => {
            eprintln!("symslice show: {err:#}");
            2
        }
    }
}

fn show(targets: &[String]) -> anyhow::Result<bool> {
    let cwd = std::env::current_dir()?;
    let index = Spans::open(&cwd);
    let engine = Engine {
        existing: None,
        cwd: cwd.clone(),
        service: OnceCell::new(),
    };
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut all_found = true;
    for target in targets {
        let blocks = resolve(target, &cwd, &index, &engine);
        match blocks {
            Ok(blocks) => {
                for block in blocks {
                    print_block(&index, &block, &mut out)?;
                }
            }
            Err(message) => {
                all_found = false;
                out.flush()?;
                eprintln!("symslice show: {message}");
            }
        }
    }
    out.flush()?;
    Ok(all_found)
}

fn resolve(
    target: &str,
    cwd: &Path,
    index: &Spans,
    engine: &Engine<'_>,
) -> Result<Vec<Block>, String> {
    match classify(target, cwd, index.root(), engine.existing.is_some()) {
        Target::File(path, display) => Ok(vec![Block {
            path,
            display,
            start: 1,
            end: None,
            cap: Some(FILE_CAP),
        }]),
        Target::Range(path, display, start, end) => Ok(vec![Block {
            path,
            display,
            start,
            end,
            cap: None,
        }]),
        Target::Line(path, display, line) => Ok(vec![line_block(index, path, display, line)]),
        Target::Symbol(path, display, name) => in_file(index, &path, &display, &name, engine),
        Target::Name(name) => engine
            .get()
            .map_err(|err| format!("{err:#}"))
            .and_then(|service| anywhere(&name, service, index.root())),
    }
}

pub(crate) fn script_show(
    service: &CodeService,
    root: &Path,
    args: Value,
) -> anyhow::Result<Value> {
    let keys = ["targets", "path", "paths"];
    anyhow::ensure!(
        keys.iter().any(|key| !args[key].is_null()),
        "show expects a target or target array"
    );
    let targets = super::grep::code::operands(&args, &keys)?;
    let index = Spans::scoped(root);
    let engine = Engine {
        existing: Some(service),
        cwd: root.to_path_buf(),
        service: OnceCell::new(),
    };
    let mut items = Vec::new();
    let mut bytes = 0;
    for target in targets {
        anyhow::ensure!(!crate::rpc::request_stopped(), "Show cancelled");
        let blocks = resolve(&target, root, &index, &engine).map_err(anyhow::Error::msg)?;
        for block in blocks {
            anyhow::ensure!(
                super::within(root, &block.path),
                "Target is outside the workspace: {target}"
            );
            let content = super::scoped_read(root, &block.path)?;
            let text = String::from_utf8_lossy(&content);
            let lines: Vec<&str> = text.lines().collect();
            let (end, shown_end) = block.ends(lines.len() as u32);
            let body = lines
                .get((block.start - 1) as usize..shown_end as usize)
                .unwrap_or_default()
                .join("\n");
            let imports = block.imports(&text, &lines);
            bytes += body.len() + imports.len();
            anyhow::ensure!(
                bytes <= super::EXPLORATION_BYTES,
                "Show is too broad. Request smaller ranges."
            );
            let header = block.label(&index, &content, lines.len() as u32, end);
            let path = index.relative(&block.path).unwrap_or(block.display);
            let more = (shown_end < end).then(|| format!("{path}:{}-{end}", shown_end + 1));
            let mut item = json!({"path":path,"line":block.start,"lines":[block.start,shown_end],"body":body,"more":more,"header":header});
            if !imports.is_empty() {
                item["imports"] = json!(imports);
            }
            items.push(item);
        }
    }
    Ok(json!(items))
}

fn classify(target: &str, cwd: &Path, root: Option<&Path>, scoped: bool) -> Target {
    let locate = |path: &str| -> Option<PathBuf> {
        [Some(cwd), root]
            .into_iter()
            .flatten()
            .map(|base| base.join(path))
            .find(|p| (!scoped || super::within(cwd, p)) && p.is_file())
    };
    if let Some(path) = locate(target) {
        return Target::File(path, target.to_owned());
    }
    for (i, _) in target.match_indices(':') {
        let Some(path) = locate(&target[..i]) else {
            continue;
        };
        let display = target[..i].to_owned();
        let rest = target[i + 1..].trim_start_matches(':');
        let number = |s: &str| s.trim().parse::<u32>().ok().filter(|n| *n > 0);
        if let Some(line) = number(rest) {
            return Target::Line(path, display, line);
        }
        if let Some((a, b)) = rest.split_once(['-', ','])
            && let Some(start) = number(a)
        {
            if b.trim().is_empty() || b.trim() == "$" {
                return Target::Range(path, display, start, None);
            }
            if let Some(end) = number(b) {
                return Target::Range(path, display, start, Some(end.max(start)));
            }
        }
        return Target::Symbol(path, display, rest.to_owned());
    }
    Target::Name(target.to_owned())
}

/// `Foo::bar`, `Foo.bar()` and `Foo.bar#method` all mean `Foo.bar`.
fn normalize(name: &str) -> String {
    let name = name.split('#').next().unwrap_or(name).trim();
    name.trim_end_matches("()").replace("::", ".")
}

fn matches_name(qualified: &str, name: &str) -> bool {
    qualified == name || qualified.ends_with(&format!(".{name}"))
}

fn line_block(index: &Spans, path: PathBuf, display: String, line: u32) -> Block {
    let spans = index.file(&path, None);
    match spans::enclosing(&spans, line).last() {
        Some(span) => Block {
            path,
            display,
            start: span.start,
            end: Some(span.end),
            cap: Some(SYMBOL_CAP),
        },
        None => Block {
            path,
            display,
            start: line.saturating_sub(10).max(1),
            end: Some(line.saturating_add(10)),
            cap: None,
        },
    }
}

fn in_file(
    index: &Spans,
    path: &Path,
    display: &str,
    name: &str,
    engine: &Engine<'_>,
) -> Result<Vec<Block>, String> {
    let wanted = normalize(name);
    let spans = index.file(path, None);
    let block = |span: &Span| Block {
        path: path.to_path_buf(),
        display: display.to_owned(),
        start: span.start,
        end: Some(span.end),
        cap: Some(SYMBOL_CAP),
    };
    let exact: Vec<&Span> = spans.iter().filter(|s| s.qualified == wanted).collect();
    let found: Vec<&Span> = if exact.is_empty() {
        spans
            .iter()
            .filter(|s| matches_name(&s.qualified, &wanted))
            .collect()
    } else {
        exact
    };
    if !found.is_empty() && found.len() <= MAX_BODIES {
        return Ok(found.into_iter().map(block).collect());
    }
    if found.len() > MAX_BODIES {
        let list: Vec<String> = found
            .iter()
            .map(|s| format!("{display}:{}  {} {}", s.start, s.kind, s.qualified))
            .collect();
        return Err(format!(
            "{name} matches {} symbols in {display}; pick one:\n{}",
            found.len(),
            list.join("\n")
        ));
    }
    // The engine also resolves inherited and nested definitions.
    let rel = index.relative(path).unwrap_or_else(|| display.to_owned());
    let reference = format!("{rel}::{wanted}");
    let answer = engine
        .get()
        .and_then(|service| {
            service.dispatch_cli("read", json!({"refs": [reference], "full": true}))
        })
        .map_err(|err| format!("{err:#}"))?;
    let items = engine_blocks(&answer, index.root());
    if !items.is_empty() {
        return Ok(items);
    }
    let last = wanted.rsplit('.').next().unwrap_or(&wanted).to_lowercase();
    // Names sharing a word with the request: `nosuch_bar` suggests `Foo.bar`.
    let words: Vec<&str> = last.split(['_', '-']).filter(|w| w.len() >= 3).collect();
    let near: Vec<&str> = spans
        .iter()
        .map(|s| s.qualified.as_str())
        .filter(|q| {
            let tail = q.rsplit('.').next().unwrap_or(q).to_lowercase();
            tail.contains(&last) || words.iter().any(|w| tail.split('_').any(|t| t == *w))
        })
        .take(8)
        .collect();
    Err(if near.is_empty() {
        format!("no symbol {name} in {display}. symslice outline {rel} lists its symbols.")
    } else {
        format!(
            "no symbol {name} in {display}. Similar: {}",
            near.join(", ")
        )
    })
}

fn engine_blocks(answer: &Value, root: Option<&Path>) -> Vec<Block> {
    let Some(items) = answer["data"]["items"].as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| item["code"].is_null())
        .filter_map(|item| {
            let id = item["id"].as_str()?;
            let rel = id.split_once("::").map_or(id, |(path, _)| path);
            let start = u32::try_from(item["lines"][0].as_u64()?).ok()?;
            let end = u32::try_from(item["lines"][1].as_u64()?).ok()?;
            Some(Block {
                path: root.map_or_else(|| PathBuf::from(rel), |root| root.join(rel)),
                display: rel.to_owned(),
                start,
                end: Some(end),
                cap: Some(SYMBOL_CAP),
            })
        })
        .collect()
}

fn anywhere(name: &str, service: &CodeService, root: Option<&Path>) -> Result<Vec<Block>, String> {
    let wanted = normalize(name);
    let answer = service
        .dispatch_cli(
            "search",
            json!({"query": wanted, "mode": "keyword", "limit": 25}),
        )
        .map_err(|err| format!("{err:#}"))?;
    let data = &answer["data"];
    let files = data["files"].as_array().cloned().unwrap_or_default();
    let rows = data["rows"].as_array().cloned().unwrap_or_default();
    let located = |row: &Value| -> Option<(String, u32, String, String, String)> {
        let id = row[5].as_str()?;
        let (rel, tail) = id.split_once("::")?;
        let qualified = tail.rsplit_once('#').map_or(tail, |(q, _)| q);
        let qualified = qualified
            .rsplit_once('~')
            .filter(|(_, suffix)| suffix.parse::<u32>().is_ok())
            .map_or(qualified, |(name, _)| name);
        let path = files
            .get(usize::try_from(row[0].as_u64()?).ok()?)?
            .as_str()
            .unwrap_or(rel);
        Some((
            path.to_owned(),
            u32::try_from(row[1].as_u64()?).ok()?,
            row[2].as_str().unwrap_or("").to_owned(),
            qualified.to_owned(),
            id.to_owned(),
        ))
    };
    let all: Vec<_> = rows.iter().filter_map(located).collect();
    let mut seen = std::collections::HashSet::new();
    let found: Vec<_> = all
        .iter()
        .filter(|(path, line, _, q, _)| matches_name(q, &wanted) && seen.insert((path, line)))
        .collect();
    if found.is_empty() {
        let near: Vec<String> = all
            .iter()
            .take(5)
            .map(|(p, l, k, q, _)| format!("{p}:{l}  {k} {q}"))
            .collect();
        return Err(if near.is_empty() {
            format!("no symbol named {name}. Try symslice grep -n '{wanted}'.")
        } else {
            format!("no symbol named {name}. Closest:\n{}", near.join("\n"))
        });
    }
    if found.len() > MAX_BODIES {
        let list: Vec<String> = found
            .iter()
            .map(|(p, l, k, q, _)| format!("{p}:{l}  {k} {q}"))
            .collect();
        return Err(format!(
            "{name} names {} symbols; show one with symslice show path:Name:\n{}",
            found.len(),
            list.join("\n")
        ));
    }
    let refs: Vec<String> = found.iter().map(|(_, _, _, _, id)| id.clone()).collect();
    // The search above already refreshed the index.
    let answer = service
        .dispatch("read", json!({"refs": refs}))
        .map_err(|err| format!("{err:#}"))?;
    let mut blocks = engine_blocks(&answer, root);
    let mut seen = std::collections::HashSet::new();
    blocks.retain(|b| seen.insert((b.path.clone(), b.start, b.end)));
    if blocks.is_empty() {
        return Err(format!("could not read {name}"));
    }
    Ok(blocks)
}

impl Block {
    fn imports(&self, source: &str, lines: &[&str]) -> String {
        use std::fmt::Write as _;
        use symslice_language_support::{builtin_registry, extract_tree_sitter::parse_tree};
        if self.cap != Some(SYMBOL_CAP) {
            return String::new();
        }
        let grammar = builtin_registry()
            .for_path(&self.path)
            .and_then(|lang| lang.manifest().grammar);
        let Some(tree) = grammar.and_then(|grammar| parse_tree(grammar.language(), source).ok())
        else {
            return String::new();
        };
        let root = tree.root_node();
        let mut cursor = root.walk();
        let mut out = String::new();
        let mut remaining = 12;
        for node in root.named_children(&mut cursor) {
            if !matches!(
                node.kind(),
                "import_statement"
                    | "import_from_statement"
                    | "import_declaration"
                    | "import_header"
                    | "use_declaration"
                    | "using_directive"
                    | "preproc_include"
                    | "namespace_use_declaration"
            ) {
                continue;
            }
            let start = node.start_position().row;
            let end = node.end_position().row + usize::from(node.end_position().column != 0);
            let Some(imports) = lines.get(start..end) else {
                continue;
            };
            if imports.is_empty() {
                continue;
            }
            if out.is_empty() {
                out.push_str("## imports\n");
            }
            for (offset, line) in imports.iter().take(remaining).enumerate() {
                let clipped = &line[..line.floor_char_boundary(line.len().min(180))];
                let _ = writeln!(out, "{:>6}\t{clipped}", start + offset + 1);
            }
            if imports.len() > remaining {
                out.push_str("… more imports\n");
                break;
            }
            remaining -= imports.len();
        }
        out.trim_end().to_owned()
    }

    fn ends(&self, total: u32) -> (u32, u32) {
        let end = self.end.unwrap_or(total).min(total);
        let shown_end = self
            .cap
            .map_or(end, |cap| end.min(self.start.saturating_add(cap - 1)));
        (end, shown_end)
    }

    fn label(&self, index: &Spans, content: &[u8], total: u32, end: u32) -> String {
        let block = self;
        let spans = index.file(&block.path, Some(content));
        let chain = spans::enclosing(&spans, block.start);
        let symbol = chain
            .iter()
            .rposition(|s| s.start == block.start)
            .map(|i| &chain[..=i])
            .filter(|_| block.cap == Some(SYMBOL_CAP));
        match symbol.and_then(spans::describe) {
            Some(described) => format!("## {}  {described}", block.display),
            None if block.end.is_none() && block.start == 1 => {
                format!("## {}  ({total} lines)", block.display)
            }
            None => {
                match spans::describe(&chain).filter(|_| chain.last().is_some_and(|s| end <= s.end))
                {
                    Some(described) => {
                        format!("## {}:{}-{end}  in {described}", block.display, block.start)
                    }
                    None => format!("## {}:{}-{end}", block.display, block.start),
                }
            }
        }
    }
}

fn print_block(index: &Spans, block: &Block, out: &mut dyn Write) -> anyhow::Result<()> {
    let content = std::fs::read(&block.path)?;
    let text = String::from_utf8_lossy(&content);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len() as u32;
    let (end, shown_end) = block.ends(total);
    writeln!(out, "{}", block.label(index, &content, total, end))?;
    if block.start > total {
        writeln!(out, "## {} has {total} lines", block.display)?;
        return Ok(());
    }
    for (offset, line) in lines[(block.start - 1) as usize..shown_end as usize]
        .iter()
        .enumerate()
    {
        writeln!(out, "{:>6}\t{line}", block.start + offset as u32)?;
    }
    let imports = block.imports(&text, &lines);
    if !imports.is_empty() {
        writeln!(out, "{imports}")?;
    }
    if shown_end < end {
        writeln!(
            out,
            "## more: symslice show {}:{}-{end}",
            block.display,
            shown_end + 1
        )?;
    }
    Ok(())
}
