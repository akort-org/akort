//! A live-backend session over an in-memory host that records thread commands and scripts ListDevices.

use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound,
    MemoryDeviceStorage, Rpc, connect, v1,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, px, size,
};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

type DeviceScript = dyn Fn() -> Rpc<v1::ListDevicesResponse> + Send + Sync;

/// Scripted ListDevices answers, and every pause, resume, prepare or handoff that reached the host.
pub struct Host {
    pub commands: Mutex<Vec<&'static str>>,
    pub devices: Mutex<Box<DeviceScript>>,
}

impl Host {
    pub fn answer(&self, rows: Vec<v1::Device>) {
        *self.devices.lock() = Box::new(move || {
            let rows = rows.clone();
            Box::pin(async move {
                Ok(v1::ListDevicesResponse {
                    rows,
                    ..Default::default()
                })
            })
        });
    }

    pub fn fail(&self) {
        *self.devices.lock() =
            Box::new(|| Box::pin(async { Err(ClientError::Transport("host down".into())) }));
    }
}

struct LiveClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

macro_rules! live_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for LiveClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn list_devices(&self, _: v1::ListDevicesRequest) -> Rpc<v1::ListDevicesResponse> {
                (self.host.devices.lock())()
            }

            fn pause_tree(&self, request: v1::PauseTreeRequest) -> Rpc<v1::Receipt> {
                self.host.commands.lock().push("pause_tree");
                self.inner.pause_tree(request)
            }

            fn resume_tree(&self, request: v1::ResumeTreeRequest) -> Rpc<v1::Receipt> {
                self.host.commands.lock().push("resume_tree");
                self.inner.resume_tree(request)
            }

            fn prepare_transfer(&self, request: v1::PrepareTransferRequest) -> Rpc<v1::Receipt> {
                self.host.commands.lock().push("prepare_transfer");
                self.inner.prepare_transfer(request)
            }

            fn handoff_mission(&self, request: v1::HandoffMissionRequest) -> Rpc<v1::Receipt> {
                self.host.commands.lock().push("handoff_mission");
                self.inner.handoff_mission(request)
            }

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

