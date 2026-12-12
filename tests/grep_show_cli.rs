//! `symslice grep`, `show`, `refs` and `impact` shell output: rg-compatible lines, enclosing-symbol
//! headers, numbered show blocks, collapsed name-only references and clean stdout.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BINARY: &str = env!("CARGO_BIN_EXE_symslice-mcp");

struct Fixture {
    root: tempfile::TempDir,
    workspace: PathBuf,
    cli: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("p");
        for dir in [".git", "pkg", "build"] {
            std::fs::create_dir_all(workspace.join(dir)).unwrap();
        }
        let files = [
            (
                "code.py",
                "class Foo:\n    def bar(self):\n        return needle()\n\n\nneedle = 1\n",
            ),
            ("a.py", "def helper():\n    return 1\n"),
            ("b.py", "def helper():\n    return 2\n"),
            (
                "c.py",
                "import a\n\ndef use(x):\n    a.helper()\n    return x.helper()\n",
            ),
            (
                "pkg/lib.rs",
                "pub struct Store;\n\nimpl Store {\n    pub fn load(&self) -> u8 {\n        let needle = 3;\n        needle\n    }\n}\n",
            ),
            ("notes.txt", "Needle in a text file\n"),
            (".gitignore", "build/\n"),
            ("build/out.py", "needle\n"),
            (".hidden.py", "needle\n"),
        ];
        for (path, text) in files {
            std::fs::write(workspace.join(path), text).unwrap();
        }
        let cli = root.path().join("symslice");
        symlink(BINARY, &cli).unwrap();
        Self {
            root,
            workspace,
            cli,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(&self.cli)
            .args(args)
            .current_dir(&self.workspace)
            .env("SYMSLICE_INDEX_DIR", self.root.path().join("index"))
            .env("RAYON_NUM_THREADS", "2")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn stdout(&self, args: &[&str], code: i32) -> String {
        let output = self.run(args);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn index(&self) {
        self.stdout(&["search", "helper"], 0);
    }
}

#[test]
fn help_lists_grep_and_show() {
    let help = Fixture::new().stdout(&["--help"], 0);
    assert!(
        help.lines()
            .any(|line| line.trim_start().starts_with("grep "))
    );
    assert!(
        help.lines()
            .any(|line| line.trim_start().starts_with("show "))
    );
}

#[test]
fn grep_prints_rg_lines_under_enclosing_symbol_headers() {
    let fixture = Fixture::new();
    let expected = "## code.py > Foo.bar L2-3\n\
                    code.py:3:        return needle()\n\
                    code.py:6:needle = 1\n\
                    ## pkg/lib.rs > Store.load L4-7\n\
                    pkg/lib.rs:5:        let needle = 3;\n\
                    pkg/lib.rs:6:        needle\n";
    // Before any index exists the headers come from a fresh parse.
    assert_eq!(fixture.stdout(&["grep", "needle"], 0), expected);
    assert!(!fixture.root.path().join("index").exists());
    fixture.index();
    assert_eq!(fixture.stdout(&["grep", "needle"], 0), expected);
    // An edit after indexing moves the symbol; the header follows the file, not the stale index.
    std::fs::write(
        fixture.workspace.join("code.py"),
        "\n\nclass Foo:\n    def bar(self):\n        return needle()\n",
    )
    .unwrap();
    let out = fixture.stdout(&["grep", "-n", "needle", "code.py"], 0);
    assert_eq!(
        out,
        "## code.py > Foo.bar L4-5\n5:        return needle()\n## code.py > Foo.bar body L4-5\n     4\t    def bar(self):\n     5\t        return needle()\n"
    );
    // A match on the def line names the symbol itself, so no header precedes it.
    let def = fixture.stdout(&["grep", "-n", "def bar", "code.py"], 0);
    assert!(def.starts_with("4:    def bar(self):\n"), "{def}");
    let plain = fixture.stdout(&["grep", "--no-symbols", "needle", "code.py"], 0);
    assert_eq!(plain, "5:        return needle()\n");
}

#[test]
fn grep_collapses_translation_hits_and_show_adds_imports() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.workspace.join("000.po"),
        "msgid \"a.helper\"\nmsgstr \"a.helper\"\n",
    )
    .unwrap();
    let grep = fixture.stdout(&["grep", "-F", "a.helper"], 0);
    assert!(grep.starts_with("## c.py > use"), "{grep}");
    assert!(grep.contains("     5\t    return x.helper()"), "{grep}");
    assert!(
        grep.ends_with("2 matches in 1 non-code files (*.po); use --all to show\n"),
        "{grep}"
    );
    let all = fixture.stdout(&["grep", "--all", "-F", "a.helper"], 0);
    assert!(all.contains("000.po:2:msgstr"), "{all}");
    let show = fixture.stdout(&["show", "c.py:use"], 0);
    assert!(show.contains("## imports\n     1\timport a\n"), "{show}");
    assert!(show.contains("     5\t    return x.helper()"), "{show}");
}

