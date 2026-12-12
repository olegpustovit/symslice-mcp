//! `symslice grep`: ripgrep's flags and line format, plus a `## path > Foo.bar L120-180` line
//! before each group of matches. Exit codes follow rg: 0 match, 1 none, 2 error.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ignore::{WalkBuilder, WalkState, overrides::OverrideBuilder, types::TypesBuilder};
use regex::bytes::{Regex, RegexBuilder};

#[path = "code.rs"]
pub(crate) mod code;

use super::spans::{self, Spans};

const HELP: &str = "Usage: symslice grep [OPTIONS] PATTERN [PATH...]
ripgrep-compatible search that prints path:line:text and a '## path > Foo.bar L120-180' line
when matches enter a symbol whose def line is not shown. Respects .gitignore, .ignore and .rgignore like rg.
  -e PATTERN (repeatable)  -F fixed strings  -i ignore case  -S smart case  -s case sensitive
  -w word  -x whole line  -v invert  -o only matching  -m N max matches per file
  -n line numbers (default)  -N no line numbers  -H / -I (--no-filename) file names
  -l files with matches  --files-without-match  -c count  -q quiet
  -A N  -B N  -C N context lines
  -g GLOB / --glob (! negates)  --iglob GLOB  -t TYPE / --type  -T TYPE / --type-not
  --include GLOB / --exclude GLOB (grep)  --hidden  --no-ignore  -u/-uu  -L / --follow
  --all  show matches in non-code files
  --no-symbols  plain rg lines without enclosing-symbol context
grep habits work too: -r/-R/-E are accepted, and \\| alternation and \\< \\> word bounds are understood.
Exit status: 0 if a line matched, 1 if none did, 2 on error.";

