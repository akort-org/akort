use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::artifact_service_server::ArtifactService;
use akort_proto::v1::browser_service_server::BrowserService;
use akort_proto::v1::docs_service_server::DocsService;
use akort_proto::v1::environment_service_server::EnvironmentService;
use akort_proto::v1::event_stream_service_server::EventStreamService;
use akort_proto::v1::mission_service_server::MissionService;
use akort_proto::v1::plan_service_server::PlanService;
use akort_proto::v1::pr_service_server::PrService;
use akort_proto::v1::project_service_server::ProjectService;
use akort_proto::v1::routing_service_server::RoutingService;
use akort_proto::v1::schedule_service_server::ScheduleService;
use akort_proto::v1::search_service_server::SearchService;
use akort_proto::v1::tree_service_server::TreeService;
use akort_proto::v1::update_service_server::UpdateService;
use tonic::{Request, Response, Status};

use crate::authz::{self, ActorKind, ReadScope};
use crate::daemon::{Actor, AkortDaemon, Command, PeerTransport};
use crate::mesh::policy::{self, Rpc, Verdict};
use crate::mesh::transport::MeshConnectInfo;
use crate::mesh::{self, ConnCtx};
use crate::plan_engine::pipelining;
use crate::state::{DaemonState, Entity, ref_id};
use crate::{mission, paging, plan_engine, scheduler, stream};

mod transcript_page;

pub const ACTOR_HEADER: &str = "x-akort-actor";
pub const DEVICE_HEADER: &str = "x-akort-device";
pub const CREDENTIAL_HEADER: &str = "x-akort-credential";

#[derive(Clone)]
pub struct AkortService {
    daemon: Arc<AkortDaemon>,
}

/// Only for a request with no `ConnCtx`: listeners we serve insert one (TLS/Noise) or carry
/// tonic's UDS/TCP connect info, so `InProcess` here means no socket at all.
fn socket_transport<T>(request: &Request<T>) -> PeerTransport {
    #[cfg(unix)]
    if request
        .extensions()
        .get::<tonic::transport::server::UdsConnectInfo>()
        .is_some()
    {
        return PeerTransport::UnixSocket;
    }
    match request.remote_addr() {
        Some(addr) if addr.ip().to_canonical().is_loopback() => PeerTransport::LoopbackTcp,
        Some(_) => PeerTransport::RemoteTcp,
        None => PeerTransport::InProcess,
    }
}

/// The transport-inserted `ConnCtx` extension, else one derived from the accepted socket (S1).
pub(crate) fn conn_ctx<T>(request: &Request<T>) -> ConnCtx {
    let extensions = request.extensions();
    extensions
        .get::<ConnCtx>()
        .or_else(|| extensions.get::<MeshConnectInfo>().map(|info| &info.ctx))
        .cloned()
        .unwrap_or_else(|| ConnCtx::from_peer_transport(socket_transport(request)))
}

