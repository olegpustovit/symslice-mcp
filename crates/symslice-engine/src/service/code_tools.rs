use std::fs;

use serde_json::{Value, json};
use symslice_storage::source_file::read_source;
use tracing::info;

use super::args::*;
use super::helpers::{slice_file_lines, *};
use super::{CodeService, MAX_QUERY_LEN};
use symslice_language_support::imports_orchestration::language_for_path;

use symslice_storage::storage::{
    self, IndexStore, RetrievedSymbol, SearchSymbol, doc_index::DocStore,
};

use crate::{indexing::code_index, repo_id::normalize_repo_id, savings::MetaBuilder};

#[cfg(unix)]
pub(super) struct OpenCodeStore {
    path: std::path::PathBuf,
    identity: (u64, u64),
    store: IndexStore,
}

impl CodeService {
    pub(super) fn warm_workspace(&self, root: &std::path::Path) -> Result<(), ToolError> {
        let repo = normalize_repo_id(root);
        let config = self.config();
        let index_root = config.index_root();
        let unavailable = |message: String| {
            ToolError::new(
                ToolErrorCategory::Internal,
                "INDEX_UNAVAILABLE",
                format!(
                    "Index directory {} is unavailable: {message}",
                    index_root.display()
                ),
                json!({"path":index_root}),
            )
        };
        config
            .ensure_layout()
            .map_err(|error| unavailable(error.to_string()))?;
        if self.index_is_read_only(root) {
            return Err(unavailable("read-only permissions".to_owned()));
        }
        self.ensure_repo_store(&repo, Some(&root.to_string_lossy()))
            .map(|_| ())
            .map_err(|error| {
                if error.code == "INDEX_ERROR" {
                    unavailable(error.message)
                } else {
                    error
                }
            })
    }

