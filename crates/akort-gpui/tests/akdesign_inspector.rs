use std::collections::VecDeque;
use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_LOCAL, NODE_MAP_VIEW, PROJECT_ATLAS};
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound, Rpc,
    StoreSnapshot, connect, v1,
};
use akort_gpui::layout::compute_layout;
use akort_gpui::session::{DesktopSession, PanelTab, bootstrap_store};
use akort_gpui::v1::{DesignGate, DesignGateState};
use akort_gpui::views::design_inspector::akdesign::{
    AkDesignPreviewState, AkDesignSource, close_akdesign_source, refresh_akdesign_source,
};
use akort_gpui::views::design_inspector::{
    DesignInspectorUiState, render_design_inspector, reset_ui_state, select_node,
};
use akort_gpui::views::details::{
    open_design_inspector_akdesign, open_design_inspector_akdesign_with_target, render_details,
};
use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext,
    VisualTestContext, Window, div,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

const PNG_4X3: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 3, 8, 2, 0,
    0, 0, 59, 150, 57, 145, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 252, 207, 128, 0, 76, 72,
    108, 84, 14, 0, 38, 118, 1, 5, 147, 94, 205, 58, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn sha(ch: char) -> String {
    ch.to_string().repeat(64)
}

fn sample_inspector_json() -> String {
    serde_json::json!({
        "schema_version": 1, "name": "Hero screen",
        "tokens": {"colors": {"brand": "#3064e8", "ink": "#f4f4f5"}, "spacing": {"md": 16.0}, "font_sizes": {"title": 20.0}},
        "artboards": [{"id": "hero", "name": "Hero", "x": 0, "y": 0, "width": 400, "height": 300,
            "children": [{"type": "frame", "id": "card", "x": 16, "y": 16, "width": 240, "height": 120, "fill": "$brand", "radius": 8,
                "children": [{"type": "text", "id": "headline", "text": "Akort", "font_size": 20, "fill": "$ink"}]}]}]
    })
    .to_string()
}

#[derive(Default)]
struct InterceptState {
    preview_reqs: Mutex<Vec<v1::RenderDesignPreviewRequest>>,
    preview_replies: Mutex<VecDeque<Result<v1::RenderDesignPreviewResponse, ClientError>>>,
    artifact_reqs: Mutex<Vec<v1::FetchArtifactRequest>>,
    artifact_replies: Mutex<VecDeque<Result<Vec<u8>, ClientError>>>,
}

struct InterceptClient {
    inner: Arc<dyn AkortClient>,
    state: Arc<InterceptState>,
}

impl InterceptClient {
    fn new(inner: Arc<dyn AkortClient>) -> Self {
        Self {
            inner,
            state: Arc::new(InterceptState::default()),
        }
    }

    fn push_preview(&self, reply: v1::RenderDesignPreviewResponse) {
        self.state.preview_replies.lock().push_back(Ok(reply));
    }

    fn push_png(&self, bytes: &[u8]) {
        self.state
            .artifact_replies
            .lock()
            .push_back(Ok(bytes.to_vec()));
    }
}

macro_rules! delegate_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for InterceptClient {
            $( fn $method(&self, r: v1::$req) -> Rpc<v1::$resp> { self.inner.$method(r) } )*
            fn sync_events(&self, out: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> { self.inner.sync_events(out) }
            fn render_design_preview(&self, req: v1::RenderDesignPreviewRequest) -> Rpc<v1::RenderDesignPreviewResponse> {
                self.state.preview_reqs.lock().push(req);
                let reply = self.state.preview_replies.lock().pop_front();
                Box::pin(async move { reply.unwrap_or_else(|| Err(ClientError::IncompatibleProtocol("no preview".into()))) })
            }
            fn fetch_artifact(&self, req: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.state.artifact_reqs.lock().push(req);
                let reply = self.state.artifact_replies.lock().pop_front();
                Box::pin(async move {
                    let bytes = reply.unwrap_or_else(|| Err(ClientError::IncompatibleProtocol("no artifact".into())))?;
                    let chunk = v1::ArtifactChunk { offset: 0, total_bytes: bytes.len() as u64, final_chunk: true, sha256: sha('a'), data: bytes };
                    Ok(Box::pin(tokio_stream::iter(vec![Ok(chunk)])) as ArtifactStream)
                })
            }
            fn shutdown(&self) { self.inner.shutdown(); }
        }
    };
}

