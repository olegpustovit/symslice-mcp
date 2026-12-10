//! Opening the index, applying writes, and repo-level metadata.

use std::cell::{Cell, RefCell};

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use tracing::instrument;

use super::RepoMetadata;
use crate::{
    config::SCHEMA_VERSION,
    core::pipeline::{FileFingerprint, IndexedFileUpdate, StoredSymbol},
    db,
};
use rustc_hash::{FxHashMap, FxHashSet};
use symslice_core::StoredReference;
use symslice_core::reachability::StructuralEdge;

use super::IndexStore;
use super::convert::{to_i64_u64, to_i64_usize};
use super::migrations;
use crate::core::symbols::FactQuality;

/// The first generation is built privately and published with an atomic rename.
pub struct ColdIndex {
    path: PathBuf,
    target: PathBuf,
}

impl ColdIndex {
    /// Call with the repository writer lock held. An abandoned build is disposable.
    pub fn start(target: PathBuf) -> anyhow::Result<(Self, IndexStore)> {
        let path = target.with_extension("sqlite3.building");
        let build = Self { path, target };
        build.discard()?;
        let store = IndexStore::open(build.path.clone())?;
        Ok((build, store))
    }

    fn discard(&self) -> anyhow::Result<()> {
        for path in [
            self.path.clone(),
            self.path.with_extension("building-wal"),
            self.path.with_extension("building-shm"),
            self.path.with_extension("building-journal"),
        ] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub fn publish(self, store: IndexStore) -> anyhow::Result<()> {
        drop(store);
        File::open(&self.path)?.sync_all()?;
        fs::rename(&self.path, &self.target)?;
        #[cfg(unix)]
        if let Some(parent) = self.target.parent() {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

impl Drop for ColdIndex {
    fn drop(&mut self) {
        let _ = self.discard();
    }
}

impl IndexStore {
    #[instrument(level = "debug", name = "index_open", skip_all, fields(path = %db_path.display(), kind = "code_index_open"))]
    pub fn open(db_path: PathBuf) -> anyhow::Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Pre-flight: if the index file exists and was written by a *newer*
        // binary (`user_version > target`), delete it and start fresh.
        // Forward migrations stay automatic via `apply_code_index_migrations`;
        // only the unsupported downgrade case triggers the wipe. Companion
        // WAL/SHM files are deleted alongside so SQLite doesn't replay a
        // stale write-ahead log into the new schema.
        if db_path.exists() {
            let needs_wipe = match db::open_rw(&db_path) {
                Ok(conn) => matches!(
                    migrations::check_index_compatibility(&conn),
                    Ok(migrations::IndexCompatibility::Incompatible)
                ),
                Err(_) => false,
            };
            if needs_wipe {
                tracing::warn!(
                    path = %db_path.display(),
                    "index reports a newer user_version than this binary supports — wiping and rebuilding"
                );
                let _ = fs::remove_file(&db_path);
                let _ = fs::remove_file(db_path.with_extension("sqlite3-wal"));
                let _ = fs::remove_file(db_path.with_extension("sqlite3-shm"));
            }
        }
        let store = Self {
            db_path,
            dense_cache: Default::default(),
            cached_total_bytes: Default::default(),
            cached_root_path: Default::default(),
            ro_conn: Default::default(),
            cached_all_symbols: Default::default(),
        };
        let conn = db::open_rw(&store.db_path)?;
        migrations::apply_code_index_migrations(&conn)?;
        Ok(store)
    }

    pub fn open_existing(db_path: PathBuf) -> anyhow::Result<Option<Self>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let store = Self {
            db_path,
            dense_cache: Default::default(),
            cached_total_bytes: Default::default(),
            cached_root_path: Default::default(),
            ro_conn: Default::default(),
            cached_all_symbols: Default::default(),
        };
        let ready = (|| -> anyhow::Result<bool> {
            let conn = store.open_read_only()?;
            let has_schema: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'repo_info')",
                [],
                |row| row.get(0),
            )?;
            if !has_schema {
                return Ok(false);
            }
            // A schema alone is not an index. The first generation publishes
            // repo_info in the same commit as its files, symbols and vectors.
            Ok(
                conn.query_row("SELECT EXISTS(SELECT 1 FROM repo_info)", [], |row| {
                    row.get(0)
                })?,
            )
        })();
        match ready {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<rusqlite::Error>()
                        .and_then(rusqlite::Error::sqlite_error_code)
                        .is_some_and(|code| {
                            matches!(
                                code,
                                rusqlite::ErrorCode::DatabaseBusy
                                    | rusqlite::ErrorCode::DatabaseLocked
                            )
                        })
                }) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        Ok(Some(store))
    }

    /// Reuse the read connection while keeping mutable metadata local to a request.
    pub fn query_handle(&self) -> Self {
        Self {
            db_path: self.db_path.clone(),
            dense_cache: self.dense_cache.clone(),
            cached_root_path: self.cached_root_path.clone(),
            ro_conn: self.ro_conn.clone(),
            cached_total_bytes: Default::default(),
            cached_all_symbols: Default::default(),
        }
    }

    /// Long-running background reads must never hold the request connection.
    pub fn background_reader(&self) -> Self {
        Self {
            ro_conn: Default::default(),
            ..self.query_handle()
        }
    }

    pub fn indexed_at(&self) -> anyhow::Result<String> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached("SELECT indexed_at FROM repo_info LIMIT 1")?;
        Ok(stmt.query_row([], |row| row.get(0))?)
    }

    pub fn current_index_version(&self) -> anyhow::Result<u32> {
        let conn = self.open_read_only()?;
        Ok(conn
            .query_row("SELECT index_version FROM repo_info LIMIT 1", [], |row| {
                row.get::<_, u32>(0)
            })
            .unwrap_or(0))
    }

    /// Returns the extractor-version stamp stored in `repo_info`, or an
    /// empty string if the index has not been written yet or predates the
    /// column. Callers compare this against the current build stamp to
    /// decide whether to invalidate cached file fingerprints.
    pub fn stored_extractor_version(&self) -> anyhow::Result<String> {
        let conn = self.open_read_only()?;
        Ok(conn
            .query_row(
                "SELECT extractor_version FROM repo_info LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_default())
    }

    pub fn file_fingerprint(&self, path: &str) -> anyhow::Result<Option<FileFingerprint>> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached("SELECT file_path,language,size_bytes,modified_ns,content_hash FROM files WHERE file_path=?1")?;
        Ok(stmt.query_row([path], read_fingerprint).optional()?)
    }

    pub fn file_fingerprints(&self) -> anyhow::Result<FxHashMap<String, FileFingerprint>> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(
            "SELECT file_path, language, size_bytes, modified_ns, content_hash FROM files",
        )?;
        let rows = stmt.query_map([], read_fingerprint)?;

        let mut items = FxHashMap::default();
        for row in rows {
            let fingerprint = row?;
            items.insert(fingerprint.file_path.clone(), fingerprint);
        }
        Ok(items)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_code_index(
        &self,
        repo: &str,
        root_path: &std::path::Path,
        indexed_at: &str,
        index_version: u32,
        touched_files: &[FileFingerprint],
        updated_files: &[IndexedFileUpdate],
        removed_files: &[String],
        symbol_vectors: &[super::vector_index::OwnedVectorRow],
    ) -> anyhow::Result<()> {
        self.apply_index_with_deps(
            repo,
            root_path,
            indexed_at,
            index_version,
            touched_files,
            updated_files,
            removed_files,
            symbol_vectors,
            &[],
            &[],
            "",
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_index_with_deps(
        &self,
        repo: &str,
        root_path: &std::path::Path,
        indexed_at: &str,
        index_version: u32,
        touched_files: &[FileFingerprint],
        updated_files: &[IndexedFileUpdate],
        removed_files: &[String],
        symbol_vectors: &[super::vector_index::OwnedVectorRow],
        dep_edges: &[(String, String, FactQuality)],
        reachability_edges: &[(String, Vec<StructuralEdge>)],
        extractor_version: &str,
    ) -> anyhow::Result<()> {
        self.write_index(
            repo,
            root_path,
            indexed_at,
            index_version,
            extractor_version,
            &mut |writer| {
                writer.remove_files(removed_files)?;
                Self::touch_files(&writer.conn, touched_files)?;
                for file in updated_files {
                    Self::replace_file(&writer.conn, file)?;
                    writer.replace_imports(&file.file_path, &[])?;
                }
                writer.add_imports(dep_edges)?;
                writer.add_vectors(symbol_vectors)?;
                for (file, edges) in reachability_edges {
                    super::reachability_edges::replace_edges_for_file(&writer.conn, file, edges)?;
                }
                Ok(true)
            },
        )
    }

    /// Hold from inventory read through commit. Wiping the index directory
    /// leaves the sibling lock file in place, including its inode.
    pub fn lock_writer(
        db_path: &Path,
        checkpoint: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<File> {
        let folder = db_path.parent().context("missing index directory")?;
        let mut name = folder
            .file_name()
            .context("missing index directory name")?
            .to_os_string();
        name.push(".writer.lock");
        let path = folder.with_file_name(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        loop {
            checkpoint()?;
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                Err(fs::TryLockError::Error(error)) => {
                    return Err(error).with_context(|| format!("lock {}", path.display()));
                }
            }
        }
    }

    /// Publish all batches and their generation in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn write_index(
        &self,
        repo: &str,
        root: &Path,
        indexed_at: &str,
        minimum_version: u32,
        extractor_version: &str,
        write: &mut dyn FnMut(&IndexWrite) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        self.write_generation(
            repo,
            root,
            indexed_at,
            minimum_version,
            extractor_version,
            false,
            write,
        )
    }

    pub fn write_cold_index(
        &self,
        repo: &str,
        root: &Path,
        indexed_at: &str,
        extractor_version: &str,
        write: &mut dyn FnMut(&IndexWrite) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.db_path
                .extension()
                .is_some_and(|ext| ext == "building")
        );
        self.write_generation(repo, root, indexed_at, 0, extractor_version, true, write)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_generation(
        &self,
        repo: &str,
        root: &Path,
        indexed_at: &str,
        minimum_version: u32,
        extractor_version: &str,
        cold: bool,
        write: &mut dyn FnMut(&IndexWrite) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        // A retained reader can leave an index WAL on disk.
        if let Ok(mut reader) = self.ro_conn.try_lock() {
            reader.take();
        }
        let conn = self.open_connection()?;
        let bulk = cold.then(|| ColdSchema::prepare(&conn)).transpose()?;
        let bulk_vectors = cold && super::vector_index::ColdSymbolVectors::supported(&conn)?;
        let writer = IndexWrite {
            conn,
            cold,
            bulk_vectors: RefCell::new(bulk_vectors.then(Default::default)),
            has_futures: Cell::new(false),
            keep_generation: Cell::new(false),
        };
        let tx = Transaction::new_unchecked(&writer.conn, TransactionBehavior::Immediate)?;
        let extraction_complete = write(&writer)?;
        if let Some(vectors) = writer.bulk_vectors.borrow_mut().as_mut() {
            vectors.flush(&writer.conn)?;
        }
        if let Some(bulk) = bulk {
            bulk.restore(&writer.conn)?;
        }
        if writer.has_futures.get() {
            // New files which could not be read or parsed never acquire rows.
            writer.conn.execute("DELETE FROM dependency_edges WHERE target_file NOT IN (SELECT file_path FROM files)", [])?;
            writer.conn.execute(
                "DELETE FROM import_targets WHERE target_file NOT IN (SELECT file_path FROM files)",
                [],
            )?;
        }
        let (previous, previous_stamp): (u32, String) = writer
            .conn
            .query_row(
                "SELECT index_version, extractor_version FROM repo_info LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        let version = previous
            .checked_add(1)
            .context("index generation exhausted")?
            .max(minimum_version);
        let stamp = if extraction_complete {
            extractor_version
        } else {
            &previous_stamp
        };
        if !writer.keep_generation.get() || previous == 0 {
            Self::reset_repo_info(&writer.conn, repo, root, indexed_at, version, stamp)?;
        }
        tx.commit()?;
        if !writer.keep_generation.get()
            && let Ok(mut guard) = self.cached_all_symbols.lock()
        {
            *guard = None;
        }
        Ok(())
    }

    /// Paths with at least one symbol missing its dense embedding.
    pub fn files_missing_vectors(&self) -> anyhow::Result<FxHashSet<String>> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached("SELECT DISTINCT s.file_path FROM symbols s LEFT JOIN vec_symbol_embeddings_rowids v ON v.rowid = s.row_id WHERE v.rowid IS NULL")?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    pub fn paths_missing_vectors(&self, paths: &[&str]) -> anyhow::Result<FxHashSet<String>> {
        let conn = self.open_read_only()?;
        let mut stmt = conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM symbols s LEFT JOIN vec_symbol_embeddings_rowids v
                           ON v.rowid = s.row_id WHERE s.file_path = ?1 AND v.rowid IS NULL)",
        )?;
        let mut missing = FxHashSet::default();
        for path in paths {
            if stmt.query_row([*path], |row| row.get::<_, bool>(0))? {
                missing.insert((*path).to_owned());
            }
        }
        Ok(missing)
    }

    /// Replace the entire `dispatch_roots` cache for this source. Called by
    /// the engine at the end of every successful ingest. Whole-repo replace
    /// is the right semantics — the detector is whole-repo by construction
    /// (a name's strength depends on how many *other* files reference it,
    /// so a per-file delta would mis-classify cross-file moves).
    pub fn replace_dispatch_roots(
        &self,
        roots: &[super::dispatch_roots::DispatchRoot],
    ) -> anyhow::Result<()> {
        let mut conn = self.open_connection()?;
        super::dispatch_roots::replace_all(&mut conn, roots)?;
        Ok(())
    }

    /// Read the cached `(strong, weak)` dispatch roots. Empty when the
    /// cache hasn't been populated yet (first run after migration v10);
    /// callers should fall back to in-memory detection in that case.
    pub fn dispatch_roots_cached(
        &self,
    ) -> anyhow::Result<(
        Vec<super::dispatch_roots::DispatchRoot>,
        Vec<super::dispatch_roots::DispatchRoot>,
    )> {
        let conn = self.open_read_only()?;
        Ok(super::dispatch_roots::load_all(&conn)?)
    }

    /// True when `dispatch_roots` has been populated for this source.
    pub fn dispatch_roots_populated(&self) -> anyhow::Result<bool> {
        let conn = self.open_read_only()?;
        Ok(super::dispatch_roots::is_populated(&conn)?)
    }

    /// Per-file strong/weak dispatch roots — the shape the dead_code path
    /// consumes. Empty sets when the cache hasn't been populated yet.
    pub fn dispatch_root_file_sets(
        &self,
    ) -> anyhow::Result<(rustc_hash::FxHashSet<String>, rustc_hash::FxHashSet<String>)> {
        let conn = self.open_read_only()?;
        Ok(super::dispatch_roots::load_file_sets(&conn)?)
    }

    fn upsert_symbol_vectors(
        tx: &Connection,
        symbol_vectors: &[super::vector_index::OwnedVectorRow],
    ) -> anyhow::Result<()> {
        if symbol_vectors.is_empty() {
            return Ok(());
        }
        let rows: Vec<_> = symbol_vectors
            .iter()
            .map(super::vector_index::OwnedVectorRow::borrowed)
            .collect();
        super::vector_index::upsert_vectors(tx, super::vector_index::Domain::Symbol, &rows)?;
        Ok(())
    }

    fn reset_repo_info(
        tx: &Connection,
        repo: &str,
        root_path: &std::path::Path,
        indexed_at: &str,
        index_version: u32,
        extractor_version: &str,
    ) -> anyhow::Result<()> {
        tx.execute("DELETE FROM repo_info", [])?;
        tx.execute(
            "INSERT INTO repo_info (repo, root_path, indexed_at, index_version, schema_version, extractor_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                repo,
                root_path.to_string_lossy().to_string(),
                indexed_at,
                index_version,
                SCHEMA_VERSION,
                extractor_version,
            ],
        )?;
        Ok(())
    }

    pub fn repo_summary(&self) -> anyhow::Result<RepoMetadata> {
        let conn = self.open_read_only()?;
        let (repo, indexed_at, index_version): (String, String, u32) = conn.query_row(
            "SELECT repo, indexed_at, index_version FROM repo_info LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let total_bytes = self.repo_total_bytes_with(&conn)?;
        Ok(RepoMetadata {
            repo,
            indexed_at,
            symbol_count: self.symbol_count_with(&conn)?,
            file_count: self.file_count_with(&conn)?,
            languages: self.languages_with(&conn)?,
            index_version,
            estimated_naive_tokens: total_bytes / crate::config::BYTES_PER_TOKEN,
            index_size_bytes: 0,
            is_stale: None,
        })
    }

    pub fn repo_metadata(&self) -> anyhow::Result<RepoMetadata> {
        let mut meta = self.repo_summary()?;
        meta.index_size_bytes = fs::metadata(&self.db_path)
            .map(|m| m.len())
            .unwrap_or_default();
        Ok(meta)
    }

    pub fn repo_total_bytes(&self) -> anyhow::Result<u64> {
        if let Some(&bytes) = self.cached_total_bytes.get() {
            return Ok(bytes);
        }
        let conn = self.open_read_only()?;
        self.repo_total_bytes_with(&conn)
    }

    pub(crate) fn repo_total_bytes_with(&self, conn: &Connection) -> anyhow::Result<u64> {
        if let Some(&bytes) = self.cached_total_bytes.get() {
            return Ok(bytes);
        }
        let bytes = conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM files",
            [],
            |row| row.get::<_, i64>(0),
        )? as u64;
        let _ = self.cached_total_bytes.set(bytes);
        Ok(bytes)
    }

    pub fn root_path(&self) -> anyhow::Result<PathBuf> {
        if let Some(cached) = self.cached_root_path.get() {
            return Ok(cached.clone());
        }
        let conn = self.open_read_only()?;
        let value: String =
            conn.query_row("SELECT root_path FROM repo_info LIMIT 1", [], |row| {
                row.get(0)
            })?;
        let path = PathBuf::from(value);
        let _ = self.cached_root_path.set(path.clone());
        Ok(path)
    }

    /// KNN over code-symbol embeddings. Returns `(stable_id, distance)` pairs.
    pub fn query_symbol_knn(&self, query: &[f32], k: usize) -> anyhow::Result<Vec<(String, f64)>> {
        let conn = self.open_read_only()?;
        Ok(super::vector_index::query_knn(
            &conn,
            super::vector_index::Domain::Symbol,
            query,
            k,
        )?)
    }

    pub(crate) fn open_connection(&self) -> anyhow::Result<Connection> {
        let conn = db::open_rw(&self.db_path)?;
        migrations::apply_code_index_migrations(&conn)?;
        Ok(conn)
    }

    pub(crate) fn open_read_only(&self) -> anyhow::Result<db::RoConn<'_>> {
        Ok(db::open_cached_ro(&self.ro_conn, &self.db_path)?)
    }

    pub(crate) fn delete_removed_files(
        tx: &Connection,
        removed_files: &[String],
    ) -> anyhow::Result<()> {
        if removed_files.is_empty() {
            return Ok(());
        }
        let mut del_symbols = tx.prepare_cached("DELETE FROM symbols WHERE file_path = ?1")?;
        let mut del_deps = tx.prepare_cached(
            "DELETE FROM dependency_edges WHERE source_file = ?1 OR target_file = ?1",
        )?;
        let mut del_reach =
            tx.prepare_cached("DELETE FROM reachability_edges WHERE source_file = ?1")?;
        let mut del_files = tx.prepare_cached("DELETE FROM files WHERE file_path = ?1")?;
        for file_path in removed_files {
            super::symbol_refs::delete_for_file(tx, file_path)?;
            Self::delete_symbol_vectors_for_file(tx, file_path)?;
            del_symbols.execute([file_path])?;
            del_deps.execute([file_path])?;
            del_reach.execute([file_path])?;
            del_files.execute([file_path])?;
        }
        Ok(())
    }

    pub(crate) fn touch_files(
        tx: &Connection,
        touched_files: &[FileFingerprint],
    ) -> anyhow::Result<()> {
        if touched_files.is_empty() {
            return Ok(());
        }
        let mut stmt = tx.prepare_cached(
            "UPDATE files SET language = ?1, size_bytes = ?2, modified_ns = ?3, content_hash = ?4 WHERE file_path = ?5",
        )?;
        for file in touched_files {
            stmt.execute(params![
                file.language.as_str(),
                to_i64_u64(file.size_bytes)?,
                to_i64_u64(file.modified_ns)?,
                file.content_hash,
                file.file_path
            ])?;
        }
        Ok(())
    }

    pub(crate) fn replace_file(tx: &Connection, file: &IndexedFileUpdate) -> anyhow::Result<()> {
        Self::replace_file_with_mode(tx, file, false)
    }

    fn replace_file_with_mode(
        tx: &Connection,
        file: &IndexedFileUpdate,
        cold: bool,
    ) -> anyhow::Result<()> {
        if !cold {
            Self::delete_symbol_vectors_for_file(tx, &file.file_path)?;
            tx.prepare_cached("DELETE FROM symbols WHERE file_path = ?1")?
                .execute([&file.file_path])?;
        }
        Self::write_file_fingerprint(tx, file)?;
        let mut seen_ids = FxHashSet::default();
        for symbol in &file.symbols {
            if seen_ids.insert(&symbol.id) {
                Self::insert_symbol(tx, symbol, cold)?;
            }
        }
        Ok(())
    }

    fn write_file_fingerprint(tx: &Connection, file: &IndexedFileUpdate) -> anyhow::Result<()> {
        tx.prepare_cached(
            "INSERT INTO files (file_path, language, size_bytes, modified_ns, content_hash) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(file_path) DO UPDATE SET language=excluded.language, size_bytes=excluded.size_bytes, modified_ns=excluded.modified_ns, content_hash=excluded.content_hash",
        )?
        .execute(params![
            file.file_path,
            file.language.as_str(),
            to_i64_u64(file.size_bytes)?,
            to_i64_u64(file.modified_ns)?,
            file.content_hash
        ])?;
        Ok(())
    }

    fn file_symbols_equal(tx: &Connection, file: &IndexedFileUpdate) -> anyhow::Result<bool> {
        let mut stmt = tx.prepare_cached(
            "SELECT id, language, extraction_tier, kind, qualified_name, name, signature, summary,
                    start_line, end_line, start_byte, end_byte, source_hash
               FROM symbols WHERE file_path=?1 ORDER BY row_id",
        )?;
        let mut rows = stmt.query([&file.file_path])?;
        let mut seen = FxHashSet::default();
        for symbol in file.symbols.iter().filter(|symbol| seen.insert(&symbol.id)) {
            let Some(row) = rows.next()? else {
                return Ok(false);
            };
            for (column, expected) in [
                (0, symbol.id.as_str()),
                (1, symbol.language.as_str()),
                (2, symbol.extraction_tier.as_str()),
                (3, symbol.kind.as_str()),
                (4, &symbol.qualified_name),
                (5, &symbol.name),
                (6, &symbol.signature),
                (7, &symbol.summary),
                (12, &symbol.source_hash),
            ] {
                if row.get_ref(column)?.as_str()? != expected {
                    return Ok(false);
                }
            }
            if row.get::<_, u32>(8)? != symbol.start_line
                || row.get::<_, u32>(9)? != symbol.end_line
                || row.get::<_, i64>(10)? != to_i64_usize(symbol.start_byte)?
                || row.get::<_, i64>(11)? != to_i64_usize(symbol.end_byte)?
            {
                return Ok(false);
            }
        }
        Ok(rows.next()?.is_none())
    }

    fn delete_symbol_vectors_for_file(tx: &Connection, file_path: &str) -> anyhow::Result<()> {
        let mut ids = tx.prepare_cached("SELECT row_id FROM symbols WHERE file_path = ?1")?;
        let mut delete =
            tx.prepare_cached("DELETE FROM vec_symbol_embeddings WHERE symbol_rowid = ?1")?;
        for id in ids.query_map([file_path], |row| row.get::<_, i64>(0))? {
            delete.execute([id?])?;
        }
        Ok(())
    }

    fn insert_symbol(tx: &Connection, symbol: &StoredSymbol, cold: bool) -> anyhow::Result<()> {
        tx.prepare_cached(
            r#"
            INSERT INTO symbols (
                id, file_path, language, extraction_tier, kind, qualified_name, name, signature,
                summary, start_line, end_line, start_byte, end_byte, source_hash, file_size_bytes
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
        "#,
        )?
        .execute(params![
            symbol.id,
            symbol.file_path,
            symbol.language.as_str(),
            symbol.extraction_tier.as_str(),
            symbol.kind.as_str(),
            symbol.qualified_name,
            symbol.name,
            symbol.signature,
            symbol.summary,
            symbol.start_line,
            symbol.end_line,
            to_i64_usize(symbol.start_byte)?,
            to_i64_usize(symbol.end_byte)?,
            symbol.source_hash,
            to_i64_u64(symbol.file_size_bytes)?
        ])?;
        if cold {
            tx.prepare_cached("INSERT INTO cold_fts VALUES(last_insert_rowid(), ?1, ?2, ?3)")?
                .execute(params![
                    fts_name_terms(&symbol.name).as_ref(),
                    fts_name_terms(&symbol.qualified_name).as_ref(),
                    symbol.source_text
                ])?;
            return Ok(());
        }
        tx.prepare_cached(
            "INSERT INTO symbol_fts(rowid, name, qualified_name, signature, summary, file_path, source_text)
             VALUES (last_insert_rowid(), ?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![
            fts_name_terms(&symbol.name).as_ref(),
            fts_name_terms(&symbol.qualified_name).as_ref(),
            symbol.signature,
            symbol.summary,
            symbol.file_path,
            symbol.source_text,
        ])?;
        Ok(())
    }

    pub(crate) fn file_count_with(&self, conn: &Connection) -> anyhow::Result<usize> {
        let count = conn.query_row("SELECT COUNT(*) FROM files", [], |row| row.get::<_, i64>(0))?;
        Ok(count as usize)
    }

    pub(crate) fn symbol_count_with(&self, conn: &Connection) -> anyhow::Result<usize> {
        let count = conn.query_row("SELECT COUNT(*) FROM symbols", [], |row| {
            row.get::<_, i64>(0)
        })?;
        Ok(count as usize)
    }

    pub(crate) fn languages_with(
        &self,
        conn: &Connection,
    ) -> anyhow::Result<BTreeMap<String, usize>> {
        let mut stmt = conn.prepare_cached(
            "SELECT language, COUNT(*) AS count FROM files GROUP BY language ORDER BY language",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut languages = BTreeMap::new();
        for row in rows {
            let (language, count) = row?;
            languages.insert(language, count as usize);
        }
        Ok(languages)
    }
}

fn read_fingerprint(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileFingerprint> {
    Ok(FileFingerprint {
        file_path: row.get(0)?,
        language: symslice_core::LanguageId::intern(&row.get::<_, String>(1)?),
        size_bytes: row.get::<_, i64>(2)? as u64,
        modified_ns: row.get::<_, i64>(3)? as u64,
        content_hash: row.get(4)?,
    })
}

fn fts_name_terms(name: &str) -> std::borrow::Cow<'_, str> {
    let mut expanded = None;
    for word in name.split(|ch: char| !ch.is_alphanumeric()) {
        let bytes = word.as_bytes();
        let mut start = 0;
        for (i, pair) in bytes.windows(2).enumerate() {
            let [left, right] = [pair[0], pair[1]];
            if !left.is_ascii_alphanumeric() || !right.is_ascii_alphanumeric() {
                continue;
            }
            let acronym = bytes.get(i + 2).is_some_and(u8::is_ascii_lowercase);
            let boundary = left.is_ascii_digit() != right.is_ascii_digit()
                || right.is_ascii_uppercase() && (left.is_ascii_lowercase() || acronym);
            if boundary {
                let output = expanded.get_or_insert_with(|| name.to_owned());
                output.push(' ');
                output.push_str(&word[start..i + 1]);
                start = i + 1;
            }
        }
        if start > 0 {
            let output = expanded.as_mut().expect("a split word starts an expansion");
            output.push(' ');
            output.push_str(&word[start..]);
        }
    }
    expanded.map_or_else(|| std::borrow::Cow::Borrowed(name), std::borrow::Cow::Owned)
}

struct ColdSchema {
    indexes: Vec<String>,
    fts: String,
    trigger: String,
}

impl ColdSchema {
    fn prepare(conn: &Connection) -> anyhow::Result<Self> {
        conn.execute_batch(
            "PRAGMA synchronous=OFF;
             PRAGMA journal_mode=OFF;
             PRAGMA foreign_keys=OFF;
             PRAGMA cache_size=-131072;
             PRAGMA temp_store=FILE;
             PRAGMA temp.cache_size=-8192;
             CREATE TEMP TABLE cold_fts(row_id INTEGER PRIMARY KEY, name TEXT, qualified_name TEXT, source_text TEXT);",
        )?;
        let fts = conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE name='symbol_fts'",
            [],
            |row| row.get(0),
        )?;
        let trigger = conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE name='symbols_ad'",
            [],
            |row| row.get(0),
        )?;
        let definitions = conn
            .prepare(
                "SELECT name,sql FROM sqlite_schema WHERE type='index' AND name GLOB 'idx_*' ORDER BY name",
            )?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        conn.execute_batch("DROP TRIGGER symbols_ad; DROP TABLE symbol_fts;")?;
        let mut indexes = Vec::new();
        for (name, ddl) in definitions {
            conn.execute_batch(&format!("DROP INDEX \"{name}\""))?;
            if name != "idx_dispatch_inputs_name" {
                indexes.push(ddl);
            }
        }
        Ok(Self {
            indexes,
            fts,
            trigger,
        })
    }

    fn restore(self, conn: &Connection) -> anyhow::Result<()> {
        conn.pragma_update(None, "threads", 2)?;
        tracing::debug_span!("index_build_secondary").in_scope(|| -> anyhow::Result<()> {
            for ddl in self.indexes {
                conn.execute_batch(&ddl)?;
            }
            Ok(())
        })?;
        tracing::debug_span!("index_build_fts").in_scope(|| -> anyhow::Result<()> {
            conn.execute_batch(&self.fts)?;
            conn.execute_batch(
                "INSERT INTO symbol_fts(rowid, name, qualified_name, signature, summary, file_path, source_text)
                 SELECT c.row_id,c.name,c.qualified_name,s.signature,s.summary,s.file_path,c.source_text
                 FROM cold_fts c JOIN symbols s USING(row_id) ORDER BY c.row_id;",
            )?;
            conn.execute_batch(&self.trigger)?;
            Ok(())
        })
    }
}