#[derive(Default)]
struct Opts {
    patterns: Vec<String>,
    fixed: bool,
    case: Case,
    word: bool,
    line_regexp: bool,
    invert: bool,
    only_matching: bool,
    max_count: Option<u64>,
    line_numbers: bool,
    with_filename: Option<bool>,
    output: Output,
    before: usize,
    after: usize,
    globs: Vec<(String, bool)>,
    types: Vec<String>,
    types_not: Vec<String>,
    hidden: bool,
    no_ignore: bool,
    follow: bool,
    symbols: bool,
    all: bool,
    paths: Vec<String>,
    workspace: Option<std::path::PathBuf>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Case {
    #[default]
    Sensitive,
    Insensitive,
    Smart,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Output {
    #[default]
    Lines,
    Files,
    FilesWithout,
    Count,
    Quiet,
}

/// One printed line of a file: a match or a context line.
struct Hit {
    line: u32,
    matched: bool,
    text: Vec<u8>,
}

/// One file's rendered output, printed in path order by the main thread.
#[derive(Default)]
struct Block {
    out: Vec<u8>,
    matched: bool,
    count: u64,
    noise: Option<String>,
    previews: Vec<(u32, String)>,
}

pub fn run(args: Vec<OsString>) -> i32 {
    let opts = match parse(args) {
        Ok(Some(opts)) => opts,
        Ok(None) => {
            println!("{HELP}");
            return 0;
        }
        Err(err) => {
            eprintln!("symslice grep: {err:#}");
            return 2;
        }
    };
    match search(&opts) {
        Ok((matched, errors)) => {
            if errors && !(matched && opts.output == Output::Quiet) {
                2
            } else if matched {
                0
            } else {
                1
            }
        }
        Err(err) => {
            eprintln!("symslice grep: {err:#}");
            2
        }
    }
}

fn parse(args: Vec<OsString>) -> anyhow::Result<Option<Opts>> {
    let mut opts = Opts {
        line_numbers: true,
        symbols: true,
        ..Opts::default()
    };
    let mut positionals = Vec::new();
    let mut unrestricted = 0;
    let mut args = args.into_iter().map(super::utf8);
    let mut literal = false;
    while let Some(arg) = args.next() {
        let arg = arg?;
        if literal || arg == "-" || !arg.starts_with('-') {
            positionals.push(arg);
            continue;
        }
        if arg == "--" {
            literal = true;
            continue;
        }
        let mut value_of = |name: &str, inline: Option<String>| -> anyhow::Result<String> {
            match inline {
                Some(value) => Ok(value),
                None => args
                    .next()
                    .transpose()?
                    .ok_or_else(|| anyhow::anyhow!("{name} requires a value")),
            }
        };
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (long, None),
            };
            match name {
                "help" => return Ok(None),
                "regexp" => opts.patterns.push(value_of("--regexp", inline)?),
                "glob" | "include" => opts.globs.push((value_of(name, inline)?, false)),
                "iglob" => opts.globs.push((value_of(name, inline)?, true)),
                "exclude" => opts
                    .globs
                    .push((format!("!{}", value_of(name, inline)?), false)),
                "exclude-dir" => {
                    let dir = value_of(name, inline)?;
                    opts.globs
                        .push((format!("!{}/", dir.trim_end_matches('/')), false));
                }
                "type" => opts.types.push(value_of(name, inline)?),
                "type-not" => opts.types_not.push(value_of(name, inline)?),
                "context" => {
                    let n = count(&value_of(name, inline)?)?;
                    (opts.before, opts.after) = (n, n);
                }
                "after-context" => opts.after = count(&value_of(name, inline)?)?,
                "before-context" => opts.before = count(&value_of(name, inline)?)?,
                "max-count" => opts.max_count = Some(count(&value_of(name, inline)?)? as u64),
                "color" | "colour" | "sort" | "max-columns" => {
                    value_of(name, inline)?;
                }
                _ => long_flag(&mut opts, name, &mut unrestricted)?,
            }
            continue;
        }
        let chars: Vec<char> = arg[1..].chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let flag = chars[i];
            i += 1;
            if matches!(flag, 'e' | 'g' | 't' | 'T' | 'A' | 'B' | 'C' | 'm') {
                let rest: String = chars[i..].iter().collect();
                let value = value_of(&format!("-{flag}"), (!rest.is_empty()).then_some(rest))?;
                i = chars.len();
                match flag {
                    'e' => opts.patterns.push(value),
                    'g' => opts.globs.push((value, false)),
                    't' => opts.types.push(value),
                    'T' => opts.types_not.push(value),
                    'A' => opts.after = count(&value)?,
                    'B' => opts.before = count(&value)?,
                    'C' => {
                        let n = count(&value)?;
                        (opts.before, opts.after) = (n, n);
                    }
                    _ => opts.max_count = Some(count(&value)? as u64),
                }
                continue;
            }
            match flag {
                'i' => opts.case = Case::Insensitive,
                's' => opts.case = Case::Sensitive,
                'S' => opts.case = Case::Smart,
                'w' => opts.word = true,
                'x' => opts.line_regexp = true,
                'F' => opts.fixed = true,
                'v' => opts.invert = true,
                'o' => opts.only_matching = true,
                'n' => opts.line_numbers = true,
                'N' => opts.line_numbers = false,
                'H' => opts.with_filename = Some(true),
                'I' | 'h' => opts.with_filename = Some(false),
                'l' => opts.output = Output::Files,
                'c' => opts.output = Output::Count,
                'q' => opts.output = Output::Quiet,
                'u' => unrestricted += 1,
                'L' => opts.follow = true,
                'r' | 'R' | 'E' | 'P' => {}
                _ => anyhow::bail!(
                    "unsupported option -{flag} (symslice grep --help lists the supported ones)"
                ),
            }
        }
    }
    if unrestricted >= 1 {
        opts.no_ignore = true;
    }
    if unrestricted >= 2 {
        opts.hidden = true;
    }
    if opts.patterns.is_empty() {
        anyhow::ensure!(
            !positionals.is_empty(),
            "no pattern given. Use symslice grep --help for usage."
        );
        opts.patterns.push(positionals.remove(0));
    }
    opts.paths = positionals;
    Ok(Some(opts))
}

