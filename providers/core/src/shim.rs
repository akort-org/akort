#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(unix)]
use crate::pool::PoolError;

pub const EGRESS_SOCKET_FILE: &str = "egress.sock";

/// The stdio MCP server claude starts to reach the agent's `mcp.sock`; the socket path is appended to `args`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpBridge {
    pub command: String,
    pub args: Vec<String>,
}

#[cfg(unix)]
#[doc(hidden)]
pub fn ensure_shims_dir(state_dir: &Path, adapter: &str) -> Result<PathBuf, PoolError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let shims_dir = state_dir.join(akort_shim::SHIMS_DIR);
    match std::fs::symlink_metadata(&shims_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(PoolError::LaunchRefused(format!(
                    "{adapter}: {} must be a directory",
                    shims_dir.display()
                )));
            }
            std::fs::set_permissions(&shims_dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| PoolError::Launch(format!("{adapter}: chmod shims dir: {err}")))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&shims_dir)
                .map_err(|err| PoolError::Launch(format!("{adapter}: create shims dir: {err}")))?;
            std::fs::set_permissions(&shims_dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| PoolError::Launch(format!("{adapter}: chmod shims dir: {err}")))?;
        }
        Err(err) => {
            return Err(PoolError::Launch(format!(
                "{adapter}: inspect shims dir: {err}"
            )));
        }
    }
    Ok(shims_dir)
}

#[cfg(unix)]
#[doc(hidden)]
pub fn resolve_shim_binary(program: &Path, adapter: &str) -> Result<PathBuf, PoolError> {
    let bare = program.components().count() == 1 && !program.is_absolute();
    let found = match bare {
        false => program.to_path_buf(),
        true => std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join(program))
                    .find(|candidate| candidate.is_file())
            })
            .unwrap_or_else(|| program.to_path_buf()),
    };
    std::fs::canonicalize(&found).map_err(|err| {
        let message = format!("{adapter}: shim binary {}: {err}", found.display());
        match err.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                PoolError::LaunchRefused(message)
            }
            _ => PoolError::Launch(message),
        }
    })
}

#[cfg(unix)]
#[doc(hidden)]
pub fn inherit_shim_supervisor(
    shim_binary: &Path,
    state_dir: &Path,
    adapter: &str,
    label: String,
) -> Result<Vec<std::ffi::OsString>, PoolError> {
    ensure_shims_dir(state_dir, adapter)?;
    let shim_id = akort_shim::ShimId::new();
    let socket = akort_shim::socket_path(state_dir, &shim_id)
        .map_err(|err| PoolError::LaunchRefused(format!("{adapter}: {err}")))?;
    let binary = resolve_shim_binary(shim_binary, adapter)?;
    Ok(akort_shim::ShimCommand {
        binary,
        socket,
        bind_token: crate::pool::new_bind_token(),
        label,
        stdio: akort_shim::StdioMode::Inherit,
        orphan_timeout: None,
        ring_bytes: akort_shim::DEFAULT_RING_BYTES,
        stderr_log: None,
    }
    .argv())
}