delegate_client! {
    list_projects(ListProjectsRequest) -> ListProjectsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse; list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    stage_batch(StageBatchRequest) -> Receipt; get_receipt(ReceiptQuery) -> ReceiptLookup; create_project(CreateProjectRequest) -> Receipt; preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt; remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt; queue(QueueRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt; steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt; update_stage(UpdateStageRequest) -> Receipt;
    update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt;
    create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
    list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
    list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt;
    pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt;
    open_wave(OpenWaveRequest) -> Receipt; seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
    list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_nodes(ListNodesRequest) -> ListNodesResponse;
    list_edges(ListEdgesRequest) -> ListEdgesResponse; list_delta(ListDeltaRequest) -> ListDeltaResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
    list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse; list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; list_contracts(ListContractsRequest) -> ListContractsResponse; list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse;
    get_lane_gate(Target) -> LaneGate; lane_inspect(Target) -> LaneInspection; get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport;
    edit_node(EditNodeRequest) -> Receipt; review_delta(ReviewDeltaRequest) -> Receipt; run_ready(RunReadyRequest) -> Receipt; grant_files(GrantFilesRequest) -> Receipt;
    release_files(ReleaseFilesRequest) -> Receipt; publish_contract(PublishContractRequest) -> Receipt; plan_verify_lane(PlanVerifyLaneRequest) -> Receipt; review_submit(ReviewSubmitRequest) -> Receipt;
    triage_finding(TriageFindingRequest) -> Receipt; update_finding(UpdateFindingRequest) -> Receipt; mark_done(MarkDoneRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt;
    retry_landing(RetryLandingRequest) -> Receipt; compact_plan(CompactPlanRequest) -> Receipt; update_scope(UpdateScopeRequest) -> Receipt; adopt_agent(AdoptAgentRequest) -> Receipt;
    attach_design(AttachDesignRequest) -> Receipt; get_design_gate(Target) -> DesignGate; approve_design(ApproveDesignRequest) -> Receipt; revise_design(ReviseDesignRequest) -> Receipt;
    waive_design_gate(WaiveDesignGateRequest) -> Receipt; list_prs(ListPrsRequest) -> ListPrsResponse; list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    list_threads(ListThreadsRequest) -> ListThreadsResponse; list_changes(ListChangesRequest) -> ListChangesResponse; list_hunks(ListHunksRequest) -> ListHunksResponse; link_pr(LinkPrRequest) -> Receipt;
    unlink_pr(UnlinkPrRequest) -> Receipt; watch_pr(WatchPrRequest) -> Receipt; generate_guide(GenerateGuideRequest) -> Receipt; reply(ReplyRequest) -> Receipt;
    resolve_thread(ResolveThreadRequest) -> Receipt; approve_pr(ApprovePrRequest) -> Receipt; withdraw_merge(WithdrawMergeRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse;
    list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse; list_accounts(ListAccountsRequest) -> ListAccountsResponse; list_pins(ListPinsRequest) -> ListPinsResponse;
    list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse; get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
    list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse; list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse;
    list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt; discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt;
    set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt; update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt;
    set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy; set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
    approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt; list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt; reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    list_routes(ListRoutesRequest) -> ListRoutesResponse; list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse; list_waiters(ListWaitersRequest) -> ListWaitersResponse;
    list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse; begin_pairing(BeginPairingRequest) -> Receipt; pair_device(PairDeviceRequest) -> Receipt;
    revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt; dispatch_branch(DispatchBranchRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt;
    search(SearchRequest) -> SearchResponse; list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt;
    invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
    check_for_update(CheckForUpdateRequest) -> Receipt; stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

struct InspectorHost {
    session: Entity<DesktopSession>,
    standalone: bool,
}

impl Render for InspectorHost {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1440.0, 900.0, false, false);
        let el = self.session.update(cx, |s, cx| {
            if self.standalone {
                render_design_inspector(s, &layout, cx)
            } else {
                render_details(s, &layout, cx)
            }
        });
        div().size_full().child(el)
    }
}

fn boot(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    Entity<DesktopSession>,
    AkortStore,
    Arc<InterceptClient>,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let scope = DeviceScope {
        environment_id: ENV_LOCAL.into(),
        principal_id: "owner-test".into(),
        device_id: "desktop-local".into(),
    };
    let (store, intercept, mission_id) = rt.block_on(async {
        let conn = connect(BackendMode::Shadow).await.unwrap();
        let intercept = Arc::new(InterceptClient::new(conn.client.clone()));
        let store = AkortStore::new(intercept.clone(), scope);
        let mission_id = bootstrap_store(&store).await.unwrap();
        (store, intercept, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            None,
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });
    (rt, session, store, intercept)
}

fn drive(rt: &tokio::runtime::Runtime, cx: &mut TestAppContext, session: &Entity<DesktopSession>) {
    for _ in 0..500 {
        rt.block_on(async { tokio::task::yield_now().await });
        cx.run_until_parked();
        let done = session.read_with(cx, |_, app| {
            app.try_global::<DesignInspectorUiState>()
                .is_some_and(|ui| {
                    !matches!(
                        ui.akdesign_state,
                        AkDesignPreviewState::Idle | AkDesignPreviewState::Loading { .. }
                    )
                })
        });
        if done {
            return;
        }
    }
    panic!("akdesign preview did not settle");
}

fn draw(vcx: &mut VisualTestContext) {
    vcx.run_until_parked();
    vcx.update(|w, cx| w.draw(cx).clear(cx));
}

#[gpui::test]
fn workspace_akdesign_loads_png_and_inspector_json_even_without_gates(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Hero screen".into(),
        png_artifact_id: "akd-preview-001".into(),
        png_sha256: sha('a'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        inspector_json: sample_inspector_json(),
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);
    let src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "designs/hero.akdesign".into(),
    };
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        assert!(s.snapshot.design_gates.is_empty());
        assert_eq!(s.active_project_id().as_deref(), Some(PROJECT_ATLAS));
        open_design_inspector_akdesign(s, src.clone(), cx);
        assert_eq!(s.active_tab, PanelTab::Details);
        assert!(matches!(
            cx.default_global::<DesignInspectorUiState>().akdesign_state,
            AkDesignPreviewState::Loading { .. }
        ));
    });
    drive(&rt, cx, &session);
    assert_eq!(intercept.state.preview_reqs.lock().len(), 1);
    assert_eq!(
        intercept.state.preview_reqs.lock()[0].project_id,
        PROJECT_ATLAS
    );
    assert_eq!(intercept.state.artifact_reqs.lock().len(), 1);
    session.read_with(cx, |_, app| {
        match &app
            .try_global::<DesignInspectorUiState>()
            .unwrap()
            .akdesign_state
        {
            AkDesignPreviewState::Ready {
                source,
                parsed_doc,
                image,
                image_error,
                ..
            } => {
                assert_eq!(source, &src);
                assert!(image_error.is_none() && image.is_some());
                let doc = parsed_doc.as_ref().expect("parsed doc");
                assert_eq!(doc.artboards.len(), 1);
                assert_eq!(
                    doc.tokens.colors.get("brand").map(String::as_str),
                    Some("#3064e8")
                );
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    });
    let (_h, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: false,
    });
    draw(vcx);
    assert!(vcx.debug_bounds("akdesign-header").is_some());
    assert!(vcx.debug_bounds("akdesign-artboard-img").is_some());
    assert!(vcx.debug_bounds("akdesign-diagnostics-card").is_some());
    assert!(vcx.debug_bounds("design-copy-root-css").is_some());
    store.close();
}

#[gpui::test]
fn inline_akdesign_without_inspector_json_renders_png_and_diagnostics(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Inline Card".into(),
        png_artifact_id: "akd-preview-002".into(),
        png_sha256: sha('b'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        warning_count: 1,
        diagnostics: vec![v1::DesignDiagnosticItem {
            rule: "contrast-aa".into(),
            severity: "warning".into(),
            message: "Muted label contrast is 3.8:1".into(),
            node_id: "label-1".into(),
        }],
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);
    let src = AkDesignSource::Inline {
        title: "Inline Card".into(),
        source: "artboard Card 400x300 {}".into(),
        pill: ".akdesign",
    };
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        open_design_inspector_akdesign(s, src.clone(), cx);
    });
    drive(&rt, cx, &session);
    session.read_with(cx, |_, app| {
        match &app
            .try_global::<DesignInspectorUiState>()
            .unwrap()
            .akdesign_state
        {
            AkDesignPreviewState::Ready {
                parsed_doc,
                image,
                response,
                ..
            } => {
                assert!(parsed_doc.is_none() && image.is_some());
                assert_eq!(response.diagnostics.len(), 1);
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    });
    let (_h, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: true,
    });
    draw(vcx);
    assert!(vcx.debug_bounds("akdesign-artboard-img").is_some());
    assert!(vcx.debug_bounds("akdesign-diagnostics-card").is_some());
    assert!(vcx.debug_bounds("design-copy-root-css").is_none());
    store.close();
}

#[gpui::test]
fn unavailable_akdesign_binary_renders_fallback_card(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        unavailable_reason:
            "akort-design binary not found; set AKORT_DESIGN_BIN or install on PATH".into(),
        ..Default::default()
    });
    let src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "ui/mock.fig".into(),
    };
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        open_design_inspector_akdesign(s, src.clone(), cx);
    });
    drive(&rt, cx, &session);
    assert!(intercept.state.artifact_reqs.lock().is_empty());
    session.read_with(cx, |_, app| {
        match &app
            .try_global::<DesignInspectorUiState>()
            .unwrap()
            .akdesign_state
        {
            AkDesignPreviewState::Unavailable { source, reason, .. } => {
                assert_eq!(source, &src);
                assert!(reason.contains("AKORT_DESIGN_BIN"));
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    });
    let (_h, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: false,
    });
    draw(vcx);
    assert!(vcx.debug_bounds("akdesign-unavailable-card").is_some());
    assert!(vcx.debug_bounds("akdesign-retry").is_some());
    store.close();
}