    pub(super) fn index_is_read_only(&self, root: &std::path::Path) -> bool {
        let config = self.config();
        let index_root = config.index_root();
        let database = config.repo_db_path(&normalize_repo_id(root));
        [
            index_root,
            config.repos_dir().as_path(),
            database.parent().unwrap_or(index_root),
            &database,
        ]
        .iter()
        .any(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.permissions().readonly())
        }) || (database.is_file()
            && std::fs::OpenOptions::new()
                .write(true)
                .open(database)
                .is_err_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::ReadOnlyFilesystem
                    )
                }))
    }
    /// Index a local folder, returning warnings alongside the index result.
    pub(crate) fn do_index_folder_with_warnings(
        &self,
        root: &std::path::Path,
        reextract: bool,
    ) -> anyhow::Result<(IndexResult, Vec<Value>)> {
        let outcome = code_index::reconcile(
            &self.config,
            root,
            self.indexer(),
            Some(&self.embedder),
            reextract,
            None,
            &crate::rpc::check_cancelled,
        )?;
        let warnings = outcome
            .warnings
            .into_iter()
            .map(|warning| json!({ "code": warning.code, "message": warning.message }))
            .collect();

        Ok((
            IndexResult {
                repo: outcome.summary.repo,
                indexed_at: outcome.summary.indexed_at,
                file_count: outcome.summary.file_count,
                symbol_count: outcome.summary.symbol_count,
                languages: outcome.summary.languages,
                languages_without_import_extractor: outcome
                    .summary
                    .languages_without_import_extractor,
                files_reindexed: outcome.delta.files_reindexed,
                files_removed: outcome.delta.files_removed,
            },
            warnings,
        ))
    }

    pub(super) fn get_file_content(&self, args: FileContentArgs) -> anyhow::Result<Value> {
        let file_path = match args.file_path.or(args.path) {
            Some(p) => p,
            None => {
                return self.error_response(
                    &MetaBuilder::new(0),
                    ToolError {
                        category: ToolErrorCategory::InvalidArgument,
                        code: "INVALID_ID",
                        message: "Missing file_path parameter.".to_string(),
                        detail: json!({ "source_id": args.source_id }),
                    },
                );
            }
        };
        let store = match self.ensure_repo_store(&args.source_id, args.repo_path.as_deref()) {
            Ok(store) => store,
            Err(error) => return self.error_response(&MetaBuilder::new(0), error),
        };
        let root = store.root_path()?;
        let (content, _) = match read_source(&root, &file_path) {
            Ok(source) => source,
            Err(error) => {
                return self
                    .error_response(&MetaBuilder::new(0), source_read_error(&file_path, error));
            }
        };
        let raw_bytes = content.len() as u64;
        let timer = MetaBuilder::new(raw_bytes);
        let hash = blake3::hash(content.as_bytes());
        crate::rpc::record_reply_source(&root, &file_path, content.as_bytes(), Some(hash));
        let drift = store
            .file_content_hash(&file_path)?
            .is_some_and(|indexed| hash.to_hex().as_str() != indexed);
        let language = store
            .file_language(&file_path)?
            .filter(|l| l != "unknown")
            .unwrap_or_else(|| language_for_path(&file_path).to_string());
        let requested_start = args.start_line;
        let requested_end = args.end_line;
        let (line_count, start_line, end_line, body) =
            slice_file_lines(&content, args.start_line, args.end_line);
        let end_line_clamped = matches!(requested_end, Some(req) if req > end_line);
        let start_line_clamped = matches!(requested_start, Some(req) if req > start_line);
        let mut warnings: Vec<&'static str> = Vec::new();
        if drift {
            warnings.push("source_drift");
        }
        if start_line_clamped {
            warnings.push("start_line_clamped");
        }
        if end_line_clamped {
            warnings.push("end_line_clamped");
        }
        self.success_response(
            &timer,
            json!({
                "source_id": args.source_id,
                "file": file_path,
                "content": body,
                "source_drift": drift,
                "size_bytes": raw_bytes,
                "language": language,
                "start_line": start_line,
                "end_line": end_line,
                "start_line_clamped": start_line_clamped,
                "end_line_clamped": end_line_clamped,
                "line_count": line_count,
                "warnings": warnings,
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_search_ex(
        &self,
        store: &IndexStore,
        query: String,
        scope: Option<String>,
        exclude: &[String],
        kind: Option<String>,
        max_results: usize,
        name_only: bool,
        all_terms: bool,
    ) -> Result<Vec<SearchSymbol>, ToolError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let effective_query = &trimmed[..trimmed.floor_char_boundary(MAX_QUERY_LEN)];
        store
            .search_symbols_ex(
                effective_query,
                kind.as_deref(),
                scope.as_deref(),
                exclude,
                max_results,
                name_only,
                all_terms,
            )
            .map_err(index_error)
    }

    pub(super) fn checked_symbol_hit(
        &self,
        store: &IndexStore,
        source_id: &str,
        row: &SearchSymbol,
        want_body: bool,
        context: usize,
    ) -> Value {
        let live = want_body
            .then(|| self.retrieve_symbol(store, &row.id, false, context))
            .and_then(Result::ok);
        let mut hit = super::agent_v1::util::search_hit_symbol(
            source_id,
            row,
            live.as_ref().map(|symbol| symbol.source.as_str()),
        );
        if let Some(symbol) = live
            && symbol.source_drift == Some(true)
        {
            hit["line"] = json!(symbol.line);
            hit["source_drift"] = json!(true);
        }
        hit
    }

    pub(super) fn checked_section_hit(
        &self,
        store: &DocStore,
        source_id: &str,
        row: &storage::doc_index::SearchSection,
        want_body: bool,
        context: usize,
    ) -> Value {
        let live = want_body
            .then(|| self.retrieve_section(store, &row.id, false, context))
            .and_then(Result::ok);
        let mut hit = super::agent_v1::util::search_hit_section(
            source_id,
            row,
            live.as_ref().map(|section| section.content.as_str()),
        );
        if let Some(section) = live
            && section.source_drift == Some(true)
        {
            hit["line"] = json!(section.line);
            hit["source_drift"] = json!(true);
        }
        hit
    }

    pub(super) fn retrieve_symbol(
        &self,
        store: &IndexStore,
        symbol_id: &str,
        _verify: bool,
        context_lines: usize,
    ) -> Result<RetrievedSymbol, ToolError> {
        validate_id(symbol_id)?;
        let record = store
            .symbol_record(symbol_id)
            .map_err(index_error)?
            .ok_or_else(|| ToolError {
                category: ToolErrorCategory::NotFound,
                code: "NOT_FOUND",
                message: format!("Symbol '{symbol_id}' not found in index."),
                detail: json!({ "id": symbol_id }),
            })?;

        let freshness = tracing::debug_span!("query_freshness_file").entered();
        let (source, _) = read_source(&record.root_path, &record.file_path)
            .map_err(|error| source_read_error(&record.file_path, error))?;
        let file_hash = blake3::hash(source.as_bytes());
        crate::rpc::record_reply_source(
            &record.root_path,
            &record.file_path,
            source.as_bytes(),
            Some(file_hash),
        );
        let drift = file_hash.to_hex().as_str() != record.file_hash;
        drop(freshness);
        let stale_id = || {
            ToolError::new(
                ToolErrorCategory::Transient,
                "STALE_ID",
                format!(
                    "Symbol '{symbol_id}' could not be located in the live file. Retry after reindexing."
                ),
                json!({ "id": symbol_id, "file": record.file_path }),
            )
        };
        let (start_byte, end_byte, start_line, end_line) = if drift {
            let registry = self.indexer().registry_for(&record.root_path);
            let language = registry
                .for_path(std::path::Path::new(&record.file_path))
                .ok_or_else(stale_id)?;
            let mut live = language
                .extract_symbols(&record.file_path, &source)
                .map_err(index_error)?;
            symslice_core::disambiguate_ids(&mut live);
            let symbol = live
                .into_iter()
                .find(|symbol| symbol.id == symbol_id)
                .ok_or_else(stale_id)?;
            (
                symbol.start_byte,
                symbol.end_byte,
                symbol.start_line,
                symbol.end_line,
            )
        } else {
            (
                record.start_byte,
                record.end_byte,
                record.start_line,
                record.end_line,
            )
        };
        let body = source.get(start_byte..end_byte).ok_or_else(stale_id)?;
        let content_hash = blake3::hash(body.as_bytes()).to_hex().to_string();
        let (line, end_line, output_source) = if context_lines == 0 {
            (start_line, end_line, body.to_owned())
        } else {
            expand_context(&source, start_line, end_line, context_lines)
        };
        Ok(RetrievedSymbol {
            id: record.id,
            kind: record.kind,
            file: record.file_path,
            line,
            end_line,
            source: output_source,
            content_hash,
            file_hash: record.file_hash,
            file_size_bytes: record.file_size_bytes,
            source_drift: drift.then_some(true),
        })
    }

    pub(crate) fn wipe_indexes_for_repo(&self, repo: &str) -> anyhow::Result<()> {
        // Best-effort WAL checkpoint on every SQLite file under the repo and
        // doc dirs *before* deletion. Without it, a writer mid-checkpoint can
        // create a fresh `-wal`/`-shm` between our `read_dir` and the final
        // `rmdir`, surfacing as `Directory not empty` (Linux ENOTEMPTY).
        self.watchers.stop_watching(repo);
        #[cfg(unix)]
        self.code_store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let code_db = self.config.repo_db_path(repo);
        let _writer = IndexStore::lock_writer(&code_db, &crate::rpc::check_cancelled)?;
        if code_db.exists() {
            let _ = symslice_storage::db::wal_checkpoint_passive(&code_db);
        }
        let doc_db = self.config.doc_db_path(repo);
        let _docs_writer = IndexStore::lock_writer(&doc_db, &crate::rpc::check_cancelled)?;
        if doc_db.exists() {
            let _ = symslice_storage::db::wal_checkpoint_passive(&doc_db);
        }
        wipe_dir_with_retry(&self.config.repo_dir(repo), "code")?;
        wipe_dir_with_retry(&self.config.doc_dir(repo), "doc")?;
        Ok(())
    }

    #[tracing::instrument(level = "debug", name = "query_open", skip_all)]
    pub(crate) fn ensure_repo_store(
        &self,
        repo: &str,
        repo_path: Option<&str>,
    ) -> Result<IndexStore, ToolError> {
        match self.open_repo_store(repo) {
            Ok(store) => {
                if self.watch_workspace
                    && let Ok(root) = store.root_path()
                    && root.is_dir()
                {
                    let repo_id = normalize_repo_id(&root);
                    self.watchers.ensure_watching(
                        &repo_id,
                        root,
                        self.config.clone(),
                        self.indexer().clone(),
                        self.reindex_states.clone(),
                    );
                }
                Ok(store)
            }
            Err(err) if err.code == "NOT_INDEXED" => {
                // Try source resolution (name-only, owner/name, display_name)
                match self.resolve_source_id(repo) {
                    Ok(resolved) if resolved != repo => {
                        return self.ensure_repo_store(&resolved, None);
                    }
                    Err(resolve_err) if resolve_err.code == "AMBIGUOUS_SOURCE" => {
                        return Err(resolve_err);
                    }
                    _ => {}
                }

                if let Some(path_str) = repo_path {
                    let root = canonicalize_root(path_str).map_err(|e| ToolError {
                        category: ToolErrorCategory::InvalidArgument,
                        code: "INVALID_REPO",
                        message: e.to_string(),
                        detail: json!({ "path": path_str }),
                    })?;
                    if self.watch_workspace {
                        info!(repo = %repo, root = %root.display(), "auto-indexing code repo from path");
                    } else {
                        info!(target: "symslice_cli", "Building index for {}", root.display());
                    }
                    code_index::build_if_missing(
                        &self.config,
                        &root,
                        self.indexer(),
                        &self.embedder,
                    )
                    .map_err(|error| {
                        let busy = error.chain().any(|cause| {
                            let sqlite = cause.downcast_ref::<rusqlite::Error>();
                            matches!(sqlite, Some(rusqlite::Error::SqliteFailure(code, _)) if matches!(code.code,
                                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
                        });
                        ToolError::new(if busy { ToolErrorCategory::Transient } else { ToolErrorCategory::Internal },
                            if busy { "INDEX_BUSY" } else { "INDEX_ERROR" },
                            format!("Auto-indexing failed: {error:#}"), json!({ "source_id": repo }))
                    })?;
                    self.ensure_repo_store(&normalize_repo_id(&root), None)
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn open_repo_store(&self, repo: &str) -> Result<IndexStore, ToolError> {
        let db_path = self.config.repo_db_path(repo);
        self.cached_open_code_store(db_path)
            .map_err(index_error)?
            .ok_or_else(|| ToolError {
                category: ToolErrorCategory::InvalidArgument,
                code: "NOT_INDEXED",
                message: format!("Code source '{repo}' has not been indexed."),
                detail: json!({ "source_id": repo }),
            })
    }

    fn cached_open_code_store(
        &self,
        path: std::path::PathBuf,
    ) -> anyhow::Result<Option<IndexStore>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            if let Ok(metadata) = fs::metadata(&path) {
                let identity = (metadata.dev(), metadata.ino());
                let mut cache = self
                    .code_store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = cache.as_ref()
                    && entry.path == path
                    && entry.identity == identity
                {
                    return Ok(Some(entry.store.query_handle()));
                }
                let Some(store) = IndexStore::open_existing(path.clone())? else {
                    return Ok(None);
                };
                *cache = Some(OpenCodeStore {
                    path,
                    identity,
                    store: store.query_handle(),
                });
                return Ok(Some(store));
            }
        }
        IndexStore::open_existing(path)
    }

    /// Try to resolve a user-supplied source identifier to an indexed
    /// `source_id`. Supports:
    ///  - Exact match (returned as-is)
    ///  - Name-only match (e.g. "hello-world" -> "local/hello-world")
    ///  - owner/name match (e.g. "octocat/hello-world")
    ///  - display_name match
    ///
    /// Returns `Err` with an appropriate error if zero or multiple sources
    /// match (ambiguous).
    pub(crate) fn resolve_source_id(&self, query: &str) -> Result<String, ToolError> {
        // 1. Exact match
        if self.open_repo_store(query).is_ok() {
            return Ok(query.to_string());
        }

        // 2. Enumerate indexed repos and try fuzzy match
        let repos =
            storage::list_repo_summaries(&self.config.repos_dir()).map_err(|e| ToolError {
                category: ToolErrorCategory::InvalidArgument,
                code: "INTERNAL",
                message: format!("Failed to list repos: {e}"),
                detail: json!({}),
            })?;

        let query_lower = query.to_lowercase();
        let query_name = query.rsplit('/').next().unwrap_or(query).to_lowercase();

        let mut matches: Vec<String> = Vec::new();
        for m in &repos {
            let sid = &m.repo;
            let sid_lower = sid.to_lowercase();

            // Exact (case-insensitive)
            if sid_lower == query_lower {
                return Ok(sid.clone());
            }
            // Name portion: the part after the last '/'
            let sid_name = sid.rsplit('/').next().unwrap_or(sid).to_lowercase();
            // Direct name match
            if sid_name == query_name {
                matches.push(sid.clone());
                continue;
            }
            // Match with hash suffix stripped: "my-project-{8-char-hash}" matches "my-project"
            if sid_name.len() == query_name.len() + 9
                && sid_name.starts_with(&query_name)
                && sid_name.as_bytes()[query_name.len()] == b'-'
                && sid_name[query_name.len() + 1..]
                    .chars()
                    .all(|c| c.is_ascii_hexdigit())
            {
                matches.push(sid.clone());
            }
        }

        match matches.as_slice() {
            [] => Err(ToolError {
                category: ToolErrorCategory::InvalidArgument,
                code: "NOT_INDEXED",
                message: format!("Source '{query}' not found among indexed sources."),
                detail: json!({ "source_id": query }),
            }),
            [single] => Ok(single.clone()),
            _ => Err(ToolError {
                category: ToolErrorCategory::InvalidArgument,
                code: "AMBIGUOUS_SOURCE",
                message: format!(
                    "Source identifier '{query}' is ambiguous; matches: {}",
                    matches.join(", ")
                ),
                detail: json!({ "source_id": query, "matches": matches }),
            }),
        }
    }
}

/// Recursive remove with up to 5 retries against transient SQLite WAL/SHM
/// races: a writer checkpoint can create a `-wal`/`-shm` file between our
/// `read_dir` and the final `rmdir`, producing a spurious ENOTEMPTY. Each
/// retry sleeps 50 ms before re-attempting.
fn wipe_dir_with_retry(path: &std::path::Path, label: &'static str) -> anyhow::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut last_err = None;
    for _ in 0..5 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(_) if !path.exists() => return Ok(()), // raced to empty already.
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    Err(anyhow::Error::new(last_err.unwrap()).context(format!(
        "failed to remove {label} index at {}",
        path.display()
    )))
}

pub(super) fn source_read_error(path: &str, error: std::io::Error) -> ToolError {
    let (category, code) = match error.kind() {
        std::io::ErrorKind::NotFound => (ToolErrorCategory::NotFound, "NOT_FOUND"),
        std::io::ErrorKind::InvalidInput
        | std::io::ErrorKind::FileTooLarge
        | std::io::ErrorKind::InvalidData => (ToolErrorCategory::InvalidArgument, "READ_FAILED"),
        _ => (ToolErrorCategory::Transient, "READ_FAILED"),
    };
    ToolError::new(
        category,
        code,
        format!("Could not read '{path}': {error}"),
        json!({ "file": path }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::AppConfig, indexing::Indexer};
    use std::sync::Arc;

    #[test]
    fn live_symbol_moves_even_when_verify_is_false() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap().join("project");
        fs::create_dir(&root).unwrap();
        let file = root.join("a.ts");
        fs::write(
            &file,
            "export function source() { return 1; }
",
        )
        .unwrap();
        let config = AppConfig::new(folder.path().join("index"));
        let outcome =
            code_index::index_workspace(&config, &root, &Arc::new(Indexer::new())).unwrap();
        let store = IndexStore::open(config.repo_db_path(&outcome.summary.repo)).unwrap();
        let service = CodeService::new(config).unwrap();
        let id = store.symbol_id_at_location("a.ts", 1).unwrap().unwrap();
        fs::write(
            &file,
            "// inserted

export function source() { return 2; }
",
        )
        .unwrap();
        let live = service.retrieve_symbol(&store, &id, false, 0).unwrap();
        assert_eq!(live.line, 3);
        assert_eq!(live.source_drift, Some(true));
        assert!(live.source.contains("return 2"), "{}", live.source);
        let context = service.retrieve_symbol(&store, &id, false, 2).unwrap();
        assert!(context.source.contains("// inserted"));
        assert!(context.source.contains("return 2"));
    }
}
