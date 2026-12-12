use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};

use super::CodeService;
use super::agent_v1;
use super::helpers::{ToolError, ToolErrorCategory};
use crate::indexing::code_index;
use crate::repo_id::normalize_repo_id;
use crate::security::{TrustCheckResult, check_trust};

#[derive(Clone)]
enum Index {
    Building,
    Ready,
    Failed(ToolError, Instant, Duration),
    Retrying(ToolError, Duration),
}

pub(super) struct Workspace {
    root: Result<PathBuf, ToolError>,
    index: Mutex<Index>,
}

impl CodeService {
    /// Prepare a one-shot tool call with the same root and index as stdio.
    pub fn new_for_cli(config: crate::config::AppConfig, start: &Path) -> anyhow::Result<Self> {
        let service = Self::from_config(config, false)?;
        service.set_workspace(crate::rpc::project_workspace(start));
        service.warm_selected_workspace();
        Ok(service)
    }

    /// Workspace root and its published index for read-only shell commands; never builds one.
    pub fn cli_workspace_store(
        config: &crate::config::AppConfig,
        start: &Path,
    ) -> Option<(PathBuf, Option<symslice_storage::storage::IndexStore>)> {
        let root = resolve_root(&crate::rpc::project_workspace(start)?).ok()?;
        let db = config.repo_db_path(&normalize_repo_id(&root));
        let store = symslice_storage::storage::IndexStore::open_existing(db)
            .ok()
            .flatten();
        Some((root, store))
    }

    /// Refresh the published generation before a shell query, or identify stale results.
    pub fn dispatch_cli(&self, tool: &str, args: Value) -> anyhow::Result<Value> {
        let mut paths = Vec::new();
        let refresh = self.refresh_cli_index(&mut paths);
        let mut answer = self.dispatch(tool, args)?;
        if let Err(error) = refresh {
            tracing::debug!(%error, "CLI index freshness check did not finish");
            paths.sort_unstable();
            answer["stale"] = json!(true);
            answer["stale_files"] = json!(paths);
        }
        Ok(answer)
    }

    fn refresh_cli_index(&self, stale_files: &mut Vec<String>) -> anyhow::Result<()> {
        let Some(workspace) = self
            .workspace
            .get()
            .filter(|w| matches!(*w.index.lock(), Index::Ready))
        else {
            return Ok(());
        };
        let root = workspace.root.as_ref().map_err(Clone::clone)?;
        let checkpoint = crate::rpc::check_cancelled;
        let deadline = Instant::now() + Duration::from_millis(250);
        let store = self.open_repo_store(&normalize_repo_id(root))?;
        code_index::changed_workspace_paths(
            self.config(),
            root,
            self.indexer(),
            &store,
            stale_files,
            &checkpoint,
        )?;
        if stale_files.is_empty() {
            return Ok(());
        }
        stale_files.sort_unstable();
        let paths: Vec<_> = stale_files.iter().map(|path| root.join(path)).collect();
        let batch_size = code_index::cli_refresh_batch_size(root, &paths, &store);
        // Always attempt the first batch. On a large workspace the inventory alone may consume the budget.
        let lock_deadline = deadline.max(Instant::now() + Duration::from_millis(20));
        for (index, batch) in paths.chunks(batch_size).enumerate() {
            let claim_checkpoint = || {
                let until = if index == 0 { lock_deadline } else { deadline };
                anyhow::ensure!(Instant::now() < until, "CLI index refresh deferred");
                checkpoint()
            };
            let outcome = code_index::reconcile_watched(
                self.config(),
                root,
                self.indexer(),
                &self.embedder,
                Some(batch),
                &claim_checkpoint,
                &checkpoint,
            )?;
            if let Some(warning) = outcome
                .warnings
                .iter()
                .find(|w| w.code == "INDEX_FILES_FAILED")
            {
                anyhow::bail!("{}", warning.message);
            }
            stale_files.drain(..batch.len());
        }
        Ok(())
    }

    pub(crate) fn set_workspace(&self, root: Option<PathBuf>) {
        let _ = self.workspace.set(Workspace {
            root: root.ok_or_else(|| ToolError::new(
                ToolErrorCategory::InvalidArgument, "NO_WORKSPACE",
                "No workspace selected. Open a project, supply an MCP root, or set --workspace.",
                json!({}),
            )).and_then(|root| resolve_root(&root)).and_then(|path| {
                if let TrustCheckResult::Untrusted { error } = check_trust(self.config(), &path) {
                    return Err(ToolError::new(
                        ToolErrorCategory::InvalidArgument,
                        "PATH_UNTRUSTED",
                        error,
                        json!({"path":path}),
                    ));
                }
                Ok(path)
            }),
            index: Mutex::new(Index::Building),
        });
    }

