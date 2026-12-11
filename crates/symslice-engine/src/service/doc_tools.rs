use symslice_retrieval::sections::is_doc_file;
use symslice_storage::storage::doc_index::{DocFileUpdate, DocStore, RetrievedSection};
use symslice_storage::storage::vector_index::OwnedVectorRow;
use tracing::info;

use super::CodeService;
use super::args::*;
use super::helpers::*;
use crate::{indexing::doc_index as ingest, repo_id::normalize_repo_id, savings::MetaBuilder};
use serde_json::{Value, json};

impl CodeService {
    pub(crate) fn do_index_local(
        &self,
        root: &std::path::Path,
        reextract: bool,
    ) -> anyhow::Result<DocIndexResult> {
        let mut embed_warning = None;
        let summary = ingest::index_local_docs_with_section_vectors(
            self.config.doc_db_path(&normalize_repo_id(root)),
            root,
            reextract,
            |_source_id, updated_files| match self.section_vectors_for_updates(updated_files) {
                Ok(rows) => Ok(rows),
                Err(message) => {
                    embed_warning = Some(message);
                    Ok(Vec::new())
                }
            },
        )?;
        if let Some(message) = embed_warning {
            tracing::warn!(repo = %summary.repo, error = %message, "section embedding skipped");
        }
        Ok(DocIndexResult {
            repo: summary.repo,
            indexed_at: summary.indexed_at,
            file_count: summary.file_count,
            section_count: summary.section_count,
        })
    }

    fn section_vectors_for_updates(
        &self,
        updated_files: &[DocFileUpdate],
    ) -> Result<Vec<OwnedVectorRow>, String> {
        let chunks: Vec<(String, String)> = updated_files
            .iter()
            .flat_map(|file| {
                file.sections.iter().map(|section| {
                    let content = file
                        .source
                        .get(section.start_byte..section.end_byte)
                        .unwrap_or("");
                    (
                        section.id.clone(),
                        symslice_retrieval::embedder::section_chunk_text(
                            &section.heading,
                            &section.heading_path,
                            &section.summary,
                            content,
                        ),
                    )
                })
            })
            .collect();
        self.encode_chunks(chunks)
    }

    pub(super) fn get_section(&self, args: GetSectionArgs) -> anyhow::Result<Value> {
        let Some(section_id) = args.section_id.or(args.id) else {
            return self.error_response(
                &MetaBuilder::new(0),
                ToolError {
                    category: ToolErrorCategory::InvalidArgument,
                    code: "INVALID_ID",
                    message: "Missing section identifier.".to_string(),
                    detail: json!({ "source_id": args.source_id }),
                },
            );
        };
        let store = match self.ensure_doc_store(&args.source_id, args.repo_path.as_deref()) {
            Ok(store) => store,
            Err(error) => return self.error_response(&MetaBuilder::new(0), error),
        };
        let raw_bytes = store.section_file_size(&section_id)?.unwrap_or(0);
        let timer = MetaBuilder::new(raw_bytes);

        match self.retrieve_section(&store, &section_id, args.verify, 0) {
            Ok(result) => self.success_response(&timer, serde_json::to_value(result)?),
            Err(error) => self.error_response(&timer, error),
        }
    }

    pub(super) fn retrieve_section(
        &self,
        store: &DocStore,
        section_id: &str,
        verify: bool,
        context: usize,
    ) -> Result<RetrievedSection, ToolError> {
        let record = match store.section_record(section_id) {
            Ok(Some(r)) => r,
            Ok(None) => {
                return Err(ToolError::new(
                    ToolErrorCategory::NotFound,
                    "NOT_FOUND",
                    format!("Section '{section_id}' not found in index."),
                    json!({ "id": section_id }),
                ));
            }
            Err(error) => return Err(index_error(error)),
        };
        let (source, _) =
            symslice_storage::source_file::read_source(&record.root_path, &record.file_path)
                .map_err(|error| super::code_tools::source_read_error(&record.file_path, error))?;
        let hash = blake3::hash(source.as_bytes());
        crate::rpc::record_reply_source(
            &record.root_path,
            &record.file_path,
            source.as_bytes(),
            Some(hash),
        );
        let drift = hash.to_hex().as_str() != record.file_hash;
        let raw_span_matches = source
            .get(record.start_byte..record.end_byte)
            .is_some_and(|body| {
                blake3::hash(body.as_bytes()).to_hex().as_str() == record.content_hash
            });
        let stale_section = || {
            ToolError::new(
                ToolErrorCategory::Transient,
                "STALE_ID",
                format!("Section '{section_id}' could not be located in the live file."),
                json!({ "id": section_id }),
            )
        };
        let (view, start_byte, end_byte, start_line, end_line, heading, level) =
            if drift || !raw_span_matches {
                let (view, sections) =
                    symslice_retrieval::sections::extract_section_view(&record.file_path, source);
                let live = sections
                    .into_iter()
                    .find(|section| section.id == section_id)
                    .ok_or_else(stale_section)?;
                (
                    view,
                    live.start_byte,
                    live.end_byte,
                    live.start_line,
                    live.end_line,
                    live.heading,
                    live.level,
                )
            } else {
                (
                    source,
                    record.start_byte,
                    record.end_byte,
                    record.start_line,
                    record.end_line,
                    record.heading,
                    record.level,
                )
            };
        let body = view.get(start_byte..end_byte).ok_or_else(stale_section)?;
        let content_hash = blake3::hash(body.as_bytes()).to_hex().to_string();
        let (line, end_line, content) = if context > 0 {
            super::helpers::expand_context(&view, start_line, end_line, context)
        } else {
            (start_line, end_line, body.to_owned())
        };
        Ok(RetrievedSection {
            id: record.id,
            heading,
            file: record.file_path,
            level,
            line,
            end_line,
            content,
            hash_verified: verify.then(|| content_hash == record.content_hash),
            content_hash,
            source_drift: drift.then_some(true),
            content_truncated: None,
        })
    }

