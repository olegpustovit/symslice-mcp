use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::{self, BufRead, Read, Write};

use super::{Annotator, SHORT_REPLY_BYTES};

const MAX_BUFFER_BYTES: u64 = 2 * 1024 * 1024;
const INLINE_MATCHES_PER_FILE: usize = 6;

type Match<'a> = (u32, &'a [u8]);

pub(super) fn copy(
    annotator: &mut Annotator,
    mut reader: impl BufRead,
    out: &mut dyn Write,
    tool: &str,
    args: &[OsString],
) -> io::Result<()> {
    let mut raw = Vec::new();
    (&mut reader)
        .take(MAX_BUFFER_BYTES + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_BUFFER_BYTES {
        out.write_all(&raw)?;
        return io::copy(&mut reader, out).map(|_| ());
    }
    if raw.len() as u64 <= SHORT_REPLY_BYTES {
        // Keep every distinct row and its native ordering in small replies.
        let mut context = HashSet::new();
        let mut kept = Vec::with_capacity(raw.len());
        annotator.matches = None;
        for row in raw.split_inclusive(|&byte| byte == b'\n') {
            if annotator.parse(row, b':').is_some()
                || annotator.parse(row, b'-').is_none()
                || context.insert(row)
            {
                kept.extend_from_slice(row);
            }
        }
        return annotator.copy(kept.as_slice(), out);
    }
    match summarize(annotator, &raw, tool, args) {
        Some(summary) if summary.len() < raw.len() => out.write_all(&summary),
        _ => out.write_all(&raw),
    }
}

fn summarize(
    annotator: &mut Annotator,
    raw: &[u8],
    tool: &str,
    args: &[OsString],
) -> Option<Vec<u8>> {
    let mut files = BTreeMap::<String, Vec<Match<'_>>>::new();
    let mut seen = HashSet::new();
    for row in raw.split_inclusive(|&byte| byte == b'\n') {
        if let Some((path, line)) = annotator.parse(row, b':') {
            if seen.insert(row) {
                let path = String::from_utf8(path).ok()?;
                if path.chars().any(char::is_control) {
                    return None;
                }
                files.entry(path).or_default().push((line, row));
            }
        } else if row != b"--\n" && annotator.parse(row, b'-').is_none() {
            return None;
        }
    }
    let mut out = Vec::new();
    writeln!(out, "## Full matches: {}", expand(tool, args)?).ok()?;
    let mut text_left = SHORT_REPLY_BYTES as usize;
    for (path, matches) in files {
        writeln!(out, "## {path} ({} matches)", matches.len()).ok()?;
        let bytes = matches.iter().map(|(_, row)| row.len()).sum::<usize>();
        if matches.len() <= INLINE_MATCHES_PER_FILE && bytes <= text_left {
            let mut rows = Vec::with_capacity(bytes);
            for (_, row) in matches {
                rows.extend_from_slice(row);
            }
            annotator.matches = None;
            annotator.copy(rows.as_slice(), &mut out).ok()?;
            text_left -= bytes;
        } else {
            write_locations(annotator, &path, matches, &mut out).ok()?;
        }
    }
    Some(out)
}

fn write_locations(
    annotator: &mut Annotator,
    path: &str,
    matches: Vec<Match<'_>>,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    let mut groups = BTreeMap::<_, Vec<u32>>::new();
    for (line, _) in matches {
        let symbol = annotator
            .symbol(path.as_bytes(), line)
            .map(|(name, start, end)| (start, end, name));
        groups.entry(symbol).or_default().push(line);
    }
    for (symbol, mut lines) in groups {
        if let Some((start, end, name)) = symbol {
            write!(out, "  {name} L{start}-{end}")?;
        } else {
            write!(out, "  (unlabeled)")?;
        }
        lines.sort_unstable();
        lines.dedup();
        write!(out, ": hits ")?;
        write_ranges(out, &lines)?;
        writeln!(out)?;
    }
    Ok(())
}

fn write_ranges(out: &mut Vec<u8>, lines: &[u32]) -> io::Result<()> {
    let mut lines = lines.iter().copied().peekable();
    while let Some(first) = lines.next() {
        let mut last = first;
        while lines.peek().is_some_and(|&n| n - last == 1) {
            last = lines.next().expect("peeked line");
        }
        write!(out, "{first}")?;
        if last > first {
            write!(out, "-{last}")?;
        }
        if lines.peek().is_some() {
            write!(out, ",")?;
        }
    }
    Ok(())
}

fn expand(tool: &str, args: &[OsString]) -> Option<String> {
    let mut cmd = format!("SYMSLICE_SHIM=off {tool}");
    for arg in args {
        let arg = arg.to_str()?;
        if arg.chars().any(char::is_control) {
            return None;
        }
        cmd.push(' ');
        cmd.push('\'');
        cmd.push_str(&arg.replace('\'', "'\"'\"'"));
        cmd.push('\'');
    }
    Some(cmd)
}
