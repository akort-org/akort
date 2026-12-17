//! Per-agent sockets under `agent-sockets/<agent_id>/`: the gateway's `mcp.sock` and, when enabled, the `egress.sock` proxy sandboxed runtimes reach the network through.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;
#[cfg(unix)]
use tokio::task::JoinHandle;

use super::CapabilitySupport;
#[cfg(unix)]
use super::adapters::claude::EGRESS_SOCKET_FILE;
use super::pool::{
    CancelOutcome, PoolError, Prepared, ProbeOutcome, ReattachRefused, Reattached, RuntimeAdapter,
    RuntimeClass, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, TurnAccepted,
    TurnAttempt, TurnReconcile, TurnRequest,
};
use crate::Io;
use crate::containment::egress::EgressPolicy;
#[cfg(unix)]
use crate::containment::egress::{EgressProxyHandle, SystemDnsResolver, spawn_egress_proxy};
use crate::harness::pool::LaunchSpec;
use crate::mcp::gateway::McpGateway;
#[cfg(unix)]
use crate::mcp::gateway::{bind_agent_mcp_uds, serve_mcp_uds_with_shutdown};

/// One agent's live listeners.
#[cfg(unix)]
struct Served {
    mcp: JoinHandle<()>,
    egress: Option<EgressProxyHandle>,
}

/// Per-agent listeners, bound on an agent's first launch and kept for the daemon's lifetime (a relaunch reuses them).
pub struct AgentSockets {
    #[cfg(unix)]
    state_dir: PathBuf,
    #[cfg(unix)]
    gateway: Arc<McpGateway>,
    /// `Some` serves `egress.sock` under this policy; `None` leaves sessions offline.
    #[cfg(unix)]
    egress: Option<EgressPolicy>,
    #[cfg(unix)]
    served: tokio::sync::Mutex<std::collections::HashMap<String, Served>>,
    stop: watch::Sender<bool>,
}

impl AgentSockets {
    pub fn new(
        state_dir: PathBuf,
        gateway: Arc<McpGateway>,
        egress: Option<EgressPolicy>,
    ) -> Arc<Self> {
        #[cfg(not(unix))]
        let _ = (state_dir, gateway, egress);
        Arc::new(Self {
            #[cfg(unix)]
            state_dir,
            #[cfg(unix)]
            gateway,
            #[cfg(unix)]
            egress,
            #[cfg(unix)]
            served: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            stop: watch::Sender::new(false),
        })
    }

    /// Binds and serves `agent_id`'s sockets unless its live listeners already do; idempotent.
    #[cfg(unix)]
    pub async fn ensure(&self, agent_id: &str) -> Result<(), PoolError> {
        let mut served = self.served.lock().await;
        if *self.stop.borrow() {
            return Err(PoolError::Launch("agent sockets are shut down".into()));
        }
        if served
            .get(agent_id)
            .is_some_and(|live| !live.mcp.is_finished())
        {
            return Ok(());
        }
        drop(served.remove(agent_id));
        let socket_error = |error: String| PoolError::Launch(format!("agent sockets: {error}"));
        let (_, listener) = bind_agent_mcp_uds(&self.state_dir, agent_id)
            .await
            .map_err(|error| socket_error(error.to_string()))?;
        let egress = match &self.egress {
            Some(policy) => {
                let dir = crate::containment::agent_socket_dir(&self.state_dir, agent_id)
                    .map_err(|error| socket_error(error.to_string()))?;
                let proxy = spawn_egress_proxy(
                    dir.join(EGRESS_SOCKET_FILE),
                    policy.clone(),
                    Arc::new(SystemDnsResolver),
                )
                .await
                .map_err(|error| socket_error(error.to_string()))?;
                Some(proxy)
            }
            None => None,
        };
        let (gateway, mut stop, agent) = (
            self.gateway.clone(),
            self.stop.subscribe(),
            agent_id.to_owned(),
        );
        let mcp = tokio::spawn(async move {
            let shutdown = async move {
                let _ = stop.wait_for(|stopped| *stopped).await;
            };
            if let Err(error) = serve_mcp_uds_with_shutdown(listener, gateway, shutdown).await {
                tracing::warn!(agent_id = %agent, %error, "agent MCP socket stopped serving");
            }
        });
        served.insert(agent_id.to_owned(), Served { mcp, egress });
        Ok(())
    }

    /// Binds and serves `agent_id`'s sockets unless its live listeners already do; idempotent.
    #[cfg(not(unix))]
    pub async fn ensure(&self, _agent_id: &str) -> Result<(), PoolError> {
        Err(PoolError::Unsupported(
            "per-agent Unix domain sockets require Unix",
        ))
    }

