use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    Failed(ToolError),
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
                Index::Failed(err)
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

    pub(super) fn dispatch_workspace(&self, tool: &str, args: Value) -> anyhow::Result<Value> {
        let Some(workspace) = self.workspace.get().filter(|_| {
            agent_v1::validate::tool_definitions()
                .iter()
                .any(|entry| entry["name"] == tool)
        }) else {
            return agent_v1::dispatch(self, tool, args);
        };
        let root = workspace.root.as_ref().map_err(Clone::clone)?;
        let mut current = workspace.index.lock();
        let state = current.clone();
        if let Index::Failed(error) = &state
            && error.code == "INDEX_BUSY"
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
            && !matches!(&state, Index::Failed(_) if tool == "health")
            && let Some(mut live) =
                agent_v1::cutplan::dispatch_live(self, root, tool, args.clone())?
        {
            if let Index::Failed(error) = state {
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
                Index::Failed(err) => return Err(err.clone().into()),
                Index::Building => {}
            }
            crate::rpc::check_cancelled()?;
            std::thread::sleep(Duration::from_millis(20));
        }
        agent_v1::dispatch(self, tool, args)
    }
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
        *svc.workspace.get().unwrap().index.lock() = Index::Failed(locked);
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
