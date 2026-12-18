//! Per-agent MCP endpoints (`agent-sockets/<agent_id>/mcp.sock` on Unix, a current-user named pipe on Windows) and, on
//! Unix when enabled, the `egress.sock` proxy sandboxed runtimes reach the network through.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::watch;
#[cfg(any(unix, windows))]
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
use crate::containment::ENV_MCP_SOCK;
use crate::containment::egress::EgressPolicy;
#[cfg(unix)]
use crate::containment::egress::{EgressProxyHandle, SystemDnsResolver, spawn_egress_proxy};
use crate::harness::pool::LaunchSpec;
use crate::mcp::gateway::McpGateway;
#[cfg(unix)]
use crate::mcp::gateway::{bind_agent_mcp_uds, serve_mcp_uds_with_shutdown};

/// Windows caps a full named pipe path at 256 characters.
const WINDOWS_PIPE_NAME_MAX: usize = 256;

fn socket_error(error: impl std::fmt::Display) -> PoolError {
    PoolError::Launch(format!("agent sockets: {error}"))
}

/// `\\.\pipe\akortd-<SID>-mcp-<agent_id>`: the agent's MCP pipe, scoped to the daemon user's SID.
pub fn windows_agent_mcp_pipe_name(sid: &str, agent_id: &str) -> Result<String, PoolError> {
    let sid = crate::ipc::validate_windows_sid(sid).map_err(socket_error)?;
    // `agent_socket_dir` is the one agent_id validator; the joined path is discarded.
    crate::containment::agent_socket_dir(Path::new(""), agent_id).map_err(socket_error)?;
    let name = format!(r"\\.\pipe\akortd-{sid}-mcp-{agent_id}");
    if name.encode_utf16().count() > WINDOWS_PIPE_NAME_MAX {
        return Err(socket_error(format!(
            "pipe name for agent {agent_id:?} exceeds {WINDOWS_PIPE_NAME_MAX} UTF-16 code units"
        )));
    }
    Ok(name)
}

/// The address a worker reaches `agent_id`'s MCP gateway at, as `AKORT_MCP_SOCK` carries it.
pub fn agent_mcp_endpoint(state_dir: &Path, agent_id: &str) -> Result<String, PoolError> {
    #[cfg(unix)]
    {
        let path = crate::containment::agent_socket_dir(state_dir, agent_id)
            .map_err(socket_error)?
            .join(crate::mcp::MCP_SOCKET_FILE);
        path.into_os_string()
            .into_string()
            .map_err(|path| socket_error(format!("non-UTF-8 socket path {path:?}")))
    }
    #[cfg(windows)]
    {
        let _ = state_dir;
        let sid = crate::ipc::current_user_sid().map_err(socket_error)?;
        windows_agent_mcp_pipe_name(&sid, agent_id)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (state_dir, agent_id);
        Err(PoolError::Unsupported(
            "per-agent MCP sockets require Unix or Windows",
        ))
    }
}

/// One agent's live listeners.
#[cfg(any(unix, windows))]
struct Served {
    mcp: JoinHandle<()>,
    #[cfg(unix)]
    egress: Option<EgressProxyHandle>,
}

/// Per-agent listeners, bound on an agent's first launch and kept for the daemon's lifetime (a relaunch reuses them).
pub struct AgentSockets {
    state_dir: PathBuf,
    #[cfg(any(unix, windows))]
    gateway: Arc<McpGateway>,
    /// `Some` serves `egress.sock` under this policy; `None` leaves sessions offline.
    #[cfg(unix)]
    egress: Option<EgressPolicy>,
    #[cfg(any(unix, windows))]
    served: tokio::sync::Mutex<std::collections::HashMap<String, Served>>,
    stop: watch::Sender<bool>,
}

impl AgentSockets {
    pub fn new(
        state_dir: PathBuf,
        gateway: Arc<McpGateway>,
        egress: Option<EgressPolicy>,
    ) -> Arc<Self> {
        #[cfg(not(any(unix, windows)))]
        let _ = gateway;
        #[cfg(not(unix))]
        let _ = egress;
        Arc::new(Self {
            state_dir,
            #[cfg(any(unix, windows))]
            gateway,
            #[cfg(unix)]
            egress,
            #[cfg(any(unix, windows))]
            served: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            stop: watch::Sender::new(false),
        })
    }