    /// Build the selected workspace's index; callers run this off the request path.
    pub(crate) fn warm_selected_workspace(&self) {
        let Some(workspace) = self.workspace.get() else {
            return;
        };
        let Ok(root) = &workspace.root else {
            return;
        };
        let result =
            catch_unwind(AssertUnwindSafe(|| self.warm_workspace(root))).unwrap_or_else(|_| {
                Err(ToolError::new(
                    ToolErrorCategory::Internal,
                    "INDEX_PANIC",
                    "workspace indexing panicked",
                    json!({"path":root}),
                ))
            });
        let mut state = workspace.index.lock();
        *state = match result {
            Ok(()) => Index::Ready,
            Err(err) => {
                if !matches!(&*state, Index::Retrying(previous, _) if previous.code == err.code && previous.message == err.message)
                {
                    tracing::warn!(path = %root.display(), code = err.code, error = %err.message, "background index failed");
                }
                let delay = match &*state {
                    Index::Retrying(_, last) => {
                        (*last * 2).clamp(Duration::from_secs(2), Duration::from_secs(60))
                    }
                    _ if err.code == "INDEX_BUSY" => Duration::ZERO,
                    _ => Duration::from_secs(2),
                };
                Index::Failed(err, Instant::now() + delay, delay)
            }
        };
    }

    pub(crate) fn workspace_root(&self) -> Result<(PathBuf, bool), ToolError> {
        if let Some(workspace) = self.workspace.get() {
            return workspace.root.clone().map(|root| (root, true));
        }
        let cwd = std::env::current_dir().map_err(|error| bad_root(Path::new("."), error))?;
        resolve_root(&crate::rpc::nearest_workspace(&cwd)).map(|root| (root, false))
    }

    pub(super) fn dispatch_workspace(&self, tool: &str, mut args: Value) -> anyhow::Result<Value> {
        let Some(workspace) = self.workspace.get().filter(|_| {
            agent_v1::validate::tool_definitions()
                .iter()
                .any(|entry| entry["name"] == tool)
        }) else {
            return agent_v1::dispatch(self, tool, args);
        };
        let root = workspace.root.as_ref().map_err(Clone::clone)?;
        normalize_arguments(root, &mut args)?;
        if tool == "outline" && args["view"] != "repo" {
            check_outline_paths(root, &args)?;
        }
        let mut current = workspace.index.lock();
        if let Index::Failed(error, retry_at, delay) = &mut *current
            && matches!(error.code, "INDEX_BUSY" | "INDEX_UNAVAILABLE")
            && Instant::now() >= *retry_at
        {
            if error.code == "INDEX_UNAVAILABLE" && self.index_is_read_only(root) {
                *delay = (*delay * 2).min(Duration::from_secs(60));
                *retry_at = Instant::now() + *delay;
            } else {
                *current = Index::Retrying(error.clone(), *delay);
                drop(current);
                match self.shared_handle() {
                    Some(svc) => {
                        std::thread::spawn(move || svc.warm_selected_workspace());
                    }
                    None => self.warm_selected_workspace(),
                }
                current = workspace.index.lock();
            }
        }
        let state = current.clone();
        drop(current);
        if !matches!(state, Index::Ready)
            && !matches!(&state, Index::Failed(..) | Index::Retrying(..) if tool == "health")
            && let Some(mut live) =
                agent_v1::cutplan::dispatch_live(self, root, tool, args.clone())?
        {
            let unavailable = match state {
                Index::Failed(error, ..) | Index::Retrying(error, _) => Some(error),
                _ => match &*workspace.index.lock() {
                    Index::Failed(error, ..) | Index::Retrying(error, _) => Some(error.clone()),
                    _ => None,
                },
            };
            if let Some(error) = unavailable {
                live["index"] = json!("unavailable");
                live["live"] = json!(true);
                if let Some(path) = error.detail.get("path") {
                    live["index_path"] = path.clone();
                }
                agent_v1::warnings::push(
                    &mut live,
                    json!({"code":error.code, "message":error.message}),
                );
            }
            return Ok(live);
        }
        self.wait_workspace_index()?;
        agent_v1::dispatch(self, tool, args)
    }

