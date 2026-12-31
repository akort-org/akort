//! What the window opens on while projects load, and the footer's update pill.

use std::sync::Arc;

use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, DeviceScope, Inbound,
    MemoryDeviceStorage, Rpc, connect,
};
use akort_gpui::RootView;
use akort_gpui::session::{
    DesktopSession, ManagementView, OnboardingStep, SettingsAnchor, SettingsPage,
};
use akort_gpui::v1;
use akort_gpui::views::shell::{
    footer_update_pill, grouped_projects, open_update_settings, should_start_setup,
};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, TestAppContext, px, size};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

pub(super) fn open_fresh_empty_root(
    cx: &mut TestAppContext,
) -> (
    gpui::Entity<DesktopSession>,
    gpui::Entity<RootView>,
    gpui::VisualTestContext,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let connected = rt
        .block_on(connect(BackendMode::Shadow))
        .expect("shadow connects");
    let scope = DeviceScope {
        environment_id: "env-fresh-test".to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-fresh".to_owned(),
    };
    let store = AkortStore::with_storage(
        connected.client.clone(),
        scope,
        Arc::new(MemoryDeviceStorage::new()),
    );
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt.clone(), store, None, "Local", String::new(), false, cx);
        // Mark projects loaded as empty so this fresh-install test exercises 0 projects + 0 missions.
        s.projects_loaded = true;
        s
    });
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (session, root, vcx)
}

#[gpui::test]
fn fresh_empty_shell_opens_step_01_and_surfaces_real_projects(cx: &mut TestAppContext) {
    let (session, _root, mut vcx) = open_fresh_empty_root(cx);

    session.read_with(&vcx, |s, _| {
        assert!(s.is_fresh_empty_state());
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Connect)),
            "F847: fresh empty shell must open Step 01 without Atlas seed"
        );
        assert!(grouped_projects(s, false).is_empty());
    });

    // Reverse state: closing onboarding must stay closed and never re-trap the user.
    session.update(&mut vcx, |s, cx| s.open_management(None, cx));
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert!(s.fresh_onboarding_dismissed);
        assert!(!should_start_setup(s));
    });

    // Real projects appear dynamically in the rail without any Atlas/Beacon hardcoding.
    session.update(&mut vcx, |s, cx| {
        let project = v1::Project {
            r#ref: Some(v1::Ref {
                kind: "projects".to_owned(),
                id: "project-acme-core".to_owned(),
                revision: 1,
                environment_id: "env-fresh-test".to_owned(),
            }),
            name: "Acme Core".to_owned(),
            workspace_ref: None,
            created_at: None,
            settings: None,
        };
        let snapshot = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snapshot.projects).insert("project-acme-core".to_owned(), project);
        cx.notify();
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(!s.is_fresh_empty_state());
        let groups = grouped_projects(s, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "project-acme-core");
        assert_eq!(groups[0].name, "Acme Core");
        assert!(groups[0].missions.is_empty());
    });
}

#[gpui::test]
fn footer_update_pill_reflects_live_phases_and_navigates_to_updates_settings(
    cx: &mut TestAppContext,
) {
    assert_eq!(footer_update_pill(None), None);
    let make_status = |phase: v1::UpdatePhase| v1::UpdateStatus {
        current_version: "1.0.0".to_owned(),
        phase: Some(phase as i32),
        available: Some(v1::UpdateCandidate {
            version: "1.1.0".to_owned(),
            ..Default::default()
        }),
        staged: Some(v1::UpdateCandidate {
            version: "1.1.0".to_owned(),
            ..Default::default()
        }),
        progress: Some(v1::UpdateProgress {
            downloaded_bytes: 50,
            total_bytes: 100,
        }),
        ..Default::default()
    };

    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Idle))),
        None
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Checking))),
        None
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Available)))
            .expect("available pill")
            .label,
        "Update v1.1.0"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Staging)))
            .expect("staging pill")
            .label,
        "Downloading 50%"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Staged)))
            .expect("staged pill")
            .label,
        "Update ready · v1.1.0"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Draining)))
            .expect("draining pill")
            .label,
        "Waiting for agents"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Applying)))
            .expect("applying pill")
            .label,
        "Installing update"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::RolledBack)))
            .expect("rolled back pill")
            .label,
        "Update undone"
    );
    assert_eq!(
        footer_update_pill(Some(&make_status(v1::UpdatePhase::Failed)))
            .expect("failed pill")
            .label,
        "Update failed"
    );

    let (session, _root, mut vcx) = open_fresh_empty_root(cx);
    session.update(&mut vcx, |s, cx| {
        Arc::make_mut(&mut s.snapshot).update_status =
            Some(Arc::new(make_status(v1::UpdatePhase::Staged)));
        open_update_settings(s, cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert!(s.settings_open);
        assert_eq!(s.settings_page, SettingsPage::App);
        assert_eq!(s.settings_anchor, Some(SettingsAnchor::Section("updates")));
        assert_eq!(s.active_management, None);
    });
}

