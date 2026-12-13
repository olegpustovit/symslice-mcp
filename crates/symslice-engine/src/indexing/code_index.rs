//! Reconcile the code index against a workspace and publish one generation.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::UNIX_EPOCH;

use anyhow::Context;
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use symslice_core::pipeline::{FileFingerprint, IndexedFileUpdate};
use symslice_core::{StoredReference, StructuralEdge, symbols::FactQuality};
use symslice_language_support::{LanguageRegistry, dep_graph};
use symslice_retrieval::embedder::{EmbedderSlot, symbol_chunk_text};
use symslice_storage::source_file::{MAX_SOURCE_BYTES, read_source, relative_path};
use symslice_storage::storage::{ColdIndex, IndexStore, IndexWrite, vector_index::OwnedVectorRow};

use super::ingest_diagnostics::{IngestDiagnostics, PayloadCounts};
use crate::{
    config::{AppConfig, GITIGNORE_WARNING_FILE_THRESHOLD},
    indexing::Indexer,
    repo_id::normalize_repo_id,
};

#[derive(Debug, Clone)]
pub struct IndexWarning {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct CodeIndexSummary {
    pub repo: String,
    pub indexed_at: String,
    pub file_count: usize,
    pub symbol_count: usize,
    pub languages: BTreeMap<String, usize>,
    pub languages_without_import_extractor: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct IngestDelta {
    pub files_reindexed: usize,
    pub files_removed: usize,
    pub symbols_extracted: usize,
}

#[derive(Debug, Clone)]
pub struct CodeIndexOutcome {
    pub summary: CodeIndexSummary,
    pub warnings: Vec<IndexWarning>,
    pub delta: IngestDelta,
}

// There is one queued batch, one batch being written and one being parsed.
// Each file may contribute at most 4 MiB each of symbol and graph data.
const BATCH_FILES: usize = 8;
const BATCH_SOURCE_BYTES: u64 = 2 * MAX_SOURCE_BYTES;
const MAX_INDEX_PAYLOAD: usize = 4 * 1024 * 1024;

pub fn index_workspace(
    config: &AppConfig,
    root: &Path,
    indexer: &Arc<Indexer>,
) -> anyhow::Result<CodeIndexOutcome> {
    reconcile(
        config,
        root,
        indexer,
        None,
        false,
        None,
        &crate::rpc::check_cancelled,
    )
}

#[derive(Debug, Clone)]
pub struct DeltaReindexStats {
    pub files_processed: usize,
    pub files_removed: usize,
    pub symbols_extracted: usize,
}

/// Reconcile a batch of reported paths against the current workspace policy.
pub fn reindex_files(
    config: &AppConfig,
    root: &Path,
    _repo: &str,
    _store: &IndexStore,
    indexer: &Arc<Indexer>,
    changed_paths: &[PathBuf],
) -> anyhow::Result<DeltaReindexStats> {
    static MODEL: EmbedderSlot = EmbedderSlot::new();
    let outcome = reconcile(
        config,
        root,
        indexer,
        Some(&MODEL),
        false,
        Some(changed_paths),
        &crate::rpc::check_cancelled,
    )?;
    Ok(DeltaReindexStats {
        files_processed: outcome.delta.files_reindexed,
        files_removed: outcome.delta.files_removed,
        symbols_extracted: outcome.delta.symbols_extracted,
    })
}

type VectorBuilder<'a> =
    dyn FnMut(&str, &[IndexedFileUpdate]) -> anyhow::Result<Vec<OwnedVectorRow>> + 'a;

/// Reconcile with a caller-provided vector builder, invoked per bounded batch.
pub fn index_workspace_with_symbol_vectors<F>(
    config: &AppConfig,
    root: &Path,
    indexer: &Arc<Indexer>,
    mut build_symbol_vectors: F,
) -> anyhow::Result<CodeIndexOutcome>
where
    F: FnMut(&str, &[IndexedFileUpdate]) -> anyhow::Result<Vec<OwnedVectorRow>>,
{
    let checkpoint = crate::rpc::check_cancelled;
    let target = IndexTarget::claim(config, root, &checkpoint)?;
    reconcile_with(
        config,
        target,
        indexer,
        None,
        Some(&mut build_symbol_vectors),
        None,
        &checkpoint,
    )
}

/// The lock is acquired before checking whether an initial build is needed,
/// so several processes sharing an index publish one initial generation.
pub(crate) fn build_if_missing(
    config: &AppConfig,
    root: &Path,
    indexer: &Indexer,
    embedder: &EmbedderSlot,
) -> anyhow::Result<()> {
    let checkpoint = crate::rpc::check_cancelled;
    let target = IndexTarget::claim(config, root, &checkpoint)?;
    if IndexStore::open_existing(target.db_path.clone())?.is_none() {
        reconcile_with(
            config,
            target,
            indexer,
            Some(embedder),
            None,
            None,
            &checkpoint,
        )?;
    }
    Ok(())
}

struct IndexTarget {
    db_path: PathBuf,
    root: PathBuf,
    repo: String,
    _guard: std::fs::File,
    reextract: bool,
    watching: bool,
}

impl IndexTarget {
    fn claim(
        config: &AppConfig,
        root: &Path,
        checkpoint: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        checkpoint()?;
        let root = root.canonicalize().context("canonicalize workspace root")?;
        anyhow::ensure!(
            root.is_dir() && root.to_str().is_some(),
            "workspace root must be a UTF-8 directory: {}",
            root.display()
        );
        let repo = normalize_repo_id(&root);
        let db_path = config.repo_db_path(&repo);
        let guard = IndexStore::lock_writer(&db_path, checkpoint)?;
        anyhow::ensure!(
            root.canonicalize()? == root && root.is_dir(),
            "workspace changed identity while waiting to index"
        );
        Ok(Self {
            db_path,
            root,
            repo,
            _guard: guard,
            reextract: false,
            watching: false,
        })
    }
}

#[tracing::instrument(level = "info", name = "ingest", skip_all, fields(root = %root.display()))]
pub(crate) fn reconcile(
    config: &AppConfig,
    root: &Path,
    indexer: &Indexer,
    embedder: Option<&EmbedderSlot>,
    reextract: bool,
    changed: Option<&[PathBuf]>,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<CodeIndexOutcome> {
    let mut target = IndexTarget::claim(config, root, checkpoint)?;
    target.reextract = reextract;
    reconcile_with(config, target, indexer, embedder, None, changed, checkpoint)
}

pub(crate) fn reconcile_watched(
    config: &AppConfig,
    root: &Path,
    indexer: &Indexer,
    embedder: &EmbedderSlot,
    changed: Option<&[PathBuf]>,
    claim_checkpoint: &dyn Fn() -> anyhow::Result<()>,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<CodeIndexOutcome> {
    let mut target = IndexTarget::claim(config, root, claim_checkpoint)?;
    target.watching = true;
    reconcile_with(
        config,
        target,
        indexer,
        Some(embedder),
        None,
        changed,
        checkpoint,
    )
}

/// Compare the published source inventory with live paths before a one-shot query.
pub(crate) fn changed_workspace_paths(
    config: &AppConfig,
    root: &Path,
    indexer: &Indexer,
    store: &IndexStore,
    paths: &mut Vec<String>,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let indexed_at = symslice_core::timestamp::parse_rfc3339(&store.indexed_at()?)
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos() as u64);
    let mut existing = store.file_fingerprints()?;
    let rejected: BTreeSet<String> = store
        .get_meta("unsupported_encoding")?
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default();
    let registry = indexer.registry_for(root);
    visit_candidates(
        root,
        config,
        &registry,
        checkpoint,
        &mut BTreeSet::new(),
        &mut |file| {
            let changed = match existing.remove(&file.relative) {
                Some(old) if file.size == old.size_bytes && file.modified_ns == old.modified_ns => {
                    // Hash when an edit may have preserved mtime and size.
                    (file.modified_ns.is_multiple_of(1_000_000_000)
                        || file.changed_ns != file.modified_ns
                        || file.changed_ns > indexed_at)
                        && !read_source(root, &file.relative).is_ok_and(|(source, _)| {
                            blake3::hash(source.as_bytes()).to_hex().as_str() == old.content_hash
                        })
                }
                Some(_) => true,
                None => {
                    !rejected.contains(&file.relative)
                        || !read_source(root, &file.relative)
                            .is_err_and(|error| error.kind() == ErrorKind::InvalidData)
                }
            };
            if changed {
                paths.push(file.relative);
            }
        },
    )?;
    paths.extend(existing.into_keys());
    Ok(())
}

#[tracing::instrument(level = "debug", name = "index_reconcile", skip_all)]
fn reconcile_with(
    config: &AppConfig,
    target: IndexTarget,
    indexer: &Indexer,
    embedder: Option<&EmbedderSlot>,
    mut builder: Option<&mut VectorBuilder<'_>>,
    changed: Option<&[PathBuf]>,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<CodeIndexOutcome> {
    let embedder = embedder.filter(|_| config.code_vectors);
    let IndexTarget {
        db_path,
        root,
        repo,
        _guard,
        reextract,
        watching,
    } = target;
    let (cold, store) = if db_path.exists() {
        (None, IndexStore::open(db_path)?)
    } else {
        let (build, store) = ColdIndex::start(db_path)?;
        (Some(build), store)
    };
    let registry = indexer.registry_for(&root);
    let stamp = indexer.version_stamp();
    let model = symslice_retrieval::embedder::EMBEDDING_MODEL;
    let model_changed = store.get_meta("embedding_model")?.as_deref() != Some(model);
    let invalidate = reextract || model_changed || store.stored_extractor_version()? != stamp;
    let retry = store
        .get_meta("index_failures")?
        .is_some_and(|failures| !failures.is_empty());
    let saved_resolution = store.get_meta("import_resolution_inputs")?;
    let candidate_edits = changed
        .filter(|_| !invalidate && !retry)
        .and_then(|paths| indexed_edits(&root, paths, &store));
    let mut resolution = None;
    let edits = if let Some(edits) = candidate_edits {
        let info = if watching {
            saved_resolution
                .as_deref()
                .and_then(|saved| serde_json::from_str(saved).ok())
        } else {
            None
        };
        let info = match info {
            Some(info) => info,
            None => resolution_inputs(
                &root,
                &mut store.all_file_paths()?.iter().map(String::as_str),
            ),
        };
        let same =
            store.get_meta("import_resolution_hash")?.as_deref() == Some(&resolution_hash(&info)?);
        resolution = same.then_some(info);
        same.then_some(edits)
    } else {
        None
    };
    let selective = edits.is_some();
    let mut unsupported_encoding = Vec::new();
    let mut rejected: BTreeSet<String> = store
        .get_meta("unsupported_encoding")?
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default();
    let (inventory, known, existing) = if let Some(files) = edits {
        let mut existing = FxHashMap::default();
        for file in &files {
            if let Some(previous) = store.file_fingerprint(&file.relative)? {
                existing.insert(file.relative.clone(), previous);
            }
        }
        (
            Inventory {
                files,
                warnings: Vec::new(),
                skipped: store
                    .get_meta("search_skipped_paths")?
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or_default(),
            },
            store
                .all_file_paths()?
                .into_iter()
                .collect::<FxHashSet<_>>(),
            existing,
        )
    } else {
        let mut inventory = walk_candidates(&root, config, &registry, checkpoint)?;
        inventory.files.retain(|file| {
            if rejected.contains(&file.relative)
                && read_source(&root, &file.relative)
                    .is_err_and(|error| error.kind() == ErrorKind::InvalidData)
            {
                unsupported_encoding.push(file.relative.clone());
                return false;
            }
            true
        });
        let known = inventory
            .files
            .iter()
            .map(|file| file.relative.clone())
            .collect();
        (inventory, known, store.file_fingerprints()?)
    };
    checkpoint()?;
    let resolution = resolution.unwrap_or_else(|| {
        resolution_inputs(
            &root,
            &mut inventory.files.iter().map(|file| file.relative.as_str()),
        )
    });
    let resolution_json = serde_json::to_string(&resolution)?;
    let resolution_hash = blake3::hash(resolution_json.as_bytes())
        .to_hex()
        .to_string();
    let configuration_changed =
        store.get_meta("import_resolution_hash")?.as_deref() != Some(&resolution_hash);
    let (aliases, workspace_crates) = resolution;
    let mut warnings = inventory.warnings;
    let mut skipped = inventory.skipped;
    let mut known_vec: Vec<_> = known.iter().cloned().collect();
    known_vec.sort_unstable();
    let mut removed: Vec<_> = existing
        .keys()
        .filter(|path| !known.contains(*path))
        .cloned()
        .collect();
    let diagnostics = IngestDiagnostics::from_env();
    let resolve_all = invalidate
        || configuration_changed
        || !removed.is_empty()
        || (!selective && known.iter().any(|path| !existing.contains_key(path)));
    let scan_all = changed.is_none()
        || resolve_all
        || retry
        || changed
            .unwrap_or_default()
            .iter()
            .any(|path| requires_full_reconcile(path));
    let graph = ImportContext {
        diagnostics,
        known,
        known_vec,
        aliases: aliases.into_iter().collect(),
        workspace_crates: workspace_crates.into_iter().collect(),
    };
    let mut candidates = inventory.files;
    let missing = if embedder.is_some() || builder.is_some() {
        if selective {
            let paths: Vec<_> = candidates
                .iter()
                .map(|file| file.relative.as_str())
                .collect();
            store.paths_missing_vectors(&paths)?
        } else {
            store.files_missing_vectors()?
        }
    } else {
        FxHashSet::default()
    };
    if !selective && !scan_all {
        candidates.retain(|file| {
            missing.contains(&file.relative)
                || changed
                    .unwrap_or_default()
                    .iter()
                    .any(|path| root.join(&file.relative).starts_with(path))
        });
    }
    if selective {
        for file in &candidates {
            skipped.remove(&file.relative);
            rejected.remove(&file.relative);
        }
    } else {
        rejected.clear();
    }
    let mut counts = PayloadCounts {
        candidate_files: candidates.len(),
        input_bytes: candidates.iter().map(|file| file.size).sum(),
        ..Default::default()
    };
    diagnostics.record("extraction_start", None, counts);

    let indexed_at = symslice_core::timestamp::now_rfc3339();
    let mut files_reindexed = 0;
    let mut failures = Vec::new();
    let mut embedding_failure = None;
    diagnostics.record("store_start", None, counts);
    let transaction = tracing::debug_span!("index_transaction").entered();
    let mut write = |writer: &IndexWrite| {
        if model_changed {
            writer.reset_symbol_embeddings(model)?;
        }
        writer.begin_dispatch_updates()?;
        for path in &removed {
            writer.mark_dispatch_changes(path)?;
        }
        writer.remove_files(&removed)?;
        if !selective {
            writer.allow_future_import_targets()?;
        }
        std::thread::scope(|scope| -> anyhow::Result<()> {
            let (send, receive) = mpsc::sync_channel(1);
            let worker = std::thread::Builder::new()
                .name("symslice-extract".into())
                .spawn_scoped(scope, || {
                    let mut remaining = candidates.as_slice();
                    while !remaining.is_empty() {
                        let mut bytes: u64 = 0;
                        let count = remaining
                            .iter()
                            .take(BATCH_FILES)
                            .take_while(|file| {
                                bytes = bytes.saturating_add(file.size);
                                bytes <= BATCH_SOURCE_BYTES
                            })
                            .count()
                            .max(1);
                        let (batch, rest) = remaining.split_at(count);
                        remaining = rest;
                        let parsed: Vec<_> = batch
                            .par_iter()
                            .map(|file| {
                                let previous = (!invalidate)
                                    .then(|| existing.get(&file.relative))
                                    .flatten();
                                let parsed = process_file(
                                    &root,
                                    file,
                                    previous,
                                    missing.contains(&file.relative),
                                    resolve_all,
                                    &registry,
                                    &graph,
                                );
                                (file.relative.as_str(), parsed)
                            })
                            .collect();
                        if send.send(parsed).is_err() {
                            break;
                        }
                    }
                    drop(send);
                })?;
            // Drop the receiver before joining even if a SQLite write fails.
            let written = (|| -> anyhow::Result<()> {
                for (n, batch) in receive.into_iter().enumerate() {
                    checkpoint()?;
                    let mut embeds = Vec::new();
                    let write = tracing::debug_span!("index_write").entered();
                    for (candidate, entry) in batch {
                        checkpoint()?;
                        let entry = match entry {
                            Ok(file) => file,
                            Err(error)
                                if error
                                    .downcast_ref::<std::io::Error>()
                                    .is_some_and(|io| io.kind() == ErrorKind::InvalidData) =>
                            {
                                if existing.contains_key(candidate) {
                                    let path = candidate.to_owned();
                                    writer.mark_dispatch_changes(&path)?;
                                    writer.remove_files(std::slice::from_ref(&path))?;
                                    removed.push(path);
                                }
                                unsupported_encoding.push(candidate.to_owned());
                                continue;
                            }
                            Err(error) => {
                                skipped.insert(candidate.to_owned());
                                failures.push(format!("{error:#}"));
                                continue;
                            }
                        };
                        let path = &entry.fingerprint.file_path;
                        if entry.touched && !entry.changed {
                            writer.touch_file(&entry.fingerprint)?;
                        }
                        if let Some(update) = entry.update {
                            let mut preserved = false;
                            if entry.changed {
                                preserved = writer.update_file_with_reuse(
                                    &update,
                                    &entry.reachability,
                                    &entry.references,
                                    !invalidate && existing.contains_key(path),
                                )?;
                                if let Some(mentions) = entry.dispatch_mentions {
                                    writer.replace_dispatch_inputs(&update, &mentions)?;
                                }
                                files_reindexed += 1;
                                counts.symbols += update.symbols.len();
                                if diagnostics.0 {
                                    counts.add(update.size_bytes as usize, &update.symbols);
                                }
                            }
                            if builder.is_some()
                                || embedder.is_some() && (!preserved || missing.contains(path))
                            {
                                embeds.push(update);
                            }
                        }
                        if let Some(edges) = entry.imports {
                            writer.replace_imports(path, &edges)?;
                            writer.replace_import_targets(path, &entry.import_targets)?;
                        }
                    }
                    drop(write);
                    if !embeds.is_empty() {
                        diagnostics.record("vectors_start", None, counts);
                        if let Some(builder) = builder.as_deref_mut() {
                            writer.add_vectors(&builder(&repo, &embeds)?)?;
                        } else if let Some(embedder) = embedder {
                            embedding_failure =
                                write_symbol_vectors(writer, embedder, &embeds, checkpoint)?
                                    .or(embedding_failure.take());
                        }
                        diagnostics.record("vectors_end", None, counts);
                    }
                    if (n + 1) % 128 == 0 {
                        writer.flush_cold_batch()?;
                    }
                }
                Ok(())
            })();
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("index extraction worker panicked"))?;
            written
        })?;
        diagnostics.record("extraction_end", None, counts);
        diagnostics.record("dispatch_roots_start", None, counts);
        tracing::debug_span!("index_dispatch_cache")
            .in_scope(|| writer.finish_dispatch_updates())?;
        diagnostics.record("dispatch_roots_end", None, counts);
        if scan_all {
            let names =
                symslice_language_support::packages::extract_package_names(&root.to_string_lossy());
            writer.set_meta("package_names", &serde_json::to_string(&names)?)?;
        }
        rejected.extend(unsupported_encoding.iter().cloned());
        writer.set_meta("unsupported_encoding", &serde_json::to_string(&rejected)?)?;
        skipped.extend(unsupported_encoding.iter().cloned());
        writer.set_meta("search_skipped_paths", &serde_json::to_string(&skipped)?)?;
        if failures.is_empty() {
            writer.set_meta("import_resolution_hash", &resolution_hash)?;
            if saved_resolution.as_deref() != Some(&resolution_json) {
                writer.set_meta("import_resolution_inputs", &resolution_json)?;
            }
        }
        checkpoint()?;
        writer.set_meta("index_failures", &failures.join("\n"))?;
        if watching
            && files_reindexed == 0
            && removed.is_empty()
            && !invalidate
            && !configuration_changed
            && !retry
            && failures.is_empty()
            && missing.is_empty()
        {
            writer.keep_generation();
        }
        Ok(failures.is_empty())
    };
    if cold.is_some() {
        store.write_cold_index(&repo, &root, &indexed_at, &stamp, &mut write)?;
    } else {
        store.write_index(&repo, &root, &indexed_at, 0, &stamp, &mut write)?;
    }
    drop(transaction);
    diagnostics.record("store_end", None, counts);

    let metadata = store.repo_metadata()?;
    if let Some(build) = cold {
        checkpoint()?;
        build.publish(store)?;
    }
    if metadata.file_count >= GITIGNORE_WARNING_FILE_THRESHOLD && !root.join(".gitignore").exists()
    {
        warnings.push(IndexWarning {
            code: "NO_GITIGNORE",
            message: format!("No .gitignore found at project root and {} files were indexed. Consider excluding generated or vendored files.", metadata.file_count),
        });
    }
    if !unsupported_encoding.is_empty() {
        warnings.push(IndexWarning {
            code: "INDEX_FILES_SKIPPED",
            message: format!(
                "Skipped {} non-UTF-8 source files. {}",
                unsupported_encoding.len(),
                unsupported_encoding
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        });
    }
    if !failures.is_empty() {
        warnings.push(IndexWarning {
            code: "INDEX_FILES_FAILED",
            message: format!(
                "{} source files failed to index. Previous facts were retained where available. {}",
                failures.len(),
                failures
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        });
    }
    if let Some(message) = embedding_failure {
        warnings.push(IndexWarning {
            code: "SEMANTIC_EMBED_SKIPPED",
            message,
        });
    }
    let languages_without_import_extractor = metadata
        .languages
        .keys()
        .filter(|language| {
            !symslice_language_support::imports_orchestration::supports_import_extraction(language)
        })
        .cloned()
        .collect();
    Ok(CodeIndexOutcome {
        summary: CodeIndexSummary {
            repo,
            indexed_at,
            file_count: metadata.file_count,
            symbol_count: metadata.symbol_count,
            languages: metadata.languages,
            languages_without_import_extractor,
        },
        warnings,
        delta: IngestDelta {
            files_reindexed,
            files_removed: removed.len(),
            symbols_extracted: counts.symbols,
        },
    })
}

struct Candidate {
    relative: String,
    size: u64,
    modified_ns: u64,
    changed_ns: u64,
}

fn modified_ns(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos() as u64)
}

#[cfg(unix)]
fn changed_ns(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    (metadata.ctime().max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.ctime_nsec().max(0) as u64)
}

#[cfg(not(unix))]
fn changed_ns(metadata: &std::fs::Metadata) -> u64 {
    modified_ns(metadata)
}

struct Inventory {
    files: Vec<Candidate>,
    warnings: Vec<IndexWarning>,
    skipped: BTreeSet<String>,
}

pub(crate) fn is_workspace_path(root: &Path, path: &Path, storage: &Path) -> bool {
    if path.starts_with(storage) {
        return false;
    }
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    relative == Path::new(".git/info/exclude")
        || !relative.components().any(|component| {
            symslice_storage::db::SKIP_DIRS
                .iter()
                .any(|name| component.as_os_str() == *name)
        })
}

fn requires_full_reconcile(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(
            ".gitignore"
                | ".ignore"
                | "exclude"
                | "tsconfig.json"
                | "jsconfig.json"
                | "Cargo.toml"
                | "go.mod"
                | "package.json"
                | "pyproject.toml"
        )
    ) || path.extension().is_some_and(|ext| ext == "csproj")
        || path.file_name().is_some_and(|name| name == "setup.cfg")
}

pub(crate) fn cli_refresh_batch_size(root: &Path, paths: &[PathBuf], store: &IndexStore) -> usize {
    if indexed_edits(root, paths, store).is_some() {
        paths.len().min(16)
    } else {
        paths.len()
    }
}

fn indexed_edits(root: &Path, paths: &[PathBuf], store: &IndexStore) -> Option<Vec<Candidate>> {
    paths
        .iter()
        .map(|path| {
            let relative = relative_path(root, path).ok()?;
            if requires_full_reconcile(path) || !store.file_exists(&relative).ok()? {
                return None;
            }
            let metadata = path.symlink_metadata().ok()?;
            let size = metadata.len();
            let name = path.file_name()?.to_str()?;
            (metadata.is_file() && !skip_source(root, &relative, path, name, size)).then(|| {
                Candidate {
                    relative,
                    size,
                    modified_ns: modified_ns(&metadata),
                    changed_ns: changed_ns(&metadata),
                }
            })
        })
        .collect()
}

fn walk_candidates(
    root: &Path,
    config: &AppConfig,
    registry: &LanguageRegistry,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Inventory> {
    let mut files = Vec::new();
    let mut skipped = BTreeSet::new();
    visit_candidates(
        root,
        config,
        registry,
        checkpoint,
        &mut skipped,
        &mut |file| files.push(file),
    )?;
    let warnings = (!skipped.is_empty())
        .then(|| IndexWarning {
            code: "INDEX_FILES_SKIPPED",
            message: format!(
                "Skipped {} generated, oversized or unrepresentable source files. {}",
                skipped.len(),
                skipped
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })
        .into_iter()
        .collect();
    Ok(Inventory {
        files,
        warnings,
        skipped,
    })
}

#[tracing::instrument(level = "debug", name = "index_walk", skip_all)]
fn visit_candidates(
    root: &Path,
    config: &AppConfig,
    registry: &LanguageRegistry,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
    skipped: &mut BTreeSet<String>,
    visit: &mut dyn FnMut(Candidate),
) -> anyhow::Result<()> {
    let storage = config
        .index_root()
        .canonicalize()
        .unwrap_or_else(|_| config.index_root().to_owned());
    let nested_storage = storage.starts_with(root);
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .follow_links(false)
        // A rejected directory prunes its descendants, so check only the current name.
        .filter_entry(move |entry| {
            entry.depth() == 0
                || !(nested_storage && entry.path().starts_with(&storage)
                    || symslice_storage::db::SKIP_DIRS
                        .iter()
                        .any(|name| entry.file_name() == *name))
        })
        .build();
    for result in walker {
        checkpoint()?;
        let entry = result.context("incomplete code index walk")?;
        if let Some(error) = entry.error() {
            anyhow::bail!(
                "incomplete ignore rules for {}: {error}",
                entry.path().display()
            );
        }
        let path = entry.path();
        if !entry.file_type().is_some_and(|kind| kind.is_file())
            || registry.for_path(path).is_none()
        {
            continue;
        }
        let relative = match relative_path(root, path) {
            Ok(path) => path,
            Err(error) => {
                skipped.insert(format!("{} ({error})", path.display()));
                continue;
            }
        };
        // If stat fails, keep the candidate so a read failure retains its old row.
        let metadata = entry.metadata().ok();
        let size = metadata.as_ref().map_or(0, std::fs::Metadata::len);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if skip_source(root, &relative, path, name, size) {
            skipped.insert(relative);
        } else {
            visit(Candidate {
                relative,
                size,
                modified_ns: metadata.as_ref().map_or(0, modified_ns),
                changed_ns: metadata.as_ref().map_or(0, changed_ns),
            });
        }
    }
    Ok(())
}

fn skip_source(root: &Path, relative: &str, path: &Path, name: &str, size: u64) -> bool {
    let extension = path.extension().and_then(|ext| ext.to_str());
    size > MAX_SOURCE_BYTES
        || name.contains(".min.")
        || matches!(
            name,
            "package-lock.json"
                | "composer.lock"
                | "Cargo.lock"
                | "bun.lock"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "uv.lock"
                | "Pipfile.lock"
        )
        || size > 128 * 1024 && matches!(extension, Some("json" | "yaml" | "yml"))
        || size > 256 * 1024
            && path.components().any(|component| {
                matches!(
                    component.as_os_str().to_str(),
                    Some("fixtures" | "testdata")
                )
            })
        || size > 512 * 1024
            && extension == Some("go")
            && read_source(root, relative).is_ok_and(|(source, _)| {
                source.lines().take(6).any(|line| {
                    line.starts_with("// Code generated ") && line.ends_with(" DO NOT EDIT.")
                })
            })
}

type ResolutionInputs = (BTreeMap<String, Vec<String>>, BTreeMap<String, String>);

fn resolution_inputs(root: &Path, sources: &mut dyn Iterator<Item = &str>) -> ResolutionInputs {
    let aliases = symslice_language_support::builtin_registry()
        .get(symslice_language_support::TYPESCRIPT)
        .map(|language| language.path_aliases(root))
        .unwrap_or_default();
    let workspace_crates =
        symslice_language_support::packages::workspace_crates_from_source_paths(root, sources);
    (
        aliases.into_iter().collect(),
        workspace_crates.into_iter().collect(),
    )
}

fn resolution_hash(inputs: &ResolutionInputs) -> anyhow::Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(inputs)?)
        .to_hex()
        .to_string())
}

struct ImportContext {
    diagnostics: IngestDiagnostics,
    known: FxHashSet<String>,
    known_vec: Vec<String>,
    aliases: FxHashMap<String, Vec<String>>,
    workspace_crates: FxHashMap<String, String>,
}

type DependencyEdge = (String, String, FactQuality);

struct ParsedFile {
    fingerprint: FileFingerprint,
    touched: bool,
    changed: bool,
    update: Option<IndexedFileUpdate>,
    imports: Option<Vec<DependencyEdge>>,
    /// The file each import specifier resolved to, written with `imports`.
    import_targets: Vec<(String, String)>,
    reachability: Vec<StructuralEdge>,
    references: Vec<StoredReference>,
    dispatch_mentions: Option<Vec<String>>,
}

#[tracing::instrument(level = "debug", name = "index_parse_file", skip_all)]
fn process_file(
    root: &Path,
    file: &Candidate,
    previous: Option<&FileFingerprint>,
    missing_vectors: bool,
    resolve_all: bool,
    registry: &LanguageRegistry,
    graph: &ImportContext,
) -> anyhow::Result<ParsedFile> {
    let path = &file.relative;
    let (source, metadata) = tracing::debug_span!("index_read")
        .in_scope(|| read_source(root, path))
        .with_context(|| format!("read {path}"))?;
    let language = registry
        .for_path(Path::new(path))
        .with_context(|| format!("identify {path}"))?;
    let fingerprint = FileFingerprint {
        file_path: path.clone(),
        language: language.id(),
        size_bytes: source.len() as u64,
        modified_ns: modified_ns(&metadata),
        content_hash: blake3::hash(source.as_bytes()).to_hex().to_string(),
    };
    let changed = previous.is_none_or(|old| {
        old.content_hash != fingerprint.content_hash || old.language != fingerprint.language
    });
    let touched = previous.is_some_and(|old| {
        old.modified_ns != fingerprint.modified_ns || old.size_bytes != fingerprint.size_bytes
    });
    let mut measured = PayloadCounts {
        source_bytes: source.len(),
        ..Default::default()
    };
    let mut update = None;
    let mut reachability = Vec::new();
    let mut references = Vec::new();
    // Parsed once: reference records bind imported names with the same edges.
    let file_imports = (changed || resolve_all).then(|| dep_graph::file_imports(path, &source));
    if changed || missing_vectors {
        graph
            .diagnostics
            .record("extract_file_start", Some(path), measured);
        let mut symbols = language
            .extract_symbols(path, &source)
            .with_context(|| format!("extract {path}"))?;
        symslice_core::disambiguate_ids(&mut symbols);
        measured.symbols = symbols.len();
        graph
            .diagnostics
            .record("extract_file_end", Some(path), measured);
        let payload = symbols
            .iter()
            .map(|symbol| {
                std::mem::size_of_val(symbol)
                    + symbol.id.capacity()
                    + symbol.file_path.capacity()
                    + symbol.qualified_name.capacity()
                    + symbol.name.capacity()
                    + symbol.signature.capacity()
                    + symbol.summary.capacity()
                    + symbol.source_text.capacity()
                    + symbol.source_hash.capacity()
            })
            .sum::<usize>();
        if payload > MAX_INDEX_PAYLOAD {
            return Err(std::io::Error::new(
                ErrorKind::FileTooLarge,
                "extracted symbol payload exceeds 4 MiB",
            ))
            .with_context(|| format!("extract {path}"));
        }
        if changed {
            graph
                .diagnostics
                .record("reachability_start", Some(path), measured);
            reachability = language.reachability_edges(&source, path);
            let edges = file_imports
                .as_ref()
                .map_or(&[][..], |(edges, _)| edges.as_slice());
            references =
                symslice_language_support::references::extract(language, &source, &symbols, edges);
            graph
                .diagnostics
                .record("reachability_end", Some(path), measured);
        }
        update = Some(IndexedFileUpdate {
            file_path: path.clone(),
            language: fingerprint.language,
            size_bytes: fingerprint.size_bytes,
            modified_ns: fingerprint.modified_ns,
            content_hash: fingerprint.content_hash.clone(),
            symbols,
        });
    }
    let mut import_targets = Vec::new();
    let imports = file_imports.map(|(edges, quality)| {
        graph
            .diagnostics
            .record("dependency_graph_start", Some(path), measured);
        let resolved = dep_graph::resolve_file_import_targets(
            path,
            &edges,
            quality,
            &graph.known,
            &graph.known_vec,
            (!graph.aliases.is_empty()).then_some(&graph.aliases),
            (!graph.workspace_crates.is_empty()).then_some(&graph.workspace_crates),
        );
        graph
            .diagnostics
            .record("dependency_graph_end", Some(path), measured);
        for (specifier, target, _) in &resolved {
            if !import_targets
                .iter()
                .any(|(known, _): &(String, String)| known == specifier)
            {
                import_targets.push((specifier.clone(), target.clone()));
            }
        }
        dep_graph::dedupe_preserve_quality(
            resolved
                .into_iter()
                .map(|(_, target, quality)| (path.clone(), target, quality))
                .collect(),
        )
    });
    let dispatch_mentions = (changed && !symslice_language_support::is_test_file(path))
        .then(|| super::dispatch_cache::mentions(&source));
    let edge_bytes = imports
        .iter()
        .flatten()
        .map(|(from, to, _)| {
            std::mem::size_of::<(String, String, FactQuality)>() + from.capacity() + to.capacity()
        })
        .sum::<usize>()
        + reachability
            .iter()
            .map(|edge| {
                std::mem::size_of::<StructuralEdge>()
                    + edge.source_file.capacity()
                    + edge.target_file.as_ref().map_or(0, String::capacity)
                    + edge.target_symbol.as_ref().map_or(0, String::capacity)
            })
            .sum::<usize>()
        + dispatch_mentions
            .iter()
            .flatten()
            .map(|name| size_of::<String>() + name.capacity())
            .sum::<usize>();
    anyhow::ensure!(
        edge_bytes <= MAX_INDEX_PAYLOAD,
        "extract {path}: graph payload exceeds 4 MiB"
    );
    Ok(ParsedFile {
        fingerprint,
        changed,
        touched,
        update,
        imports,
        import_targets,
        reachability,
        references,
        dispatch_mentions,
    })
}

fn write_symbol_vectors(
    writer: &IndexWrite,
    embedder: &EmbedderSlot,
    files: &[IndexedFileUpdate],
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Option<String>> {
    let mut ids = FxHashSet::default();
    let symbols: Vec<_> = files
        .iter()
        .flat_map(|file| &file.symbols)
        .filter(|symbol| ids.insert(&symbol.id))
        .collect();
    if symbols.is_empty() {
        return Ok(None);
    }
    let embedder = match embedder.get() {
        Ok(model) => model,
        Err(error) => return Ok(Some(error.to_owned())),
    };
    for batch in symbols.chunks(128) {
        let embedding = tracing::debug_span!("index_embed").entered();
        checkpoint()?;
        let texts: Vec<_> = batch
            .iter()
            .map(|symbol| {
                symbol_chunk_text(
                    symbol.kind.as_str(),
                    &symbol.name,
                    &symbol.signature,
                    &symbol.summary,
                    &symbol.source_text,
                )
            })
            .collect();
        let vectors = match embedder.encode(&texts) {
            Ok(vectors) if vectors.len() == batch.len() => vectors,
            Ok(_) => return Ok(Some("embedder returned incomplete coverage".to_owned())),
            Err(error) => return Ok(Some(error.to_string())),
        };
        let rows: Vec<_> = batch
            .iter()
            .zip(vectors)
            .map(|(symbol, embedding)| OwnedVectorRow {
                stable_id: symbol.id.clone(),
                embedding,
            })
            .collect();
        drop(embedding);
        tracing::debug_span!("index_write_vectors").in_scope(|| writer.add_new_vectors(&rows))?;
    }
    Ok(None)
}

#[cfg(test)]
#[path = "code_index_tests.rs"]
mod tests;
