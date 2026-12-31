use std::collections::VecDeque;
use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound, Rpc,
    connect, v1,
};
use akort_gpui::session::{AgentTarget, DesktopSession, bootstrap_store};
use akort_gpui::theme;
use akort_gpui::views::agent_chat::design_card::{AkDesignCardStatus, cached_card_status};
use akort_gpui::views::agent_chat::media::render_item_attachments_for_window;
use akort_gpui::views::agent_chat::rich_text::render_rich_message_body_for_target;
use gpui::{
    AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement, Render, Styled,
    TestAppContext, VisualTestContext, Window, div,
};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

pub const PNG_4X3: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 3, 8, 2, 0,
    0, 0, 59, 150, 57, 145, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 252, 207, 128, 0, 76, 72,
    108, 84, 14, 0, 38, 118, 1, 5, 147, 94, 205, 58, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

pub fn sha(ch: char) -> String {
    ch.to_string().repeat(64)
}

pub enum PreviewReply {
    Immediate(Result<v1::RenderDesignPreviewResponse, ClientError>),
    Deferred(oneshot::Receiver<Result<v1::RenderDesignPreviewResponse, ClientError>>),
}

#[derive(Default)]
pub struct InterceptState {
    /// Every client method a surface reached, in order.
    pub all_calls: Mutex<Vec<&'static str>>,
    pub docs: Mutex<Vec<(v1::DocMeta, String)>>,
    pub call_log: Mutex<Vec<&'static str>>,
    pub preview_reqs: Mutex<Vec<v1::RenderDesignPreviewRequest>>,
    pub preview_replies: Mutex<VecDeque<PreviewReply>>,
    pub artifact_reqs: Mutex<Vec<v1::FetchArtifactRequest>>,
    pub artifact_replies: Mutex<VecDeque<Result<Vec<u8>, ClientError>>>,
}

pub struct InterceptClient {
    inner: Arc<dyn AkortClient>,
    pub state: Arc<InterceptState>,
}

impl InterceptClient {
    pub fn new(inner: Arc<dyn AkortClient>) -> Self {
        Self {
            inner,
            state: Arc::new(InterceptState::default()),
        }
    }

    pub fn push_preview(&self, reply: v1::RenderDesignPreviewResponse) {
        self.state
            .preview_replies
            .lock()
            .push_back(PreviewReply::Immediate(Ok(reply)));
    }

    pub fn push_preview_err(&self, error: ClientError) {
        let mut replies = self.state.preview_replies.lock();
        replies.push_back(PreviewReply::Immediate(Err(error)));
    }

    pub fn push_deferred_preview(
        &self,
    ) -> oneshot::Sender<Result<v1::RenderDesignPreviewResponse, ClientError>> {
        let (tx, rx) = oneshot::channel();
        self.state
            .preview_replies
            .lock()
            .push_back(PreviewReply::Deferred(rx));
        tx
    }

    pub fn push_artifact_bytes(&self, bytes: &[u8]) {
        self.state
            .artifact_replies
            .lock()
            .push_back(Ok(bytes.to_vec()));
    }

    pub fn push_artifact_err(&self, err: ClientError) {
        self.state.artifact_replies.lock().push_back(Err(err));
    }

    pub fn push_png(&self, bytes: &[u8]) {
        self.push_artifact_bytes(bytes);
    }
}

macro_rules! delegate_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for InterceptClient {
            $( fn $method(&self, r: v1::$req) -> Rpc<v1::$resp> {
                self.state.all_calls.lock().push(stringify!($method));
                self.inner.$method(r)
            } )*
            fn docs_index(&self, _req: v1::DocsIndexRequest) -> Rpc<v1::DocsIndexResponse> {
                self.state.all_calls.lock().push("docs_index");
                let rows = self.state.docs.lock().iter().map(|(meta, _)| meta.clone()).collect();
                Box::pin(async move { Ok(v1::DocsIndexResponse { rows, ..Default::default() }) })
            }
            fn docs_read(&self, req: v1::DocsReadRequest) -> Rpc<v1::DocsReadResponse> {
                self.state.all_calls.lock().push("docs_read");
                let found = self.state.docs.lock().iter().find(|(meta, _)| meta.id == req.doc_id).cloned();
                Box::pin(async move {
                    let (meta, body) = found.ok_or_else(|| ClientError::NotFound("doc".into()))?;
                    let content = Some(v1::docs_read_response::Content::Body(body));
                    Ok(v1::DocsReadResponse { meta: Some(meta), content })
                })
            }
            fn sync_events(&self, out: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> { self.inner.sync_events(out) }
            fn render_design_preview(&self, req: v1::RenderDesignPreviewRequest) -> Rpc<v1::RenderDesignPreviewResponse> {
                self.state.all_calls.lock().push("render_design_preview");
                self.state.call_log.lock().push("render_design_preview");
                self.state.preview_reqs.lock().push(req);
                let reply = self.state.preview_replies.lock().pop_front();
                Box::pin(async move {
                    match reply {
                        Some(PreviewReply::Immediate(res)) => res,
                        Some(PreviewReply::Deferred(rx)) => rx
                            .await
                            .unwrap_or_else(|_| Err(ClientError::IncompatibleProtocol("canceled".into()))),
                        None => Err(ClientError::IncompatibleProtocol("no preview".into())),
                    }
                })
            }
            fn fetch_artifact(&self, req: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.state.all_calls.lock().push("fetch_artifact");
                self.state.call_log.lock().push("fetch_artifact");
                let expected = req.expected_sha256.clone();
                self.state.artifact_reqs.lock().push(req);
                let reply = self.state.artifact_replies.lock().pop_front();
                Box::pin(async move {
                    let bytes = reply.unwrap_or_else(|| Err(ClientError::IncompatibleProtocol("no artifact".into())))?;
                    let chunk = v1::ArtifactChunk { offset: 0, total_bytes: bytes.len() as u64, final_chunk: true, sha256: expected, data: bytes };
                    Ok(Box::pin(tokio_stream::iter(vec![Ok(chunk)])) as ArtifactStream)
                })
            }
            fn shutdown(&self) { self.inner.shutdown(); }
        }
    };
}