fn long_flag(opts: &mut Opts, name: &str, unrestricted: &mut u32) -> anyhow::Result<()> {
    match name {
        "ignore-case" => opts.case = Case::Insensitive,
        "case-sensitive" => opts.case = Case::Sensitive,
        "smart-case" => opts.case = Case::Smart,
        "word-regexp" => opts.word = true,
        "line-regexp" => opts.line_regexp = true,
        "fixed-strings" => opts.fixed = true,
        "invert-match" => opts.invert = true,
        "only-matching" => opts.only_matching = true,
        "line-number" => opts.line_numbers = true,
        "no-line-number" => opts.line_numbers = false,
        "with-filename" => opts.with_filename = Some(true),
        "no-filename" => opts.with_filename = Some(false),
        "files-with-matches" => opts.output = Output::Files,
        "files-without-match" => opts.output = Output::FilesWithout,
        "count" => opts.output = Output::Count,
        "quiet" => opts.output = Output::Quiet,
        "hidden" => opts.hidden = true,
        "no-ignore" => opts.no_ignore = true,
        "unrestricted" => *unrestricted += 1,
        "follow" => opts.follow = true,
        "no-symbols" => opts.symbols = false,
        "all" => opts.all = true,
        "recursive" | "extended-regexp" | "perl-regexp" | "heading" | "no-heading"
        | "no-messages" | "line-buffered" | "no-config" => {}
        _ => anyhow::bail!(
            "unsupported option --{name} (symslice grep --help lists the supported ones)"
        ),
    }
    Ok(())
}

fn count(value: &str) -> anyhow::Result<usize> {
    value
        .parse()
        .map_err(|_| anyhow::anyhow!("expected a non-negative number, got {value:?}"))
}