/// The transaction-bound sink for reconciled files.
pub struct IndexWrite {
    conn: Connection,
    has_futures: Cell<bool>,
    keep_generation: Cell<bool>,
    cold: bool,
    bulk_vectors: RefCell<Option<super::vector_index::ColdSymbolVectors>>,
}

impl IndexWrite {
    pub fn flush_cold_batch(&self) -> anyhow::Result<()> {
        if self.cold {
            self.conn.execute_batch("COMMIT; BEGIN IMMEDIATE")?;
        }
        Ok(())
    }

    pub fn keep_generation(&self) {
        self.keep_generation.set(true);
    }

    pub fn remove_files(&self, files: &[String]) -> anyhow::Result<()> {
        IndexStore::delete_removed_files(&self.conn, files)
    }

    pub fn touch_file(&self, file: &FileFingerprint) -> anyhow::Result<()> {
        IndexStore::touch_files(&self.conn, std::slice::from_ref(file))
    }

    pub fn update_file(
        &self,
        file: &IndexedFileUpdate,
        reachability: &[StructuralEdge],
        references: &[StoredReference],
    ) -> anyhow::Result<()> {
        self.update_file_with_reuse(file, reachability, references, false)?;
        Ok(())
    }

    /// Keep row IDs, body postings and embeddings when the symbol facts are identical.
    pub fn update_file_with_reuse(
        &self,
        file: &IndexedFileUpdate,
        reachability: &[StructuralEdge],
        references: &[StoredReference],
        reuse: bool,
    ) -> anyhow::Result<bool> {
        let preserved = !self.cold && reuse && IndexStore::file_symbols_equal(&self.conn, file)?;
        if preserved {
            IndexStore::write_file_fingerprint(&self.conn, file)?;
            self.conn.prepare_cached("UPDATE symbols SET file_size_bytes=?1 WHERE file_path=?2 AND file_size_bytes!=?1")?
                .execute(params![to_i64_u64(file.size_bytes)?, file.file_path])?;
        } else {
            IndexStore::replace_file_with_mode(&self.conn, file, self.cold)?;
        }
        super::symbol_refs::replace_for_file(&self.conn, &file.file_path, references)?;
        if self.cold {
            super::reachability_edges::insert_edges_for_file(
                &self.conn,
                &file.file_path,
                reachability,
            )?;
        } else {
            super::reachability_edges::replace_edges_for_file(
                &self.conn,
                &file.file_path,
                reachability,
            )?;
        }
        Ok(preserved)
    }