#[gpui::test]
fn select_node_clears_akdesign_mode_and_restores_gate_view(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        unavailable_reason: "missing binary".into(),
        ..Default::default()
    });
    let art = v1::DesignArtifact {
        r#ref: Some(v1::Ref {
            kind: "design_artifacts".into(),
            id: format!("{NODE_MAP_VIEW}@1"),
            revision: 1,
            environment_id: ENV_LOCAL.into(),
        }),
        plan_id: "mission-live".into(),
        node_id: NODE_MAP_VIEW.into(),
        source: Some(v1::design_artifact::Source::ExternalRef(
            "figma://file/abc".into(),
        )),
        content_digest: sha('e'),
        revision: 1,
    };
    let gate = DesignGate {
        state: Some(DesignGateState::Pending as i32),
        artifact: Some(art.clone()),
        ..Default::default()
    };
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        let mut next: StoreSnapshot = (*s.snapshot).clone();
        next.design_gates = Arc::new([(NODE_MAP_VIEW.into(), gate)].into_iter().collect());
        next.design_artifacts =
            Arc::new([(format!("{NODE_MAP_VIEW}@1"), art)].into_iter().collect());
        s.snapshot = Arc::new(next);
        open_design_inspector_akdesign(
            s,
            AkDesignSource::Inline {
                title: "Scratch".into(),
                source: "rect {}".into(),
                pill: ".akdesign",
            },
            cx,
        );
    });
    drive(&rt, cx, &session);
    let (_h, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: false,
    });
    draw(vcx);
    assert!(vcx.debug_bounds("akdesign-unavailable-card").is_some());
    assert!(vcx.debug_bounds("design-external-fig-card").is_none());
    session.update(vcx, |_, cx| {
        select_node(Some(NODE_MAP_VIEW.into()), cx);
        assert!(
            cx.default_global::<DesignInspectorUiState>()
                .akdesign_source()
                .is_none()
        );
    });
    draw(vcx);
    assert!(vcx.debug_bounds("akdesign-unavailable-card").is_none());
    assert!(vcx.debug_bounds("design-external-fig-card").is_some());
    assert!(vcx.debug_bounds("design-approve").is_some());
    store.close();
}

