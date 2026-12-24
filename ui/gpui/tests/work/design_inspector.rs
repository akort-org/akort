use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, ENV_LOCAL, MISSION_LIVE, NODE_MAP_VIEW, PROJECT_ATLAS, THREAD_COORDINATOR,
    THREAD_MAP_VIEW,
};
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound, Rpc,
    ScenarioInput, ShadowControls, StoreSnapshot, connect, v1,
};
use akort_gpui::layout::compute_layout;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::v1::{DesignGate, DesignGateState};
use akort_gpui::views::design_inspector::canvas::CanvasFit;
use akort_gpui::views::design_inspector::model::{
    MAX_INSPECTOR_ARTIFACT_BYTES, MAX_INSPECTOR_LAYERS, external_fig_metadata, flatten_layer_tree,
    parse_design_document,
};
use akort_gpui::views::design_inspector::redline::{
    GuideAxis, GuideKind, compute_redlines, format_px, hit_test_layer,
};
use akort_gpui::views::design_inspector::render_design_inspector;
use akort_gpui::views::design_inspector::steer::{
    DesignPin, PinDispatchMode, dispatch_pin_steer, format_pin_steer_payload,
};
use akort_gpui::views::design_inspector::tokens::{
    TokenGroup, format_all_tokens_css, format_layer_css, format_token_declaration,
};
use akort_gpui::views::design_inspector::{
    ArtifactCacheKey, ArtifactFetchState, Bounds, DesignDocument, DesignInspectorUiState, FigRef,
    GateFeedbackMode, LayerKind, PendingPin, Tokens, cached_canvas_layers, cached_tree_layers,
    ensure_artifact_loaded, reset_ui_state, retry_artifact_fetch, sync_displayed_design,
    toggle_layer_collapse, trigger_approve, trigger_revise, trigger_revoke_waiver, trigger_waive,
};
use akort_gpui::views::details::{open_design_inspector, render_details};
use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext,
    VisualTestContext, Window, div,
};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

#[path = "design_inspector/review.rs"]
mod review;

fn device_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

fn digest(byte: char) -> String {
    byte.to_string().repeat(64)
}

fn design_artifact(
    node_id: &str,
    source: v1::design_artifact::Source,
    content_digest: String,
) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: Some(v1::Ref {
            kind: "design_artifacts".to_owned(),
            id: format!("{node_id}@1"),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        plan_id: MISSION_LIVE.to_owned(),
        node_id: node_id.to_owned(),
        source: Some(source),
        content_digest,
        revision: 1,
    }
}

fn gate_with(
    node_id: &str,
    artifact: Option<v1::DesignArtifact>,
    state: DesignGateState,
) -> DesignGate {
    DesignGate {
        target: Some(v1::Target {
            environment_id: ENV_LOCAL.to_owned(),
            mission_id: Some(MISSION_LIVE.to_owned()),
            node_id: Some(node_id.to_owned()),
            entity_id: Some(node_id.to_owned()),
            ..Default::default()
        }),
        state: Some(state as i32),
        artifact,
        ..Default::default()
    }
}

fn snapshot_with_gate(snapshot: &StoreSnapshot, node_id: &str, gate: DesignGate) -> StoreSnapshot {
    let mut next = snapshot.clone();
    next.design_gates = Arc::new([(node_id.to_owned(), gate.clone())].into_iter().collect());
    if let Some(artifact) = gate.artifact.filter(|a| a.source.is_some()) {
        let id = artifact
            .r#ref
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        if !id.is_empty() {
            next.design_artifacts = Arc::new([(id, artifact)].into_iter().collect());
        }
    }
    next
}

fn sample_design_json(with_fig: bool) -> Vec<u8> {
    let mut root = serde_json::json!({
        "schema_version": 1,
        "name": "Map view",
        "tokens": {
            "colors": {"brand": "#112233", "ink": "#ffffff"},
            "spacing": {"md": 12.0},
            "font_sizes": {"title": 16.0}
        },
        "artboards": [{
            "id": "home",
            "name": "Home",
            "x": 0,
            "y": 0,
            "width": 400,
            "height": 300,
            "children": [{
                "type": "frame",
                "id": "card",
                "x": 20,
                "y": 20,
                "width": 200,
                "height": 120,
                "fill": "$brand",
                "radius": 8,
                "layout": "column",
                "gap": 4,
                "padding": 8,
                "children": [
                    {"type": "text", "id": "title", "text": "Courier map", "font_size": 16, "fill": "$ink"},
                    {"type": "rect", "id": "chip", "width": 40, "height": 12, "fill": "#abcdef", "radius": 2}
                ]
            }]
        }]
    });
    if with_fig {
        root["fig"] = serde_json::json!({
            "file_key": "AbC",
            "node_id": "1:2",
            "url": "https://www.figma.com/design/AbC/x"
        });
    }
    serde_json::to_vec(&root).expect("design json")
}

fn loaded_design_doc() -> Arc<DesignDocument> {
    Arc::new(parse_design_document(&sample_design_json(true)).expect("design parses"))
}

/// Puts the node's live design on screen with a loaded preview.
fn show_loaded(session: &DesktopSession, cx: &mut gpui::App) -> ArtifactCacheKey {
    let shown = sync_displayed_design(session, NODE_MAP_VIEW, cx).expect("design on screen");
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.fetch_state = ArtifactFetchState::Loaded {
        key: shown.key.clone(),
        doc: loaded_design_doc(),
    };
    shown.key
}

fn last_status(session: &Entity<DesktopSession>, cx: &TestAppContext) -> Option<String> {
    session.read_with(cx, |_, app| {
        app.try_global::<DesignInspectorUiState>()
            .and_then(|ui| ui.last_status.clone())
    })
}

fn shadow_context() -> (
    Arc<tokio::runtime::Runtime>,
    AkortStore,
    ShadowControls,
    String,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, controls, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let controls = connected.shadow.clone().expect("shadow controls");
        let store = AkortStore::new(connected.client, device_scope());
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, controls, mission_id)
    });
    (rt, store, controls, mission_id)
}

fn boot_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    Entity<DesktopSession>,
    AkortStore,
    ShadowControls,
) {
    let (rt, store, controls, mission_id) = shadow_context();
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            Some(controls.clone()),
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    (rt, session, store, controls)
}

fn settle(
    rt: &tokio::runtime::Runtime,
    cx: &mut TestAppContext,
    store: &AkortStore,
    what: &str,
    cond: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
) {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), store.wait_for(cond))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
            .expect("store stream alive");
    });
    cx.run_until_parked();
}

fn wait_receipts(
    rt: &tokio::runtime::Runtime,
    cx: &mut TestAppContext,
    store: &AkortStore,
    min: usize,
    what: &str,
) {
    settle(rt, cx, store, what, move |s| s.receipts.len() >= min);
}

fn wait_gate(
    rt: &tokio::runtime::Runtime,
    cx: &mut TestAppContext,
    store: &AkortStore,
    node_id: &str,
    state: DesignGateState,
    what: &str,
) {
    let node = node_id.to_owned();
    settle(rt, cx, store, what, move |s| {
        s.design_gate(&node).and_then(|g| g.state) == Some(state as i32)
    });
}

struct InterceptState {
    requests: Mutex<Vec<v1::FetchArtifactRequest>>,
    reply: Mutex<Option<ArtifactReply>>,
    approvals: Mutex<Vec<v1::ApproveDesignRequest>>,
    revisions: Mutex<Vec<v1::ReviseDesignRequest>>,
    messages: AtomicUsize,
    refuse_messages: AtomicBool,
    /// Answers change requests itself; the shadow backend has no such design.
    accept_revisions: AtomicBool,
    /// Keeps the next message, approval or change request from arriving until released.
    hold_next: Mutex<Option<oneshot::Receiver<()>>>,
    /// Client request ID of every message, approval and change request, in order.
    sent: Mutex<Vec<String>>,
}

