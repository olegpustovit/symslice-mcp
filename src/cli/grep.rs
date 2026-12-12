//! `symslice grep`: ripgrep's flags and line format, plus a `## path  enclosing symbol` line
//! before each group of matches. Exit codes follow rg: 0 match, 1 none, 2 error.

use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ignore::{WalkBuilder, WalkState, overrides::OverrideBuilder, types::TypesBuilder};
use regex::bytes::{Regex, RegexBuilder};

use super::spans::{self, Spans};

const HELP: &str = "Usage: symslice grep [OPTIONS] PATTERN [PATH...]
ripgrep-compatible search that prints path:line:text and a '## path  enclosing symbol' line
before each group of matches. Respects .gitignore, .ignore and .rgignore like rg.
  -e PATTERN (repeatable)  -F fixed strings  -i ignore case  -S smart case  -s case sensitive
  -w word  -x whole line  -v invert  -o only matching  -m N max matches per file
  -n line numbers (default)  -N no line numbers  -H / -I (--no-filename) file names
  -l files with matches  --files-without-match  -c count  -q quiet
  -A N  -B N  -C N context lines
  -g GLOB / --glob (! negates)  --iglob GLOB  -t TYPE / --type  -T TYPE / --type-not
  --include GLOB / --exclude GLOB (grep)  --hidden  --no-ignore  -u/-uu  -L / --follow
  --no-symbols  plain rg lines without enclosing-symbol headers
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
    paths: Vec<String>,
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

struct FileHits {
    path: PathBuf,
    display: String,
    hits: Vec<Hit>,
    count: u64,
}

pub(super) fn run(args: Vec<OsString>) -> i32 {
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
    let mut args = args.into_iter().map(super::arg_string);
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
        .map_err(|err| anyhow::anyhow!("{err}"))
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
        let mut overrides = OverrideBuilder::new(std::env::current_dir()?);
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
    let mut files = Vec::new();
    let errors = Mutex::new(Vec::<String>::new());
    if stdin_input {
        let mut content = Vec::new();
        io::stdin().read_to_end(&mut content)?;
        if let Some(found) = scan(opts, &line_regex, &content) {
            files.push(FileHits {
                path: PathBuf::new(),
                display: "<stdin>".into(),
                ..found
            });
        }
    } else {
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
        if !roots.is_empty() {
            let found = Mutex::new(Vec::new());
            let strip_dot = opts.paths.is_empty();
            walker(opts, &roots)?.build_parallel().run(|| {
                let found = &found;
                let errors = &errors;
                let (line_regex, prefilter) = (&line_regex, &prefilter);
                Box::new(move |entry| {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(err) => {
                            errors.lock().unwrap().push(err.to_string());
                            return WalkState::Continue;
                        }
                    };
                    if !entry.file_type().is_some_and(|t| t.is_file()) {
                        return WalkState::Continue;
                    }
                    let explicit = entry.depth() == 0;
                    let content = match std::fs::read(entry.path()) {
                        Ok(content) => content,
                        Err(err) => {
                            errors
                                .lock()
                                .unwrap()
                                .push(format!("{}: {err}", entry.path().display()));
                            return WalkState::Continue;
                        }
                    };
                    let display = entry.path().to_string_lossy();
                    let display = if strip_dot {
                        display.strip_prefix("./").unwrap_or(&display).to_owned()
                    } else {
                        display.into_owned()
                    };
                    let binary = content.contains(&0);
                    if binary && !explicit {
                        return WalkState::Continue;
                    }
                    let prefiltered = !opts.invert && !prefilter.is_match(&content);
                    let hits = if prefiltered {
                        None
                    } else {
                        scan(opts, line_regex, &content)
                    };
                    let hits = match (hits, binary) {
                        (Some(mut hits), true) => {
                            hits.hits.clear();
                            hits.hits.push(Hit {
                                line: 0,
                                matched: true,
                                text: b"binary file matches".to_vec(),
                            });
                            Some(hits)
                        }
                        (hits, _) => hits,
                    };
                    let path = entry.into_path();
                    let hits = hits.or_else(|| {
                        (opts.output == Output::FilesWithout).then(|| FileHits {
                            path: PathBuf::new(),
                            display: String::new(),
                            hits: Vec::new(),
                            count: 0,
                        })
                    });
                    if let Some(hits) = hits {
                        found.lock().unwrap().push(FileHits {
                            path,
                            display,
                            ..hits
                        });
                    }
                    WalkState::Continue
                })
            });
            files = found.into_inner().unwrap();
            // Component order, as `rg --sort path` prints.
            files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
    }
    let errors = errors.into_inner().unwrap();
    for err in &errors {
        eprintln!("symslice grep: {err}");
    }
    let single_file = opts.paths.len() == 1 && Path::new(&opts.paths[0]).is_file();
    let with_filename = opts.with_filename.unwrap_or(!(stdin_input || single_file));
    let matched = print(opts, &files, with_filename, stdin_input)?;
    Ok((matched, !errors.is_empty()))
}