    pub fn reset_symbol_embeddings(&self, model: &str) -> anyhow::Result<()> {
        self.conn.execute("DELETE FROM vec_symbol_embeddings", [])?;
        self.set_meta("embedding_model", model)
    }

    pub fn add_vectors(
        &self,
        vectors: &[super::vector_index::OwnedVectorRow],
    ) -> anyhow::Result<()> {
        IndexStore::upsert_symbol_vectors(&self.conn, vectors)
    }

    /// Generated vectors for freshly inserted symbols, in one pass per file.
    pub fn add_new_vectors(
        &self,
        vectors: &[super::vector_index::OwnedVectorRow],
    ) -> anyhow::Result<()> {
        if let Some(bulk) = self.bulk_vectors.borrow_mut().as_mut() {
            return bulk.append(&self.conn, vectors);
        }
        self.add_vectors(vectors)
    }

    pub fn replace_imports(
        &self,
        path: &str,
        edges: &[(String, String, FactQuality)],
    ) -> anyhow::Result<()> {
        self.conn
            .prepare_cached("DELETE FROM dependency_edges WHERE source_file = ?1")?
            .execute([path])?;
        self.add_imports(edges)
    }

    /// Record the file each import specifier of `path` resolved to.
    pub fn replace_import_targets(
        &self,
        path: &str,
        targets: &[(String, String)],
    ) -> anyhow::Result<()> {
        super::symbol_refs::replace_import_targets(&self.conn, path, targets)
    }

