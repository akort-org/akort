//! The gRPC server of the runtime crate.

#[cfg(windows)]
pub use akort_daemon_runtime::server::serve_named_pipe_with_shutdown;
pub(crate) use akort_daemon_runtime::server::*;
pub use akort_daemon_runtime::server::{
    ACTOR_HEADER, AkortService, CREDENTIAL_HEADER, DEVICE_HEADER, peer_addr, serve,
    serve_with_shutdown,
};
#[cfg(unix)]
pub use akort_daemon_runtime::server::{
    bind_uds, serve_uds_with_shutdown, serve_unix_listener_with_shutdown,
};
