// SPDX-License-Identifier: AGPL-3.0-only
//! Keeps akortd's own binary from running out of a workspace, which agents can write.

use std::path::{Path, PathBuf, is_separator};

use akort_daemon_containment::exec_path::canonical_executable_file;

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

    pub(super) fn path(&self) -> Result<PathBuf, String> {
        self.0.clone()
    }

    /// `program` is what `command` resolves to; `None` if it does not, which the launch reports.
    pub(super) fn guard(
        &self,
        command: &str,
        program: Option<&Path>,
        workspace: &Path,
    ) -> Result<(), McpError> {
        let workspace = &std::fs::canonicalize(workspace)
            .map_err(|err| McpError::PermissionDenied(format!("workspace_path invalid: {err}")))?;
        // A configured path counts too: the file may be missing, or swapped for a link.
        let named = command
            .contains(is_separator)
            .then(|| workspace.join(command.trim()));
        match &self.0 {
            Ok(akortd) => {
                let is_akortd = named.as_ref() == Some(akortd) || program == Some(akortd);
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

/// What the system runs for an uncontained `command` in `cwd`: a path as it is, a bare name through `path`.
pub(super) fn find_uncontained(command: &str, path: &str, cwd: &Path) -> Option<PathBuf> {
    if command.contains(is_separator) {
        return canonical_executable_file(&cwd.join(command)).ok();
    }
    std::env::split_paths(path)
        .find_map(|folder| canonical_executable_file(&cwd.join(folder).join(command)).ok())
}
