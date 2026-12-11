//! Git-derived file churn and dependency-graph fan-in — both inputs to the
//! importance weighting used across every submetric.

use rustc_hash::FxHashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub fn compute_fan_in(adj: &FxHashMap<String, Vec<String>>) -> FxHashMap<String, usize> {
    let mut fan_in: FxHashMap<String, usize> = FxHashMap::default();
    for src in adj.keys() {
        fan_in.entry(src.clone()).or_insert(0);
    }
    for targets in adj.values() {
        for tgt in targets {
            *fan_in.entry(tgt.clone()).or_insert(0) += 1;
        }
    }
    fan_in
}

pub fn compute_file_churn(root: &Path) -> FxHashMap<String, u64> {
    if !root.join(".git").exists() || symslice_storage::cancellation::stopped() {
        return FxHashMap::default();
    }
    let Ok(mut child) = Command::new("git")
        .args(["log", "--format=", "--name-only"])
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return FxHashMap::default();
    };

    let stdout = child.stdout.take().expect("git stdout was piped");
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut input = BufReader::new(stdout);
            let mut line = Vec::new();
            let mut churn = FxHashMap::default();
            while input.read_until(b'\n', &mut line)? > 0 {
                let path = String::from_utf8_lossy(&line);
                let path = path.trim();
                if !path.is_empty() {
                    *churn.entry(path.to_owned()).or_default() += 1;
                }
                line.clear();
            }
            Ok::<_, std::io::Error>(churn)
        });
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => {
                    return reader.join().ok().and_then(Result::ok).unwrap_or_default();
                }
                Ok(Some(_)) => return FxHashMap::default(),
                Ok(None) if !symslice_storage::cancellation::stopped() => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return FxHashMap::default();
                }
            }
        }
    })
}
