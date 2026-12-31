//! Per-agent MCP endpoints (`agent-sockets/<agent_id>/mcp.sock` on Unix, a current-user named pipe on Windows) and, on
//! Unix when enabled, the `egress.sock` proxy sandboxed runtimes reach the network through.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;
#[cfg(any(unix, windows))]
use tokio::task::JoinHandle;

#[cfg(unix)]
use super::adapters::claude::EGRESS_SOCKET_FILE;
use super::pool::{AccountStamp, LaunchSpec, PoolError, SessionKey};
use crate::containment::ENV_MCP_SOCK;
use crate::containment::egress::EgressPolicy;
use crate::mcp::gateway::McpGateway;
#[cfg(unix)]
use crate::mcp::gateway::{bind_agent_mcp_uds, serve_mcp_uds_with_shutdown};
pub(crate) use crate::providers::core::agent_endpoint::socket_error;
pub use crate::providers::core::agent_endpoint::{agent_mcp_endpoint, windows_agent_mcp_pipe_name};
use crate::routing::upstream::{NoUpstreams, UpstreamSource};

#[cfg(any(unix, windows))]
mod attachments;
#[cfg(unix)]
mod egress;
mod launches;
mod permits;
mod wrapper;

use launches::{Access, Launches};
pub use wrapper::WithAgentSockets;

fn refused(reason: impl std::fmt::Display) -> PoolError {
    PoolError::LaunchRefused(reason.to_string())
}

/// The loopback proxy an agent's egress should trust, and whether a live egress that trusts another is replaced.
#[derive(Clone, Copy)]
#[cfg_attr(not(unix), allow(dead_code))]
struct Wanted {
    upstream: Option<SocketAddr>,
    replace: bool,
}

/// One agent's live listeners.
#[cfg(any(unix, windows))]
struct Served {
    mcp: JoinHandle<()>,
    #[cfg(unix)]
    egress: Option<egress::AgentEgress>,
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
    upstreams: Arc<dyn UpstreamSource>,
    launches: Launches,
    stop: watch::Sender<bool>,
}

impl AgentSockets {
    /// Without proxies: every account launches on its own login or endpoint.
    pub fn new(
        state_dir: PathBuf,
        gateway: Arc<McpGateway>,
        egress: Option<EgressPolicy>,
    ) -> Arc<Self> {
        Self::with_upstreams(state_dir, gateway, egress, Arc::new(NoUpstreams))
    }

