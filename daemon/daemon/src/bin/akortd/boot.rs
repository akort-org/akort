use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::egress::EgressPolicy;
use akort_daemon_containment::resources::Resources;
use akort_daemon_harness::provider_wiring::AccountPort;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::mesh::{PeerDaemons, SecretVault};
use akort_daemon_mesh::coord_tunnel::CoordConfig;
use akort_daemon_mesh::credentials::{CredentialError, LeaseStore};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;
use akort_providers::registry::{ProviderRegistry, RuntimeTable};
use zeroize::Zeroizing;

use super::args::Args;
use super::listeners::SocketList;
use super::writer_exit::failure_hook;
use super::{POOL_SHUTDOWN, StartupError};

/// What the store opens with; akortd never links computers, whatever the build's default says.
pub(super) fn daemon_config(
    args: &Args,
    providers: &Arc<ProviderRegistry>,
    workspaces: &Arc<WorkspaceResolver>,
    sockets: &Arc<SocketList>,
    resources: &Arc<Resources>,
) -> DaemonConfig {
    let mut config = DaemonConfig::new(&args.state_dir)
        .with_peer_daemons(PeerDaemons::HeldBack)
        .with_writer_failure_hook(failure_hook(sockets.clone()))
        .with_allow_uncontained_local_workers(args.allow_uncontained_local_workers)
        .with_workspaces(workspaces.clone())
        .with_account_providers(Arc::new(AccountPort(providers.clone())))
        .with_user_home(args.user_home.clone())
        .with_resources(resources.clone());
    #[cfg(feature = "dev-insecure-plaintext")]
    {
        config = config.with_insecure_plaintext_remote(args.allow_insecure_plaintext_remote);
    }
    if let Some(id) = &args.environment_id {
        config.environment_id = Some(id.clone());
    }
    if let Some(name) = &args.environment_name {
        config.environment_name = name.clone();
    }
    if args.seed_atlas {
        config = config.with_atlas_seed();
    }
    config
}

/// Why the store did not open; a panicked writer ends the process without any shutdown, which could wait for it.
pub(super) fn open_failure(state_dir: &std::path::Path, error: DaemonError) -> StartupError {
    let message = format!("akortd: cannot open {}: {error}", state_dir.display());
    match error {
        DaemonError::WriterPanicked => StartupError::WriterFailed(message),
        _ => StartupError::Failed(message),
    }
}

/// Stands in for a missing secret store: every read fails, so a CLIProxy launch is refused with the reason.
struct NoSecretStore;

impl NoSecretStore {
    fn refuse<T: 'static>() -> Io<'static, Result<T, DaemonError>> {
        Box::pin(async {
            Err(DaemonError::VaultUnavailable(
                "this machine has no secret store for account keys".into(),
            ))
        })
    }
}

impl SecretVault for NoSecretStore {
    fn put<'a>(&'a self, _key: &'a str, _secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Self::refuse()
    }

    fn get<'a>(&'a self, _key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Self::refuse()
    }

    fn delete<'a>(&'a self, _key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Self::refuse()
    }
}

/// Where launches read the client keys of CLIProxy accounts.
pub(super) fn client_key_vault(store: Option<Arc<LeaseStore>>) -> Arc<dyn SecretVault> {
    let vault = match &store {
        Some(store) => store.vault().cloned(),
        None => Err(CredentialError::NoVault),
    };
    vault.unwrap_or_else(|error| {
        tracing::warn!(
            code = "account_secret_store_missing",
            %error,
            "no secret store: launches of CLIProxy accounts are refused"
        );
        Arc::new(NoSecretStore)
    })
}

/// Ends a task that has no stop signal and waits until it is gone, so nothing of it runs against a closed store.
pub(super) async fn abort_and_join(name: &'static str, task: tokio::task::JoinHandle<()>) {
    task.abort();
    if let Err(error) = task.await
        && !error.is_cancelled()
    {
        tracing::error!(task = name, %error, "worker failed before shutdown");
    }
}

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