#[gpui::test]
fn workspace_file_refreshes_on_reopen_and_inline_reloads_across_scope_change(
    cx: &mut TestAppContext,
) {
    let (rt, session, store, intercept) = boot(cx);
    for rev in 1..=2 {
        intercept.push_preview(v1::RenderDesignPreviewResponse {
            title: format!("Hero rev {rev}"),
            png_artifact_id: format!("akd-rev-{rev}"),
            png_sha256: sha('a'),
            png_byte_len: PNG_4X3.len() as u32,
            width: 4,
            height: 3,
            check_passed: true,
            ..Default::default()
        });
        intercept.push_png(PNG_4X3);
    }

    let ws_src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "designs/hero.akdesign".into(),
    };
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        open_design_inspector_akdesign(s, ws_src.clone(), cx);
    });
    drive(&rt, cx, &session);
    assert_eq!(intercept.state.preview_reqs.lock().len(), 1);

    // Reopening the same WorkspaceFile refreshes instead of serving a stale Ready cache.
    session.update(cx, |s, cx| {
        open_design_inspector_akdesign(s, ws_src.clone(), cx);
    });
    drive(&rt, cx, &session);
    assert_eq!(intercept.state.preview_reqs.lock().len(), 2);

    // Inline source hits cache within the same scope, then reloads after switching mission/project.
    for title in ["Scoped A", "Scoped B"] {
        intercept.push_preview(v1::RenderDesignPreviewResponse {
            title: title.into(),
            unavailable_reason: String::new(),
            png_artifact_id: "akd-inline".into(),
            png_sha256: sha('a'),
            png_byte_len: PNG_4X3.len() as u32,
            width: 4,
            height: 3,
            check_passed: true,
            ..Default::default()
        });
        intercept.push_png(PNG_4X3);
    }
    let inline_src = AkDesignSource::Inline {
        title: "Card".into(),
        source: "artboard Card {}".into(),
        pill: ".akdesign",
    };
    session.update(cx, |s, cx| {
        open_design_inspector_akdesign(s, inline_src.clone(), cx);
    });
    drive(&rt, cx, &session);
    assert_eq!(intercept.state.preview_reqs.lock().len(), 3);

    session.update(cx, |s, cx| {
        open_design_inspector_akdesign(s, inline_src.clone(), cx);
    });
    assert_eq!(intercept.state.preview_reqs.lock().len(), 3);

    session.update(cx, |s, cx| {
        let mut next: StoreSnapshot = (*s.snapshot).clone();
        let mut missions = (*next.missions).clone();
        missions.insert(
            "mission-beta".into(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "missions".into(),
                    id: "mission-beta".into(),
                    revision: 1,
                    environment_id: ENV_LOCAL.into(),
                }),
                project_id: "project-beta".into(),
                ..Default::default()
            },
        );
        next.missions = Arc::new(missions);
        s.snapshot = Arc::new(next);
        s.active_mission_id = "mission-beta".into();
        open_design_inspector_akdesign(s, inline_src.clone(), cx);
    });
    drive(&rt, cx, &session);
    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[3].project_id, "project-beta");
    assert_eq!(
        reqs[3]
            .target
            .as_ref()
            .and_then(|t| t.mission_id.as_deref()),
        Some("mission-beta")
    );
    store.close();
}

