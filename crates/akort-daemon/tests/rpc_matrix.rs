// SPDX-License-Identifier: AGPL-3.0-only
//! Zero-stub production RPC matrix: every public `akort.v1` RPC over a live tonic server through the
//! generated clients `akort-client` exports, plus scoped-caller and Owner-only denial proofs.

mod common;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use akort_client::v1;
use akort_client::v1::artifact_service_client::ArtifactServiceClient;
use akort_client::v1::browser_service_client::BrowserServiceClient;
use akort_client::v1::docs_service_client::DocsServiceClient;
use akort_client::v1::environment_service_client::EnvironmentServiceClient;
use akort_client::v1::event_stream_service_client::EventStreamServiceClient;
use akort_client::v1::mission_service_client::MissionServiceClient;
use akort_client::v1::plan_service_client::PlanServiceClient;
use akort_client::v1::pr_service_client::PrServiceClient;
use akort_client::v1::routing_service_client::RoutingServiceClient;
use akort_client::v1::search_service_client::SearchServiceClient;
use akort_client::v1::tree_service_client::TreeServiceClient;
use akort_client::v1::update_service_client::UpdateServiceClient;
use akort_client::{GrpcAuth, GrpcTransport};
use akort_daemon::fixture::ids;
use akort_daemon::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon::plan_engine::verify::{MANIFEST_MEDIA_TYPE, VerifyConfig};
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
        send(cmd!(SendRequest)),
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
        list_account_sources(v1::ListAccountSourcesRequest { window: win() }),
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

    let (frames, outbound) = tokio::sync::mpsc::channel::<v1::ClientFrame>(1);
    let mut events = EventStreamServiceClient::with_interceptor(ch.clone(), owner.clone());
    let opened = tokio::time::timeout(
        CALL_DEADLINE,
        events.sync_events(tokio_stream::wrappers::ReceiverStream::new(outbound)),
    )
    .await
    .expect("SyncEvents answers within the deadline");
    let synced = match opened {
        Err(status) => Err(status),
        Ok(response) => {
            let mut inbound = response.into_inner();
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
                .map(|frame| frame.frame);
            match first {
                Ok(Some(v1::server_frame::Frame::Ready(ready))) => {
                    assert_eq!(
                        (ready.interest_id.as_str(), ready.generation),
                        ("rpc-matrix", 1)
                    );
                    Ok(None)
                }
                Ok(other) => panic!("SyncEvents first frame is not Ready: {other:?}"),
                Err(status) => Err(status),
            }
        }
    };
    drop(frames);
    m.record("EventStreamService", "sync_events", synced);
}

#[tokio::test]
async fn every_public_rpc_is_served_and_pending_rpcs_stay_truthful() {
    let dir = TestDir::new("rpc-matrix");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let mut m = Matrix::default();

    Box::pin(drive_missions(&live, &mut m)).await;
    Box::pin(drive_tree(&live, &mut m)).await;
    Box::pin(drive_plan(&live, &mut m)).await;
    Box::pin(drive_pr(&live, &mut m)).await;
    Box::pin(drive_routing(&live, &mut m)).await;
    Box::pin(drive_environment(&live, &mut m)).await;
    Box::pin(drive_search(&live, &mut m)).await;
    Box::pin(drive_docs(&live, &mut m)).await;
    Box::pin(drive_browser(&live, &mut m)).await;
    Box::pin(drive_update(&live, &mut m)).await;
    Box::pin(drive_streams(&live, &mut m)).await;

    let declared = public_proto_rpcs();
    let services: BTreeSet<_> = declared
        .iter()
        .map(|rpc| rpc.split('/').next().expect("service"))
        .collect();
    assert_eq!(services.len(), 12, "public services: {services:?}");
    assert_eq!(declared.len(), 193, "public RPC count drifted");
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
    assert_code(
        live.browser(&coordinator.caller)
            .list_tab_bindings(bindings())
            .await,
        Code::Unimplemented,
        "a same-mission agent reaches the ListTabBindings stub",
    );
    assert_code(
        live.browser(&coordinator.caller)
            .invoke_browser_tool(tool())
            .await,
        Code::Unimplemented,
        "a same-mission agent reaches the InvokeBrowserTool stub",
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

    let sources = || v1::ListAccountSourcesRequest { window: win() };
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
        assert_eq!(outcomes.len(), 8);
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
