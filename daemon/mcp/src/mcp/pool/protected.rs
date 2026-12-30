// SPDX-License-Identifier: AGPL-3.0-only
//! Keeps akortd's own binary from running out of a workspace, which agents can write.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::containment::resolve_contained_executable;
use crate::mcp::McpError;

#[cfg(all(test, unix))]
mod tests;

/// akortd's canonical path as it was at startup, or why it is unknown.
#[derive(Debug, Clone)]
pub(super) struct ProtectedExecutable(Result<PathBuf, String>);

impl ProtectedExecutable {
    pub(super) fn own() -> Self {
        Self::locate(std::env::current_exe())
    }

    pub(super) fn at(path: &Path) -> Self {
        Self::locate(Ok(path.to_owned()))
    }

    fn locate(path: std::io::Result<PathBuf>) -> Self {
        let located = path
            .and_then(std::fs::canonicalize)
            .map_err(|error| error.to_string());
        if let Err(reason) = &located {
            tracing::error!(%reason, "cannot locate the akortd binary; no program inside a workspace will be started");
        }
        Self(located)
    }

    /// `asked` is the command as configured and `program` what it resolved to, if it did.
    fn check(
        &self,
        asked: &Path,
        program: Option<&Path>,
        workspace: &Path,
    ) -> Result<(), McpError> {
        match &self.0 {
            Ok(akortd) => {
                let is_akortd = asked == akortd || program == Some(akortd);
                if is_akortd && akortd.starts_with(workspace) {
                    return Err(McpError::PermissionDenied(format!(
                        "akortd ({}) lies inside the workspace {}, where agents can replace it, so it does not serve tools there; \
                         run akortd from outside the workspace: install or copy it elsewhere, or build with CARGO_TARGET_DIR outside the checkout",
                        akortd.display(),
                        workspace.display()
                    )));
                }
            }
            Err(reason) => {
                if let Some(program) = program.filter(|program| program.starts_with(workspace)) {
                    return Err(McpError::PermissionDenied(format!(
                        "{} lies inside the workspace {} and could be akortd, whose own path is unknown ({reason}); restart akortd from a readable path",
                        program.display(),
                        workspace.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The one resolution of `command`: the caller must launch exactly the returned path.
pub(super) fn resolve_program(
    protected: Option<&ProtectedExecutable>,
    command: &str,
    env: &BTreeMap<String, String>,
    workspace: &Path,
) -> Result<PathBuf, McpError> {
    let workspace = std::fs::canonicalize(workspace)
        .map_err(|err| McpError::PermissionDenied(format!("workspace_path invalid: {err}")))?;
    let env_path = env.get("PATH").map(String::as_str);
    let resolved = resolve_contained_executable(command, &workspace, env_path);
    if let Some(protected) = protected {
        // The configured path counts too: the file may be missing, or swapped for a link.
        let asked = workspace.join(command.trim());
        protected.check(&asked, resolved.as_deref().ok(), &workspace)?;
    }
    resolved.map_err(|err| McpError::PermissionDenied(err.to_string()))
}