    pub(super) fn wait_workspace_index(&self) -> anyhow::Result<()> {
        let Some(workspace) = self.workspace.get() else {
            return Ok(());
        };
        // The request deadline still applies while a graph tool waits for the index.
        loop {
            match &*workspace.index.lock() {
                Index::Ready => return Ok(()),
                Index::Failed(err, ..) => return Err(err.clone().into()),
                Index::Building | Index::Retrying(..) => {}
            }
            crate::rpc::check_cancelled()?;
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn check_outline_paths(root: &Path, args: &Value) -> Result<(), ToolError> {
    let paths = args["path"].as_str().into_iter().chain(
        args["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    );
    for path in paths {
        if root.join(path).is_dir() {
            return Err(ToolError::new(
                ToolErrorCategory::InvalidArgument,
                "NOT_A_FILE",
                format!(
                    "Outline path '{path}' is a directory. Use view=repo for the workspace outline."
                ),
                json!({"path":path}),
            ));
        }
    }
    Ok(())
}

fn normalize_arguments(root: &Path, args: &mut Value) -> Result<(), ToolError> {
    if let Some(path) = args["path"].as_str() {
        args["path"] = json!(normalize_path(root, path)?);
    }
    if let Some(scope) = args["scope"].as_str() {
        let invalid = || {
            ToolError::new(
                ToolErrorCategory::InvalidArgument,
                "INVALID_ARGUMENT",
                "Invalid scope glob. Use a workspace-relative path or a glob with balanced classes and braces.",
                json!({"scope":scope}),
            )
        };
        if scope
            .as_bytes()
            .windows(2)
            .any(|p| p[0] == b'\\' && b"[]{}*?".contains(&p[1]))
        {
            return Err(invalid());
        }
        let scope = normalize_path(root, scope)?;
        if matches!(
            symslice_storage::scope::ScopeMatcher::new(Some(&scope)),
            symslice_storage::scope::ScopeMatcher::Invalid
        ) {
            return Err(invalid());
        }
        if scope.is_empty() {
            args.as_object_mut().unwrap().remove("scope");
        } else {
            args["scope"] = json!(scope);
        }
    }
    if let Some(value) = args.get_mut("ref") {
        normalize_ref(root, value, false)?;
    }
    if let Some(paths) = args.get_mut("paths").and_then(Value::as_array_mut) {
        for value in paths {
            if let Some(path) = value.as_str() {
                *value = json!(normalize_path(root, path)?);
            }
        }
    }
    if let Some(refs) = args.get_mut("refs").and_then(Value::as_array_mut) {
        for value in refs {
            // Invalid refs are reported individually by read, alongside successful refs.
            let _ = normalize_ref(root, value, true);
        }
    }
    Ok(())
}

pub(super) fn normalize_ref(
    root: &Path,
    value: &mut Value,
    file_ref: bool,
) -> Result<(), ToolError> {
    let Some(reference) = value.as_str().map(str::trim) else {
        return Ok(());
    };
    let (prefix, rest) = ["id:", "section:"]
        .into_iter()
        .find_map(|prefix| reference.strip_prefix(prefix).map(|rest| (prefix, rest)))
        .unwrap_or(("", reference));
    if prefix.is_empty()
        && let Some((path, line)) = agent_v1::cutplan::declaration_location(rest)
    {
        let path = normalize_path(root, path)?;
        *value = json!(format!("{path}:{line}"));
        return Ok(());
    }
    if prefix.is_empty()
        && let Some((path, name)) = agent_v1::cutplan::single_colon_symbol(rest)
    {
        let path = normalize_path(root, path)?;
        *value = json!(format!("{path}::{name}"));
        return Ok(());
    }
    let Some(end) = rest.find("::").or_else(|| {
        (file_ref && prefix.is_empty()).then(|| {
            rest.rsplit_once(':')
                .filter(|(_, range)| {
                    !range.is_empty() && range.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                })
                .map_or(rest.len(), |(path, _)| path.len())
        })
    }) else {
        return Ok(());
    };
    let path = normalize_path(root, &rest[..end])?;
    *value = json!(format!("{prefix}{path}{}", &rest[end..]));
    Ok(())
}

fn normalize_path(root: &Path, raw: &str) -> Result<String, ToolError> {
    let normalized = raw.replace('\\', "/");
    let path = Path::new(&normalized);
    let bad_path = || {
        ToolError::new(
            ToolErrorCategory::InvalidArgument,
            "INVALID_ARGUMENT",
            format!("Path '{raw}' must be inside the workspace"),
            json!({"path":raw}),
        )
    };
    let path = if path.is_absolute() {
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(bad_path());
        }
        path.strip_prefix(root)
            .ok()
            .or_else(|| {
                let alias = path
                    .ancestors()
                    .find(|ancestor| ancestor.canonicalize().ok().as_deref() == Some(root))?;
                path.strip_prefix(alias).ok()
            })
            .ok_or_else(bad_path)?
    } else {
        path
    };
    let mut relative = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => relative.push(part.to_str().ok_or_else(bad_path)?),
            Component::CurDir => {}
            _ => return Err(bad_path()),
        }
    }
    Ok(relative.join("/"))
}

fn resolve_root(root: &Path) -> Result<PathBuf, ToolError> {
    let path = root.canonicalize().map_err(|error| bad_root(root, error))?;
    if !path.is_dir() {
        return Err(bad_root(root, std::io::Error::other("not a directory")));
    }
    Ok(path)
}

fn bad_root(root: &Path, error: std::io::Error) -> ToolError {
    ToolError::new(
        ToolErrorCategory::InvalidArgument,
        "CWD_UNREADABLE",
        format!("could not open workspace '{}': {error}", root.display()),
        json!({"path":root}),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Index;
    use crate::config::AppConfig;
    use crate::service::CodeService;
    use crate::service::helpers::{ToolError, ToolErrorCategory};

    #[cfg(unix)]
    #[test]
    fn a_read_only_store_keeps_the_live_fallback_when_retry_is_due() {
        use std::{os::unix::fs::PermissionsExt, sync::Arc};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let index = dir.path().join("index");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("main.py"), "def entry(): pass\n").unwrap();
        let svc = Arc::new(CodeService::new(AppConfig::new(index.clone())).unwrap());
        svc.set_workspace(Some(root));
        svc.install_arc_handle();
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o555)).unwrap();
        svc.warm_selected_workspace();
        let workspace = svc.workspace.get().unwrap();
        if let Index::Failed(_, retry, _) = &mut *workspace.index.lock() {
            *retry = super::Instant::now();
        }
        let result = svc
            .dispatch("search", json!({"query":"entry", "diagnostics":true}))
            .unwrap();
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result["index"], "unavailable", "{result}");
        assert!(
            result["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["code"] == "INDEX_UNAVAILABLE"
                    && w["message"]
                        .as_str()
                        .unwrap_or_default()
                        .contains(index.to_str().unwrap())),
            "{result}"
        );
    }

    #[test]
    fn round4_retry_can_publish_after_disk_space_returns() {
        use std::{
            fs,
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.py"), "def entry(): pass\n").unwrap();
        let index = dir.path().join("index");
        let svc = CodeService::new(AppConfig::new(index.clone())).unwrap();
        svc.set_workspace(Some(root));
        let workspace = svc.workspace.get().unwrap();
        let error = ToolError::new(
            ToolErrorCategory::Internal,
            "INDEX_UNAVAILABLE",
            "database or disk is full",
            json!({"path":index}),
        );
        *workspace.index.lock() = Index::Failed(
            error,
            Instant::now() + Duration::from_secs(60),
            Duration::from_secs(2),
        );
        let args = json!({"query":"entry"});
        let unavailable = svc.dispatch("search", args.clone()).unwrap();
        assert_eq!(unavailable["index"], "unavailable", "{unavailable}");
        if let Index::Failed(_, retry_at, _) = &mut *workspace.index.lock() {
            *retry_at = Instant::now();
        }
        let indexed = svc.dispatch("search", args).unwrap();
        assert!(indexed.get("index").is_none(), "{indexed}");
        assert!(matches!(*workspace.index.lock(), Index::Ready));
    }

    #[test]
    fn a_failed_index_build_is_retried_on_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn needle() {}
",
        )
        .unwrap();
        let svc = CodeService::new(AppConfig::new(dir.path().join("index"))).unwrap();
        svc.set_workspace(Some(root));
        let locked = ToolError::new(
            ToolErrorCategory::Transient,
            "INDEX_BUSY",
            "database is locked",
            json!({}),
        );
        *svc.workspace.get().unwrap().index.lock() =
            Index::Failed(locked, super::Instant::now(), std::time::Duration::ZERO);
        let answer = svc
            .dispatch(
                "references",
                json!({"kind": "importers", "path": "src/lib.rs"}),
            )
            .unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        assert!(matches!(
            *svc.workspace.get().unwrap().index.lock(),
            Index::Ready
        ));
    }
}