    pub fn endpoint_for(&self, agent_id: &str) -> Result<String, PoolError> {
        agent_mcp_endpoint(&self.state_dir, agent_id)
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
        let (_, listener) = bind_agent_mcp_uds(&self.state_dir, agent_id)
            .await
            .map_err(socket_error)?;
        let egress = match &self.egress {
            Some(policy) => {
                let dir = crate::containment::agent_socket_dir(&self.state_dir, agent_id)
                    .map_err(socket_error)?;
                let proxy = spawn_egress_proxy(
                    dir.join(EGRESS_SOCKET_FILE),
                    policy.clone(),
                    Arc::new(SystemDnsResolver),
                )
                .await
                .map_err(socket_error)?;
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

    /// Binds and serves `agent_id`'s MCP pipe unless its live listener already does; idempotent.
    #[cfg(windows)]
    pub async fn ensure(&self, agent_id: &str) -> Result<(), PoolError> {
        use std::future::IntoFuture;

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
        let sid = crate::ipc::current_user_sid().map_err(socket_error)?;
        let (listener, fatal) = AgentPipeListener::bind(&sid, agent_id)?;
        let (router, mut stop, agent) = (
            self.gateway.router(),
            self.stop.subscribe(),
            agent_id.to_owned(),
        );
        let mcp = tokio::spawn(async move {
            let serve = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop.wait_for(|stopped| *stopped).await;
                })
                .into_future();
            tokio::select! {
                result = serve => if let Err(error) = result {
                    tracing::warn!(agent_id = %agent, %error, "agent MCP pipe stopped serving");
                },
                Ok(error) = fatal => {
                    tracing::warn!(agent_id = %agent, %error, "agent MCP pipe stopped accepting");
                }
            }
        });
        served.insert(agent_id.to_owned(), Served { mcp });
        Ok(())
    }

    /// Binds and serves `agent_id`'s sockets unless its live listeners already do; idempotent.
    #[cfg(not(any(unix, windows)))]
    pub async fn ensure(&self, _agent_id: &str) -> Result<(), PoolError> {
        Err(PoolError::Unsupported(
            "per-agent MCP sockets require Unix or Windows",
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

    /// Stops every listener and waits for them; a pipe vanishes with its last handle.
    #[cfg(windows)]
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        self.gateway.close_all_sse_streams();
        let served: Vec<(String, Served)> = self.served.lock().await.drain().collect();
        for (_, live) in served {
            let _ = live.mcp.await;
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
    }
}

/// An agent's MCP pipe for `axum::serve`; a failed rollover is reported once on `fatal` and the listener stops accepting.
#[cfg(windows)]
struct AgentPipeListener {
    name: String,
    sddl: String,
    next: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
    fatal: Option<tokio::sync::oneshot::Sender<std::io::Error>>,
}

#[cfg(windows)]
impl AgentPipeListener {
    /// `first_pipe_instance` refuses a squatter; the DACL admits the daemon user alone and remote clients are rejected.
    fn bind(
        sid: &str,
        agent_id: &str,
    ) -> Result<(Self, tokio::sync::oneshot::Receiver<std::io::Error>), PoolError> {
        let name = windows_agent_mcp_pipe_name(sid, agent_id)?;
        let sddl = crate::ipc::windows_pipe_sddl_for_sid(sid).map_err(socket_error)?;
        let first = crate::ipc::create_pipe_instance(&name, &sddl, true).map_err(socket_error)?;
        let (fatal, fatal_rx) = tokio::sync::oneshot::channel();
        let listener = Self {
            name,
            sddl,
            next: Some(first),
            fatal: Some(fatal),
        };
        Ok((listener, fatal_rx))
    }

    async fn try_accept(
        &mut self,
    ) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let terminated = || std::io::Error::other("agent MCP pipe listener already terminated");
        loop {
            let connected = self.next.as_ref().ok_or_else(terminated)?.connect().await;
            let current = self.next.take().ok_or_else(terminated)?;
            self.next = Some(crate::ipc::create_pipe_instance(
                &self.name, &self.sddl, false,
            )?);
            match connected {
                Ok(()) => return Ok(current),
                Err(error) if pipe_client_gone(&error) => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

/// The client connected and left before `ConnectNamedPipe` returned (`ERROR_NO_DATA`, `ERROR_PIPE_NOT_CONNECTED`).
#[cfg(windows)]
fn pipe_client_gone(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(232 | 233))
        || matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
        )
}

#[cfg(windows)]
impl axum::serve::Listener for AgentPipeListener {
    type Io = tokio::net::windows::named_pipe::NamedPipeServer;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.try_accept().await {
            Ok(io) => (io, ()),
            Err(error) => {
                self.next = None;
                if let Some(fatal) = self.fatal.take() {
                    let _ = fatal.send(error);
                }
                std::future::pending().await
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(())
    }
}

/// `spec` with `AKORT_MCP_SOCK` naming the agent's endpoint, unless the caller already set it.
fn with_mcp_endpoint(
    sockets: &AgentSockets,
    agent_id: &str,
    spec: &LaunchSpec,
) -> Result<LaunchSpec, PoolError> {
    let mut spec = spec.clone();
    if !spec.env.contains_key(ENV_MCP_SOCK) {
        spec.env
            .insert(ENV_MCP_SOCK.to_owned(), sockets.endpoint_for(agent_id)?);
    }
    Ok(spec)
}

/// Wraps an adapter whose sessions need the agent's sockets: `prepare` (before every spawn and resume) ensures them, and
/// every launch step sees `AKORT_MCP_SOCK` naming the agent's endpoint.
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
            let spec = with_mcp_endpoint(&self.sockets, &key.agent_id, spec)?;
            self.inner.prepare(key, &spec).await
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let spec = with_mcp_endpoint(&self.sockets, &key.agent_id, spec)?;
            self.inner.spawn(key, &spec, binding).await
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let spec = with_mcp_endpoint(&self.sockets, &key.agent_id, spec)?;
            self.inner
                .resume(key, &spec, external_session_id, binding)
                .await
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            // Rebind agent sockets before reattaching; map failures to Mismatch, never Absent.
            if let Err(error) = self.sockets.ensure(&key.agent_id).await {
                tracing::warn!(
                    agent_id = %key.agent_id,
                    %error,
                    "failed to rebind agent sockets before reattach"
                );
                return Err(ReattachRefused::Mismatch);
            }
            self.inner.reattach(key, binding).await
        })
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

    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

    #[test]
    fn windows_agent_mcp_pipe_name_scopes_the_pipe_to_the_sid_and_agent() {
        assert_eq!(
            windows_agent_mcp_pipe_name(SID, "a1").as_deref(),
            Ok(r"\\.\pipe\akortd-S-1-5-21-1004336348-1177238915-682003330-1001-mcp-a1")
        );
    }

    #[test]
    fn windows_agent_mcp_pipe_name_rejects_unsafe_agent_ids() {
        for agent_id in ["", r"a\b", "a/b", "..", ".", "a\0b"] {
            assert!(
                matches!(
                    windows_agent_mcp_pipe_name(SID, agent_id),
                    Err(PoolError::Launch(_))
                ),
                "{agent_id:?} must be rejected"
            );
        }
    }

    #[test]
    fn windows_agent_mcp_pipe_name_rejects_malformed_sids() {
        for sid in ["", "S-1-x", "S-1-5", r"S-1-5-21\evil", "S-1-5-21-01"] {
            assert!(
                matches!(
                    windows_agent_mcp_pipe_name(sid, "a1"),
                    Err(PoolError::Launch(_))
                ),
                "{sid:?} must be rejected"
            );
        }
    }

    #[test]
    fn windows_agent_mcp_pipe_name_caps_the_name_at_256_characters() {
        let prefix = windows_agent_mcp_pipe_name(SID, "a").unwrap().len() - 1;
        let fits = "x".repeat(WINDOWS_PIPE_NAME_MAX - prefix);
        assert_eq!(
            windows_agent_mcp_pipe_name(SID, &fits).map(|name| name.len()),
            Ok(WINDOWS_PIPE_NAME_MAX)
        );
        let over = "x".repeat(WINDOWS_PIPE_NAME_MAX - prefix + 1);
        assert!(matches!(
            windows_agent_mcp_pipe_name(SID, &over),
            Err(PoolError::Launch(_))
        ));
    }

    #[test]
    fn windows_agent_mcp_pipe_name_counts_utf16_code_units_for_non_bmp_ids() {
        let prefix = windows_agent_mcp_pipe_name(SID, "a").unwrap().len() - 1;
        let fits = format!("{}😀", "x".repeat(WINDOWS_PIPE_NAME_MAX - prefix - 2));
        assert_eq!(
            windows_agent_mcp_pipe_name(SID, &fits).map(|name| name.encode_utf16().count()),
            Ok(WINDOWS_PIPE_NAME_MAX)
        );
        let over = format!("{}😀", "x".repeat(WINDOWS_PIPE_NAME_MAX - prefix - 1));
        assert_eq!(over.chars().count() + prefix, WINDOWS_PIPE_NAME_MAX);
        assert!(matches!(
            windows_agent_mcp_pipe_name(SID, &over),
            Err(PoolError::Launch(_))
        ));
    }

    /// Records the `AKORT_MCP_SOCK` each launch step sees, then refuses the launch.
    #[derive(Default)]
    struct EnvProbe {
        seen: parking_lot::Mutex<Vec<(&'static str, Option<String>)>>,
    }

    impl EnvProbe {
        fn record(&self, step: &'static str, spec: &LaunchSpec) {
            self.seen
                .lock()
                .push((step, spec.env.get(ENV_MCP_SOCK).cloned()));
        }
    }

    impl RuntimeAdapter for EnvProbe {
        fn adapter_key(&self) -> &'static str {
            "probe"
        }

        fn runtime_class(&self) -> RuntimeClass {
            RuntimeClass::InProcess
        }

        fn prepare<'a>(
            &'a self,
            _key: &'a SessionKey,
            spec: &'a LaunchSpec,
        ) -> Io<'a, Result<Prepared, PoolError>> {
            self.record("prepare", spec);
            Box::pin(async { Ok(Prepared::default()) })
        }

        fn spawn<'a>(
            &'a self,
            _key: &'a SessionKey,
            spec: &'a LaunchSpec,
            _binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.record("spawn", spec);
            Box::pin(async { Err(PoolError::Launch("probe".into())) })
        }

        fn resume<'a>(
            &'a self,
            _key: &'a SessionKey,
            spec: &'a LaunchSpec,
            _external_session_id: &'a str,
            _binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.record("resume", spec);
            Box::pin(async { Err(PoolError::Launch("probe".into())) })
        }