enum ArtifactReply {
    Chunks(Vec<Result<v1::ArtifactChunk, ClientError>>),
    Error(ClientError),
}

struct InterceptClient {
    inner: Arc<dyn AkortClient>,
    state: Arc<InterceptState>,
}

impl InterceptClient {
    fn new(inner: Arc<dyn AkortClient>) -> Self {
        Self {
            inner,
            state: Arc::new(InterceptState {
                requests: Mutex::new(Vec::new()),
                reply: Mutex::new(None),
                approvals: Mutex::new(Vec::new()),
                revisions: Mutex::new(Vec::new()),
                messages: AtomicUsize::new(0),
                refuse_messages: AtomicBool::new(false),
                accept_revisions: AtomicBool::new(false),
                hold_next: Mutex::new(None),
                sent: Mutex::new(Vec::new()),
            }),
        }
    }

    fn respond(&self, reply: ArtifactReply) {
        *self.state.reply.lock() = Some(reply);
    }

    /// Counts one message to an agent; `Some` when the turn it was meant for is gone.
    fn refused_message(&self) -> Option<Rpc<v1::Receipt>> {
        self.state.messages.fetch_add(1, Ordering::SeqCst);
        let refuse = self.state.refuse_messages.load(Ordering::SeqCst);
        refuse.then(|| {
            let error = ClientError::InvalidArgument("the turn already ended".to_owned());
            Box::pin(async { Err(error) }) as Rpc<v1::Receipt>
        })
    }

    fn arrive(&self, meta: Option<&v1::CommandMeta>, call: Rpc<v1::Receipt>) -> Rpc<v1::Receipt> {
        let id = meta.map(|meta| meta.client_request_id.clone());
        self.state.sent.lock().push(id.unwrap_or_default());
        match self.state.hold_next.lock().take() {
            None => call,
            Some(release) => Box::pin(async move {
                release.await.ok();
                call.await
            }),
        }
    }

    fn requests(&self) -> Vec<v1::FetchArtifactRequest> {
        self.state.requests.lock().clone()
    }
}

macro_rules! delegate_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for InterceptClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn steer(&self, request: v1::SteerRequest) -> Rpc<v1::Receipt> {
                let meta = request.meta.clone();
                let call = self.refused_message().unwrap_or_else(|| self.inner.steer(request));
                self.arrive(meta.as_ref(), call)
            }

            fn queue(&self, request: v1::QueueRequest) -> Rpc<v1::Receipt> {
                self.refused_message().unwrap_or_else(|| self.inner.queue(request))
            }

            fn send(&self, request: v1::SendRequest) -> Rpc<v1::Receipt> {
                let meta = request.meta.clone();
                let call = self.refused_message().unwrap_or_else(|| self.inner.send(request));
                self.arrive(meta.as_ref(), call)
            }

            fn approve_design(&self, request: v1::ApproveDesignRequest) -> Rpc<v1::Receipt> {
                self.state.approvals.lock().push(request.clone());
                let meta = request.meta.clone();
                self.arrive(meta.as_ref(), self.inner.approve_design(request))
            }

            fn revise_design(&self, request: v1::ReviseDesignRequest) -> Rpc<v1::Receipt> {
                self.state.revisions.lock().push(request.clone());
                let meta = request.meta.clone();
                let accepted = v1::Receipt {
                    client_request_id: meta.clone().unwrap_or_default().client_request_id,
                    phase: Some(v1::ReceiptPhase::Completed as i32),
                    ..Default::default()
                };
                let call = if self.state.accept_revisions.load(Ordering::SeqCst) {
                    Box::pin(async { Ok(accepted) }) as Rpc<v1::Receipt>
                } else {
                    self.inner.revise_design(request)
                };
                self.arrive(meta.as_ref(), call)
            }

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.state.requests.lock().push(request);
                let reply = self.state.reply.lock().take();
                Box::pin(async move {
                    match reply {
                        Some(ArtifactReply::Error(error)) => Err(error),
                        Some(ArtifactReply::Chunks(chunks)) => {
                            Ok(Box::pin(tokio_stream::iter(chunks)) as ArtifactStream)
                        }
                        None => Err(ClientError::IncompatibleProtocol(
                            "no scripted artifact reply".to_owned(),
                        )),
                    }
                })
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

