//! Leases, process hosts and scopes of the containment crate, plus the effect workers of [`revocation`].

pub mod revocation;

#[cfg(unix)]
pub use akort_daemon_containment::process::signal_verified;
pub(crate) use akort_daemon_containment::process::*;
pub use akort_daemon_containment::process::{
    DEFAULT_RESOURCES, Liveness, ProcessHost, ProcfsHost, SignalOutcome, Topology,
    UmbrellaWorktree, admission_fenced, cgroup, declare_resource, require_phase_lease,
};
