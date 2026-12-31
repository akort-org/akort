//! A client in front of the shadow backend that serves design bundles and records decisions and notes.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use akort_client::{AkortClient, ArtifactStream, ClientError, Inbound, Rpc, v1};
use akort_design_host::DesignBundle;
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

pub type Chunk = Result<v1::ArtifactChunk, ClientError>;

pub enum ArtifactReply {
    Chunks(Vec<Chunk>),
    Error(ClientError),
}

#[derive(Default)]
pub struct InterceptState {
    /// Encoded bundles by the digest they are fetched under.
    bundles: Mutex<HashMap<String, Vec<u8>>>,
    /// Answers the next fetch in place of `bundles`.
    next_reply: Mutex<Option<ArtifactReply>>,
    previews: Mutex<VecDeque<v1::RenderDesignPreviewResponse>>,
    pub fetches: Mutex<Vec<v1::FetchArtifactRequest>>,
    pub preview_requests: Mutex<Vec<v1::RenderDesignPreviewRequest>>,
    pub approvals: Mutex<Vec<v1::ApproveDesignRequest>>,
    pub revisions: Mutex<Vec<v1::ReviseDesignRequest>>,
    pub waivers: Mutex<Vec<v1::WaiveDesignGateRequest>>,
    pub attaches: Mutex<Vec<v1::AttachDesignRequest>>,
    /// Refuses to list the steps that need a design.
    pub refuse_gates: AtomicBool,
    pub messages: AtomicUsize,
    pub refuse_messages: AtomicBool,
    /// Answers change requests itself; the shadow backend has no such design.
    pub accept_revisions: AtomicBool,
    /// Keeps the next message, approval or change request from arriving until released.
    pub hold_next: Mutex<Option<oneshot::Receiver<()>>>,
    /// Client request ID of every message, approval and change request, in order.
    pub sent: Mutex<Vec<String>>,
}

pub struct InterceptClient {
    inner: Arc<dyn AkortClient>,
    pub state: InterceptState,
}

/// One piece of an artifact of `total` bytes; the viewer does not trust its `sha256`.
pub fn chunk(offset: u64, data: &[u8], total: u64, final_chunk: bool) -> Chunk {
    Ok(v1::ArtifactChunk {
        offset,
        data: data.to_vec(),
        final_chunk,
        total_bytes: total,
        sha256: "a".repeat(64),
    })
}

fn whole(bytes: &[u8]) -> ArtifactReply {
    ArtifactReply::Chunks(vec![chunk(0, bytes, bytes.len() as u64, true)])
}

impl InterceptClient {
    pub fn new(inner: Arc<dyn AkortClient>) -> Self {
        Self {
            inner,
            state: InterceptState::default(),
        }
    }

    /// Serves `bundle` under its real digest from now on.
    pub fn serve(&self, bundle: &DesignBundle) {
        let mut bundles = self.state.bundles.lock();
        bundles.insert(bundle.digest(), bundle.encode());
    }

    pub fn respond(&self, reply: ArtifactReply) {
        *self.state.next_reply.lock() = Some(reply);
    }

    /// Answers the next fetch with `bundle`, whatever digest it asks for.
    pub fn respond_with(&self, bundle: &DesignBundle) {
        self.respond(whole(&bundle.encode()));
    }

    pub fn push_preview(&self, reply: v1::RenderDesignPreviewResponse) {
        self.state.previews.lock().push_back(reply);
    }

    fn reply_to(&self, request: &v1::FetchArtifactRequest) -> ArtifactReply {
        let scripted = self.state.next_reply.lock().take();
        scripted.unwrap_or_else(|| {
            let bundles = self.state.bundles.lock();
            match bundles.get(&request.expected_sha256) {
                Some(bytes) => whole(bytes),
                None => ArtifactReply::Error(ClientError::Transport("no such artifact".to_owned())),
            }
        })
    }

    /// Counts one message to an agent; `Some` when the turn it was meant for is gone.
    fn refused_message(&self) -> Option<Rpc<v1::Receipt>> {
        self.state.messages.fetch_add(1, Ordering::SeqCst);
        let refuse = self.state.refuse_messages.load(Ordering::SeqCst);
        refuse.then(|| {
            let error = ClientError::InvalidArgument("the turn already ended".to_owned());
            Box::pin(async { Err(error) }) as Rpc<v1::Receipt>
        })
    }