delegate_client! {
    list_projects(ListProjectsRequest) -> ListProjectsResponse;
    list_imports(ListImportsRequest) -> ListImportsResponse;
    list_import_items(ListImportItemsRequest) -> ListImportItemsResponse;
    list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse;
    list_transcript(ListTranscriptRequest) -> ListTranscriptResponse;
    list_markers(ListMarkersRequest) -> ListMarkersResponse;
    list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse;
    list_checks(ListChecksRequest) -> ListChecksResponse;
    list_todos(ListTodosRequest) -> ListTodosResponse;
    list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse;
    list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
    list_chunks(ListChunksRequest) -> ListChunksResponse;
    list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    stage_batch(StageBatchRequest) -> Receipt;
    get_receipt(ReceiptQuery) -> ReceiptLookup;
    create_project(CreateProjectRequest) -> Receipt;
    preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt;
    commit_import(CommitImportRequest) -> Receipt;
    cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt;
    answer_request(AnswerRequestRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt;
    update_todo(UpdateTodoRequest) -> Receipt;
    ask_parent(AskParentRequest) -> Receipt;
    escalate(EscalateRequest) -> Receipt;
    set_permissions(SetPermissionsRequest) -> Receipt;
    create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt;
    revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt;
    list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
    list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
    list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse;
    list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse;
    list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
    list_processes(ListProcessesRequest) -> ListProcessesResponse;
    list_logs(ListLogsRequest) -> ListLogsResponse;
    spawn(SpawnRequest) -> Receipt;
    stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt;
    stop_all(StopAllRequest) -> Receipt;
    resume_agent(ResumeAgentRequest) -> Receipt;
    restart_agent(RestartAgentRequest) -> Receipt;
    pause_tree(PauseTreeRequest) -> Receipt;
    resume_tree(ResumeTreeRequest) -> Receipt;
    set_watcher(SetWatcherRequest) -> Receipt;
    kill_process(KillProcessRequest) -> Receipt;
    open_wave(OpenWaveRequest) -> Receipt;
    seal_wave(SealWaveRequest) -> Receipt;
    notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt;
    list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
    list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
    resume_all(ResumeAllRequest) -> ResumeAllResponse;
    list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
    list_nodes(ListNodesRequest) -> ListNodesResponse;
    list_edges(ListEdgesRequest) -> ListEdgesResponse;
    list_delta(ListDeltaRequest) -> ListDeltaResponse;
    list_findings(ListFindingsRequest) -> ListFindingsResponse;
    list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
    list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
    list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse;
    list_contracts(ListContractsRequest) -> ListContractsResponse;
    list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse;
    get_lane_gate(Target) -> LaneGate;
    lane_inspect(Target) -> LaneInspection;
    get_scope(Target) -> LeadScope;
    check_scope_criteria(Target) -> ScopeCriteriaReport;
    edit_node(EditNodeRequest) -> Receipt;
    review_delta(ReviewDeltaRequest) -> Receipt;
    run_ready(RunReadyRequest) -> Receipt;
    grant_files(GrantFilesRequest) -> Receipt;
    release_files(ReleaseFilesRequest) -> Receipt;
    publish_contract(PublishContractRequest) -> Receipt;
    plan_verify_lane(PlanVerifyLaneRequest) -> Receipt;
    review_submit(ReviewSubmitRequest) -> Receipt;
    triage_finding(TriageFindingRequest) -> Receipt;
    update_finding(UpdateFindingRequest) -> Receipt;
    mark_done(MarkDoneRequest) -> Receipt;
    land_lane(LandLaneRequest) -> Receipt;
    retry_landing(RetryLandingRequest) -> Receipt;
    compact_plan(CompactPlanRequest) -> Receipt;
    update_scope(UpdateScopeRequest) -> Receipt;
    adopt_agent(AdoptAgentRequest) -> Receipt;
    attach_design(AttachDesignRequest) -> Receipt;
    get_design_gate(Target) -> DesignGate;
    waive_design_gate(WaiveDesignGateRequest) -> Receipt;
    list_prs(ListPrsRequest) -> ListPrsResponse;
    list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
    list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    list_threads(ListThreadsRequest) -> ListThreadsResponse;
    list_changes(ListChangesRequest) -> ListChangesResponse;
    list_hunks(ListHunksRequest) -> ListHunksResponse;
    link_pr(LinkPrRequest) -> Receipt;
    unlink_pr(UnlinkPrRequest) -> Receipt;
    watch_pr(WatchPrRequest) -> Receipt;
    generate_guide(GenerateGuideRequest) -> Receipt;
    reply(ReplyRequest) -> Receipt;
    resolve_thread(ResolveThreadRequest) -> Receipt;
    approve_pr(ApprovePrRequest) -> Receipt;
    withdraw_merge(WithdrawMergeRequest) -> Receipt;
    list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse;
    list_models(ListModelsRequest) -> ListModelsResponse;
    list_pools(ListPoolsRequest) -> ListPoolsResponse;
    list_accounts(ListAccountsRequest) -> ListAccountsResponse;
    list_pins(ListPinsRequest) -> ListPinsResponse;
    list_quotas(ListQuotasRequest) -> ListQuotasResponse;
    list_usage(ListUsageRequest) -> ListUsageResponse;
    get_mission_roi_summary(Target) -> MissionRoiSummary;
    list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
    list_policies(ListPoliciesRequest) -> ListPoliciesResponse;
    list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
    list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse;
    list_roles(ListRolesRequest) -> ListRolesResponse;
    list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse;
    register_harness(RegisterHarnessRequest) -> Receipt;
    discover_models(DiscoverModelsRequest) -> Receipt;
    connect_account(ConnectAccountRequest) -> Receipt;
    set_fallback_policy(SetFallbackPolicyRequest) -> Receipt;
    failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt;
    set_mcp_server(SetMcpServerRequest) -> Receipt;
    set_account_status(SetAccountStatusRequest) -> Receipt;
    set_agent_route(SetAgentRouteRequest) -> Receipt;
    get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
    set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
    approve_model(ApproveModelRequest) -> Receipt;
    deny_model(DenyModelRequest) -> Receipt;
    list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse;
    add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt;
    remove_account_source(RemoveAccountSourceRequest) -> Receipt;
    reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt;
    list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    list_routes(ListRoutesRequest) -> ListRoutesResponse;
    list_devices(ListDevicesRequest) -> ListDevicesResponse;
    list_leases(ListLeasesRequest) -> ListLeasesResponse;
    list_waiters(ListWaitersRequest) -> ListWaitersResponse;
    list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse;
    list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    begin_pairing(BeginPairingRequest) -> Receipt;
    pair_device(PairDeviceRequest) -> Receipt;
    revoke_device(RevokeDeviceRequest) -> Receipt;
    link_environment(LinkEnvironmentRequest) -> Receipt;
    unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt;
    prepare_transfer(PrepareTransferRequest) -> Receipt;
    deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
    acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt;
    cancel_wait(CancelWaitRequest) -> Receipt;
    force_release(ForceReleaseRequest) -> Receipt;
    declare_resource(DeclareResourceRequest) -> Receipt;
    search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse;
    bind_tab(BindTabRequest) -> Receipt;
    unbind_tab(UnbindTabRequest) -> Receipt;
    invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
    mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
    revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt;
    get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
    check_for_update(CheckForUpdateRequest) -> Receipt;
    stage_update(StageUpdateRequest) -> Receipt;
    apply_update(ApplyUpdateRequest) -> Receipt;
    cancel_update(CancelUpdateRequest) -> Receipt;
    set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

fn fetch_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    Entity<DesktopSession>,
    AkortStore,
    Arc<InterceptClient>,
    String,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, intercept, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let intercept = Arc::new(InterceptClient::new(connected.client.clone()));
        let store = AkortStore::new(intercept.clone(), device_scope());
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, intercept, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            None,
            "Shadow",
            mission_id.clone(),
            false,
            cx,
        )
    });
    (rt, session, store, intercept, mission_id)
}

fn drive_fetch(
    rt: &tokio::runtime::Runtime,
    cx: &mut TestAppContext,
    session: &Entity<DesktopSession>,
) {
    for _ in 0..500 {
        rt.block_on(async {
            tokio::task::yield_now().await;
        });
        cx.run_until_parked();
        let settled = session.read_with(cx, |_, app| {
            app.try_global::<DesignInspectorUiState>()
                .is_some_and(|ui| {
                    matches!(
                        ui.fetch_state,
                        ArtifactFetchState::Loaded { .. } | ArtifactFetchState::Error { .. }
                    )
                })
        });
        if settled {
            return;
        }
    }
    panic!("artifact fetch did not settle in bounded iterations");
}

fn chunk(
    offset: u64,
    data: &[u8],
    total: u64,
    final_chunk: bool,
) -> Result<v1::ArtifactChunk, ClientError> {
    Ok(v1::ArtifactChunk {
        offset,
        data: data.to_vec(),
        final_chunk,
        total_bytes: total,
        sha256: "a".repeat(64),
    })
}