    /// Spawn a background worker that runs `do_index_local` for stale docs.
    /// Mirrors `kick_off_reindex` on the code side so read-path handlers
    /// never block on doc re-ingestion. Read tools keep serving the prior
    /// index snapshot while the worker refreshes it; the envelope carries
    /// a `STALE_DATA_WARNING` via `freshness::annotate` so callers know.
    fn kick_off_doc_reindex(&self, repo: &str, repo_id: String, root: std::path::PathBuf) {
        // Re-use the shared reindex_states tracker so `STALE_DATA_WARNING`
        // annotations and freshness gates match the code-side behavior.
        // Track against the repo_id with an empty files_in_flight — we do
        // not walk the doc tree here to collect specific paths (doc sets
        // are small enough that per-file churn isn't useful telemetry).
        if self
            .reindex_states
            .try_mark_reindex_start(&repo_id, &[])
            .is_err()
        {
            return;
        }
        if let Some(arc) = self.shared_handle() {
            info!(repo = %repo, "spawning background auto-reindex for stale doc source");
            let states = self.reindex_states.clone();
            std::thread::spawn(move || match arc.do_index_local(&root, false) {
                Ok(_) => states.mark_reindex_done(&repo_id),
                Err(error) => {
                    tracing::warn!(
                        repo = %repo_id,
                        error = %error,
                        "background doc reindex failed"
                    );
                    states.mark_reindex_failed(&repo_id, &format!("{error:#}"));
                }
            });
        } else {
            info!(repo = %repo, "auto-reindexing stale doc source (synchronous fallback)");
            match self.do_index_local(&root, false) {
                Ok(_) => self.reindex_states.mark_reindex_done(&repo_id),
                Err(error) => {
                    tracing::warn!(
                        repo = %repo_id,
                        error = %error,
                        "synchronous doc reindex failed"
                    );
                    self.reindex_states
                        .mark_reindex_failed(&repo_id, &format!("{error:#}"));
                }
            }
        }
    }

    pub(crate) fn ensure_doc_store(
        &self,
        repo: &str,
        repo_path: Option<&str>,
    ) -> Result<DocStore, ToolError> {
        match self.open_doc_store(repo) {
            Ok(store) => {
                if let Ok(root) = store.root_path()
                    && root.is_dir()
                    && (!store
                        .has_embedding_model(symslice_retrieval::embedder::EMBEDDING_MODEL)
                        .map_err(index_error)?
                        || store.is_stale(&root, is_doc_file).unwrap_or(false))
                {
                    let repo_id = normalize_repo_id(&root);
                    self.kick_off_doc_reindex(repo, repo_id, root);
                }
                Ok(store)
            }
            Err(err) if err.code == "NOT_INDEXED" => {
                if let Some(path_str) = repo_path {
                    let root = canonicalize_root(path_str).map_err(|e| ToolError {
                        category: ToolErrorCategory::InvalidArgument,
                        code: "INVALID_REPO",
                        message: e.to_string(),
                        detail: json!({ "path": path_str }),
                    })?;
                    info!(
                        repo = %repo,
                        root = %root.display(),
                        "auto-indexing docs source from path"
                    );
                    self.do_index_local(&root, false).map_err(|e| ToolError {
                        category: ToolErrorCategory::Internal,
                        code: "INDEX_ERROR",
                        message: format!("Auto-indexing failed: {e:#}"),
                        detail: json!({ "source_id": repo }),
                    })?;
                    self.open_doc_store(&normalize_repo_id(&root))
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn open_doc_store(&self, repo: &str) -> Result<DocStore, ToolError> {
        let db_path = self.config.doc_db_path(repo);
        DocStore::open_existing(db_path)
            .map_err(index_error)?
            .ok_or_else(|| ToolError {
                category: ToolErrorCategory::InvalidArgument,
                code: "NOT_INDEXED",
                message: format!("Doc source '{repo}' has not been indexed."),
                detail: json!({ "source_id": repo }),
            })
    }
}

#[cfg(test)]
mod live_section_tests {
    use super::*;

    #[test]
    fn live_html_section_uses_the_converted_texts_offsets() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let doc = root.join("guide.html");
        std::fs::write(&doc, "<h1>Usage</h1><p>old body</p>").unwrap();
        let path = root.join("docs/index.sqlite3");
        crate::indexing::doc_index::index_local_docs(path.clone(), &root).unwrap();
        let store = DocStore::open(path).unwrap();
        let record = store.all_sections().unwrap().remove(0);
        std::fs::write(
            &doc,
            "<h1>Preface</h1><p>other</p><h1>Usage</h1><p>current body</p>",
        )
        .unwrap();
        let service = CodeService::new(crate::config::AppConfig::new(root.join("index"))).unwrap();
        let section = service
            .retrieve_section(&store, &record.id, false, 0)
            .unwrap();
        assert_eq!(section.source_drift, Some(true));
        assert!(section.line > record.start_line);
        assert!(
            section.content.contains("current body"),
            "{}",
            section.content
        );
    }
}