/// GNU grep spellings models type out of habit: `\|` alternation and `\<` `\>` word bounds.
fn grep_compat(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('|') => out.push('|'),
            Some('<') => out.push_str(r"\b{start}"),
            Some('>') => out.push_str(r"\b{end}"),
            Some(next) => {
                out.push('\\');
                out.push(next);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn build_regex(opts: &Opts, multi_line: bool) -> anyhow::Result<Regex> {
    let body = opts
        .patterns
        .iter()
        .map(|p| {
            let p = if opts.fixed {
                regex::escape(p)
            } else {
                grep_compat(p)
            };
            format!("(?:{p})")
        })
        .collect::<Vec<_>>()
        .join("|");
    let body = if opts.line_regexp {
        format!("^(?:{body})$")
    } else if opts.word {
        format!(r"\b(?:{body})\b")
    } else {
        body
    };
    let insensitive = match opts.case {
        Case::Insensitive => true,
        Case::Sensitive => false,
        Case::Smart => !opts
            .patterns
            .iter()
            .any(|p| p.chars().any(char::is_uppercase)),
    };
    RegexBuilder::new(&body)
        .case_insensitive(insensitive)
        .multi_line(multi_line)
        .build()
        .map_err(|err| {
            anyhow::anyhow!(
                "{}; try -F for a literal",
                err.to_string().lines().last().unwrap_or("invalid regex")
            )
        })
}

fn walker(opts: &Opts, roots: &[String]) -> anyhow::Result<WalkBuilder> {
    let mut builder = WalkBuilder::new(&roots[0]);
    for root in &roots[1..] {
        builder.add(root);
    }
    builder
        .hidden(!opts.hidden)
        .follow_links(opts.follow)
        .add_custom_ignore_filename(".rgignore");
    if opts.no_ignore {
        builder
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false);
    }
    if !opts.globs.is_empty() {
        let base = opts
            .workspace
            .clone()
            .map_or_else(std::env::current_dir, Ok)?;
        let mut overrides = OverrideBuilder::new(base);
        for (glob, insensitive) in &opts.globs {
            overrides.case_insensitive(*insensitive)?;
            overrides.add(glob)?;
        }
        builder.overrides(overrides.build()?);
    }
    if !opts.types.is_empty() || !opts.types_not.is_empty() {
        let mut types = TypesBuilder::new();
        types.add_defaults();
        for name in &opts.types {
            anyhow::ensure!(
                types.definitions().iter().any(|d| d.name() == name),
                "unrecognized file type: {name}"
            );
            types.select(name);
        }
        for name in &opts.types_not {
            anyhow::ensure!(
                types.definitions().iter().any(|d| d.name() == name),
                "unrecognized file type: {name}"
            );
            types.negate(name);
        }
        builder.types(types.build()?);
    }
    Ok(builder)
}

/// Returns (any line selected, any error reported).
fn search(opts: &Opts) -> anyhow::Result<(bool, bool)> {
    let line_regex = build_regex(opts, false)?;
    let prefilter = build_regex(opts, true)?;
    let stdin_input = opts.paths.is_empty() && stdin_is_readable() || opts.paths == ["-"];
    if stdin_input {
        let mut content = Vec::new();
        io::stdin().read_to_end(&mut content)?;
        let with_filename = opts.with_filename.unwrap_or(false);
        let block = render(opts, &line_regex, &content, "<stdin>", with_filename, None);
        let matched = block.as_ref().is_some_and(|b| b.matched);
        if let Some(block) = block {
            write_out(&mut io::stdout().lock(), &block.out)?;
        }
        if !matched && opts.output != Output::Quiet {
            eprintln!("{}", no_matches(opts, 1));
        }
        return Ok((matched, false));
    }
    let errors = Mutex::new(Vec::<String>::new());
    let roots = if opts.paths.is_empty() {
        vec![".".to_owned()]
    } else {
        opts.paths.clone()
    };
    for root in &roots {
        if let Err(err) = std::fs::metadata(root) {
            errors.lock().unwrap().push(format!("{root}: {err}"));
        }
    }
    let roots: Vec<String> = roots
        .into_iter()
        .filter(|r| Path::new(r).exists())
        .collect();
    let single_file = opts.paths.len() == 1 && Path::new(&opts.paths[0]).is_file();
    let with_filename = opts.with_filename.unwrap_or(!single_file);
    let headers = opts.symbols && !opts.only_matching && opts.output == Output::Lines;
    let index = headers.then(|| Spans::open(&std::env::current_dir().unwrap_or_default()));
    let strip_dot = opts.paths.is_empty();
    let found = Mutex::new(Vec::<(Vec<u8>, Block)>::new());
    let stop = AtomicBool::new(false);
    let searched = AtomicUsize::new(0);
    if !roots.is_empty() {
        walker(opts, &roots)?.build_parallel().run(|| {
            let spans = index.as_ref().map(Spans::worker);
            let (found, errors, stop) = (&found, &errors, &stop);
            let (line_regex, prefilter) = (&line_regex, &prefilter);
            let searched = &searched;
            Box::new(move |entry| {
                if stop.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let entry = match entry {
                    Ok(entry) if entry.file_type().is_some_and(|t| t.is_file()) => entry,
                    Ok(_) => return WalkState::Continue,
                    Err(err) => {
                        errors.lock().unwrap().push(err.to_string());
                        return WalkState::Continue;
                    }
                };
                searched.fetch_add(1, Ordering::Relaxed);
                let path = entry.path();
                let display = path.to_string_lossy();
                let display = match display.strip_prefix("./") {
                    Some(rest) if strip_dot => rest,
                    _ => &display,
                };
                let regexes = (line_regex, prefilter);
                let block = file_block(
                    opts,
                    path,
                    entry.depth() == 0,
                    display,
                    with_filename,
                    regexes,
                    spans.as_ref(),
                    errors,
                );
                if let Some(block) = block {
                    if opts.output == Output::Quiet && block.matched {
                        stop.store(true, Ordering::Relaxed);
                    }
                    // Byte order with the separator lowest equals rg's component order.
                    let mut key = path.as_os_str().as_encoded_bytes().to_vec();
                    key.iter_mut().filter(|b| **b == b'/').for_each(|b| *b = 0);
                    found.lock().unwrap().push((key, block));
                }
                WalkState::Continue
            })
        });
    }
    let mut blocks = found.into_inner().unwrap();
    blocks.sort_unstable_by(|a, b| (a.1.noise.is_some(), &a.0).cmp(&(b.1.noise.is_some(), &b.0)));
    let matched = blocks.iter().any(|(_, b)| b.matched);
    let code_hits: u64 = blocks
        .iter()
        .filter(|(_, b)| b.noise.is_none())
        .map(|(_, b)| b.count)
        .sum();
    let context = (opts.before > 0 || opts.after > 0) && opts.output == Output::Lines;
    let mut bytes = Vec::new();
    if opts.output != Output::Quiet {
        for (_, block) in blocks.iter().filter(|(_, b)| !b.out.is_empty()) {
            if context && !bytes.is_empty() {
                bytes.extend_from_slice(b"--\n");
            }
            bytes.extend_from_slice(&block.out);
            if code_hits <= PREVIEW_HITS {
                for (_, preview) in &block.previews {
                    bytes.extend_from_slice(preview.as_bytes());
                }
            }
        }
    }
    let mut noise = Noise::default();
    for (_, block) in &blocks {
        if block.out.is_empty()
            && let Some(kind) = &block.noise
        {
            noise.add(kind.clone(), block.count);
        }
    }
    if let Some(message) = noise.message("--all") {
        writeln!(bytes, "{message}")?;
    }
    write_out(&mut io::stdout().lock(), &bytes)?;
    let errors = errors.into_inner().unwrap();
    for err in &errors {
        eprintln!("symslice grep: {err}");
    }
    if !matched && errors.is_empty() && opts.output != Output::Quiet {
        eprintln!("{}", no_matches(opts, searched.load(Ordering::Relaxed)));
    }
    Ok((matched, !errors.is_empty()))
}

#[allow(clippy::too_many_arguments)]
fn file_block(
    opts: &Opts,
    path: &Path,
    explicit: bool,
    display: &str,
    with_filename: bool,
    (line_regex, prefilter): (&Regex, &Regex),
    spans: Option<&Spans>,
    errors: &Mutex<Vec<String>>,
) -> Option<Block> {
    let content = match std::fs::read(path) {
        Ok(content) => content,
        Err(err) => {
            errors
                .lock()
                .unwrap()
                .push(format!("{}: {err}", path.display()));
            return None;
        }
    };
    let binary = content.contains(&0);
    if binary && !explicit && !(is_catalog(path) && spans.is_some()) {
        return None;
    }
    if !opts.invert && !prefilter.is_match(&content) {
        return (opts.output == Output::FilesWithout).then(|| Block {
            out: format!("{display}\n").into_bytes(),
            matched: true,
            ..Block::default()
        });
    }
    let kind = spans.and_then(|_| non_code(path, &content));
    if !explicit && !opts.all && kind.is_some() {
        return scan(opts, line_regex, &content).map(|(_, count)| Block {
            count,
            noise: kind,
            matched: true,
            ..Block::default()
        });
    }
    if binary {
        return scan(opts, line_regex, &content).map(|(_, count)| Block {
            out: format!("{display}: binary file matches\n").into_bytes(),
            count,
            noise: kind,
            matched: true,
            ..Block::default()
        });
    }
    let symbols = spans
        .filter(|_| kind.is_none())
        .map(|index| index.file(path, Some(&content)));
    let mut block = render(
        opts,
        line_regex,
        &content,
        display,
        with_filename,
        symbols.as_deref(),
    )?;
    block.noise = kind;
    Some(block)
}

/// The output for one input, or `None` when it prints nothing and selected nothing.
fn render(
    opts: &Opts,
    regex: &Regex,
    content: &[u8],
    display: &str,
    with_filename: bool,
    spans: Option<&[spans::Span]>,
) -> Option<Block> {
    let Some((hits, count)) = scan(opts, regex, content) else {
        return (opts.output == Output::FilesWithout).then(|| Block {
            out: format!("{display}\n").into_bytes(),
            matched: true,
            ..Block::default()
        });
    };
    let out = match opts.output {
        Output::Quiet | Output::FilesWithout => Vec::new(),
        Output::Files => format!("{display}\n").into_bytes(),
        Output::Count if with_filename => format!("{display}:{count}\n").into_bytes(),
        Output::Count => format!("{count}\n").into_bytes(),
        Output::Lines => lines(
            opts,
            &hits,
            display,
            with_filename,
            spans.unwrap_or_default(),
        ),
    };
    let previews = if count <= PREVIEW_HITS && opts.before == 0 && opts.after == 0 && !opts.invert {
        previews(display, &hits, content, spans.unwrap_or_default())
    } else {
        Vec::new()
    };
    Some(Block {
        out,
        matched: opts.output != Output::FilesWithout,
        count,
        noise: None,
        previews,
    })
}

/// rg lines plus `## path > Foo.bar L120-180` when matches enter a symbol whose def line is not shown.
fn lines(
    opts: &Opts,
    hits: &[Hit],
    display: &str,
    with_filename: bool,
    spans: &[spans::Span],
) -> Vec<u8> {
    let context = opts.before > 0 || opts.after > 0;
    let mut out = Vec::new();
    // None until the first header decision; Some(None) means top level.
    let mut current: Option<Option<(u32, u32)>> = None;
    let mut last_line: Option<u32> = None;
    for (i, hit) in hits.iter().enumerate() {
        let block_start = last_line.is_none_or(|l| hit.line > l + 1);
        if context && block_start && last_line.is_some() {
            out.extend_from_slice(b"--\n");
        }
        last_line = Some(hit.line);
        // Context lines before a match take the header of the match they lead to.
        let anchor = if hit.matched {
            Some(hit)
        } else if block_start {
            hits[i..].iter().find(|h| h.matched)
        } else {
            None
        };
        if let Some(anchor) = anchor.filter(|_| !spans.is_empty()) {
            let chain = spans::enclosing(spans, anchor.line);
            let inner = chain.last();
            let key = inner.map(|s| (s.start, s.end));
            if current != Some(key) {
                if let Some(inner) = inner
                    && anchor.line != inner.start
                {
                    let _ = writeln!(
                        out,
                        "## {display} > {} L{}-{}",
                        inner.qualified, inner.start, inner.end
                    );
                }
                current = Some(key);
            }
        }
        let sep = if hit.matched { ':' } else { '-' };
        if with_filename {
            let _ = write!(out, "{display}{sep}");
        }
        if opts.line_numbers {
            let _ = write!(out, "{}{sep}", hit.line);
        }
        out.extend_from_slice(&hit.text);
        out.push(b'\n');
    }
    out
}

const PREVIEW_HITS: u64 = 3;
const PREVIEW_LINES: u32 = 80;

fn no_matches(opts: &Opts, searched: usize) -> String {
    let hint = if opts.fixed {
        ""
    } else {
        "; try -F for a literal"
    };
    format!("no matches in {searched} files searched{hint}")
}

fn is_catalog(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mo"))
}

fn non_code(path: &Path, content: &[u8]) -> Option<String> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let path = path.to_string_lossy();
    let header = String::from_utf8_lossy(&content[..content.len().min(1024)]).to_ascii_lowercase();
    let generated = header.lines().take(6).any(|line| {
        line.contains("do not edit")
            && (line.contains("generated") || line.contains("autogenerated"))
    });
    if matches!(ext, "po" | "mo" | "lock")
        || name.ends_with("-lock.json")
        || name.ends_with("-lock.yaml")
        || name == "go.sum"
        || name.ends_with(".lockb")
        || name.contains(".min.")
        || name.contains(".generated.")
        || name.ends_with("_generated.go")
        || path
            .split('/')
            .any(|part| matches!(part, "locale" | "locales" | "generated"))
        || generated
        || symslice_language_support::extensions::is_doc_extension(ext)
        || symslice_language_support::is_vendored_or_fixture_path(&path)
    {
        Some(if ext.is_empty() {
            name
        } else {
            format!("*.{ext}")
        })
    } else {
        None
    }
}