#[gpui::test]
fn inspector_preserves_explicit_non_foreground_target_across_open_and_refresh(
    cx: &mut TestAppContext,
) {
    let (rt, session, store, intercept) = boot(cx);
    for rev in 1..=2 {
        intercept.push_preview(v1::RenderDesignPreviewResponse {
            title: format!("Beta screen rev {rev}"),
            png_artifact_id: format!("akd-beta-{rev}"),
            png_sha256: sha('a'),
            png_byte_len: PNG_4X3.len() as u32,
            width: 4,
            height: 3,
            check_passed: true,
            ..Default::default()
        });
        intercept.push_png(PNG_4X3);
    }

    let explicit_target = v1::Target {
        environment_id: ENV_LOCAL.into(),
        project_id: Some("project-beta".into()),
        mission_id: Some("mission-beta".into()),
        entity_id: Some("agent-beta".into()),
        thread_id: Some("thread-beta".into()),
        ..Default::default()
    };
    let src = AkDesignSource::WorkspaceFile {
        project_id: "project-beta".into(),
        rel_path: "screens/beta.akdesign".into(),
    };

    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        let mut next: StoreSnapshot = (*s.snapshot).clone();
        let mut missions = (*next.missions).clone();
        missions.insert(
            "mission-beta".into(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "missions".into(),
                    id: "mission-beta".into(),
                    revision: 1,
                    environment_id: ENV_LOCAL.into(),
                }),
                project_id: "project-beta".into(),
                ..Default::default()
            },
        );
        next.missions = Arc::new(missions);
        s.snapshot = Arc::new(next);
        assert_ne!(s.active_mission_id, "mission-beta");
        assert_eq!(s.active_project_id().as_deref(), Some(PROJECT_ATLAS));
        open_design_inspector_akdesign_with_target(
            s,
            src.clone(),
            Some(explicit_target.clone()),
            cx,
        );
        assert_eq!(
            cx.default_global::<DesignInspectorUiState>()
                .akdesign_target
                .as_ref(),
            Some(&explicit_target)
        );
    });
    drive(&rt, cx, &session);

    session.update(cx, |s, cx| {
        refresh_akdesign_source(s, cx);
    });
    drive(&rt, cx, &session);

    let reqs = intercept.state.preview_reqs.lock();
    assert_eq!(reqs.len(), 2);
    for req in reqs.iter() {
        assert_eq!(req.project_id, "project-beta");
        let t = req.target.as_ref().expect("target present");
        assert_eq!(t.mission_id.as_deref(), Some("mission-beta"));
        assert_eq!(t.project_id.as_deref(), Some("project-beta"));
        assert_eq!(t.entity_id.as_deref(), Some("agent-beta"));
        assert_eq!(t.thread_id.as_deref(), Some("thread-beta"));
    }
    drop(reqs);

    session.update(cx, |_, cx| {
        close_akdesign_source(cx);
        assert!(
            cx.default_global::<DesignInspectorUiState>()
                .akdesign_target
                .is_none()
        );
    });
    store.close();
}