struct ProjectsInterceptClient {
    inner: Arc<dyn AkortClient>,
    /// `None` makes the project list fail.
    rows: Arc<Mutex<Option<Vec<v1::Project>>>>,
}

macro_rules! forward_projects_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for ProjectsInterceptClient {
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

            fn list_project_records(
                &self,
                _request: v1::ListProjectRecordsRequest,
            ) -> Rpc<v1::ListProjectRecordsResponse> {
                let rows = self.rows.lock().clone();
                Box::pin(async move {
                    let rows = rows.ok_or_else(|| {
                        akort_client::ClientError::Transport("host is asleep".to_owned())
                    })?;
                    Ok(v1::ListProjectRecordsResponse {
                        rows,
                        page: Some(v1::PageInfo::default()),
                        at: None,
                    })
                })
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

forward_projects_client! {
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
    preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt;
    commit_import(CommitImportRequest) -> Receipt;
    cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt;
    send(SendRequest) -> Receipt;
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
    list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
    list_threads(ListThreadsRequest) -> ListThreadsResponse;
    list_changes(ListChangesRequest) -> ListChangesResponse;
    list_hunks(ListHunksRequest) -> ListHunksResponse;
    list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
    list_chunks(ListChunksRequest) -> ListChunksResponse;
    list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    link_pr(LinkPrRequest) -> Receipt;
    unlink_pr(UnlinkPrRequest) -> Receipt;
    watch_pr(WatchPrRequest) -> Receipt;
    generate_guide(GenerateGuideRequest) -> Receipt;
    approve_pr(ApprovePrRequest) -> Receipt;
    withdraw_merge(WithdrawMergeRequest) -> Receipt;
    reply(ReplyRequest) -> Receipt;
    resolve_thread(ResolveThreadRequest) -> Receipt;
    stage_batch(StageBatchRequest) -> Receipt;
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

fn open_unloaded_root_with_projects(
    cx: &mut TestAppContext,
    rows: Vec<v1::Project>,
) -> (
    Arc<tokio::runtime::Runtime>,
    gpui::Entity<DesktopSession>,
    gpui::Entity<RootView>,
    gpui::VisualTestContext,
) {
    open_unloaded_root(cx, Arc::new(Mutex::new(Some(rows))))
}

fn open_unloaded_root(
    cx: &mut TestAppContext,
    rows: Arc<Mutex<Option<Vec<v1::Project>>>>,
) -> (
    Arc<tokio::runtime::Runtime>,
    gpui::Entity<DesktopSession>,
    gpui::Entity<RootView>,
    gpui::VisualTestContext,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let connected = rt
        .block_on(connect(BackendMode::Shadow))
        .expect("shadow connects");
    let client: Arc<dyn AkortClient> = Arc::new(ProjectsInterceptClient {
        inner: connected.client.clone(),
        rows,
    });
    let scope = DeviceScope {
        environment_id: "env-fresh-test".to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-fresh".to_owned(),
    };
    let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
    cx.update(register_keybindings);
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, None, "Local", String::new(), false, cx));
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    (rt, session, root, vcx)
}

#[gpui::test]
fn f972_async_projects_load_with_existing_project_never_traps_dense_user_in_onboarding(
    cx: &mut TestAppContext,
) {
    let real_project = v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: "project-acme".to_owned(),
            revision: 1,
            environment_id: "env-fresh-test".to_owned(),
        }),
        name: "Acme".to_owned(),
        workspace_ref: None,
        created_at: None,
        settings: None,
    };
    let (rt, session, _root, vcx) = open_unloaded_root_with_projects(cx, vec![real_project]);

    // Before the async project list completes, RootView must NOT dump the user into Create Project.
    session.read_with(&vcx, |s, _| {
        assert!(!s.projects_loaded);
        assert_eq!(s.active_management, None);
        assert!(!should_start_setup(s));
    });

    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }

    // After the async project list resolves with a real project and 0 threads, active_management stays None.
    session.read_with(&vcx, |s, _| {
        assert!(s.projects_loaded);
        assert_eq!(s.snapshot.projects.len(), 1);
        assert!(s.snapshot.missions.is_empty());
        assert_eq!(
            s.active_management, None,
            "Dense-mode user with real projects and 0 threads must never be pushed into Create Project"
        );
        let groups = grouped_projects(s, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Acme");
    });
}

