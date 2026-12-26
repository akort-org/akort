//! Errors of the kernel.

pub use akort_daemon_kernel::error::{
    ACCOUNT_HOME_REASON, DaemonError, GuardrailEvent, GuardrailKind, NO_ROUTE_REASON,
    ROUTES_BUSY_REASON, Rejection, conflict_with, gate_blocked, invalid, issue, issue_status,
    not_found, revision_conflict, unsupported,
};