live_client! {
    list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse; upsert_scheduled_task(UpsertScheduledTaskRequest) -> Receipt; delete_scheduled_task(DeleteScheduledTaskRequest) -> Receipt; run_scheduled_task_now(RunScheduledTaskNowRequest) -> Receipt;
    list_projects(ListProjectsRequest) -> ListProjectsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse; list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse; get_receipt(ReceiptQuery) -> ReceiptLookup; create_project(CreateProjectRequest) -> Receipt;
    preview_import(PreviewImportRequest) -> Receipt; stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt; create_mission(CreateMissionRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt;
    queue(QueueRequest) -> Receipt; edit_queue(EditQueueRequest) -> Receipt; steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt;
    set_permissions(SetPermissionsRequest) -> Receipt; create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
    list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse; list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse; list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt;
    stop_agent(StopAgentRequest) -> Receipt; stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt;
    restart_agent(RestartAgentRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt; open_wave(OpenWaveRequest) -> Receipt;
    seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
    resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_nodes(ListNodesRequest) -> ListNodesResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse;
    list_delta(ListDeltaRequest) -> ListDeltaResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse; list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
    list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; list_contracts(ListContractsRequest) -> ListContractsResponse; list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse; get_lane_gate(Target) -> LaneGate;
    lane_inspect(Target) -> LaneInspection; get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport; edit_node(EditNodeRequest) -> Receipt;
    review_delta(ReviewDeltaRequest) -> Receipt; run_ready(RunReadyRequest) -> Receipt; grant_files(GrantFilesRequest) -> Receipt; release_files(ReleaseFilesRequest) -> Receipt;
    publish_contract(PublishContractRequest) -> Receipt; plan_verify_lane(PlanVerifyLaneRequest) -> Receipt; review_submit(ReviewSubmitRequest) -> Receipt; triage_finding(TriageFindingRequest) -> Receipt;
    update_finding(UpdateFindingRequest) -> Receipt; mark_done(MarkDoneRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt; retry_landing(RetryLandingRequest) -> Receipt;
    compact_plan(CompactPlanRequest) -> Receipt; update_scope(UpdateScopeRequest) -> Receipt; adopt_agent(AdoptAgentRequest) -> Receipt; attach_design(AttachDesignRequest) -> Receipt;
    get_design_gate(Target) -> DesignGate; approve_design(ApproveDesignRequest) -> Receipt; revise_design(ReviseDesignRequest) -> Receipt; waive_design_gate(WaiveDesignGateRequest) -> Receipt;
    list_prs(ListPrsRequest) -> ListPrsResponse; list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_threads(ListThreadsRequest) -> ListThreadsResponse; list_changes(ListChangesRequest) -> ListChangesResponse;
    list_hunks(ListHunksRequest) -> ListHunksResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse; list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    link_pr(LinkPrRequest) -> Receipt; unlink_pr(UnlinkPrRequest) -> Receipt; watch_pr(WatchPrRequest) -> Receipt; generate_guide(GenerateGuideRequest) -> Receipt;
    approve_pr(ApprovePrRequest) -> Receipt; withdraw_merge(WithdrawMergeRequest) -> Receipt; reply(ReplyRequest) -> Receipt; resolve_thread(ResolveThreadRequest) -> Receipt;
    stage_batch(StageBatchRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse; list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse;
    list_accounts(ListAccountsRequest) -> ListAccountsResponse; list_pins(ListPinsRequest) -> ListPinsResponse; list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse;
    get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse; list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
    list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse; list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt;
    discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt;
    get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy; set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt; approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt;
    list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest) -> Receipt; update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt;
    reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse;
    list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse; begin_pairing(BeginPairingRequest) -> Receipt;
    pair_device(PairDeviceRequest) -> Receipt; revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt; release_lease(ReleaseLeaseRequest) -> Receipt;
    cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt; search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt; invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
    mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus; check_for_update(CheckForUpdateRequest) -> Receipt;
    stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

pub struct Desk {
    pub host: Arc<Host>,
    pub session: Entity<DesktopSession>,
    pub vcx: VisualTestContext,
}

impl Desk {
    /// `shadow` keeps the demo controls; otherwise the session is a live one.
    pub fn open(cx: &mut TestAppContext, shadow: bool) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let host = Arc::new(Host {
            commands: Mutex::default(),
            devices: Mutex::new(Box::new(|| Box::pin(std::future::pending()))),
        });
        let (store, controls, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = Arc::new(LiveClient {
                inner: connected.client.clone(),
                host: host.clone(),
            });
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store =
                AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let controls = controls.filter(|_| shadow);
        let session = cx.new(|cx| {
            let mut s =
                DesktopSession::new(rt.clone(), store, controls, "Host", mission_id, false, cx);
            s.projects_loaded = true;
            s
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut desk = Self {
            host,
            session,
            vcx: vcx.clone(),
        };
        desk.vcx.simulate_resize(size(px(1440.0), px(900.0)));
        desk.settle();
        desk
    }

    /// Lets spawned RPCs finish and their results render.
    pub fn settle(&mut self) {
        let rt = self.session.read_with(&self.vcx, |s, _| s.rt.clone());
        for _ in 0..20 {
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            self.vcx.run_until_parked();
        }
    }

    pub fn update(
        &mut self,
        f: impl FnOnce(&mut DesktopSession, &mut gpui::Context<DesktopSession>),
    ) {
        self.session.update(&mut self.vcx, f);
        self.settle();
    }

    pub fn bounds(&mut self, id: &'static str) -> Option<Bounds<Pixels>> {
        self.vcx.debug_bounds(id)
    }

    pub fn shows(&mut self, id: &'static str) -> bool {
        self.bounds(id).is_some()
    }

    pub fn click(&mut self, id: &'static str) {
        let center = self.bounds(id).unwrap_or_else(|| panic!("{id}")).center();
        self.vcx.simulate_click(center, Modifiers::none());
        self.settle();
    }
}
