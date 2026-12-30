// SPDX-License-Identifier: AGPL-3.0-only
//! Keeps akortd's own binary from running out of a workspace, which agents can write.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::containment::resolve_contained_executable;
use crate::mcp::McpError;

#[cfg(all(test, unix))]
mod tests;

pub(super) fn own_executable() -> Option<PathBuf> {
    std::env::current_exe()
        .inspect_err(|error| {
            tracing::error!(%error, "cannot locate the akortd binary; it is not protected from running out of a workspace");
        })
        .ok()
}

/// Refuses `command` only if it is `protected` itself; other programs may live in the workspace.
pub(super) fn refuse_in_workspace(
    protected: &Path,
    command: &str,
    env: &BTreeMap<String, String>,
    workspace: &Path,
) -> Result<(), McpError> {
    let env_path = env.get("PATH").map(String::as_str);
    // A command that does not resolve is not akortd, and the launch reports it.
    let Ok(program) = resolve_contained_executable(command, workspace, env_path) else {
        return Ok(());
    };
    if !std::fs::canonicalize(protected).is_ok_and(|protected| protected == program) {
        return Ok(());
    }
    let workspace = std::fs::canonicalize(workspace)
        .map_err(|err| McpError::PermissionDenied(format!("workspace_path invalid: {err}")))?;
    if !program.starts_with(&workspace) && !protected.starts_with(&workspace) {
        return Ok(());
    }
    Err(McpError::PermissionDenied(format!(
        "akortd ({}) lies inside the workspace {}, where agents can replace it, so it does not serve tools there; \
         run akortd from outside the workspace: install or copy it elsewhere, or build with CARGO_TARGET_DIR outside the checkout",
        protected.display(),
        workspace.display()
    )))
}
