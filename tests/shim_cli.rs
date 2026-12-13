//! Transparent `grep`/`rg` shim: a symlink named `grep` ahead of the real tool on PATH prints the
//! original matching lines with `## Symbol Lstart-end` lines only when the output goes
//! straight to the calling process (here the test, standing in for the agent harness).

use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BINARY: &str = env!("CARGO_BIN_EXE_symslice-mcp");

struct Fixture {
    root: tempfile::TempDir,
    workspace: PathBuf,
    path: std::ffi::OsString,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("p");
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::create_dir_all(workspace.join("pkg")).unwrap();
        let files = [
            (
                "code.py",
                "class Foo:\n    def bar(self):\n        return needle()\n\n\nneedle = 1\n",
            ),
            (
                "pkg/lib.rs",
                "pub struct Store;\n\nimpl Store {\n    pub fn load(&self) -> u8 {\n        let needle = 3;\n        needle\n    }\n}\n",
            ),
        ];
        for (path, text) in files {
            std::fs::write(workspace.join(path), text).unwrap();
        }
        std::fs::write(
            root.path().join("outside.py"),
            "def f():\n    return needle\n",
        )
        .unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        symlink(BINARY, bin.join("grep")).unwrap();
        let mut dirs = vec![bin];
        dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(dirs).unwrap();
        Self {
            root,
            workspace,
            path,
        }
    }

    /// Runs `program args` in the workspace with the shim first on PATH.
    fn run(&self, program: &str, args: &[&str], shim_off: bool) -> Output {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.workspace)
            .env("PATH", &self.path)
            .env("SYMSLICE_INDEX_DIR", self.root.path().join("index"))
            .env("LC_ALL", "C")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null());
        if shim_off {
            command.env("SYMSLICE_SHIM", "off");
        } else {
            command.env_remove("SYMSLICE_SHIM");
        }
        command.output().unwrap()
    }

    /// Shim output and the real tool's output for the same command.
    fn both(&self, program: &str, args: &[&str]) -> (Output, Output) {
        (
            self.run(program, args, false),
            self.run(program, args, true),
        )
    }
}

fn header_lines(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|l| l.starts_with("## "))
        .map(str::to_owned)
        .collect()
}

fn without_headers(stdout: &[u8]) -> String {
    String::from_utf8_lossy(stdout)
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("## "))
        .collect()
}

fn assert_identical(shim: &Output, real: &Output) {
    assert_eq!(
        shim.status.code(),
        real.status.code(),
        "{shim:?} vs {real:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&shim.stdout),
        String::from_utf8_lossy(&real.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&shim.stderr),
        String::from_utf8_lossy(&real.stderr)
    );
}

#[test]
fn direct_output_gets_symbol_headers_and_is_otherwise_the_real_output() {
    let fixture = Fixture::new();
    for args in [
        &["-rn", "needle", "."][..],
        &["-n", "-C", "1", "needle", "code.py"][..],
    ] {
        let (shim, real) = fixture.both("grep", args);
        assert_eq!(shim.status.code(), Some(0));
        assert_eq!(real.status.code(), Some(0));
        assert_eq!(
            without_headers(&shim.stdout),
            String::from_utf8_lossy(&real.stdout),
            "{args:?}"
        );
        assert!(header_lines(&real.stdout).is_empty());
        let headers = header_lines(&shim.stdout);
        assert!(
            headers.iter().any(|h| h.contains("Foo.bar L2-3")),
            "{args:?}: {headers:?}"
        );
    }
    let (shim, _) = fixture.both("grep", &["-rn", "needle", "pkg"]);
    let headers = header_lines(&shim.stdout);
    assert_eq!(
        headers.len(),
        1,
        "one header for two matches in one symbol: {headers:?}"
    );
    assert!(headers[0].ends_with("load L4-7"), "{headers:?}");
}

#[test]
fn no_header_when_the_match_is_the_def_line() {
    let fixture = Fixture::new();
    let (shim, real) = fixture.both("grep", &["-rn", "def bar", "."]);
    assert_identical(&shim, &real);
}

#[test]
fn repeated_match_rows_share_one_short_header() {
    let fixture = Fixture::new();
    let args = &["-n", "needle", "code.py", "code.py"];
    let (shim, real) = fixture.both("grep", args);
    assert_eq!(shim.status, real.status);
    assert_eq!(header_lines(&shim.stdout), ["## Foo.bar L2-3"]);
    let rows = without_headers(&shim.stdout);
    assert_eq!(rows.lines().count(), 2);
    assert_eq!(String::from_utf8_lossy(&real.stdout).lines().count(), 4);
}

