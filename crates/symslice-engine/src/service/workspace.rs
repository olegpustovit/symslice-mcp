use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};

use super::CodeService;
use super::agent_v1;
use super::helpers::{ToolError, ToolErrorCategory};
use crate::security::{TrustCheckResult, check_trust};

#[derive(Clone)]
enum Index {
    Building,
    Ready,
    Failed(ToolError, Instant),
}

pub(super) struct Workspace {
    root: Result<PathBuf, ToolError>,
    index: Mutex<Index>,
}

impl CodeService {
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
        *workspace.index.lock() = match result {
            Ok(()) => Index::Ready,
            Err(err) => {
                tracing::warn!(path = %root.display(), code = err.code, error = %err.message, "background index failed");
                let retry_at = Instant::now()
                    + if err.code == "INDEX_BUSY" {
                        Duration::ZERO
                    } else {
                        Duration::from_secs(2)
                    };
                Index::Failed(err, retry_at)
            }
        };
    }

    pub(super) fn workspace_root(&self) -> Result<(PathBuf, bool), ToolError> {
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
        let mut current = workspace.index.lock();
        let state = current.clone();
        if let Index::Failed(error, retry_at) = &state
            && matches!(error.code, "INDEX_BUSY" | "INDEX_UNAVAILABLE")
            && Instant::now() >= *retry_at
        {
            // A failed build (e.g. another process held the store) is retried once per failure.
            *current = Index::Building;
            drop(current);
            match self.shared_handle() {
                Some(svc) => {
                    std::thread::spawn(move || svc.warm_selected_workspace());
                }
                None => self.warm_selected_workspace(),
            }
        } else {
            drop(current);
        }
        let state = workspace.index.lock().clone();
        if !matches!(state, Index::Ready)
            && !matches!(&state, Index::Failed(..) if tool == "health")
            && let Some(mut live) =
                agent_v1::cutplan::dispatch_live(self, root, tool, args.clone())?
        {
            if let Index::Failed(error, _) = state {
                live["index"] = json!("unavailable");
                if let Some(warnings) = live["warnings"].as_array_mut() {
                    warnings.push(json!({"code":error.code, "message":error.message}));
                }
            }
            return Ok(live);
        }
        // Graph tools wait for the index; the request deadline still applies.
        loop {
            match &*workspace.index.lock() {
                Index::Ready => break,
                Index::Failed(err, _) => return Err(err.clone().into()),
                Index::Building => {}
            }
            crate::rpc::check_cancelled()?;
            std::thread::sleep(Duration::from_millis(20));
        }
        let scope = args["scope"].as_str().map(str::to_owned);
        let callers = tool == "impact" || (tool == "references" && args["kind"] != "imports");
        let mut response = agent_v1::dispatch(self, tool, args)?;
        if response["ok"] == true && (callers || (tool == "references" && scope.is_some())) {
            let store = self.open_repo_store(&crate::repo_id::normalize_repo_id(root))?;
            let mut notices = Vec::new();
            use super::helpers::{
                ScopeMatcher, skipped_in_scope, skipped_warning, unknown_scope_warning,
            };
            if let Some(scope) = scope.as_deref()
                && !store.scope_has_files(scope)?
            {
                notices.push(unknown_scope_warning(scope));
            }
            if callers
                && skipped_in_scope(&store, &ScopeMatcher::new(scope.as_deref()), &[], false)?
            {
                notices.push(skipped_warning());
            }
            if !notices.is_empty() {
                let warnings = response
                    .as_object_mut()
                    .unwrap()
                    .entry("warnings")
                    .or_insert_with(|| json!([]));
                if let Some(warnings) = warnings.as_array_mut() {
                    warnings.extend(notices);
                }
            }
        }
        Ok(response)
    }
}

fn normalize_arguments(root: &Path, args: &mut Value) -> Result<(), ToolError> {
    if let Some(path) = args["path"].as_str() {
        args["path"] = json!(normalize_path(root, path)?);
    }
    if let Some(scope) = args["scope"].as_str() {
        let scope = normalize_path(root, &scope.replace('\\', "/"))?;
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

fn normalize_ref(root: &Path, value: &mut Value, file_ref: bool) -> Result<(), ToolError> {
    let Some(reference) = value.as_str().map(str::trim) else {
        return Ok(());
    };
    let (prefix, rest) = ["id:", "section:"]
        .into_iter()
        .find_map(|prefix| reference.strip_prefix(prefix).map(|rest| (prefix, rest)))
        .unwrap_or(("", reference));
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
    let path = Path::new(raw);
    let bad_path = || {
        ToolError::new(
            ToolErrorCategory::InvalidArgument,
            "INVALID_ARGUMENT",
            format!("Path '{raw}' must be inside the workspace"),
            json!({"path":raw}),
        )
    };
    let path = if path.is_absolute() {
        path.strip_prefix(root).map_err(|_| bad_path())?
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
        *svc.workspace.get().unwrap().index.lock() = Index::Failed(locked, super::Instant::now());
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
