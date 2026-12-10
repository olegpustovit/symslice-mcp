use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use symslice_engine::{
    config::AppConfig,
    indexing::{Indexer, code_index},
    service::CodeService,
};
use symslice_storage::{db, storage::vector_index::OwnedVectorRow};
use tempfile::{TempDir, tempdir};

pub(super) const BARRIER: &str = "parity_barrier.ts";
const PROVIDER: &str = "export function provideValue() { return 1; }\n";
const PYTHON: &str = "def fixture_value():\n    return 17\n";

#[derive(Clone, Copy, Debug)]
pub(super) enum Mutation {
    EditTarget,
    AddFile,
    DeleteFile,
    RenameFile,
    MoveDirectory,
    DeleteDirectory,
    ChangeIgnore,
    AddIgnoredFile,
    LinkInside,
    LinkOutside,
    InvalidUtf8,
    Checkout,
}

pub(super) const MUTATIONS: [Mutation; 12] = [
    Mutation::EditTarget,
    Mutation::AddFile,
    Mutation::DeleteFile,
    Mutation::RenameFile,
    Mutation::MoveDirectory,
    Mutation::DeleteDirectory,
    Mutation::ChangeIgnore,
    Mutation::AddIgnoredFile,
    Mutation::LinkInside,
    Mutation::LinkOutside,
    Mutation::InvalidUtf8,
    Mutation::Checkout,
];

pub(super) struct Tree {
    scratch: TempDir,
    pub root: PathBuf,
}

impl Tree {
    pub fn new() -> Self {
        let scratch = tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap().join("checkout");
        fs::create_dir(&root).unwrap();
        let tree = Self { scratch, root };
        tree.git(&["init", "-q", "-b", "base"]);
        tree.write(".gitignore", b"ignored.py\n");
        tree.write("provider.ts", PROVIDER.as_bytes());
        tree.write(
            "client.ts",
            b"import { provideValue } from './provider';\nexport function clientValue() { return provideValue(); }\n",
        );
        tree.write("lib.rs", b"pub fn fixture_value() -> usize { 42 }\n");
        for path in [
            "delete.py",
            "rename.py",
            "flip.py",
            "move/mod.py",
            "remove/sub/mod.py",
        ] {
            tree.write(path, PYTHON.as_bytes());
        }
        tree.git(&["add", "."]);
        tree.git(&["commit", "-qm", "base"]);
        tree.git(&["checkout", "-qb", "alternate"]);
        tree.write("branch.py", PYTHON.as_bytes());
        tree.git(&["add", "branch.py"]);
        tree.git(&["commit", "-qm", "branch edit"]);
        tree.git(&["checkout", "-q", "base"]);
        fs::write(tree.scratch.path().join("outside.py"), PYTHON).unwrap();
        tree
    }

    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Parity Fixture",
                "-c",
                "user.email=parity@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(&self.root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub fn write(&self, path: &str, data: &[u8]) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    pub fn apply(&self, mutation: Mutation) -> Vec<PathBuf> {
        use Mutation::*;
        let paths: &[&str] = match mutation {
            EditTarget => {
                self.write(
                    "provider.ts",
                    b"\nexport function provideValue() { return 221; }\n",
                );
                &["provider.ts"]
            }
            AddFile => {
                self.write("added.py", PYTHON.as_bytes());
                &["added.py"]
            }
            DeleteFile => {
                fs::remove_file(self.root.join("delete.py")).unwrap();
                &["delete.py"]
            }
            RenameFile => {
                fs::rename(self.root.join("rename.py"), self.root.join("renamed.py")).unwrap();
                &["rename.py", "renamed.py"]
            }
            MoveDirectory => {
                fs::rename(self.root.join("move"), self.root.join("moved")).unwrap();
                &["move", "moved"]
            }
            DeleteDirectory => {
                fs::remove_dir_all(self.root.join("remove")).unwrap();
                &["remove"]
            }
            ChangeIgnore => {
                self.write(".gitignore", b"ignored.py\nflip.py\n");
                &[".gitignore"]
            }
            AddIgnoredFile => {
                self.write("ignored.py", PYTHON.as_bytes());
                &["ignored.py"]
            }
            LinkInside => {
                symlink("provider.ts", self.root.join("inside.ts")).unwrap();
                &["inside.ts"]
            }
            LinkOutside => {
                symlink(
                    self.scratch.path().join("outside.py"),
                    self.root.join("outside.py"),
                )
                .unwrap();
                &["outside.py"]
            }
            InvalidUtf8 => {
                self.write(
                    "invalid.py",
                    b"# \xff\ndef invalid_encoding():\n    return 5\n",
                );
                &["invalid.py"]
            }
            Checkout => {
                self.git(&["checkout", "-q", "alternate"]);
                &["branch.py"]
            }
        };
        paths.iter().map(|path| self.root.join(path)).collect()
    }
}

