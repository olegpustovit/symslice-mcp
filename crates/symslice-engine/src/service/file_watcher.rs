//! Reconcile changes reported by notify. A periodic full pass covers offline
//! edits and events the backend never delivers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecursiveMode, Watcher};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::config::AppConfig;
use crate::indexing::{Indexer, code_index};
use crate::server_support::reindex_state::ReindexStateManager;
use symslice_retrieval::embedder::EmbedderSlot;

const DEBOUNCE: Duration = Duration::from_millis(20);
const POLL: Duration = Duration::from_millis(10);
const RECONCILE_EVERY: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(2);

struct WatchHandle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) struct WatcherManager {
    active: Mutex<FxHashMap<String, WatchHandle>>,
}

impl WatcherManager {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(FxHashMap::default()),
        }
    }

    pub fn ensure_watching(
        &self,
        repo: &str,
        root: PathBuf,
        config: AppConfig,
        indexer: Arc<Indexer>,
        states: Arc<ReindexStateManager>,
    ) {
        let mut map = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if map
            .get(repo)
            .and_then(|watch| watch.thread.as_ref())
            .is_some_and(|thread| !thread.is_finished())
        {
            return;
        }
        map.remove(repo);
        let repo_id = repo.to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_states = states.clone();
        let thread = std::thread::Builder::new()
            .name(format!("watch-{repo}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_watcher(
                        &root,
                        &config,
                        &indexer,
                        &repo_id,
                        &worker_states,
                        &worker_stop,
                    )
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("file watcher panicked")));
                if let Err(error) = result {
                    tracing::warn!(repo = %repo_id, %error, "file watcher exited");
                    worker_states.mark_watcher_error(&repo_id, &format!("{error:#}"));
                }
            });
        match thread {
            Ok(thread) => {
                map.insert(
                    repo.to_owned(),
                    WatchHandle {
                        stop,
                        thread: Some(thread),
                    },
                );
            }
            Err(error) => {
                states.mark_watcher_error(repo, &format!("could not start file watcher: {error}"))
            }
        }
    }

    pub fn stop_watching(&self, repo: &str) {
        let watch = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(repo);
        drop(watch);
    }
}