#[test]
fn akd_source_pill_labels_match_extension() {
    for (rel_path, expected) in [
        ("designs/hero.akd", ".akd"),
        ("designs/HERO.AKD", ".akd"),
        ("designs/hero.akdesign", ".akdesign"),
        ("designs/HERO.AKDESIGN", ".akdesign"),
        ("designs/hero.fig", ".fig"),
    ] {
        let src = AkDesignSource::WorkspaceFile {
            project_id: PROJECT_ATLAS.into(),
            rel_path: rel_path.into(),
        };
        assert_eq!(src.pill_label(), expected, "rel_path={rel_path}");
    }
    let inline = AkDesignSource::Inline {
        title: "Inline".into(),
        source: "rect {}".into(),
        pill: ".akdesign",
    };
    assert_eq!(inline.pill_label(), ".akdesign");
    let inline_akd = AkDesignSource::Inline {
        title: "Compact Modal".into(),
        source: "rect {}".into(),
        pill: ".akd",
    };
    assert_eq!(inline_akd.pill_label(), ".akd");
}

#[gpui::test]
fn workspace_akd_opens_in_inspector_with_akd_pill_and_renders_ready(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Hero AKD screen".into(),
        png_artifact_id: "akd-preview-ext-001".into(),
        png_sha256: sha('a'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        inspector_json: sample_inspector_json(),
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);
    let src = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.into(),
        rel_path: "designs/hero.akd".into(),
    };
    assert_eq!(src.pill_label(), ".akd");
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        open_design_inspector_akdesign(s, src.clone(), cx);
    });
    drive(&rt, cx, &session);
    {
        let reqs = intercept.state.preview_reqs.lock();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].source,
            Some(v1::render_design_preview_request::Source::WorkspacePath(
                "designs/hero.akd".into()
            ))
        );
    }
    session.read_with(cx, |_, app| {
        match &app
            .try_global::<DesignInspectorUiState>()
            .unwrap()
            .akdesign_state
        {
            AkDesignPreviewState::Ready {
                source,
                image,
                image_error,
                ..
            } => {
                assert_eq!(source, &src);
                assert_eq!(source.pill_label(), ".akd");
                assert!(image_error.is_none() && image.is_some());
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    });
    let (_h, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: false,
    });
    draw(vcx);
    assert!(vcx.debug_bounds("akdesign-header").is_some());
    assert!(vcx.debug_bounds("akdesign-pill-.akd").is_some());
    assert!(vcx.debug_bounds("akdesign-pill-.akdesign").is_none());
    assert!(vcx.debug_bounds("akdesign-artboard-img").is_some());
    assert!(vcx.debug_bounds("akdesign-diagnostics-card").is_some());
    store.close();
}