delegate_client! {
    list_project_records(ListProjectRecordsRequest) -> ListProjectRecordsResponse; list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse; list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    stage_batch(StageBatchRequest) -> Receipt; get_receipt(ReceiptQuery) -> ReceiptLookup; preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt; remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt; steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt; update_stage(UpdateStageRequest) -> Receipt;
    update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt;
    create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
    list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
    list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt;
    pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt;
    open_wave(OpenWaveRequest) -> Receipt; seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
    list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_nodes(ListNodesRequest) -> ListNodesResponse;
    list_edges(ListEdgesRequest) -> ListEdgesResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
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
    list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt; discover_models(DiscoverModelsRequest) -> Receipt;
    set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt; update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt;
    set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy; set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
    approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt; list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt; reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    list_routes(ListRoutesRequest) -> ListRoutesResponse; list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse; list_waiters(ListWaitersRequest) -> ListWaitersResponse;
    list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt; dispatch_branch(DispatchBranchRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt;
    search(SearchRequest) -> SearchResponse; list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt;
    invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
    check_for_update(CheckForUpdateRequest) -> Receipt; stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

pub struct ChatBodyHost {
    pub session: Entity<DesktopSession>,
    pub target: Option<AgentTarget>,
    pub message_key: String,
    pub body: String,
}

impl Render for ChatBodyHost {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let key = self.message_key.clone();
        let body = self.body.clone();
        let target = self.target.clone();
        let el = self.session.update(cx, |s, cx| {
            let target = target.as_ref();
            render_rich_message_body_for_target(s, target, &key, &body, theme::INK, 0.0, None, cx)
        });
        div().size_full().child(el)
    }
}

pub struct AttachmentHost {
    pub session: Entity<DesktopSession>,
    pub target: AgentTarget,
    pub item: v1::TranscriptItem,
    pub item_key: String,
}

impl Render for AttachmentHost {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let target = self.target.clone();
        let item = self.item.clone();
        let item_key = self.item_key.clone();
        let el = self.session.update(cx, |s, cx| {
            render_item_attachments_for_window(s, &target, &item, &item_key, 0.0, None, cx)
                .unwrap_or_else(|| div().into_any_element())
        });
        div().size_full().child(el)
    }
}

pub fn boot(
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

pub fn drive_card(rt: &tokio::runtime::Runtime, cx: &mut VisualTestContext, cache_key: &str) {
    for _ in 0..500 {
        rt.block_on(async { tokio::task::yield_now().await });
        cx.run_until_parked();
        let settled = cx.read(|app| {
            cached_card_status(cache_key, app)
                .is_some_and(|st| !matches!(st, AkDesignCardStatus::Loading { .. }))
        });
        if settled {
            return;
        }
    }
    panic!("akdesign chat card did not settle for key {cache_key}");
}

pub fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

pub fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector);
    let bounds = bounds.unwrap_or_else(|| panic!("{selector} is not on screen"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    draw(cx);
}

/// A preview that passed its checks, with a picture behind `png-1`.
pub fn passed(title: &str) -> v1::RenderDesignPreviewResponse {
    v1::RenderDesignPreviewResponse {
        title: title.to_owned(),
        png_artifact_id: "png-1".to_owned(),
        png_sha256: sha('d'),
        png_byte_len: PNG_4X3.len() as u32,
        width: 4,
        height: 3,
        check_passed: true,
        ..Default::default()
    }
}
