use std::sync::Arc;

use akort_daemon_authz::authz::{self, ActorKind, ReadScope};
#[cfg(unix)]
pub use akort_daemon_kernel::ipc::bind_uds;
use akort_proto::v1;
use tonic::{Request, Response, Status};

use crate::daemon::{Actor, AkortDaemon, Command, PeerTransport};
pub use crate::mesh::peer_addr;
use crate::mesh::policy::{self, Rpc, Verdict};
use crate::mesh::{self, ConnCtx, conn_ctx};
use crate::state::{DaemonState, TableEntity};

mod incoming;
mod transcript_page;

pub const ACTOR_HEADER: &str = "x-akort-actor";
pub const DEVICE_HEADER: &str = "x-akort-device";
pub const CREDENTIAL_HEADER: &str = "x-akort-credential";

#[derive(Clone)]
pub struct AkortService {
    pub(crate) daemon: Arc<AkortDaemon>,
}

/// Locality for credential checks, from the same `ConnCtx` policy sees: a TLS or Noise
/// connection has no tonic `remote_addr`, so the raw socket must never decide it is local.
fn ctx_transport(ctx: &ConnCtx) -> PeerTransport {
    match ctx.transport {
        mesh::Transport::Uds => PeerTransport::UnixSocket,
        mesh::Transport::Loopback => PeerTransport::LoopbackTcp,
        mesh::Transport::Tls
        | mesh::Transport::MeshNoise
        | mesh::Transport::CoordNoise
        | mesh::Transport::Plaintext => PeerTransport::RemoteTcp,
    }
}

impl AkortService {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self { daemon }
    }

    pub(crate) fn daemon(&self) -> &Arc<AkortDaemon> {
        &self.daemon
    }

    pub(crate) async fn authenticate<T>(&self, request: &Request<T>) -> Result<Actor, Status> {
        if let Some(actor) = mesh::connection_actor(self.daemon.mesh(), &conn_ctx(request)) {
            return actor;
        }
        let header = |name: &str| {
            request
                .metadata()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        let peer = ctx_transport(&conn_ctx(request));
        self.daemon
            .authenticate_request(
                header(ACTOR_HEADER),
                header(DEVICE_HEADER),
                header(CREDENTIAL_HEADER),
                peer,
            )
            .await
    }

    /// The peer hold-back, then S3 policy, for an authenticated caller; runs before every handler.
    pub(crate) fn gate<T>(
        &self,
        request: &Request<T>,
        actor: &Actor,
        rpc: Rpc,
    ) -> Result<Verdict, Status> {
        if rpc.needs_peer_daemon() {
            self.daemon.mesh().require_peer_daemons()?;
        }
        let ctx = conn_ctx(request);
        let grant = self.daemon.mesh().device_grant(&actor.device);
        policy::check(rpc, actor, &ctx, grant.as_deref()).into_result()
    }

    pub(crate) async fn authorize<T>(
        &self,
        request: &Request<T>,
        rpc: Rpc,
    ) -> Result<(Actor, Verdict), Status> {
        let actor = self.authenticate(request).await?;
        let verdict = self.gate(request, &actor, rpc)?;
        Ok((actor, verdict))
    }

    /// Refuses a target naming another environment; an empty `environment_id` means this host.
    fn serves_environment(&self, target: Option<&v1::Target>) -> Result<(), Status> {
        match target {
            Some(target)
                if !target.environment_id.is_empty()
                    && target.environment_id != self.daemon.environment_id() =>
            {
                Err(Status::not_found("environment is not served by this host"))
            }
            _ => Ok(()),
        }
    }

    async fn submit<C: Command>(
        &self,
        request: Request<C>,
    ) -> Result<Response<v1::Receipt>, Status> {
        let actor = self.authenticate(&request).await?;
        if C::PEER_ONLY {
            self.daemon.mesh().require_peer_daemons()?;
        }
        self.gate(&request, &actor, Rpc::command(C::METHOD))?;
        let ctx = conn_ctx(&request);
        Ok(Response::new(
            self.daemon
                .submit_from(&actor, &ctx, request.into_inner())
                .await?,
        ))
    }
}