/// The caller's socket address, including TLS and Noise connections tonic's `remote_addr` misses.
pub fn peer_addr<T>(request: &Request<T>) -> Option<std::net::SocketAddr> {
    request
        .extensions()
        .get::<MeshConnectInfo>()
        .and_then(|info| info.remote_addr)
        .or_else(|| request.remote_addr())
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

    async fn authenticate<T>(&self, request: &Request<T>) -> Result<Actor, Status> {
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

    /// S3 policy for an authenticated caller; runs before every handler.
    fn gate<T>(&self, request: &Request<T>, actor: &Actor, rpc: Rpc) -> Result<Verdict, Status> {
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
        self.gate(&request, &actor, Rpc::command(C::METHOD))?;
        let ctx = conn_ctx(&request);
        Ok(Response::new(
            self.daemon
                .submit_from(&actor, &ctx, request.into_inner())
                .await?,
        ))
    }
}

fn all<T: Entity>(state: &DaemonState) -> Vec<(String, &T)> {
    state
        .rows::<T>()
        .iter()
        .map(|(key, row)| (key.clone(), row))
        .collect()
}

fn by<T: Entity>(state: &DaemonState, keep: impl Fn(&T) -> bool) -> Vec<(String, &T)> {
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
pub(crate) async fn read_docs_scoped<R: Send + 'static>(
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

service! {
    ProjectService;
    commands {
        upsert_project(UpsertProjectRequest);
        update_project(UpdateProjectRequest);
    }
    lists {}
    owned {}
    custom {
        async fn get_project(&self, request: Request<v1::GetProjectRequest>) -> Result<Response<v1::GetProjectResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            let project_id = r
                .target
                .as_ref()
                .and_then(|t| t.project_id.as_deref())
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let cut = self.daemon.cut();
            let project = self
                .daemon
                .read_authorized(&actor, ReadScope::HostAdmin, move |s| {
                    let Some(project_id) = project_id else {
                        return Err(Status::invalid_argument("target.project_id is required"));
                    };
                    s.get::<v1::Project>(&project_id)
                        .cloned()
                        .ok_or_else(|| Status::not_found("project"))
                })
                .await??;
            Ok(Response::new(v1::GetProjectResponse {
                project: Some(project),
                at: Some(cut.cursor()),
            }))
        }

        async fn list_projects(&self, request: Request<v1::ListProjectRecordsRequest>) -> Result<Response<v1::ListProjectRecordsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            let cut = self.daemon.cut();
            let cut_for_read = cut.clone();
            let (rows, page) = self
                .daemon
                .read_authorized(&actor, ReadScope::HostAdmin, move |s| {
                    let filter: Option<v1::ProjectArchiveFilter> =
                        akort_proto::optional_enum("archive_filter", r.archive_filter)
                            .map_err(|err| Status::invalid_argument(err.to_string()))?;
                    let filter_label = match filter.unwrap_or(v1::ProjectArchiveFilter::All) {
                        v1::ProjectArchiveFilter::All => "all",
                        v1::ProjectArchiveFilter::ActiveOnly => "active",
                        v1::ProjectArchiveFilter::ArchivedOnly => "archived",
                    };
                    let project_id = window_target(&r.window).project_id.unwrap_or_default();
                    let scope = if project_id.is_empty() {
                        format!("project_records:{filter_label}")
                    } else {
                        format!("project_records:{filter_label}:{project_id}")
                    };
                    let projects: Vec<v1::Project> = s
                        .rows::<v1::Project>()
                        .values()
                        .filter(|p| project_id.is_empty() || ref_id(&p.r#ref) == project_id)
                        .cloned()
                        .collect();
                    let filtered = crate::projects::filter_projects_by_archive(projects, filter);
                    let mut keyed: Vec<(String, v1::Project)> = filtered
                        .into_iter()
                        .map(|project| (ref_id(&project.r#ref), project))
                        .collect();
                    keyed.sort_by(|a, b| a.0.cmp(&b.0));
                    let refs: Vec<(String, &v1::Project)> =
                        keyed.iter().map(|(key, row)| (key.clone(), row)).collect();
                    paging::page(&cut_for_read, r.window.as_ref(), &scope, refs)
                })
                .await??;
            Ok(Response::new(v1::ListProjectRecordsResponse {
                rows,
                page: Some(page),
                at: Some(cut.cursor()),
            }))
        }

        async fn get_project_favicon(&self, request: Request<v1::GetProjectFaviconRequest>) -> Result<Response<v1::GetProjectFaviconResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon
                .get_project_favicon(&actor, r)
                .await
                .map(Response::new)
        }
    }
}

service! {
    MissionService;
    commands {
        stage_batch(StageBatchRequest);
        create_project(CreateProjectRequest);
        preview_import(PreviewImportRequest);
        stage_import(StageImportRequest);
        commit_import(CommitImportRequest);
        cancel_import(CancelImportRequest);
        remove_import(RemoveImportRequest);
        create_mission(CreateMissionRequest);
        archive_mission(ArchiveMissionRequest);
        rename_mission(RenameMissionRequest);
        regenerate_mission_title(RegenerateMissionTitleRequest);
        clear_context(ClearContextRequest);
        send(SendRequest);
        send_with_attachments(SendWithAttachmentsRequest);
        queue(QueueRequest);
        edit_queue(EditQueueRequest);
        steer(SteerRequest);
        answer_request(AnswerRequestRequest);
        update_stage(UpdateStageRequest);
        update_todo(UpdateTodoRequest);
        ask_parent(AskParentRequest);
        escalate(EscalateRequest);
        set_permissions(SetPermissionsRequest);
        create_thread_read_grant(CreateThreadReadGrantRequest);
        revoke_thread_read_grant(RevokeThreadReadGrantRequest);
    }
    lists {
        list_projects(ListProjectsRequest) -> ListProjectsResponse |s, r, _actor| (ReadScope::HostAdmin) [{
            let project_id = window_target(&r.window).project_id.unwrap_or_default();
            if project_id.is_empty() {
                "projects".into()
            } else {
                format!("projects:{project_id}")
            }
        }] {
            let project_id = window_target(&r.window).project_id.unwrap_or_default();
            by::<v1::Project>(s, |project| {
                project_id.is_empty() || ref_id(&project.r#ref) == project_id
            })
        };
        list_missions(ListMissionsRequest) -> ListMissionsResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope("missions".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::Mission>(s, |mission| {
                project_id.is_empty() || mission.project_id == project_id
            })
        };
        list_waves(ListWavesRequest) -> ListWavesResponse |s, r, actor| (ReadScope::Waves { parent_id: window_target(&r.window).entity_id, wave_id: None }) [with_project_scope(format!("waves:{}", opt(&window_target(&r.window).entity_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let parent = target.entity_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            by::<v1::Wave>(s, |wave| {
                (parent.is_empty() || wave.parent_id == parent)
                    && agent_in_project(s, &wave.parent_id, &project_id)
                    && authz::agent_can_see_agent(s, actor, &wave.parent_id)
            })
        };
        list_queue(ListQueueRequest) -> ListQueueResponse |s, r, actor| (ReadScope::Thread { thread_id: window_target(&r.window).thread_id }) [with_project_scope(format!("queue:{}", opt(&window_target(&r.window).thread_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let thread = target.thread_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            sorted(s.rows::<v1::QueueItem>().values()
                .filter(|item| (thread.is_empty() || item.thread_id == thread) && thread_in_project(s, &item.thread_id, &project_id) && authz::agent_can_see_thread(s, actor, &item.thread_id))
                .map(|item| (format!("{}/{}/{}", item.thread_id, item.order_key, ref_id(&item.r#ref)), item))
                .collect())
        };
        list_stages(ListStagesRequest) -> ListStagesResponse |s, r, actor| (ReadScope::AgentScoped { target_agent_id: window_target(&r.window).entity_id }) ["stages".into()] {
            sorted(s.rows::<v1::Stage>().values()
                .filter(|stage| authz::agent_can_see_stage(s, actor, stage))
                .map(|stage| (format!("{:012}/{}", stage.ordinal, ref_id(&stage.r#ref)), stage))
                .collect())
        };
        list_checks(ListChecksRequest) -> ListChecksResponse |s, r, actor| (ReadScope::AgentScoped { target_agent_id: window_target(&r.window).entity_id }) [format!("checks:{}", r.stage_id)] {
            sorted(s.rows::<v1::StageCheck>().values()
                .filter(|check| {
                    (r.stage_id.is_empty() || check.stage_id == r.stage_id)
                        && authz::agent_can_see_stage_check(s, actor, check)
                })
                .map(|check| (format!("{}/{:012}/{}", check.stage_id, check.ordinal, ref_id(&check.r#ref)), check))
                .collect())
        };
        list_todos(ListTodosRequest) -> ListTodosResponse |s, r, actor| (ReadScope::AgentScoped { target_agent_id: window_target(&r.window).entity_id }) [with_project_scope(format!("todos:{}", opt(&window_target(&r.window).entity_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let agent = target.entity_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            sorted(s.rows::<v1::Todo>().values()
                .filter(|todo| (agent.is_empty() || todo.agent_id == agent) && agent_in_project(s, &todo.agent_id, &project_id) && authz::agent_can_see_agent(s, actor, &todo.agent_id))
                .map(|todo| (format!("{}/{:012}/{}", todo.agent_id, todo.ordinal, ref_id(&todo.r#ref)), todo))
                .collect())
        };
        list_requests(ListRequestsRequest) -> ListRequestsResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope("requests".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            sorted(s.rows::<v1::OwnerRequest>().values()
                .filter(|request| agent_in_project(s, &request.source_id, &project_id))
                .map(|request| {
                    let created = request.created_at.as_ref().map(|t| t.seconds).unwrap_or_default();
                    let key = format!(
                        "{}{}{:020}/{}",
                        u8::from(request.resolution.is_some()),
                        u8::from(!request.blocking),
                        created,
                        ref_id(&request.r#ref)
                    );
                    (key, request)
                })
                .collect())
        };
        list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse |s, r, actor| (ReadScope::Artifacts { artifact_id: window_target(&r.window).entity_id, mission_id: window_target(&r.window).mission_id }) ["artifacts".into()] {
            by::<v1::Artifact>(s, |artifact| authz::agent_can_see_artifact(s, actor, artifact))
        };
        list_chunks(ListChunksRequest) -> ListChunksResponse |s, r, actor| (ReadScope::Artifacts { artifact_id: r.source.as_ref().map(|src| src.id.clone()), mission_id: window_target(&r.window).mission_id }) [format!("chunks:{}", r.source.as_ref().map(|src| src.id.as_str()).unwrap_or_default())] {
            let source_id = r.source.as_ref().map(|src| src.id.as_str()).unwrap_or_default();
            sorted(s.rows::<v1::Chunk>().values()
                .filter(|chunk| {
                    let id = ref_id(&chunk.r#ref);
                    let matches_source = source_id.is_empty()
                        || id == source_id
                        || id.starts_with(&format!("{source_id}/"));
                    matches_source && authz::chunk_readable(s, actor, chunk)
                })
                .map(|chunk| (format!("{:012}/{}", chunk.ordinal, ref_id(&chunk.r#ref)), chunk))
                .collect())
        };
    }
    owned {
        list_markers(ListMarkersRequest) -> ListMarkersResponse |s, r, env, actor| (ReadScope::Thread { thread_id: window_target(&r.window).thread_id }) [with_project_scope(format!("markers:{}", opt(&window_target(&r.window).thread_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let thread = target.thread_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            let mut markers: Vec<(String, v1::Marker)> = s.rows::<v1::TranscriptItem>().values()
                .filter(|item| (thread.is_empty() || item.thread_id == thread) && thread_in_project(s, &item.thread_id, &project_id) && authz::agent_can_see_thread(s, actor, &item.thread_id))
                .filter_map(|item| match &item.body {
                    Some(v1::transcript_item::Body::Marker(marker)) => Some((
                        format!("{}/{:012}/{}", item.thread_id, item.ordinal, marker.marker_id),
                        v1::Marker {
                            r#ref: Some(v1::Ref {
                                kind: "markers".to_owned(),
                                id: marker.marker_id.clone(),
                                revision: item.r#ref.as_ref().map_or(0, |r| r.revision),
                                environment_id: env.clone(),
                            }),
                            thread_id: item.thread_id.clone(),
                            turn_id: item.turn_id.clone(),
                            ordinal: item.ordinal,
                            label: marker.label.clone(),
                            occurred_at: item.occurred_at,
                        },
                    )),
                    _ => None,
                })
                .collect();
            markers.sort_by(|a, b| a.0.cmp(&b.0));
            markers
        };
    }
    custom {
        async fn list_transcript(&self, request: Request<v1::ListTranscriptRequest>) -> Result<Response<v1::ListTranscriptResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            if let Some(bounds) = r.bounds {
                let target = r.window.as_ref().and_then(|w| w.target.as_ref());
                self.serves_environment(target)?;
                let selector = |id: Option<&String>| id.filter(|id| !id.is_empty()).cloned();
                let target = match (selector(target.and_then(|t| t.thread_id.as_ref())), selector(target.and_then(|t| t.entity_id.as_ref()))) {
                    (Some(thread), None) => crate::authz::cross_read::TranscriptTarget::Thread(thread),
                    (None, Some(agent)) => crate::authz::cross_read::TranscriptTarget::Agent(agent),
                    _ => return Err(Status::invalid_argument("exactly one non-empty window.target.thread_id or window.target.entity_id is required")),
                };
                let page = crate::authz::cross_read::read_transcript_page_for_window(&self.daemon, &actor, target, bounds, r.window.as_ref()).await?;
                return Ok(Response::new(v1::ListTranscriptResponse { rows: page.rows, page: None, at: Some(page.at), next_after_ordinal: page.next_after_ordinal }));
            }
            let cut = self.daemon.cut();
            let auth_scope = ReadScope::Thread { thread_id: window_target(&r.window).thread_id };
            let cut_for_read = cut.clone();
            let (rows, page) = self.daemon.read_visible(&actor, auth_scope, move |s, actor| {
                transcript_page::list(s, actor, &cut_for_read, r.window.as_ref())
            }).await??;
            Ok(Response::new(v1::ListTranscriptResponse { rows, page: Some(page), at: Some(cut.cursor()), next_after_ordinal: None }))
        }

        async fn list_imports(&self, request: Request<v1::ListImportsRequest>) -> Result<Response<v1::ListImportsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            let creator = import_creator(&actor);
            let (owned, cut) = self.daemon.read_sql_authorized(&actor, ReadScope::HostAdmin, move |sql| crate::import::list_manifests_with_cut(sql, creator.as_deref())).await?;
            let rows = owned.iter().map(|(key, row)| (key.clone(), row)).collect();
            let (rows, page) = paging::page(&cut, r.window.as_ref(), "imports", rows)?;
            Ok(Response::new(v1::ListImportsResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn list_import_items(&self, request: Request<v1::ListImportItemsRequest>) -> Result<Response<v1::ListImportItemsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            let manifest = r.manifest_ref.as_ref().filter(|m| m.kind == "imports" && !m.id.is_empty()).map(|m| m.id.clone()).ok_or_else(|| Status::invalid_argument("manifest_ref is required"))?;
            let creator = import_creator(&actor);
            let scope = format!("import_items:{manifest}");
            let (owned, cut) = self.daemon.read_sql_authorized(&actor, ReadScope::HostAdmin, move |sql| crate::import::list_items_with_cut(sql, &manifest, creator.as_deref())).await?;
            let rows = owned.iter().map(|(key, row)| (key.clone(), row)).collect();
            let (rows, page) = paging::page(&cut, r.window.as_ref(), &scope, rows)?;
            Ok(Response::new(v1::ListImportItemsResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn list_blockers(&self, request: Request<v1::ListBlockersRequest>) -> Result<Response<v1::ListBlockersResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            let cut = self.daemon.cut();
            let env = cut.env.clone();
            let mission_fenced = r.blockers.as_ref().filter(|b| b.kind == plan_engine::review_gates::MISSION_FENCED).map(|b| b.id.clone());
            let auth_scope = match &mission_fenced {
                Some(mission_id) => ReadScope::Plan { mission_id: Some(mission_id.clone()), node_id: None },
                None => ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: r.blockers.as_ref().map(|b| b.id.clone()) },
            };
            let reference = r.blockers.clone();
            let visible = self
                .daemon
                .read_visible(&actor, auth_scope, move |s, viewer| reference.filter(|reference| mission_fenced.is_some() || authz::agent_can_see_node(s, viewer, &reference.id)))
                .await?;
            let blockers = match visible {
                Some(reference) => {
                    let state = self.daemon.store.state.clone();
                    self.daemon.query_ledger(move |sql| plan_engine::blockers_for(&state.read(), sql, &env, &reference)).await?
                }
                None => Vec::new(),
            };
            let mut owned: Vec<(String, v1::Blocker)> = blockers.into_iter().map(|blocker| (ref_id(&blocker.r#ref), blocker)).collect();
            owned.sort_by(|a, b| a.0.cmp(&b.0));
            let scope = format!("blockers:{:?}", r.blockers.as_ref().map(|b| (&b.kind, &b.id)));
            let rows = owned.iter().map(|(key, row)| (key.clone(), row)).collect();
            let (rows, page) = paging::page(&cut, r.window.as_ref(), &scope, rows)?;
            Ok(Response::new(v1::ListBlockersResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }
        async fn list_thread_read_grants(&self, request: Request<v1::ListThreadReadGrantsRequest>) -> Result<Response<v1::ListThreadReadGrantsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_thread_read_grants(&actor, r).await.map(Response::new)
        }
        async fn get_receipt(&self, request: Request<v1::ReceiptQuery>) -> Result<Response<v1::ReceiptLookup>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            Ok(Response::new(self.daemon.get_receipt(&actor, request.into_inner()).await?))
        }
    }
}

service! {
    TreeService;
    commands {
        spawn(SpawnRequest);
        stop_agent(StopAgentRequest);
        stop_subtree(StopSubtreeRequest);
        stop_all(StopAllRequest);
        resume_agent(ResumeAgentRequest);
        restart_agent(RestartAgentRequest);
        pause_tree(PauseTreeRequest);
        resume_tree(ResumeTreeRequest);
        set_watcher(SetWatcherRequest);
        kill_process(KillProcessRequest);
        open_wave(OpenWaveRequest);
        seal_wave(SealWaveRequest);
        notify_watcher_parent(NotifyWatcherParentRequest);
    }
    lists {
        list_subtree(ListSubtreeRequest) -> ListSubtreeResponse |s, r, actor| (ReadScope::Subtree { root_id: r.root_id.clone() }) [with_project_scope(format!("subtree:{}:{}:{}", r.root_id, r.min_depth, r.max_depth), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            sorted(mission::descendants(s, &r.root_id)
                .into_iter()
                .filter(|(_, depth)| *depth >= r.min_depth && (r.max_depth == 0 || *depth <= r.max_depth))
                .filter(|(id, _)| agent_in_project(s, id, &project_id) && authz::agent_can_see_agent(s, actor, id))
                .filter_map(|(id, depth)| {
                    let ordinal = s.internal.agents.get(&id).map(|meta| meta.ordinal).unwrap_or_default();
                    s.get::<v1::Agent>(&id).map(|agent| (format!("{depth:04}/{ordinal:012}/{id}"), agent))
                })
                .collect::<Vec<_>>())
        };
        list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse |s, r, actor| (ReadScope::Ancestors { agent_id: r.agent_id.clone() }) [format!("ancestors:{}", r.agent_id)] {
            let mut rows = Vec::new();
            let mut cursor = s.get::<v1::Agent>(&r.agent_id).and_then(|agent| agent.parent_id.clone());
            let mut depth = 0u32;
            while let Some(parent_id) = cursor {
                let Some(parent) = s.get::<v1::Agent>(&parent_id) else { break };
                depth += 1;
                if authz::agent_can_see_agent(s, actor, &parent_id) {
                    rows.push((format!("{depth:04}/{parent_id}"), parent));
                }
                cursor = parent.parent_id.clone();
                if depth > 10_000 { break; }
            }
            rows
        };
        list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse |s, r, actor| (ReadScope::Subtree { root_id: r.root_id.clone() }) [with_project_scope(format!("folded:{}", r.root_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::Milestone>(s, |milestone| {
                (r.root_id.is_empty() || milestone.root_agent_id == r.root_id)
                    && agent_in_project(s, &milestone.root_agent_id, &project_id)
                    && authz::agent_can_see_agent(s, actor, &milestone.root_agent_id)
            })
        };
        list_watchers(ListWatchersRequest) -> ListWatchersResponse |s, _r, actor| (ReadScope::Watchers { watcher_id: None }) ["watchers".into()] {
            by::<v1::Watcher>(s, |watcher| authz::agent_can_see_watcher(s, actor, watcher))
        };
        list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse |s, r, actor| (ReadScope::Watchers { watcher_id: non_empty_owned(&r.watcher_id) }) [format!("watcher_runs:{}", r.watcher_id)] {
            by::<v1::WatcherRun>(s, |run| {
                (r.watcher_id.is_empty() || run.watcher_id == r.watcher_id)
                    && authz::agent_can_see_watcher_run(s, actor, run)
            })
        };
        list_processes(ListProcessesRequest) -> ListProcessesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["processes".into()] all::<v1::OwnedProcess>(s);
        list_logs(ListLogsRequest) -> ListLogsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("logs:{}", r.process_id)] {
            sorted(s.rows::<v1::LogChunk>().values()
                .filter(|chunk| r.process_id.is_empty() || chunk.process_id == r.process_id)
                .map(|chunk| (format!("{}/{:012}/{}", chunk.process_id, chunk.ordinal, ref_id(&chunk.r#ref)), chunk))
                .collect())
        };
        list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["recovery_batches".into()] all::<v1::RecoveryBatch>(s);
    }
    owned {
        list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse |s, r, env, actor| (ReadScope::Waves { parent_id: None, wave_id: non_empty_owned(&r.wave_id) }) [format!("wave_members:{}", r.wave_id)] {
            s.tables.agents.iter()
                .filter(|(_, agent)| agent.wave_id.as_deref() == Some(r.wave_id.as_str()) && authz::agent_can_see_wave_member(s, actor, &r.wave_id))
                .map(|(id, agent)| {
                    let finished = matches!(crate::state::agent_state(agent), Some(v1::AgentState::Done));
                    (id.clone(), v1::Member {
                        r#ref: Some(v1::Ref { kind: "members".into(), id: format!("{}/{id}", r.wave_id), revision: crate::mission::revision(&agent.r#ref), environment_id: env.clone() }),
                        wave_id: r.wave_id.clone(),
                        agent_id: id.clone(),
                        state: agent.state,
                        finished,
                        result_ref: None,
                    })
                })
                .collect::<Vec<_>>()
        };
    }
    custom {
        async fn list_recovery_leads(&self, request: Request<v1::ListRecoveryLeadsRequest>) -> Result<Response<v1::ListRecoveryLeadsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let request = request.into_inner();
            let cut = self.daemon.cut();
            let prefix = format!("{}/", request.recovery_id);
            let cut_for_read = cut.clone();
            let (leads, page_info) = self.daemon.read_authorized(&actor, ReadScope::HostAdmin, move |s| {
                let rows: Vec<(String, &v1::RecoveryLeadEntry)> = s
                    .rows::<v1::RecoveryLeadEntry>()
                    .range(prefix.clone()..)
                    .take_while(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, lead)| (key.clone(), lead))
                    .collect();
                paging::page_plain(&cut_for_read, request.page.as_ref(), &format!("recovery_leads:{}", request.recovery_id), rows)
            }).await??;
            Ok(Response::new(v1::ListRecoveryLeadsResponse { leads, page_info: Some(page_info) }))
        }

        async fn resume_all(&self, request: Request<v1::ResumeAllRequest>) -> Result<Response<v1::ResumeAllResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingCommand)?;
            Ok(Response::new(self.daemon.resume_all(&actor, request.into_inner()).await?))
        }

        async fn list_recovery_outcomes(&self, request: Request<v1::ListRecoveryOutcomesRequest>) -> Result<Response<v1::ResumeAllResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            Ok(Response::new(self.daemon.list_recovery_outcomes(&actor, request.into_inner()).await?))
        }
    }
}

service! {
    PlanService;
    commands {
        edit_node(EditNodeRequest);
        review_delta(ReviewDeltaRequest);
        run_ready(RunReadyRequest);
        grant_files(GrantFilesRequest);
        release_files(ReleaseFilesRequest);
        publish_contract(PublishContractRequest);
        plan_verify_lane(PlanVerifyLaneRequest);
        review_submit(ReviewSubmitRequest);
        triage_finding(TriageFindingRequest);
        update_finding(UpdateFindingRequest);
        mark_done(MarkDoneRequest);
        land_lane(LandLaneRequest);
        retry_landing(RetryLandingRequest);
        compact_plan(CompactPlanRequest);
        update_scope(UpdateScopeRequest);
        adopt_agent(AdoptAgentRequest);
        attach_design(AttachDesignRequest);
        approve_design(ApproveDesignRequest);
        revise_design(ReviseDesignRequest);
        waive_design_gate(WaiveDesignGateRequest);
        reconcile_upstream(ReconcileUpstreamRequest);
    }
    lists {
        list_nodes(ListNodesRequest) -> ListNodesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: window_target(&r.window).node_id }) [with_project_scope(format!("nodes:{}", opt(&window_target(&r.window).mission_id)), &window_project_id(&r.window))] {
            visible_nodes(s, actor, &window_target(&r.window))
        };
        list_edges(ListEdgesRequest) -> ListEdgesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: None }) [with_project_scope("edges".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::Edge>(s, |edge| edge_in_project(s, edge, &project_id) && authz::agent_can_see_edge(s, actor, edge))
        };
        list_delta(ListDeltaRequest) -> ListDeltaResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: None }) [format!("delta:{}:{}", r.from_structural_revision, r.to_structural_revision)] {
            by::<v1::StructuralChange>(s, |change| {
                change.structural_revision > r.from_structural_revision
                    && (r.to_structural_revision == 0 || change.structural_revision <= r.to_structural_revision)
                    && authz::agent_can_see_structural_change(s, actor, change)
            })
        };
        list_findings(ListFindingsRequest) -> ListFindingsResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: window_target(&r.window).node_id }) [with_project_scope(format!("findings:{}", opt(&window_target(&r.window).node_id)), &window_project_id(&r.window))] {
            let target = window_target(&r.window);
            let lane = target.node_id.unwrap_or_default();
            let project_id = target.project_id.unwrap_or_default();
            by::<v1::Finding>(s, |finding| {
                (lane.is_empty() || finding.lane_id == lane || finding.source_lane_id == lane)
                    && node_in_project(s, &finding.lane_id, &project_id)
                    && authz::agent_can_see_node(s, actor, &finding.lane_id)
            })
        };
        list_milestones(ListMilestonesRequest) -> ListMilestonesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: None }) [with_project_scope("milestones".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::MilestoneSummary>(s, |summary| node_in_project(s, &summary.boundary_node_id, &project_id) && authz::agent_can_see_node(s, actor, &summary.boundary_node_id))
        };
        list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: None }) [with_project_scope(format!("file_locks:{}", r.repo_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::FileLock>(s, |lock| {
                (r.repo_id.is_empty() || lock.repo_id == r.repo_id)
                    && node_in_project(s, &lock.holder_lane_id, &project_id)
                    && authz::agent_can_see_node(s, actor, &lock.holder_lane_id)
            })
        };
        list_contracts(ListContractsRequest) -> ListContractsResponse |s, r, actor| (ReadScope::Contracts { mission_id: window_target(&r.window).mission_id }) ["contracts".into()] {
            by::<v1::Contract>(s, |contract| authz::contract_in_mission(actor, contract))
        };
        list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse |s, r, actor| (ReadScope::Plan { mission_id: window_target(&r.window).mission_id, node_id: non_empty_owned(&r.lane_id) }) [with_project_scope(format!("landing:{}", r.lane_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::LandingStage>(s, |stage| {
                (r.lane_id.is_empty() || stage.lane_id == r.lane_id)
                    && node_in_project(s, &stage.lane_id, &project_id)
                    && authz::agent_can_see_node(s, actor, &stage.lane_id)
            })
        };
    }
    owned {}
    custom {
        async fn get_design_gate(&self, request: Request<v1::Target>) -> Result<Response<v1::DesignGate>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            self.serves_environment(Some(&target))?;
            self.daemon.read_design_gate(&actor, target).await.map(Response::new)
        }
        async fn list_milestone_range(&self, request: Request<v1::ListMilestoneRangeRequest>) -> Result<Response<v1::ListMilestoneRangeResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let request = request.into_inner();
            let scope = ReadScope::Plan {
                mission_id: window_target(&request.window).mission_id,
                node_id: None,
            };
            let milestone_id = request.milestone_id.clone();
            let allowed = self
                .daemon
                .read_visible(&actor, scope, move |s, viewer| {
                    match viewer.actor.kind {
                        ActorKind::Bridge { .. } => return false,
                        ActorKind::Owner | ActorKind::Device => return true,
                        ActorKind::Agent { .. } => {}
                    }
                    s.get::<v1::MilestoneSummary>(&milestone_id)
                        .is_some_and(|ms| authz::agent_can_see_node(s, viewer, &ms.boundary_node_id))
                })
                .await?;
            if !allowed {
                return Err(Status::permission_denied("milestone outside agent mission scope"));
            }
            let cut = self.daemon.cut();
            let milestone = request.milestone_id.clone();
            let (from, to) = (request.from_ordinal, request.to_ordinal);
            let archived = self
                .daemon
                .query_ledger(move |conn| plan_engine::read_milestone_range(conn, &milestone, from, to))
                .await?;
            let rows: Vec<(String, &v1::ArchivedNode)> = archived
                .iter()
                .map(|node| (format!("{:012}", node.range_ordinal), node))
                .collect();
            let scope = format!("milestone_range:{}:{}:{}", request.milestone_id, from, to);
            let (rows, page) = paging::page(&cut, request.window.as_ref(), &scope, rows)?;
            Ok(Response::new(v1::ListMilestoneRangeResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn get_lane_gate(&self, request: Request<v1::Target>) -> Result<Response<v1::LaneGate>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            if target.environment_id != self.daemon.environment_id() {
                return Err(Status::not_found("environment is not served by this host"));
            }
            let scope = ReadScope::Plan {
                mission_id: target.mission_id.clone(),
                node_id: target.node_id.clone(),
            };
            let env = self.daemon.environment_id().to_owned();
            let state = self.daemon.store.state.clone();
            self.daemon
                .read_sql_authorized(&actor, scope, move |sql| plan_engine::lane_gate(&state.read(), sql, &env, &target))
                .await?
                .map(Response::new)
                .ok_or_else(|| Status::not_found("lane"))
        }

        async fn lane_inspect(&self, request: Request<v1::Target>) -> Result<Response<v1::LaneInspection>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            if target.environment_id != self.daemon.environment_id() {
                return Err(Status::not_found("environment is not served by this host"));
            }
            let scope = ReadScope::Plan { mission_id: target.mission_id.clone(), node_id: target.node_id.clone() };
            let env = self.daemon.environment_id().to_owned();
            let state = self.daemon.store.state.clone();
            self.daemon
                .read_sql_authorized(&actor, scope, move |sql| {
                    plan_engine::scope::lane_inspect(&state.read(), sql, &env, &target)
                })
                .await?
                .map(Response::new)
                .ok_or_else(|| Status::not_found("lane"))
        }

        async fn list_node_pipelining(&self, request: Request<v1::ListNodePipeliningRequest>) -> Result<Response<v1::ListNodePipeliningResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let window = request.into_inner().window;
            let target = window_target(&window);
            let scope = ReadScope::Plan { mission_id: target.mission_id.clone(), node_id: target.node_id.clone() };
            let cut = self.daemon.cut();
            let cut_for_read = cut.clone();
            let (rows, page) = self
                .daemon
                .read_state_and_sql_visible(&actor, scope, move |state, sql, viewer| {
                    let queued = pipelining::unfinished(sql)?;
                    let rows: Vec<(String, v1::NodePipelining)> = visible_nodes(state, viewer, &target)
                        .into_iter()
                        .filter_map(|(id, _)| {
                            let row = pipelining::view::node_view(state, &id)?.into_proto(&queued);
                            Some((id, row))
                        })
                        .collect();
                    let scope = with_project_scope(format!("node_pipelining:{}", opt(&target.mission_id)), opt(&target.project_id));
                    let rows = rows.iter().map(|(id, row)| (id.clone(), row)).collect();
                    Ok(paging::page(&cut_for_read, window.as_ref(), &scope, rows))
                })
                .await??;
            Ok(Response::new(v1::ListNodePipeliningResponse { rows, page: Some(page), at: Some(cut.cursor()) }))
        }

        async fn get_scope(&self, request: Request<v1::Target>) -> Result<Response<v1::LeadScope>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            let scope = ReadScope::Scope { mission_id: target.mission_id.clone(), agent_id: target.entity_id.clone() };
            self.daemon
                .read_sql_authorized(&actor, scope, move |sql| plan_engine::scope::get_scope(sql, &target))
                .await
                .map(Response::new)
        }

        async fn check_scope_criteria(&self, request: Request<v1::Target>) -> Result<Response<v1::ScopeCriteriaReport>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            let scope = ReadScope::Scope { mission_id: target.mission_id.clone(), agent_id: target.entity_id.clone() };
            self.daemon
                .read_sql_authorized(&actor, scope, move |sql| plan_engine::scope::check_scope_criteria(sql, &target))
                .await
                .map(Response::new)
        }
    }
}

service! {
    PrService;
    commands {
        link_pr(LinkPrRequest);
        unlink_pr(UnlinkPrRequest);
        watch_pr(WatchPrRequest);
        generate_guide(GenerateGuideRequest);
        reply(ReplyRequest);
        resolve_thread(ResolveThreadRequest);
        approve_pr(ApprovePrRequest);
        withdraw_merge(WithdrawMergeRequest);
    }
    lists {
        list_prs(ListPrsRequest) -> ListPrsResponse |s, r, actor| (ReadScope::PullRequests { pr_id: None }) [with_project_scope("prs".into(), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::PullRequest>(s, |pr| pr_in_project(s, pr, &project_id) && authz::agent_can_see_pr(s, actor, pr))
        };
        list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse |s, r, actor| (ReadScope::PullRequests { pr_id: non_empty_owned(&r.pr_id) }) [with_project_scope(format!("pr_checks:{}", r.pr_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::PrCheck>(s, |check| {
                (r.pr_id.is_empty() || check.pr_id == r.pr_id)
                    && pr_id_in_project(s, &check.pr_id, &project_id)
                    && authz::agent_can_see_pr_id(s, actor, &check.pr_id)
            })
        };
        list_threads(ListThreadsRequest) -> ListThreadsResponse |s, r, actor| (ReadScope::PullRequests { pr_id: non_empty_owned(&r.pr_id) }) [with_project_scope(format!("threads:{}", r.pr_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::ReviewThread>(s, |thread| {
                (r.pr_id.is_empty() || thread.pr_id == r.pr_id)
                    && pr_id_in_project(s, &thread.pr_id, &project_id)
                    && authz::agent_can_see_pr_id(s, actor, &thread.pr_id)
            })
        };
        list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse |s, r, actor| (ReadScope::PullRequests { pr_id: non_empty_owned(&r.pr_id) }) [with_project_scope(format!("guide:{}", r.pr_id), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::GuideEntry>(s, |entry| {
                (r.pr_id.is_empty() || entry.pr_id == r.pr_id)
                    && pr_id_in_project(s, &entry.pr_id, &project_id)
                    && authz::agent_can_see_pr_id(s, actor, &entry.pr_id)
            })
        };
    }
    owned {}
    custom {
        async fn list_changes(&self, request: Request<v1::ListChangesRequest>) -> Result<Response<v1::ListChangesResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_pr_changes(&actor, r).await.map(Response::new)
        }
        async fn list_hunks(&self, request: Request<v1::ListHunksRequest>) -> Result<Response<v1::ListHunksResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_pr_hunks(&actor, r).await.map(Response::new)
        }
    }
}

service! {
    RoutingService;
    commands {
        register_harness(RegisterHarnessRequest);
        discover_models(DiscoverModelsRequest);
        connect_account(ConnectAccountRequest);
        set_fallback_policy(SetFallbackPolicyRequest);
        failback(FailbackRequest);
        update_role(UpdateRoleRequest);
        set_mcp_server(SetMcpServerRequest);
        set_account_status(SetAccountStatusRequest);
        set_agent_route(SetAgentRouteRequest);
        set_model_approval_policy(SetModelApprovalPolicyRequest);
        approve_model(ApproveModelRequest);
        deny_model(DenyModelRequest);
        add_account_source(AddAccountSourceRequest);
        update_account_source(UpdateAccountSourceRequest);
        remove_account_source(RemoveAccountSourceRequest);
        reorder_account_sources(ReorderAccountSourcesRequest);
    }
    lists {
        list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["harnesses".into()] {
            sorted(s.rows::<v1::Harness>().iter()
                .map(|(key, harness)| {
                    let rank = harness.connection.unwrap_or(i32::MAX);
                    (format!("{rank:010}/{}/{key}", harness.label.to_lowercase()), harness)
                })
                .collect())
        };
        list_models(ListModelsRequest) -> ListModelsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("models:{}", opt(&r.harness_key))] {
            by::<v1::Model>(s, |model| r.harness_key.as_ref().is_none_or(|key| &model.harness_key == key))
        };
        list_pools(ListPoolsRequest) -> ListPoolsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("pools:{}", opt(&r.harness_key))] {
            by::<v1::Pool>(s, |pool| r.harness_key.as_ref().is_none_or(|key| &pool.harness_key == key))
        };
        list_accounts(ListAccountsRequest) -> ListAccountsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("accounts:{}:{}", opt(&r.harness_key), opt(&r.pool_key))] {
            s.rows::<v1::Account>().iter()
                .filter(|(_, account)| r.harness_key.as_ref().is_none_or(|key| &account.harness_key == key))
                .filter(|(key, _)| r.pool_key.as_ref().is_none_or(|pool| s.internal.accounts.get(*key).is_some_and(|meta| &meta.pool_key == pool)))
                .map(|(key, account)| (key.clone(), account))
                .collect::<Vec<_>>()
        };
        list_pins(ListPinsRequest) -> ListPinsResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope(format!("pins:{}:{}", opt(&r.account_key), opt(&r.agent_id)), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::Pin>(s, |pin| {
                r.agent_id.as_ref().is_none_or(|agent| &pin.agent_id == agent)
                    && r.account_key.as_ref().is_none_or(|account| &pin.account_key == account)
                    && agent_in_project(s, &pin.agent_id, &project_id)
            })
        };
        list_quotas(ListQuotasRequest) -> ListQuotasResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("quotas:{}", r.account_key)] {
            by::<v1::QuotaWindow>(s, |quota| r.account_key.is_empty() || quota.account_key == r.account_key)
        };
        list_usage(ListUsageRequest) -> ListUsageResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("usage:{}", opt(&r.account_key))] {
            by::<v1::UsageSample>(s, |sample| r.account_key.as_ref().is_none_or(|key| &sample.account_key == key))
        };
        list_policies(ListPoliciesRequest) -> ListPoliciesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["policies".into()] all::<v1::FallbackPolicy>(s);
        list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("fallback_entries:{}", r.chain_id)] {
            let prefix = format!("{}/", r.chain_id);
            s.rows::<v1::FallbackEntry>()
                .range(prefix.clone()..)
                .take_while(|(key, _)| key.starts_with(&prefix))
                .map(|(key, entry)| (key.clone(), entry))
                .collect::<Vec<_>>()
        };
        list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse |s, r, _actor| (ReadScope::HostAdmin) [with_project_scope(format!("route_history:{}", opt(&r.agent_id)), &window_project_id(&r.window))] {
            let project_id = window_project_id(&r.window);
            by::<v1::RouteEvent>(s, |event| {
                r.agent_id.as_ref().is_none_or(|agent| &event.agent_id == agent)
                    && agent_in_project(s, &event.agent_id, &project_id)
            })
        };
        list_roles(ListRolesRequest) -> ListRolesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["roles".into()] all::<v1::Role>(s);
        list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse |s, _r, _actor| (ReadScope::HostAdmin) ["mcp_servers".into()] all::<v1::McpServer>(s);
    }
    owned {
        list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse |s, r, _env, _actor| (ReadScope::HostAdmin) [format!("capabilities:{}:{}", r.harness_key, opt(&r.model_key))] {
            crate::harness::effective_capabilities(s, &r.harness_key, opt(&r.model_key))
                .into_iter()
                .map(|capability| (capability.key.clone(), capability))
                .collect::<Vec<_>>()
        };
    }
    custom {
        async fn get_model_approval_policy(&self, request: Request<v1::GetModelApprovalPolicyRequest>) -> Result<Response<v1::ModelApprovalPolicy>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.read_model_approval_policy(&actor, r).await.map(Response::new)
        }
        async fn list_account_sources(&self, request: Request<v1::ListAccountSourcesRequest>) -> Result<Response<v1::ListAccountSourcesResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_account_sources(&actor, r).await.map(Response::new)
        }
        async fn get_mission_roi_summary(&self, request: Request<v1::Target>) -> Result<Response<v1::MissionRoiSummary>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let target = request.into_inner();
            self.daemon
                .read_sql_authorized(&actor, ReadScope::HostAdmin, move |sql| crate::telemetry::roi_summary(sql, &target))
                .await
                .map(Response::new)
        }
    }
}

service! {
    BrowserService;
    commands {
        bind_tab(BindTabRequest);
        unbind_tab(UnbindTabRequest);
        revoke_bridge_token(RevokeBridgeTokenRequest);
    }
    lists {}
    owned {}
    custom {
        async fn mint_bridge_token(&self, request: Request<v1::MintBridgeTokenRequest>) -> Result<Response<v1::MintBridgeTokenResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingCommand)?;
            let ctx = conn_ctx(&request);
            self.daemon.mint_bridge_token_from(&actor, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn list_tab_bindings(&self, request: Request<v1::ListTabBindingsRequest>) -> Result<Response<v1::ListTabBindingsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::BrowserRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            self.daemon.read_tab_bindings(&actor, r).await.map(Response::new)
        }
        async fn invoke_browser_tool(&self, request: Request<v1::BrowserToolRequest>) -> Result<Response<v1::BrowserToolResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::BrowserCommand)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.invoke_browser_tool(&actor, r).await.map(Response::new)
        }
    }
}

service! {
    UpdateService;
    commands {
        check_for_update(CheckForUpdateRequest);
        stage_update(StageUpdateRequest);
        apply_update(ApplyUpdateRequest);
        cancel_update(CancelUpdateRequest);
        set_update_policy(SetUpdatePolicyRequest);
    }
    lists {}
    owned {}
    custom {
        async fn get_update_status(&self, request: Request<v1::GetUpdateStatusRequest>) -> Result<Response<v1::UpdateStatus>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            self.daemon.read_update_status(&actor, request.into_inner()).await.map(Response::new)
        }
    }
}

fn scheduled_task_page_key(task: &v1::ScheduledTask) -> String {
    let order_i64 = |v: i64| (v as u64) ^ (1u64 << 63);
    format!(
        "{:020}/{:020}/{}",
        order_i64(task.next_run_at_ms.unwrap_or(i64::MAX)),
        order_i64(task.created_at_ms),
        task.id
    )
}

service! {
    ScheduleService;
    commands {
        upsert_scheduled_task(UpsertScheduledTaskRequest);
        delete_scheduled_task(DeleteScheduledTaskRequest);
        run_scheduled_task_now(RunScheduledTaskNowRequest);
    }
    lists {}
    owned {}
    custom {
        async fn list_scheduled_tasks(
            &self,
            request: Request<v1::ListScheduledTasksRequest>,
        ) -> Result<Response<v1::ListScheduledTasksResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.window.as_ref().and_then(|w| w.target.as_ref()))?;
            let cut = self.daemon.cut();
            let auth_scope = ReadScope::ScheduledTasks {
                project_id: r.project_id.clone(),
                scheduled_task_id: r.scheduled_task_id.clone(),
            };
            let cut_for_read = cut.clone();
            let (rows, page) = self
                .daemon
                .read_visible(&actor, auth_scope, move |state, viewer| {
                    let mut effective_req = r.clone();
                    if let ActorKind::Agent { mission_id, .. } = &viewer.actor.kind {
                        let own_project = authz::mission_project(state, mission_id)
                            .ok_or_else(|| Status::permission_denied("agent mission project not found"))?;
                        effective_req.project_id = Some(own_project.to_owned());
                    }
                    let prefix_filter = effective_req
                        .window
                        .as_ref()
                        .map(|w| w.filter.as_str())
                        .filter(|f| !f.is_empty())
                        .map(str::to_owned);
                    let scope = format!(
                        "scheduled_tasks:{}:{}:{}:{}",
                        effective_req.project_id.as_deref().unwrap_or_default().trim(),
                        effective_req.scheduled_task_id.as_deref().unwrap_or_default().trim(),
                        effective_req.enabled_only.unwrap_or(false),
                        prefix_filter.as_deref().unwrap_or_default(),
                    );
                    let mut tasks = crate::scheduled_tasks::list_tasks(state, &effective_req);
                    if let Some(prefix) = prefix_filter.as_deref() {
                        tasks.retain(|task| task.id.starts_with(prefix));
                    }
                    let mut page_window = effective_req.window.clone();
                    if let Some(w) = page_window.as_mut() {
                        w.filter.clear();
                    }
                    let keyed: Vec<(String, &v1::ScheduledTask)> = tasks
                        .iter()
                        .map(|task| (scheduled_task_page_key(task), task))
                        .collect();
                    paging::page(&cut_for_read, page_window.as_ref(), &scope, keyed)
                })
                .await??;
            Ok(Response::new(v1::ListScheduledTasksResponse {
                rows,
                page: Some(page),
                at: Some(cut.cursor()),
            }))
        }
    }
}

type ArtifactChunkStream = std::pin::Pin<
    Box<dyn tokio_stream::Stream<Item = Result<v1::ArtifactChunk, Status>> + Send + 'static>,
>;

service! {
    ArtifactService;
    commands {}
    lists {}
    owned {}
    custom {
        type FetchArtifactStream = ArtifactChunkStream;
        async fn fetch_artifact(&self, request: Request<v1::FetchArtifactRequest>) -> Result<Response<Self::FetchArtifactStream>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let stream = self.daemon.read_artifact(&actor, &request.into_inner()).await?;
            Ok(Response::new(stream))
        }
        async fn upload_artifact(&self, request: Request<v1::UploadArtifactRequest>) -> Result<Response<v1::UploadArtifactResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingCommand)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.upload_artifact(&actor, r).await.map(Response::new)
        }
        async fn render_design_preview(&self, request: Request<v1::RenderDesignPreviewRequest>) -> Result<Response<v1::RenderDesignPreviewResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            let r = request.into_inner();
            self.serves_environment(r.target.as_ref())?;
            self.daemon.render_design_preview(&actor, r).await.map(Response::new)
        }
    }
}

service! {
    EnvironmentService;
    commands {
        begin_pairing(BeginPairingRequest);
        pair_device(PairDeviceRequest);
        revoke_device(RevokeDeviceRequest);
        register_push_token(RegisterPushTokenRequest);
        launch_local_account_login(LaunchLocalAccountLoginRequest);
        link_environment(LinkEnvironmentRequest);
        unlink_environment(UnlinkEnvironmentRequest);
        dispatch_branch(DispatchBranchRequest);
        handoff_mission(HandoffMissionRequest);
        prepare_transfer(PrepareTransferRequest);
        acquire_lease(AcquireLeaseRequest);
        release_lease(ReleaseLeaseRequest);
        cancel_wait(CancelWaitRequest);
        force_release(ForceReleaseRequest);
        declare_resource(DeclareResourceRequest);
    }
    lists {
        list_routes(ListRoutesRequest) -> ListRoutesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["routes".into()] all::<v1::ConnectionRoute>(s);
        list_devices(ListDevicesRequest) -> ListDevicesResponse |s, _r, _actor| (ReadScope::HostAdmin) ["devices".into()] all::<v1::Device>(s);
        list_leases(ListLeasesRequest) -> ListLeasesResponse |s, r, actor| (ReadScope::Leases { resource_key: r.resource_key.clone() }) [format!("leases:{}", opt(&r.resource_key))] {
            by::<v1::Lease>(s, |lease| {
                r.resource_key.as_ref().is_none_or(|key| &lease.resource_key == key)
                    && authz::agent_can_see_lease_holder(s, actor, &lease.holder_id)
            })
        };
        list_waiters(ListWaitersRequest) -> ListWaitersResponse |s, r, actor| (ReadScope::Leases { resource_key: r.resource_key.clone() }) [format!("waiters:{}", opt(&r.resource_key))] {
            sorted(s.rows::<v1::Waiter>().values()
                .filter(|waiter| {
                    r.resource_key.as_ref().is_none_or(|key| &waiter.resource_key == key)
                        && authz::agent_can_see_lease_holder(s, actor, &waiter.holder_id)
                })
                .map(|waiter| (format!("{}/{:012}", waiter.resource_key, waiter.position), waiter))
                .collect())
        };
        list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse |s, r, _actor| (ReadScope::HostAdmin) [format!("host_receipts:{}", opt(&r.origin_environment_id))] {
            by::<v1::HostReceipt>(s, |receipt| r.origin_environment_id.as_ref().is_none_or(|origin| &receipt.origin_environment_id == origin))
        };
        list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse |s, _r, _actor| (ReadScope::HostAdmin) ["handoffs".into()] all::<v1::Handoff>(s);
    }
    owned {}
    custom {
        async fn list_environments(&self, request: Request<v1::ListEnvironmentsRequest>) -> Result<Response<v1::ListEnvironmentsResponse>, Status> {
            let actor = self.authenticate(&request).await?;
            self.gate(&request, &actor, Rpc::ExistingRead)?;
            self.daemon.list_environments(&actor, request.into_inner()).await.map(Response::new)
        }
        async fn create_pairing_offer(&self, request: Request<v1::CreatePairingOfferRequest>) -> Result<Response<v1::CreatePairingOfferResponse>, Status> {
            self.daemon.refuse_while_updating()?;
            let (actor, _) = self.authorize(&request, Rpc::CreatePairingOffer).await?;
            let ctx = conn_ctx(&request);
            mesh::service::create_pairing_offer(&self.daemon, &actor, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn pair_start(&self, request: Request<v1::PairStartRequest>) -> Result<Response<v1::PairStartResponse>, Status> {
            self.daemon.refuse_while_updating()?;
            let ctx = conn_ctx(&request);
            policy::pre_auth(Rpc::PairStart, &ctx).into_result()?;
            mesh::service::pair_start(&self.daemon, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn pair_finish(&self, request: Request<v1::PairFinishRequest>) -> Result<Response<v1::PairFinishResponse>, Status> {
            self.daemon.refuse_while_updating()?;
            let ctx = conn_ctx(&request);
            policy::pre_auth(Rpc::PairFinish, &ctx).into_result()?;
            mesh::service::pair_finish(&self.daemon, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn get_host_pins(&self, request: Request<v1::GetHostPinsRequest>) -> Result<Response<v1::GetHostPinsResponse>, Status> {
            let ctx = conn_ctx(&request);
            policy::pre_auth(Rpc::GetHostPins, &ctx).into_result()?;
            mesh::service::get_host_pins(&self.daemon, &ctx, request.into_inner()).await.map(Response::new)
        }
        async fn issue_read_challenge(&self, request: Request<v1::IssueReadChallengeRequest>) -> Result<Response<v1::IssueReadChallengeResponse>, Status> {
            let (actor, verdict) = self.authorize(&request, Rpc::IssueReadChallenge).await?;
            let ctx = conn_ctx(&request);
            mesh::service::issue_read_challenge(&self.daemon, &actor, &ctx, verdict, request.into_inner()).await.map(Response::new)
        }
        async fn deliver_peer_message(&self, request: Request<v1::DeliverPeerMessageRequest>) -> Result<Response<v1::Receipt>, Status> {
            self.daemon.refuse_while_updating()?;
            let (actor, _) = self.authorize(&request, Rpc::DeliverPeerMessage).await?;
            let ctx = conn_ctx(&request);
            mesh::service::deliver_peer_message(&self.daemon, &actor, &ctx, request.into_inner()).await.map(Response::new)
        }
    }
}

#[tonic::async_trait]
impl DocsService for AkortService {
    async fn index(
        &self,
        request: Request<v1::DocsIndexRequest>,
    ) -> Result<Response<v1::DocsIndexResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = window_target(&request.window);
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.window = with_window_target(request.window.take(), target);
            crate::docs::index::index(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn for_files(
        &self,
        request: Request<v1::DocsForFilesRequest>,
    ) -> Result<Response<v1::DocsForFilesResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = request.target.take().unwrap_or_default();
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.target = Some(target);
            crate::docs::index::for_files(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn search(
        &self,
        request: Request<v1::DocsSearchRequest>,
    ) -> Result<Response<v1::DocsSearchResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = window_target(&request.window);
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.window = with_window_target(request.window.take(), target);
            crate::docs::index::search(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn read(
        &self,
        request: Request<v1::DocsReadRequest>,
    ) -> Result<Response<v1::DocsReadResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = request.target.take().unwrap_or_default();
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.target = Some(target);
            crate::docs::index::read(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn list_stale(
        &self,
        request: Request<v1::DocsListStaleRequest>,
    ) -> Result<Response<v1::DocsListStaleResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let mut request = request.into_inner();
        let target = window_target(&request.window);
        read_docs_scoped(&self.daemon, &actor, target, move |sql, target| {
            request.window = with_window_target(request.window.take(), target);
            crate::docs::index::list_stale(sql, &request)
        })
        .await
        .map(Response::new)
    }

    async fn upsert(
        &self,
        request: Request<v1::DocsUpsertRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }

    async fn mark_verified(
        &self,
        request: Request<v1::DocsMarkVerifiedRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }

    async fn rebuild_index(
        &self,
        request: Request<v1::DocsRebuildIndexRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }

    async fn set_project_repo(
        &self,
        request: Request<v1::SetProjectRepoRequest>,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.submit(request).await
    }
}

#[tonic::async_trait]
impl SearchService for AkortService {
    async fn search(
        &self,
        request: Request<v1::SearchRequest>,
    ) -> Result<Response<v1::SearchResponse>, Status> {
        let actor = self.authenticate(&request).await?;
        self.gate(&request, &actor, Rpc::ExistingRead)?;
        let request = request.into_inner();
        let kinds = request
            .kinds
            .iter()
            .map(|raw| {
                v1::SearchKind::try_from(*raw)
                    .map_err(|_| Status::invalid_argument("unknown search kind"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let cut = self.daemon.cut();
        let env = cut.env.clone();
        let scope = ReadScope::Search {
            mission_id: window_target(&request.window).mission_id,
        };
        let cut_for_read = cut.clone();
        let (rows, page) = self
            .daemon
            .read_visible(&actor, scope, move |s, viewer| {
                let hits = mission::search(s, &env, &request.query, &kinds);
                let rows = hits
                    .iter()
                    .filter(|(_, hit)| authz::agent_can_see_search_hit(s, viewer, hit))
                    .map(|(key, hit)| (key.clone(), hit))
                    .collect();
                paging::page(
                    &cut_for_read,
                    request.window.as_ref(),
                    &format!("search:{}:{:?}", request.query, request.kinds),
                    rows,
                )
            })
            .await??;
        Ok(Response::new(v1::SearchResponse {
            rows,
            page: Some(page),
            at: Some(cut.cursor()),
        }))
    }
}

#[tonic::async_trait]
impl EventStreamService for AkortService {
    type SyncEventsStream = mesh::Revocable<stream::Outbound>;

    async fn sync_events(
        &self,
        request: Request<tonic::Streaming<v1::ClientFrame>>,
    ) -> Result<Response<Self::SyncEventsStream>, Status> {
        let actor = self.authenticate(&request).await?;
        if matches!(
            actor.kind,
            ActorKind::Agent { .. } | ActorKind::Bridge { .. }
        ) {
            return Err(Status::permission_denied(
                "agents may not subscribe to raw SyncEvents",
            ));
        }
        let authz = self.daemon.mesh().subscribe_authz(&actor.device);
        self.gate(&request, &actor, Rpc::SyncEvents)?;
        if self.daemon.is_device_revoked(&actor.device) {
            return Err(Status::permission_denied("device revoked"));
        }
        let ctx = conn_ctx(&request);
        let mut response = Response::new(mesh::revocable(
            authz,
            stream::sync_events(self.daemon.clone(), actor, ctx, request.into_inner()),
        ));
        let metadata = response.metadata_mut();
        if let Ok(value) = self.daemon.environment_id().parse() {
            metadata.insert("x-akort-environment", value);
        }
        if let Ok(value) = self.daemon.stream_epoch().parse() {
            metadata.insert("x-akort-stream-epoch", value);
        }
        Ok(response)
    }
}

impl AkortDaemon {
    pub async fn resume_all(
        &self,
        actor: &Actor,
        request: v1::ResumeAllRequest,
    ) -> Result<v1::ResumeAllResponse, Status> {
        if matches!(
            actor.kind,
            ActorKind::Agent { .. } | ActorKind::Bridge { .. }
        ) {
            return Err(Status::permission_denied(
                "agent actors may not invoke ResumeAll",
            ));
        }
        if self.is_device_revoked(&actor.device) {
            return Err(Status::permission_denied("device revoked"));
        }
        self.refuse_while_updating()?;
        let principal = actor.principal.clone();
        let req = request.clone();
        let outcomes = self
            .host(move |tx| scheduler::resume_all(tx, &principal, &req))
            .await?
            .map_err(|rejection| {
                let code = rejection.code().unwrap_or(v1::IssueCode::InvalidArgument);
                match code {
                    v1::IssueCode::NotFound => Status::not_found("recovery batch"),
                    v1::IssueCode::IdempotencyConflict => {
                        Status::already_exists("idempotency_key was used for a different selection")
                    }
                    _ => Status::invalid_argument(code.as_str_name()),
                }
            })?;
        drop(outcomes);
        self.list_recovery_outcomes(
            actor,
            v1::ListRecoveryOutcomesRequest {
                recovery_id: request.recovery_id,
                idempotency_key: request.idempotency_key,
                page: None,
            },
        )
        .await
    }

    pub async fn list_recovery_outcomes(
        &self,
        actor: &Actor,
        request: v1::ListRecoveryOutcomesRequest,
    ) -> Result<v1::ResumeAllResponse, Status> {
        self.read_authorized(actor, ReadScope::HostAdmin, |_| ())
            .await?;
        let recovery_id = request.recovery_id.clone();
        let key = request.idempotency_key.clone();
        let (outcomes, remaining) = self
            .query_ledger(move |conn| {
                let remaining = scheduler::load_attempt_remaining(conn, &recovery_id, &key)?;
                let outcomes = scheduler::load_outcomes(conn, &recovery_id, &key)?;
                Ok((outcomes, remaining))
            })
            .await?;
        let remaining = remaining.ok_or_else(|| Status::not_found("recovery attempt"))?;
        let cut = self.cut();
        let rows: Vec<(String, &v1::RecoveryLeadOutcome)> = outcomes
            .iter()
            .enumerate()
            .map(|(ordinal, outcome)| (format!("{ordinal:012}"), outcome))
            .collect();
        let scope = format!(
            "recovery_outcomes:{}:{}",
            request.recovery_id, request.idempotency_key
        );
        let (outcomes, page_info) = paging::page_plain(&cut, request.page.as_ref(), &scope, rows)?;
        Ok(v1::ResumeAllResponse {
            recovery_id: request.recovery_id,
            outcomes,
            page_info: Some(page_info),
            remaining_unresolved: remaining,
        })
    }
}

pub async fn serve(
    listener: tokio::net::TcpListener,
    daemon: Arc<AkortDaemon>,
) -> Result<(), crate::DaemonError> {
    serve_with_shutdown(listener, daemon, std::future::pending()).await
}

pub async fn serve_with_shutdown(
    listener: tokio::net::TcpListener,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    daemon.check_plaintext_listener(listener.local_addr()?)?;
    let scoped_worker = daemon.try_spawn_configured_outbox_worker();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let served = crate::router(daemon)
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    if let Some((stop_tx, handle)) = scoped_worker {
        stop_tx.send_replace(true);
        let _ = handle.await;
    }
    served?;
    Ok(())
}

#[cfg(unix)]
pub async fn bind_uds(
    socket_path: &std::path::Path,
) -> Result<tokio::net::UnixListener, crate::DaemonError> {
    crate::ipc::bind_local_uds(socket_path).await
}

#[cfg(unix)]
pub async fn serve_unix_listener_with_shutdown(
    listener: tokio::net::UnixListener,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    let scoped_worker = daemon.try_spawn_configured_outbox_worker();
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
    let served = crate::router(daemon)
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    if let Some((stop_tx, handle)) = scoped_worker {
        stop_tx.send_replace(true);
        let _ = handle.await;
    }
    served?;
    Ok(())
}

#[cfg(windows)]
pub async fn serve_named_pipe_with_shutdown(
    listener: crate::ipc::NamedPipeListener,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    let scoped_worker = daemon.try_spawn_configured_outbox_worker();
    let (incoming, fatal_rx) = listener.into_incoming_with_errors();
    let served = serve_until_fatal(
        crate::router(daemon).serve_with_incoming_shutdown(incoming, shutdown),
        fatal_rx,
    )
    .await;
    if let Some((stop_tx, handle)) = scoped_worker {
        stop_tx.send_replace(true);
        let _ = handle.await;
    }
    served
}

/// Resolves on a fatal accept error without waiting for graceful drain, which an open stream can hold forever.
#[cfg(any(windows, test))]
async fn serve_until_fatal<S>(
    serve: S,
    fatal_rx: tokio::sync::oneshot::Receiver<std::io::Error>,
) -> Result<(), crate::DaemonError>
where
    S: std::future::Future<Output = Result<(), tonic::transport::Error>>,
{
    tokio::select! {
        biased;
        Ok(fatal) = fatal_rx => Err(crate::DaemonError::Io(fatal)),
        served = serve => served.map_err(crate::DaemonError::from),
    }
}

#[cfg(test)]
mod fatal_tests {
    #[tokio::test]
    async fn a_fatal_accept_error_ends_serving_while_a_stream_holds_drain_open() {
        let (fatal_tx, fatal_rx) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(super::serve_until_fatal(std::future::pending(), fatal_rx));
        fatal_tx
            .send(std::io::Error::other("pipe rollover failed"))
            .expect("fatal sent");
        match serving.await.expect("serve task") {
            Err(crate::DaemonError::Io(error)) => {
                assert_eq!(error.to_string(), "pipe rollover failed");
            }
            other => panic!("expected the fatal io error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_dropped_fatal_sender_leaves_serving_to_the_server() {
        let (fatal_tx, fatal_rx) = tokio::sync::oneshot::channel::<std::io::Error>();
        drop(fatal_tx);
        super::serve_until_fatal(std::future::ready(Ok(())), fatal_rx)
            .await
            .expect("clean serve result");
    }
}

#[cfg(unix)]
pub async fn serve_uds_with_shutdown(
    socket_path: impl AsRef<std::path::Path>,
    daemon: Arc<AkortDaemon>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), crate::DaemonError> {
    let socket_path = socket_path.as_ref().to_path_buf();
    let listener = bind_uds(&socket_path).await?;
    let served = serve_unix_listener_with_shutdown(listener, daemon, shutdown).await;
    let _ = std::fs::remove_file(&socket_path);
    served
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use hyper_util::rt::TokioIo;
    use tonic::metadata::MetadataValue;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::{DaemonConfig, UNIX_SOCKET_FILE};
    use crate::fixture::{at, ids};

    #[tokio::test]
    async fn uds_channel_enforces_0600_session_token_and_agent_scoping() {
        let base = if std::env::temp_dir().as_os_str().len() > 50 {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let suffix = &uuid::Uuid::now_v7().simple().to_string()[..12];
        let dir = base.join(format!("akort-uds-{suffix}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let socket_path: PathBuf = dir.join(UNIX_SOCKET_FILE);
        let listener = bind_uds(&socket_path).await.expect("bind uds");
        let mode = std::fs::metadata(&socket_path)
            .expect("sock metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_daemon = daemon.clone();
        let server_task = tokio::spawn(async move {
            serve_unix_listener_with_shutdown(listener, server_daemon, async move {
                let _ = stop_rx.await;
            })
            .await
        });

        let connect_path = socket_path.clone();
        let channel = tonic::transport::Endpoint::try_from("http://[::]:50051")
            .expect("endpoint")
            .connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                let path = connect_path.clone();
                async move {
                    let stream = tokio::net::UnixStream::connect(path).await?;
                    Ok::<_, std::io::Error>(TokioIo::new(stream))
                }
            }))
            .await
            .expect("connect uds");

        let mut missions = v1::mission_service_client::MissionServiceClient::new(channel.clone());
        let mut plan = v1::plan_service_client::PlanServiceClient::new(channel.clone());
        let mut events =
            v1::event_stream_service_client::EventStreamServiceClient::new(channel.clone());

        let unauth = missions
            .list_missions(v1::ListMissionsRequest::default())
            .await
            .expect_err("unauthenticated UDS call must fail");
        assert_eq!(unauth.code(), tonic::Code::Unauthenticated);

        let mut authed_req = tonic::Request::new(v1::ListMissionsRequest::default());
        authed_req.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
        );
        let list = missions
            .list_missions(authed_req)
            .await
            .expect("authenticated owner UDS call succeeds")
            .into_inner();
        assert!(!list.rows.is_empty());

        let bearer = "akort-agent:tok-uds-w1:0123456789abcdef0123456789abcdef";
        let digest = authz::token_digest_hex(bearer);
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                         VALUES ('tok-uds-w1', 'agent-w001', 'implementer', ?1, 1, 1, ?2, 0)",
                        rusqlite::params![ids::MISSION_LIVE, digest],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("insert");

        let mut agent_missions_req = tonic::Request::new(v1::ListMissionsRequest::default());
        agent_missions_req.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(bearer).expect("metadata"),
        );
        assert_eq!(
            missions
                .list_missions(agent_missions_req)
                .await
                .expect_err("agent denied HostAdmin ListMissions over UDS")
                .code(),
            tonic::Code::PermissionDenied
        );

        let mut agent_nodes_req = tonic::Request::new(v1::ListNodesRequest::default());
        agent_nodes_req.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(bearer).expect("metadata"),
        );
        let nodes = plan
            .list_nodes(agent_nodes_req)
            .await
            .expect("agent allowed Plan ListNodes over UDS")
            .into_inner();
        assert!(!nodes.rows.is_empty());

        let (_tx, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(1);
        let mut agent_stream_req =
            tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
        agent_stream_req.metadata_mut().insert(
            CREDENTIAL_HEADER,
            MetadataValue::try_from(bearer).expect("metadata"),
        );
        assert_eq!(
            events
                .sync_events(agent_stream_req)
                .await
                .expect_err("agent denied raw SyncEvents")
                .code(),
            tonic::Code::PermissionDenied
        );

        let _ = stop_tx.send(());
        server_task
            .await
            .expect("join server")
            .expect("server exit ok");
        let _ = std::fs::remove_file(&socket_path);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn device_request(ctx: ConnCtx, credential: Option<&str>) -> Request<v1::ListMissionsRequest> {
        let mut request = Request::new(v1::ListMissionsRequest::default());
        request.extensions_mut().insert(ctx);
        if let Some(credential) = credential {
            request
                .metadata_mut()
                .insert(DEVICE_HEADER, MetadataValue::from_static("phone"));
            request.metadata_mut().insert(
                CREDENTIAL_HEADER,
                MetadataValue::try_from(credential).expect("metadata"),
            );
        }
        request
    }

    /// A TLS connection carries the acceptor's `ConnCtx` and no tonic `remote_addr`; the owner
    /// token must still be judged remote, never as an in-process local call.
    #[tokio::test]
    async fn an_owner_token_over_tls_is_never_local_and_denied_on_owner_only_rpcs() {
        let dir = std::env::temp_dir().join(format!(
            "akort-owner-tls-{}",
            &uuid::Uuid::now_v7().simple().to_string()[..12]
        ));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
        let service = AkortService::new(daemon.clone());
        let owner_over = |ctx: Option<ConnCtx>| {
            let mut request = Request::new(());
            if let Some(ctx) = ctx {
                request.extensions_mut().insert(ctx);
            }
            request.metadata_mut().insert(
                CREDENTIAL_HEADER,
                MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
            );
            request
        };
        let tls = ConnCtx {
            locality: mesh::Locality::Remote,
            transport: mesh::Transport::Tls,
            binding: mesh::ChannelBinding::TlsExporter([3; 32]),
            mesh_peer: None,
            device_static: None,
        };
        let over_tls = owner_over(Some(tls));
        assert!(over_tls.remote_addr().is_none(), "the gap the fix closes");
        assert!(
            service.authenticate(&over_tls).await.is_err(),
            "an owner token over TLS is not a local owner"
        );
        for rpc in [
            Rpc::CreatePairingOffer,
            Rpc::SetCredentialShare,
            Rpc::TransferCredentialOwner,
            Rpc::ForceFenceDispatch,
        ] {
            assert!(
                service.authorize(&over_tls, rpc).await.is_err(),
                "{rpc:?} over TLS"
            );
        }
        let local = owner_over(Some(ConnCtx::from_peer_transport(
            PeerTransport::UnixSocket,
        )));
        assert!(
            service
                .authorize(&local, Rpc::CreatePairingOffer)
                .await
                .is_ok(),
            "control: the same token over UDS is the owner"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn revoked_grant_is_denied_on_the_next_call_and_after_restart() {
        use crate::mesh::{ChannelBinding, DeviceGrant, Locality, Scope, ScopeSet, Transport};
        let dir = std::env::temp_dir().join(format!("akort-revoke-{}", uuid::Uuid::now_v7()));
        let open = || {
            AkortDaemon::open(
                DaemonConfig::new(&dir)
                    .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                    .with_atlas_seed(),
            )
            .expect("open daemon")
        };
        let daemon = open();
        let grant = DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: [1; 32],
            x25519_pub: [2; 32],
            scopes: ScopeSet::of(&[Scope::Read, Scope::Write]),
            revoked: false,
        };
        let digest = crate::daemon::credential_digest("phone", "phone-secret");
        daemon
            .host(move |tx| {
                let device_ref = tx.make_ref("devices", "phone", 1);
                tx.put(v1::Device {
                    r#ref: Some(device_ref),
                    principal_id: "owner".into(),
                    ..Default::default()
                });
                tx.internal()
                    .device_credentials
                    .insert("phone".into(), digest);
                assert!(mesh::insert_device_key(tx, &grant, b"cert", 1)?);
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let tls = ConnCtx {
            locality: Locality::Remote,
            transport: Transport::Tls,
            binding: ChannelBinding::TlsExporter([5; 32]),
            mesh_peer: None,
            device_static: None,
        };
        let coord = ConnCtx {
            transport: Transport::CoordNoise,
            binding: ChannelBinding::Noise([6; 32]),
            device_static: Some([2; 32]),
            ..tls.clone()
        };
        let calls = |daemon: Arc<AkortDaemon>| {
            let tls = tls.clone();
            let coord = coord.clone();
            async move {
                let service = AkortService::new(daemon);
                let bearer = service
                    .list_missions(device_request(tls.clone(), Some("phone-secret")))
                    .await
                    .map(|_| ())
                    .map_err(|status| status.code());
                let noise = service
                    .list_missions(device_request(coord, None))
                    .await
                    .map(|_| ())
                    .map_err(|status| status.code());
                let loopback = service
                    .list_missions(device_request(
                        ConnCtx::from_peer_transport(PeerTransport::LoopbackTcp),
                        Some("phone-secret"),
                    ))
                    .await
                    .map(|_| ())
                    .map_err(|status| status.code());
                (bearer, noise, loopback)
            }
        };
        let (bearer, noise, loopback) = calls(daemon.clone()).await;
        assert_eq!(bearer, Ok(()), "TLS bearer with a read grant");
        assert_eq!(noise, Ok(()), "CoordNoise static resolves the device");
        assert_eq!(
            loopback,
            Err(tonic::Code::PermissionDenied),
            "grants are not usable outside S3's D transports"
        );

        let mut authz = daemon.mesh().subscribe_authz("phone");
        let revoke = v1::RevokeDeviceRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                device_id: "desktop-local".into(),
                target: Some(v1::Target {
                    environment_id: daemon.environment_id().to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            device_id: "phone".into(),
        };
        let receipt = daemon
            .submit(&Actor::owner(), revoke)
            .await
            .expect("revoke");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
        assert!(
            authz.has_changed().expect("epoch open"),
            "open streams are told before the receipt returns"
        );
        authz.mark_unchanged();
        let (bearer, noise, _) = calls(daemon.clone()).await;
        assert!(
            bearer.is_err() && noise.is_err(),
            "next call is denied: {bearer:?} {noise:?}"
        );
        let revoked_in_sql: bool = daemon
            .query_ledger(|conn| {
                Ok(conn.query_row(
                    "SELECT revoked FROM device_keys WHERE device_id = 'phone'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("query");
        assert!(
            revoked_in_sql,
            "legacy revoke marks device_keys in the same writer tx"
        );
        daemon.shutdown();
        drop(daemon);

        let reopened = open();
        assert!(
            reopened
                .mesh()
                .device_grant("phone")
                .expect("grant")
                .revoked
        );
        let (bearer, noise, _) = calls(reopened.clone()).await;
        assert!(
            bearer.is_err() && noise.is_err(),
            "still denied after restart"
        );
        reopened.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn peer_lease_release_retry_replays_and_a_rotated_pin_is_rejected_in_the_writer() {
        use crate::mesh::{ChannelBinding, Locality, MeshPeer, PeerPin, Transport};
        let dir = std::env::temp_dir().join(format!("akort-peer-lease-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
        )
        .expect("open daemon");
        let env = daemon.environment_id().to_owned();
        let pin = |key: u8| PeerPin {
            env_id: "env-b".into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: [key; 32],
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        let first_pin = pin(0xA);
        daemon
            .host(move |tx| {
                mesh::pin_peer(tx, &first_pin, 1)?;
                tx.internal().resources.insert(
                    "gpu".into(),
                    crate::state::ResourceMeta {
                        capacity: 1,
                        ..Default::default()
                    },
                );
                tx.sql()
                    .execute(
                        "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id, lease_expires_at, state, last_contact_ms)
                         VALUES ('d1', 'r', 't', 's', 'env-b', 0, 'running', 0)",
                        [],
                    )
                    .map_err(|_| crate::error::unsupported())?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let ctx = |key: u8| ConnCtx {
            locality: Locality::Remote,
            transport: Transport::MeshNoise,
            binding: ChannelBinding::Noise([4; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: "env-b".into(),
                noise_static: [key; 32],
            }),
            device_static: None,
        };
        let peer = Actor::device("peer:env-b", "peer:env-b");
        let meta = || {
            Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                device_id: "peer:env-b".into(),
                target: Some(v1::Target {
                    environment_id: env.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let acquired = daemon
            .submit_from(
                &peer,
                &ctx(0xA),
                v1::AcquireLeaseRequest {
                    meta: meta(),
                    resource_key: "gpu".into(),
                    holder_id: "d1".into(),
                    slots: 1,
                    ..Default::default()
                },
            )
            .await
            .expect("acquire");
        assert_eq!(acquired.phase, Some(v1::ReceiptPhase::Completed as i32));
        let lease = acquired.result.expect("lease ref");
        let release = v1::ReleaseLeaseRequest {
            meta: meta(),
            lease_id: lease.id.clone(),
            fence: acquired.revision,
        };
        let released = daemon
            .submit_from(&peer, &ctx(0xA), release.clone())
            .await
            .expect("release");
        assert_eq!(released.phase, Some(v1::ReceiptPhase::Completed as i32));
        let retried = daemon
            .submit_from(&peer, &ctx(0xA), release)
            .await
            .expect("an identical retry replays although the lease row is gone");
        assert_eq!(retried, released);

        let foreign = daemon
            .submit_from(
                &peer,
                &ctx(0xA),
                v1::AcquireLeaseRequest {
                    meta: meta(),
                    resource_key: "gpu".into(),
                    holder_id: "someone-else".into(),
                    slots: 1,
                    ..Default::default()
                },
            )
            .await
            .expect_err("holder must be this peer's dispatch");
        assert_eq!(foreign.code(), tonic::Code::PermissionDenied);

        let queued_under_a = v1::AcquireLeaseRequest {
            meta: meta(),
            resource_key: "gpu".into(),
            holder_id: "d1".into(),
            slots: 1,
            ..Default::default()
        };
        let rotated = pin(0xB);
        daemon
            .host(move |tx| mesh::pin_peer(tx, &rotated, 2))
            .await
            .expect("host")
            .expect("rotate");
        let stale = daemon
            .submit_from(&peer, &ctx(0xA), queued_under_a)
            .await
            .expect_err("authenticated under the replaced key");
        assert_eq!(stale.code(), tonic::Code::PermissionDenied);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bounded_list_transcript_honours_the_requested_read_cut() {
        let dir = std::env::temp_dir().join(format!(
            "akort-transcript-cut-{}",
            &uuid::Uuid::now_v7().simple().to_string()[..12]
        ));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let service = AkortService::new(daemon.clone());
        let read = |at: Option<v1::Cursor>| {
            let mut request = Request::new(v1::ListTranscriptRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some(ids::THREAD_COORDINATOR.into()),
                        ..Default::default()
                    }),
                    at,
                    ..Default::default()
                }),
                bounds: Some(v1::TranscriptReadBounds {
                    start: Some(v1::transcript_read_bounds::Start::Tail(5)),
                    ..Default::default()
                }),
            });
            request
                .extensions_mut()
                .insert(ConnCtx::from_peer_transport(PeerTransport::UnixSocket));
            request.metadata_mut().insert(
                CREDENTIAL_HEADER,
                MetadataValue::try_from(daemon.owner_session_token()).expect("metadata"),
            );
            MissionService::list_transcript(&service, request)
        };
        let pinned = read(None)
            .await
            .expect("unpinned bounded read")
            .into_inner()
            .at
            .expect("bounded read returns its cut");
        read(Some(pinned.clone()))
            .await
            .expect("the cut a prior response returned is honoured");
        for (label, at) in [
            (
                "stale epoch",
                v1::Cursor {
                    stream_epoch: format!("{}-old", pinned.stream_epoch),
                    ..pinned.clone()
                },
            ),
            (
                "future cursor",
                v1::Cursor {
                    cursor: pinned.cursor + 1,
                    ..pinned.clone()
                },
            ),
        ] {
            let refused = read(Some(at)).await.expect_err(label);
            assert_eq!(refused.code(), tonic::Code::FailedPrecondition, "{label}");
            assert_eq!(refused.message(), "SNAPSHOT_EXPIRED", "{label}");
        }

        // An out-of-band commit stands in for one SQLite holds before the writer publishes its head.
        let committed = pinned.cursor + 1;
        rusqlite::Connection::open(&daemon.store.path)
            .expect("side connection")
            .execute(
                "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body) VALUES (?1, ?2, ?3, ?4, 'test', 'test', x'')",
                rusqlite::params![
                    pinned.environment_id,
                    pinned.stream_epoch,
                    committed as i64,
                    uuid::Uuid::now_v7().to_string()
                ],
            )
            .expect("commit past the published head");
        assert_eq!(daemon.cut().head, pinned.cursor, "in-memory head lags");
        let lagging = read(Some(v1::Cursor {
            cursor: committed,
            ..pinned.clone()
        }))
        .await
        .expect("a cursor committed in SQLite is honoured despite the lagging head")
        .into_inner()
        .at
        .expect("cut");
        assert_eq!(lagging.cursor, committed);
        let refused = read(Some(v1::Cursor {
            cursor: committed + 1,
            ..pinned.clone()
        }))
        .await
        .expect_err("still a future cursor against the pinned SQL cut");
        assert_eq!(refused.message(), "SNAPSHOT_EXPIRED");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn schedule_service_scopes_agent_list_and_pages_consistently() {
        let dir = std::env::temp_dir().join(format!(
            "akort-schedule-rpc-{}",
            &uuid::Uuid::now_v7().simple().to_string()[..12]
        ));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let lead_bearer = "akort-agent:tok-sched-lead:0123456789abcdef0123456789abcdef";
        let worker_bearer = "akort-agent:tok-sched-worker:abcdef0123456789abcdef0123456789";
        let lead_digest = authz::token_digest_hex(lead_bearer);
        let worker_digest = authz::token_digest_hex(worker_bearer);
        daemon
            .host(move |tx| {
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", "proj-other", 1)),
                    name: "Other Project".into(),
                    ..Default::default()
                });
                tx.sql
                    .execute(
                        "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                         VALUES ('tok-sched-lead', ?1, 'coordinator', ?2, 1, 1, ?3, 0)",
                        rusqlite::params![ids::AGENT_COORDINATOR, ids::MISSION_LIVE, lead_digest],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                tx.sql
                    .execute(
                        "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                         VALUES ('tok-sched-worker', 'agent-w001', 'implementer', ?1, 1, 1, ?2, 0)",
                        rusqlite::params![ids::MISSION_LIVE, worker_digest],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");

        let service = AkortService::new(daemon.clone());
        let env = daemon.environment_id().to_owned();
        let owner_token = daemon.owner_session_token().to_owned();
        fn authed_req<T>(body: T, token: &str) -> Request<T> {
            let mut req = Request::new(body);
            req.extensions_mut()
                .insert(ConnCtx::from_peer_transport(PeerTransport::UnixSocket));
            req.metadata_mut().insert(
                CREDENTIAL_HEADER,
                MetadataValue::try_from(token).expect("metadata"),
            );
            req
        }
        let upsert =
            |label: &str, project_id: &str, every_ms: u64| v1::UpsertScheduledTaskRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: uuid::Uuid::now_v7().to_string(),
                    device_id: "desktop-local".to_owned(),
                    target: Some(v1::Target {
                        environment_id: env.clone(),
                        ..Default::default()
                    }),
                    expected_revision: 0,
                }),
                project_id: Some(project_id.to_owned()),
                title: Some(format!("Task {label}")),
                prompt: Some("Run task".to_owned()),
                trigger: Some(v1::ScheduledTaskTrigger {
                    kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                        v1::IntervalTrigger { every_ms },
                    )),
                }),
                enabled: Some(true),
                ..Default::default()
            };

        let t1 = ScheduleService::upsert_scheduled_task(
            &service,
            authed_req(upsert("rpc-1", ids::PROJECT_ATLAS, 120_000), &owner_token),
        )
        .await
        .expect("t1")
        .into_inner()
        .result
        .expect("ref")
        .id;
        let t2 = ScheduleService::upsert_scheduled_task(
            &service,
            authed_req(upsert("rpc-2", "proj-other", 60_000), &owner_token),
        )
        .await
        .expect("t2")
        .into_inner()
        .result
        .expect("ref")
        .id;

        // Owner sees both tasks ordered by next_run_at_ms and can page with page_size = 1.
        let p1 = ScheduleService::list_scheduled_tasks(
            &service,
            authed_req(
                v1::ListScheduledTasksRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 1,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                &owner_token,
            ),
        )
        .await
        .expect("page 1")
        .into_inner();
        assert_eq!(p1.rows.len(), 1);
        assert_eq!(p1.rows[0].id, t2);
        let token = p1.page.expect("page").next_page_token;
        assert!(!token.is_empty());
        let p2 = ScheduleService::list_scheduled_tasks(
            &service,
            authed_req(
                v1::ListScheduledTasksRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 1,
                            page_token: token,
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                &owner_token,
            ),
        )
        .await
        .expect("page 2")
        .into_inner();
        assert_eq!(p2.rows.len(), 1);
        assert_eq!(p2.rows[0].id, t1);
        assert!(!p2.page.expect("page").has_more);

        // Coordinator agent listing with project_id: None is forced to its own project.
        let agent_list = ScheduleService::list_scheduled_tasks(
            &service,
            authed_req(v1::ListScheduledTasksRequest::default(), lead_bearer),
        )
        .await
        .expect("agent list")
        .into_inner();
        assert_eq!(agent_list.rows.len(), 1);
        assert_eq!(agent_list.rows[0].id, t1);

        // Coordinator denied listing another project; worker denied completely.
        assert_eq!(
            ScheduleService::list_scheduled_tasks(
                &service,
                authed_req(
                    v1::ListScheduledTasksRequest {
                        project_id: Some("proj-other".into()),
                        ..Default::default()
                    },
                    lead_bearer,
                ),
            )
            .await
            .expect_err("cross-project denied")
            .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            ScheduleService::list_scheduled_tasks(
                &service,
                authed_req(v1::ListScheduledTasksRequest::default(), worker_bearer),
            )
            .await
            .expect_err("worker denied")
            .code(),
            tonic::Code::PermissionDenied
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
