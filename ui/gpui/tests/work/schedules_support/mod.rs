//! A mounted app over the shadow backend, with switches for the schedule RPCs.
#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, ConnectionState,
    DeviceScope, Inbound, MemoryDeviceStorage, Rpc, connect, v1,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio_stream::wrappers::ReceiverStream;

use crate::receipts::echoed;

pub fn device_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

pub fn mount_session_root(
    cx: &mut TestAppContext,
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    controls: Option<akort_client::ShadowControls>,
    mission_id: String,
) -> (Entity<DesktopSession>, Entity<RootView>, VisualTestContext) {
    cx.update(register_keybindings);
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, controls, "Shadow", mission_id, false, cx));
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (session, root, vcx)
}

pub fn test_rt() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    )
}

pub fn open_shadow_root(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    Entity<DesktopSession>,
    Entity<RootView>,
    VisualTestContext,
) {
    let rt = test_rt();
    let (store, controls, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let store = AkortStore::new(connected.client.clone(), device_scope());
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow.clone(), mission_id)
    });
    let (session, root, vcx) = mount_session_root(cx, rt.clone(), store, controls, mission_id);
    (rt, session, root, vcx)
}

pub fn pump_until(
    label: &str,
    rt: &tokio::runtime::Runtime,
    session: &Entity<DesktopSession>,
    vcx: &VisualTestContext,
    pred: impl Fn(&DesktopSession) -> bool,
) {
    for _ in 0..80 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
        if session.read_with(vcx, |s, _| pred(s)) {
            return;
        }
    }
    vcx.run_until_parked();
    session.read_with(vcx, |s, _| {
        assert!(
            pred(s),
            "timed out waiting for `{label}`: last_error={:?} busy={:?} form_open={} selected={:?} tasks={:?}",
            s.last_error,
            s.schedule_busy_ids,
            s.schedule_form_open,
            s.selected_schedule_id,
            s.snapshot.scheduled_tasks.keys().collect::<Vec<_>>()
        );
    });
}

#[derive(Default)]
pub struct ScheduleInterceptControl {
    pub reject_upsert_reason: Mutex<Option<String>>,
    pub hold_upsert: Mutex<Option<Arc<Notify>>>,
    pub upsert_started: Notify,
    pub upsert_calls: AtomicUsize,
    pub list_calls: AtomicUsize,
    pub run_calls: AtomicUsize,
    /// Every list request fails with this error.
    pub fail_list: Mutex<Option<ClientError>>,
    /// Listed schedules report that their last dispatch failed with this reason.
    pub failed_dispatch: Mutex<Option<String>>,
}

pub struct ScheduleInterceptClient {
    inner: Arc<dyn AkortClient>,
    ctrl: Arc<ScheduleInterceptControl>,
}