#[gpui::test]
fn design_gate_approve_revise_waive_revoke_dispatch_against_shadow(cx: &mut TestAppContext) {
    let (rt, session, store, controls) = boot_session(cx);
    let path = "web/map.akort.design.json";
    let digest = digest('d');
    rt.block_on(async {
        controls
            .inject(ScenarioInput::SetProjectRoot {
                project_id: PROJECT_ATLAS.to_owned(),
                root_path: "/repo".to_owned(),
            })
            .await
            .expect("set project root");
        controls
            .inject(ScenarioInput::SeedDesignFile {
                path: format!("/repo/{path}"),
                content_digest: digest.clone(),
                valid_json: true,
            })
            .await
            .expect("seed design file");
    });
    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        s.attach_design_path(NODE_MAP_VIEW, path, &digest, cx)
    });
    wait_receipts(&rt, cx, &store, before + 1, "attach design receipt");
    wait_gate(
        &rt,
        cx,
        &store,
        NODE_MAP_VIEW,
        DesignGateState::Pending,
        "pending gate",
    );
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        let gate = s.design_gate(NODE_MAP_VIEW).expect("gate cached");
        let artifact = gate.artifact.as_ref().expect("artifact metadata");
        assert_eq!(artifact.content_digest, digest);
        assert_eq!(
            artifact.source,
            Some(v1::design_artifact::Source::Path(path.to_owned()))
        );
    });

    // Reverse-state guard before any waiver exists.
    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        assert_eq!(
            trigger_revoke_waiver(s, NODE_MAP_VIEW, "why", cx),
            Err("design gate is not waived")
        );
    });
    assert_eq!(store.snapshot().receipts.len(), before);

    // Approve satisfies the DesignGate.
    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        let shown = show_loaded(s, cx);
        assert_eq!(trigger_approve(s, &shown, cx), Ok(()));
        assert_eq!(
            trigger_approve(s, &shown, cx),
            Err("Sending your approval"),
            "one decision at a time"
        );
    });
    assert_eq!(
        last_status(&session, cx).as_deref(),
        Some("Sending your approval"),
        "nothing is approved before the backend answers"
    );
    wait_receipts(&rt, cx, &store, before + 1, "approve receipt");
    wait_gate(
        &rt,
        cx,
        &store,
        NODE_MAP_VIEW,
        DesignGateState::Approved,
        "approved gate",
    );
    assert_eq!(
        last_status(&session, cx).as_deref(),
        Some("Design approved")
    );
    session.read_with(cx, |s, _| assert_eq!(s.last_error, None));

    // Empty revise feedback is rejected client-side without an RPC.
    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        assert_eq!(
            trigger_revise(s, "   ", cx),
            Err("revise feedback is required")
        );
    });
    assert_eq!(store.snapshot().receipts.len(), before);

    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        let shown = show_loaded(s, cx);
        cx.default_global::<DesignInspectorUiState>()
            .feedback_artifact = Some(shown);
        assert_eq!(trigger_revise(s, "Tighten the card padding", cx), Ok(()));
    });
    wait_receipts(&rt, cx, &store, before + 1, "revise receipt");
    wait_gate(
        &rt,
        cx,
        &store,
        NODE_MAP_VIEW,
        DesignGateState::Revise,
        "revise gate",
    );
    session.read_with(cx, |s, _| assert_eq!(s.last_error, None));

    // Empty waiver reason is rejected client-side without an RPC.
    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        assert_eq!(
            trigger_waive(s, NODE_MAP_VIEW, " ", cx),
            Err("waiver reason is required")
        );
    });
    assert_eq!(store.snapshot().receipts.len(), before);

    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        assert_eq!(
            trigger_waive(s, NODE_MAP_VIEW, "Backend-only change", cx),
            Ok(())
        );
    });
    wait_receipts(&rt, cx, &store, before + 1, "waive receipt");
    wait_gate(
        &rt,
        cx,
        &store,
        NODE_MAP_VIEW,
        DesignGateState::Waived,
        "waived gate",
    );
    session.read_with(cx, |s, _| assert_eq!(s.last_error, None));

    // Reverse state: revoke the waiver and leave Waived.
    let before = store.snapshot().receipts.len();
    session.update(cx, |s, cx| {
        assert_eq!(
            trigger_revoke_waiver(s, NODE_MAP_VIEW, "Waiver no longer applies", cx),
            Ok(())
        );
    });
    wait_receipts(&rt, cx, &store, before + 1, "revoke waiver receipt");
    settle(&rt, cx, &store, "revoked gate", |s| {
        s.design_gate(NODE_MAP_VIEW)
            .and_then(|g| g.state)
            .is_some_and(|state| state != DesignGateState::Waived as i32)
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_ne!(
            s.design_gate(NODE_MAP_VIEW).and_then(|g| g.state),
            Some(DesignGateState::Waived as i32)
        );
    });
    session.update(cx, |s, cx| {
        assert_eq!(
            trigger_revoke_waiver(s, NODE_MAP_VIEW, "Already revoked", cx),
            Err("design gate is not waived")
        );
    });

    // Unknown node has no cached gate.
    session.update(cx, |s, cx| {
        assert_eq!(
            trigger_revoke_waiver(s, "node-without-gate", "why", cx),
            Err("no design gate cached for node")
        );
    });
    store.close();
}