/// rg searches stdin when no path is given and stdin is a pipe or file, never a terminal or /dev/null.
fn stdin_is_readable() -> bool {
    use std::os::unix::fs::FileTypeExt;
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return false;
    }
    std::fs::metadata("/dev/stdin")
        .map(|m| m.file_type().is_fifo() || m.file_type().is_file() || m.file_type().is_socket())
        .unwrap_or(false)
}

/// Selected lines with context. `None` when nothing matched.
fn scan(opts: &Opts, regex: &Regex, data: &[u8]) -> Option<FileHits> {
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
    Some(FileHits {
        path: PathBuf::new(),
        display: String::new(),
        hits,
        count,
    })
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

fn print(
    opts: &Opts,
    files: &[FileHits],
    with_filename: bool,
    stdin_input: bool,
) -> anyhow::Result<bool> {
    let matched = files.iter().any(|f| f.count > 0)
        || opts.output == Output::FilesWithout && !files.is_empty();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let result =
        write_all(opts, files, with_filename, stdin_input, &mut out).and_then(|()| out.flush());
    match result {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(matched),
        Err(err) => Err(err.into()),
        Ok(()) => Ok(matched),
    }
}

fn write_all(
    opts: &Opts,
    files: &[FileHits],
    with_filename: bool,
    stdin_input: bool,
    out: &mut dyn Write,
) -> io::Result<()> {
    let context = opts.before > 0 || opts.after > 0;
    let headers =
        opts.symbols && !stdin_input && !opts.only_matching && opts.output == Output::Lines;
    let all_spans = if headers {
        let index = Spans::open(&std::env::current_dir().unwrap_or_default());
        let paths: Vec<&Path> = files.iter().map(|f| f.path.as_path()).collect();
        index.files(&paths)
    } else {
        Vec::new()
    };
    let mut first_file = true;
    for (n, file) in files.iter().enumerate() {
        match opts.output {
            Output::Quiet => return Ok(()),
            Output::Files | Output::FilesWithout => {
                if (file.count > 0) == (opts.output == Output::Files) {
                    writeln!(out, "{}", file.display)?;
                }
                continue;
            }
            Output::Count => {
                if with_filename {
                    write!(out, "{}:", file.display)?;
                }
                writeln!(out, "{}", file.count)?;
                continue;
            }
            Output::Lines => {}
        }
        let spans = all_spans.get(n).map_or(&[][..], Vec::as_slice);
        // None until the first header decision; Some(None) means top level.
        let mut current: Option<Option<(u32, u32)>> = None;
        let mut last_line: Option<u32> = None;
        for (i, hit) in file.hits.iter().enumerate() {
            let block_start = last_line.is_none_or(|l| hit.line > l + 1);
            if context && block_start && (last_line.is_some() || !first_file) {
                writeln!(out, "--")?;
            }
            first_file = false;
            last_line = Some(hit.line);
            if hit.line == 0 {
                writeln!(
                    out,
                    "{}: {}",
                    file.display,
                    String::from_utf8_lossy(&hit.text)
                )?;
                continue;
            }
            // Context lines before a match take the header of the match they lead to.
            let anchor = if hit.matched {
                Some(hit.line)
            } else if block_start {
                file.hits[i..].iter().find(|h| h.matched).map(|h| h.line)
            } else {
                None
            };
            if let Some(line) = anchor.filter(|_| !spans.is_empty()) {
                let chain = spans::enclosing(spans, line);
                let key = chain.last().map(|s| (s.start, s.end));
                if current != Some(key) {
                    match spans::describe(&chain) {
                        Some(described) => writeln!(out, "## {}  {described}", file.display)?,
                        None if current.is_some() => writeln!(out, "## {}", file.display)?,
                        None => {}
                    }
                    current = Some(key);
                }
            }
            let sep = if hit.matched { ':' } else { '-' };
            if with_filename {
                write!(out, "{}{sep}", file.display)?;
            }
            if opts.line_numbers {
                write!(out, "{}{sep}", hit.line)?;
            }
            out.write_all(&hit.text)?;
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}
