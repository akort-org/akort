//! The daemon of the runtime crate.

pub(crate) use akort_daemon_runtime::daemon::*;
pub use akort_daemon_runtime::daemon::{
    Actor, Admission, AdmitFuture, AkortDaemon, Command, CommandIdentity,
    DEFAULT_IDLE_HIBERNATE_SECS, DEFAULT_RAM_HIGH_WATERMARK_PCT, DEFAULT_RAM_LOW_WATERMARK_PCT,
    DaemonConfig, DaemonInstance, LOCK_FILE, PeerTransport, SESSION_TOKEN_FILE, SettledHook,
    UNIX_SOCKET_FILE, UpdateResumeCandidates, acquire_preflight_state_lock, credential_digest,
    instance_gone, validate_plaintext_listener,
};
