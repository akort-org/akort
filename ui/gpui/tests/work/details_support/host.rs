//! The shadow host behind a client whose Details lists and lease commands a test can script.

use std::sync::Arc;

use akort_client::{AkortClient, ArtifactStream, ClientError, Inbound, Rpc, v1};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::receipts::echoed;

type Answer<Req, Resp> = Box<dyn Fn(Req) -> Rpc<Resp> + Send + Sync>;

/// One RPC: every request it got, and its scripted answer. Unscripted, the shadow host answers.
pub struct Script<Req, Resp> {
    calls: Mutex<Vec<Req>>,
    answer: Mutex<Option<Answer<Req, Resp>>>,
}

impl<Req, Resp> Default for Script<Req, Resp> {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            answer: Mutex::default(),
        }
    }
}

impl<Req: Clone + 'static, Resp: Clone + Send + Sync + 'static> Script<Req, Resp> {
    pub fn with(&self, answer: impl Fn(Req) -> Rpc<Resp> + Send + Sync + 'static) {
        *self.answer.lock() = Some(Box::new(answer));
    }

    pub fn reply(&self, response: Resp) {
        self.with(move |_| {
            let response = response.clone();
            Box::pin(async move { Ok(response) })
        });
    }

    pub fn fail(&self, message: &'static str) {
        self.with(move |_| Box::pin(async move { Err(ClientError::Transport(message.into())) }));
    }

    pub fn calls(&self) -> Vec<Req> {
        self.calls.lock().clone()
    }

    fn call(&self, request: Req, host: impl FnOnce(Req) -> Rpc<Resp>) -> Rpc<Resp> {
        self.calls.lock().push(request.clone());
        match &*self.answer.lock() {
            Some(answer) => answer(request),
            None => host(request),
        }
    }
}

/// A request that the host answers with a receipt.
pub trait CommandRequest {
    fn into_meta(self) -> Option<v1::CommandMeta>;
}

macro_rules! command_requests {
    ($( $req:ident )*) => {
        $(
            impl CommandRequest for v1::$req {
                fn into_meta(self) -> Option<v1::CommandMeta> {
                    self.meta
                }
            }
        )*
    };
}
command_requests! { ForceReleaseRequest GrantFilesRequest ReleaseFilesRequest UpdateStageRequest SetWatcherRequest }

impl<Req: CommandRequest + Clone + 'static> Script<Req, v1::Receipt> {
    /// Answers every request with `receipt` under that request's id.
    pub fn settle(&self, receipt: v1::Receipt) {
        self.with(move |request| {
            let receipt = echoed(request.into_meta(), receipt.clone());
            Box::pin(async move { Ok(receipt) })
        });
    }
}

pub struct ScriptedClient {
    pub inner: Arc<dyn AkortClient>,
    pub host: Arc<Host>,
}

