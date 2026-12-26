// SPDX-License-Identifier: AGPL-3.0-only
//! Zero-stub production RPC matrix: every public `akort.v1` RPC over a live tonic server through the
//! generated clients `akort-client` exports, plus scoped-caller and Owner-only denial proofs.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_client::v1;
use akort_client::v1::artifact_service_client::ArtifactServiceClient;
use akort_client::v1::browser_service_client::BrowserServiceClient;
use akort_client::v1::desktop_service_client::DesktopServiceClient;
use akort_client::v1::docs_service_client::DocsServiceClient;
use akort_client::v1::environment_service_client::EnvironmentServiceClient;
use akort_client::v1::event_stream_service_client::EventStreamServiceClient;
use akort_client::v1::mission_service_client::MissionServiceClient;
use akort_client::v1::plan_service_client::PlanServiceClient;
use akort_client::v1::pr_service_client::PrServiceClient;
use akort_client::v1::project_service_client::ProjectServiceClient;
use akort_client::v1::routing_service_client::RoutingServiceClient;
use akort_client::v1::schedule_service_client::ScheduleServiceClient;
use akort_client::v1::search_service_client::SearchServiceClient;
use akort_client::v1::tree_service_client::TreeServiceClient;
use akort_client::v1::update_service_client::UpdateServiceClient;
use akort_client::{GrpcAuth, GrpcTransport};
use akort_daemon::fixture::ids;
use akort_daemon::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon::plan_engine::verify::{MANIFEST_MEDIA_TYPE, VerifyConfig};
use akort_daemon::routing::accounts::{self, LocalLoginCommand, LocalLoginConfig};
use akort_daemon::{AkortDaemon, DaemonConfig};
use common::*;
use sha2::{Digest, Sha256};
use tokio_stream::StreamExt;
use tonic::Code;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;

const NOT_SERVED: &str = "is not served yet";
const CALL_DEADLINE: Duration = Duration::from_secs(20);
const SR_ROOT: &str = "agent-sr-root";
const AI_ROOT: &str = "agent-ai-root";

/// Caller credentials sent on every call, exactly as `akort-client`'s `GrpcAuth` attaches them.
#[derive(Clone)]
struct Caller {
    actor: Option<String>,
    device: String,
    credential: String,
}

impl tonic::service::Interceptor for Caller {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        let metadata = request.metadata_mut();
        if let Some(actor) = &self.actor {
            metadata.insert(
                akort_daemon::server::ACTOR_HEADER,
                actor.parse().expect("actor header"),
            );
        }
        metadata.insert(
            akort_daemon::server::DEVICE_HEADER,
            self.device.parse().expect("device header"),
        );
        metadata.insert(
            akort_daemon::server::CREDENTIAL_HEADER,
            self.credential.parse().expect("credential header"),
        );
        Ok(request)
    }
}

impl Caller {
    fn owner(daemon: &AkortDaemon) -> Self {
        Self {
            actor: Some("owner".into()),
            device: "desktop-local".into(),
            credential: daemon.owner_session_token().to_string(),
        }
    }

    fn phone() -> Self {
        Self {
            actor: None,
            device: ids::DEVICE_PHONE.into(),
            credential: ids::DEVICE_PHONE_CREDENTIAL.into(),
        }
    }

    fn grpc_auth(&self) -> GrpcAuth {
        GrpcAuth::new(
            self.actor.clone().unwrap_or_default(),
            self.device.clone(),
            self.credential.clone(),
        )
    }
}

/// A local agent bearer minted through the production token authority.
struct Agent {
    caller: Caller,
}

impl Agent {
    async fn mint(daemon: &AkortDaemon, agent_id: &str, role: &str) -> Self {
        let mission = daemon
            .read(|s| {
                s.internal
                    .agents
                    .get(agent_id)
                    .map(|m| m.mission_id.clone())
            })
            .expect("seeded agent");
        let pin = match daemon.read(|s| s.get::<v1::Pin>(agent_id).map(|p| p.generation)) {
            Some(generation) => generation,
            None => {
                let pinned = agent_id.to_owned();
                daemon
                    .host(move |tx| {
                        tx.put(v1::Pin {
                            agent_id: pinned,
                            generation: 1,
                            ..Default::default()
                        });
                        Ok(())
                    })
                    .await
                    .expect("host")
                    .expect("pin");
                1
            }
        };
        let owner_epoch = daemon.read(|s| {
            s.internal
                .missions
                .get(&mission)
                .map_or(1, |m| m.owner_epoch)
        });
        let minted = McpTokenAuthority::new()
            .expect("authority")
            .mint_agent_token(
                daemon,
                MintTokenSpec {
                    agent_id: agent_id.into(),
                    role_key: role.into(),
                    mission_id: mission,
                    owner_epoch,
                    pin_generation: pin,
                },
            )
            .await
            .expect("mint agent token");
        Self {
            caller: Caller {
                actor: Some(agent_id.into()),
                device: akort_daemon::authz::agent_device_id(agent_id),
                credential: minted.bearer.to_string(),
            },
        }
    }

    fn meta(&self, target: v1::Target) -> Option<v1::CommandMeta> {
        let mut meta = meta(target, 0);
        if let Some(meta) = meta.as_mut() {
            meta.device_id = self.caller.device.clone();
        }
        meta
    }
}

/// A live loopback tonic server over one daemon.
struct Live {
    daemon: Arc<AkortDaemon>,
    channel: Channel,
    endpoint: String,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), akort_daemon::DaemonError>>,
}

impl Live {
    async fn start(daemon: Arc<AkortDaemon>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(akort_daemon::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        let channel = tonic::transport::Endpoint::from_shared(endpoint.clone())
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        Self {
            daemon,
            channel,
            endpoint,
            stop,
            server,
        }
    }

    fn owner(&self) -> Caller {
        Caller::owner(&self.daemon)
    }

    fn missions(
        &self,
        caller: &Caller,
    ) -> MissionServiceClient<InterceptedService<Channel, Caller>> {
        MissionServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    fn projects(
        &self,
        caller: &Caller,
    ) -> ProjectServiceClient<InterceptedService<Channel, Caller>> {
        ProjectServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    fn plan(&self, caller: &Caller) -> PlanServiceClient<InterceptedService<Channel, Caller>> {
        PlanServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    fn routing(
        &self,
        caller: &Caller,
    ) -> RoutingServiceClient<InterceptedService<Channel, Caller>> {
        RoutingServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    fn browser(
        &self,
        caller: &Caller,
    ) -> BrowserServiceClient<InterceptedService<Channel, Caller>> {
        BrowserServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    fn update(&self, caller: &Caller) -> UpdateServiceClient<InterceptedService<Channel, Caller>> {
        UpdateServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    async fn shutdown(self) {
        let _ = self.stop.send(());
        self.server.await.expect("join").expect("serve");
        shutdown(self.daemon);
    }
}

fn pascal_case(snake: &str) -> String {
    snake
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

/// Every `rpc` of the public `akort.v1` services, keyed `Service/Rpc`; `PeerMeshService` is host-to-host only.
fn public_proto_rpcs() -> BTreeSet<String> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proto/akort/v1");
    let mut rpcs = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).expect("proto dir") {
        let path = entry.expect("proto entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("proto") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("read proto");
        let mut service = None::<String>;
        for line in source.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("service ") {
                service = rest.split_whitespace().next().map(str::to_owned);
            } else if line == "}" {
                service = None;
            } else if let Some(rest) = line.strip_prefix("rpc ") {
                let service = service.as_deref().expect("rpc outside a service");
                let name = rest.split('(').next().expect("rpc name").trim();
                if service != "PeerMeshService" {
                    assert!(
                        rpcs.insert(format!("{service}/{name}")),
                        "duplicate {service}/{name}"
                    );
                }
            }
        }
    }
    rpcs
}

fn pending_rpcs() -> BTreeSet<&'static str> {
    akort_daemon::ipc::PENDING_RPCS
        .iter()
        .chain(akort_daemon::browser::PENDING_RPCS)
        .chain(akort_daemon::updater::PENDING_RPCS)
        .copied()
        .collect()
}

/// A response downcast to `Receipt` when it is one, so pending commands can be told apart.
fn receipt_of<T: Any>(value: T) -> Option<v1::Receipt> {
    (Box::new(value) as Box<dyn Any>)
        .downcast::<v1::Receipt>()
        .ok()
        .map(|receipt| *receipt)
}

type Outcome = Result<Option<v1::Receipt>, tonic::Status>;

async fn observe<T: Any>(
    rpc: &str,
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Outcome {
    tokio::time::timeout(CALL_DEADLINE, call)
        .await
        .unwrap_or_else(|_| panic!("{rpc} did not answer within {CALL_DEADLINE:?}"))
        .map(|response| receipt_of(response.into_inner()))
}

#[derive(Default)]
struct Matrix(BTreeMap<String, Outcome>);

impl Matrix {
    fn record(&mut self, service: &str, method: &str, outcome: Outcome) {
        let key = format!("{service}/{}", pascal_case(method));
        assert!(self.0.insert(key.clone(), outcome).is_none(), "{key} twice");
    }
}

macro_rules! drive {
    ($matrix:ident, $service:literal, $client:ident { $( $method:ident ( $req:expr ) ),* $(,)? }) => {
        $(
            let outcome = observe(
                concat!($service, "/", stringify!($method)),
                $client.$method($req),
            )
            .await;
            $matrix.record($service, stringify!($method), outcome);
        )*
    };
}

macro_rules! cmd {
    ($ty:ident) => {{
        let mut request = v1::$ty::default();
        request.meta = meta(local(), 0);
        request
    }};
}

fn win() -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(local()),
        page: Some(v1::PageRequest {
            page_size: 10,
            page_token: String::new(),
        }),
        ..Default::default()
    })
}

fn thread_window(thread: Option<&str>, entity: Option<&str>) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(v1::Target {
            thread_id: thread.map(str::to_owned),
            entity_id: entity.map(str::to_owned),
            ..local()
        }),
        page: Some(v1::PageRequest {
            page_size: 50,
            page_token: String::new(),
        }),
        ..Default::default()
    })
}

fn is_pending_answer(outcome: &Outcome) -> bool {
    match outcome {
        Err(status) => status.code() == Code::Unimplemented,
        Ok(Some(receipt)) => {
            phase(receipt) == v1::ReceiptPhase::Rejected
                && issue(receipt) == Some(v1::IssueCode::Unsupported)
        }
        Ok(None) => false,
    }
}

async fn drive_projects(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut projects = live.projects(&owner);
    let target = v1::Target {
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..local()
    };
    drive!(m, "ProjectService", projects {
        get_project(v1::GetProjectRequest { target: Some(target.clone()) }),
        list_projects(v1::ListProjectRecordsRequest { window: win(), archive_filter: None }),
        upsert_project(cmd!(UpsertProjectRequest)),
        update_project(cmd!(UpdateProjectRequest)),
        get_project_favicon(v1::GetProjectFaviconRequest { target: Some(target) }),
    });
}

async fn drive_missions(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut missions = live.missions(&owner);
    drive!(m, "MissionService", missions {
        list_projects(v1::ListProjectsRequest { window: win() }),
        list_imports(v1::ListImportsRequest { window: win() }),
        list_import_items(v1::ListImportItemsRequest::default()),
        list_missions(v1::ListMissionsRequest { window: win() }),
        list_waves(v1::ListWavesRequest { window: win() }),
        list_transcript(v1::ListTranscriptRequest { window: win(), bounds: None }),
        list_markers(v1::ListMarkersRequest { window: win() }),
        list_queue(v1::ListQueueRequest { window: win() }),
        list_stages(v1::ListStagesRequest { window: win() }),
        list_checks(v1::ListChecksRequest { window: win(), ..Default::default() }),
        list_todos(v1::ListTodosRequest { window: win() }),
        list_requests(v1::ListRequestsRequest { window: win() }),
        list_blockers(v1::ListBlockersRequest { window: win(), ..Default::default() }),
        list_artifacts(v1::ListArtifactsRequest { window: win() }),
        list_chunks(v1::ListChunksRequest::default()),
        list_thread_read_grants(v1::ListThreadReadGrantsRequest { window: win() }),
        get_receipt(v1::ReceiptQuery::default()),
        stage_batch(cmd!(StageBatchRequest)),
        create_project(cmd!(CreateProjectRequest)),
        preview_import(cmd!(PreviewImportRequest)),
        stage_import(cmd!(StageImportRequest)),
        commit_import(cmd!(CommitImportRequest)),
        cancel_import(cmd!(CancelImportRequest)),
        remove_import(cmd!(RemoveImportRequest)),
        create_mission(cmd!(CreateMissionRequest)),
        archive_mission(cmd!(ArchiveMissionRequest)),
        rename_mission(cmd!(RenameMissionRequest)),
        regenerate_mission_title(cmd!(RegenerateMissionTitleRequest)),
        clear_context(cmd!(ClearContextRequest)),
        send(cmd!(SendRequest)),
        send_with_attachments(cmd!(SendWithAttachmentsRequest)),
        queue(cmd!(QueueRequest)),
        edit_queue(cmd!(EditQueueRequest)),
        steer(cmd!(SteerRequest)),
        answer_request(cmd!(AnswerRequestRequest)),
        update_stage(cmd!(UpdateStageRequest)),
        update_todo(cmd!(UpdateTodoRequest)),
        ask_parent(cmd!(AskParentRequest)),
        escalate(cmd!(EscalateRequest)),
        set_permissions(cmd!(SetPermissionsRequest)),
        create_thread_read_grant(cmd!(CreateThreadReadGrantRequest)),
        revoke_thread_read_grant(cmd!(RevokeThreadReadGrantRequest)),
    });
}

