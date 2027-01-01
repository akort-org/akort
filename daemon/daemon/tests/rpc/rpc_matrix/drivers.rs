use super::*;

/// A response downcast to `Receipt` when it is one, so stub answers can be told apart.
fn receipt_of<T: Any>(value: T) -> Option<v1::Receipt> {
    (Box::new(value) as Box<dyn Any>)
        .downcast::<v1::Receipt>()
        .ok()
        .map(|receipt| *receipt)
}

pub(super) type Outcome = Result<Option<v1::Receipt>, tonic::Status>;

pub(super) async fn observe<T: Any>(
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

pub(super) fn win() -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(local()),
        page: Some(v1::PageRequest {
            page_size: 10,
            page_token: String::new(),
        }),
        ..Default::default()
    })
}

pub(super) fn thread_window(thread: Option<&str>, entity: Option<&str>) -> Option<v1::Window> {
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

fn is_stub_answer(outcome: &Outcome) -> bool {
    match outcome {
        Err(status) => status.code() == Code::Unimplemented,
        Ok(Some(receipt)) => {
            phase(receipt) == v1::ReceiptPhase::Rejected
                && issue(receipt) == Some(v1::IssueCode::Unsupported)
        }
        Ok(None) => false,
    }
}

async fn drive_projects(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut projects = live.projects(&owner);
    let target = v1::Target {
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..local()
    };
    drive!(m, "ProjectService", projects {
        get_project(v1::GetProjectRequest { target: Some(target.clone()) }),
        list_projects(v1::ListProjectRecordsRequest { window: win(), archive_filter: None }),
        upsert_project(cmd!(UpsertProjectRequest)),
        update_project(cmd!(UpdateProjectRequest)),
        open_folder(cmd!(OpenFolderRequest)),
        get_project_favicon(v1::GetProjectFaviconRequest { target: Some(target) }),
    });
}

async fn drive_missions(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut missions = live.missions(&owner);
    drive!(m, "MissionService", missions {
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
        preview_import(cmd!(PreviewImportRequest)),
        stage_import(cmd!(StageImportRequest)),
        commit_import(cmd!(CommitImportRequest)),
        cancel_import(cmd!(CancelImportRequest)),
        remove_import(cmd!(RemoveImportRequest)),
        create_mission(cmd!(CreateMissionRequest)),
        archive_mission(cmd!(ArchiveMissionRequest)),
        rename_mission(cmd!(RenameMissionRequest)),
        regenerate_mission_title(cmd!(RegenerateMissionTitleRequest)),
        clear_context(cmd!(ClearContextRequest)),
        send(cmd!(SendRequest)),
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
        list_findings(v1::ListFindingsRequest::default()),
        list_milestones(v1::ListMilestonesRequest::default()),
        list_milestone_range(v1::ListMilestoneRangeRequest::default()),
        list_file_locks(v1::ListFileLocksRequest::default()),
        list_contracts(v1::ListContractsRequest::default()),
        list_landing_stages(v1::ListLandingStagesRequest::default()),
        list_node_pipelining(v1::ListNodePipeliningRequest::default()),
        get_lane_gate(node(ids::NODE_MAP_VIEW)),
        lane_inspect(node(ids::NODE_MAP_VIEW)),
        get_scope(entity(ids::AGENT_CLIENT)),
        check_scope_criteria(entity(ids::AGENT_CLIENT)),
        get_design_gate(v1::Target { entity_id: Some(ids::NODE_MAP_VIEW.into()), ..node(ids::NODE_MAP_VIEW) }),
        list_design_gates(v1::ListDesignGatesRequest {
            window: Some(v1::Window { target: Some(mission(ids::MISSION_LIVE)), ..Default::default() }),
        }),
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
        reconcile_upstream(cmd!(ReconcileUpstreamRequest)),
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
        list_account_sources(v1::ListAccountSourcesRequest { window: win(), ..Default::default() }),
        register_harness(cmd!(RegisterHarnessRequest)),
        discover_models(cmd!(DiscoverModelsRequest)),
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
        store_account_secret(v1::StoreAccountSecretRequest {
            provider_key: "claude".into(),
            source_id: "rpc-matrix".into(),
            kind: Some(v1::AccountSecretKind::Client as i32),
            secret: b"rpc-matrix-secret".to_vec(),
        }),
    });
    let refused = m.0["RoutingService/StoreAccountSecret"].as_ref();
    assert_eq!(
        refused.expect_err("local IPC only").code(),
        Code::PermissionDenied
    );
}

pub(super) fn continue_login(code: Option<&str>) -> v1::ContinueAccountLoginRequest {
    v1::ContinueAccountLoginRequest {
        target: Some(local()),
        client_request_id: akort_proto::new_request_id(),
        code: code.map(str::to_owned),
    }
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
        revoke_device(cmd!(RevokeDeviceRequest)),
        register_push_token(cmd!(RegisterPushTokenRequest)),
        launch_local_account_login(cmd!(LaunchLocalAccountLoginRequest)),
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
        continue_account_login(continue_login(Some("4/code"))),
        get_resource_usage(v1::GetResourceUsageRequest::default()),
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

async fn drive_schedule(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let ch = live.channel.clone();
    let mut schedule = ScheduleServiceClient::with_interceptor(ch, owner);
    drive!(m, "ScheduleService", schedule {
        list_scheduled_tasks(v1::ListScheduledTasksRequest { window: win(), ..Default::default() }),
        upsert_scheduled_task(cmd!(UpsertScheduledTaskRequest)),
        delete_scheduled_task(cmd!(DeleteScheduledTaskRequest)),
        run_scheduled_task_now(cmd!(RunScheduledTaskNowRequest)),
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

async fn drive_activity(live: &Live, m: &mut Matrix) {
    let owner = live.owner();
    let mut activity = live.activity(&owner);
    drive!(m, "ActivityService", activity {
        get_activity(v1::GetActivityRequest { target: Some(local()) }),
    });
    let answered = m.0["ActivityService/GetActivity"].as_ref();
    assert!(
        answered.is_ok(),
        "the owner reads the journal: {answered:?}"
    );
}

/// The matrix server is loopback TCP, where even the owner is refused; `processes::local_ipc` proves the served path.
async fn drive_desktop(live: &Live, m: &mut Matrix) {
    let mut desktop = DesktopServiceClient::with_interceptor(live.channel.clone(), live.owner());
    drive!(m, "DesktopService", desktop {
        attach_desktop(v1::AttachDesktopRequest { instance_id: "rpc-matrix".into() }),
    });
    let refused = m.0["DesktopService/AttachDesktop"].as_ref();
    assert_eq!(
        refused.expect_err("local IPC only").code(),
        Code::PermissionDenied
    );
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
    let uploaded = observe(
        "ArtifactService/UploadArtifact",
        artifacts.upload_artifact(upload("text/plain", "matrix.txt", b"rpc-matrix".to_vec())),
    )
    .await;
    m.record("ArtifactService", "upload_artifact", uploaded);
    let rendered = observe(
        "ArtifactService/RenderDesignPreview",
        artifacts.render_design_preview(v1::RenderDesignPreviewRequest {
            target: Some(local()),
            ..Default::default()
        }),
    )
    .await;
    m.record("ArtifactService", "render_design_preview", rendered);

    let (frames, outbound) = tokio::sync::mpsc::channel::<v1::ClientFrame>(1);
    let mut events = EventStreamServiceClient::with_interceptor(ch.clone(), owner.clone());
    let mut inbound = tokio::time::timeout(
        CALL_DEADLINE,
        events.sync_events(tokio_stream::wrappers::ReceiverStream::new(outbound)),
    )
    .await
    .expect("SyncEvents answers within the deadline")
    .expect("SyncEvents opens for the owner")
    .into_inner();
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
        .expect("SyncEvents returns a frame without gRPC error")
        .frame;
    match first {
        Some(v1::server_frame::Frame::Ready(ready)) => {
            assert_eq!(
                (ready.interest_id.as_str(), ready.generation),
                ("rpc-matrix", 1)
            );
        }
        other => panic!("SyncEvents first frame is not Ready: {other:?}"),
    }
    drop(frames);
    m.record("EventStreamService", "sync_events", Ok(None));
}

#[tokio::test]
async fn every_public_rpc_is_served() {
    let dir = TestDir::new("rpc-matrix");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let mut m = Matrix::default();

    Box::pin(drive_missions(&live, &mut m)).await;
    Box::pin(drive_projects(&live, &mut m)).await;
    Box::pin(drive_tree(&live, &mut m)).await;
    Box::pin(drive_plan(&live, &mut m)).await;
    Box::pin(drive_pr(&live, &mut m)).await;
    Box::pin(drive_routing(&live, &mut m)).await;
    Box::pin(drive_environment(&live, &mut m)).await;
    Box::pin(drive_search(&live, &mut m)).await;
    Box::pin(drive_schedule(&live, &mut m)).await;
    Box::pin(drive_docs(&live, &mut m)).await;
    Box::pin(drive_browser(&live, &mut m)).await;
    Box::pin(drive_update(&live, &mut m)).await;
    Box::pin(drive_activity(&live, &mut m)).await;
    Box::pin(drive_desktop(&live, &mut m)).await;
    Box::pin(drive_streams(&live, &mut m)).await;

    let declared = public_proto_rpcs();
    let services: BTreeSet<_> = declared
        .iter()
        .map(|rpc| rpc.split('/').next().expect("service"))
        .collect();
    assert_eq!(services.len(), 16, "public services: {services:?}");
    assert_eq!(declared.len(), 210, "public RPC count drifted");
    let exercised: BTreeSet<String> = m.0.keys().cloned().collect();
    assert_eq!(
        exercised
            .symmetric_difference(&declared)
            .collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "the matrix must exercise exactly the declared public RPCs"
    );

    let violations: Vec<String> =
        m.0.iter()
            .flat_map(|(rpc, outcome)| matrix_violations(rpc, outcome))
            .collect();
    assert_eq!(violations, Vec::<String>::new());
    live.shutdown().await;
}

/// Every way an RPC answers like an unwired stub.
pub(super) fn matrix_violations(rpc: &str, outcome: &Outcome) -> Vec<String> {
    let mut violations = Vec::new();
    if let Err(status) = outcome
        && status.message().contains(NOT_SERVED)
    {
        violations.push(format!("{rpc} answers not_served: {status:?}"));
    }
    if is_stub_answer(outcome) {
        violations.push(format!("{rpc} answers like a stub: {outcome:?}"));
    }
    violations
}