    /// Stops every listener, waits for them, and removes their socket files.
    #[cfg(unix)]
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        let served: Vec<(String, Served)> = self.served.lock().await.drain().collect();
        for (agent_id, live) in served {
            let _ = live.mcp.await;
            if let Ok(dir) = crate::containment::agent_socket_dir(&self.state_dir, &agent_id) {
                let _ = std::fs::remove_file(dir.join(crate::mcp::MCP_SOCKET_FILE));
            }
            if let Some(egress) = live.egress {
                egress.shutdown().await;
            }
        }
    }

    /// Stops every listener, waits for them, and removes their socket files.
    #[cfg(not(unix))]
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
    }
}

/// Wraps an adapter whose sessions need the agent's sockets: `prepare` (before every spawn and resume) ensures them.
pub struct WithAgentSockets {
    inner: Arc<dyn RuntimeAdapter>,
    sockets: Arc<AgentSockets>,
}

impl WithAgentSockets {
    pub fn new(inner: Arc<dyn RuntimeAdapter>, sockets: Arc<AgentSockets>) -> Self {
        Self { inner, sockets }
    }
}

impl RuntimeAdapter for WithAgentSockets {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn seals_agent_bearer(&self) -> bool {
        self.inner.seals_agent_bearer()
    }

    fn launch_contract(&self) -> super::pool::LaunchContract {
        self.inner.launch_contract()
    }

    fn low_memory(&self) -> CapabilitySupport {
        self.inner.low_memory()
    }