pub(super) struct Index {
    _dir: TempDir,
    pub config: AppConfig,
    pub source: String,
    pub db: PathBuf,
}

impl Index {
    pub fn new(root: &Path) -> Self {
        let dir = tempdir().unwrap();
        let config = AppConfig::new(dir.path().to_path_buf());
        let source = full_index(root, &config, &Arc::new(Indexer::new()));
        let db = config.repo_db_path(&source);
        Self {
            _dir: dir,
            config,
            source,
            db,
        }
    }

    pub fn service(&self) -> CodeService {
        symslice_mcp::test_support::make_service_from_config(self.config.clone()).unwrap()
    }

    pub fn start_watcher(&self, tree: &Tree) -> CodeService {
        let service = self.service();
        let response = service
            .dispatch(
                "read_content",
                json!({
                    "source_id": self.source,
                    "refs": [{"kind": "file", "path": "provider.ts"}]
                }),
            )
            .unwrap();
        assert_eq!(response["ok"], true, "{response}");
        self.barrier(tree, 0, true).unwrap();
        service
    }

    pub fn barrier(&self, tree: &Tree, step: usize, retry_write: bool) -> Result<(), String> {
        let marker = format!("export const parityMarker = {};\n", "1".repeat(step + 1));
        tree.write(BARRIER, marker.as_bytes());
        let conn = db::open_ro(&self.db).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut retry_at = Instant::now() + Duration::from_millis(750);
        loop {
            let seen = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM files WHERE file_path = ?1 AND size_bytes = ?2)",
                    (BARRIER, marker.len() as i64),
                    |row| row.get::<_, bool>(0),
                )
                .unwrap();
            if seen {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("watcher did not commit barrier {step}"));
            }
            if retry_write && now >= retry_at {
                tree.write(BARRIER, marker.as_bytes());
                retry_at = now + Duration::from_millis(750);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

pub(super) fn ingest(
    service: &CodeService,
    root: &Path,
    incremental: bool,
) -> Result<Value, String> {
    let result = service
        .dispatch(
            "ingest_sources",
            json!({
                "path": root, "domains": "code", "incremental": incremental,
            }),
        )
        .map_err(|error| error.to_string())?;
    if result["ok"] != true {
        return Err(result.to_string());
    }
    Ok(result)
}

pub(super) fn fresh_snapshot(root: &Path, indexer: &Arc<Indexer>) -> [Vec<String>; 6] {
    let scratch = tempdir().unwrap();
    let config = AppConfig::new(scratch.path().to_path_buf());
    let source = full_index(root, &config, indexer);
    snapshot(&config.repo_db_path(&source))
}

fn full_index(root: &Path, config: &AppConfig, indexer: &Arc<Indexer>) -> String {
    config.ensure_layout().unwrap();
    let outcome =
        code_index::index_workspace_with_symbol_vectors(config, root, indexer, |_, updates| {
            // The oracle compares row coverage only. Each extracted symbol needs one row.
            Ok(updates
                .iter()
                .flat_map(|update| &update.symbols)
                .map(|symbol| OwnedVectorRow {
                    stable_id: symbol.id.clone(),
                    embedding: vec![1.0; symslice_storage::EMBEDDING_DIM],
                })
                .collect())
        })
        .unwrap();
    outcome.summary.repo
}

pub(super) fn snapshot(path: &Path) -> [Vec<String>; 6] {
    let mut conn = db::open_ro(path).unwrap();
    let tx = conn.transaction().unwrap();
    [
        "SELECT json_array(file_path, language, size_bytes, content_hash)
           FROM files WHERE file_path != ?1 ORDER BY file_path",
        "SELECT json_array(file_path, id, name, qualified_name, kind, start_line, end_line,
                           start_byte, end_byte, source_hash)
           FROM symbols WHERE file_path != ?1 ORDER BY id",
        "SELECT json_array(s.id, count(v.symbol_rowid))
           FROM symbols s LEFT JOIN vec_symbol_embeddings v ON v.symbol_rowid = s.row_id
          WHERE s.file_path != ?1 GROUP BY s.id ORDER BY s.id",
        "SELECT json_array(source_file, target_file, import_fact_quality)
           FROM dependency_edges WHERE source_file != ?1 AND target_file != ?1
          ORDER BY source_file, target_file",
        "SELECT json_array(f.file_path, r.name, r.line, r.col, s.id, r.qualifier, r.specifier, r.flags)
           FROM symbol_refs r JOIN ref_files f ON f.id = r.file_id
           LEFT JOIN symbols s ON s.row_id = r.enclosing
          WHERE f.file_path != ?1 ORDER BY f.file_path, r.line, r.col",
        "SELECT json_array(source_file, specifier, target_file)
           FROM import_targets WHERE source_file != ?1 AND target_file != ?1
          ORDER BY source_file, specifier",
    ]
    .map(|query| {
        tx.prepare(query)
            .unwrap()
            .query_map([BARRIER], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    })
}
