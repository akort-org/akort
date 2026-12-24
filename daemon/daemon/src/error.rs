//! Errors of the kernel.

pub use akort_daemon_kernel::error::{
    DaemonError, GuardrailEvent, GuardrailKind, Rejection, conflict_with, gate_blocked, invalid,
    issue, issue_status, not_found, revision_conflict, unsupported,
};
