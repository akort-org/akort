use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::egress::EgressPolicy;
use akort_daemon_mesh::coord_tunnel::CoordConfig;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_providers::registry::RuntimeTable;

use super::POOL_SHUTDOWN;

/// Mode 2 serves paired clients' commits, so it opens only after boot reconciliation succeeded.
pub(super) async fn boot_then_mode2<T>(
    daemon: &Arc<AkortDaemon>,
    boot: impl Future<Output = Result<(), String>>,
    config: CoordConfig,
    start: impl FnOnce(
        &Arc<AkortDaemon>,
        CoordConfig,
    ) -> Result<T, akort_daemon_kernel::error::DaemonError>,
) -> Result<T, String> {
    boot.await?;
    start(daemon, config).map_err(|error| format!("cannot start Mode 2: {error}"))
}

/// Leaves adapters unwrapped: per-agent sockets need Unix sockets or Windows named pipes, and wrapping would fail every prepare (including `local-v1`).
#[cfg(not(any(unix, windows)))]
pub(super) fn wrap_adapters_with_agent_sockets(
    adapters: RuntimeTable,
    agent_sockets: &Arc<akort_daemon_harness::agent_sockets::AgentSockets>,
) -> RuntimeTable {
    let _ = agent_sockets;
    adapters
}

/// Wraps every registered adapter so its `prepare` ensures the agent's `mcp.sock` and egress proxy before any spawn or resume.
#[cfg(any(unix, windows))]
pub(super) fn wrap_adapters_with_agent_sockets(
    adapters: RuntimeTable,
    agent_sockets: &Arc<akort_daemon_harness::agent_sockets::AgentSockets>,
) -> RuntimeTable {
    adapters.map(|adapter| {
        Arc::new(akort_daemon_harness::agent_sockets::WithAgentSockets::new(
            adapter,
            agent_sockets.clone(),
        ))
    })
}

/// Drains every task/resource started before boot, mirroring the normal shutdown path.
pub(super) async fn drain_boot_failure(
    daemon: &Arc<AkortDaemon>,
    hibernator: &akort_daemon_harness::hibernation::Hibernator,
    agent_sockets: &akort_daemon_harness::agent_sockets::AgentSockets,
    mcp_gateway: &akort_daemon_mcp::mcp::McpGateway,
    mcp_drain_consumer: akort_daemon_mcp::mcp::drain::McpDrainConsumer,
    turn_ledger: &akort_daemon_harness::settle::TurnLedger,
    mesh_sweep: tokio::task::JoinHandle<()>,
) {
    let now = tokio::time::Instant::now();
    akort_daemon_harness::runner::shutdown_dispatch(
        hibernator,
        None,
        now + akort_daemon_harness::hibernation::RESUME_DRAIN,
        now + 2 * akort_daemon_harness::hibernation::RESUME_DRAIN,
    )
    .await;
    agent_sockets.shutdown().await;
    mcp_gateway
        .pool()
        .shutdown(tokio::time::Instant::now() + POOL_SHUTDOWN)
        .await;
    mcp_drain_consumer.stop().await;
    turn_ledger.flush_durably().await;
    daemon.shutdown();
    let _ = mesh_sweep.await;
}

/// Joins the tasks that move worktrees or resolve moves; one that outlives `limit` is dropped, which kills its git child.
pub(super) async fn join_lane_movers<const N: usize>(
    tasks: [(&'static str, tokio::task::JoinHandle<()>); N],
    limit: Duration,
) {
    let deadline = tokio::time::Instant::now() + limit;
    for (name, mut task) in tasks {
        match tokio::time::timeout_at(deadline, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(task = name, %error, "worker failed before shutdown"),
            Err(_) => {
                tracing::error!(
                    task = name,
                    ?limit,
                    "worker did not stop in time; ending it and its git, the next boot resolves any journaled move"
                );
                task.abort();
                // The lock may be released only once the task, and with it the git child, is gone.
                let _ = task.await;
            }
        }
    }
}

/// A startup check that `dir` is a real (not symlinked) writable cgroup v2 directory this process may delegate leases into.
#[cfg(target_os = "linux")]
pub(super) fn probe_cgroup_delegation(dir: &std::path::Path) -> Result<(), String> {
    use rustix::fs::{Access, AtFlags, FsWord, Mode, OFlags};

    const CGROUP2_SUPER_MAGIC: FsWord = 0x6367_7270;
    let open = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(dir, open, Mode::empty())
        .map_err(|error| format!("cannot open {}: {error}", dir.display()))?;
    let fs = rustix::fs::fstatfs(&fd)
        .map_err(|error| format!("cannot stat {}: {error}", dir.display()))?;
    if fs.f_type != CGROUP2_SUPER_MAGIC {
        return Err(format!("{} is not on a cgroup v2 mount", dir.display()));
    }
    for leaf in [".", "cgroup.procs"] {
        rustix::fs::accessat(&fd, leaf, Access::WRITE_OK, AtFlags::empty()).map_err(|error| {
            format!(
                "{} is not delegated to this user ({leaf}: {error})",
                dir.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn probe_cgroup_delegation(_dir: &std::path::Path) -> Result<(), String> {
    Err("cgroup v2 delegation is unsupported on this OS".to_owned())
}

/// Egress policy for sandboxed workers: private and loopback stay denied except these exact operator-trusted `ip:port`s.
pub(super) fn egress_policy(trusted: &[SocketAddr]) -> EgressPolicy {
    trusted.iter().fold(EgressPolicy::new(), |policy, addr| {
        policy.with_trusted_upstream(*addr)
    })
}
