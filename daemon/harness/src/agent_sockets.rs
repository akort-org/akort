//! Per-agent MCP endpoints (`agent-sockets/<agent_id>/mcp.sock` on Unix, a current-user named pipe on Windows) and, on
//! Unix when enabled, the `egress.sock` proxy sandboxed runtimes reach the network through.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;
#[cfg(any(unix, windows))]
use tokio::task::JoinHandle;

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
use crate::mcp::gateway::McpGateway;
#[cfg(unix)]
use crate::mcp::gateway::{bind_agent_mcp_uds, serve_mcp_uds_with_shutdown};
use crate::pool::LaunchSpec;
pub(crate) use crate::providers::core::agent_endpoint::socket_error;
pub use crate::providers::core::agent_endpoint::{agent_mcp_endpoint, windows_agent_mcp_pipe_name};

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

    fn attachments_readable(&self, launch: &SessionLaunch) -> Result<(), String> {
        self.inner.attachments_readable(launch)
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
mod tests;