#[test]
fn compact_grep_preserves_match_rows_and_deduplicates_short_context() {
    let fixture = Fixture::new();
    let script = "grep -n -C 1 'return needle' code.py code.py";
    let native = fixture.run("sh", &["-c", script], true);
    let compact = fixture.run(
        "sh",
        &["-c", &format!("SYMSLICE_SHIM_COMPACT=1 {script}")],
        false,
    );
    assert_eq!(native.status, compact.status);
    let native = String::from_utf8_lossy(&native.stdout);
    let compact = without_headers(&compact.stdout);
    let match_row = "code.py:3:        return needle()";
    assert_eq!(
        compact.matches(match_row).count(),
        native.matches(match_row).count()
    );
    assert!(native.matches("code.py-2-").count() > 1, "{native}");
    assert_eq!(compact.matches("code.py-2-").count(), 1, "{compact}");
}

#[test]
fn compact_grep_lists_each_symbol_and_exact_hit_range_with_a_replay_command() {
    let fixture = Fixture::new();
    let row = format!("    needle('{}')\n", "x".repeat(150));
    let source = format!(
        "def first():\n{}\ndef second():\n{}",
        row.repeat(40),
        row.repeat(40)
    );
    std::fs::write(fixture.workspace.join("it's.py"), source).unwrap();
    let script = "grep -n needle \"it's.py\"";
    let raw = fixture.run("sh", &["-c", script], true);
    let compact = fixture.run(
        "sh",
        &["-c", &format!("SYMSLICE_SHIM_COMPACT=1 {script}")],
        false,
    );
    assert_eq!(compact.status, raw.status);
    assert!(compact.stdout.len() < raw.stdout.len() / 4);
    let output = String::from_utf8(compact.stdout).unwrap();
    assert!(output.contains("## it's.py (80 matches)"), "{output}");
    assert!(output.contains("first L1-41: hits 2-41"), "{output}");
    assert!(output.contains("second L43-83: hits 44-83"), "{output}");
    let command = output
        .lines()
        .next()
        .unwrap()
        .strip_prefix("## Full matches: ")
        .unwrap();
    assert_identical(&fixture.run("sh", &["-c", command], false), &raw);
}

#[test]
fn pipelines_and_substitutions_get_the_real_output() {
    let fixture = Fixture::new();
    for script in [
        "grep -rn needle . | head -2",
        "grep -rn needle . | wc -l",
        "grep -rn needle . | sort | uniq",
        "echo \"$(grep -rn needle .)\"",
    ] {
        let (shim, real) = fixture.both("bash", &["-c", script]);
        assert_identical(&shim, &real);
        assert!(!shim.stdout.is_empty(), "{script}");
    }
    // A harness running `bash -c "grep ..."` reads grep's output itself: headers.
    for script in [
        "grep -rn needle .",
        "cd pkg && grep -rn needle .",
        "grep -rl needle . | xargs grep -n needle",
    ] {
        let (shim, real) = fixture.both("bash", &["-c", script]);
        assert_eq!(
            without_headers(&shim.stdout),
            String::from_utf8_lossy(&real.stdout)
        );
        assert!(!header_lines(&shim.stdout).is_empty(), "{script}");
    }
}

