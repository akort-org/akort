//! Local IPC of the kernel, plus bridge-token admission.

pub(crate) use crate::bound::bridge_token::admit_mint_bridge_token;
pub(crate) use akort_daemon_kernel::ipc::*;
#[cfg(windows)]
pub use akort_daemon_kernel::ipc::{
    AcceptFuture, AcceptStream, NamedPipeIncoming, NamedPipeIo, NamedPipeListener, current_user_sid,
};
pub use akort_daemon_kernel::ipc::{
    BRIDGE_TOKEN_FILE, BRIDGE_TOKEN_META_PREFIX, BridgeTokenRecord, DEFAULT_BRIDGE_TTL_SECS,
    LOCK_FILE, LocalEndpoint, MAX_BRIDGE_TTL_SECS, PENDING_RPCS, SESSION_TOKEN_FILE,
    UNIX_SOCKET_FILE, bridge_token_meta_key, bridge_token_path, current_active_bridge_token_id,
    default_local_endpoint, ensure_private_dir, lookup_bridge_token, validate_windows_sid,
    windows_pipe_name_for_sid, windows_pipe_sddl_for_sid, write_private_file,
};
#[cfg(unix)]
pub use akort_daemon_kernel::ipc::{bind_local_uds, bind_uds};
