use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound,
    MemoryDeviceStorage, Rpc, StoreSnapshot, connect, v1,
};
use akort_gpui::layout::{LayoutRects, compute_layout};
use akort_gpui::session::{DesktopSession, PrSubTab};
use akort_gpui::views::prs::{
    DiffKind, HunkBodyState, PrBadgeTone, cached_hunk_body_state, can_generate_guide,
    compute_pr_diffstat, default_hunk_quote_range, ensure_hunk_body_fetched,
    fallback_narrative_copy, format_pr_code_quote, format_pr_diffstat, format_thread_quote,
    parse_hunk_diff_lines, pr_header_status_badge, pr_selector_items, render_prs,
    reply_to_pr_thread, reset_prs_fetch_caches_for_tests, resolve_drawer_quote_chip,
    resolve_pr_thread, set_drawer_selection_for_tests, summarize_pr_checks, summarize_pr_threads,
};
use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext,
    Window, div, px, size,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

const TEST_ENV: &str = "env-live-billing";
const TEST_MISSION: &str = "mission-billing";
const TEST_ROOT_AGENT: &str = "agent-billing-root";
const TEST_COORD_THREAD: &str = "thread-billing-root";
const TEST_PR_ID: &str = "pr-billing-77";
const TEST_HEAD_SHA: &str = "a1b2c3d4e5f60718";
const TEST_FILE_TAX_ID: &str = "file-billing-tax";
const TEST_FILE_TEST_ID: &str = "file-billing-test";
const TEST_HUNK_ID: &str = "hunk-billing-tax-0";
const TEST_ARTIFACT_ID: &str = "pr-hunk-00112233445566778899aabb";
const TEST_THREAD_OPEN_ID: &str = "rthread-billing-1";
const TEST_THREAD_RESOLVED_ID: &str = "rthread-billing-2";

const LIVE_TAX_PATCH: &str = "\
@@ -40,4 +40,6 @@ pub fn compute_vat(amount_cents: i64, rate_bps: i64) -> i64 {
     let numerator = amount_cents.saturating_mul(rate_bps);
-    numerator / 10_000
+    let half = 5_000;
+    (numerator + half) / 10_000
 }
";

fn production_prs_source() -> &'static str {
    let source = include_str!("../src/views/prs.rs");
    source.split("#[cfg(test)]").next().unwrap_or(source)
}

fn live_scope() -> DeviceScope {
    DeviceScope {
        environment_id: TEST_ENV.to_owned(),
        principal_id: "owner-live".to_owned(),
        device_id: "desktop-live".to_owned(),
    }
}

fn make_ref(kind: &str, id: &str, revision: u64) -> v1::Ref {
    v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: TEST_ENV.to_owned(),
    }
}

fn layout() -> LayoutRects {
    compute_layout(1440.0, 900.0, false, false)
}

struct PrSurfaceView {
    session: Entity<DesktopSession>,
}

impl Render for PrSurfaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = layout();
        let session = self.session.clone();
        div()
            .size_full()
            .child(session.update(cx, |s, cx| render_prs(s, &layout, cx)))
    }
}

#[derive(Default)]
struct PrInterceptState {
    checks: Vec<v1::PrCheck>,
    threads: Vec<v1::ReviewThread>,
    changes: Vec<v1::ChangedFile>,
    hunks: Vec<v1::Hunk>,
    artifacts: Vec<v1::Artifact>,
    artifact_bodies: BTreeMap<String, Vec<u8>>,
    chunk_bodies: BTreeMap<String, Vec<u8>>,
    checks_calls: usize,
    threads_calls: usize,
    changes_calls: usize,
    hunks_calls: usize,
    artifacts_calls: usize,
    chunks_calls: usize,
    fetch_artifact_requests: Vec<v1::FetchArtifactRequest>,
    reply_requests: Vec<v1::ReplyRequest>,
    resolve_requests: Vec<v1::ResolveThreadRequest>,
    staged_batches: BTreeMap<String, Vec<u8>>,
}

struct PrInterceptClient {
    inner: Arc<dyn AkortClient>,
    state: Arc<Mutex<PrInterceptState>>,
}

impl PrInterceptClient {
    fn new(inner: Arc<dyn AkortClient>) -> Self {
        Self {
            inner,
            state: Arc::new(Mutex::new(PrInterceptState::default())),
        }
    }
}