fn run_watcher(
    root: &Path,
    config: &AppConfig,
    indexer: &Indexer,
    repo: &str,
    states: &ReindexStateManager,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
    let (send, receive) = mpsc::sync_channel(256);
    let overflow = Arc::new(AtomicBool::new(false));
    let callback_overflow = overflow.clone();
    let revision = Arc::new(AtomicU64::new(0));
    let callback_revision = revision.clone();
    let workspace = root.to_path_buf();
    let storage = config
        .index_root()
        .canonicalize()
        .unwrap_or_else(|_| config.index_root().to_owned());
    let mut watcher = notify::recommended_watcher(move |mut event: notify::Result<Event>| {
        if let Ok(event) = &mut event
            && !event.need_rescan()
        {
            if !should_enqueue(event) {
                return;
            }
            event
                .paths
                .retain(|path| code_index::is_workspace_path(&workspace, path, &storage));
            if event.paths.is_empty() {
                return;
            }
        }
        if send.try_send(event).is_err() {
            callback_overflow.store(true, Ordering::Release);
        }
        callback_revision.fetch_add(1, Ordering::Release);
    })?;
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    watcher.watch(root, RecursiveMode::Recursive)?;
    let model = EmbedderSlot::new();
    let mut periodic = Instant::now() + RETRY_AFTER;
    let mut retry_delay = Duration::ZERO;
    let mut pending = FxHashSet::default();
    let mut deadline = None;
    let mut claim = false;
    while !stop.load(Ordering::Acquire) {
        let scan_revision = revision.load(Ordering::Acquire);
        let mut error = None;
        let mut received_paths = false;
        match receive.recv_timeout(POLL) {
            Ok(Ok(event)) if event.need_rescan() => {
                error = Some("file watcher requested a rescan".to_owned())
            }
            Ok(Ok(event)) => {
                received_paths = true;
                pending.extend(event.paths);
            }
            Ok(Err(failure)) => return Err(failure.into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("file watcher disconnected"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if overflow.swap(false, Ordering::AcqRel) || pending.len() >= 4096 {
            pending.clear();
            error = Some("file watcher queue overflowed".to_owned());
        }
        let now = Instant::now();
        if let Some(error) = error {
            tracing::debug!(%repo, %error, "watcher scheduled a full rescan");
            states.mark_watcher_error(repo, &error);
            claim = false;
            periodic = now;
        }
        if now >= periodic || (!pending.is_empty() && retry_delay.is_zero()) {
            deadline.get_or_insert(now + DEBOUNCE);
            if !claim || received_paths {
                let mut paths: Vec<_> = pending
                    .iter()
                    .filter_map(|path| path.strip_prefix(root).ok()?.to_str().map(str::to_owned))
                    .collect();
                paths.sort_unstable();
                states.mark_watcher_start(repo, paths);
                claim = true;
            }
        }
        if !claim || deadline.is_none_or(|deadline| now < deadline) || stop.load(Ordering::Acquire)
        {
            continue;
        }
        let changed: Vec<_> = pending.drain().collect();
        let selective = !changed.is_empty();
        let yielded = || !selective && revision.load(Ordering::Acquire) != scan_revision;
        if root.canonicalize().as_deref().ok() != Some(root) {
            anyhow::bail!("watched workspace root moved or changed identity");
        }
        let checkpoint = || {
            anyhow::ensure!(!stop.load(Ordering::Acquire), "watcher stopped");
            anyhow::ensure!(!yielded(), "periodic sweep yielded to a file edit");
            Ok(())
        };
        let result = code_index::reconcile_watched(
            config,
            root,
            indexer,
            &model,
            selective.then_some(changed.as_slice()),
            &checkpoint,
            &checkpoint,
        );
        if stop.load(Ordering::Acquire) {
            break;
        }
        if result.is_err() && yielded() {
            tracing::debug!(%repo, "watcher interrupted periodic sweep for an edit");
            periodic = Instant::now() + RETRY_AFTER;
            claim = false;
            deadline = None;
            continue;
        }
        let result = result.and_then(|outcome| {
            for warning in &outcome.warnings {
                tracing::debug!(code = warning.code, %repo, message = %warning.message, "watcher indexing warning");
            }
            if let Some(warning) = outcome.warnings.iter().find(|warning| warning.code == "INDEX_FILES_FAILED") {
                anyhow::bail!("{}", warning.message);
            }
            Ok(())
        });
        match result {
            Ok(()) => {
                retry_delay = Duration::ZERO;
                states.mark_watcher_done(repo);
                if !selective {
                    periodic = Instant::now() + RECONCILE_EVERY;
                }
            }
            Err(error) => {
                tracing::warn!(%repo, %error, "watcher reconciliation failed");
                states.mark_watcher_error(repo, &format!("{error:#}"));
                retry_delay = (retry_delay * 2).clamp(RETRY_AFTER, RECONCILE_EVERY);
                periodic = Instant::now() + retry_delay;
            }
        }
        claim = false;
        deadline = None;
    }
    if claim {
        states.mark_watcher_done(repo);
    }
    Ok(())
}

fn should_enqueue(event: &Event) -> bool {
    event.need_rescan()
        || matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use symslice_storage::storage::IndexStore;

    #[test]
    fn watcher_queue_accepts_changes_and_rescans_but_skips_reads() {
        use notify::event::{AccessKind, Flag, ModifyKind};

        let access = Event::new(EventKind::Access(AccessKind::Read));
        assert!(!should_enqueue(&access));
        assert!(should_enqueue(&access.set_flag(Flag::Rescan)));
        assert!(should_enqueue(&Event::new(EventKind::Modify(
            ModifyKind::Any
        ))));
    }

    #[test]
    fn exited_worker_is_replaced_and_failure_is_visible() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        let config = AppConfig::new(workspace.path().join("index"));
        let states = Arc::new(ReindexStateManager::new());
        let manager = WatcherManager::new();
        let worker_states = states.clone();
        let worker = std::thread::spawn(move || {
            worker_states.mark_watcher_error("repo", "injected backend failure")
        });
        // Joining a failed backend before leaving its handle in the manager
        // models the state after the watcher worker has exited.
        while !worker.is_finished() {
            std::thread::yield_now();
        }
        manager.active.lock().unwrap().insert(
            "repo".into(),
            WatchHandle {
                stop: Arc::new(AtomicBool::new(false)),
                thread: Some(worker),
            },
        );
        let status = states.get_status("repo");
        assert!(status.index_stale);
        assert_eq!(
            status.reindex_error.as_deref(),
            Some("injected backend failure")
        );
        manager.ensure_watching("repo", root, config, Arc::new(Indexer::new()), states);
        assert!(
            !manager.active.lock().unwrap()["repo"]
                .thread
                .as_ref()
                .unwrap()
                .is_finished()
        );
    }

    #[test]
    fn repeated_watcher_create_drop_releases_worker_resources() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let config = AppConfig::new(workspace.path().join("index"));
        config.ensure_layout().unwrap();
        let _store = IndexStore::open(config.repo_db_path("lifecycle")).unwrap();
        let indexer = Arc::new(Indexer::new());
        for _ in 0..50 {
            let manager = WatcherManager::new();
            manager.ensure_watching(
                "lifecycle",
                root.clone(),
                config.clone(),
                indexer.clone(),
                Arc::new(ReindexStateManager::new()),
            );
            drop(manager);
            assert_eq!(Arc::strong_count(&indexer), 1, "watcher outlived its owner");
        }
    }
}