macro_rules! forward_schedule_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for ScheduleInterceptClient {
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

            fn list_scheduled_tasks(
                &self,
                request: v1::ListScheduledTasksRequest,
            ) -> Rpc<v1::ListScheduledTasksResponse> {
                self.ctrl.list_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(error) = self.ctrl.fail_list.lock().clone() {
                    return Box::pin(async move { Err(error) });
                }
                let failed = self.ctrl.failed_dispatch.lock().clone();
                let listed = self.inner.list_scheduled_tasks(request);
                Box::pin(async move {
                    let mut listed = listed.await?;
                    for task in listed.rows.iter_mut().filter(|_| failed.is_some()) {
                        task.last_run_status = Some(v1::ScheduledTaskRunStatus::Failed as i32);
                        task.last_error = failed.clone();
                    }
                    Ok(listed)
                })
            }

            fn upsert_scheduled_task(
                &self,
                request: v1::UpsertScheduledTaskRequest,
            ) -> Rpc<v1::Receipt> {
                self.ctrl.upsert_calls.fetch_add(1, Ordering::SeqCst);
                let reject = self.ctrl.reject_upsert_reason.lock().clone();
                let gate = self.ctrl.hold_upsert.lock().clone();
                let ctrl = self.ctrl.clone();
                let inner = self.inner.clone();
                Box::pin(async move {
                    ctrl.upsert_started.notify_waiters();
                    if let Some(notify) = gate {
                        notify.notified().await;
                    }
                    if let Some(reason) = reject {
                        let rejected = v1::Receipt {
                            phase: Some(v1::ReceiptPhase::Rejected as i32),
                            issue: Some(v1::Issue {
                                code: Some(v1::IssueCode::InvalidArgument as i32),
                                provider: Some(v1::ProviderError {
                                    reason_code: reason,
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }),
                            ..Default::default()
                        };
                        return Ok(echoed(request.meta, rejected));
                    }
                    inner.upsert_scheduled_task(request).await
                })
            }

            fn delete_scheduled_task(
                &self,
                request: v1::DeleteScheduledTaskRequest,
            ) -> Rpc<v1::Receipt> {
                self.inner.delete_scheduled_task(request)
            }

            fn run_scheduled_task_now(
                &self,
                request: v1::RunScheduledTaskNowRequest,
            ) -> Rpc<v1::Receipt> {
                self.ctrl.run_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.run_scheduled_task_now(request)
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

forward_schedule_client! {
    list_project_records(ListProjectRecordsRequest) -> ListProjectRecordsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse; list_waves(ListWavesRequest) -> ListWavesResponse;
    list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse; list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse;
    list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse; list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse; get_receipt(ReceiptQuery) -> ReceiptLookup;
    preview_import(PreviewImportRequest) -> Receipt; stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt; create_mission(CreateMissionRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt; steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt; update_stage(UpdateStageRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt;
    ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt; create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt;
    list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse; list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt; pause_tree(PauseTreeRequest) -> Receipt;
    resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt; open_wave(OpenWaveRequest) -> Receipt; seal_wave(SealWaveRequest) -> Receipt;
    notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
    list_nodes(ListNodesRequest) -> ListNodesResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
    list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse; list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; list_contracts(ListContractsRequest) -> ListContractsResponse; list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse; get_lane_gate(Target) -> LaneGate;
    lane_inspect(Target) -> LaneInspection; get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport; edit_node(EditNodeRequest) -> Receipt; review_delta(ReviewDeltaRequest) -> Receipt;
    run_ready(RunReadyRequest) -> Receipt; grant_files(GrantFilesRequest) -> Receipt; release_files(ReleaseFilesRequest) -> Receipt; publish_contract(PublishContractRequest) -> Receipt; plan_verify_lane(PlanVerifyLaneRequest) -> Receipt;
    review_submit(ReviewSubmitRequest) -> Receipt; triage_finding(TriageFindingRequest) -> Receipt; update_finding(UpdateFindingRequest) -> Receipt; mark_done(MarkDoneRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt;
    retry_landing(RetryLandingRequest) -> Receipt; compact_plan(CompactPlanRequest) -> Receipt; update_scope(UpdateScopeRequest) -> Receipt; adopt_agent(AdoptAgentRequest) -> Receipt; attach_design(AttachDesignRequest) -> Receipt;
    get_design_gate(Target) -> DesignGate; approve_design(ApproveDesignRequest) -> Receipt; revise_design(ReviseDesignRequest) -> Receipt; waive_design_gate(WaiveDesignGateRequest) -> Receipt; list_prs(ListPrsRequest) -> ListPrsResponse;
    list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_threads(ListThreadsRequest) -> ListThreadsResponse; list_changes(ListChangesRequest) -> ListChangesResponse; list_hunks(ListHunksRequest) -> ListHunksResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
    list_chunks(ListChunksRequest) -> ListChunksResponse; list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse; link_pr(LinkPrRequest) -> Receipt; unlink_pr(UnlinkPrRequest) -> Receipt; watch_pr(WatchPrRequest) -> Receipt;
    generate_guide(GenerateGuideRequest) -> Receipt; approve_pr(ApprovePrRequest) -> Receipt; withdraw_merge(WithdrawMergeRequest) -> Receipt; reply(ReplyRequest) -> Receipt; resolve_thread(ResolveThreadRequest) -> Receipt;
    stage_batch(StageBatchRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse; list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse; list_accounts(ListAccountsRequest) -> ListAccountsResponse;
    list_pins(ListPinsRequest) -> ListPinsResponse; list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse; get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
    list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse; list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse; list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse;
    register_harness(RegisterHarnessRequest) -> Receipt; discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
    set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt; approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt; list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt; reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse;
    list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse; list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt; handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt; search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt; invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
    revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus; check_for_update(CheckForUpdateRequest) -> Receipt; stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt;
    cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

pub type InterceptRoot = (
    Arc<tokio::runtime::Runtime>,
    Arc<ScheduleInterceptControl>,
    Entity<DesktopSession>,
    Entity<RootView>,
    VisualTestContext,
);

pub fn open_intercept_root(cx: &mut TestAppContext) -> InterceptRoot {
    open_intercept_root_on(cx, None)
}

/// With `list_error`, no schedule list has ever loaded, so the store itself is not synced.
pub fn open_intercept_root_on(
    cx: &mut TestAppContext,
    list_error: Option<ClientError>,
) -> InterceptRoot {
    let (rt, ctrl) = (test_rt(), Arc::new(ScheduleInterceptControl::default()));
    let is_failing = list_error.is_some();
    *ctrl.fail_list.lock() = list_error;
    let (store, controls, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client: Arc<dyn AkortClient> = Arc::new(ScheduleInterceptClient {
            inner: connected.client.clone(),
            ctrl: ctrl.clone(),
        });
        let store =
            AkortStore::with_storage(client, device_scope(), Arc::new(MemoryDeviceStorage::new()));
        let mission_id = if is_failing {
            store.open_environment_interest();
            store.start();
            let connected = store.wait_for(|s| s.connection == ConnectionState::Live);
            connected.await.expect("store connects");
            String::new()
        } else {
            bootstrap_store(&store).await.expect("store bootstraps")
        };
        (store, connected.shadow.clone(), mission_id)
    });
    let (session, root, vcx) = mount_session_root(cx, rt.clone(), store, controls, mission_id);
    (rt, ctrl, session, root, vcx)
}