        fn reattach<'a>(
            &'a self,
            _key: &'a SessionKey,
            _binding: &'a SessionBinding,
        ) -> Io<'a, Result<Reattached, ReattachRefused>> {
            Box::pin(async { Err(ReattachRefused::NotReconnectable) })
        }

        fn terminate<'a>(
            &'a self,
            _launch: &'a SessionLaunch,
        ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
            Box::pin(async { Ok(TerminateOutcome::NotRunning) })
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn with_agent_sockets_hands_every_launch_step_the_agents_mcp_endpoint() {
        let id = uuid::Uuid::now_v7().to_string();
        // Short root keeps agent-sockets/<agent>/*.sock under SUN_LEN.
        let dir = crate::harness::session_store::test_support::TempDir(
            std::env::temp_dir().join(format!("ake-{}", &id[id.len() - 10..])),
        );
        std::fs::create_dir_all(&dir.0).unwrap();
        let daemon = crate::daemon::AkortDaemon::open(
            crate::daemon::DaemonConfig::new(dir.0.join("state"))
                .with_clock(crate::harness::session_store::test_support::clock()),
        )
        .unwrap();
        let state_dir = daemon.state_dir().to_path_buf();
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().unwrap(),
            ExternalMcpPool::new(),
        );
        let sockets = AgentSockets::new(state_dir.clone(), gateway, None);
        let probe = Arc::new(EnvProbe::default());
        let adapter = WithAgentSockets::new(probe.clone(), sockets.clone());
        let key = crate::harness::session_store::test_support::key("a1", "probe", "acct");
        let spec = LaunchSpec::default();
        let binding = SessionBinding::fresh(Prepared::default());

        let prepared = adapter.prepare(&key, &spec).await.expect("prepare");
        let _ = adapter.spawn(&key, &spec, &binding).await;
        let _ = adapter.resume(&key, &spec, "ext", &binding).await;
        let overridden = LaunchSpec {
            env: [(ENV_MCP_SOCK.to_owned(), "explicit".to_owned())].into(),
            ..LaunchSpec::default()
        };
        let _ = adapter.spawn(&key, &overridden, &binding).await;

        let endpoint = agent_mcp_endpoint(&state_dir, "a1").unwrap();
        #[cfg(unix)]
        assert_eq!(
            PathBuf::from(&endpoint),
            state_dir
                .join("agent-sockets")
                .join("a1")
                .join(crate::mcp::MCP_SOCKET_FILE)
        );
        #[cfg(windows)]
        assert!(endpoint.starts_with(r"\\.\pipe\akortd-S-1-") && endpoint.ends_with("-mcp-a1"));
        assert_eq!(prepared, Prepared::default());
        assert_eq!(
            *probe.seen.lock(),
            vec![
                ("prepare", Some(endpoint.clone())),
                ("spawn", Some(endpoint.clone())),
                ("resume", Some(endpoint)),
                ("spawn", Some("explicit".to_owned())),
            ],
            "the endpoint reaches every step; an explicit value is kept"
        );
        assert!(spec.env.is_empty(), "the caller's spec is left untouched");

        let bad = crate::harness::session_store::test_support::key("..", "probe", "acct");
        assert!(matches!(
            adapter.spawn(&bad, &spec, &binding).await,
            Err(PoolError::Launch(message)) if message.starts_with("agent sockets:")
        ));
        assert_eq!(
            probe.seen.lock().len(),
            4,
            "a rejected agent id never launches"
        );

        sockets.shutdown().await;
        daemon.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reattach_rebinds_agent_sockets_after_restart() {
        struct ReattachProbe {
            mcp_socket: PathBuf,
            egress_socket: PathBuf,
            saw_sockets_bound: parking_lot::Mutex<Vec<bool>>,
        }

        impl RuntimeAdapter for ReattachProbe {
            fn adapter_key(&self) -> &'static str {
                "probe"
            }

            fn runtime_class(&self) -> RuntimeClass {
                RuntimeClass::PerSessionSubprocess
            }

            fn reconnectable(&self) -> bool {
                true
            }

            fn spawn<'a>(
                &'a self,
                _key: &'a SessionKey,
                _spec: &'a LaunchSpec,
                _binding: &'a SessionBinding,
            ) -> Io<'a, Result<SessionLaunch, PoolError>> {
                Box::pin(async { Err(PoolError::Launch("unused".into())) })
            }

            fn resume<'a>(
                &'a self,
                _key: &'a SessionKey,
                _spec: &'a LaunchSpec,
                _external_session_id: &'a str,
                _binding: &'a SessionBinding,
            ) -> Io<'a, Result<SessionLaunch, PoolError>> {
                Box::pin(async { Err(PoolError::Launch("unused".into())) })
            }

            fn reattach<'a>(
                &'a self,
                _key: &'a SessionKey,
                binding: &'a SessionBinding,
            ) -> Io<'a, Result<Reattached, ReattachRefused>> {
                let bound = self.mcp_socket.exists() && self.egress_socket.exists();
                self.saw_sockets_bound.lock().push(bound);
                let launch = SessionLaunch {
                    pid: Some(42),
                    start_identity: Some("start-1".into()),
                    external_session_id: "ext-1".into(),
                    control_channel_uri: binding.control_channel_uri.clone(),
                    session_bind_token: binding.session_bind_token.clone(),
                    process_group_token: None,
                };
                let session_gen = binding.session_gen;
                Box::pin(async move {
                    Ok(Reattached {
                        launch,
                        session_gen,
                    })
                })
            }

            fn terminate<'a>(
                &'a self,
                _launch: &'a SessionLaunch,
            ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
                Box::pin(async { Ok(TerminateOutcome::NotRunning) })
            }
        }

        let id = uuid::Uuid::now_v7().to_string();
        let dir = TempDir(PathBuf::from(format!("/tmp/akr-{}", &id[id.len() - 10..])));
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
        let agent_dir = state_dir.join("agent-sockets").join("a1");
        let mcp_socket = agent_dir.join(crate::mcp::MCP_SOCKET_FILE);
        let egress_socket = agent_dir.join(EGRESS_SOCKET_FILE);

        // First daemon instance binds sockets, then shuts down (removing listeners).
        let sockets1 = AgentSockets::new(
            state_dir.clone(),
            gateway.clone(),
            Some(EgressPolicy::new()),
        );
        sockets1.ensure("a1").await.expect("initial ensure");
        sockets1.shutdown().await;
        assert!(!mcp_socket.exists() && !egress_socket.exists());

        // Restarted daemon creates fresh AgentSockets and reattaches.
        let sockets2 = AgentSockets::new(state_dir, gateway, Some(EgressPolicy::new()));
        let probe = Arc::new(ReattachProbe {
            mcp_socket: mcp_socket.clone(),
            egress_socket: egress_socket.clone(),
            saw_sockets_bound: parking_lot::Mutex::new(Vec::new()),
        });
        let adapter = WithAgentSockets::new(probe.clone(), sockets2.clone());
        let key = ts::key("a1", "probe", "acct");
        let binding = SessionBinding {
            resume_attempt_id: "r1".into(),
            session_gen: 1,
            session_bind_token: "bind-1".into(),
            control_channel_uri: Some("unix:///tmp/shim.sock".into()),
        };

        let reattached = adapter
            .reattach(&key, &binding)
            .await
            .expect("reattach should succeed after rebinding sockets");
        assert_eq!(reattached.session_gen, 1);
        assert_eq!(
            *probe.saw_sockets_bound.lock(),
            vec![true],
            "sockets must be rebound BEFORE inner.reattach runs"
        );
        let mut stream = tokio::net::UnixStream::connect(&mcp_socket)
            .await
            .expect("rebound mcp.sock accepts connections");
        stream
            .write_all(b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 401"), "{response}");

        // Once sockets are shut down, ensure fails and reattach maps it to Mismatch (never Absent).
        sockets2.shutdown().await;
        let refused = adapter.reattach(&key, &binding).await;
        assert_eq!(refused, Err(ReattachRefused::Mismatch));
        assert_eq!(
            probe.saw_sockets_bound.lock().len(),
            1,
            "inner.reattach must not run when sockets.ensure fails"
        );
        daemon.shutdown();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn agent_pipes_bind_serve_and_stop_on_windows() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ClientOptions;

        let dir = crate::harness::session_store::test_support::TempDir::new("agent-pipes");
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
        let agent_id = format!("a-{}", uuid::Uuid::now_v7());
        sockets.ensure(&agent_id).await.expect("ensure");
        let pipe = sockets.endpoint_for(&agent_id).expect("endpoint");

        let squatter = crate::ipc::create_pipe_instance(
            &pipe,
            &crate::ipc::windows_pipe_sddl_for_sid(&crate::ipc::current_user_sid().unwrap())
                .unwrap(),
            true,
        );
        assert!(
            squatter.is_err(),
            "the first instance refuses a second owner"
        );

        for _ in 0..2 {
            let mut client = ClientOptions::new()
                .open(&pipe)
                .expect("the agent's MCP pipe accepts connections");
            client
                .write_all(b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert!(
                response.starts_with("HTTP/1.1 401"),
                "the gateway answers and requires the agent's bearer: {response}"
            );
        }
        assert_eq!(sockets.ensure(&agent_id).await, Ok(()), "idempotent");

        sockets.shutdown().await;
        assert!(
            ClientOptions::new().open(&pipe).is_err(),
            "the pipe is gone once its listener stops"
        );
        assert!(matches!(
            sockets.ensure(&agent_id).await,
            Err(PoolError::Launch(_))
        ));
        daemon.shutdown();
    }

    #[cfg(not(any(unix, windows)))]
    #[tokio::test]
    async fn ensure_reports_unsupported_without_unix_or_windows() {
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
        assert!(matches!(
            sockets.endpoint_for("a1"),
            Err(PoolError::Unsupported(_))
        ));
        sockets.shutdown().await;
        daemon.shutdown();
    }
}
