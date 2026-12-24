use std::path::Path;

use crate::pool::PoolError;
pub use akort_provider_types::mcp::{MCP_PROTOCOL_VERSION, MCP_SESSION_HEADER, MCP_SOCKET_FILE};

/// Windows caps a full named pipe path at 256 characters.
#[doc(hidden)]
pub const WINDOWS_PIPE_NAME_MAX: usize = 256;

#[doc(hidden)]
pub fn socket_error(error: impl std::fmt::Display) -> PoolError {
    PoolError::Launch(format!("agent sockets: {error}"))
}

/// `\\.\pipe\akortd-<SID>-mcp-<agent_id>`: the agent's MCP pipe, scoped to the daemon user's SID.
pub fn windows_agent_mcp_pipe_name(sid: &str, agent_id: &str) -> Result<String, PoolError> {
    let sid = akort_daemon_kernel::ipc::validate_windows_sid(sid).map_err(socket_error)?;
    // `agent_socket_dir` is the one agent_id validator; the joined path is discarded.
    akort_daemon_containment::containment::agent_socket_dir(Path::new(""), agent_id)
        .map_err(socket_error)?;
    let name = format!(r"\\.\pipe\akortd-{sid}-mcp-{agent_id}");
    if name.encode_utf16().count() > WINDOWS_PIPE_NAME_MAX {
        return Err(socket_error(format!(
            "pipe name for agent {agent_id:?} exceeds {WINDOWS_PIPE_NAME_MAX} UTF-16 code units"
        )));
    }
    Ok(name)
}

/// The address a worker reaches `agent_id`'s MCP gateway at, as `AKORT_MCP_SOCK` carries it.
pub fn agent_mcp_endpoint(state_dir: &Path, agent_id: &str) -> Result<String, PoolError> {
    #[cfg(unix)]
    {
        let path = akort_daemon_containment::containment::agent_socket_dir(state_dir, agent_id)
            .map_err(socket_error)?
            .join(MCP_SOCKET_FILE);
        path.into_os_string()
            .into_string()
            .map_err(|path| socket_error(format!("non-UTF-8 socket path {path:?}")))
    }
    #[cfg(windows)]
    {
        let _ = state_dir;
        let sid = akort_daemon_kernel::ipc::current_user_sid().map_err(socket_error)?;
        windows_agent_mcp_pipe_name(&sid, agent_id)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (state_dir, agent_id);
        Err(PoolError::Unsupported(
            "per-agent MCP sockets require Unix or Windows",
        ))
    }
}