    fn reconnectable(&self) -> bool {
        self.inner.reconnectable()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            self.sockets.ensure(&key.agent_id).await?;
            self.inner.prepare(key, spec).await
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.spawn(key, spec, binding)
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.resume(key, spec, external_session_id, binding)
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.inner.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.inner.terminate(launch)
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        self.inner.deliver_turn(launch, turn)
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        self.inner.reconcile_turn(launch, intent_key)
    }

    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        self.inner.cancel_turn(launch, attempt)
    }

    fn steer_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        self.inner.steer_turn(launch, attempt, text)
    }

    fn probe<'a>(&'a self, target: &'a super::pool::ProbeTarget) -> Io<'a, ProbeOutcome> {
        self.inner.probe(target)
    }

    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        self.inner.turn_identity(launch, attempt)
    }

    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        self.inner
            .resume_tracking(launch, attempt, provider_turn_id)
    }

    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        self.inner
            .cancel_provider_turn(launch, attempt, provider_turn_id)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    #[cfg(unix)]
    use crate::containment::egress::EgressPolicy;
    #[cfg(target_os = "linux")]
    use crate::containment::{ContainmentPolicy, ENV_AGENT_TOKEN};
    #[cfg(target_os = "linux")]
    use crate::harness::adapters::claude::{ClaudeCli, ClaudeConfig, McpBridge};
    #[cfg(unix)]
    use crate::harness::session_store::test_support::{self as ts, TempDir};
    use crate::mcp::{ExternalMcpPool, McpTokenAuthority};

    #[cfg(target_os = "linux")]
    const FAKE_CLAUDE: &str =
        include_str!("../../tests/provider_adapters_e2e/fixtures/claude/fake-claude.sh");

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_claude_launch_provisions_and_serves_the_agents_sockets() {
        let id = uuid::Uuid::now_v7().to_string();
        // Short root keeps agent-sockets/<agent>/*.sock under SUN_LEN.
        let dir = TempDir(PathBuf::from(format!("/tmp/aks-{}", &id[id.len() - 10..])));
        std::fs::create_dir_all(&dir.0).unwrap();
        let daemon = crate::daemon::AkortDaemon::open(
            crate::daemon::DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock()),
        )
        .unwrap();
        let state_dir = daemon.state_dir().to_path_buf();
        let worktree = dir.0.join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let binary = dir.0.join("bin").join("claude");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A contained launch waits for the forwarder's ready byte on `--ready-fd N` (argv `egress <addr> <sock> --ready-fd N`).
        let forwarder = dir.0.join("bin").join("fake-forwarder");
        std::fs::write(
            &forwarder,
            "#!/bin/sh\nprintf R > \"/proc/self/fd/$5\"\nexec sleep 3600\n",
        )
        .unwrap();
        std::fs::set_permissions(&forwarder, std::fs::Permissions::from_mode(0o755)).unwrap();
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().unwrap(),
            ExternalMcpPool::new(),
        );
        let agent_dir = state_dir.join("agent-sockets").join("a1");
        assert!(
            !agent_dir.exists(),
            "nothing pre-creates the agent's sockets"
        );
        let sockets = AgentSockets::new(state_dir.clone(), gateway, Some(EgressPolicy::new()));
        let claude = ClaudeCli::new(
            Arc::new(crate::process::ProcfsHost),
            ClaudeConfig {
                binary,
                state_dir: Some(state_dir.clone()),
                containment: ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
                mcp_bridge: Some(McpBridge {
                    command: "/bin/true".into(),
                    args: vec!["bridge".into()],
                }),
                egress_proxy: true,
                bridge_path: Some(forwarder),
                ..ClaudeConfig::default()
            },
        );
        let adapter = WithAgentSockets::new(Arc::new(claude), sockets.clone());
        let key = ts::key("a1", "claude", "acct");
        let spec = LaunchSpec {
            cwd: worktree.clone(),
            model: Some("claude-haiku-5-5".into()),
            env: [
                (
                    "FAKE_CLAUDE_LOG".to_owned(),
                    worktree.join("claude.log").display().to_string(),
                ),
                (ENV_AGENT_TOKEN.to_owned(), "agent-token".to_owned()),
            ]
            .into(),
            scope_join: None,
        };

        let prepared = adapter.prepare(&key, &spec).await.expect("prepare");
        let launch = adapter
            .spawn(&key, &spec, &SessionBinding::fresh(prepared))
            .await
            .expect("claude spawns once its MCP socket exists");

        let socket = agent_dir.join(crate::mcp::MCP_SOCKET_FILE);
        let egress = agent_dir.join(EGRESS_SOCKET_FILE);
        assert!(egress.exists(), "the egress proxy is bound for the agent");
        let mut stream = tokio::net::UnixStream::connect(&socket)
            .await
            .expect("the agent's MCP socket accepts connections");
        stream
            .write_all(b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(
            response.starts_with("HTTP/1.1 401"),
            "the gateway answers and requires the agent's bearer: {response}"
        );
        assert_eq!(sockets.ensure("a1").await, Ok(()), "idempotent");

        adapter.terminate(&launch).await.expect("terminate");
        sockets.shutdown().await;
        assert!(!socket.exists() && !egress.exists());
        daemon.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_sockets_bind_serve_and_clean_up_on_unix() {
        let id = uuid::Uuid::now_v7().to_string();
        // Short root keeps agent-sockets/<agent>/*.sock under SUN_LEN.
        let dir = TempDir(PathBuf::from(format!("/tmp/aku-{}", &id[id.len() - 10..])));
        std::fs::create_dir_all(&dir.0).unwrap();
        let daemon = crate::daemon::AkortDaemon::open(
            crate::daemon::DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock()),
        )
        .unwrap();
        let state_dir = daemon.state_dir().to_path_buf();
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().unwrap(),
            ExternalMcpPool::new(),
        );
        let sockets = AgentSockets::new(state_dir.clone(), gateway, Some(EgressPolicy::new()));
        sockets.ensure("a1").await.expect("ensure");

        let agent_dir = state_dir.join("agent-sockets").join("a1");
        let socket = agent_dir.join(crate::mcp::MCP_SOCKET_FILE);
        let egress = agent_dir.join(EGRESS_SOCKET_FILE);
        assert!(egress.exists(), "the egress proxy is bound for the agent");
        let mut stream = tokio::net::UnixStream::connect(&socket)
            .await
            .expect("the agent's MCP socket accepts connections");
        stream
            .write_all(b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(
            response.starts_with("HTTP/1.1 401"),
            "the gateway answers and requires the agent's bearer: {response}"
        );
        assert_eq!(sockets.ensure("a1").await, Ok(()), "idempotent");

        sockets.shutdown().await;
        assert!(!socket.exists(), "mcp.sock is removed on shutdown");
        assert!(!egress.exists(), "egress.sock is removed on shutdown");
        daemon.shutdown();
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn ensure_reports_unsupported_on_non_unix_platforms() {
        let dir = crate::harness::session_store::test_support::TempDir::new("agent-sockets");
        let daemon = crate::daemon::AkortDaemon::open(
            crate::daemon::DaemonConfig::new(dir.0.join("state"))
                .with_clock(crate::harness::session_store::test_support::clock()),
        )
        .expect("open daemon");
        let state_dir = daemon.state_dir().to_path_buf();
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().unwrap(),
            ExternalMcpPool::new(),
        );
        let sockets = AgentSockets::new(state_dir, gateway, None);
        let error = sockets.ensure("a1").await.expect_err("unsupported");
        assert!(
            matches!(error, PoolError::Unsupported(_)),
            "expected Unsupported, got {error:?}"
        );
        sockets.shutdown().await;
        let error = sockets
            .ensure("a1")
            .await
            .expect_err("unsupported after shutdown");
        assert!(
            matches!(error, PoolError::Unsupported(_)),
            "expected Unsupported after shutdown, got {error:?}"
        );
        daemon.shutdown();
    }
}
