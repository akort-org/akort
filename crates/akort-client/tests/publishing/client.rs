//! A client whose event stream delivers exactly what a test scripts, all of it ready at once.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use akort_client::v1::client_frame::Frame as Sent;
use akort_client::v1::server_frame::Frame;
use akort_client::{AkortClient, ClientError, Inbound, Rpc, v1};
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};

use crate::common::within;

#[derive(Default)]
struct Script {
    ready: VecDeque<v1::ServerFrame>,
    has_ended: bool,
    reader: Option<Waker>,
}

struct ScriptedStream(Arc<Mutex<Script>>);

impl Stream for ScriptedStream {
    type Item = Result<v1::ServerFrame, ClientError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut script = self.0.lock();
        match script.ready.pop_front() {
            Some(frame) => Poll::Ready(Some(Ok(frame))),
            None if script.has_ended => Poll::Ready(None),
            None => {
                script.reader = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

pub struct ScriptedClient {
    base: Arc<dyn AkortClient>,
    script: Mutex<Arc<Mutex<Script>>>,
    sent: watch::Sender<Vec<Sent>>,
}

impl ScriptedClient {
    pub fn new(base: Arc<dyn AkortClient>) -> Arc<Self> {
        Arc::new(Self {
            base,
            script: Mutex::default(),
            sent: watch::Sender::new(Vec::new()),
        })
    }

    fn change(&self, change: impl FnOnce(&mut Script)) {
        let reader = {
            let script = self.script.lock().clone();
            let mut script = script.lock();
            change(&mut script);
            script.reader.take()
        };
        if let Some(reader) = reader {
            reader.wake();
        }
    }

    /// Makes `frames` ready together.
    pub fn deliver(&self, frames: impl IntoIterator<Item = Frame>) {
        self.change(|script| {
            let frames = frames
                .into_iter()
                .map(|frame| v1::ServerFrame { frame: Some(frame) });
            script.ready.extend(frames);
        });
    }

    /// Makes `frames` ready together with the end of the stream.
    pub fn deliver_and_end(&self, frames: impl IntoIterator<Item = Frame>) {
        self.change(|script| {
            let frames = frames
                .into_iter()
                .map(|frame| v1::ServerFrame { frame: Some(frame) });
            script.ready.extend(frames);
            script.has_ended = true;
        });
    }

    /// Waits until the store has sent a frame that `pick` accepts.
    pub async fn wait_sent<T>(&self, pick: impl Fn(&Sent) -> Option<T>) -> T {
        let mut sent = self.sent.subscribe();
        let frames = within(sent.wait_for(|frames| frames.iter().any(|f| pick(f).is_some())))
            .await
            .expect("the client outlives the test");
        frames.iter().find_map(&pick).expect("just matched")
    }
}

macro_rules! forward {
    ($( $m:ident ( $req:ident ) -> $resp:ident ; )*) => {
        $( fn $m(&self, r: v1::$req) -> Rpc<v1::$resp> { self.base.$m(r) } )*
    };
}

impl AkortClient for ScriptedClient {
    forward! {
        list_missions(ListMissionsRequest)->ListMissionsResponse; list_subtree(ListSubtreeRequest)->ListSubtreeResponse;
        list_transcript(ListTranscriptRequest)->ListTranscriptResponse; stage_batch(StageBatchRequest)->Receipt; send(SendRequest)->Receipt;
        list_projects(ListProjectsRequest)->ListProjectsResponse; list_imports(ListImportsRequest)->ListImportsResponse;
        list_import_items(ListImportItemsRequest)->ListImportItemsResponse; list_waves(ListWavesRequest)->ListWavesResponse; list_markers(ListMarkersRequest)->ListMarkersResponse;
        list_queue(ListQueueRequest)->ListQueueResponse; list_stages(ListStagesRequest)->ListStagesResponse; list_checks(ListChecksRequest)->ListChecksResponse;
        list_todos(ListTodosRequest)->ListTodosResponse; list_requests(ListRequestsRequest)->ListRequestsResponse; list_blockers(ListBlockersRequest)->ListBlockersResponse;
        list_artifacts(ListArtifactsRequest)->ListArtifactsResponse; list_chunks(ListChunksRequest)->ListChunksResponse;
        list_thread_read_grants(ListThreadReadGrantsRequest)->ListThreadReadGrantsResponse; get_receipt(ReceiptQuery)->ReceiptLookup; create_project(CreateProjectRequest)->Receipt;
        preview_import(PreviewImportRequest)->Receipt; stage_import(StageImportRequest)->Receipt; commit_import(CommitImportRequest)->Receipt;
        cancel_import(CancelImportRequest)->Receipt; remove_import(RemoveImportRequest)->Receipt; create_mission(CreateMissionRequest)->Receipt;
        archive_mission(ArchiveMissionRequest)->Receipt; queue(QueueRequest)->Receipt; edit_queue(EditQueueRequest)->Receipt; steer(SteerRequest)->Receipt;
        answer_request(AnswerRequestRequest)->Receipt; update_stage(UpdateStageRequest)->Receipt; update_todo(UpdateTodoRequest)->Receipt; ask_parent(AskParentRequest)->Receipt;
        escalate(EscalateRequest)->Receipt; set_permissions(SetPermissionsRequest)->Receipt; create_thread_read_grant(CreateThreadReadGrantRequest)->Receipt;
        revoke_thread_read_grant(RevokeThreadReadGrantRequest)->Receipt; list_ancestors(ListAncestorsRequest)->ListAncestorsResponse;
        list_folded_milestones(ListFoldedMilestonesRequest)->ListFoldedMilestonesResponse; list_wave_members(ListWaveMembersRequest)->ListWaveMembersResponse;
        list_watchers(ListWatchersRequest)->ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest)->ListWatcherRunsResponse;
        list_processes(ListProcessesRequest)->ListProcessesResponse; list_logs(ListLogsRequest)->ListLogsResponse; spawn(SpawnRequest)->Receipt;
        stop_agent(StopAgentRequest)->Receipt; stop_subtree(StopSubtreeRequest)->Receipt; stop_all(StopAllRequest)->Receipt; resume_agent(ResumeAgentRequest)->Receipt;
        restart_agent(RestartAgentRequest)->Receipt; pause_tree(PauseTreeRequest)->Receipt; resume_tree(ResumeTreeRequest)->Receipt; set_watcher(SetWatcherRequest)->Receipt;
        kill_process(KillProcessRequest)->Receipt; open_wave(OpenWaveRequest)->Receipt; seal_wave(SealWaveRequest)->Receipt;
        notify_watcher_parent(NotifyWatcherParentRequest)->Receipt; list_recovery_batches(ListRecoveryBatchesRequest)->ListRecoveryBatchesResponse;
        list_recovery_leads(ListRecoveryLeadsRequest)->ListRecoveryLeadsResponse; resume_all(ResumeAllRequest)->ResumeAllResponse;
        list_recovery_outcomes(ListRecoveryOutcomesRequest)->ResumeAllResponse; list_nodes(ListNodesRequest)->ListNodesResponse; list_edges(ListEdgesRequest)->ListEdgesResponse;
        list_delta(ListDeltaRequest)->ListDeltaResponse; list_findings(ListFindingsRequest)->ListFindingsResponse; list_milestones(ListMilestonesRequest)->ListMilestonesResponse;
        list_milestone_range(ListMilestoneRangeRequest)->ListMilestoneRangeResponse; list_file_locks(ListFileLocksRequest)->ListFileLocksResponse;
        list_contracts(ListContractsRequest)->ListContractsResponse; list_landing_stages(ListLandingStagesRequest)->ListLandingStagesResponse; get_lane_gate(Target)->LaneGate;
        lane_inspect(Target)->LaneInspection; get_scope(Target)->LeadScope; check_scope_criteria(Target)->ScopeCriteriaReport; edit_node(EditNodeRequest)->Receipt;
        review_delta(ReviewDeltaRequest)->Receipt; run_ready(RunReadyRequest)->Receipt; grant_files(GrantFilesRequest)->Receipt; release_files(ReleaseFilesRequest)->Receipt;
        publish_contract(PublishContractRequest)->Receipt; plan_verify_lane(PlanVerifyLaneRequest)->Receipt; review_submit(ReviewSubmitRequest)->Receipt;
        triage_finding(TriageFindingRequest)->Receipt; update_finding(UpdateFindingRequest)->Receipt; mark_done(MarkDoneRequest)->Receipt; land_lane(LandLaneRequest)->Receipt;
        retry_landing(RetryLandingRequest)->Receipt; compact_plan(CompactPlanRequest)->Receipt; update_scope(UpdateScopeRequest)->Receipt; adopt_agent(AdoptAgentRequest)->Receipt;
        attach_design(AttachDesignRequest)->Receipt; get_design_gate(Target)->DesignGate; approve_design(ApproveDesignRequest)->Receipt;
        revise_design(ReviseDesignRequest)->Receipt; waive_design_gate(WaiveDesignGateRequest)->Receipt; list_prs(ListPrsRequest)->ListPrsResponse;
        list_pr_checks(ListPrChecksRequest)->ListPrChecksResponse; list_review_guide(ListReviewGuideRequest)->ListReviewGuideResponse;
        list_threads(ListThreadsRequest)->ListThreadsResponse; list_changes(ListChangesRequest)->ListChangesResponse; list_hunks(ListHunksRequest)->ListHunksResponse;
        link_pr(LinkPrRequest)->Receipt; unlink_pr(UnlinkPrRequest)->Receipt; watch_pr(WatchPrRequest)->Receipt; generate_guide(GenerateGuideRequest)->Receipt;
        reply(ReplyRequest)->Receipt; resolve_thread(ResolveThreadRequest)->Receipt; approve_pr(ApprovePrRequest)->Receipt; withdraw_merge(WithdrawMergeRequest)->Receipt;
        list_harnesses(ListHarnessesRequest)->ListHarnessesResponse; list_models(ListModelsRequest)->ListModelsResponse; list_pools(ListPoolsRequest)->ListPoolsResponse;
        list_accounts(ListAccountsRequest)->ListAccountsResponse; list_pins(ListPinsRequest)->ListPinsResponse; list_quotas(ListQuotasRequest)->ListQuotasResponse;
        list_usage(ListUsageRequest)->ListUsageResponse; get_mission_roi_summary(Target)->MissionRoiSummary; list_capabilities(ListCapabilitiesRequest)->ListCapabilitiesResponse;
        list_policies(ListPoliciesRequest)->ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest)->ListFallbackEntriesResponse;
        list_route_history(ListRouteHistoryRequest)->ListRouteHistoryResponse; list_roles(ListRolesRequest)->ListRolesResponse;
        list_mcp_servers(ListMcpServersRequest)->ListMcpServersResponse; register_harness(RegisterHarnessRequest)->Receipt; discover_models(DiscoverModelsRequest)->Receipt;
        connect_account(ConnectAccountRequest)->Receipt; set_fallback_policy(SetFallbackPolicyRequest)->Receipt; failback(FailbackRequest)->Receipt;
        update_role(UpdateRoleRequest)->Receipt; set_mcp_server(SetMcpServerRequest)->Receipt; set_account_status(SetAccountStatusRequest)->Receipt;
        set_agent_route(SetAgentRouteRequest)->Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest)->ModelApprovalPolicy;
        set_model_approval_policy(SetModelApprovalPolicyRequest)->Receipt; approve_model(ApproveModelRequest)->Receipt; deny_model(DenyModelRequest)->Receipt;
        list_account_sources(ListAccountSourcesRequest)->ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest)->Receipt;
        update_account_source(UpdateAccountSourceRequest)->Receipt; remove_account_source(RemoveAccountSourceRequest)->Receipt;
        reorder_account_sources(ReorderAccountSourcesRequest)->Receipt; list_environments(ListEnvironmentsRequest)->ListEnvironmentsResponse;
        list_routes(ListRoutesRequest)->ListRoutesResponse; list_devices(ListDevicesRequest)->ListDevicesResponse; list_leases(ListLeasesRequest)->ListLeasesResponse;
        list_waiters(ListWaitersRequest)->ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest)->ListHostReceiptsResponse;
        list_handoffs(ListHandoffsRequest)->ListHandoffsResponse; begin_pairing(BeginPairingRequest)->Receipt; pair_device(PairDeviceRequest)->Receipt;
        revoke_device(RevokeDeviceRequest)->Receipt; link_environment(LinkEnvironmentRequest)->Receipt; unlink_environment(UnlinkEnvironmentRequest)->Receipt;
        dispatch_branch(DispatchBranchRequest)->Receipt; handoff_mission(HandoffMissionRequest)->Receipt; prepare_transfer(PrepareTransferRequest)->Receipt;
        deliver_peer_message(DeliverPeerMessageRequest)->Receipt; acquire_lease(AcquireLeaseRequest)->Receipt; release_lease(ReleaseLeaseRequest)->Receipt;
        cancel_wait(CancelWaitRequest)->Receipt; force_release(ForceReleaseRequest)->Receipt; declare_resource(DeclareResourceRequest)->Receipt;
        search(SearchRequest)->SearchResponse; list_tab_bindings(ListTabBindingsRequest)->ListTabBindingsResponse; bind_tab(BindTabRequest)->Receipt;
        unbind_tab(UnbindTabRequest)->Receipt; invoke_browser_tool(BrowserToolRequest)->BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest)->MintBridgeTokenResponse;
        revoke_bridge_token(RevokeBridgeTokenRequest)->Receipt; get_update_status(GetUpdateStatusRequest)->UpdateStatus; check_for_update(CheckForUpdateRequest)->Receipt;
        stage_update(StageUpdateRequest)->Receipt; apply_update(ApplyUpdateRequest)->Receipt; cancel_update(CancelUpdateRequest)->Receipt;
        set_update_policy(SetUpdatePolicyRequest)->Receipt; upsert_project(UpsertProjectRequest)->Receipt; update_project(UpdateProjectRequest)->Receipt;
        get_project_favicon(GetProjectFaviconRequest)->GetProjectFaviconResponse; get_project(GetProjectRequest)->GetProjectResponse;
        list_project_records(ListProjectRecordsRequest)->ListProjectRecordsResponse;
    }

    fn sync_events(&self, mut outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
        let script = Arc::<Mutex<Script>>::default();
        *self.script.lock() = script.clone();
        let sent = self.sent.clone();
        Box::pin(async move {
            tokio::spawn(async move {
                while let Some(frame) = outbound.next().await {
                    sent.send_modify(|frames| frames.extend(frame.frame));
                }
            });
            Ok(Box::pin(ScriptedStream(script)) as Inbound)
        })
    }
}