fn ok_receipt(meta: Option<&v1::CommandMeta>, result: v1::Ref) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta
            .map(|m| m.client_request_id.clone())
            .unwrap_or_default(),
        target: meta.and_then(|m| m.target.clone()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: result.revision,
        committed_at: None,
        result: Some(result),
        issue: None,
    }
}

macro_rules! forward_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for PrInterceptClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn list_pr_checks(&self, request: v1::ListPrChecksRequest) -> Rpc<v1::ListPrChecksResponse> {
                let mut state = self.state.lock();
                state.checks_calls += 1;
                let rows: Vec<v1::PrCheck> = state
                    .checks
                    .iter()
                    .filter(|c| request.pr_id.is_empty() || c.pr_id == request.pr_id)
                    .cloned()
                    .collect();
                Box::pin(async move {
                    Ok(v1::ListPrChecksResponse {
                        rows,
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn list_threads(&self, request: v1::ListThreadsRequest) -> Rpc<v1::ListThreadsResponse> {
                let mut state = self.state.lock();
                state.threads_calls += 1;
                let rows: Vec<v1::ReviewThread> = state
                    .threads
                    .iter()
                    .filter(|t| request.pr_id.is_empty() || t.pr_id == request.pr_id)
                    .cloned()
                    .collect();
                Box::pin(async move {
                    Ok(v1::ListThreadsResponse {
                        rows,
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn list_changes(&self, request: v1::ListChangesRequest) -> Rpc<v1::ListChangesResponse> {
                let mut state = self.state.lock();
                state.changes_calls += 1;
                let rows: Vec<v1::ChangedFile> = state
                    .changes
                    .iter()
                    .filter(|f| request.pr_id.is_empty() || f.pr_id == request.pr_id)
                    .cloned()
                    .collect();
                Box::pin(async move {
                    Ok(v1::ListChangesResponse {
                        rows,
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn list_hunks(&self, request: v1::ListHunksRequest) -> Rpc<v1::ListHunksResponse> {
                let mut state = self.state.lock();
                state.hunks_calls += 1;
                let rows: Vec<v1::Hunk> = state
                    .hunks
                    .iter()
                    .filter(|h| request.file_id.is_empty() || h.file_id == request.file_id)
                    .cloned()
                    .collect();
                Box::pin(async move {
                    Ok(v1::ListHunksResponse {
                        rows,
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn list_artifacts(&self, _request: v1::ListArtifactsRequest) -> Rpc<v1::ListArtifactsResponse> {
                let mut state = self.state.lock();
                state.artifacts_calls += 1;
                let rows = state.artifacts.clone();
                Box::pin(async move {
                    Ok(v1::ListArtifactsResponse {
                        rows,
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn list_chunks(&self, request: v1::ListChunksRequest) -> Rpc<v1::ListChunksResponse> {
                let mut state = self.state.lock();
                state.chunks_calls += 1;
                let source_id = request.source.map(|s| s.id).unwrap_or_default();
                let maybe_bytes = state.chunk_bodies.get(&source_id).cloned();
                Box::pin(async move {
                    let Some(bytes) = maybe_bytes else {
                        return Err(ClientError::NotFound(format!("chunk {source_id}")));
                    };
                    Ok(v1::ListChunksResponse {
                        rows: vec![v1::Chunk {
                            r#ref: Some(make_ref("chunks", &format!("{source_id}/0"), 1)),
                            ordinal: 0,
                            data: bytes,
                            digest: "c".repeat(64),
                        }],
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                let mut state = self.state.lock();
                state.fetch_artifact_requests.push(request.clone());
                let maybe_bytes = state.artifact_bodies.get(&request.artifact_id).cloned();
                let sha = request.expected_sha256.clone();
                Box::pin(async move {
                    let Some(bytes) = maybe_bytes else {
                        return Err(ClientError::NotFound(format!(
                            "artifact {}",
                            request.artifact_id
                        )));
                    };
                    let total = bytes.len() as u64;
                    let chunk = Ok(v1::ArtifactChunk {
                        offset: 0,
                        data: bytes,
                        final_chunk: true,
                        total_bytes: total,
                        sha256: sha,
                    });
                    Ok(Box::pin(tokio_stream::iter(vec![chunk])) as ArtifactStream)
                })
            }

            fn stage_batch(&self, request: v1::StageBatchRequest) -> Rpc<v1::Receipt> {
                let mut state = self.state.lock();
                state
                    .staged_batches
                    .entry(request.batch_id.clone())
                    .or_default()
                    .extend_from_slice(&request.chunk);
                let receipt = ok_receipt(
                    request.meta.as_ref(),
                    make_ref("staged_batch", &request.batch_id, 1),
                );
                Box::pin(async move { Ok(receipt) })
            }

            fn reply(&self, request: v1::ReplyRequest) -> Rpc<v1::Receipt> {
                let mut state = self.state.lock();
                state.reply_requests.push(request.clone());
                if let Some(thread) = state
                    .threads
                    .iter_mut()
                    .find(|t| t.r#ref.as_ref().is_some_and(|r| r.id == request.thread_id))
                {
                    thread.comment_count += 1;
                    if let Some(r) = thread.r#ref.as_mut() {
                        r.revision += 1;
                    }
                }
                let receipt = ok_receipt(
                    request.meta.as_ref(),
                    make_ref("review_thread", &request.thread_id, 2),
                );
                Box::pin(async move { Ok(receipt) })
            }

            fn resolve_thread(&self, request: v1::ResolveThreadRequest) -> Rpc<v1::Receipt> {
                let mut state = self.state.lock();
                state.resolve_requests.push(request.clone());
                if let Some(thread) = state
                    .threads
                    .iter_mut()
                    .find(|t| t.r#ref.as_ref().is_some_and(|r| r.id == request.thread_id))
                {
                    thread.resolved = request.resolved;
                    if let Some(r) = thread.r#ref.as_mut() {
                        r.revision += 1;
                    }
                }
                let receipt = ok_receipt(
                    request.meta.as_ref(),
                    make_ref("review_thread", &request.thread_id, 2),
                );
                Box::pin(async move { Ok(receipt) })
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

forward_client! {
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
    list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    get_receipt(ReceiptQuery) -> ReceiptLookup;
    create_project(CreateProjectRequest) -> Receipt;
    preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt;
    commit_import(CommitImportRequest) -> Receipt;
    cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt;
    send(SendRequest) -> Receipt;
    queue(QueueRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt;
    steer(SteerRequest) -> Receipt;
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
    approve_design(ApproveDesignRequest) -> Receipt;
    revise_design(ReviseDesignRequest) -> Receipt;
    waive_design_gate(WaiveDesignGateRequest) -> Receipt;
    list_prs(ListPrsRequest) -> ListPrsResponse;
    list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    link_pr(LinkPrRequest) -> Receipt;
    unlink_pr(UnlinkPrRequest) -> Receipt;
    watch_pr(WatchPrRequest) -> Receipt;
    generate_guide(GenerateGuideRequest) -> Receipt;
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

fn build_intercept_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    AkortStore,
    Arc<PrInterceptClient>,
    Entity<DesktopSession>,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, intercept) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let intercept = Arc::new(PrInterceptClient::new(connected.client.clone()));
        let store = AkortStore::with_storage(
            intercept.clone(),
            live_scope(),
            Arc::new(MemoryDeviceStorage::new()),
        );
        (store, intercept)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            None,
            "Live",
            TEST_MISSION.to_owned(),
            false,
            cx,
        )
    });
    (rt, store, intercept, session)
}

fn drive_until(
    rt: &tokio::runtime::Runtime,
    vcx: &mut gpui::VisualTestContext,
    pred: impl Fn() -> bool,
) {
    for _ in 0..200 {
        vcx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
        if pred() {
            return;
        }
    }
    panic!("condition did not settle within bounded iterations");
}

fn seed_non_atlas_pr_fixture(state: &mut PrInterceptState) -> (v1::PullRequest, v1::Hunk, String) {
    let digest_hex = "b".repeat(64);
    let pr = v1::PullRequest {
        r#ref: Some(make_ref("prs", TEST_PR_ID, 3)),
        forge_key: "github".to_owned(),
        repo_id: "acme/billing".to_owned(),
        number: 77,
        lane_id: String::new(),
        base: "main".to_owned(),
        branch: "feat/invoice-tax".to_owned(),
        head_sha: TEST_HEAD_SHA.to_owned(),
        checks_ref: Some(make_ref("pr_checks", TEST_PR_ID, 1)),
        unresolved_count: 1,
        queue_state: Some(v1::MergeQueueState::NotQueued as i32),
        gate_ref: None,
        watched: true,
        approved_head_sha: None,
    };
    state.checks = vec![
        v1::PrCheck {
            r#ref: Some(make_ref("pr_checks", "chk-build", 1)),
            pr_id: TEST_PR_ID.to_owned(),
            name: "cargo-build".to_owned(),
            status: Some(v1::CheckStatus::Success as i32),
            head_sha: TEST_HEAD_SHA.to_owned(),
            log_ref: None,
            completed_at: None,
        },
        v1::PrCheck {
            r#ref: Some(make_ref("pr_checks", "chk-clippy", 1)),
            pr_id: TEST_PR_ID.to_owned(),
            name: "cargo-clippy".to_owned(),
            status: Some(v1::CheckStatus::Success as i32),
            head_sha: TEST_HEAD_SHA.to_owned(),
            log_ref: None,
            completed_at: None,
        },
        v1::PrCheck {
            r#ref: Some(make_ref("pr_checks", "chk-tax-round", 1)),
            pr_id: TEST_PR_ID.to_owned(),
            name: "tax_rounding".to_owned(),
            status: Some(v1::CheckStatus::Failure as i32),
            head_sha: TEST_HEAD_SHA.to_owned(),
            log_ref: None,
            completed_at: None,
        },
    ];
    state.threads = vec![
        v1::ReviewThread {
            r#ref: Some(make_ref("review_thread", TEST_THREAD_OPEN_ID, 1)),
            pr_id: TEST_PR_ID.to_owned(),
            quote: Some(v1::CodeQuote {
                repo_id: "acme/billing".to_owned(),
                sha: TEST_HEAD_SHA.to_owned(),
                path: "crates/billing/src/tax.rs".to_owned(),
                start_line: 41,
                end_line: 44,
                excerpt_ref: None,
            }),
            resolved: false,
            comment_count: 2,
            comments_ref: None,
        },
        v1::ReviewThread {
            r#ref: Some(make_ref("review_thread", TEST_THREAD_RESOLVED_ID, 1)),
            pr_id: TEST_PR_ID.to_owned(),
            quote: Some(v1::CodeQuote {
                repo_id: "acme/billing".to_owned(),
                sha: TEST_HEAD_SHA.to_owned(),
                path: "crates/billing/tests/tax.rs".to_owned(),
                start_line: 18,
                end_line: 18,
                excerpt_ref: None,
            }),
            resolved: true,
            comment_count: 1,
            comments_ref: None,
        },
    ];
    state.changes = vec![
        v1::ChangedFile {
            r#ref: Some(make_ref("changed_file", TEST_FILE_TAX_ID, 1)),
            pr_id: TEST_PR_ID.to_owned(),
            path: "crates/billing/src/tax.rs".to_owned(),
            old_path: None,
            change: Some(v1::FileChangeKind::Modified as i32),
            additions: 18,
            deletions: 3,
            hunk_count: 1,
        },
        v1::ChangedFile {
            r#ref: Some(make_ref("changed_file", TEST_FILE_TEST_ID, 1)),
            pr_id: TEST_PR_ID.to_owned(),
            path: "crates/billing/tests/tax.rs".to_owned(),
            old_path: None,
            change: Some(v1::FileChangeKind::Added as i32),
            additions: 12,
            deletions: 1,
            hunk_count: 0,
        },
    ];
    let hunk = v1::Hunk {
        r#ref: Some(make_ref("hunk", TEST_HUNK_ID, 1)),
        file_id: TEST_FILE_TAX_ID.to_owned(),
        ordinal: 0,
        old_start: 40,
        old_lines: 4,
        new_start: 40,
        new_lines: 6,
        body_ref: Some(make_ref("artifacts", TEST_ARTIFACT_ID, 1)),
    };
    state.hunks = vec![hunk.clone()];
    state.artifacts = vec![v1::Artifact {
        r#ref: Some(make_ref("artifacts", TEST_ARTIFACT_ID, 1)),
        source_revision: format!("crates/billing/src/tax.rs@{TEST_HEAD_SHA}#0"),
        digest: format!("sha256:{digest_hex}"),
        media_type: "text/x-diff".to_owned(),
        size_bytes: LIVE_TAX_PATCH.len() as u64,
        author_id: "host".to_owned(),
    }];
    state.artifact_bodies.insert(
        TEST_ARTIFACT_ID.to_owned(),
        LIVE_TAX_PATCH.as_bytes().to_vec(),
    );
    (pr, hunk, digest_hex)
}

#[test]
fn prs_view_contains_zero_atlas_fixtures_in_production_code() {
    let prod = production_prs_source();
    let forbidden = [
        "shadow::atlas",
        "MAP_DIFF_LINES",
        "CourierMap",
        "CHECK_REPLAY_KEEPS_MARKER",
        "replay_keeps_marker",
        "HEAD_248",
        "PR_248",
        "PR_193",
        "PR_251",
        "src/delivery/map.rs",
        "tests/replay.rs",
        "ios/CourierMap.swift",
        "feat/live-map",
        "Route replay",
        "4 files · +84",
        "map_view.rs",
        "#248",
    ];
    let found: Vec<&str> = forbidden
        .into_iter()
        .filter(|needle| prod.contains(needle))
        .collect();
    assert!(
        found.is_empty(),
        "production views/prs.rs must contain zero Atlas fixture strings, found: {found:?}"
    );
}

#[test]
fn prs_helpers_never_synthesize_atlas_entries_even_when_shadow_flag_true() {
    let empty = StoreSnapshot::default();
    assert!(pr_selector_items(&empty, false).is_empty());
    assert!(pr_selector_items(&empty, true).is_empty());
    assert_eq!(can_generate_guide(None, false), None);
    assert_eq!(can_generate_guide(None, true), None);
    for is_shadow in [false, true] {
        let copy = fallback_narrative_copy(is_shadow);
        assert!(!copy.contains("CourierMap"));
        assert!(!copy.contains("GPS"));
        assert!(!copy.contains("Route replay"));
        assert!(copy.contains("No review guide generated yet"));
    }
}

#[gpui::test]
fn empty_store_renders_all_pr_subtabs_and_drawer_cleanly_with_zero_rpcs(cx: &mut TestAppContext) {
    reset_prs_fetch_caches_for_tests();
    let (rt, _store, intercept, session) = build_intercept_session(cx);
    let (_window, vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| PrSurfaceView { session }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));

    for tab in [
        PrSubTab::Overview,
        PrSubTab::Checks,
        PrSubTab::Threads,
        PrSubTab::Changes,
        PrSubTab::Guide,
    ] {
        session.update(&mut vcx, |s, cx| {
            s.pr_sub_tab = tab;
            s.pr_diff_open = tab == PrSubTab::Changes;
            cx.notify();
        });
        vcx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }

    let state = intercept.state.lock();
    assert_eq!(
        state.checks_calls, 0,
        "empty store must not fire PR check RPCs"
    );
    assert_eq!(
        state.threads_calls, 0,
        "empty store must not fire PR thread RPCs"
    );
    assert_eq!(
        state.changes_calls, 0,
        "empty store must not fire PR change RPCs"
    );
    assert_eq!(
        state.hunks_calls, 0,
        "empty store must not fire PR hunk RPCs"
    );
    assert!(
        state.fetch_artifact_requests.is_empty(),
        "empty store must not fetch hunk artifacts"
    );

    let empty_diffstat = compute_pr_diffstat(&[]);
    assert_eq!(format_pr_diffstat(&empty_diffstat), "0 files · +0 −0");
    let empty_checks = summarize_pr_checks(&[]);
    assert_eq!(empty_checks.total, 0);
    let empty_threads = summarize_pr_threads(&[]);
    assert_eq!(empty_threads.total, 0);
    assert_eq!(
        pr_header_status_badge(None, &[], None),
        ("No PR selected".to_owned(), PrBadgeTone::Neutral)
    );
    reset_prs_fetch_caches_for_tests();
}

#[gpui::test]
fn live_non_atlas_pr_loads_collections_hunk_artifact_and_quotes_without_rpc_spam(
    cx: &mut TestAppContext,
) {
    reset_prs_fetch_caches_for_tests();
    let (rt, store, intercept, session) = build_intercept_session(cx);
    let (pr, hunk, expected_digest) = {
        let mut st = intercept.state.lock();
        seed_non_atlas_pr_fixture(&mut st)
    };

    session.update(cx, |s, cx| {
        let mut snap = (*s.snapshot).clone();
        snap.environment_id = TEST_ENV.to_owned();
        snap.prs = Arc::new(BTreeMap::from([(TEST_PR_ID.to_owned(), pr.clone())]));
        s.snapshot = Arc::new(snap);
        s.selected_pr_id = TEST_PR_ID.to_owned();
        s.pr_sub_tab = PrSubTab::Changes;
        s.pr_diff_open = true;
        cx.notify();
    });

    let (_window, vcx) = cx.add_window_view({
        let session = session.clone();
        move |_, _| PrSurfaceView { session }
    });
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));

    drive_until(&rt, &mut vcx, || {
        let snap = store.snapshot();
        !snap.pr_checks(TEST_PR_ID).is_empty()
            && !snap.pr_threads(TEST_PR_ID).is_empty()
            && !snap.pr_changes(TEST_PR_ID).is_empty()
    });

    // Fold live store collections onto the session snapshot and let the drawer fetch hunks + artifact body.
    session.update(&mut vcx, |s, cx| {
        let mut snap = (*store.snapshot()).clone();
        snap.environment_id = TEST_ENV.to_owned();
        snap.prs = Arc::new(BTreeMap::from([(TEST_PR_ID.to_owned(), pr.clone())]));
        s.snapshot = Arc::new(snap);
        cx.notify();
    });

    drive_until(&rt, &mut vcx, || {
        !store.snapshot().pr_hunks(TEST_FILE_TAX_ID).is_empty()
    });

    session.update(&mut vcx, |s, cx| {
        let mut snap = (*store.snapshot()).clone();
        snap.environment_id = TEST_ENV.to_owned();
        snap.prs = Arc::new(BTreeMap::from([(TEST_PR_ID.to_owned(), pr.clone())]));
        s.snapshot = Arc::new(snap);
        cx.notify();
    });

    drive_until(&rt, &mut vcx, || {
        matches!(
            cached_hunk_body_state(TEST_ENV, &hunk),
            Some(HunkBodyState::Ready(_))
        )
    });

    // Simulate multiple unrelated snapshot revision ticks and tab switches: must NOT spam RPCs.
    for (rev_bump, tab) in [
        (10u64, PrSubTab::Overview),
        (11, PrSubTab::Checks),
        (12, PrSubTab::Threads),
        (13, PrSubTab::Changes),
        (14, PrSubTab::Guide),
        (15, PrSubTab::Changes),
    ] {
        session.update(&mut vcx, |s, cx| {
            let mut snap = (*s.snapshot).clone();
            snap.revision = snap.revision.saturating_add(rev_bump);
            s.snapshot = Arc::new(snap);
            s.pr_sub_tab = tab;
            s.pr_diff_open = tab == PrSubTab::Changes;
            cx.notify();
        });
        vcx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }

    {
        let st = intercept.state.lock();
        assert_eq!(
            st.checks_calls, 1,
            "checks must stay single-flight without tick spam"
        );
        assert_eq!(
            st.threads_calls, 1,
            "threads must stay single-flight without tick spam"
        );
        assert_eq!(
            st.changes_calls, 1,
            "changes must stay single-flight without tick spam"
        );
        assert_eq!(
            st.hunks_calls, 1,
            "hunks must stay single-flight without tick spam"
        );
        assert_eq!(
            st.fetch_artifact_requests.len(),
            1,
            "hunk artifact fetch must stay single-flight and cached"
        );
        assert_eq!(st.fetch_artifact_requests[0].artifact_id, TEST_ARTIFACT_ID);
        assert_eq!(
            st.fetch_artifact_requests[0].expected_sha256,
            expected_digest
        );
    }

    session.read_with(&vcx, |s, _| {
        let checks = s.pr_checks(TEST_PR_ID);
        let threads = s.pr_threads(TEST_PR_ID);
        let changes = s.pr_changes(TEST_PR_ID);
        let hunks = s.pr_hunks(TEST_FILE_TAX_ID);

        let check_summary = summarize_pr_checks(&checks);
        assert_eq!(check_summary.total, 3);
        assert_eq!(check_summary.passed, 2);
        assert_eq!(check_summary.failed, 1);
        assert_eq!(check_summary.failed_names, vec!["tax_rounding".to_owned()]);
        assert_eq!(
            pr_header_status_badge(Some(&pr), &checks, None),
            ("1 check failing".to_owned(), PrBadgeTone::Failed)
        );

        let thread_summary = summarize_pr_threads(&threads);
        assert_eq!(thread_summary.total, 2);
        assert_eq!(thread_summary.open, 1);
        assert_eq!(thread_summary.resolved, 1);

        let diffstat = compute_pr_diffstat(&changes);
        assert_eq!(diffstat.file_count, 2);
        assert_eq!(diffstat.additions, 30);
        assert_eq!(diffstat.deletions, 4);
        assert_eq!(format_pr_diffstat(&diffstat), "2 files · +30 −4");

        let body = match cached_hunk_body_state(TEST_ENV, hunks[0]) {
            Some(HunkBodyState::Ready(body)) => body,
            other => panic!("expected Ready hunk body, got {other:?}"),
        };
        let parsed = parse_hunk_diff_lines(hunks[0], &body);
        assert_eq!(parsed.len(), 5);
        assert_eq!(parsed[1].kind, DiffKind::Removed);
        assert_eq!(parsed[2].kind, DiffKind::Added);
        assert_eq!(parsed[2].new_line, Some(41));
        assert_eq!(parsed[3].kind, DiffKind::Added);
        assert_eq!(parsed[3].new_line, Some(42));
        assert_eq!(default_hunk_quote_range(hunks[0], &parsed), (41, 42));

        let drawer_quote = resolve_drawer_quote_chip(
            TEST_ENV,
            TEST_PR_ID,
            changes[0],
            Some(hunks[0]),
            &parsed,
            TEST_HEAD_SHA,
        )
        .expect("live drawer quote");
        assert_eq!(
            drawer_quote.2,
            format!("[quote crates/billing/src/tax.rs:41-42 @ {TEST_HEAD_SHA}]")
        );

        set_drawer_selection_for_tests(
            TEST_ENV,
            TEST_PR_ID,
            Some(TEST_FILE_TAX_ID.to_owned()),
            Some(TEST_HUNK_ID.to_owned()),
            Some((42, 43)),
        );
        let custom_quote = resolve_drawer_quote_chip(
            TEST_ENV,
            TEST_PR_ID,
            changes[0],
            Some(hunks[0]),
            &parsed,
            TEST_HEAD_SHA,
        )
        .expect("custom line selection quote");
        assert_eq!(
            custom_quote.2,
            format!("[quote crates/billing/src/tax.rs:42-43 @ {TEST_HEAD_SHA}]")
        );
    });

    reset_prs_fetch_caches_for_tests();
}

#[gpui::test]
fn hunk_body_fetch_handles_chunk_fallback_and_missing_body_cleanly(cx: &mut TestAppContext) {
    reset_prs_fetch_caches_for_tests();
    let (rt, _store, intercept, session) = build_intercept_session(cx);
    session.update(cx, |s, _| {
        let mut snap = (*s.snapshot).clone();
        snap.environment_id = TEST_ENV.to_owned();
        s.snapshot = Arc::new(snap);
    });

    let inline_missing = v1::Hunk {
        r#ref: Some(make_ref("hunk", "hunk-no-body", 1)),
        file_id: TEST_FILE_TAX_ID.to_owned(),
        ordinal: 0,
        old_start: 10,
        old_lines: 2,
        new_start: 10,
        new_lines: 3,
        body_ref: None,
    };
    let missing_state =
        session.update(cx, |s, cx| ensure_hunk_body_fetched(s, &inline_missing, cx));
    assert!(matches!(missing_state, HunkBodyState::Unavailable(_)));
    assert_eq!(intercept.state.lock().artifacts_calls, 0);

    let chunk_patch = "@@ -5,1 +5,2 @@\n keep()\n+added()\n";
    intercept
        .state
        .lock()
        .chunk_bodies
        .insert("chunk-src-99".to_owned(), chunk_patch.as_bytes().to_vec());
    let chunk_hunk = v1::Hunk {
        r#ref: Some(make_ref("hunk", "hunk-chunk-99", 1)),
        file_id: TEST_FILE_TAX_ID.to_owned(),
        ordinal: 1,
        old_start: 5,
        old_lines: 1,
        new_start: 5,
        new_lines: 2,
        body_ref: Some(make_ref("chunks", "chunk-src-99", 1)),
    };
    let initial = session.update(cx, |s, cx| ensure_hunk_body_fetched(s, &chunk_hunk, cx));
    assert_eq!(initial, HunkBodyState::Loading);

    for _ in 0..100 {
        cx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        cx.run_until_parked();
        if matches!(
            cached_hunk_body_state(TEST_ENV, &chunk_hunk),
            Some(HunkBodyState::Ready(_))
        ) {
            break;
        }
    }
    assert_eq!(
        cached_hunk_body_state(TEST_ENV, &chunk_hunk),
        Some(HunkBodyState::Ready(chunk_patch.to_owned()))
    );
    assert_eq!(intercept.state.lock().chunks_calls, 1);
    reset_prs_fetch_caches_for_tests();
}

#[gpui::test]
fn real_thread_reply_resolve_and_file_line_quote_injection(cx: &mut TestAppContext) {
    reset_prs_fetch_caches_for_tests();
    let (rt, _store, intercept, session) = build_intercept_session(cx);
    let (pr, _hunk, _digest) = {
        let mut st = intercept.state.lock();
        seed_non_atlas_pr_fixture(&mut st)
    };
    let open_thread = intercept.state.lock().threads[0].clone();

    session.update(cx, |s, _| {
        let mut snap = (*s.snapshot).clone();
        snap.environment_id = TEST_ENV.to_owned();
        snap.missions = Arc::new(BTreeMap::from([(
            TEST_MISSION.to_owned(),
            v1::Mission {
                r#ref: Some(make_ref("missions", TEST_MISSION, 1)),
                root_id: TEST_ROOT_AGENT.to_owned(),
                ..Default::default()
            },
        )]));
        snap.agents = Arc::new(BTreeMap::from([(
            TEST_ROOT_AGENT.to_owned(),
            v1::Agent {
                r#ref: Some(make_ref("agents", TEST_ROOT_AGENT, 1)),
                thread_id: TEST_COORD_THREAD.to_owned(),
                ..Default::default()
            },
        )]));
        snap.prs = Arc::new(BTreeMap::from([(TEST_PR_ID.to_owned(), pr)]));
        s.snapshot = Arc::new(snap);
        s.selected_pr_id = TEST_PR_ID.to_owned();
    });

    // 1. Real Reply command stages body and submits Command::Reply with real thread + head_sha.
    session.update(cx, |s, cx| {
        reply_to_pr_thread(
            s,
            &open_thread,
            TEST_HEAD_SHA,
            "Confirmed half-up rounding in compute_vat.".to_owned(),
            cx,
        );
    });
    for _ in 0..150 {
        cx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        cx.run_until_parked();
        if !intercept.state.lock().reply_requests.is_empty() {
            break;
        }
    }
    {
        let st = intercept.state.lock();
        assert_eq!(st.reply_requests.len(), 1);
        let req = &st.reply_requests[0];
        assert_eq!(req.thread_id, TEST_THREAD_OPEN_ID);
        assert_eq!(req.head_sha, TEST_HEAD_SHA);
        let batch_id = req
            .message_ref
            .as_ref()
            .expect("staged reply message_ref")
            .id
            .as_str();
        assert_eq!(
            st.staged_batches.get(batch_id).map(Vec::as_slice),
            Some(b"Confirmed half-up rounding in compute_vat.".as_slice())
        );
    }

    // 2. Real ResolveThread command submits resolved=true and refreshes PR threads.
    let threads_before = intercept.state.lock().threads_calls;
    session.update(cx, |s, cx| {
        resolve_pr_thread(s, &open_thread, true, cx);
    });
    for _ in 0..150 {
        cx.run_until_parked();
        rt.block_on(tokio::task::yield_now());
        cx.run_until_parked();
        let st = intercept.state.lock();
        if !st.resolve_requests.is_empty() && st.threads_calls > threads_before {
            break;
        }
    }
    {
        let st = intercept.state.lock();
        assert_eq!(st.resolve_requests.len(), 1);
        assert_eq!(st.resolve_requests[0].thread_id, TEST_THREAD_OPEN_ID);
        assert!(st.resolve_requests[0].resolved);
        assert!(
            st.threads_calls > threads_before,
            "resolving a review thread must trigger a live refresh"
        );
    }

    // 3. Real file:line quote from live ReviewThread appends non-Atlas quote to mission composer draft.
    let thread_quote = format_thread_quote(&open_thread, TEST_HEAD_SHA).expect("thread quote");
    assert_eq!(
        thread_quote,
        format!("[quote crates/billing/src/tax.rs:41-44 @ {TEST_HEAD_SHA}]")
    );
    assert_eq!(
        format_pr_code_quote("crates/billing/src/tax.rs", 42, 42, TEST_HEAD_SHA).as_deref(),
        Some(format!("[quote crates/billing/src/tax.rs:42 @ {TEST_HEAD_SHA}]").as_str())
    );
    session.update(cx, |s, cx| {
        s.append_quote_for_mission(TEST_MISSION, &thread_quote, cx);
    });
    session.read_with(cx, |s, _| {
        assert!(s.composer_draft.contains("crates/billing/src/tax.rs:41-44"));
        assert!(!s.composer_draft.contains("src/delivery/map.rs"));
    });

    reset_prs_fetch_caches_for_tests();
}