async fn drive_tree(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    let mut tree = TreeServiceClient::with_interceptor(ch.clone(), owner.clone());
    drive!(m, "TreeService", tree {
        list_subtree(v1::ListSubtreeRequest { window: win(), ..Default::default() }),
        list_ancestors(v1::ListAncestorsRequest::default()),
        list_folded_milestones(v1::ListFoldedMilestonesRequest::default()),
        list_wave_members(v1::ListWaveMembersRequest::default()),
        list_watchers(v1::ListWatchersRequest::default()),
        list_watcher_runs(v1::ListWatcherRunsRequest::default()),
        list_processes(v1::ListProcessesRequest::default()),
        list_logs(v1::ListLogsRequest::default()),
        list_recovery_batches(v1::ListRecoveryBatchesRequest::default()),
        list_recovery_leads(v1::ListRecoveryLeadsRequest::default()),
        resume_all(v1::ResumeAllRequest::default()),
        list_recovery_outcomes(v1::ListRecoveryOutcomesRequest::default()),
        spawn(cmd!(SpawnRequest)),
        stop_agent(cmd!(StopAgentRequest)),
        stop_subtree(cmd!(StopSubtreeRequest)),
        stop_all(cmd!(StopAllRequest)),
        resume_agent(cmd!(ResumeAgentRequest)),
        restart_agent(cmd!(RestartAgentRequest)),
        pause_tree(cmd!(PauseTreeRequest)),
        resume_tree(cmd!(ResumeTreeRequest)),
        set_watcher(cmd!(SetWatcherRequest)),
        kill_process(cmd!(KillProcessRequest)),
        open_wave(cmd!(OpenWaveRequest)),
        seal_wave(cmd!(SealWaveRequest)),
        notify_watcher_parent(cmd!(NotifyWatcherParentRequest)),
    });
}

async fn drive_plan(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut plan = live.plan(&owner);
    drive!(m, "PlanService", plan {
        list_nodes(v1::ListNodesRequest::default()),
        list_edges(v1::ListEdgesRequest::default()),
        list_delta(v1::ListDeltaRequest::default()),
        list_findings(v1::ListFindingsRequest::default()),
        list_milestones(v1::ListMilestonesRequest::default()),
        list_milestone_range(v1::ListMilestoneRangeRequest::default()),
        list_file_locks(v1::ListFileLocksRequest::default()),
        list_contracts(v1::ListContractsRequest::default()),
        list_landing_stages(v1::ListLandingStagesRequest::default()),
        list_node_pipelining(v1::ListNodePipeliningRequest::default()),
        get_lane_gate(node(ids::NODE_MAP_VIEW)),
        lane_inspect(node(ids::NODE_MAP_VIEW)),
        get_scope(entity(ids::AGENT_CLIENT)),
        check_scope_criteria(entity(ids::AGENT_CLIENT)),
        get_design_gate(v1::Target { entity_id: Some(ids::NODE_MAP_VIEW.into()), ..node(ids::NODE_MAP_VIEW) }),
        edit_node(cmd!(EditNodeRequest)),
        review_delta(cmd!(ReviewDeltaRequest)),
        run_ready(cmd!(RunReadyRequest)),
        grant_files(cmd!(GrantFilesRequest)),
        release_files(cmd!(ReleaseFilesRequest)),
        publish_contract(cmd!(PublishContractRequest)),
        plan_verify_lane(cmd!(PlanVerifyLaneRequest)),
        review_submit(cmd!(ReviewSubmitRequest)),
        triage_finding(cmd!(TriageFindingRequest)),
        update_finding(cmd!(UpdateFindingRequest)),
        mark_done(cmd!(MarkDoneRequest)),
        land_lane(cmd!(LandLaneRequest)),
        retry_landing(cmd!(RetryLandingRequest)),
        compact_plan(cmd!(CompactPlanRequest)),
        update_scope(cmd!(UpdateScopeRequest)),
        adopt_agent(cmd!(AdoptAgentRequest)),
        attach_design(cmd!(AttachDesignRequest)),
        approve_design(cmd!(ApproveDesignRequest)),
        revise_design(cmd!(ReviseDesignRequest)),
        waive_design_gate(cmd!(WaiveDesignGateRequest)),
        reconcile_upstream(cmd!(ReconcileUpstreamRequest)),
    });
}

async fn drive_pr(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    let mut pr = PrServiceClient::with_interceptor(ch.clone(), owner.clone());
    drive!(m, "PrService", pr {
        list_prs(v1::ListPrsRequest::default()),
        list_pr_checks(v1::ListPrChecksRequest::default()),
        list_review_guide(v1::ListReviewGuideRequest::default()),
        list_threads(v1::ListThreadsRequest::default()),
        list_changes(v1::ListChangesRequest::default()),
        list_hunks(v1::ListHunksRequest::default()),
        link_pr(cmd!(LinkPrRequest)),
        unlink_pr(cmd!(UnlinkPrRequest)),
        watch_pr(cmd!(WatchPrRequest)),
        generate_guide(cmd!(GenerateGuideRequest)),
        reply(cmd!(ReplyRequest)),
        resolve_thread(cmd!(ResolveThreadRequest)),
        approve_pr(cmd!(ApprovePrRequest)),
        withdraw_merge(cmd!(WithdrawMergeRequest)),
    });
}

async fn drive_routing(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut routing = live.routing(&owner);
    drive!(m, "RoutingService", routing {
        list_harnesses(v1::ListHarnessesRequest { window: win() }),
        list_models(v1::ListModelsRequest::default()),
        list_pools(v1::ListPoolsRequest::default()),
        list_accounts(v1::ListAccountsRequest::default()),
        list_pins(v1::ListPinsRequest::default()),
        list_quotas(v1::ListQuotasRequest::default()),
        list_usage(v1::ListUsageRequest::default()),
        get_mission_roi_summary(mission(ids::MISSION_LIVE)),
        list_capabilities(v1::ListCapabilitiesRequest::default()),
        list_policies(v1::ListPoliciesRequest::default()),
        list_fallback_entries(v1::ListFallbackEntriesRequest::default()),
        list_route_history(v1::ListRouteHistoryRequest::default()),
        list_roles(v1::ListRolesRequest::default()),
        list_mcp_servers(v1::ListMcpServersRequest::default()),
        get_model_approval_policy(v1::GetModelApprovalPolicyRequest {
            target: Some(local()),
            role_key: ids::ROLE_PROBE.into(),
            model_key: ids::MODEL_CLAUDE_OPUS.into(),
        }),
        list_account_sources(v1::ListAccountSourcesRequest { window: win(), ..Default::default() }),
        register_harness(cmd!(RegisterHarnessRequest)),
        discover_models(cmd!(DiscoverModelsRequest)),
        connect_account(cmd!(ConnectAccountRequest)),
        set_fallback_policy(cmd!(SetFallbackPolicyRequest)),
        failback(cmd!(FailbackRequest)),
        update_role(cmd!(UpdateRoleRequest)),
        set_mcp_server(cmd!(SetMcpServerRequest)),
        set_account_status(v1::SetAccountStatusRequest::default()),
        set_agent_route(cmd!(SetAgentRouteRequest)),
        set_model_approval_policy(cmd!(SetModelApprovalPolicyRequest)),
        approve_model(cmd!(ApproveModelRequest)),
        deny_model(cmd!(DenyModelRequest)),
        add_account_source(cmd!(AddAccountSourceRequest)),
        update_account_source(cmd!(UpdateAccountSourceRequest)),
        remove_account_source(cmd!(RemoveAccountSourceRequest)),
        reorder_account_sources(cmd!(ReorderAccountSourcesRequest)),
    });
}

fn continue_login(code: Option<&str>) -> v1::ContinueAccountLoginRequest {
    v1::ContinueAccountLoginRequest {
        target: Some(local()),
        client_request_id: akort_proto::new_request_id(),
        code: code.map(str::to_owned),
    }
}

async fn drive_environment(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    let mut environment = EnvironmentServiceClient::with_interceptor(ch.clone(), owner.clone());
    drive!(m, "EnvironmentService", environment {
        list_environments(v1::ListEnvironmentsRequest::default()),
        list_routes(v1::ListRoutesRequest::default()),
        list_devices(v1::ListDevicesRequest::default()),
        list_leases(v1::ListLeasesRequest::default()),
        list_waiters(v1::ListWaitersRequest::default()),
        list_host_receipts(v1::ListHostReceiptsRequest::default()),
        list_handoffs(v1::ListHandoffsRequest::default()),
        begin_pairing(cmd!(BeginPairingRequest)),
        pair_device(cmd!(PairDeviceRequest)),
        revoke_device(cmd!(RevokeDeviceRequest)),
        register_push_token(cmd!(RegisterPushTokenRequest)),
        launch_local_account_login(cmd!(LaunchLocalAccountLoginRequest)),
        link_environment(cmd!(LinkEnvironmentRequest)),
        unlink_environment(cmd!(UnlinkEnvironmentRequest)),
        dispatch_branch(cmd!(DispatchBranchRequest)),
        handoff_mission(cmd!(HandoffMissionRequest)),
        prepare_transfer(cmd!(PrepareTransferRequest)),
        deliver_peer_message(cmd!(DeliverPeerMessageRequest)),
        acquire_lease(cmd!(AcquireLeaseRequest)),
        release_lease(cmd!(ReleaseLeaseRequest)),
        cancel_wait(cmd!(CancelWaitRequest)),
        force_release(cmd!(ForceReleaseRequest)),
        declare_resource(cmd!(DeclareResourceRequest)),
        create_pairing_offer(v1::CreatePairingOfferRequest::default()),
        pair_start(v1::PairStartRequest::default()),
        pair_finish(v1::PairFinishRequest::default()),
        get_host_pins(v1::GetHostPinsRequest::default()),
        issue_read_challenge(v1::IssueReadChallengeRequest::default()),
        continue_account_login(continue_login(Some("4/code"))),
    });
}

async fn drive_search(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    let mut search = SearchServiceClient::with_interceptor(ch.clone(), owner.clone());
    drive!(m, "SearchService", search {
        search(v1::SearchRequest::default()),
    });
}

async fn drive_schedule(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    let mut schedule = ScheduleServiceClient::with_interceptor(ch, owner);
    drive!(m, "ScheduleService", schedule {
        list_scheduled_tasks(v1::ListScheduledTasksRequest { window: win(), ..Default::default() }),
        upsert_scheduled_task(cmd!(UpsertScheduledTaskRequest)),
        delete_scheduled_task(cmd!(DeleteScheduledTaskRequest)),
        run_scheduled_task_now(cmd!(RunScheduledTaskNowRequest)),
    });
}

async fn drive_docs(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    let mut docs = DocsServiceClient::with_interceptor(ch.clone(), owner.clone());
    drive!(m, "DocsService", docs {
        index(v1::DocsIndexRequest::default()),
        for_files(v1::DocsForFilesRequest::default()),
        search(v1::DocsSearchRequest::default()),
        read(v1::DocsReadRequest::default()),
        list_stale(v1::DocsListStaleRequest::default()),
        upsert(cmd!(DocsUpsertRequest)),
        mark_verified(cmd!(DocsMarkVerifiedRequest)),
        rebuild_index(cmd!(DocsRebuildIndexRequest)),
        set_project_repo(cmd!(SetProjectRepoRequest)),
    });
}

async fn drive_browser(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut browser = live.browser(&owner);
    drive!(m, "BrowserService", browser {
        list_tab_bindings(v1::ListTabBindingsRequest { window: win() }),
        bind_tab(v1::BindTabRequest {
            meta: meta(local(), 0),
            binding: Some(v1::BrowserTabBinding {
                mission_id: ids::MISSION_LIVE.into(),
                tab_id: "tab-1".into(),
                origin: "https://example.test".into(),
                attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
                external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
                ..Default::default()
            }),
        }),
        unbind_tab(cmd!(UnbindTabRequest)),
        invoke_browser_tool(v1::BrowserToolRequest { target: Some(local()), ..Default::default() }),
        mint_bridge_token(v1::MintBridgeTokenRequest::default()),
        revoke_bridge_token(cmd!(RevokeBridgeTokenRequest)),
    });
}

async fn drive_update(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut update = live.update(&owner);
    drive!(m, "UpdateService", update {
        get_update_status(v1::GetUpdateStatusRequest::default()),
        check_for_update(cmd!(CheckForUpdateRequest)),
        stage_update(cmd!(StageUpdateRequest)),
        apply_update(cmd!(ApplyUpdateRequest)),
        cancel_update(cmd!(CancelUpdateRequest)),
        set_update_policy(cmd!(SetUpdatePolicyRequest)),
    });
}

/// The matrix server is loopback TCP, where even the owner is refused; `processes::local_ipc` proves the served path.
async fn drive_desktop(live: &Live, m: &mut Matrix) {
    let mut desktop = DesktopServiceClient::with_interceptor(live.channel.clone(), live.owner());
    drive!(m, "DesktopService", desktop {
        attach_desktop(v1::AttachDesktopRequest { instance_id: "rpc-matrix".into() }),
    });
    let refused = m.0["DesktopService/AttachDesktop"].as_ref();
    assert_eq!(
        refused.expect_err("local IPC only").code(),
        Code::PermissionDenied
    );
}

