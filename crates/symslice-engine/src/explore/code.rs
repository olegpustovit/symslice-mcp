//! Structured grep and file-list results for a workspace script.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Case, Opts, build_regex, scan,
    spans::{self, Spans},
    walker,
};
use crate::rpc::request_stopped;

#[derive(Deserialize)]
#[serde(untagged)]
enum Patterns {
    One(String),
    Many(Vec<String>),
}

impl Patterns {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(value) => vec![value],
            Self::Many(values) => values,
        }
    }
}

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    i: bool,
    #[serde(default)]
    w: bool,
    #[serde(default, rename = "F")]
    fixed: bool,
    glob: Option<Patterns>,
    #[serde(rename = "type")]
    kind: Option<Patterns>,
    #[serde(default)]
    context: usize,
    max: Option<u64>,
}

impl GrepArgs {
    fn into_options(self, root: &Path) -> Opts {
        Opts {
            patterns: vec![self.pattern],
            fixed: self.fixed,
            case: if self.i {
                Case::Insensitive
            } else {
                Case::Sensitive
            },
            word: self.w,
            max_count: self.max,
            before: self.context,
            after: self.context,
            globs: globs(self.glob),
            types: self.kind.map_or_else(Vec::new, Patterns::into_vec),
            workspace: Some(root.to_path_buf()),
            ..Opts::default()
        }
    }
}

fn globs(globs: Option<Patterns>) -> Vec<(String, bool)> {
    globs
        .map_or_else(Vec::new, Patterns::into_vec)
        .into_iter()
        .map(|g| (g, false))
        .collect()
}

pub(in crate::explore) fn operands(args: &Value, keys: &[&str]) -> anyhow::Result<Vec<String>> {
    let mut paths = Vec::new();
    for key in keys {
        if let Some(value) = args.get(key).filter(|value| !value.is_null()) {
            let values: Patterns = serde_json::from_value(value.clone())
                .map_err(|_| anyhow::anyhow!("{key} expects a string or an array of strings"))?;
            paths.extend(values.into_vec());
        }
    }
    Ok(paths)
}

fn walk(root: &Path, opts: &Opts, operands: Vec<String>) -> anyhow::Result<ignore::Walk> {
    let mut roots = Vec::new();
    for operand in operands {
        let path: std::path::PathBuf = root.join(&operand).components().collect();
        anyhow::ensure!(
            super::super::within(root, &path),
            "Invalid workspace path: {operand}"
        );
        roots.push(path.to_string_lossy().into_owned());
    }
    roots.sort();
    roots.dedup();
    if roots.is_empty() {
        roots.push(root.to_string_lossy().into_owned());
    }
    Ok(walker(opts, &roots)?
        .sort_by_file_name(|a, b| a.cmp(b))
        .build())
}

pub(crate) fn files(root: &Path, args: Value) -> anyhow::Result<Value> {
    let glob = args
        .get("glob")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?;
    let opts = Opts {
        globs: globs(glob),
        workspace: Some(root.to_path_buf()),
        ..Opts::default()
    };
    let mut paths = Vec::new();
    let mut bytes = 0;
    let operands = operands(&args, &["path", "paths", "dir", "cwd"])?;
    for entry in walk(root, &opts, operands)? {
        anyhow::ensure!(!request_stopped(), "File listing cancelled");
        let entry = entry?;
        if entry.file_type().is_some_and(|kind| kind.is_file()) {
            let path = entry
                .path()
                .strip_prefix(root)?
                .to_string_lossy()
                .into_owned();
            bytes += path.len() + 4;
            anyhow::ensure!(
                bytes <= crate::explore::EXPLORATION_BYTES,
                "Too many files. Narrow glob."
            );
            paths.push(path);
        }
    }
    Ok(json!(paths))
}

pub(crate) fn grep(root: &Path, args: Value) -> anyhow::Result<Value> {
    let operands = operands(&args, &["path", "paths", "dir", "cwd"])?;
    let args: GrepArgs = serde_json::from_value(args)?;
    anyhow::ensure!(args.context <= 1000, "context must be at most 1000 lines");
    if args.max == Some(0) {
        return Ok(json!([]));
    }
    let opts = args.into_options(root);
    let regex = build_regex(&opts, false)?;
    let prefilter = build_regex(&opts, true)?;
    let spans = Spans::scoped(root);
    let mut hits = Vec::new();
    let mut bytes = 0;
    for entry in walk(root, &opts, operands)? {
        anyhow::ensure!(!request_stopped(), "Grep cancelled");
        let entry = entry?;
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        if !crate::explore::within(root, path) {
            continue;
        }
        let content = match crate::explore::scoped_read(root, path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::FileTooLarge => continue,
            Err(err) => return Err(err.into()),
        };
        if content.contains(&0) || !prefilter.is_match(&content) {
            continue;
        }
        let Some((lines, _)) = scan(&opts, &regex, &content) else {
            continue;
        };
        let symbols = spans.file(path, Some(&content));
        let rel = path.strip_prefix(root)?;
        for hit in lines {
            let chain = spans::enclosing(&symbols, hit.line);
            let symbol = chain
                .last()
                .map(|s| json!({"name":s.qualified,"kind":s.kind,"lines":[s.start,s.end]}));
            let row = json!({"path":rel,"line":hit.line,"text":String::from_utf8_lossy(&hit.text),"symbol":symbol,"matched":hit.matched});
            bytes += row.to_string().len();
            anyhow::ensure!(
                bytes <= crate::explore::EXPLORATION_BYTES,
                "Too many grep results. Narrow glob or max."
            );
            hits.push(row);
        }
    }
    Ok(Value::Array(hits))
}