#[gpui::test]
fn home_says_why_projects_did_not_load_and_retries(cx: &mut TestAppContext) {
    let rows = Arc::new(Mutex::new(None));
    let (rt, session, _root, mut vcx) = open_unloaded_root(cx, rows.clone());
    let settle = |vcx: &mut gpui::VisualTestContext| {
        for _ in 0..16 {
            rt.block_on(tokio::task::yield_now());
            vcx.run_until_parked();
        }
    };
    assert!(vcx.debug_bounds("home-projects-retry").is_none());
    settle(&mut vcx);
    session.read_with(&vcx, |s, _| {
        assert!(!s.projects_loaded);
        assert!(
            s.projects_error
                .as_ref()
                .is_some_and(|e| e.contains("asleep"))
        );
    });
    let retry = vcx
        .debug_bounds("home-projects-retry")
        .expect("Home offers a retry");

    *rows.lock() = Some(vec![v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: "proj-acme".to_owned(),
            revision: 1,
            environment_id: "env-fresh-test".to_owned(),
        }),
        name: "Acme".to_owned(),
        ..Default::default()
    }]);
    vcx.simulate_click(retry.center(), gpui::Modifiers::default());
    assert_eq!(
        session.read_with(&vcx, |s, _| s.projects_error.clone()),
        None
    );
    settle(&mut vcx);
    session.read_with(&vcx, |s, _| {
        assert!(s.projects_loaded && s.snapshot.projects.len() == 1);
    });
    assert!(vcx.debug_bounds("home-start-thread").is_some());
    assert!(vcx.debug_bounds("home-projects-error").is_none());
}

#[gpui::test]
fn f972_async_projects_load_with_zero_projects_auto_enters_onboarding_once(
    cx: &mut TestAppContext,
) {
    let (rt, session, _root, mut vcx) = open_unloaded_root_with_projects(cx, vec![]);

    // Before the project list resolves, onboarding waits for projects_loaded.
    session.read_with(&vcx, |s, _| {
        assert!(!s.projects_loaded);
        assert_eq!(s.active_management, None);
    });

    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }

    // Once the project list resolves empty (0 projects + 0 missions), RootView opens Step 01.
    session.read_with(&vcx, |s, _| {
        assert!(s.projects_loaded);
        assert!(s.snapshot.projects.is_empty());
        assert!(s.snapshot.missions.is_empty());
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Connect))
        );
    });

    // After dismissal, subsequent refreshes/notifications must NEVER re-open onboarding.
    session.update(&mut vcx, |s, cx| {
        s.open_management(None, cx);
        s.refresh_projects(cx);
    });
    for _ in 0..16 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
    }
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, None);
        assert!(s.fresh_onboarding_dismissed);
    });
}
