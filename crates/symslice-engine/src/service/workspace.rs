use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};

use super::agent_v1;
use super::helpers::{ToolError, ToolErrorCategory};
use super::CodeService;
use crate::security::{check_trust, TrustCheckResult};

pub(super) struct Workspace {
    root: Result<PathBuf, ToolError>,
    warmed: OnceLock<Result<(), ToolError>>,
}

impl CodeService {
    pub(crate) fn set_workspace(&self, root: PathBuf) {
        let _ = self.workspace.set(Workspace {
            root: resolve_root(&root).and_then(|path| {
                if let TrustCheckResult::Untrusted { error } = check_trust(self.config(), &path) {
                    return Err(ToolError::new(ToolErrorCategory::InvalidArgument, "PATH_UNTRUSTED", error, json!({"path":path})));
                }
                Ok(path)
            }),
            warmed: OnceLock::new(),
        });
    }

    pub(crate) fn warm_selected_workspace(&self) {
        let Some(workspace) = self.workspace.get() else { return; };
        let Ok(root) = &workspace.root else { return; };
        workspace.warmed.get_or_init(|| {
            let result = catch_unwind(AssertUnwindSafe(|| self.warm_workspace(root)));
            let result = result.unwrap_or_else(|_| Err(ToolError::new(ToolErrorCategory::Internal, "INDEX_PANIC", "workspace indexing panicked", json!({"path":root}))));
            if let Err(ref err) = result {
                tracing::warn!(path = %root.display(), code = err.code, error = %err.message, "background index failed");
            }
            result
        });
    }

    pub(super) fn workspace_root(&self) -> Result<(PathBuf, bool), ToolError> {
        if let Some(workspace) = self.workspace.get() {
            return workspace.root.clone().map(|root| (root, true));
        }
        let cwd = std::env::current_dir().map_err(|error| bad_root(Path::new("."), error))?;
        resolve_root(&crate::rpc::nearest_workspace(&cwd)).map(|root| (root, false))
    }

    pub(super) fn dispatch_workspace(&self, tool: &str, args: Value) -> anyhow::Result<Value> {
        if let Some(workspace) = self.workspace.get()
            && agent_v1::validate::tool_definitions().iter().any(|entry| entry["name"] == tool)
        {
            let root = workspace.root.as_ref().map_err(Clone::clone)?;
            if workspace.warmed.get().is_none()
                && let Some(live) = agent_v1::cutplan::dispatch_live(self, root, tool, args.clone())?
            {
                return Ok(live);
            }
            // Graph tools wait for the index; the request deadline still applies.
            let warmed = loop {
                if let Some(result) = workspace.warmed.get() { break result; }
                crate::rpc::check_cancelled()?;
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            warmed.clone()?;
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
    ToolError::new(ToolErrorCategory::InvalidArgument, "CWD_UNREADABLE", format!("could not open workspace '{}': {error}", root.display()), json!({"path":root}))
}