#[test]
fn grep_exit_codes_match_rg() {
    let fixture = Fixture::new();
    assert_eq!(fixture.run(&["grep", "needle"]).status.code(), Some(0));
    let none = fixture.run(&["grep", "absent_token_xyz"]);
    assert_eq!(none.status.code(), Some(1));
    assert!(none.stdout.is_empty(), "{none:?}");
    let hint = String::from_utf8_lossy(&none.stderr);
    assert!(
        hint.starts_with("no matches in ") && hint.contains("files searched; try -F for a literal"),
        "{hint}"
    );
    let bad = fixture.run(&["grep", "("]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unclosed group; try -F for a literal"),
        "{bad:?}"
    );
    let missing = fixture.run(&["grep", "needle", "nosuch", "code.py"]);
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    assert!(String::from_utf8_lossy(&missing.stdout).contains("code.py:3:"));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("nosuch"));
    assert_eq!(
        fixture.run(&["grep", "-q", "needle"]).status.code(),
        Some(0)
    );
    assert_eq!(
        fixture.run(&["grep", "--bogus", "needle"]).status.code(),
        Some(2)
    );
    assert_eq!(
        fixture
            .run(&["grep", "-t", "nolang", "needle"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn grep_accepts_the_flags_models_type() {
    let fixture = Fixture::new();
    let cases: &[(&[&str], &str)] = &[
        (&["grep", "-l", "needle"], "code.py\npkg/lib.rs\n"),
        (&["grep", "-c", "needle"], "code.py:2\npkg/lib.rs:2\n"),
        (
            &["grep", "-il", "needle"],
            "code.py\nnotes.txt\npkg/lib.rs\n",
        ),
        (
            &["grep", "-l", "-e", "Store", "-e", "use"],
            "c.py\npkg/lib.rs\n",
        ),
        (
            &["grep", "-l", "helper\\|Store"],
            "a.py\nb.py\nc.py\npkg/lib.rs\n",
        ),
        (&["grep", "-lF", "a.helper()"], "c.py\n"),
        (&["grep", "-lw", "need"], ""),
        (&["grep", "-l", "--type", "rust", "needle"], "pkg/lib.rs\n"),
        // As in rg, a type or glob whitelist also admits hidden files.
        (&["grep", "-l", "-tpy", "needle"], ".hidden.py\ncode.py\n"),
        (&["grep", "-l", "-g", "*.rs", "needle"], "pkg/lib.rs\n"),
        (
            &["grep", "-l", "-g", "*.py", "-g", "!.*", "needle"],
            "code.py\n",
        ),
        (&["grep", "-l", "-g", "!*.rs", "needle"], "code.py\n"),
        (
            &["grep", "-rn", "--include=*.py", "-l", "needle", "."],
            "./.hidden.py\n./code.py\n",
        ),
        (
            &["grep", "-l", "--hidden", "needle"],
            ".hidden.py\ncode.py\npkg/lib.rs\n",
        ),
        (
            &["grep", "-l", "-uu", "needle"],
            ".hidden.py\nbuild/out.py\ncode.py\npkg/lib.rs\n",
        ),
        (
            &["grep", "--no-symbols", "-N", "needle", "pkg"],
            "pkg/lib.rs:        let needle = 3;\npkg/lib.rs:        needle\n",
        ),
        (
            &["grep", "-H", "--no-symbols", "-m1", "needle", "pkg/lib.rs"],
            "pkg/lib.rs:5:        let needle = 3;\n",
        ),
        (&["grep", "-o", "help..", "a.py"], "1:helper\n"),
        (&["grep", "-vc", "x", "a.py"], "2\n"),
        (&["grep", "-l", "\\<helper\\>"], "a.py\nb.py\nc.py\n"),
    ];
    for (args, expected) in cases {
        let output = fixture.run(args);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            *expected,
            "{args:?}: {output:?}"
        );
    }
}

#[test]
fn grep_context_uses_rg_separators() {
    let fixture = Fixture::new();
    let out = fixture.stdout(
        &[
            "grep",
            "--no-symbols",
            "-B1",
            "-A1",
            "helper",
            "a.py",
            "c.py",
        ],
        0,
    );
    assert_eq!(
        out,
        "a.py:1:def helper():\na.py-2-    return 1\n--\nc.py-3-def use(x):\nc.py:4:    a.helper()\nc.py:5:    return x.helper()\n"
    );
    let out = fixture.stdout(&["grep", "-C1", "load", "pkg/lib.rs"], 0);
    assert_eq!(
        out,
        "3-impl Store {\n4:    pub fn load(&self) -> u8 {\n5-        let needle = 3;\n"
    );
}

#[test]
fn grep_reads_piped_stdin_and_survives_a_closed_pipe() {
    let fixture = Fixture::new();
    let mut child = Command::new(&fixture.cli)
        .args(["grep", "-n", "two"])
        .current_dir(&fixture.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"one\ntwo\nthree two\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "2:two\n3:three two\n"
    );

    let many: String = (0..20_000).map(|i| format!("needle {i}\n")).collect();
    std::fs::write(fixture.workspace.join("many.txt"), many).unwrap();
    let mut child = Command::new(&fixture.cli)
        .args(["grep", "needle", "many.txt"])
        .current_dir(&fixture.workspace)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(first, "1:needle 0\n");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn grep_without_symbols_matches_rg_when_rg_is_installed() {
    if Command::new("rg").arg("--version").output().is_err() {
        return;
    }
    let fixture = Fixture::new();
    for args in [
        &["-n", "needle"][..],
        &["-n", "-i", "-w", "needle"],
        &["-c", "helper"],
        &["-l", "-g", "*.py", "helper"],
        &["-n", "-C1", "helper"],
        &["-n", "-F", "x.helper()"],
        &["-n", "--hidden", "needle"],
        &["-n", "-t", "py", "-e", "Foo", "-e", "use"],
        &["-n", "helper", "a.py"],
        &["-l", "-tpy", "needle"],
        &["-l", "-g", "!*.rs", "needle"],
        &["-n", "-B1", "-A1", "helper"],
        &["-c", "-v", "x"],
        &["-n", "-o", "help.."],
        &["-n", "-m1", "-i", "NEEDLE"],
        &["-l", "-uu", "needle"],
    ] {
        let rg = Command::new("rg")
            .args(["--sort", "path", "--no-heading", "--no-config"])
            .args(args)
            .current_dir(&fixture.workspace)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let mut ours = vec!["grep", "--no-symbols"];
        ours.extend(args);
        let output = fixture.run(&ours);
        assert_eq!(output.status.code(), rg.status.code(), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&rg.stdout),
            "{args:?}"
        );
    }
}

#[test]
fn show_prints_numbered_blocks_for_names_ranges_and_lines() {
    let fixture = Fixture::new();
    let out = fixture.stdout(
        &["show", "code.py:Foo.bar", "pkg/lib.rs:4-5", "pkg/lib.rs:6"],
        0,
    );
    assert_eq!(
        out,
        "## code.py  class Foo > method bar (L2-3)\n     2\t    def bar(self):\n     3\t        return needle()\n\
         ## pkg/lib.rs:4-5  in function Store.load (L4-7)\n     4\t    pub fn load(&self) -> u8 {\n     5\t        let needle = 3;\n\
         ## pkg/lib.rs  function Store.load (L4-7)\n     4\t    pub fn load(&self) -> u8 {\n     5\t        let needle = 3;\n     6\t        needle\n     7\t    }\n"
    );
    // Trailing names, Rust paths and kind suffixes resolve inside the file.
    for target in [
        "code.py:bar",
        "code.py::Foo.bar",
        "code.py:Foo::bar",
        "code.py::Foo.bar#method",
    ] {
        let out = fixture.stdout(&["show", target], 0);
        assert!(
            out.starts_with("## code.py  class Foo > method bar (L2-3)\n"),
            "{target}: {out}"
        );
    }
    let whole = fixture.stdout(&["show", "a.py"], 0);
    assert_eq!(
        whole,
        "## a.py  (2 lines)\n     1\tdef helper():\n     2\t    return 1\n"
    );
}

#[test]
fn show_resolves_bare_names_and_reports_misses_on_stderr() {
    let fixture = Fixture::new();
    let out = fixture.stdout(&["show", "Store.load", "helper"], 0);
    let headers: Vec<&str> = out.lines().filter(|l| l.starts_with("## ")).collect();
    assert_eq!(
        headers,
        [
            "## pkg/lib.rs  function Store.load (L4-7)",
            "## a.py  function helper (L1-2)",
            "## b.py  function helper (L1-2)"
        ]
    );
    let output = fixture.run(&["show", "code.py:nosuch_bar", "absent_name_q", "a.py:1-1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "## a.py:1-1  in function helper (L1-2)\n     1\tdef helper():\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no symbol nosuch_bar in code.py. Similar: Foo.bar"),
        "{stderr}"
    );
    assert!(stderr.contains("no symbol named absent_name_q"), "{stderr}");
}

#[test]
fn refs_and_impact_print_bound_and_unbound_source_rows() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.workspace.join("pkg/orphan.py"),
        "def orphan():\n    helper()\n    # helper()\n    return 'helper'\n",
    )
    .unwrap();
    std::fs::write(fixture.workspace.join("build/ignored.py"), "helper()\n").unwrap();
    let output = fixture.run(&["refs", "a.py::helper"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let rendered = String::from_utf8_lossy(&output.stdout);
    let (bound, residual) = rendered.split_once("## likely calls (unbound)\n").unwrap();
    assert!(
        bound.starts_with("1 bound call sites in 1 files;"),
        "{bound}"
    );
    assert!(bound.contains("gitignore respected"), "{bound}");
    assert!(
        bound.contains("a.py:1: (definition): def helper():\n"),
        "{bound}"
    );
    assert!(
        bound.contains("c.py:4: use: a.helper() [import alias a]\n"),
        "{bound}"
    );
    assert!(
        residual.contains(
            "c.py
  L5: return x.helper()\n"
        ),
        "{residual}"
    );
    assert!(
        residual.contains(
            "pkg/orphan.py
  L2: helper()\n"
        ),
        "{residual}"
    );
    assert!(
        residual.contains("  L3: # helper() [comment]\n"),
        "{residual}"
    );
    assert!(
        residual.contains("  L4: return 'helper' [string]\n"),
        "{residual}"
    );
    assert!(!rendered.contains("build/ignored.py"), "{rendered}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Warning:"),
        "{output:?}"
    );
    let impact = fixture.stdout(&["impact", "a.py::helper"], 0);
    assert!(impact.starts_with("## impact helper: "), "{impact}");
    assert!(impact.ends_with(rendered.as_ref()), "{impact}");

    std::fs::write(fixture.workspace.join("extra.py"), "# helper\n".repeat(45)).unwrap();
    let collapsed = fixture.stdout(&["refs", "a.py::helper"], 0);
    assert!(collapsed.contains("extra.py: 45 comment"), "{collapsed}");
    let all = fixture.stdout(&["refs", "--all", "a.py::helper"], 0);
    assert!(all.contains("  L45: # helper [comment]"), "{all}");
    let many = format!("import a\n{}", "x.helper()\n".repeat(405));
    std::fs::write(fixture.workspace.join("many.py"), many).unwrap();
    let capped = fixture.stdout(&["refs", "a.py::helper"], 0);
    assert!(capped.contains("  L200: x.helper()"), "{capped}");
    assert!(capped.contains("(use symslice refs --all)"), "{capped}");
}

#[test]
fn commands_chain_in_one_shell_line() {
    let fixture = Fixture::new();
    fixture.index();
    let path = std::env::var_os("PATH").unwrap();
    let path =
        std::iter::once(fixture.root.path().to_path_buf()).chain(std::env::split_paths(&path));
    let output = Command::new("sh")
        .args(["-c", "symslice grep -n helper . | head -2 && symslice show a.py:helper | wc -l && symslice refs a.py::helper | grep -E '^[^:]+:[0-9]+:' | cut -d: -f1 | sort -u | head -1"])
        .current_dir(&fixture.workspace)
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("SYMSLICE_INDEX_DIR", fixture.root.path().join("index"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "./a.py:1:def helper():\n./b.py:1:def helper():\n3\na.py\n"
    );
}