fn all<T: TableEntity>(state: &DaemonState) -> Vec<(String, &T)> {
    state
        .rows::<T>()
        .iter()
        .map(|(key, row)| (key.clone(), row))
        .collect()
}

fn by<T: TableEntity>(state: &DaemonState, keep: impl Fn(&T) -> bool) -> Vec<(String, &T)> {
    state
        .rows::<T>()
        .iter()
        .filter(|(_, row)| keep(row))
        .map(|(key, row)| (key.clone(), row))
        .collect()
}

fn sorted<T>(mut rows: Vec<(String, &T)>) -> Vec<(String, &T)> {
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

fn window_target(window: &Option<v1::Window>) -> v1::Target {
    window
        .as_ref()
        .and_then(|w| w.target.clone())
        .unwrap_or_default()
}

fn window_project_id(window: &Option<v1::Window>) -> String {
    window_target(window).project_id.unwrap_or_default()
}

fn with_project_scope(base: String, project_id: &str) -> String {
    if project_id.is_empty() {
        base
    } else {
        format!("{base}:project={project_id}")
    }
}

fn mission_in_project(state: &DaemonState, mission_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || state
            .tables
            .missions
            .get(mission_id)
            .is_some_and(|mission| mission.project_id == project_id)
}

fn agent_in_project(state: &DaemonState, agent_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || state
            .internal
            .agents
            .get(agent_id)
            .is_some_and(|meta| mission_in_project(state, &meta.mission_id, project_id))
}

fn node_in_project(state: &DaemonState, node_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || state
            .internal
            .nodes
            .get(node_id)
            .is_some_and(|meta| mission_in_project(state, &meta.mission_id, project_id))
}

/// The live nodes of `target`'s mission and project that `viewer` may see.
fn visible_nodes<'a>(
    state: &'a DaemonState,
    viewer: &authz::Viewer<'_>,
    target: &v1::Target,
) -> Vec<(String, &'a v1::PlanNode)> {
    let mission = opt(&target.mission_id);
    let project_id = opt(&target.project_id);
    by::<v1::PlanNode>(state, |node| {
        (mission.is_empty()
            || state
                .internal
                .nodes
                .get(&node.id)
                .is_some_and(|meta| meta.mission_id == mission))
            && node_in_project(state, &node.id, project_id)
            && authz::agent_can_see_node(state, viewer, &node.id)
    })
}

fn thread_in_project(state: &DaemonState, thread_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || state
            .tables
            .agents
            .iter()
            .find(|(_, agent)| agent.thread_id == thread_id)
            .is_some_and(|(agent_id, _)| agent_in_project(state, agent_id, project_id))
}

fn edge_in_project(state: &DaemonState, edge: &v1::Edge, project_id: &str) -> bool {
    project_id.is_empty()
        || state
            .internal
            .nodes
            .get(&edge.dependent_id)
            .or_else(|| state.internal.nodes.get(&edge.prerequisite_id))
            .is_some_and(|meta| mission_in_project(state, &meta.mission_id, project_id))
}

fn pr_in_project(state: &DaemonState, pr: &v1::PullRequest, project_id: &str) -> bool {
    project_id.is_empty()
        || (!pr.lane_id.is_empty() && node_in_project(state, &pr.lane_id, project_id))
}

fn pr_id_in_project(state: &DaemonState, pr_id: &str, project_id: &str) -> bool {
    project_id.is_empty()
        || state
            .get::<v1::PullRequest>(pr_id)
            .is_some_and(|pr| pr_in_project(state, pr, project_id))
}

/// Docs reads for gRPC and MCP: resolve the project (target, its mission, else the agent's own mission), authorize it, then read bound to it.
#[doc(hidden)]
pub async fn read_docs_scoped<R: Send + 'static>(
    daemon: &AkortDaemon,
    actor: &Actor,
    mut target: v1::Target,
    read: impl FnOnce(&rusqlite::Connection, v1::Target) -> Result<R, crate::DaemonError>
    + Send
    + 'static,
) -> Result<R, Status> {
    let project = daemon.read(|state| {
        crate::docs::project_for_target(state, Some(&target)).or_else(|| match &actor.kind {
            ActorKind::Agent { agent_id, .. } => crate::docs::project_for_agent(state, agent_id),
            ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
        })
    });
    target.project_id.clone_from(&project);
    let scope = ReadScope::Docs {
        mission_id: target.mission_id.clone(),
        project_id: project,
    };
    daemon
        .read_sql_authorized(actor, scope, move |sql| read(sql, target))
        .await
}