fn assert_fetch_error(cx: &mut TestAppContext, reply: ArtifactReply, expected_error: &str) {
    let (rt, session, store, intercept, mission_id) = fetch_session(cx);
    let raw = digest('b');
    let artifact = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::Path("ui/map.akort.design.json".to_owned()),
        format!("sha256:{raw}"),
    );
    session.update(cx, |s, _| {
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(
                NODE_MAP_VIEW,
                Some(artifact.clone()),
                DesignGateState::Pending,
            ),
        ));
    });
    intercept.respond(reply);
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        ensure_artifact_loaded(s, NODE_MAP_VIEW, &artifact, cx);
    });
    drive_fetch(&rt, cx, &session);

    let requests = intercept.requests();
    assert_eq!(requests.len(), 1);
    let expected_target = akort_gpui::session::build_design_artifact_target(
        &store.snapshot(),
        ENV_LOCAL,
        &mission_id,
        NODE_MAP_VIEW,
    );
    assert_eq!(requests[0].target.as_ref(), Some(&expected_target));
    assert_eq!(requests[0].artifact_id, format!("{NODE_MAP_VIEW}@1"));
    assert_eq!(requests[0].expected_sha256, raw);
    assert_eq!(requests[0].offset, 0);

    session.read_with(cx, |_, app| {
        match &app
            .try_global::<DesignInspectorUiState>()
            .expect("ui state")
            .fetch_state
        {
            ArtifactFetchState::Error { message, .. } => {
                assert!(
                    message.contains(expected_error),
                    "expected `{expected_error}` in `{message}`"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    });
    store.close();
}

#[gpui::test]
fn authorized_fetch_streams_valid_design_and_rejects_bad_streams(cx: &mut TestAppContext) {
    let (rt, session, store, intercept, mission_id) = fetch_session(cx);
    let raw = digest('c');
    let artifact = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::Path("ui/map.akort.design.json".to_owned()),
        format!("sha256:{raw}"),
    );
    session.update(cx, |s, _| {
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(
                NODE_MAP_VIEW,
                Some(artifact.clone()),
                DesignGateState::Pending,
            ),
        ));
    });
    let bytes = sample_design_json(true);
    let split = bytes.len() / 2;
    let total = bytes.len() as u64;
    intercept.respond(ArtifactReply::Chunks(vec![
        chunk(0, &bytes[..split], total, false),
        chunk(split as u64, &bytes[split..], total, true),
    ]));
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        ensure_artifact_loaded(s, NODE_MAP_VIEW, &artifact, cx);
    });
    drive_fetch(&rt, cx, &session);

    let requests = intercept.requests();
    assert_eq!(requests.len(), 1);
    let expected_target = akort_gpui::session::build_design_artifact_target(
        &store.snapshot(),
        ENV_LOCAL,
        &mission_id,
        NODE_MAP_VIEW,
    );
    assert_eq!(requests[0].target.as_ref(), Some(&expected_target));
    assert_eq!(requests[0].artifact_id, format!("{NODE_MAP_VIEW}@1"));
    assert_eq!(requests[0].expected_sha256, raw);
    assert_eq!(requests[0].offset, 0);

    session.read_with(cx, |s, app| {
        assert_eq!(s.last_error, None);
        // Snapshot carries only lightweight metadata; the document lives in UI state.
        assert_eq!(s.snapshot.design_artifacts.len(), 1);
        assert_eq!(
            s.snapshot
                .design_artifact(&format!("{NODE_MAP_VIEW}@1"))
                .map(|a| a.content_digest.as_str()),
            Some(format!("sha256:{raw}").as_str())
        );
        match &app
            .try_global::<DesignInspectorUiState>()
            .expect("ui state")
            .fetch_state
        {
            ArtifactFetchState::Loaded { key, doc } => {
                assert_eq!(key.node_id, NODE_MAP_VIEW);
                assert_eq!(key.artifact_id, format!("{NODE_MAP_VIEW}@1"));
                assert_eq!(doc.name.as_deref(), Some("Map view"));
                assert_eq!(doc.artboards[0].id, "home");
                assert_eq!(doc.fig.as_ref().map(|f| f.file_key.as_str()), Some("AbC"));
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
    });
    store.close();

    assert_fetch_error(
        cx,
        ArtifactReply::Chunks(vec![chunk(0, b"not valid json", 14, true)]),
        "malformed design json",
    );
    let oversized = MAX_INSPECTOR_ARTIFACT_BYTES as u64 + 1;
    assert_fetch_error(
        cx,
        ArtifactReply::Chunks(vec![chunk(0, b"{}", oversized, true)]),
        "cap is 1048576",
    );
    let bytes = b"{\"schema_version\":1}";
    assert_fetch_error(
        cx,
        ArtifactReply::Chunks(vec![chunk(0, bytes, bytes.len() as u64, false)]),
        "without final_chunk",
    );
    assert_fetch_error(
        cx,
        ArtifactReply::Error(ClientError::Transport("reset".to_owned())),
        "transport: reset",
    );
}

#[gpui::test]
fn fig_artifacts_are_metadata_only_and_never_fetch_or_touch_disk(cx: &mut TestAppContext) {
    let (_rt, session, store, intercept, mission_id) = fetch_session(cx);
    let digest = digest('e');
    let external = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::ExternalRef("figma://file/abc".to_owned()),
        digest.clone(),
    );
    let path_fig = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::Path("mock.fig".to_owned()),
        digest.clone(),
    );
    assert!(external_fig_metadata(&external, None).is_some());
    assert!(external_fig_metadata(&path_fig, None).is_some());

    let doc_fig = FigRef {
        file_key: "AbC".to_owned(),
        node_id: Some("1:2".to_owned()),
        url: Some("https://www.figma.com/design/AbC/x".to_owned()),
    };
    let meta = external_fig_metadata(&external, Some(&doc_fig)).expect("external metadata");
    assert_eq!(meta.source_ref, "figma://file/abc");
    assert_eq!(meta.file_key.as_deref(), Some("AbC"));
    assert_eq!(meta.node_id.as_deref(), Some("1:2"));
    assert_eq!(
        meta.url.as_deref(),
        Some("https://www.figma.com/design/AbC/x")
    );
    assert_eq!(meta.revision, 1);
    assert_eq!(meta.content_digest, digest);
    let path_meta = external_fig_metadata(&path_fig, Some(&doc_fig)).expect("path metadata");
    assert_eq!(path_meta.source_ref, "mock.fig");
    assert_eq!(path_meta.file_key.as_deref(), Some("AbC"));

    session.update(cx, |s, cx| {
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(
                NODE_MAP_VIEW,
                Some(external.clone()),
                DesignGateState::Pending,
            ),
        ));
        ensure_artifact_loaded(s, NODE_MAP_VIEW, &external, cx);
        ensure_artifact_loaded(s, NODE_MAP_VIEW, &path_fig, cx);
        assert!(matches!(
            cx.default_global::<DesignInspectorUiState>().fetch_state,
            ArtifactFetchState::Idle
        ));
    });
    cx.run_until_parked();
    assert!(
        intercept.requests().is_empty(),
        "fig artifacts must make zero fetch_artifact RPCs"
    );
    assert!(!std::path::Path::new("mock.fig").exists());
    let expected_target = akort_gpui::session::build_design_artifact_target(
        &store.snapshot(),
        ENV_LOCAL,
        &mission_id,
        NODE_MAP_VIEW,
    );
    assert_eq!(expected_target.node_id.as_deref(), Some(NODE_MAP_VIEW));
    session.read_with(cx, |s, _| {
        assert_eq!(s.snapshot.design_artifacts.len(), 1);
    });
    store.close();
}

#[test]
fn layer_cap_and_flatten_collapse_and_explicit_cap_are_exact() {
    let children: Vec<serde_json::Value> = (0..MAX_INSPECTOR_LAYERS + 50)
        .map(
            |i| serde_json::json!({"type": "rect", "id": format!("r{i}"), "width": 1, "height": 1}),
        )
        .collect();
    let doc = parse_design_document(
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "artboards": [{"id": "b", "width": 10, "height": 10, "children": children}]
        }))
        .expect("json"),
    )
    .expect("parses capped doc");
    assert_eq!(doc.total_layers_in_source, 5_050);
    assert_eq!(doc.truncated_layers, 50);
    assert_eq!(doc.artboards[0].children.len(), MAX_INSPECTOR_LAYERS);
    fn count(layers: &[akort_gpui::views::design_inspector::LaidOutLayer]) -> usize {
        layers.iter().map(|l| 1 + count(&l.children)).sum()
    }
    assert_eq!(count(&doc.artboards[0].children), MAX_INSPECTOR_LAYERS);
    let flat = flatten_layer_tree(&doc, Some("b"), &BTreeSet::new(), MAX_INSPECTOR_LAYERS);
    assert_eq!(flat.rows.len(), MAX_INSPECTOR_LAYERS);
    assert_eq!(flat.cap, MAX_INSPECTOR_LAYERS);
    assert_eq!(flat.total_visible, MAX_INSPECTOR_LAYERS + 1);
    assert_eq!(flat.truncated, 1);
}

#[gpui::test]
fn collapse_toggle_hides_and_restores_children_and_small_cap_truncates(cx: &mut TestAppContext) {
    let (_rt, session, store, _controls) = boot_session(cx);
    let small_doc = parse_design_document(
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "artboards": [{
                "id": "b1",
                "width": 100,
                "height": 100,
                "children": [
                    {"type": "frame", "id": "f", "width": 50, "height": 50, "children": [
                        {"type": "rect", "id": "inner", "width": 10, "height": 10}
                    ]},
                    {"type": "rect", "id": "sibling", "width": 10, "height": 10}
                ]
            }]
        }))
        .expect("json"),
    )
    .expect("parses small doc");

    let expanded = flatten_layer_tree(&small_doc, Some("b1"), &BTreeSet::new(), 100);
    assert_eq!(
        expanded
            .rows
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["b1", "f", "inner", "sibling"]
    );

    session.update(cx, |_, cx| toggle_layer_collapse("f", cx));
    let collapsed_ids = session.read_with(cx, |_, app| {
        app.try_global::<DesignInspectorUiState>()
            .expect("ui state")
            .collapsed_layers
            .clone()
    });
    assert!(collapsed_ids.contains("f"));
    let folded = flatten_layer_tree(&small_doc, Some("b1"), &collapsed_ids, 100);
    assert_eq!(
        folded
            .rows
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["b1", "f", "sibling"]
    );
    assert!(folded.rows[1].collapsed);
    assert_eq!(folded.total_visible, 3);

    session.update(cx, |_, cx| toggle_layer_collapse("f", cx));
    let restored_ids = session.read_with(cx, |_, app| {
        app.try_global::<DesignInspectorUiState>()
            .expect("ui state")
            .collapsed_layers
            .clone()
    });
    assert!(!restored_ids.contains("f"));
    let restored = flatten_layer_tree(&small_doc, Some("b1"), &restored_ids, 100);
    assert_eq!(restored.rows.len(), 4);

    let capped = flatten_layer_tree(&small_doc, Some("b1"), &BTreeSet::new(), 2);
    assert_eq!(capped.rows.len(), 2);
    assert_eq!(capped.cap, 2);
    assert_eq!(capped.total_visible, 4);
    assert_eq!(capped.truncated, 2);
    assert_eq!(
        capped
            .rows
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["b1", "f"]
    );
    store.close();
}