    pub fn with_upstreams(
        state_dir: PathBuf,
        gateway: Arc<McpGateway>,
        egress: Option<EgressPolicy>,
        upstreams: Arc<dyn UpstreamSource>,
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
            upstreams,
            launches: Launches::default(),
            stop: watch::Sender::new(false),
        })
    }

    pub fn endpoint_for(&self, agent_id: &str) -> Result<String, PoolError> {
        agent_mcp_endpoint(&self.state_dir, agent_id)
    }

    /// Binds and serves `agent_id`'s sockets and creates its attachments folder; live listeners are kept as they are.
    pub async fn ensure(&self, agent_id: &str) -> Result<(), PoolError> {
        let wanted = Wanted {
            upstream: None,
            replace: false,
        };
        self.serve(agent_id, wanted).await.map(drop)
    }

    /// `spec` as the agent's launch gets it. The first step of an attempt resolves its access; later steps get the same one.
    async fn launch_spec(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        preparing: bool,
    ) -> Result<LaunchSpec, PoolError> {
        let kept = self.launches.get(&spec.ticket, key);
        // Only an attempt's first step may move the agent's egress; a later one would take it from a newer launch.
        let replace = preparing || kept.is_none();
        let access = match kept {
            Some(access) => access,
            None => {
                let access = self.resolve_access(key).await?;
                self.launches.keep(&spec.ticket, key, access)
            }
        };
        let upstream = access.upstream.as_ref().and_then(|grant| grant.loopback);
        if !self
            .serve(&key.agent_id, Wanted { upstream, replace })
            .await?
        {
            return Err(refused(format!(
                "another launch of agent {} changed its network while this one was prepared; send the message again",
                key.agent_id
            )));
        }
        let mut spec = with_mcp_endpoint(self, &key.agent_id, spec)?;
        spec.upstream = access.upstream;
        spec.account = access.account;
        Ok(spec)
    }

    async fn resolve_access(&self, key: &SessionKey) -> Result<Access, PoolError> {
        let account_key = &key.account_key;
        // Read before the key: numbers that are too old cost one relaunch, too new ones would hide an old key.
        let account = crate::routing::accounts::credential_state_at(&self.state_dir, account_key)
            .map_err(refused)?
            .map(|state| AccountStamp {
                generation: state.generation,
                credential_epoch: state.epoch,
            });
        let upstream = self.upstreams.resolve(account_key).await.map_err(refused)?;
        if let Some(grant) = &upstream {
            if grant.account_key != *account_key {
                return Err(refused(format!(
                    "the proxy access of account {} cannot serve account {account_key}",
                    grant.account_key
                )));
            }
            if account.map(|stamp| stamp.generation) != Some(grant.generation) {
                return Err(refused(format!(
                    "account {account_key} changed while this launch was prepared; send the message again"
                )));
            }
            #[cfg(unix)]
            if grant.loopback.is_none()
                && let Some(policy) = &self.egress
            {
                egress::check_https_proxy(policy, grant).await?;
            }
        }
        Ok(Access { upstream, account })
    }

    /// Whether nothing asks the owner before `agent_id` acts; the permission broker reads an unset mode the same way.
    #[cfg(any(unix, windows))]
    fn full_access(&self, agent_id: &str) -> bool {
        self.gateway.daemon().read(|state| {
            crate::mission::control::effective_runtime_mode(state, agent_id)
                != Some(akort_proto::v1::RuntimeMode::ApprovalRequired)
        })
    }

    /// No agent launches here: `serve` refuses every one.
    #[cfg(not(any(unix, windows)))]
    fn full_access(&self, _agent_id: &str) -> bool {
        false
    }

    /// False when the live egress trusts another address than `wanted` and may not be replaced.
    #[cfg(unix)]
    async fn serve(&self, agent_id: &str, wanted: Wanted) -> Result<bool, PoolError> {
        let mut served = self.served.lock().await;
        if *self.stop.borrow() {
            return Err(PoolError::Launch("agent sockets are shut down".into()));
        }
        attachments::ensure_folder(&self.state_dir, agent_id)?;
        if served
            .get(agent_id)
            .is_none_or(|live| live.mcp.is_finished())
        {
            drop(served.remove(agent_id));
            let mcp = self.serve_mcp(agent_id).await?;
            served.insert(agent_id.to_owned(), Served { mcp, egress: None });
        }
        let (Some(policy), Some(live)) = (&self.egress, served.get_mut(agent_id)) else {
            return Ok(true);
        };
        let socket = crate::containment::agent_socket_dir(&self.state_dir, agent_id)
            .map_err(socket_error)?
            .join(EGRESS_SOCKET_FILE);
        egress::follow(
            &mut live.egress,
            policy,
            socket,
            wanted.upstream,
            wanted.replace,
        )
        .await
    }

    #[cfg(unix)]
    async fn serve_mcp(&self, agent_id: &str) -> Result<JoinHandle<()>, PoolError> {
        let (_, listener) = bind_agent_mcp_uds(&self.state_dir, agent_id)
            .await
            .map_err(socket_error)?;
        let (gateway, mut stop, agent) = (
            self.gateway.clone(),
            self.stop.subscribe(),
            agent_id.to_owned(),
        );
        Ok(tokio::spawn(async move {
            let shutdown = async move {
                let _ = stop.wait_for(|stopped| *stopped).await;
            };
            if let Err(error) = serve_mcp_uds_with_shutdown(listener, gateway, shutdown).await {
                tracing::warn!(agent_id = %agent, %error, "agent MCP socket stopped serving");
            }
        }))
    }

    /// Always true: a pipe has no egress that could trust another address.
    #[cfg(windows)]
    async fn serve(&self, agent_id: &str, _wanted: Wanted) -> Result<bool, PoolError> {
        use std::future::IntoFuture;

        let mut served = self.served.lock().await;
        if *self.stop.borrow() {
            return Err(PoolError::Launch("agent sockets are shut down".into()));
        }
        attachments::ensure_folder(&self.state_dir, agent_id)?;
        if served
            .get(agent_id)
            .is_some_and(|live| !live.mcp.is_finished())
        {
            return Ok(true);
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
        Ok(true)
    }

    #[cfg(not(any(unix, windows)))]
    async fn serve(&self, _agent_id: &str, _wanted: Wanted) -> Result<bool, PoolError> {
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
                egress.proxy.shutdown().await;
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

#[cfg(all(test, unix))]
mod launch_tests;
#[cfg(all(test, target_os = "linux"))]
mod permit_tests;
#[cfg(test)]
mod tests;