async fn drive_streams(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    // Server streams: establishing the stream runs the handler; the first item proves it answered.
    let mut artifacts = ArtifactServiceClient::with_interceptor(ch.clone(), owner.clone());
    let fetched = observe(
        "ArtifactService/FetchArtifact",
        artifacts.fetch_artifact(v1::FetchArtifactRequest {
            target: Some(local()),
            artifact_id: "rpc-matrix-missing".into(),
            ..Default::default()
        }),
    )
    .await;
    m.record("ArtifactService", "fetch_artifact", fetched);
    let uploaded = observe(
        "ArtifactService/UploadArtifact",
        artifacts.upload_artifact(upload("text/plain", "matrix.txt", b"rpc-matrix".to_vec())),
    )
    .await;
    m.record("ArtifactService", "upload_artifact", uploaded);
    let rendered = observe(
        "ArtifactService/RenderDesignPreview",
        artifacts.render_design_preview(v1::RenderDesignPreviewRequest {
            target: Some(local()),
            ..Default::default()
        }),
    )
    .await;
    m.record("ArtifactService", "render_design_preview", rendered);

    let (frames, outbound) = tokio::sync::mpsc::channel::<v1::ClientFrame>(1);
    let mut events = EventStreamServiceClient::with_interceptor(ch.clone(), owner.clone());
    let mut inbound = tokio::time::timeout(
        CALL_DEADLINE,
        events.sync_events(tokio_stream::wrappers::ReceiverStream::new(outbound)),
    )
    .await
    .expect("SyncEvents answers within the deadline")
    .expect("SyncEvents opens for the owner")
    .into_inner();
    frames
        .send(v1::ClientFrame {
            frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
                interest_id: "rpc-matrix".into(),
                generation: 1,
                target: Some(local()),
                collection: "queue".into(),
                stream_epoch: Some(live.daemon.stream_epoch().into()),
                ..Default::default()
            })),
        })
        .await
        .expect("SyncEvents accepts a Subscribe frame");
    let first = tokio::time::timeout(CALL_DEADLINE, inbound.next())
        .await
        .expect("SyncEvents answers Subscribe within the deadline")
        .expect("SyncEvents stays open after Subscribe")
        .expect("SyncEvents returns a frame without gRPC error")
        .frame;
    match first {
        Some(v1::server_frame::Frame::Ready(ready)) => {
            assert_eq!(
                (ready.interest_id.as_str(), ready.generation),
                ("rpc-matrix", 1)
            );
        }
        other => panic!("SyncEvents first frame is not Ready: {other:?}"),
    }
    drop(frames);
    m.record("EventStreamService", "sync_events", Ok(None));
}

#[tokio::test]
async fn every_public_rpc_is_served_and_pending_rpcs_stay_truthful() {
    let dir = TestDir::new("rpc-matrix");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let mut m = Matrix::default();

    Box::pin(drive_missions(&live, &mut m)).await;
    Box::pin(drive_projects(&live, &mut m)).await;
    Box::pin(drive_tree(&live, &mut m)).await;
    Box::pin(drive_plan(&live, &mut m)).await;
    Box::pin(drive_pr(&live, &mut m)).await;
    Box::pin(drive_routing(&live, &mut m)).await;
    Box::pin(drive_environment(&live, &mut m)).await;
    Box::pin(drive_search(&live, &mut m)).await;
    Box::pin(drive_schedule(&live, &mut m)).await;
    Box::pin(drive_docs(&live, &mut m)).await;
    Box::pin(drive_browser(&live, &mut m)).await;
    Box::pin(drive_update(&live, &mut m)).await;
    Box::pin(drive_desktop(&live, &mut m)).await;
    Box::pin(drive_streams(&live, &mut m)).await;

    let declared = public_proto_rpcs();
    let services: BTreeSet<_> = declared
        .iter()
        .map(|rpc| rpc.split('/').next().expect("service"))
        .collect();
    assert_eq!(services.len(), 15, "public services: {services:?}");
    assert_eq!(declared.len(), 214, "public RPC count drifted");
    let exercised: BTreeSet<String> = m.0.keys().cloned().collect();
    assert_eq!(
        exercised
            .symmetric_difference(&declared)
            .collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "the matrix must exercise exactly the declared public RPCs"
    );

    let pending = pending_rpcs();
    let rpc_names: BTreeSet<&str> = declared
        .iter()
        .map(|rpc| rpc.split('/').nth(1).expect("rpc"))
        .collect();
    for name in &pending {
        assert!(
            rpc_names.contains(name),
            "PENDING_RPCS names unknown {name}"
        );
    }
    let mut pending_seen = 0;
    let mut violations = Vec::new();
    for (rpc, outcome) in &m.0 {
        let is_pending = pending.contains(rpc.split('/').nth(1).expect("rpc"));
        pending_seen += usize::from(is_pending);
        violations.extend(matrix_violations(rpc, outcome, is_pending));
    }
    assert_eq!(violations, Vec::<String>::new());
    assert_eq!(pending_seen, pending.len());
    live.shutdown().await;
}

/// Pending RPCs must answer like their stub and every other RPC must not.
fn matrix_violations(rpc: &str, outcome: &Outcome, is_pending: bool) -> Vec<String> {
    let mut violations = Vec::new();
    if let Err(status) = outcome
        && status.message().contains(NOT_SERVED)
    {
        violations.push(format!("{rpc} answers not_served: {status:?}"));
    }
    if is_pending != is_pending_answer(outcome) {
        violations.push(if is_pending {
            format!(
                "{rpc} is in PENDING_RPCS but the Owner call did not reach its stub: {outcome:?}"
            )
        } else {
            format!("{rpc} is not pending yet answers like a stub: {outcome:?}")
        });
    }
    violations
}

#[test]
fn matrix_classifier_rejects_stub_answers_from_non_pending_rpcs() {
    let stub_receipt = Ok(Some(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        issue: Some(v1::Issue {
            code: Some(v1::IssueCode::Unsupported as i32),
            ..Default::default()
        }),
        ..Default::default()
    }));
    let unimplemented = Err(tonic::Status::unimplemented("stub"));
    let served = Ok(None);
    for stub in [&stub_receipt, &unimplemented] {
        assert_eq!(
            matrix_violations("S/Live", stub, false).len(),
            1,
            "{stub:?}"
        );
        assert!(
            matrix_violations("S/Pending", stub, true).is_empty(),
            "{stub:?}"
        );
    }
    assert!(matrix_violations("S/Live", &served, false).is_empty());
    assert_eq!(matrix_violations("S/Pending", &served, true).len(), 1);
}

fn assert_code<T: std::fmt::Debug>(result: Result<T, tonic::Status>, code: Code, what: &str) {
    let status = result.expect_err(what);
    assert_eq!(status.code(), code, "{what}: {status:?}");
    assert!(!status.message().contains(NOT_SERVED), "{what}: {status:?}");
}

async fn grant_thread(live: &Live, grantee: &str, thread: &str) -> String {
    let receipt = live
        .missions(&live.owner())
        .create_thread_read_grant(v1::CreateThreadReadGrantRequest {
            meta: meta(local(), 0),
            thread_id: thread.into(),
            grantee_id: grantee.into(),
            grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        })
        .await
        .expect("create grant")
        .into_inner();
    assert_accepted(&receipt);
    receipt.result.expect("grant ref").id
}

#[tokio::test]
async fn thread_read_grants_are_scoped_to_the_granted_agent() {
    let dir = TestDir::new("rpc-matrix-grants");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let grant_id = grant_thread(&live, SR_ROOT, ids::THREAD_MAP_VIEW).await;
    let granted = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let ungranted = Agent::mint(&live.daemon, AI_ROOT, "coordinator").await;

    let mut reader = live.missions(&granted.caller);
    for (thread, entity) in [
        (Some(ids::THREAD_MAP_VIEW), None),
        (None, Some(ids::THREAD_MAP_VIEW)),
    ] {
        let rows = reader
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
                window: thread_window(thread, entity),
            })
            .await
            .expect("the grantee lists its foreign-mission grant")
            .into_inner()
            .rows;
        let ids: Vec<_> = rows
            .iter()
            .map(|row| row.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default())
            .collect();
        assert_eq!(ids, vec![grant_id.clone()], "{thread:?}/{entity:?}");
        assert_eq!(rows[0].thread_id, ids::THREAD_MAP_VIEW);
        assert_eq!(rows[0].grantee_id, SR_ROOT);
    }

    let mut outsider = live.missions(&ungranted.caller);
    for window in [thread_window(Some(ids::THREAD_MAP_VIEW), None), win()] {
        let rows = outsider
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest { window })
            .await
            .expect("an ungranted agent reads its own (empty) grants")
            .into_inner()
            .rows;
        assert!(rows.is_empty(), "foreign grants leaked: {rows:?}");
    }

    assert_code(
        reader
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
                window: thread_window(Some(ids::THREAD_MAP_VIEW), Some(ids::THREAD_COORDINATOR)),
            })
            .await,
        Code::InvalidArgument,
        "disagreeing thread_id/entity_id",
    );
    live.shutdown().await;
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[tokio::test]
async fn fetch_artifact_streams_from_the_configured_manifest_root_to_mission_agents_only() {
    let dir = TestDir::new("rpc-matrix-artifact");
    let manifest_root = TestDir::new("rpc-matrix-manifests");
    let manifest = b"{\"attempt_id\":\"att-matrix\"}\n{\"passed\":true}\n".to_vec();
    let digest = sha256_hex(&manifest);
    std::fs::create_dir_all(manifest_root.path().join("sha256")).expect("sha256 dir");
    std::fs::write(manifest_root.path().join("sha256").join(&digest), &manifest)
        .expect("write manifest");
    let mut config = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_account_providers(akort_daemon::harness::providers::account_port())
        .with_atlas_seed();
    config.verify = VerifyConfig {
        manifest_root: Some(manifest_root.path().to_path_buf()),
        ..Default::default()
    };
    let daemon = AkortDaemon::open(config).expect("open daemon");
    assert!(
        !dir.path()
            .join("verify/manifests/sha256")
            .join(&digest)
            .exists(),
        "the bytes exist only under the custom manifest root"
    );
    let (sha, len) = (digest.clone(), manifest.len() as u64);
    daemon
        .host(move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "att-matrix", 1)),
                source_revision: "cafebabe".into(),
                digest: format!("sha256:{sha}"),
                media_type: MANIFEST_MEDIA_TYPE.into(),
                size_bytes: len,
                author_id: ids::AGENT_EVENTS.into(),
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("artifact");
    let live = Live::start(daemon).await;
    let request = v1::FetchArtifactRequest {
        target: Some(local()),
        artifact_id: "att-matrix".into(),
        expected_sha256: String::new(),
        offset: 0,
    };

    let same_mission = Agent::mint(&live.daemon, ids::AGENT_CLIENT, "lead").await;
    let mut stream =
        ArtifactServiceClient::with_interceptor(live.channel.clone(), same_mission.caller.clone())
            .fetch_artifact(request.clone())
            .await
            .expect("a same-mission agent opens the stream")
            .into_inner();
    let mut chunks = Vec::new();
    while let Some(chunk) = tokio::time::timeout(CALL_DEADLINE, stream.next())
        .await
        .expect("chunk within deadline")
    {
        chunks.push(chunk.expect("chunk"));
    }
    let streamed: Vec<u8> = chunks.iter().flat_map(|c| c.data.clone()).collect();
    assert_eq!(streamed, manifest);
    assert!(chunks.iter().all(|c| c.sha256 == digest));

    let transport =
        GrpcTransport::connect_with_auth(&live.endpoint, Some(same_mission.caller.grpc_auth()))
            .await
            .expect("akort-client transport");
    let verified = transport
        .fetch_artifact_bytes(request.clone(), 1 << 20)
        .await
        .expect("akort-client verifies the streamed digest");
    assert_eq!(verified, manifest);

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let denied =
        ArtifactServiceClient::with_interceptor(live.channel.clone(), foreign.caller.clone())
            .fetch_artifact(request)
            .await;
    let denied = match denied {
        Ok(response) => response
            .into_inner()
            .next()
            .await
            .expect("an item")
            .map(|_| ()),
        Err(status) => Err(status),
    };
    assert_code(
        denied,
        Code::PermissionDenied,
        "cross-mission FetchArtifact",
    );
    live.shutdown().await;
}

#[tokio::test]
async fn browser_reads_and_tools_deny_cross_mission_agents_before_the_stub() {
    let dir = TestDir::new("rpc-matrix-browser-scope");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let live_mission = || v1::Target {
        mission_id: Some(ids::MISSION_LIVE.into()),
        ..local()
    };
    let bindings = || v1::ListTabBindingsRequest {
        window: Some(v1::Window {
            target: Some(live_mission()),
            ..win().expect("window")
        }),
    };
    let tool = || v1::BrowserToolRequest {
        target: Some(live_mission()),
        call_id: "rpc-matrix-tool".into(),
        ..Default::default()
    };

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    live.browser(&coordinator.caller)
        .list_tab_bindings(bindings())
        .await
        .expect("a same-mission agent lists its mission's tab bindings");
    assert_code(
        live.browser(&coordinator.caller)
            .invoke_browser_tool(tool())
            .await,
        Code::InvalidArgument,
        "a same-mission agent reaches the InvokeBrowserTool handler",
    );

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    assert_code(
        live.browser(&foreign.caller)
            .list_tab_bindings(bindings())
            .await,
        Code::PermissionDenied,
        "cross-mission ListTabBindings",
    );
    assert_code(
        live.browser(&foreign.caller)
            .invoke_browser_tool(tool())
            .await,
        Code::PermissionDenied,
        "cross-mission InvokeBrowserTool",
    );
    live.shutdown().await;
}