#[test]
fn hover_bounds_redline_spacing_hit_test_and_px_formatting() {
    let outer = (
        "outer",
        Bounds {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 80.0,
        },
    );
    let inner = (
        "inner",
        Bounds {
            x: 10.0,
            y: 8.0,
            width: 60.0,
            height: 50.0,
        },
    );
    let m = compute_redlines(inner, outer);
    assert_eq!(m.top_inset, Some(8.0));
    assert_eq!(m.right_inset, Some(30.0));
    assert_eq!(m.bottom_inset, Some(22.0));
    assert_eq!(m.left_inset, Some(10.0));
    assert_eq!(m.horizontal_gap, None);
    assert_eq!(m.vertical_gap, None);
    assert_eq!(m.guides.len(), 4);
    assert!(m.guides.iter().all(|g| g.kind == GuideKind::Inset));
    assert_eq!(m.guides[0].axis, GuideAxis::Vertical);
    assert_eq!((m.guides[0].x1, m.guides[0].y1), (40.0, 0.0));
    assert_eq!((m.guides[0].x2, m.guides[0].y2), (40.0, 8.0));
    assert_eq!(m.guides[1].axis, GuideAxis::Horizontal);
    assert_eq!((m.guides[1].x1, m.guides[1].y1), (70.0, 33.0));
    assert_eq!((m.guides[1].x2, m.guides[1].y2), (100.0, 33.0));
    assert_eq!(m.guides[1].label, "30px");

    // Disjoint siblings: horizontal, vertical and diagonal.
    let left = (
        "a",
        Bounds {
            x: 0.0,
            y: 10.0,
            width: 20.0,
            height: 30.0,
        },
    );
    let right = (
        "b",
        Bounds {
            x: 50.0,
            y: 20.0,
            width: 10.0,
            height: 10.0,
        },
    );
    let h = compute_redlines(left, right);
    assert_eq!(h.horizontal_gap, Some(30.0));
    assert_eq!(h.vertical_gap, None);
    assert_eq!(h.guides.len(), 1);
    assert_eq!(h.guides[0].kind, GuideKind::Gap);
    assert_eq!(h.guides[0].axis, GuideAxis::Horizontal);
    assert_eq!((h.guides[0].x1, h.guides[0].x2), (20.0, 50.0));
    assert_eq!(h.guides[0].label, "30px");

    let top = (
        "t",
        Bounds {
            x: 0.0,
            y: 0.0,
            width: 40.0,
            height: 20.0,
        },
    );
    let bottom = (
        "bot",
        Bounds {
            x: 10.0,
            y: 28.0,
            width: 20.0,
            height: 10.0,
        },
    );
    let v = compute_redlines(top, bottom);
    assert_eq!(v.vertical_gap, Some(8.0));
    assert_eq!(v.horizontal_gap, None);
    assert_eq!(v.guides.len(), 1);
    assert_eq!(v.guides[0].axis, GuideAxis::Vertical);
    assert_eq!((v.guides[0].y1, v.guides[0].y2), (20.0, 28.0));
    assert_eq!(v.guides[0].label, "8px");

    let a = (
        "a",
        Bounds {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        },
    );
    let b = (
        "b",
        Bounds {
            x: 20.0,
            y: 30.0,
            width: 10.0,
            height: 10.0,
        },
    );
    let d = compute_redlines(a, b);
    assert_eq!(d.horizontal_gap, Some(10.0));
    assert_eq!(d.vertical_gap, Some(20.0));
    assert_eq!(d.guides.len(), 2);
    assert!(
        d.guides
            .iter()
            .any(|g| g.axis == GuideAxis::Horizontal && g.label == "10px")
    );
    assert!(
        d.guides
            .iter()
            .any(|g| g.axis == GuideAxis::Vertical && g.label == "20px")
    );

    assert_eq!(format_px(-0.0), "0px");
    assert_eq!(format_px(0.0), "0px");
    assert_eq!(format_px(12.0), "12px");
    assert_eq!(format_px(12.5), "12.5px");
    assert_eq!(format_px(-3.25), "-3.25px");

    let doc = parse_design_document(
        &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "artboards": [{
                "id": "b1", "width": 100, "height": 100,
                "children": [
                    {"type": "frame", "id": "back", "x": 10, "y": 10, "width": 50, "height": 50, "children": [
                        {"type": "rect", "id": "front", "x": 10, "y": 10, "width": 20, "height": 20}
                    ]}
                ]
            }]
        }))
        .expect("json"),
    )
    .expect("parses");
    let flat = flatten_layer_tree(&doc, Some("b1"), &BTreeSet::new(), 100);
    let hit = hit_test_layer(&flat.rows, "b1", 25.0, 25.0).expect("deepest hit");
    assert_eq!(hit.id, "front");
    assert_eq!(hit.kind, LayerKind::Rect);
    let back = hit_test_layer(&flat.rows, "b1", 15.0, 15.0).expect("back hit");
    assert_eq!(back.id, "back");
    let artboard = hit_test_layer(&flat.rows, "b1", 5.0, 5.0).expect("artboard hit");
    assert_eq!(artboard.id, "b1");
    assert!(hit_test_layer(&flat.rows, "b1", 250.0, 5.0).is_none());
    assert!(hit_test_layer(&flat.rows, "other", 25.0, 25.0).is_none());

    let fit = CanvasFit {
        scale: 2.0,
        offset_x: 10.0,
        offset_y: -4.0,
    };
    let (ax, ay) = fit.screen_to_artboard(30.0, 16.0, (0.0, 0.0));
    assert_eq!((ax, ay), (10.0, 10.0));
}

#[test]
fn token_declarations_and_layer_css_format_resolved_tokens_and_flexbox() {
    assert_eq!(
        format_token_declaration(TokenGroup::Color, "brand.primary", "#112233"),
        "--color-brand-primary: #112233;"
    );
    assert_eq!(
        format_token_declaration(TokenGroup::Spacing, "md", "12px"),
        "--spacing-md: 12px;"
    );
    assert_eq!(
        format_token_declaration(TokenGroup::FontSize, "title", "24px"),
        "--font-size-title: 24px;"
    );

    let mut tokens = Tokens::default();
    tokens
        .colors
        .insert("brand.primary".to_owned(), "#112233".to_owned());
    tokens.spacing.insert("md".to_owned(), 12.0);
    tokens.font_sizes.insert("title".to_owned(), 24.0);
    let root_css = format_all_tokens_css(&tokens);
    assert_eq!(
        root_css,
        ":root {\n  --color-brand-primary: #112233;\n  --spacing-md: 12px;\n  --font-size-title: 24px;\n}\n"
    );
    assert_eq!(format_all_tokens_css(&Tokens::default()), ":root {\n}\n");

    let doc = parse_design_document(&sample_design_json(false)).expect("parses");
    let flat = flatten_layer_tree(&doc, Some("home"), &BTreeSet::new(), 100);
    let card = flat.rows.iter().find(|r| r.id == "card").expect("card");
    let card_css = format_layer_css(card, &doc.tokens);
    assert!(card_css.contains("  width: 200px;\n"), "{card_css}");
    assert!(card_css.contains("  height: 120px;\n"), "{card_css}");
    assert!(card_css.contains("  left: 20px;\n"), "{card_css}");
    assert!(card_css.contains("  top: 20px;\n"), "{card_css}");
    assert!(
        card_css.contains("  background: var(--color-brand, #112233);\n"),
        "{card_css}"
    );
    assert!(card_css.contains("  border-radius: 8px;\n"), "{card_css}");
    assert!(card_css.contains("  display: flex;\n"), "{card_css}");
    assert!(
        card_css.contains("  flex-direction: column;\n"),
        "{card_css}"
    );
    assert!(card_css.contains("  gap: 4px;\n"), "{card_css}");
    assert!(card_css.contains("  padding: 8px;\n"), "{card_css}");

    let title = flat.rows.iter().find(|r| r.id == "title").expect("title");
    let title_css = format_layer_css(title, &doc.tokens);
    assert!(
        title_css.contains("  color: var(--color-ink, #ffffff);\n"),
        "{title_css}"
    );
    assert!(title_css.contains("  font-size: 16px;\n"), "{title_css}");
    assert!(!title_css.contains("background"), "{title_css}")
}