macro_rules! scripted_client {
    (
        scripted { $( $script:ident ( $sreq:ident ) -> $sresp:ident ; )* }
        passed { $( $method:ident ( $req:ident ) -> $resp:ident ; )* }
    ) => {
        #[derive(Default)]
        pub struct Host {
            $( pub $script: Script<v1::$sreq, v1::$sresp>, )*
        }

        impl AkortClient for ScriptedClient {
            $(
                fn $script(&self, request: v1::$sreq) -> Rpc<v1::$sresp> {
                    self.host.$script.call(request, |request| self.inner.$script(request))
                }
            )*
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.inner.fetch_artifact(request)
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

scripted_client! {
    scripted {
        list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
        list_contracts(ListContractsRequest) -> ListContractsResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse; force_release(ForceReleaseRequest) -> Receipt;
        list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; grant_files(GrantFilesRequest) -> Receipt; release_files(ReleaseFilesRequest) -> Receipt;
        list_nodes(ListNodesRequest) -> ListNodesResponse; update_stage(UpdateStageRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt;
    }
    passed {
        list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse; upsert_scheduled_task(UpsertScheduledTaskRequest) -> Receipt; delete_scheduled_task(DeleteScheduledTaskRequest) -> Receipt; run_scheduled_task_now(RunScheduledTaskNowRequest) -> Receipt;
        list_project_records(ListProjectRecordsRequest) -> ListProjectRecordsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
        list_waves(ListWavesRequest) -> ListWavesResponse; list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
        list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse; list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
        get_receipt(ReceiptQuery) -> ReceiptLookup; preview_import(PreviewImportRequest) -> Receipt; stage_import(StageImportRequest) -> Receipt;
        commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt; remove_import(RemoveImportRequest) -> Receipt; create_mission(CreateMissionRequest) -> Receipt;
        archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt; edit_queue(EditQueueRequest) -> Receipt;
        steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt;
        ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt; create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt;
        revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
        list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt;
        stop_agent(StopAgentRequest) -> Receipt; stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt;
        restart_agent(RestartAgentRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt; open_wave(OpenWaveRequest) -> Receipt;
        seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
        resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse;
        list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse; list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
        list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse; get_lane_gate(Target) -> LaneGate; lane_inspect(Target) -> LaneInspection;
        get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport; edit_node(EditNodeRequest) -> Receipt; review_delta(ReviewDeltaRequest) -> Receipt;
        run_ready(RunReadyRequest) -> Receipt; publish_contract(PublishContractRequest) -> Receipt;
        plan_verify_lane(PlanVerifyLaneRequest) -> Receipt; review_submit(ReviewSubmitRequest) -> Receipt; triage_finding(TriageFindingRequest) -> Receipt; update_finding(UpdateFindingRequest) -> Receipt;
        mark_done(MarkDoneRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt; retry_landing(RetryLandingRequest) -> Receipt; compact_plan(CompactPlanRequest) -> Receipt;
        update_scope(UpdateScopeRequest) -> Receipt; adopt_agent(AdoptAgentRequest) -> Receipt; attach_design(AttachDesignRequest) -> Receipt; get_design_gate(Target) -> DesignGate;
        approve_design(ApproveDesignRequest) -> Receipt; revise_design(ReviseDesignRequest) -> Receipt; waive_design_gate(WaiveDesignGateRequest) -> Receipt; list_prs(ListPrsRequest) -> ListPrsResponse;
        list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_threads(ListThreadsRequest) -> ListThreadsResponse; list_changes(ListChangesRequest) -> ListChangesResponse; list_hunks(ListHunksRequest) -> ListHunksResponse;
        list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse; list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse; link_pr(LinkPrRequest) -> Receipt;
        unlink_pr(UnlinkPrRequest) -> Receipt; watch_pr(WatchPrRequest) -> Receipt; generate_guide(GenerateGuideRequest) -> Receipt; approve_pr(ApprovePrRequest) -> Receipt;
        withdraw_merge(WithdrawMergeRequest) -> Receipt; reply(ReplyRequest) -> Receipt; resolve_thread(ResolveThreadRequest) -> Receipt; stage_batch(StageBatchRequest) -> Receipt;
        list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse; list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse; list_accounts(ListAccountsRequest) -> ListAccountsResponse;
        list_pins(ListPinsRequest) -> ListPinsResponse; list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse; get_mission_roi_summary(Target) -> MissionRoiSummary;
        list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse; list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse; list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse;
        list_roles(ListRolesRequest) -> ListRolesResponse; list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt; discover_models(DiscoverModelsRequest) -> Receipt;
        connect_account(ConnectAccountRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt; update_role(UpdateRoleRequest) -> Receipt;
        set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
        set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt; approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt; list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse;
        add_account_source(AddAccountSourceRequest) -> Receipt; update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt; reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt;
        list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse; list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse;
        list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse; revoke_device(RevokeDeviceRequest) -> Receipt;
        link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt; dispatch_branch(DispatchBranchRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
        acquire_lease(AcquireLeaseRequest) -> Receipt; release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt;
        search(SearchRequest) -> SearchResponse; list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt;
        invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
        check_for_update(CheckForUpdateRequest) -> Receipt; stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt;
        set_update_policy(SetUpdatePolicyRequest) -> Receipt; list_devices(ListDevicesRequest) -> ListDevicesResponse; pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt;
        prepare_transfer(PrepareTransferRequest) -> Receipt; handoff_mission(HandoffMissionRequest) -> Receipt;
    }
}