    pub fn allow_future_import_targets(&self) -> anyhow::Result<()> {
        self.conn.pragma_update(None, "defer_foreign_keys", true)?;
        self.has_futures.set(true);
        Ok(())
    }

    pub fn mark_dispatch_changes(&self, path: &str) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR IGNORE INTO changed_dispatch_names SELECT name FROM dispatch_inputs
             WHERE file_id = (SELECT id FROM dispatch_files WHERE file_path = ?1)",
            )?
            .execute([path])?;
        Ok(())
    }

    pub fn begin_dispatch_updates(&self) -> anyhow::Result<()> {
        self.conn.execute_batch(
            "CREATE TEMP TABLE changed_dispatch_names(name TEXT PRIMARY KEY) WITHOUT ROWID;
             DELETE FROM dispatch_roots WHERE NOT EXISTS (SELECT 1 FROM dispatch_inputs);",
        )?;
        Ok(())
    }

    pub fn replace_dispatch_inputs(
        &self,
        file: &IndexedFileUpdate,
        mentions: &[String],
    ) -> anyhow::Result<()> {
        let mut incoming = FxHashMap::<&str, (bool, bool)>::default();
        let mut ids = FxHashSet::default();
        for symbol in &file.symbols {
            if ids.insert(&symbol.id)
                && matches!(
                    symbol.kind.as_str(),
                    "function" | "method" | "class" | "struct" | "trait" | "enum"
                )
                && symbol.name.chars().nth(2).is_some()
            {
                incoming.entry(&symbol.name).or_default().0 = true;
            }
        }
        for name in mentions {
            incoming.entry(name).or_default().1 = true;
        }
        let created: Option<i64> = self
            .conn
            .prepare_cached(
                "INSERT OR IGNORE INTO dispatch_files(file_path) VALUES (?1) RETURNING id",
            )?
            .query_row([&file.file_path], |row| row.get(0))
            .optional()?;
        let mut dirty = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO changed_dispatch_names VALUES (?1)")?;
        let mut upsert = self.conn.prepare_cached(
            "INSERT INTO dispatch_inputs(file_id,name,defines,mentions) VALUES (?1,?2,?3,?4)
             ON CONFLICT(file_id,name) DO UPDATE SET defines=excluded.defines, mentions=excluded.mentions",
        )?;
        let id = if let Some(id) = created {
            id
        } else {
            let id: i64 = self
                .conn
                .prepare_cached("SELECT id FROM dispatch_files WHERE file_path=?1")?
                .query_row([&file.file_path], |row| row.get(0))?;
            let mut select = self.conn.prepare_cached(
                "SELECT name,defines,mentions FROM dispatch_inputs WHERE file_id=?1",
            )?;
            let previous = select
                .query_map([id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        (row.get::<_, bool>(1)?, row.get::<_, bool>(2)?),
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut delete = self
                .conn
                .prepare_cached("DELETE FROM dispatch_inputs WHERE file_id=?1 AND name=?2")?;
            for (name, old) in previous {
                match incoming.remove(name.as_str()) {
                    Some(new) if new == old => continue,
                    Some((defines, mentions)) => {
                        upsert.execute(params![id, name, defines, mentions])?;
                    }
                    None => {
                        delete.execute(params![id, name])?;
                    }
                }
                dirty.execute([name])?;
            }
            id
        };
        for (name, (defines, mentions)) in incoming {
            upsert.execute(params![id, name, defines, mentions])?;
            dirty.execute([name])?;
        }
        Ok(())
    }

    pub fn finish_dispatch_updates(&self) -> anyhow::Result<()> {
        if self.cold {
            self.conn
                .execute_batch("CREATE INDEX idx_dispatch_inputs_name ON dispatch_inputs(name)")?;
        }
        self.conn.execute_batch(
            "DELETE FROM dispatch_roots WHERE symbol_name IN (SELECT name FROM changed_dispatch_names);
             WITH totals AS (
                 SELECT c.name, SUM(i.mentions) AS mentions
                 FROM changed_dispatch_names c JOIN dispatch_inputs i ON i.name = c.name
                 GROUP BY c.name
             )
             INSERT INTO dispatch_roots(file_path,symbol_name,strength)
             SELECT f.file_path,i.name,CASE WHEN t.mentions - i.mentions >= 2 THEN 'strong' ELSE 'weak' END
             FROM totals t JOIN dispatch_inputs i ON i.name = t.name
             JOIN dispatch_files f ON f.id = i.file_id
             WHERE i.defines AND t.mentions > i.mentions;",
        )?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            [key, value],
        )?;
        Ok(())
    }

    fn add_imports(&self, dep_edges: &[(String, String, FactQuality)]) -> anyhow::Result<()> {
        let mut ins = self.conn.prepare_cached(
            "INSERT INTO dependency_edges (source_file, target_file, import_fact_quality) VALUES (?1, ?2, ?3)
             ON CONFLICT(source_file, target_file) DO UPDATE SET import_fact_quality = excluded.import_fact_quality",
        )?;
        for (source, target, quality) in dep_edges {
            ins.execute(params![source, target, quality.as_str()])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod writer_tests {
    use super::*;

    #[test]
    fn indexed_name_terms_keep_originals_and_split_acronyms_and_digits() {
        assert_eq!(fts_name_terms("HTTP2Client"), "HTTP2Client HTTP 2 Client");
        assert_eq!(
            fts_name_terms("test_httpClient"),
            "test_httpClient http Client"
        );
        assert_eq!(fts_name_terms("rust::plain"), "rust::plain");
    }

    #[test]
    fn initial_schema_does_not_make_an_index_ready() {
        let folder = tempfile::tempdir().unwrap();
        let db_path = folder.path().join("project/index.sqlite3");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let blank = db::open_rw(&db_path).unwrap();
        assert!(
            IndexStore::open_existing(db_path.clone())
                .unwrap()
                .is_none()
        );
        drop(blank);
        let store = IndexStore::open(db_path.clone()).unwrap();
        assert!(
            IndexStore::open_existing(db_path.clone())
                .unwrap()
                .is_none()
        );
        store
            .apply_code_index("project", folder.path(), "test", 0, &[], &[], &[], &[])
            .unwrap();
        assert!(IndexStore::open_existing(db_path).unwrap().is_some());
    }

    #[test]
    fn contention_can_cancel_before_opening_database() {
        let parent = tempfile::tempdir().unwrap();
        let db_path = parent.path().join("project/index.sqlite3");
        let guard = IndexStore::lock_writer(&db_path, &|| Ok(())).unwrap();
        let attempts = Cell::new(0);
        let error = IndexStore::lock_writer(&db_path, &|| {
            attempts.set(attempts.get() + 1);
            anyhow::ensure!(attempts.get() == 1, "injected cancellation");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "injected cancellation");
        assert!(!db_path.exists());
        drop(guard);
    }

    #[test]
    fn dependency_target_foreign_key_has_an_index_after_migration() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("index.sqlite3");
        IndexStore::open(path.clone()).unwrap();
        let conn = db::open_rw(&path).unwrap();
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT source_file FROM dependency_edges WHERE target_file=?1",
                ["target.ts"],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("USING INDEX idx_dependency_edges_target"),
            "{plan}"
        );
    }

    #[test]
    fn cold_writer_can_checkpoint_after_inventory_reads() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("index.sqlite3");
        let store = IndexStore::open(path.clone()).unwrap();
        store.file_fingerprints().unwrap();
        store
            .apply_code_index("project", folder.path(), "test", 1, &[], &[], &[], &[])
            .unwrap();
        assert_eq!(
            fs::metadata(path.with_extension("sqlite3-wal")).map_or(0, |m| m.len()),
            0
        );
    }

    #[test]
    fn competing_writers_commit_distinct_generations_and_keep_lock_inode() {
        let scope = tempfile::tempdir().unwrap();
        let db_path = scope.path().join("project/index.sqlite3");
        let guard = IndexStore::lock_writer(&db_path, &|| Ok(())).unwrap();
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .open(scope.path().join("project.writer.lock"))
            .unwrap();
        assert!(other.try_lock().is_err());
        drop(guard);
        assert!(other.try_lock().is_ok());
        drop(other);
        let store = IndexStore::open(db_path).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            for _ in 0..2 {
                threads.spawn(|| {
                    barrier.wait();
                    store
                        .apply_code_index("project", scope.path(), "test", 1, &[], &[], &[], &[])
                        .unwrap();
                });
            }
        });
        assert_eq!(store.current_index_version().unwrap(), 2);
        let failed = store.write_index("project", scope.path(), "test", 0, "", &mut |writer| {
            writer.set_meta("index_failures", "should roll back")?;
            anyhow::bail!("injected error before commit");
        });
        assert!(failed.is_err());
        assert!(store.get_meta("index_failures").unwrap().is_none());
        assert_eq!(store.current_index_version().unwrap(), 2);
    }
}