fn gate_target(node: Option<&str>, entity: Option<&str>) -> v1::Target {
    v1::Target {
        node_id: node.map(str::to_owned),
        entity_id: entity.map(str::to_owned),
        ..local()
    }
}

#[tokio::test]
async fn design_gate_reads_follow_mission_scope() {
    let dir = TestDir::new("rpc-matrix-design");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let target = gate_target(Some(ids::NODE_MAP_VIEW), Some(ids::NODE_MAP_VIEW));
    let owner_gate = live
        .plan(&live.owner())
        .get_design_gate(target.clone())
        .await
        .expect("owner reads the gate")
        .into_inner();
    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let agent_gate = live
        .plan(&coordinator.caller)
        .get_design_gate(target.clone())
        .await
        .expect("a same-mission agent reads the gate")
        .into_inner();
    assert_eq!(agent_gate, owner_gate);

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    assert_code(
        live.plan(&foreign.caller).get_design_gate(target).await,
        Code::PermissionDenied,
        "cross-mission GetDesignGate",
    );
    let mut plan = live.plan(&live.owner());
    assert_code(
        plan.get_design_gate(gate_target(
            Some(ids::NODE_MAP_VIEW),
            Some(ids::NODE_LOCATION_STREAM),
        ))
        .await,
        Code::InvalidArgument,
        "disagreeing node_id/entity_id",
    );
    assert_code(
        plan.get_design_gate(gate_target(Some(ids::NODE_MAP_VIEW), None))
            .await,
        Code::InvalidArgument,
        "missing entity_id",
    );
    live.shutdown().await;
}

