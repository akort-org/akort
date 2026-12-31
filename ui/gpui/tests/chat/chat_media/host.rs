use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound, Rpc,
    connect,
};
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::v1 as wire_v1;
use gpui::{AppContext as _, TestAppContext};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::receipts::echoed;

pub(super) enum UploadOutcome {
    Ok,
    Error(ClientError),
    Gated(Arc<tokio::sync::Notify>),
}

pub(super) enum SendOutcome {
    Accepted,
    Rejected,
    Error(ClientError),
}

pub(super) enum FetchOutcome {
    Bytes(Vec<u8>),
    Error(ClientError),
}

struct MediaInterceptState {
    uploads: Mutex<Vec<wire_v1::UploadArtifactRequest>>,
    upload_outcomes: Mutex<VecDeque<UploadOutcome>>,
    next_artifact_seq: AtomicU64,
    sends: Mutex<Vec<wire_v1::SendRequest>>,
    send_outcomes: Mutex<VecDeque<SendOutcome>>,
    staged_bodies: Mutex<HashMap<String, Vec<u8>>>,
    fetches: Mutex<Vec<wire_v1::FetchArtifactRequest>>,
    fetch_outcomes: Mutex<HashMap<String, VecDeque<FetchOutcome>>>,
    projects: Mutex<Option<Vec<wire_v1::Project>>>,
}

pub(super) struct MediaInterceptClient {
    inner: Arc<dyn AkortClient>,
    state: Arc<MediaInterceptState>,
}

impl MediaInterceptClient {
    fn new(inner: Arc<dyn AkortClient>) -> Self {
        Self {
            inner,
            state: Arc::new(MediaInterceptState {
                uploads: Mutex::new(Vec::new()),
                upload_outcomes: Mutex::new(VecDeque::new()),
                next_artifact_seq: AtomicU64::new(1),
                sends: Mutex::new(Vec::new()),
                send_outcomes: Mutex::new(VecDeque::new()),
                staged_bodies: Mutex::new(HashMap::new()),
                fetches: Mutex::new(Vec::new()),
                fetch_outcomes: Mutex::new(HashMap::new()),
                projects: Mutex::new(None),
            }),
        }
    }

    pub(super) fn queue_upload(&self, outcome: UploadOutcome) {
        self.state.upload_outcomes.lock().push_back(outcome);
    }

    pub(super) fn queue_send(&self, outcome: SendOutcome) {
        self.state.send_outcomes.lock().push_back(outcome);
    }

    pub(super) fn queue_fetch(&self, artifact_id: &str, outcome: FetchOutcome) {
        self.state
            .fetch_outcomes
            .lock()
            .entry(artifact_id.to_owned())
            .or_default()
            .push_back(outcome);
    }

    pub(super) fn set_projects(&self, rows: Vec<wire_v1::Project>) {
        *self.state.projects.lock() = Some(rows);
    }

    pub(super) fn uploads(&self) -> Vec<wire_v1::UploadArtifactRequest> {
        self.state.uploads.lock().clone()
    }

    pub(super) fn sends(&self) -> Vec<wire_v1::SendRequest> {
        self.state.sends.lock().clone()
    }

    pub(super) fn fetches(&self) -> Vec<wire_v1::FetchArtifactRequest> {
        self.state.fetches.lock().clone()
    }

    pub(super) fn staged_body_for(&self, batch_id: &str) -> Option<String> {
        self.state
            .staged_bodies
            .lock()
            .get(batch_id)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }
}

