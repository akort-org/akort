//! Worker containment of the containment crate.

#[cfg(target_os = "linux")]
pub use akort_daemon_containment::containment::planned_bwrap_mount_args;
pub use akort_daemon_containment::containment::{
    ContainedChild, ContainmentDecision, ContainmentError, ContainmentMode, ContainmentPolicy,
    ContainmentProbe, DEFAULT_BWRAP_BINARY, EGRESS_FORWARDER_PORT, ENV_AGENT_ID, ENV_AGENT_TOKEN,
    ENV_EGRESS_SOCK, ENV_MCP_SOCK, ENV_WORKTREE, JoinOutcome, NetworkMode, OwnedHandle,
    PendingLaunch, ScopeJoin, SpawnIo, WorkerPlatform, WorkerSandboxSpec, agent_home_dir,
    agent_socket_dir, ensure_agent_home_dir, ensure_agent_socket_dir,
    evaluate_worker_containment_policy, is_os_ro_mounted, launch_contained,
    probe_containment_available, resolve_contained_executable, seal_agent_token, spawn_contained,
};

pub mod egress {
    pub use akort_daemon_containment::containment::egress::{
        DnsResolver, EgressDenyReason, EgressPolicy, EgressProxyHandle, EgressResolveError,
        HostAddressProvider, IpCidr, ResolveFuture, SystemDnsResolver, SystemHostAddresses,
        enumerate_host_ips, resolve_and_validate_pinned, spawn_egress_proxy,
        try_enumerate_host_ips, validate_connect_target, validate_egress_ip,
        validate_egress_target,
    };
}