#[gpui::test]
fn inline_akd_opens_in_inspector_with_akd_pill(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    intercept.push_preview(v1::RenderDesignPreviewResponse {
        title: "Compact Modal".into(),
        png_artifact_id: "akd-inline-ext-001".into(),
        png_sha256: sha('c'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        ..Default::default()
    });
    intercept.push_png(PNG_4X3);
    let src = AkDesignSource::Inline {
        title: "Compact Modal".into(),
        source: "frame \"Compact Modal\" { width: 320 }".into(),
        pill: ".akd",
    };
    session.update(cx, |s, cx| {
        reset_ui_state(cx);
        open_design_inspector_akdesign(s, src.clone(), cx);
    });
    drive(&rt, cx, &session);
    session.read_with(cx, |_, app| {
        match &app
            .try_global::<DesignInspectorUiState>()
            .unwrap()
            .akdesign_state
        {
            AkDesignPreviewState::Ready { source, .. } => {
                assert_eq!(source, &src);
                assert_eq!(source.pill_label(), ".akd");
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    });
    let (_h, vcx) = cx.add_window_view(|_, _| InspectorHost {
        session: session.clone(),
        standalone: true,
    });
    draw(vcx);
    assert!(vcx.debug_bounds("akdesign-pill-.akd").is_some());
    assert!(vcx.debug_bounds("akdesign-pill-.akdesign").is_none());
    store.close();
}