    fn arrive(&self, meta: Option<&v1::CommandMeta>, call: Rpc<v1::Receipt>) -> Rpc<v1::Receipt> {
        let id = meta.map(|meta| meta.client_request_id.clone());
        self.state.sent.lock().push(id.unwrap_or_default());
        match self.state.hold_next.lock().take() {
            None => call,
            Some(release) => Box::pin(async move {
                release.await.ok();
                call.await
            }),
        }
    }
}

macro_rules! delegate_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for InterceptClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn steer(&self, request: v1::SteerRequest) -> Rpc<v1::Receipt> {
                let meta = request.meta.clone();
                let call = self.refused_message().unwrap_or_else(|| self.inner.steer(request));
                self.arrive(meta.as_ref(), call)
            }

            fn send(&self, request: v1::SendRequest) -> Rpc<v1::Receipt> {
                if request.delivery_mode == Some(v1::SendDeliveryMode::Queue as i32) {
                    return self.refused_message().unwrap_or_else(|| self.inner.send(request));
                }
                let meta = request.meta.clone();
                let call = self.refused_message().unwrap_or_else(|| self.inner.send(request));
                self.arrive(meta.as_ref(), call)
            }

            fn approve_design(&self, request: v1::ApproveDesignRequest) -> Rpc<v1::Receipt> {
                self.state.approvals.lock().push(request.clone());
                let meta = request.meta.clone();
                self.arrive(meta.as_ref(), self.inner.approve_design(request))
            }

            fn revise_design(&self, request: v1::ReviseDesignRequest) -> Rpc<v1::Receipt> {
                self.state.revisions.lock().push(request.clone());
                let meta = request.meta.clone();
                let accepted = v1::Receipt {
                    client_request_id: meta.clone().unwrap_or_default().client_request_id,
                    phase: Some(v1::ReceiptPhase::Completed as i32),
                    ..Default::default()
                };
                let call = if self.state.accept_revisions.load(Ordering::SeqCst) {
                    Box::pin(async { Ok(accepted) }) as Rpc<v1::Receipt>
                } else {
                    self.inner.revise_design(request)
                };
                self.arrive(meta.as_ref(), call)
            }

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn waive_design_gate(&self, request: v1::WaiveDesignGateRequest) -> Rpc<v1::Receipt> {
                self.state.waivers.lock().push(request.clone());
                self.inner.waive_design_gate(request)
            }

            fn attach_design(&self, request: v1::AttachDesignRequest) -> Rpc<v1::Receipt> {
                self.state.attaches.lock().push(request.clone());
                self.inner.attach_design(request)
            }

            fn list_design_gates(
                &self,
                request: v1::ListDesignGatesRequest,
            ) -> Rpc<v1::ListDesignGatesResponse> {
                if self.state.refuse_gates.load(Ordering::SeqCst) {
                    let refused = ClientError::OwnerOnly("not for this device".to_owned());
                    return Box::pin(async { Err(refused) });
                }
                self.inner.list_design_gates(request)
            }

            fn render_design_preview(
                &self,
                request: v1::RenderDesignPreviewRequest,
            ) -> Rpc<v1::RenderDesignPreviewResponse> {
                self.state.preview_requests.lock().push(request);
                let reply = self.state.previews.lock().pop_front();
                Box::pin(async move {
                    reply.ok_or_else(|| ClientError::Transport("no such preview".to_owned()))
                })
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                let reply = self.reply_to(&request);
                self.state.fetches.lock().push(request);
                Box::pin(async move {
                    match reply {
                        ArtifactReply::Error(error) => Err(error),
                        ArtifactReply::Chunks(chunks) => {
                            Ok(Box::pin(tokio_stream::iter(chunks)) as ArtifactStream)
                        }
                    }
                })
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

delegate_client! {
    list_project_records(ListProjectRecordsRequest) -> ListProjectRecordsResponse;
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
    stage_batch(StageBatchRequest) -> Receipt;
    get_receipt(ReceiptQuery) -> ReceiptLookup;
    preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt;
    commit_import(CommitImportRequest) -> Receipt;
    cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt;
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
    get_design_gate(Target) -> DesignGate;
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