#[test]
fn pin_steer_payload_is_complete_and_deterministic() {
    let pin = DesignPin {
        node_id: NODE_MAP_VIEW.to_owned(),
        artifact_id: "node-map-view@1".to_owned(),
        artifact_revision: 1,
        content_digest: "sha256:abc123".to_owned(),
        artboard_id: "home".to_owned(),
        layer_id: Some("title".to_owned()),
        layer_kind: Some(LayerKind::Text),
        x: 32.5,
        y: -0.0,
        layer_bounds: Some(Bounds {
            x: 30.0,
            y: 30.0,
            width: 120.0,
            height: 24.0,
        }),
        note: "  Fix the title weight  ".to_owned(),
    };
    let payload = format_pin_steer_payload(&pin);
    assert_eq!(
        payload,
        "[design-pin]\nnode=node-map-view\nartifact=node-map-view@1\nrev=1\ndigest=sha256:abc123\nartboard=home\nlayer=title (text)\npoint=(32.5, 0)\nbounds=(30, 30, 120, 24)\nFix the title weight"
    );
    assert_eq!(format_pin_steer_payload(&pin), payload);

    let minimal = DesignPin {
        layer_id: None,
        layer_kind: None,
        layer_bounds: None,
        note: "   ".to_owned(),
        ..pin
    };
    let minimal_payload = format_pin_steer_payload(&minimal);
    assert!(!minimal_payload.contains("layer="));
    assert!(!minimal_payload.contains("bounds="));
    assert!(minimal_payload.ends_with("\nInspect pinned area"));
}

#[gpui::test]
fn dispatch_pin_steer_steers_active_turn_and_queues_when_idle(cx: &mut TestAppContext) {
    let (rt, session, store, controls) = boot_session(cx);
    let pin = DesignPin {
        node_id: NODE_MAP_VIEW.to_owned(),
        artifact_id: "node-map-view@1".to_owned(),
        artifact_revision: 1,
        content_digest: "sha256:abc123".to_owned(),
        artboard_id: "home".to_owned(),
        layer_id: Some("title".to_owned()),
        layer_kind: Some(LayerKind::Text),
        x: 12.5,
        y: 4.0,
        layer_bounds: Some(Bounds {
            x: 10.0,
            y: 0.0,
            width: 120.0,
            height: 24.0,
        }),
        note: "Move the title up".to_owned(),
    };

    // No active turn on the owner thread -> queue.
    session.update(cx, |s, _| {
        s.selected_agent_id = None;
        s.snapshot = Arc::new(StoreSnapshot {
            transcript: Arc::new(Default::default()),
            ..(*s.snapshot).clone()
        });
    });
    let before = store.snapshot().receipts.len();
    let mode = session.update(cx, |s, cx| dispatch_pin_steer(s, &pin, cx, |_, _, _| {}));
    assert_eq!(mode, Ok(PinDispatchMode::QueueMessage));
    wait_receipts(&rt, cx, &store, before + 1, "queued pin receipt");
    settle(&rt, cx, &store, "queued pin item", |s| {
        s.queue.values().any(|item| {
            item.thread_id == THREAD_MAP_VIEW && item.text_preview.contains("[design-pin]")
        })
    });
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(s.snapshot.queue_view(THREAD_MAP_VIEW).len(), 1);
    });

    // Coordinator transcript provides an active turn -> steer inline.
    let live = store.snapshot();
    session.update(cx, |s, _| {
        s.selected_agent_id = Some(AGENT_COORDINATOR.to_owned());
        s.snapshot = live;
    });
    session.read_with(cx, |s, _| {
        assert!(s.current_turn(THREAD_COORDINATOR).is_some());
    });
    let coordinator_pin = DesignPin {
        node_id: "node-without-owner".to_owned(),
        ..pin
    };
    let before = store.snapshot().receipts.len();
    let mode = session.update(cx, |s, cx| {
        dispatch_pin_steer(s, &coordinator_pin, cx, |_, _, _| {})
    });
    assert_eq!(mode, Ok(PinDispatchMode::SteerActiveTurn));
    wait_receipts(&rt, cx, &store, before + 1, "steer pin receipt");
    cx.run_until_parked();
    session.read_with(cx, |s, _| {
        assert_eq!(s.last_error, None);
    });
    let steered = rt.block_on(async {
        store
            .wait_for(|s| {
                s.thread_transcript(THREAD_COORDINATOR).iter().any(|item| {
                    matches!(&item.body, Some(v1::transcript_item::Body::Text(seg)) if seg.text.contains("[design-pin]"))
                })
            })
            .await
            .expect("store stream alive")
    });
    assert!(steered.thread_transcript(THREAD_COORDINATOR).iter().any(|item| {
        matches!(&item.body, Some(v1::transcript_item::Body::Text(seg)) if seg.text.contains("node=node-without-owner"))
    }));

    // Coordinator consumes the turn, then restore session state.
    let _ = controls;
    store.close();
}

struct InspectorHost {
    session: Entity<DesktopSession>,
    standalone: bool,
}

impl Render for InspectorHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1440.0, 900.0, false, false);
        let session = self.session.clone();
        let element = if self.standalone {
            session.update(cx, |s, cx| render_design_inspector(s, &layout, cx))
        } else {
            session.update(cx, |s, cx| render_details(s, &layout, cx))
        };
        div().size_full().child(element)
    }
}

