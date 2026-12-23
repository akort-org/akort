//! A shadow client whose docs RPCs answer from in-memory test state.

use std::collections::HashMap;
use std::sync::Arc;

use akort_client::{AkortClient, Inbound, Rpc};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::v1;

#[derive(Default)]
pub(super) struct LiveDocsTestState {
    pub(super) docs: Vec<v1::DocMeta>,
    pub(super) body_by_id: HashMap<String, String>,
    pub(super) toc_by_id: HashMap<String, Vec<v1::DocTocEntry>>,
    pub(super) hits: Vec<v1::DocSectionHit>,
    pub(super) upserts: Vec<(String, Vec<u8>)>,
    pub(super) verified: Vec<(String, String)>,
    pub(super) rebuilt: usize,
    pub(super) repo_bindings: Vec<(String, String)>,
    pub(super) index_calls: usize,
    pub(super) index_gate: Option<Arc<tokio::sync::Notify>>,
    pub(super) searches: Vec<String>,
    pub(super) file_lookups: Vec<Vec<String>>,
    pub(super) guide_calls: usize,
    pub(super) guide_gate: Option<Arc<tokio::sync::Notify>>,
    pub(super) guide_failure: Option<String>,
    pub(super) verify_gate: Option<Arc<tokio::sync::Notify>>,
    pub(super) verify_failure: Option<String>,
}

pub(super) struct LiveDocsTestClient {
    pub(super) inner: Arc<dyn AkortClient>,
    pub(super) state: Arc<Mutex<LiveDocsTestState>>,
}

macro_rules! forward_docs_test_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for LiveDocsTestClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }

            fn docs_index(&self, _request: v1::DocsIndexRequest) -> Rpc<v1::DocsIndexResponse> {
                let (rows, gate) = {
                    let mut guard = self.state.lock();
                    guard.index_calls += 1;
                    (guard.docs.clone(), guard.index_gate.take())
                };
                Box::pin(async move {
                    if let Some(notify) = gate {
                        notify.notified().await;
                    }
                    Ok(v1::DocsIndexResponse {
                        rows,
                        ..Default::default()
                    })
                })
            }

            fn list_review_guide(
                &self,
                _request: v1::ListReviewGuideRequest,
            ) -> Rpc<v1::ListReviewGuideResponse> {
                let (gate, failure) = {
                    let mut state = self.state.lock();
                    state.guide_calls += 1;
                    (state.guide_gate.clone(), state.guide_failure.clone())
                };
                Box::pin(async move {
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                    match failure {
                        Some(reason) => Err(akort_client::ClientError::Transport(reason)),
                        None => Ok(v1::ListReviewGuideResponse::default()),
                    }
                })
            }

            fn docs_list_stale(
                &self,
                _request: v1::DocsListStaleRequest,
            ) -> Rpc<v1::DocsListStaleResponse> {
                let rows = self
                    .state
                    .lock()
                    .docs
                    .iter()
                    .filter(|d| d.stale)
                    .cloned()
                    .collect();
                Box::pin(async move {
                    Ok(v1::DocsListStaleResponse {
                        rows,
                        ..Default::default()
                    })
                })
            }

            fn docs_for_files(
                &self,
                request: v1::DocsForFilesRequest,
            ) -> Rpc<v1::DocsForFilesResponse> {
                self.state.lock().file_lookups.push(request.paths.clone());
                let rows = self
                    .state
                    .lock()
                    .docs
                    .iter()
                    .filter(|d| {
                        d.owns_paths
                            .iter()
                            .any(|owner| request.paths.iter().any(|p| p.starts_with(owner)))
                    })
                    .cloned()
                    .collect();
                Box::pin(async move {
                    Ok(v1::DocsForFilesResponse {
                        rows,
                        truncated: false,
                    })
                })
            }

            fn docs_search(
                &self,
                request: v1::DocsSearchRequest,
            ) -> Rpc<v1::DocsSearchResponse> {
                self.state.lock().searches.push(request.query.clone());
                let needle = request.query.to_ascii_lowercase();
                let rows = self
                    .state
                    .lock()
                    .hits
                    .iter()
                    .filter(|h| {
                        h.heading.to_ascii_lowercase().contains(&needle)
                            || h.snippet.to_ascii_lowercase().contains(&needle)
                    })
                    .cloned()
                    .collect();
                Box::pin(async move {
                    Ok(v1::DocsSearchResponse {
                        rows,
                        ..Default::default()
                    })
                })
            }

            fn docs_read(&self, request: v1::DocsReadRequest) -> Rpc<v1::DocsReadResponse> {
                let guard = self.state.lock();
                let meta = guard.docs.iter().find(|d| d.id == request.doc_id).cloned();
                let content = if request.toc_only {
                    let entries = guard
                        .toc_by_id
                        .get(&request.doc_id)
                        .cloned()
                        .unwrap_or_default();
                    Some(v1::docs_read_response::Content::Toc(v1::DocToc { entries }))
                } else {
                    let body = guard
                        .body_by_id
                        .get(&request.doc_id)
                        .cloned()
                        .unwrap_or_default();
                    Some(v1::docs_read_response::Content::Body(body))
                };
                Box::pin(async move { Ok(v1::DocsReadResponse { meta, content }) })
            }

            fn docs_upsert(&self, request: v1::DocsUpsertRequest) -> Rpc<v1::Receipt> {
                self.state
                    .lock()
                    .upserts
                    .push((request.rel_path, request.body));
                Box::pin(async move {
                    Ok(v1::Receipt {
                        phase: Some(v1::ReceiptPhase::Completed as i32),
                        ..Default::default()
                    })
                })
            }

            fn docs_mark_verified(
                &self,
                request: v1::DocsMarkVerifiedRequest,
            ) -> Rpc<v1::Receipt> {
                let (gate, failure) = {
                    let mut state = self.state.lock();
                    state.verified.push((request.doc_id, request.commit));
                    (state.verify_gate.clone(), state.verify_failure.clone())
                };
                Box::pin(async move {
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                    if let Some(reason) = failure {
                        return Err(akort_client::ClientError::Transport(reason));
                    }
                    Ok(v1::Receipt {
                        phase: Some(v1::ReceiptPhase::Completed as i32),
                        ..Default::default()
                    })
                })
            }

            fn docs_rebuild_index(
                &self,
                _request: v1::DocsRebuildIndexRequest,
            ) -> Rpc<v1::Receipt> {
                self.state.lock().rebuilt += 1;
                Box::pin(async move {
                    Ok(v1::Receipt {
                        phase: Some(v1::ReceiptPhase::Completed as i32),
                        ..Default::default()
                    })
                })
            }

            fn set_project_repo(&self, request: v1::SetProjectRepoRequest) -> Rpc<v1::Receipt> {
                self.state
                    .lock()
                    .repo_bindings
                    .push((request.project_id, request.repo_root));
                Box::pin(async move {
                    Ok(v1::Receipt {
                        phase: Some(v1::ReceiptPhase::Completed as i32),
                        ..Default::default()
                    })
                })
            }
        }
    };
}

forward_docs_test_client! {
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
    list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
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