#[test]
fn plain_output_flags_stdin_and_outside_paths_run_the_real_tool() {
    let fixture = Fixture::new();
    let outside = fixture.root.path().join("outside.py");
    let outside = outside.to_str().unwrap();
    for args in [
        &["-rl", "needle", "."][..],
        &["-rc", "needle", "."][..],
        &["-rno", "needle", "."][..],
        &["-rnq", "needle", "."][..],
        &["-rnZ", "needle", "."][..],
        &["-n", "needle", outside][..],
        &["-n", "needle", "code.py", "missing.py"][..],
        &["-rn", "absent_word", "."][..],
        &["-rn", "--unknown-flag", "needle", "."][..],
    ] {
        let (shim, real) = fixture.both("grep", args);
        assert_identical(&shim, &real);
    }
    let stdin = |shim_off: bool| {
        let mut command = Command::new("grep");
        command
            .arg("needle")
            .current_dir(&fixture.workspace)
            .env("PATH", &fixture.path);
        if shim_off {
            command.env("SYMSLICE_SHIM", "off");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"a needle\nnone\n")
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let (shim, real) = (stdin(false), stdin(true));
    assert_eq!(shim.stdout, b"a needle\n");
    assert_identical(&shim, &real);
}

#[test]
fn rg_config_file_runs_the_real_tool() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    // A stand-in "real" rg after the shim on PATH, printing one match inside Foo.bar.
    let real = fixture.root.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(
        real.join("rg"),
        "#!/bin/sh\necho 'code.py:3:        return needle()'\n",
    )
    .unwrap();
    std::fs::set_permissions(real.join("rg"), std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(BINARY, fixture.root.path().join("bin/rg")).unwrap();
    let mut dirs = vec![fixture.root.path().join("bin"), real];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(dirs).unwrap();
    let run = |config: bool| {
        let mut command = Command::new("rg");
        command
            .args(["-n", "needle", "code.py"])
            .current_dir(&fixture.workspace)
            .env("PATH", &path)
            .env("SYMSLICE_INDEX_DIR", fixture.root.path().join("index"))
            .env_remove("SYMSLICE_SHIM")
            .stdin(Stdio::null());
        if config {
            command.env("RIPGREP_CONFIG_PATH", fixture.root.path().join("rgrc"));
        } else {
            command.env_remove("RIPGREP_CONFIG_PATH");
        }
        String::from_utf8(command.output().unwrap().stdout).unwrap()
    };
    assert_eq!(
        run(false),
        "## Foo.bar L2-3\ncode.py:3:        return needle()\n"
    );
    assert_eq!(run(true), "code.py:3:        return needle()\n");
}

/// Runs `bash -c script` with stdout sent to `file`, the way Claude Code's Bash tool captures output.
fn to_file(
    fixture: &Fixture,
    script: &str,
    file: &std::path::Path,
    env: &[(&str, &str)],
) -> (String, Option<i32>) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut command = Command::new("bash");
    command
        .args(["-c", script])
        .current_dir(&fixture.workspace)
        .env("PATH", &fixture.path)
        .env("SYMSLICE_INDEX_DIR", fixture.root.path().join("index"))
        .env("LC_ALL", "C")
        .env_remove("SYMSLICE_SHIM")
        .env_remove("SYMSLICE_SHIM_HEADERS")
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(file).unwrap());
    for (key, value) in env {
        command.env(key, value);
    }
    let code = command.status().unwrap().code();
    (std::fs::read_to_string(file).unwrap(), code)
}

#[test]
fn capture_files_get_headers_and_other_files_need_the_setting() {
    let fixture = Fixture::new();
    let tmp = fixture.root.path();
    let real =
        String::from_utf8(fixture.run("grep", &["-rn", "needle", "."], true).stdout).unwrap();
    let capture = tmp.join("claude-1000/-p/0b1c/tasks/b18saa4ur.output");
    let plain = tmp.join("out.txt");
    let on = [("SYMSLICE_SHIM_HEADERS", "1")];
    for (file, env, headers) in [
        (&capture, &[][..], true),
        (&plain, &[][..], false),
        (&plain, &on[..], true),
    ] {
        let (out, code) = to_file(&fixture, "grep -rn needle .", file, env);
        assert_eq!(code, Some(0));
        assert_eq!(without_headers(out.as_bytes()), real, "{file:?} {env:?}");
        assert_eq!(
            !header_lines(out.as_bytes()).is_empty(),
            headers,
            "{file:?} {env:?}: {out}"
        );
    }
    // The setting never adds headers to output read by another program or to plain-output flags.
    for script in [
        "grep -rn needle . | head -3",
        "echo \"$(grep -rn needle .)\"",
        "grep -rln needle .",
        "grep -rnc needle .",
    ] {
        let (with_capture, _) = to_file(&fixture, script, &capture, &on);
        let (bare, _) = to_file(
            &fixture,
            &format!("SYMSLICE_SHIM=off; export SYMSLICE_SHIM; {script}"),
            &plain,
            &[],
        );
        assert_eq!(with_capture, bare, "{script}");
    }
}

#[test]
fn preserve_mode_keeps_context_duplicates_and_large_replies() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.workspace.join("large.py"),
        format!("def large():\n{}", "    needle = 1\n".repeat(800)),
    )
    .unwrap();
    let capture = fixture.root.path().join("claude-1000/tasks/grep.output");
    let preserve = [("SYMSLICE_SHIM_PRESERVE", "1")];
    let raw = [("SYMSLICE_SHIM", "off")];
    let (annotated, code) = to_file(
        &fixture,
        "grep -n -C 1 needle code.py code.py",
        &capture,
        &preserve,
    );
    let (original, raw_code) = to_file(
        &fixture,
        "grep -n -C 1 needle code.py code.py",
        &capture,
        &raw,
    );
    assert_eq!(code, raw_code);
    assert_eq!(without_headers(annotated.as_bytes()), original);
    assert!(!header_lines(annotated.as_bytes()).is_empty());

    let (annotated, code) = to_file(&fixture, "grep -n needle large.py", &capture, &preserve);
    let (original, raw_code) = to_file(&fixture, "grep -n needle large.py", &capture, &raw);
    assert_eq!(code, raw_code);
    assert_eq!(annotated, original);
}