fn draw_host(_host: &Entity<InspectorHost>, vcx: &mut VisualTestContext) {
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

#[gpui::test]
fn headless_render_loaded_document_with_selection_hover_pin_and_fig(cx: &mut TestAppContext) {
    let (_rt, session, store, _controls) = boot_session(cx);
    let digest = digest('f');
    let artifact = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::Path("ui/map.akort.design.json".to_owned()),
        digest,
    );
    session.update(cx, |s, cx| {
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(
                NODE_MAP_VIEW,
                Some(artifact.clone()),
                DesignGateState::Pending,
            ),
        ));
        open_design_inspector(s, Some(NODE_MAP_VIEW.to_owned()), cx);
        let key = ArtifactCacheKey::new(NODE_MAP_VIEW, &artifact);
        let doc = loaded_design_doc();
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.fetch_generation = ui.fetch_generation.wrapping_add(1);
        ui.fetch_state = ArtifactFetchState::Loaded {
            key: key.clone(),
            doc,
        };
        ui.selected_artboard_id = Some("home".to_owned());
        ui.selected_layer_id = Some("title".to_owned());
        ui.hovered_layer_id = Some("card".to_owned());
        ui.pin_mode = true;
        ui.pending_pin = Some(PendingPin {
            artifact: key,
            artboard_id: "home".to_owned(),
            layer_id: Some("title".to_owned()),
            layer_kind: Some(LayerKind::Text),
            x: 60.0,
            y: 68.0,
            layer_bounds: Some(Bounds {
                x: 38.0,
                y: 50.0,
                width: 96.0,
                height: 19.2,
            }),
        });
    });
    let (host, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: false,
    });
    let vcx: &mut VisualTestContext = vcx;
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-tab-Design").is_some());
    assert!(vcx.debug_bounds("design-inspector-canvas").is_some());
    assert!(vcx.debug_bounds("design-pin-send").is_some());
    assert!(vcx.debug_bounds("design-copy-css").is_some());
    assert!(vcx.debug_bounds("design-copy-root-css").is_some());
    assert!(vcx.debug_bounds("design-external-fig-card").is_some());
    assert!(vcx.debug_bounds("design-approve").is_some());
    assert!(vcx.debug_bounds("design-revoke-waiver").is_none());

    // Details tab stays on Design across re-render.
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-inspector-canvas").is_some());

    // Standalone inspector surface renders the full loaded body too.
    host.update(vcx, |h, cx| {
        h.standalone = true;
        cx.notify();
    });
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-inspector-canvas").is_some());
    assert!(vcx.debug_bounds("design-pin-send").is_some());

    // Hovering a different layer selection keeps canvas and redline state valid.
    session.update(vcx, |_, cx| {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.selected_layer_id = Some("chip".to_owned());
        ui.hovered_layer_id = Some("card".to_owned());
        cx.notify();
    });
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-inspector-canvas").is_some());
    store.close();
}

#[gpui::test]
fn headless_render_external_fig_metadata_only_view(cx: &mut TestAppContext) {
    let (_rt, session, store, _controls) = boot_session(cx);
    let artifact = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::ExternalRef("figma://file/abc".to_owned()),
        digest('e'),
    );
    session.update(cx, |s, cx| {
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(NODE_MAP_VIEW, Some(artifact), DesignGateState::Pending),
        ));
        open_design_inspector(s, Some(NODE_MAP_VIEW.to_owned()), cx);
    });
    let (host, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: false,
    });
    let vcx: &mut VisualTestContext = vcx;
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-external-fig-card").is_some());
    assert!(vcx.debug_bounds("design-inspector-canvas").is_none());
    assert!(vcx.debug_bounds("design-approve").is_some());

    host.update(vcx, |h, cx| {
        h.standalone = true;
        cx.notify();
    });
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-external-fig-card").is_some());
    assert!(vcx.debug_bounds("design-inspector-canvas").is_none());
    store.close();
}

#[gpui::test]
fn headless_render_waived_gate_shows_revoke_waiver_action(cx: &mut TestAppContext) {
    let (_rt, session, store, _controls) = boot_session(cx);
    let artifact = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::ExternalRef("figma://file/abc".to_owned()),
        digest('e'),
    );
    session.update(cx, |s, cx| {
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(NODE_MAP_VIEW, Some(artifact), DesignGateState::Waived),
        ));
        open_design_inspector(s, Some(NODE_MAP_VIEW.to_owned()), cx);
    });
    let (host, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: false,
    });
    let vcx: &mut VisualTestContext = vcx;
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-revoke-waiver").is_some());
    assert!(vcx.debug_bounds("design-revise").is_none());
    assert!(vcx.debug_bounds("design-waive").is_none());
    assert!(vcx.debug_bounds("design-approve").is_some());

    host.update(vcx, |h, cx| {
        h.standalone = true;
        cx.notify();
    });
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-revoke-waiver").is_some());
    assert!(vcx.debug_bounds("design-revise").is_none());

    // Open the waiver revocation feedback bar directly and render it.
    session.update(vcx, |_, cx| {
        cx.default_global::<DesignInspectorUiState>().feedback_mode =
            Some(GateFeedbackMode::RevokeWaiver);
        cx.notify();
    });
    draw_host(&host, vcx);
    assert!(vcx.debug_bounds("design-gate-submit").is_some());
    assert!(vcx.debug_bounds("design-gate-cancel").is_some());
    store.close();
}

#[gpui::test]
fn collapsing_layer_tree_leaves_canvas_preview_rows_unchanged(cx: &mut TestAppContext) {
    let (_rt, session, store, _controls) = boot_session(cx);
    let doc = loaded_design_doc();
    let before_canvas = session.update(cx, |_, cx| {
        reset_ui_state(cx);
        let tree_before = cached_tree_layers(&doc, "home", cx);
        let canvas_before = cached_canvas_layers(&doc, "home", cx);
        assert!(tree_before.rows.iter().any(|r| r.id == "title"));
        assert!(canvas_before.rows.iter().any(|r| r.id == "title"));

        toggle_layer_collapse("card", cx);
        let tree_after = cached_tree_layers(&doc, "home", cx);
        let canvas_after = cached_canvas_layers(&doc, "home", cx);
        assert!(
            !tree_after.rows.iter().any(|r| r.id == "title"),
            "collapsing parent hides descendants in the layer tree"
        );
        assert_eq!(
            canvas_after.rows, canvas_before.rows,
            "collapsing a layer tree node must never hide layers from the canvas preview"
        );
        assert!(
            Arc::ptr_eq(&canvas_before, &canvas_after),
            "canvas layer cache stays shared across tree collapse toggles"
        );
        // Second read of tree layers hits the Arc cache without re-flattening.
        let tree_again = cached_tree_layers(&doc, "home", cx);
        assert!(Arc::ptr_eq(&tree_after, &tree_again));
        canvas_after
    });
    assert!(before_canvas.rows.iter().any(|r| r.id == "chip"));
    store.close();
}

#[gpui::test]
fn retry_artifact_fetch_recovers_from_failed_fetch(cx: &mut TestAppContext) {
    let (rt, session, store, intercept, _mission_id) = fetch_session(cx);
    let raw = digest('f');
    let artifact = design_artifact(
        NODE_MAP_VIEW,
        v1::design_artifact::Source::Path("ui/map.akort.design.json".to_owned()),
        format!("sha256:{raw}"),
    );
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        s.snapshot = Arc::new(snapshot_with_gate(
            &s.snapshot,
            NODE_MAP_VIEW,
            gate_with(
                NODE_MAP_VIEW,
                Some(artifact.clone()),
                DesignGateState::Pending,
            ),
        ));
    });
    intercept.respond(ArtifactReply::Error(ClientError::Transport(
        "transient".to_owned(),
    )));
    session.update(cx, |s, cx| {
        ensure_artifact_loaded(s, NODE_MAP_VIEW, &artifact, cx);
    });
    drive_fetch(&rt, cx, &session);
    session.read_with(cx, |_, app| {
        assert!(matches!(
            app.try_global::<DesignInspectorUiState>()
                .expect("ui state")
                .fetch_state,
            ArtifactFetchState::Error { .. }
        ));
    });

    let bytes = sample_design_json(false);
    intercept.respond(ArtifactReply::Chunks(vec![chunk(
        0,
        &bytes,
        bytes.len() as u64,
        true,
    )]));
    session.update(cx, |s, cx| {
        retry_artifact_fetch(s, NODE_MAP_VIEW, cx);
    });
    drive_fetch(&rt, cx, &session);
    assert_eq!(intercept.requests().len(), 2);
    session.read_with(cx, |_, app| {
        assert!(matches!(
            app.try_global::<DesignInspectorUiState>()
                .expect("ui state")
                .fetch_state,
            ArtifactFetchState::Loaded { .. }
        ));
    });
    store.close();
}
