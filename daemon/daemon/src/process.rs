//! Leases, process hosts and scopes of the containment crate, plus the effect workers of [`revocation`].

pub mod revocation;

#[cfg(unix)]
pub use akort_daemon_containment::process::signal_verified;
pub use akort_daemon_containment::process::{
    DEFAULT_RESOURCES, Liveness, ProcessHost, ProcfsHost, SignalOutcome, Topology,
    UmbrellaWorktree, admission_fenced, declare_resource, require_phase_lease,
};

pub mod cgroup {
    pub use akort_daemon_containment::process::cgroup::{
        CgroupFs, Created, JoinTarget, KIND_LEASE_SCOPE, ProcsFd, Removal, RemovalFuture,
        ScopeFence, ScopeFs, Undelegated, admit, authorized, invalidate, join_current, member_key,
        reserve, revert, self_delegated_root, uncover_agent,
    };
}