#[derive(Default)]
struct Noise {
    matches: u64,
    files: usize,
    kinds: BTreeSet<String>,
}

impl Noise {
    fn add(&mut self, kind: String, count: u64) {
        self.matches += count;
        self.files += 1;
        self.kinds.insert(kind);
    }

    fn message(&self, flag: &str) -> Option<String> {
        (self.files > 0).then(|| {
            let mut kinds = self
                .kinds
                .iter()
                .take(8)
                .map(String::as_str)
                .collect::<Vec<_>>();
            if self.kinds.len() > kinds.len() {
                kinds.push("…");
            }
            format!(
                "{} matches in {} non-code files ({}); use {flag} to show",
                self.matches,
                self.files,
                kinds.join(" ")
            )
        })
    }
}

fn previews(
    display: &str,
    hits: &[Hit],
    content: &[u8],
    spans: &[spans::Span],
) -> Vec<(u32, String)> {
    let mut seen = BTreeSet::new();
    let mut previews = Vec::new();
    for hit in hits.iter().filter(|hit| hit.matched) {
        let chain = spans::enclosing(spans, hit.line);
        let Some(span) = chain.into_iter().rev().find(|span| {
            matches!(
                span.kind.as_str(),
                "function" | "method" | "class" | "constructor"
            )
        }) else {
            continue;
        };
        if !seen.insert((span.start, span.end)) {
            continue;
        }
        let last_hit = hits
            .iter()
            .filter(|other| other.matched && other.line >= span.start && other.line <= span.end)
            .map(|other| other.line)
            .max()
            .unwrap_or(hit.line);
        let start = span
            .start
            .max(last_hit.saturating_sub(PREVIEW_LINES - 1).min(hit.line));
        let end = span.end.min(start.saturating_add(PREVIEW_LINES - 1));
        let mut preview = format!("## {display} > {} body L{start}-{end}\n", span.qualified);
        for (offset, line) in String::from_utf8_lossy(content)
            .lines()
            .skip((start - 1) as usize)
            .take((end - start + 1) as usize)
            .enumerate()
        {
            use std::fmt::Write as _;
            let clipped = &line[..line.floor_char_boundary(line.len().min(240))];
            let _ = writeln!(preview, "{:>6}\t{clipped}", start as usize + offset);
        }
        if start > span.start || end < span.end {
            use std::fmt::Write as _;
            let _ = writeln!(
                preview,
                "## more: symslice show {display}:{}-{}",
                span.start, span.end
            );
        }
        previews.push((hit.line, preview));
    }
    previews
}