macro_rules! delegate_media_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for MediaInterceptClient {
            $(
                fn $method(&self, request: wire_v1::$req) -> Rpc<wire_v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn sync_events(&self, outbound: ReceiverStream<wire_v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn list_project_records(
                &self,
                request: wire_v1::ListProjectRecordsRequest,
            ) -> Rpc<wire_v1::ListProjectRecordsResponse> {
                let listed = self.inner.list_project_records(request);
                let rows = self.state.projects.lock().clone();
                Box::pin(async move {
                    let mut listed = listed.await?;
                    if let Some(rows) = rows {
                        listed.rows = rows;
                    }
                    Ok(listed)
                })
            }

            fn stage_batch(&self, request: wire_v1::StageBatchRequest) -> Rpc<wire_v1::Receipt> {
                self.state
                    .staged_bodies
                    .lock()
                    .entry(request.batch_id.clone())
                    .or_default()
                    .extend_from_slice(&request.chunk);
                self.inner.stage_batch(request)
            }

            fn upload_artifact(
                &self,
                request: wire_v1::UploadArtifactRequest,
            ) -> Rpc<wire_v1::UploadArtifactResponse> {
                self.state.uploads.lock().push(request.clone());
                let outcome = self
                    .state
                    .upload_outcomes
                    .lock()
                    .pop_front()
                    .unwrap_or(UploadOutcome::Ok);
                let seq = self.state.next_artifact_seq.fetch_add(1, Ordering::SeqCst);
                let size_bytes = request.data.len() as u64;
                Box::pin(async move {
                    match outcome {
                        UploadOutcome::Ok => Ok(wire_v1::UploadArtifactResponse {
                            artifact_ref: Some(wire_v1::Ref {
                                kind: "artifacts".to_owned(),
                                id: format!("art-uploaded-{seq}"),
                                revision: 1,
                                environment_id: ENV_LOCAL.to_owned(),
                            }),
                            sha256: format!("{seq:064x}"),
                            size_bytes,
                        }),
                        UploadOutcome::Error(err) => Err(err),
                        UploadOutcome::Gated(notify) => {
                            notify.notified().await;
                            Ok(wire_v1::UploadArtifactResponse {
                                artifact_ref: Some(wire_v1::Ref {
                                    kind: "artifacts".to_owned(),
                                    id: format!("art-gated-{seq}"),
                                    revision: 1,
                                    environment_id: ENV_LOCAL.to_owned(),
                                }),
                                sha256: format!("{seq:064x}"),
                                size_bytes,
                            })
                        }
                    }
                })
            }

            fn send(&self, request: wire_v1::SendRequest) -> Rpc<wire_v1::Receipt> {
                if request.attachment_refs.is_empty() {
                    return self.inner.send(request);
                }
                let meta = request.meta.clone();
                self.state.sends.lock().push(request);
                let outcome = self
                    .state
                    .send_outcomes
                    .lock()
                    .pop_front()
                    .unwrap_or(SendOutcome::Accepted);
                Box::pin(async move {
                    let receipt = match outcome {
                        SendOutcome::Accepted => wire_v1::Receipt {
                            phase: Some(wire_v1::ReceiptPhase::Accepted as i32),
                            result: Some(wire_v1::Ref {
                                kind: "transcript".to_owned(),
                                id: "transcript-sent-1".to_owned(),
                                revision: 1,
                                environment_id: ENV_LOCAL.to_owned(),
                            }),
                            ..Default::default()
                        },
                        SendOutcome::Rejected => wire_v1::Receipt {
                            phase: Some(wire_v1::ReceiptPhase::Rejected as i32),
                            issue: Some(wire_v1::Issue {
                                code: Some(wire_v1::IssueCode::GateBlocked as i32),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        SendOutcome::Error(err) => return Err(err),
                    };
                    Ok(echoed(meta, receipt))
                })
            }

            fn fetch_artifact(
                &self,
                request: wire_v1::FetchArtifactRequest,
            ) -> Rpc<ArtifactStream> {
                self.state.fetches.lock().push(request.clone());
                let outcome = self
                    .state
                    .fetch_outcomes
                    .lock()
                    .get_mut(&request.artifact_id)
                    .and_then(VecDeque::pop_front);
                let sha = request.expected_sha256.clone();
                Box::pin(async move {
                    match outcome {
                        Some(FetchOutcome::Bytes(bytes)) => {
                            let total = bytes.len() as u64;
                            Ok(Box::pin(tokio_stream::iter(vec![Ok(
                                wire_v1::ArtifactChunk {
                                    offset: 0,
                                    data: bytes,
                                    final_chunk: true,
                                    total_bytes: total,
                                    sha256: sha,
                                },
                            )])) as ArtifactStream)
                        }
                        Some(FetchOutcome::Error(err)) => Err(err),
                        None => Err(ClientError::Transport(
                            "no scripted fetch outcome".to_owned(),
                        )),
                    }
                })
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

delegate_media_client! {
    list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse;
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
    get_receipt(ReceiptQuery) -> ReceiptLookup;
    preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt;
    commit_import(CommitImportRequest) -> Receipt;
    cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt;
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
    list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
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

pub(super) fn intercepted_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    gpui::Entity<DesktopSession>,
    Arc<MediaInterceptClient>,
    AkortStore,
) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, intercept, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let intercept = Arc::new(MediaInterceptClient::new(connected.client.clone()));
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(intercept.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, intercept, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "shadow-intercept",
            mission_id,
            false,
            cx,
        )
    });
    (rt, session, intercept, store)
}

pub(super) fn drain_async(rt: &tokio::runtime::Runtime, cx: &mut TestAppContext) {
    for _ in 0..8 {
        rt.block_on(async {
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
    }
}