fn with_window_target(window: Option<v1::Window>, target: v1::Target) -> Option<v1::Window> {
    let mut window = window.unwrap_or_default();
    window.target = Some(target);
    Some(window)
}

fn opt(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or_default()
}

fn non_empty_owned(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

macro_rules! service {
    (
        $trait:ident;
        commands { $($cmd:ident($creq:ident);)* }
        lists { $($list:ident($lreq:ident) -> $lresp:ident |$ls:ident, $lr:ident, $la:ident| ($lauth:expr) [$lscope:expr] $lrows:expr;)* }
        owned { $($olist:ident($oreq:ident) -> $oresp:ident |$os:ident, $or:ident, $oenv:ident, $oa:ident| ($oauth:expr) [$oscope:expr] $orows:expr;)* }
        custom { $($custom:item)* }
    ) => {
        #[tonic::async_trait]
        impl $trait for AkortService {
            $(
                async fn $cmd(&self, request: Request<v1::$creq>) -> Result<Response<v1::Receipt>, Status> {
                    self.submit(request).await
                }
            )*
            $(
                async fn $list(&self, request: Request<v1::$lreq>) -> Result<Response<v1::$lresp>, Status> {
                    let actor = self.authenticate(&request).await?;
                    self.gate(&request, &actor, Rpc::ExistingRead)?;
                    let $lr = request.into_inner();
                    let cut = self.daemon.cut();
                    let auth_scope: ReadScope = $lauth;
                    let cut_for_read = cut.clone();
                    let (rows, page) = self.daemon.read_visible(&actor, auth_scope, move |$ls, $la| {
                        let scope: String = $lscope;
                        let rows = $lrows;
                        paging::page(&cut_for_read, $lr.window.as_ref(), &scope, rows)
                    }).await??;
                    // Only some list responses carry fields beyond rows/page/at (e.g. ListTranscript's cursor).
                    #[allow(clippy::needless_update)]
                    let response = v1::$lresp { rows, page: Some(page), at: Some(cut.cursor()), ..Default::default() };
                    Ok(Response::new(response))
                }
            )*
            $(
                async fn $olist(&self, request: Request<v1::$oreq>) -> Result<Response<v1::$oresp>, Status> {
                    let actor = self.authenticate(&request).await?;
                    self.gate(&request, &actor, Rpc::ExistingRead)?;
                    let $or = request.into_inner();
                    let cut = self.daemon.cut();
                    let $oenv = cut.env.clone();
                    let auth_scope: ReadScope = $oauth;
                    let cut_for_read = cut.clone();
                    let (rows, page) = self.daemon.read_visible(&actor, auth_scope, move |$os, $oa| {
                        let scope: String = $oscope;
                        let owned = $orows;
                        let rows = owned.iter().map(|(key, row)| (key.clone(), row)).collect();
                        paging::page(&cut_for_read, $or.window.as_ref(), &scope, rows)
                    }).await??;
                    Ok(Response::new(v1::$oresp { rows, page: Some(page), at: Some(cut.cursor()) }))
                }
            )*
            $($custom)*
        }
    };
}

/// Imports a caller may list: every import for the owner, otherwise only the ones its principal created.
fn import_creator(actor: &Actor) -> Option<String> {
    (!matches!(actor.kind, ActorKind::Owner)).then(|| actor.principal.clone())
}

mod hosts;
mod missions;
mod plans;
mod reads;
mod serve;
#[cfg(all(test, unix))]
mod tests;

#[cfg(windows)]
pub use serve::serve_named_pipe_with_shutdown;
pub use serve::{serve, serve_with_shutdown};
#[cfg(unix)]
pub use serve::{serve_uds_with_shutdown, serve_unix_listener_with_shutdown};