fn write_out(out: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// rg searches stdin when no path is given and stdin is a pipe or file, never a terminal or /dev/null.
fn stdin_is_readable() -> bool {
    use std::os::unix::fs::FileTypeExt;
    if io::stdin().is_terminal() {
        return false;
    }
    std::fs::metadata("/dev/stdin")
        .map(|m| m.file_type().is_fifo() || m.file_type().is_file() || m.file_type().is_socket())
        .unwrap_or(false)
}

/// Selected lines with context and the match count. `None` when nothing matched.
fn scan(opts: &Opts, regex: &Regex, data: &[u8]) -> Option<(Vec<Hit>, u64)> {
    let mut lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    if data.ends_with(b"\n") {
        lines.pop();
    }
    let mut selected = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if regex.is_match(line) != opts.invert {
            selected.push(index);
            if opts
                .max_count
                .is_some_and(|max| selected.len() as u64 >= max)
            {
                break;
            }
        }
    }
    if selected.is_empty() {
        return None;
    }
    let count = selected.len() as u64;
    let mut hits = Vec::new();
    if opts.output == Output::Lines {
        let mut next_free = 0usize;
        for (k, &index) in selected.iter().enumerate() {
            let from = index.saturating_sub(opts.before).max(next_free);
            hits.extend(context_hits(&lines, from, index));
            if opts.only_matching && !opts.invert {
                for m in regex.find_iter(lines[index]) {
                    hits.push(Hit {
                        line: index as u32 + 1,
                        matched: true,
                        text: m.as_bytes().to_vec(),
                    });
                }
            } else {
                hits.push(Hit {
                    line: index as u32 + 1,
                    matched: true,
                    text: lines[index].to_vec(),
                });
            }
            let stop = selected
                .get(k + 1)
                .copied()
                .unwrap_or(lines.len())
                .min(index + 1 + opts.after);
            hits.extend(context_hits(&lines, index + 1, stop.min(lines.len())));
            next_free = stop.max(index + 1);
        }
    }
    Some((hits, count))
}

fn context_hits(lines: &[&[u8]], from: usize, to: usize) -> Vec<Hit> {
    (from..to)
        .zip(&lines[from..to])
        .map(|(index, text)| Hit {
            line: index as u32 + 1,
            matched: false,
            text: text.to_vec(),
        })
        .collect()
}