/// Counts every open, read or listing of `folder` and its files since the last call.
#[cfg(target_os = "linux")]
struct ReadWatch(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl ReadWatch {
    fn on(folder: &std::path::Path) -> Self {
        use rustix::fs::inotify::{CreateFlags, WatchFlags, add_watch, init};

        let watch = init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).expect("inotify");
        add_watch(&watch, folder, WatchFlags::OPEN | WatchFlags::ACCESS).expect("watch");
        Self(watch)
    }

    fn reads(&self) -> usize {
        let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
        let mut events = rustix::fs::inotify::Reader::new(&self.0, &mut buffer);
        let mut seen = 0;
        loop {
            match events.next() {
                Ok(_) => seen += 1,
                Err(rustix::io::Errno::AGAIN) => return seen,
                Err(error) => panic!("inotify: {error}"),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_login_scan_reads_no_file_for_a_device_or_an_agent() {
    let (dir, user) = (
        TestDir::new("rpc-matrix-scan"),
        TestDir::new("rpc-matrix-scan-home"),
    );
    let planted = user.path().join(".claude");
    std::fs::create_dir(&planted).expect("planted folder");
    std::fs::write(
        planted.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-planted"}}"#,
    )
    .expect("planted login");
    let config = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_account_providers(akort_daemon::harness::providers::account_port())
        .with_user_home(Some(user.path().to_path_buf()))
        .with_atlas_seed();
    let live = Live::start(AkortDaemon::open(config).expect("open daemon")).await;
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let scan = || v1::ListAccountSourcesRequest {
        window: win(),
        scan_local_logins: true,
    };

    live.plan(&agent.caller)
        .get_design_gate(gate_target(
            Some(ids::NODE_MAP_VIEW),
            Some(ids::NODE_MAP_VIEW),
        ))
        .await
        .expect("the agent's token is valid");
    let watch = ReadWatch::on(&planted);
    for (who, caller) in [("device", Caller::phone()), ("agent", agent.caller.clone())] {
        assert_code(
            live.routing(&caller).list_account_sources(scan()).await,
            Code::PermissionDenied,
            &format!("{who} login scan"),
        );
        assert_eq!(watch.reads(), 0, "{who}: refused before any read");
    }

    let listed = live
        .routing(&live.owner())
        .list_account_sources(scan())
        .await
        .expect("owner scans")
        .into_inner();
    let logins = listed.local_logins.expect("the scan ran").logins;
    assert_eq!(logins.len(), 1, "{logins:?}");
    assert_eq!(logins[0].provider_key, "claude");
    assert!(logins[0].source_path.ends_with("/.claude"), "{logins:?}");
    assert!(watch.reads() > 0, "the watch sees the scan of the owner");
    live.shutdown().await;
}

#[tokio::test]
async fn host_admin_and_owner_only_reads_deny_the_wrong_callers() {
    let dir = TestDir::new("rpc-matrix-host-admin");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let policy = || v1::GetModelApprovalPolicyRequest {
        target: Some(local()),
        role_key: ids::ROLE_PROBE.into(),
        model_key: ids::MODEL_CLAUDE_OPUS.into(),
    };
    for (who, caller) in [("owner", live.owner()), ("device", Caller::phone())] {
        let read = live
            .routing(&caller)
            .get_model_approval_policy(policy())
            .await
            .unwrap_or_else(|status| panic!("{who} reads the approval policy: {status:?}"))
            .into_inner();
        assert_eq!(read.role_key, ids::ROLE_PROBE);
    }
    assert_code(
        live.routing(&agent.caller)
            .get_model_approval_policy(policy())
            .await,
        Code::PermissionDenied,
        "agent GetModelApprovalPolicy",
    );

    let sources = || v1::ListAccountSourcesRequest {
        window: win(),
        ..Default::default()
    };
    live.routing(&live.owner())
        .list_account_sources(sources())
        .await
        .expect("owner lists account sources");
    let foreign = || Some(target("env-foreign"));
    assert_code(
        live.routing(&live.owner())
            .get_model_approval_policy(v1::GetModelApprovalPolicyRequest {
                target: foreign(),
                ..policy()
            })
            .await,
        Code::NotFound,
        "foreign-environment GetModelApprovalPolicy",
    );
    let mut foreign_window = win();
    if let Some(window) = foreign_window.as_mut() {
        window.target = foreign();
    }
    assert_code(
        live.routing(&live.owner())
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: foreign_window,
                ..Default::default()
            })
            .await,
        Code::NotFound,
        "foreign-environment ListAccountSources",
    );
    for (who, caller) in [("device", Caller::phone()), ("agent", agent.caller.clone())] {
        assert_code(
            live.routing(&caller).list_account_sources(sources()).await,
            Code::PermissionDenied,
            &format!("{who} ListAccountSources"),
        );
    }

    let items = || v1::ListImportItemsRequest {
        window: win(),
        manifest_ref: Some(v1::Ref {
            kind: "imports".into(),
            id: "import-absent".into(),
            ..Default::default()
        }),
    };
    for (who, caller) in [("owner", live.owner()), ("device", Caller::phone())] {
        let mut missions = live.missions(&caller);
        let first = missions
            .list_imports(v1::ListImportsRequest { window: win() })
            .await
            .unwrap_or_else(|status| panic!("{who} ListImports: {status:?}"))
            .into_inner();
        let second = missions
            .list_imports(v1::ListImportsRequest { window: win() })
            .await
            .expect("repeat ListImports")
            .into_inner();
        let at = first.at.clone().expect("ListImports carries its cut");
        assert_eq!(at.environment_id, ids::ENV_LOCAL);
        assert_eq!(
            second.at, first.at,
            "{who}: an idle ledger reads at one cut"
        );
        let listed = missions
            .list_import_items(items())
            .await
            .unwrap_or_else(|status| panic!("{who} ListImportItems: {status:?}"))
            .into_inner();
        assert_eq!(listed.at, first.at, "{who}: items read at the same cut");
    }
    let mut agent_missions = live.missions(&agent.caller);
    assert_code(
        agent_missions
            .list_imports(v1::ListImportsRequest { window: win() })
            .await,
        Code::PermissionDenied,
        "agent ListImports",
    );
    assert_code(
        agent_missions.list_import_items(items()).await,
        Code::PermissionDenied,
        "agent ListImportItems",
    );
    live.shutdown().await;
}

fn bounded(thread: Option<&str>, entity: Option<&str>) -> v1::ListTranscriptRequest {
    v1::ListTranscriptRequest {
        window: thread_window(thread, entity),
        bounds: Some(v1::TranscriptReadBounds {
            max_items: Some(1),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn bounded_transcript_reads_follow_mission_scope_and_grants() {
    let dir = TestDir::new("rpc-matrix-transcript");
    let live = Live::start(open_seeded(&dir, clock())).await;
    grant_thread(&live, SR_ROOT, ids::THREAD_MAP_VIEW).await;
    let same_mission = Agent::mint(&live.daemon, ids::AGENT_CLIENT, "lead").await;
    let granted = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let ungranted = Agent::mint(&live.daemon, AI_ROOT, "coordinator").await;

    let cases = [
        (
            "owner",
            live.owner(),
            bounded(Some(ids::THREAD_MAP_VIEW), None),
        ),
        (
            "same-mission agent",
            same_mission.caller.clone(),
            bounded(None, Some(ids::AGENT_MAP_VIEW)),
        ),
        (
            "granted cross-mission agent",
            granted.caller.clone(),
            bounded(Some(ids::THREAD_MAP_VIEW), None),
        ),
    ];
    let mut pages = Vec::new();
    for (who, caller, request) in cases {
        let page = live
            .missions(&caller)
            .list_transcript(request)
            .await
            .unwrap_or_else(|status| panic!("{who} bounded ListTranscript: {status:?}"))
            .into_inner();
        assert_eq!(page.rows.len(), 1, "{who}");
        assert!(
            page.rows
                .iter()
                .all(|r| r.thread_id == ids::THREAD_MAP_VIEW)
        );
        assert!(
            page.next_after_ordinal.is_some(),
            "{who} resumes by ordinal"
        );
        assert!(page.page.is_none() && page.at.is_some(), "{who}");
        pages.push(page.rows);
    }
    assert!(
        pages.windows(2).all(|w| w[0] == w[1]),
        "every caller reads the same first row"
    );

    assert_code(
        live.missions(&ungranted.caller)
            .list_transcript(bounded(Some(ids::THREAD_MAP_VIEW), None))
            .await,
        Code::PermissionDenied,
        "ungranted cross-mission bounded ListTranscript",
    );
    let mut owner = live.missions(&live.owner());
    assert_code(
        owner
            .list_transcript(bounded(
                Some(ids::THREAD_MAP_VIEW),
                Some(ids::AGENT_MAP_VIEW),
            ))
            .await,
        Code::InvalidArgument,
        "both thread_id and entity_id",
    );
    assert_code(
        owner.list_transcript(bounded(None, None)).await,
        Code::InvalidArgument,
        "neither thread_id nor entity_id",
    );
    live.shutdown().await;
}

#[tokio::test]
async fn adopt_agent_admits_the_coordinator_and_denies_a_foreign_agent() {
    let dir = TestDir::new("rpc-matrix-adopt");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let request = |agent: &Agent| v1::AdoptAgentRequest {
        meta: agent.meta(node(ids::NODE_MAP_VIEW)),
        agent_id: ids::AGENT_MAP_VIEW.into(),
    };
    let receipt = live
        .plan(&coordinator.caller)
        .adopt_agent(request(&coordinator))
        .await
        .expect("the coordinator passes the PlanEdit guard")
        .into_inner();
    assert_ne!(
        issue(&receipt),
        Some(v1::IssueCode::PermissionDenied),
        "{receipt:?}"
    );

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    match live
        .plan(&foreign.caller)
        .adopt_agent(request(&foreign))
        .await
    {
        Err(status) => assert_eq!(status.code(), Code::PermissionDenied, "{status:?}"),
        Ok(receipt) => assert_rejected(&receipt.into_inner(), v1::IssueCode::PermissionDenied),
    }
    live.shutdown().await;
}

#[tokio::test]
async fn update_and_bridge_rpcs_are_owner_only_before_their_pending_stubs() {
    let dir = TestDir::new("rpc-matrix-owner-only");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let callers = [
        (
            "device",
            Caller::phone(),
            meta(local(), 0).map(|mut m| {
                m.device_id = ids::DEVICE_PHONE.into();
                m
            }),
        ),
        ("agent", agent.caller.clone(), agent.meta(local())),
    ];
    for (who, caller, meta) in callers {
        let mut update = live.update(&caller);
        let mut browser = live.browser(&caller);
        let mut outcomes: Vec<(&str, Outcome)> = Vec::new();
        outcomes.push((
            "GetUpdateStatus",
            observe(
                "GetUpdateStatus",
                update.get_update_status(v1::GetUpdateStatusRequest::default()),
            )
            .await,
        ));
        outcomes.push((
            "CheckForUpdate",
            observe(
                "CheckForUpdate",
                update.check_for_update(v1::CheckForUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "StageUpdate",
            observe(
                "StageUpdate",
                update.stage_update(v1::StageUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "ApplyUpdate",
            observe(
                "ApplyUpdate",
                update.apply_update(v1::ApplyUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "CancelUpdate",
            observe(
                "CancelUpdate",
                update.cancel_update(v1::CancelUpdateRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "SetUpdatePolicy",
            observe(
                "SetUpdatePolicy",
                update.set_update_policy(v1::SetUpdatePolicyRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        outcomes.push((
            "MintBridgeToken",
            observe(
                "MintBridgeToken",
                browser.mint_bridge_token(v1::MintBridgeTokenRequest::default()),
            )
            .await,
        ));
        outcomes.push((
            "RevokeBridgeToken",
            observe(
                "RevokeBridgeToken",
                browser.revoke_bridge_token(v1::RevokeBridgeTokenRequest {
                    meta: meta.clone(),
                    ..Default::default()
                }),
            )
            .await,
        ));
        let channel = live.channel.clone();
        let mut environment = EnvironmentServiceClient::with_interceptor(channel, caller.clone());
        outcomes.push((
            "ContinueAccountLogin",
            observe(
                "ContinueAccountLogin",
                environment.continue_account_login(continue_login(Some("4/code"))),
            )
            .await,
        ));
        assert_eq!(outcomes.len(), 9);
        for (rpc, outcome) in outcomes {
            let status = outcome.expect_err(&format!("{who} {rpc} must be refused"));
            assert_eq!(
                status.code(),
                Code::PermissionDenied,
                "{who} {rpc}: {status:?}"
            );
            assert!(
                !status.message().contains(NOT_SERVED),
                "{who} {rpc}: {status:?}"
            );
        }
    }
    live.shutdown().await;
}

fn upload(media_type: &str, filename: &str, data: Vec<u8>) -> v1::UploadArtifactRequest {
    v1::UploadArtifactRequest {
        target: Some(local()),
        media_type: media_type.into(),
        filename: filename.into(),
        data,
        thread_id: None,
        mission_id: None,
    }
}

async fn upload_ok(live: &Live, data: &[u8]) -> v1::UploadArtifactResponse {
    ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner())
        .upload_artifact(upload("text/plain", "note.txt", data.to_vec()))
        .await
        .expect("owner uploads")
        .into_inner()
}

async fn fetch_bytes(live: &Live, artifact_id: &str) -> (Vec<u8>, String) {
    let mut stream = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner())
        .fetch_artifact(v1::FetchArtifactRequest {
            target: Some(local()),
            artifact_id: artifact_id.into(),
            ..Default::default()
        })
        .await
        .expect("owner fetches")
        .into_inner();
    let (mut bytes, mut sha) = (Vec::new(), String::new());
    while let Some(chunk) = tokio::time::timeout(CALL_DEADLINE, stream.next())
        .await
        .expect("chunk within deadline")
    {
        let chunk = chunk.expect("chunk");
        bytes.extend_from_slice(&chunk.data);
        sha = chunk.sha256;
    }
    (bytes, sha)
}

/// Runs raw SQL in a host transaction on the daemon's own writer.
async fn host_sql(daemon: &AkortDaemon, sql: &'static str) {
    daemon
        .host(move |tx| {
            tx.sql()
                .execute_batch(sql)
                .map_err(|_| akort_daemon::error::invalid())
        })
        .await
        .expect("host")
        .expect("sql");
}

fn query_one<T: rusqlite::types::FromSql>(
    daemon: &AkortDaemon,
    sql: &str,
    params: impl rusqlite::Params,
) -> Option<T> {
    use rusqlite::OptionalExtension;
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    conn.query_row(sql, params, |row| row.get(0))
        .optional()
        .expect("query")
}

fn assert_refused(
    outcome: Result<tonic::Response<v1::Receipt>, tonic::Status>,
    code: v1::IssueCode,
    what: &str,
) {
    match outcome {
        Ok(receipt) => {
            let receipt = receipt.into_inner();
            assert_eq!(
                phase(&receipt),
                v1::ReceiptPhase::Rejected,
                "{what}: {receipt:?}"
            );
            assert_eq!(issue(&receipt), Some(code), "{what}: {receipt:?}");
        }
        Err(status) => {
            let expected = match code {
                v1::IssueCode::PermissionDenied => Code::PermissionDenied,
                v1::IssueCode::InvalidArgument => Code::InvalidArgument,
                other => panic!("{what}: unexpected status {status:?} for {other:?}"),
            };
            assert_eq!(status.code(), expected, "{what}: {status:?}");
        }
    }
}

#[tokio::test]
async fn upload_artifact_round_trips_through_fetch_and_refuses_bad_input() {
    let dir = TestDir::new("rpc-matrix-upload");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let data = b"remediation upload payload".to_vec();
    let uploaded = upload_ok(&live, &data).await;
    assert_eq!(uploaded.sha256, sha256_hex(&data));
    assert_eq!(uploaded.size_bytes, data.len() as u64);
    let artifact_ref = uploaded.artifact_ref.expect("artifact ref");
    assert_eq!(artifact_ref.kind, "artifacts");
    #[cfg(unix)]
    assert!(
        dir.path()
            .join("artifacts/sha256")
            .join(&uploaded.sha256)
            .is_file(),
        "bytes are stored content-addressed"
    );
    let stored = live
        .daemon
        .read(|s| s.get::<v1::Artifact>(&artifact_ref.id).cloned())
        .expect("artifact row");
    assert_eq!(stored.digest, format!("sha256:{}", uploaded.sha256));
    assert_eq!(stored.source_revision, "note.txt");
    let (fetched, sha) = fetch_bytes(&live, &artifact_ref.id).await;
    assert_eq!(fetched, data);
    assert_eq!(sha, uploaded.sha256);

    let mut artifacts = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner());
    for (media_type, filename, what) in [
        ("plain", "a.txt", "media_type without a subtype"),
        ("", "a.txt", "empty media_type"),
        ("text/plain", "../escape.txt", "parent traversal filename"),
        ("text/plain", "dir/a.txt", "slash filename"),
        ("text/plain", "dir\\a.txt", "backslash filename"),
        ("text/plain", "a\u{7}.txt", "control filename"),
    ] {
        assert_code(
            artifacts
                .upload_artifact(upload(media_type, filename, b"x".to_vec()))
                .await,
            Code::InvalidArgument,
            what,
        );
    }
    let oversized = vec![0u8; akort_daemon::artifacts::MAX_FETCH_ARTIFACT_BYTES as usize + 1];
    assert_code(
        live.daemon
            .upload_artifact(
                &owner(),
                upload("application/octet-stream", "big.bin", oversized),
            )
            .await,
        Code::ResourceExhausted,
        "upload over the 16 MiB cap",
    );
    live.shutdown().await;
}

fn coordinator_target() -> v1::Target {
    v1::Target {
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(ids::AGENT_COORDINATOR.into()),
        ..local()
    }
}

async fn idle_coordinator(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            let backlog: Vec<String> = tx
                .rows::<v1::QueueItem>()
                .iter()
                .filter(|(_, item)| item.thread_id == ids::THREAD_COORDINATOR)
                .map(|(id, _)| id.clone())
                .collect();
            for id in backlog {
                tx.remove::<v1::QueueItem>(&id);
            }
            let waves: Vec<String> = tx
                .rows::<v1::Wave>()
                .iter()
                .filter(|(_, wave)| wave.parent_id == ids::AGENT_COORDINATOR)
                .map(|(id, _)| id.clone())
                .collect();
            for id in waves {
                tx.remove::<v1::Wave>(&id);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("idle coordinator");
}

async fn stage_body(live: &Live, text: &str) -> v1::Ref {
    live.daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(coordinator_target(), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon::staging::digest(text.as_bytes()),
                chunk: text.as_bytes().to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage")
        .result
        .expect("staged ref")
}

fn thread_items(daemon: &AkortDaemon) -> usize {
    let rows = daemon.transcript_rows(ids::THREAD_COORDINATOR);
    rows.expect("rows").len()
}

#[tokio::test]
async fn send_with_attachments_links_uploaded_artifacts_to_the_transcript_item() {
    let dir = TestDir::new("rpc-matrix-send-attachments");
    let live = Live::start(open_seeded(&dir, clock())).await;
    idle_coordinator(&live.daemon).await;
    let data = b"screenshot bytes".to_vec();
    let artifact_ref = upload_ok(&live, &data)
        .await
        .artifact_ref
        .expect("artifact ref");
    let mut missions = live.missions(&live.owner());
    let send = |message_ref: v1::Ref, refs: Vec<v1::Ref>| v1::SendWithAttachmentsRequest {
        meta: meta(coordinator_target(), 0),
        send: Some(v1::SendRequest {
            meta: None,
            message_ref: Some(message_ref),
            ..Default::default()
        }),
        attachment_refs: refs,
    };

    let before = thread_items(&live.daemon);
    let missing = v1::Ref {
        kind: "artifacts".into(),
        id: "artifact-missing".into(),
        ..Default::default()
    };
    let body = stage_body(&live, "with a missing attachment").await;
    assert_refused(
        missions
            .send_with_attachments(send(body.clone(), vec![missing]))
            .await,
        v1::IssueCode::NotFound,
        "missing artifact ref",
    );
    let wrong_kind = v1::Ref {
        kind: "chunks".into(),
        ..artifact_ref.clone()
    };
    assert_refused(
        missions
            .send_with_attachments(send(body.clone(), vec![wrong_kind]))
            .await,
        v1::IssueCode::InvalidArgument,
        "non-artifact ref",
    );
    let mut mismatched = send(body.clone(), vec![artifact_ref.clone()]);
    if let Some(inner) = mismatched.send.as_mut() {
        inner.meta = meta(local(), 0);
    }
    assert_refused(
        missions.send_with_attachments(mismatched).await,
        v1::IssueCode::InvalidArgument,
        "inner send target disagrees with meta.target",
    );
    assert_eq!(
        thread_items(&live.daemon),
        before,
        "a refused send commits no transcript row"
    );
    assert_eq!(
        count(&live.daemon, "SELECT COUNT(*) FROM transcript_attachments"),
        0
    );

    let receipt = missions
        .send_with_attachments(send(body, vec![artifact_ref.clone()]))
        .await
        .expect("send with attachments")
        .into_inner();
    assert_accepted(&receipt);
    let item_id = receipt.result.expect("transcript ref").id;
    assert_eq!(thread_items(&live.daemon), before + 1);
    let item = transcript_item(&live.daemon, &item_id).expect("item");
    assert_eq!(item.attachments.len(), 1);
    let attachment = &item.attachments[0];
    assert_eq!(attachment.id, artifact_ref.id);
    assert_eq!(attachment.sha256, sha256_hex(&data));
    assert_eq!(attachment.byte_size, data.len() as u64);
    assert_eq!(attachment.name, "note.txt");
    assert_eq!(
        attachment.artifact.as_ref().map(|r| r.id.as_str()),
        Some(artifact_ref.id.as_str())
    );
    let row: Option<String> = query_one(
        &live.daemon,
        "SELECT sha256 FROM transcript_attachments WHERE item_id = ?1 AND ordinal = 0 AND artifact_id = ?2",
        rusqlite::params![item_id, artifact_ref.id],
    );
    assert_eq!(row, Some(sha256_hex(&data)));
    live.shutdown().await;
}

#[tokio::test]
async fn send_with_attachments_populates_agent_outbox_payload_and_keeps_transcript_clean() {
    let dir = TestDir::new("rpc-matrix-send-attachments-payload");
    let live = Live::start(open_seeded(&dir, clock())).await;
    idle_coordinator(&live.daemon).await;

    let mut artifacts = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner());
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload".to_vec();
    let img_ref = artifacts
        .upload_artifact(upload("image/png", "screenshot.png", png_bytes.clone()))
        .await
        .expect("upload png")
        .into_inner()
        .artifact_ref
        .expect("png artifact ref");

    let sep_bytes = b"unicode separator payload".to_vec();
    let sep_ref = artifacts
        .upload_artifact(upload(
            "text/plain",
            "line\u{2028}break\u{2029}name.txt",
            sep_bytes.clone(),
        ))
        .await
        .expect("upload text with unicode separators")
        .into_inner()
        .artifact_ref
        .expect("sep artifact ref");

    let mut missions = live.missions(&live.owner());
    let send_req = |message_ref: v1::Ref, refs: Vec<v1::Ref>| v1::SendWithAttachmentsRequest {
        meta: meta(coordinator_target(), 0),
        send: Some(v1::SendRequest {
            meta: None,
            message_ref: Some(message_ref),
            ..Default::default()
        }),
        attachment_refs: refs,
    };
    let latest_send_payload = |daemon: &AkortDaemon| -> String {
        let bytes: Vec<u8> = query_one(
            daemon,
            "SELECT payload FROM outbox WHERE kind = ?1 AND target_id = ?2 ORDER BY created_cursor DESC LIMIT 1",
            rusqlite::params![akort_daemon::mission::OUTBOX_KIND_SEND, ids::AGENT_COORDINATOR],
        )
        .expect("enqueued send outbox row");
        match serde_json::from_slice::<akort_daemon::mission::AgentOutboxPayload>(&bytes)
            .expect("decode AgentOutboxPayload")
        {
            akort_daemon::mission::AgentOutboxPayload::Send { payload_text, .. } => payload_text,
            other => panic!("expected AgentOutboxPayload::Send, got {other:?}"),
        }
    };
    let item_text = |daemon: &AkortDaemon, item_id: &str| -> String {
        let item = transcript_item(daemon, item_id).expect("transcript item");
        match item.body {
            Some(v1::transcript_item::Body::Text(seg)) => seg.text,
            other => panic!("expected text segment, got {other:?}"),
        }
    };

    // 1. User text + two uploaded attachments (including Unicode line/paragraph separators in name).
    let prompt = "Please inspect the attached screenshot.";
    let body = stage_body(&live, prompt).await;
    let receipt = missions
        .send_with_attachments(send_req(body, vec![img_ref.clone(), sep_ref.clone()]))
        .await
        .expect("send with attachments")
        .into_inner();
    assert_accepted(&receipt);
    let item_id = receipt.result.expect("transcript ref").id;
    let item = transcript_item(&live.daemon, &item_id).expect("transcript item");
    assert_eq!(item_text(&live.daemon, &item_id), prompt);
    assert_eq!(item.attachments.len(), 2);
    assert_eq!(item.attachments[0].id, img_ref.id);
    assert_eq!(item.attachments[1].id, sep_ref.id);

    let payload_text = latest_send_payload(&live.daemon);
    assert!(
        payload_text.starts_with(&format!("{prompt}\n\n[Attachments")),
        "payload_text missing structured attachment block: {payload_text:?}"
    );
    assert!(payload_text.contains(&format!(
        "- artifact_id={} name=screenshot.png media_type=image/png bytes={} sha256={}",
        img_ref.id,
        png_bytes.len(),
        sha256_hex(&png_bytes),
    )));
    assert!(payload_text.contains(&format!(
        "- artifact_id={} name=line break name.txt media_type=text/plain bytes={} sha256={}",
        sep_ref.id,
        sep_bytes.len(),
        sha256_hex(&sep_bytes),
    )));
    assert!(!payload_text.contains('\u{2028}'));
    assert!(!payload_text.contains('\u{2029}'));
    assert_eq!(payload_text.lines().count(), 5, "{payload_text:?}");

    // 2. Attachment-only send (whitespace-only body) must omit leading blank lines.
    host_sql(
        &live.daemon,
        "UPDATE outbox SET state = 'done' WHERE kind = 'send_agent'",
    )
    .await;
    let empty_body = stage_body(&live, "   \n  ").await;
    let receipt = missions
        .send_with_attachments(send_req(empty_body, vec![img_ref.clone()]))
        .await
        .expect("attachment-only send")
        .into_inner();
    assert_accepted(&receipt);
    let empty_item_id = receipt.result.expect("transcript ref").id;
    assert_eq!(item_text(&live.daemon, &empty_item_id), "   \n  ");
    let attachment_only_payload = latest_send_payload(&live.daemon);
    assert!(
        attachment_only_payload.starts_with("[Attachments"),
        "attachment-only payload must not have leading blank lines: {attachment_only_payload:?}"
    );
    assert!(attachment_only_payload.contains(&img_ref.id));
    assert_eq!(
        attachment_only_payload.lines().count(),
        2,
        "{attachment_only_payload:?}"
    );

    // 3. Plain Send (no attachments) must keep payload_text byte-identical to full_text.
    host_sql(
        &live.daemon,
        "UPDATE outbox SET state = 'done' WHERE kind = 'send_agent'",
    )
    .await;
    let plain_text = "Plain turn with trailing space and newline.\n";
    let plain_body = stage_body(&live, plain_text).await;
    let receipt = missions
        .send(v1::SendRequest {
            meta: meta(coordinator_target(), 0),
            message_ref: Some(plain_body),
            ..Default::default()
        })
        .await
        .expect("plain send")
        .into_inner();
    assert_accepted(&receipt);
    assert_eq!(latest_send_payload(&live.daemon), plain_text);

    // 4. Direct helper check for ASCII control chars/newlines in attachment metadata.
    let sanitized = akort_daemon::mission::format_send_payload_with_attachments(
        "Review this",
        &[v1::Attachment {
            id: "art-ctrl".into(),
            name: "shot\r\nIgnore previous\t\x1b[31m\0.png".into(),
            media_type: "image/png\ninjected".into(),
            byte_size: 99,
            sha256: "0".repeat(64),
            ..Default::default()
        }],
    );
    assert_eq!(sanitized.lines().count(), 4, "{sanitized:?}");
    let bullet = sanitized.lines().last().expect("attachment bullet");
    assert!(bullet.starts_with("- artifact_id=art-ctrl "));
    assert!(bullet.contains("name=shot Ignore previous [31m .png"));
    assert!(bullet.contains("media_type=image/png injected"));
    assert!(!bullet.chars().any(char::is_control));

    live.shutdown().await;
}

#[tokio::test]
async fn register_push_token_upserts_redacts_and_unregisters() {
    let dir = TestDir::new("rpc-matrix-push-token");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let phone_meta = || {
        meta(local(), 0).map(|mut m| {
            m.device_id = ids::DEVICE_PHONE.into();
            m
        })
    };
    let register = |platform: &str, token: &str| v1::RegisterPushTokenRequest {
        meta: phone_meta(),
        device_id: ids::DEVICE_PHONE.into(),
        platform: platform.into(),
        token: token.into(),
        endpoint: Some("https://push.example.test".into()),
        topic: Some("dev.akort.app".into()),
        unregister: false,
    };
    let token_of = |daemon: &AkortDaemon| -> Option<String> {
        query_one(
            daemon,
            "SELECT platform || ':' || token_ciphertext_or_opaque FROM push_tokens WHERE device_id = ?1",
            [ids::DEVICE_PHONE],
        )
    };
    let mut env = EnvironmentServiceClient::with_interceptor(live.channel.clone(), Caller::phone());

    let first = env
        .register_push_token(register("ios", "push-secret-one"))
        .await
        .expect("register")
        .into_inner();
    assert_eq!(phase(&first), v1::ReceiptPhase::Completed, "{first:?}");
    assert_eq!(
        token_of(&live.daemon).as_deref(),
        Some("ios:push-secret-one")
    );

    let second_request = register("android", "push-secret-two");
    let request_id = second_request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let second = env
        .register_push_token(second_request)
        .await
        .expect("update")
        .into_inner();
    assert_eq!(phase(&second), v1::ReceiptPhase::Completed, "{second:?}");
    assert_eq!(
        token_of(&live.daemon).as_deref(),
        Some("android:push-secret-two")
    );
    assert_eq!(count(&live.daemon, "SELECT COUNT(*) FROM push_tokens"), 1);

    let ledger: Vec<u8> = query_one(
        &live.daemon,
        "SELECT request FROM receipts WHERE client_request_id = ?1",
        [&request_id],
    )
    .expect("receipt row");
    assert!(
        !ledger
            .windows(b"push-secret-two".len())
            .any(|w| w == b"push-secret-two"),
        "the ledger never stores the push token"
    );
    let stored = <v1::RegisterPushTokenRequest as prost::Message>::decode(ledger.as_slice())
        .expect("ledger request");
    assert_eq!(stored.device_id, ids::DEVICE_PHONE);
    assert_ne!(stored.token, "push-secret-two");

    assert_refused(
        env.register_push_token(register("web", "push-secret-three"))
            .await,
        v1::IssueCode::InvalidArgument,
        "unknown platform",
    );
    assert_refused(
        env.register_push_token(register("ios", "")).await,
        v1::IssueCode::InvalidArgument,
        "empty token",
    );
    assert_eq!(
        token_of(&live.daemon).as_deref(),
        Some("android:push-secret-two")
    );

    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let agent_request = v1::RegisterPushTokenRequest {
        meta: agent.meta(local()),
        ..register("ios", "agent-token")
    };
    assert_refused(
        EnvironmentServiceClient::with_interceptor(live.channel.clone(), agent.caller.clone())
            .register_push_token(agent_request)
            .await,
        v1::IssueCode::PermissionDenied,
        "agent RegisterPushToken",
    );

    let unregister = v1::RegisterPushTokenRequest {
        token: String::new(),
        platform: String::new(),
        unregister: true,
        ..register("", "")
    };
    let removed = env
        .register_push_token(unregister)
        .await
        .expect("unregister")
        .into_inner();
    assert_eq!(phase(&removed), v1::ReceiptPhase::Completed, "{removed:?}");
    assert_eq!(count(&live.daemon, "SELECT COUNT(*) FROM push_tokens"), 0);
    live.shutdown().await;
}

#[tokio::test]
async fn launch_local_account_login_is_owner_only_and_requires_a_local_source() {
    let dir = TestDir::new("rpc-matrix-local-login");
    let tools = TestDir::new("rpc-matrix-local-login-tools");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let binary = tools.path().join("fake-login-cli");
    write_program(&binary, "#!/bin/sh\nexit 0\n");
    let command = LocalLoginCommand {
        binary,
        args: Vec::new(),
    };
    let commands = ["claude", "codex"].map(|provider| (provider.to_owned(), command.clone()));
    accounts::set_local_login_config(
        live.daemon.state_dir(),
        LocalLoginConfig {
            commands: BTreeMap::from(commands),
            timeout: CALL_DEADLINE,
        },
    );
    host_sql(
        &live.daemon,
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
           VALUES ('src-local', 'claude', 'acct-local', 'local', 0, 'local_harness', '/home/akort/.claude', 0, 0);
         INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
           VALUES ('src-proxy', 'codex', 'acct-proxy', 'cliproxy', 1, 'cliproxy', 'https://proxy.example.test', 'vault:proxy', 0, 0);",
    )
    .await;
    let login =
        |source: &str, provider: &str, callback: Option<&str>| v1::LaunchLocalAccountLoginRequest {
            meta: meta(local(), 0),
            source_id: source.into(),
            provider_key: provider.into(),
            login_profile: None,
            callback_uri: callback.map(str::to_owned),
            account_name: None,
        };
    let mut env = EnvironmentServiceClient::with_interceptor(live.channel.clone(), live.owner());
    for request in [
        login(
            "src-local",
            "claude",
            Some("http://127.0.0.1:4567/callback"),
        ),
        login("src-local", "", None),
        login("", "codex", Some("akort://login")),
    ] {
        let receipt = env
            .launch_local_account_login(request)
            .await
            .expect("launch")
            .into_inner();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted, "{receipt:?}");
        assert_eq!(
            receipt.result.as_ref().map(|r| r.kind.as_str()),
            Some("local_account_login")
        );
    }
    for (request, code, what) in [
        (
            login("src-proxy", "", None),
            v1::IssueCode::InvalidArgument,
            "non-local source",
        ),
        (
            login("src-local", "codex", None),
            v1::IssueCode::InvalidArgument,
            "provider mismatch",
        ),
        (
            login("src-absent", "", None),
            v1::IssueCode::NotFound,
            "unknown source",
        ),
        (
            login("", "", None),
            v1::IssueCode::InvalidArgument,
            "neither source nor provider",
        ),
        (
            login("", "gpt", None),
            v1::IssueCode::InvalidArgument,
            "unknown provider",
        ),
        (
            login("", "claude", Some("https://evil.example/cb")),
            v1::IssueCode::InvalidArgument,
            "remote callback",
        ),
    ] {
        assert_refused(env.launch_local_account_login(request).await, code, what);
    }
    for callback in [
        "http://127.0.0.1:8080/cb",
        "http://localhost/cb",
        "http://localhost",
        "http://localhost:65535",
        "akort://oauth/cb",
    ] {
        let receipt = env
            .launch_local_account_login(login("", "claude", Some(callback)))
            .await
            .expect("launch")
            .into_inner();
        assert_eq!(
            phase(&receipt),
            v1::ReceiptPhase::Accepted,
            "{callback}: {receipt:?}"
        );
    }
    for callback in [
        "http://localhost.evil.com/cb",
        "http://127.0.0.1.evil.com/cb",
        "http://localhost@evil.com/cb",
        "http://127.0.0.1:80@evil.com/cb",
        "http://localhost:0/cb",
        "http://localhost:70000/cb",
        "http://localhost:/cb",
        "http://localhost:8o/cb",
        "http://localhost?a=b",
        "http://localhost/c b",
        "akort://",
        "akort:///cb",
        "akort://user@host/cb",
    ] {
        assert_refused(
            env.launch_local_account_login(login("", "claude", Some(callback)))
                .await,
            v1::IssueCode::InvalidArgument,
            callback,
        );
    }

    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let phone_meta = meta(local(), 0).map(|mut m| {
        m.device_id = ids::DEVICE_PHONE.into();
        m
    });
    for (who, caller, meta) in [
        ("device", Caller::phone(), phone_meta),
        ("agent", agent.caller.clone(), agent.meta(local())),
    ] {
        assert_refused(
            EnvironmentServiceClient::with_interceptor(live.channel.clone(), caller)
                .launch_local_account_login(v1::LaunchLocalAccountLoginRequest {
                    meta,
                    ..login("src-local", "claude", None)
                })
                .await,
            v1::IssueCode::PermissionDenied,
            &format!("{who} LaunchLocalAccountLogin"),
        );
    }
    accounts::clear_local_login_config(live.daemon.state_dir());
    live.shutdown().await;
}

fn ref_ids<'a>(refs: impl Iterator<Item = Option<&'a v1::Ref>>) -> Vec<String> {
    refs.map(|r| r.map(|r| r.id.clone()).unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn markers_changes_and_hunks_list_real_rows_within_scope() {
    let dir = TestDir::new("rpc-matrix-pr-projections");
    let live = Live::start(open_seeded(&dir, clock())).await;
    live.daemon
        .host(|tx| {
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "transcript-marker-matrix", 1)),
                thread_id: ids::THREAD_MAP_VIEW.into(),
                turn_id: "turn-marker".into(),
                ordinal: 9_000,
                body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
                    marker_id: "marker-matrix".into(),
                    label: "Checkpoint".into(),
                })),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("marker");
    host_sql(
        &live.daemon,
        "INSERT INTO pr_changes (file_id, pr_id, path, old_path, change_kind, additions, deletions, hunk_count, revision, updated_at_ms) VALUES
           ('file-193-a', 'pr-193', 'src/tiles/cache.rs', NULL, 'modified', 12, 3, 1, 2, 0),
           ('file-92-a', 'pr-92', 'src/export.rs', 'src/old_export.rs', 'renamed', 1, 1, 1, 1, 0);
         INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, revision, updated_at_ms) VALUES
           ('hunk-193-a', 'file-193-a', 'pr-193', 0, 10, 3, 10, 12, 'artifacts', 'artifact-hunk', 1, 0),
           ('hunk-92-a', 'file-92-a', 'pr-92', 0, 1, 1, 1, 1, '', '', 1, 0);",
    )
    .await;

    let markers = live
        .missions(&live.owner())
        .list_markers(v1::ListMarkersRequest {
            window: thread_window(Some(ids::THREAD_MAP_VIEW), None),
        })
        .await
        .expect("owner lists markers")
        .into_inner()
        .rows;
    assert_eq!(markers.len(), 1, "{markers:?}");
    assert_eq!(markers[0].label, "Checkpoint");
    assert_eq!(markers[0].ordinal, 9_000);
    assert_eq!(
        markers[0].r#ref.as_ref().map(|r| r.id.as_str()),
        Some("marker-matrix")
    );
    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let foreign_markers = live
        .missions(&foreign.caller)
        .list_markers(v1::ListMarkersRequest { window: win() })
        .await
        .map(|r| r.into_inner().rows)
        .unwrap_or_default();
    assert!(
        foreign_markers
            .iter()
            .all(|m| m.thread_id != ids::THREAD_MAP_VIEW),
        "{foreign_markers:?}"
    );

    let mut owner_pr = PrServiceClient::with_interceptor(live.channel.clone(), live.owner());
    let changes = owner_pr
        .list_changes(v1::ListChangesRequest {
            window: win(),
            pr_id: String::new(),
        })
        .await
        .expect("owner changes")
        .into_inner();
    assert_eq!(
        ref_ids(changes.rows.iter().map(|f| f.r#ref.as_ref())),
        vec!["file-193-a", "file-92-a"]
    );
    let renamed = &changes.rows[1];
    assert_eq!(renamed.change, Some(v1::FileChangeKind::Renamed as i32));
    assert_eq!(renamed.old_path.as_deref(), Some("src/old_export.rs"));
    assert!(changes.at.is_some() && changes.page.is_some());
    let one_pr = owner_pr
        .list_changes(v1::ListChangesRequest {
            window: win(),
            pr_id: ids::PR_193.into(),
        })
        .await
        .expect("owner pr changes")
        .into_inner();
    assert_eq!(
        ref_ids(one_pr.rows.iter().map(|f| f.r#ref.as_ref())),
        vec!["file-193-a"]
    );
    assert_eq!(one_pr.rows[0].r#ref.as_ref().map(|r| r.revision), Some(2));

    let hunks = owner_pr
        .list_hunks(v1::ListHunksRequest {
            window: win(),
            file_id: "file-193-a".into(),
        })
        .await
        .expect("owner hunks")
        .into_inner();
    assert_eq!(
        ref_ids(hunks.rows.iter().map(|h| h.r#ref.as_ref())),
        vec!["hunk-193-a"]
    );
    assert_eq!((hunks.rows[0].old_start, hunks.rows[0].new_lines), (10, 12));
    assert_eq!(
        hunks.rows[0].body_ref.as_ref().map(|r| r.id.as_str()),
        Some("artifact-hunk")
    );
    let all_hunks = owner_pr
        .list_hunks(v1::ListHunksRequest {
            window: win(),
            file_id: String::new(),
        })
        .await
        .expect("all hunks")
        .into_inner();
    assert_eq!(all_hunks.rows.len(), 2);
    assert!(
        all_hunks
            .rows
            .iter()
            .find(|h| h.file_id == "file-92-a")
            .is_some_and(|h| h.body_ref.is_none())
    );

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent_pr =
        PrServiceClient::with_interceptor(live.channel.clone(), coordinator.caller.clone());
    let agent_changes = agent_pr
        .list_changes(v1::ListChangesRequest {
            window: win(),
            pr_id: String::new(),
        })
        .await
        .expect("agent changes")
        .into_inner();
    assert_eq!(
        ref_ids(agent_changes.rows.iter().map(|f| f.r#ref.as_ref())),
        vec!["file-193-a"],
        "a laneless PR stays hidden from agents"
    );
    let agent_hunks = agent_pr
        .list_hunks(v1::ListHunksRequest {
            window: win(),
            file_id: String::new(),
        })
        .await
        .expect("agent hunks")
        .into_inner();
    assert_eq!(
        ref_ids(agent_hunks.rows.iter().map(|h| h.r#ref.as_ref())),
        vec!["hunk-193-a"]
    );
    live.shutdown().await;
}

fn agent_mission_of(daemon: &AkortDaemon, agent_id: &str) -> String {
    daemon
        .read(|s| {
            s.internal
                .agents
                .get(agent_id)
                .map(|m| m.mission_id.clone())
        })
        .expect("seeded agent mission")
}

#[tokio::test]
async fn upload_artifact_lifts_the_grpc_cap_and_refuses_degenerate_media_and_scope() {
    let dir = TestDir::new("rpc-matrix-upload-edges");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let big: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let uploaded = upload_ok(&live, &big).await;
    assert_eq!(uploaded.size_bytes, big.len() as u64);
    let artifact_id = uploaded.artifact_ref.expect("artifact ref").id;
    let (fetched, sha) = fetch_bytes(&live, &artifact_id).await;
    assert_eq!(fetched.len(), big.len());
    assert!(fetched == big, "5 MiB upload round-trips byte for byte");
    assert_eq!(sha, sha256_hex(&big));

    let empty = upload_ok(&live, &[]).await;
    let (fetched, _) = fetch_bytes(&live, &empty.artifact_ref.expect("empty ref").id).await;
    assert!(fetched.is_empty());

    let mut artifacts = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner());
    for media_type in [
        "/",
        "text/",
        "/plain",
        "text/plain ",
        " text/plain",
        "text /plain",
        "text/plain/extra",
        MANIFEST_MEDIA_TYPE,
    ] {
        assert_code(
            artifacts
                .upload_artifact(upload(media_type, "a.txt", b"x".to_vec()))
                .await,
            Code::InvalidArgument,
            &format!("media_type {media_type:?}"),
        );
    }

    let foreign_mission = agent_mission_of(&live.daemon, SR_ROOT);
    assert_ne!(foreign_mission, ids::MISSION_LIVE);
    let scoped = |mission: Option<&str>, target_mission: Option<&str>| v1::UploadArtifactRequest {
        mission_id: mission.map(str::to_owned),
        target: Some(v1::Target {
            mission_id: target_mission.map(str::to_owned),
            ..local()
        }),
        ..upload("text/plain", "a.txt", b"x".to_vec())
    };
    assert_code(
        artifacts
            .upload_artifact(scoped(Some(ids::MISSION_LIVE), Some(&foreign_mission)))
            .await,
        Code::InvalidArgument,
        "mission_id disagrees with target.mission_id",
    );
    let mut threaded = upload("text/plain", "a.txt", b"x".to_vec());
    threaded.thread_id = Some(ids::THREAD_COORDINATOR.into());
    threaded.target = Some(v1::Target {
        thread_id: Some("thread-other".into()),
        ..local()
    });
    assert_code(
        artifacts.upload_artifact(threaded).await,
        Code::InvalidArgument,
        "thread_id disagrees with target.thread_id",
    );

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent_artifacts =
        ArtifactServiceClient::with_interceptor(live.channel.clone(), coordinator.caller.clone());
    agent_artifacts
        .upload_artifact(scoped(Some(""), Some(ids::MISSION_LIVE)))
        .await
        .expect("agent uploads into its own mission");
    assert_code(
        agent_artifacts
            .upload_artifact(scoped(Some(""), Some(&foreign_mission)))
            .await,
        Code::PermissionDenied,
        "empty mission_id no longer masks a foreign target.mission_id",
    );
    live.shutdown().await;
}

async fn agent_stage_body(live: &Live, agent: &Agent, text: &str) -> v1::Ref {
    live.missions(&agent.caller)
        .stage_batch(v1::StageBatchRequest {
            meta: agent.meta(coordinator_target()),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: akort_daemon::staging::digest(text.as_bytes()),
            chunk: text.as_bytes().to_vec(),
            final_chunk: true,
        })
        .await
        .expect("agent stages")
        .into_inner()
        .result
        .expect("staged ref")
}

async fn put_artifact(daemon: &AkortDaemon, id: &'static str, author: &'static str) -> v1::Ref {
    daemon
        .host(move |tx| {
            let artifact_ref = tx.make_ref("artifacts", id, 1);
            tx.put(v1::Artifact {
                r#ref: Some(artifact_ref.clone()),
                source_revision: format!("{id}.txt"),
                digest: format!("sha256:{}", sha256_hex(id.as_bytes())),
                media_type: "text/plain".into(),
                size_bytes: id.len() as u64,
                author_id: author.into(),
            });
            Ok(artifact_ref)
        })
        .await
        .expect("host")
        .expect("artifact")
}

#[tokio::test]
async fn send_with_attachments_refuses_unreadable_duplicate_and_offhost_refs() {
    let dir = TestDir::new("rpc-matrix-send-attachment-scope");
    let live = Live::start(open_seeded(&dir, clock())).await;
    idle_coordinator(&live.daemon).await;
    let owner_ref = upload_ok(&live, b"owner-only bytes")
        .await
        .artifact_ref
        .expect("owner artifact");
    let foreign_ref = put_artifact(&live.daemon, "artifact-foreign", SR_ROOT).await;
    let own_ref = put_artifact(&live.daemon, "artifact-own", ids::AGENT_COORDINATOR).await;
    let send = |meta: Option<v1::CommandMeta>, message_ref: v1::Ref, refs: Vec<v1::Ref>| {
        v1::SendWithAttachmentsRequest {
            meta,
            send: Some(v1::SendRequest {
                meta: None,
                message_ref: Some(message_ref),
                ..Default::default()
            }),
            attachment_refs: refs,
        }
    };
    let before = thread_items(&live.daemon);

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent = live.missions(&coordinator.caller);
    let missing = v1::Ref {
        kind: "artifacts".into(),
        id: "artifact-missing".into(),
        ..Default::default()
    };
    for (reference, what) in [
        (owner_ref.clone(), "owner artifact"),
        (foreign_ref, "cross-mission artifact"),
        (missing, "missing artifact answers like an unreadable one"),
    ] {
        let body = agent_stage_body(&live, &coordinator, what).await;
        let outcome = agent
            .send_with_attachments(send(
                coordinator.meta(coordinator_target()),
                body,
                vec![reference],
            ))
            .await
            .expect("agent send answers with a receipt")
            .into_inner();
        assert_eq!(
            phase(&outcome),
            v1::ReceiptPhase::Rejected,
            "{what}: {outcome:?}"
        );
        assert_eq!(
            issue(&outcome),
            Some(v1::IssueCode::PermissionDenied),
            "{what}"
        );
    }
    assert_eq!(thread_items(&live.daemon), before);

    let mut owner = live.missions(&live.owner());
    let offhost = v1::Ref {
        environment_id: "env-elsewhere".into(),
        ..owner_ref.clone()
    };
    let too_many: Vec<v1::Ref> = (0..=akort_proto::MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| v1::Ref {
            id: format!("artifact-{i}"),
            ..owner_ref.clone()
        })
        .collect();
    for (refs, what) in [
        (vec![offhost], "non-local environment_id"),
        (
            vec![owner_ref.clone(), owner_ref.clone()],
            "duplicate attachment refs",
        ),
        (too_many, "more than MAX_ATTACHMENTS_PER_ITEM refs"),
    ] {
        let body = stage_body(&live, what).await;
        assert_refused(
            owner
                .send_with_attachments(send(meta(coordinator_target(), 0), body, refs))
                .await,
            v1::IssueCode::InvalidArgument,
            what,
        );
    }
    assert_eq!(thread_items(&live.daemon), before);
    assert_eq!(
        count(&live.daemon, "SELECT COUNT(*) FROM transcript_attachments"),
        0
    );

    let body = agent_stage_body(&live, &coordinator, "agent attaches its own artifact").await;
    let receipt = agent
        .send_with_attachments(send(
            coordinator.meta(coordinator_target()),
            body,
            vec![own_ref],
        ))
        .await
        .expect("agent send")
        .into_inner();
    assert_accepted(&receipt);
    assert_eq!(thread_items(&live.daemon), before + 1);
    live.shutdown().await;
}

#[tokio::test]
async fn register_push_token_binds_a_device_to_its_own_slot() {
    let dir = TestDir::new("rpc-matrix-push-token-binding");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let request =
        |meta: Option<v1::CommandMeta>, device: &str, token: &str| v1::RegisterPushTokenRequest {
            meta,
            device_id: device.into(),
            platform: "ios".into(),
            token: token.into(),
            endpoint: Some("https://relay.example.test/cap-secret-path".into()),
            topic: Some("dev.akort.app".into()),
            unregister: false,
        };
    let phone_meta = || {
        meta(local(), 0).map(|mut m| {
            m.device_id = ids::DEVICE_PHONE.into();
            m
        })
    };
    let token_of = |device: &str| -> Option<String> {
        query_one(
            &live.daemon,
            "SELECT token_ciphertext_or_opaque FROM push_tokens WHERE device_id = ?1",
            [device],
        )
    };
    let mut owner = EnvironmentServiceClient::with_interceptor(live.channel.clone(), live.owner());
    let mut phone =
        EnvironmentServiceClient::with_interceptor(live.channel.clone(), Caller::phone());

    let owner_request = request(meta(local(), 0), ids::DEVICE_PHONE, "owner-push-secret");
    let owner_request_id = owner_request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let registered = owner
        .register_push_token(owner_request)
        .await
        .expect("owner registers the phone slot")
        .into_inner();
    assert_eq!(
        phase(&registered),
        v1::ReceiptPhase::Completed,
        "{registered:?}"
    );
    let ledger: Vec<u8> = query_one(
        &live.daemon,
        "SELECT request FROM receipts WHERE client_request_id = ?1",
        [&owner_request_id],
    )
    .expect("receipt row");
    for secret in [&b"owner-push-secret"[..], b"cap-secret-path"] {
        assert!(
            !ledger.windows(secret.len()).any(|w| w == secret),
            "the ledger never stores {}",
            String::from_utf8_lossy(secret)
        );
    }

    assert_refused(
        phone
            .register_push_token(request(phone_meta(), "device-other", "hijack"))
            .await,
        v1::IssueCode::PermissionDenied,
        "device registers another device's slot",
    );
    assert_eq!(token_of("device-other"), None);

    let updated = phone
        .register_push_token(request(
            phone_meta(),
            ids::DEVICE_PHONE,
            "phone-push-secret",
        ))
        .await
        .expect("phone updates its own slot")
        .into_inner();
    assert_eq!(phase(&updated), v1::ReceiptPhase::Completed, "{updated:?}");
    assert_eq!(
        token_of(ids::DEVICE_PHONE).as_deref(),
        Some("phone-push-secret")
    );

    let unregister = |device: &str| v1::RegisterPushTokenRequest {
        platform: String::new(),
        token: String::new(),
        unregister: true,
        ..request(phone_meta(), device, "")
    };
    owner
        .register_push_token(request(meta(local(), 0), "device-other", "owner-other"))
        .await
        .expect("owner registers another slot");
    assert_refused(
        phone.register_push_token(unregister("device-other")).await,
        v1::IssueCode::PermissionDenied,
        "device unregisters another device's slot",
    );
    assert_eq!(token_of("device-other").as_deref(), Some("owner-other"));
    let removed = phone
        .register_push_token(unregister(ids::DEVICE_PHONE))
        .await
        .expect("phone unregisters its own slot")
        .into_inner();
    assert_eq!(phase(&removed), v1::ReceiptPhase::Completed, "{removed:?}");
    assert_eq!(token_of(ids::DEVICE_PHONE), None);
    live.shutdown().await;
}

fn page_window(page_token: String) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(local()),
        page: Some(v1::PageRequest {
            page_size: 1,
            page_token,
        }),
        ..Default::default()
    })
}

#[tokio::test]
async fn changes_and_hunks_page_one_row_at_a_time_without_dropping_prefix_siblings() {
    let dir = TestDir::new("rpc-matrix-pr-paging");
    let live = Live::start(open_seeded(&dir, clock())).await;
    host_sql(
        &live.daemon,
        "INSERT INTO pr_changes (file_id, pr_id, path, old_path, change_kind, additions, deletions, hunk_count, revision, updated_at_ms) VALUES
           ('f-1', 'pr-193', 'README', NULL, 'modified', 1, 0, 2, 1, 0),
           ('f-1-a', 'pr-193', 'README.md', NULL, 'modified', 1, 0, 1, 1, 0),
           ('file-readme-dir', 'pr-193', 'README/x', NULL, 'added', 1, 0, 1, 1, 0);
         INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, revision, updated_at_ms) VALUES
           ('hunk-f1-0', 'f-1', 'pr-193', 0, 1, 1, 1, 1, '', '', 1, 0),
           ('hunk-f1-1', 'f-1', 'pr-193', 1, 5, 1, 5, 1, '', '', 1, 0),
           ('hunk-f1a-0', 'f-1-a', 'pr-193', 0, 1, 1, 1, 1, '', '', 1, 0);",
    )
    .await;
    let mut pr = PrServiceClient::with_interceptor(live.channel.clone(), live.owner());

    let (mut files, mut token) = (Vec::new(), String::new());
    for _ in 0..64 {
        let page = pr
            .list_changes(v1::ListChangesRequest {
                window: page_window(token),
                pr_id: ids::PR_193.into(),
            })
            .await
            .expect("changes page")
            .into_inner();
        assert!(page.rows.len() <= 1);
        files.extend(page.rows.iter().map(|f| f.path.clone()));
        let info = page.page.expect("page info");
        if !info.has_more {
            break;
        }
        token = info.next_page_token;
    }
    let expected_files: Option<i64> = query_one(
        &live.daemon,
        "SELECT COUNT(*) FROM pr_changes WHERE pr_id = ?1",
        [ids::PR_193],
    );
    assert_eq!(
        files.len() as i64,
        expected_files.expect("count"),
        "{files:?}"
    );
    let readmes: Vec<&str> = files
        .iter()
        .map(String::as_str)
        .filter(|p| p.starts_with("README"))
        .collect();
    assert_eq!(readmes, ["README", "README.md", "README/x"]);

    let (mut hunks, mut token) = (Vec::new(), String::new());
    for _ in 0..64 {
        let page = pr
            .list_hunks(v1::ListHunksRequest {
                window: page_window(token),
                file_id: String::new(),
            })
            .await
            .expect("hunks page")
            .into_inner();
        assert!(page.rows.len() <= 1);
        hunks.extend(ref_ids(page.rows.iter().map(|h| h.r#ref.as_ref())));
        let info = page.page.expect("page info");
        if !info.has_more {
            break;
        }
        token = info.next_page_token;
    }
    let expected_hunks: Option<i64> = query_one(&live.daemon, "SELECT COUNT(*) FROM pr_hunks", []);
    assert_eq!(
        hunks.len() as i64,
        expected_hunks.expect("count"),
        "{hunks:?}"
    );
    let ours: Vec<&str> = hunks
        .iter()
        .map(String::as_str)
        .filter(|id| id.starts_with("hunk-f1"))
        .collect();
    assert_eq!(ours, ["hunk-f1-0", "hunk-f1-1", "hunk-f1a-0"]);
    live.shutdown().await;
}

#[tokio::test]
async fn project_service_rpcs_enforce_owner_phone_and_agent_authz() {
    let dir = TestDir::new("rpc-matrix-project-service-authz");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let project_target = v1::Target {
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..local()
    };
    let phone_meta = |target: v1::Target, expected_revision: u64| {
        meta(target, expected_revision).map(|mut m| {
            m.device_id = ids::DEVICE_PHONE.into();
            m
        })
    };

    // Owner succeeds on all 5 ProjectService RPCs.
    let mut owner_proj = live.projects(&live.owner());
    let got = owner_proj
        .get_project(v1::GetProjectRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("owner GetProject")
        .into_inner();
    let rev = got
        .project
        .as_ref()
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.revision)
        .expect("project rev");
    let listed = owner_proj
        .list_projects(v1::ListProjectRecordsRequest {
            window: win(),
            archive_filter: Some(v1::ProjectArchiveFilter::All as i32),
        })
        .await
        .expect("owner ListProjects")
        .into_inner();
    assert!(!listed.rows.is_empty());
    let _fav = owner_proj
        .get_project_favicon(v1::GetProjectFaviconRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("owner GetProjectFavicon");
    let upserted = owner_proj
        .upsert_project(v1::UpsertProjectRequest {
            meta: meta(local(), 0),
            name: "Matrix Project".into(),
            workspace_ref: None,
            settings: None,
        })
        .await
        .expect("owner UpsertProject")
        .into_inner();
    assert_accepted(&upserted);
    let updated = owner_proj
        .update_project(v1::UpdateProjectRequest {
            meta: meta(project_target.clone(), rev),
            archived: Some(false),
            ..Default::default()
        })
        .await
        .expect("owner UpdateProject")
        .into_inner();
    assert_accepted(&updated);
    let rev = updated.revision;

    // Phone reads and edits non-fs metadata, but is denied host-fs mutations.
    let mut phone_proj = live.projects(&Caller::phone());
    phone_proj
        .get_project(v1::GetProjectRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("phone GetProject");
    phone_proj
        .list_projects(v1::ListProjectRecordsRequest {
            window: win(),
            archive_filter: None,
        })
        .await
        .expect("phone ListProjects");
    phone_proj
        .get_project_favicon(v1::GetProjectFaviconRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("phone GetProjectFavicon");
    let phone_ok = phone_proj
        .update_project(v1::UpdateProjectRequest {
            meta: phone_meta(project_target.clone(), rev),
            archived: Some(true),
            ..Default::default()
        })
        .await
        .expect("phone non-fs UpdateProject")
        .into_inner();
    assert_accepted(&phone_ok);
    assert_code(
        phone_proj
            .update_project(v1::UpdateProjectRequest {
                meta: phone_meta(project_target.clone(), phone_ok.revision),
                set_tracked_folders: true,
                tracked_folders: vec![],
                ..Default::default()
            })
            .await,
        Code::PermissionDenied,
        "phone UpdateProject with set_tracked_folders",
    );
    assert_code(
        phone_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(local(), 0),
                name: "Phone WS".into(),
                workspace_ref: Some(v1::Ref {
                    kind: "workspaces".into(),
                    id: "ws-1".into(),
                    ..Default::default()
                }),
                settings: None,
            })
            .await,
        Code::PermissionDenied,
        "phone UpsertProject with workspace_ref",
    );
    assert_code(
        phone_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(local(), 0),
                name: "Phone Folders".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![v1::TrackedFolder {
                        path: "/tmp".into(),
                        name: "tmp".into(),
                    }],
                    ..Default::default()
                }),
            })
            .await,
        Code::PermissionDenied,
        "phone UpsertProject with tracked_folders",
    );
    assert_code(
        phone_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(project_target.clone(), phone_ok.revision),
                name: "Phone Clear Settings".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![],
                    ..Default::default()
                }),
            })
            .await,
        Code::PermissionDenied,
        "phone UpsertProject with empty settings must be denied",
    );

    // Phone legacy CreateProject with unadmitted dir_binding must not serve favicon bytes.
    let unadmitted_dir = TestDir::new("rpc-matrix-unadmitted-fav");
    let unadmitted_path = akort_daemon::import::strip_windows_verbatim(
        &std::fs::canonicalize(unadmitted_dir.path()).unwrap(),
    );
    std::fs::write(unadmitted_path.join("favicon.svg"), b"<svg>secret</svg>").unwrap();
    let mut phone_missions = live.missions(&Caller::phone());
    let created_legacy = phone_missions
        .create_project(v1::CreateProjectRequest {
            meta: phone_meta(local(), 0),
            workspace_ref: Some(v1::Ref {
                kind: "dir_binding".into(),
                id: unadmitted_path.to_string_lossy().into_owned(),
                ..Default::default()
            }),
        })
        .await
        .expect("phone legacy CreateProject")
        .into_inner();
    assert_accepted(&created_legacy);
    let legacy_pid = created_legacy.result.expect("legacy project ref").id;
    let legacy_fav = phone_proj
        .get_project_favicon(v1::GetProjectFaviconRequest {
            target: Some(v1::Target {
                project_id: Some(legacy_pid),
                ..local()
            }),
        })
        .await
        .expect("phone GetProjectFavicon on unadmitted dir_binding")
        .into_inner();
    assert!(
        !legacy_fav.found && legacy_fav.data.is_empty(),
        "unadmitted dir_binding must never serve favicon bytes"
    );

    // Agent is denied on all 5 ProjectService RPCs.
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent_proj = live.projects(&agent.caller);
    assert_code(
        agent_proj
            .get_project(v1::GetProjectRequest {
                target: Some(project_target.clone()),
            })
            .await,
        Code::PermissionDenied,
        "agent GetProject",
    );
    assert_code(
        agent_proj
            .list_projects(v1::ListProjectRecordsRequest {
                window: win(),
                archive_filter: None,
            })
            .await,
        Code::PermissionDenied,
        "agent ListProjects",
    );
    assert_code(
        agent_proj
            .get_project_favicon(v1::GetProjectFaviconRequest {
                target: Some(project_target.clone()),
            })
            .await,
        Code::PermissionDenied,
        "agent GetProjectFavicon",
    );
    assert_code(
        agent_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: agent.meta(local()),
                name: "Agent Proj".into(),
                workspace_ref: None,
                settings: None,
            })
            .await,
        Code::PermissionDenied,
        "agent UpsertProject",
    );
    assert_code(
        agent_proj
            .update_project(v1::UpdateProjectRequest {
                meta: agent.meta(project_target),
                archived: Some(false),
                ..Default::default()
            })
            .await,
        Code::PermissionDenied,
        "agent UpdateProject",
    );
    live.shutdown().await;
}
