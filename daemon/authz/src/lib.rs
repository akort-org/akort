//! Service-layer authorization: roles, scopes and tool permissions.

#[doc(hidden)]
pub mod agent_tokens;
pub mod authz;
pub mod mcp {
    pub mod catalog;
}
#[doc(hidden)]
pub mod mcp_config;
#[doc(hidden)]
pub mod mcp_error;
#[doc(hidden)]
pub mod review_binding;
#[doc(hidden)]
pub mod role_config;
#[doc(hidden)]
pub mod selection;
#[doc(hidden)]
pub mod waiver;

#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::import_scope;
use akort_daemon_kernel::{
    DaemonError, clock, error, identity, ipc, paging, staging, state, storage, transcript,
    transcript_work,
};
