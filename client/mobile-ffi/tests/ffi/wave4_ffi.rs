use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::*;
use akort_client::{
    AkortClient, ArtifactStream, ClientError, ConnectedClient, DeviceScope, Inbound, Rpc,
    ScenarioInput, ShadowBackend, StoreSnapshot, v1,
};
use akort_mobile_ffi::*;
use parking_lot::Mutex;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;

use super::support::QueueMessage;

pub(super) const TIMEOUT: Duration = Duration::from_secs(5);
const ROLE: &str = "builder";
const SCARCE_MODEL: &str = "gpt-6.3-astra";
const APPROVAL_ACCOUNT: &str = ACCOUNT_NORTH;

pub(super) fn test_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "principal-mobile".to_owned(),
        device_id: "device-ios-test".to_owned(),
    }
}

pub(super) fn ready(session: &Arc<MobileSession>) {
    session
        .wait_until(
            |s| s.connection == MobileConnectionState::Live && !s.missions.is_empty(),
            TIMEOUT,
        )
        .unwrap();
}

fn shadow_session() -> Arc<MobileSession> {
    shadow_session_on(test_scope().device_id)
}

fn shadow_session_on(device_id: String) -> Arc<MobileSession> {
    let scope = test_scope();
    let session = MobileSession::connect(
        MobileBackendMode::Shadow,
        scope.environment_id,
        scope.principal_id,
        device_id,
        None,
    )
    .unwrap();
    ready(&session);
    session
}

fn sha256_hex(bytes: &[u8]) -> String {
    akort_mesh::canon::sha256(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn wire_ref(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: ENV_LOCAL.to_owned(),
    })
}

fn completed(meta: Option<&v1::CommandMeta>, kind: &str, id: &str) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta
            .map(|m| m.client_request_id.clone())
            .unwrap_or_default(),
        target: meta.and_then(|m| m.target.clone()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        result: wire_ref(kind, id, 1),
        ..Default::default()
    }
}

fn is_completed(receipt: &MobileReceipt) -> bool {
    receipt.phase == MobileReceiptPhase::Completed
}

/// Gets the host's receipt for an answer and gives the reply that the phone sees.
pub(super) type AnswerReply =
    Box<dyn FnMut(v1::Receipt) -> Result<v1::Receipt, ClientError> + Send>;

/// Scripted responses for the RPCs the Shadow peer does not serve; everything else reaches Shadow.
#[derive(Default)]
pub(super) struct FakeState {
    tab_bindings: Mutex<Vec<v1::BrowserTabBinding>>,
    lane: Mutex<Option<v1::LaneInspection>>,
    update_status: Mutex<Option<v1::UpdateStatus>>,
    artifact: Mutex<Vec<Result<v1::ArtifactChunk, ClientError>>>,
    transcript: Mutex<Option<v1::ListTranscriptResponse>>,
    transcript_requests: Mutex<Vec<v1::ListTranscriptRequest>>,
    pub(super) answered: Mutex<Vec<v1::AnswerRequestRequest>>,
    pub(super) answer_reply: Mutex<Option<AnswerReply>>,
    adopted: Mutex<Vec<v1::AdoptAgentRequest>>,
    applied: Mutex<Vec<v1::ApplyUpdateRequest>>,
    policies: Mutex<Vec<v1::SetUpdatePolicyRequest>>,
    update_calls: Mutex<Vec<&'static str>>,
    routes: Mutex<Vec<v1::SetAgentRouteRequest>>,
    pub(super) staged: Mutex<Vec<Vec<u8>>>,
    pub(super) queued: Mutex<Vec<v1::SendRequest>>,
    pub(super) queue_mode: Mutex<QueueMode>,
    pub(super) delivered: Mutex<usize>,
    pub(super) fail_ids: Mutex<std::collections::BTreeSet<String>>,
    artifact_open_error: Mutex<Option<ClientError>>,
    docs_index_resp: Mutex<Option<v1::DocsIndexResponse>>,
    docs_index_requests: Mutex<Vec<v1::DocsIndexRequest>>,
    docs_search_resp: Mutex<Option<v1::DocsSearchResponse>>,
    docs_search_requests: Mutex<Vec<v1::DocsSearchRequest>>,
    docs_read_resp: Mutex<Option<Result<v1::DocsReadResponse, ClientError>>>,
    docs_read_requests: Mutex<Vec<v1::DocsReadRequest>>,
    docs_stale_resp: Mutex<Option<v1::DocsListStaleResponse>>,
    docs_for_files_resp: Mutex<Option<v1::DocsForFilesResponse>>,
    docs_for_files_requests: Mutex<Vec<v1::DocsForFilesRequest>>,
    docs_mark_verified_requests: Mutex<Vec<v1::DocsMarkVerifiedRequest>>,
    docs_upsert_requests: Mutex<Vec<v1::DocsUpsertRequest>>,
    docs_rebuild_requests: Mutex<Vec<v1::DocsRebuildIndexRequest>>,
    push_token_requests: Mutex<Vec<v1::RegisterPushTokenRequest>>,
    pub(super) sync_fail_next: Mutex<usize>,
    /// Once a message was sent, its receipt cannot be looked up.
    pub(super) lookups_fail_after_send: Mutex<bool>,
    no_updater: Mutex<bool>,
    queue_accept_any_fence: Mutex<bool>,
    /// The host answers a receipt lookup with neither a receipt nor its absence.
    pub(super) empty_lookups: Mutex<bool>,
    /// How the host spoils every receipt of a queued send, in replies and lookups.
    pub(super) malformed_receipts: Mutex<Malformed>,
    /// The event stream brings receipts although replies or lookups are spoiled.
    pub(super) stream_has_receipts: Mutex<bool>,
    /// The next queued sends reach the host, but their replies are lost.
    pub(super) lost_replies: Mutex<usize>,
    /// The mission's owner epoch after a change of owner; a queued send fenced on another one is refused.
    pub(super) moved_owner_epoch: Mutex<Option<u64>>,
}

fn is_receipt(frame: &v1::ServerFrame) -> bool {
    matches!(&frame.frame, Some(v1::server_frame::Frame::Delta(delta)) if delta.event.as_ref()
        .is_some_and(|event| matches!(event.change, Some(v1::event::Change::Receipt(_)))))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Malformed {
    #[default]
    Sound,
    NoPhase,
    UnknownPhase,
    OtherRequest,
}

impl Malformed {
    fn spoil(self, receipt: &mut v1::Receipt) {
        match self {
            Self::Sound => {}
            Self::NoPhase => receipt.phase = None,
            Self::UnknownPhase => receipt.phase = Some(99),
            Self::OtherRequest => receipt.client_request_id = "another-request".into(),
        }
    }
}

/// How the fake answers a queued `Send`: pass to Shadow, hold until released, or lose every send.
#[derive(Default)]
pub(super) enum QueueMode {
    #[default]
    Delegate,
    Gate {
        entered: std::sync::mpsc::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
    Fail,
}

struct FakeClient {
    inner: Arc<dyn AkortClient>,
    state: Arc<FakeState>,
}

macro_rules! delegate {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        $(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.inner.$method(request)
            }
        )*
    };
}

fn ready_rpc<T: Send + 'static>(value: Result<T, ClientError>) -> Rpc<T> {
    Box::pin(async move { value })
}

impl FakeClient {
    fn update_receipt(
        &self,
        call: &'static str,
        meta: Option<&v1::CommandMeta>,
    ) -> Rpc<v1::Receipt> {
        self.state.update_calls.lock().push(call);
        ready_rpc(Ok(completed(meta, "update", call)))
    }
}

impl AkortClient for FakeClient {
    delegate! {
        list_imports(ListImportsRequest) -> ListImportsResponse;
        list_import_items(ListImportItemsRequest) -> ListImportItemsResponse;
        list_missions(ListMissionsRequest) -> ListMissionsResponse;
        list_waves(ListWavesRequest) -> ListWavesResponse;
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
        preview_import(PreviewImportRequest) -> Receipt;
        stage_import(StageImportRequest) -> Receipt;
        commit_import(CommitImportRequest) -> Receipt;
        cancel_import(CancelImportRequest) -> Receipt;
        remove_import(RemoveImportRequest) -> Receipt;
        create_mission(CreateMissionRequest) -> Receipt;
        archive_mission(ArchiveMissionRequest) -> Receipt;
        edit_queue(EditQueueRequest) -> Receipt;
        steer(SteerRequest) -> Receipt;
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
        bind_tab(BindTabRequest) -> Receipt;
        unbind_tab(UnbindTabRequest) -> Receipt;
        invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
        mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
        revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt;
    }

    fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
        let mut fail_next = self.state.sync_fail_next.lock();
        if *fail_next > 0 {
            *fail_next -= 1;
            return ready_rpc(Err(ClientError::Transport("injected link drop".into())));
        }
        drop(fail_next);
        let (opening, state) = (self.inner.sync_events(outbound), self.state.clone());
        Box::pin(async move {
            let frames = opening.await?.filter(move |frame| {
                let is_spoiled = *state.malformed_receipts.lock() != Malformed::Sound
                    || *state.lookups_fail_after_send.lock();
                let is_held = is_spoiled && !*state.stream_has_receipts.lock();
                !is_held || !frame.as_ref().is_ok_and(is_receipt)
            });
            Ok(Box::pin(frames) as Inbound)
        })
    }

    fn shutdown(&self) {
        self.inner.shutdown();
    }

    fn list_transcript(
        &self,
        request: v1::ListTranscriptRequest,
    ) -> Rpc<v1::ListTranscriptResponse> {
        self.state.transcript_requests.lock().push(request.clone());
        match self.state.transcript.lock().clone() {
            Some(response) => ready_rpc(Ok(response)),
            None => self.inner.list_transcript(request),
        }
    }

    fn list_project_records(
        &self,
        request: v1::ListProjectRecordsRequest,
    ) -> Rpc<v1::ListProjectRecordsResponse> {
        self.inner.list_project_records(request)
    }

    fn list_scheduled_tasks(
        &self,
        request: v1::ListScheduledTasksRequest,
    ) -> Rpc<v1::ListScheduledTasksResponse> {
        self.inner.list_scheduled_tasks(request)
    }

    fn answer_request(&self, request: v1::AnswerRequestRequest) -> Rpc<v1::Receipt> {
        let receipt = completed(request.meta.as_ref(), "requests", &request.request_id);
        self.state.answered.lock().push(request);
        let reply = match self.state.answer_reply.lock().as_mut() {
            Some(reply) => reply(receipt),
            None => Ok(receipt),
        };
        ready_rpc(reply)
    }

    fn lane_inspect(&self, _target: v1::Target) -> Rpc<v1::LaneInspection> {
        ready_rpc(
            self.state
                .lane
                .lock()
                .clone()
                .ok_or_else(|| ClientError::NotFound("lane".into())),
        )
    }

    fn adopt_agent(&self, request: v1::AdoptAgentRequest) -> Rpc<v1::Receipt> {
        let node_id = request
            .meta
            .as_ref()
            .and_then(|m| m.target.as_ref())
            .and_then(|t| t.node_id.clone())
            .unwrap_or_default();
        let receipt = completed(request.meta.as_ref(), "plan_adoptions", &node_id);
        self.state.adopted.lock().push(request);
        ready_rpc(Ok(receipt))
    }

    fn list_tab_bindings(
        &self,
        _request: v1::ListTabBindingsRequest,
    ) -> Rpc<v1::ListTabBindingsResponse> {
        ready_rpc(Ok(v1::ListTabBindingsResponse {
            rows: self.state.tab_bindings.lock().clone(),
            page: Some(v1::PageInfo::default()),
            at: None,
        }))
    }

    fn get_update_status(&self, request: v1::GetUpdateStatusRequest) -> Rpc<v1::UpdateStatus> {
        if *self.state.no_updater.lock() {
            return ready_rpc(Err(ClientError::IncompatibleProtocol("no updater".into())));
        }
        match self.state.update_status.lock().clone() {
            Some(status) => ready_rpc(Ok(status)),
            None => self.inner.get_update_status(request),
        }
    }

    fn check_for_update(&self, request: v1::CheckForUpdateRequest) -> Rpc<v1::Receipt> {
        self.update_receipt("check_for_update", request.meta.as_ref())
    }

    fn stage_update(&self, request: v1::StageUpdateRequest) -> Rpc<v1::Receipt> {
        self.update_receipt("stage_update", request.meta.as_ref())
    }

    fn apply_update(&self, request: v1::ApplyUpdateRequest) -> Rpc<v1::Receipt> {
        let receipt = self.update_receipt("apply_update", request.meta.as_ref());
        self.state.applied.lock().push(request);
        receipt
    }

    fn cancel_update(&self, request: v1::CancelUpdateRequest) -> Rpc<v1::Receipt> {
        self.update_receipt("cancel_update", request.meta.as_ref())
    }

    fn set_update_policy(&self, request: v1::SetUpdatePolicyRequest) -> Rpc<v1::Receipt> {
        let receipt = self.update_receipt("set_update_policy", request.meta.as_ref());
        self.state.policies.lock().push(request);
        receipt
    }

    fn set_agent_route(&self, request: v1::SetAgentRouteRequest) -> Rpc<v1::Receipt> {
        self.state.routes.lock().push(request.clone());
        self.inner.set_agent_route(request)
    }

    fn stage_batch(&self, request: v1::StageBatchRequest) -> Rpc<v1::Receipt> {
        self.state.staged.lock().push(request.chunk.clone());
        self.inner.stage_batch(request)
    }

    fn get_receipt(&self, query: v1::ReceiptQuery) -> Rpc<v1::ReceiptLookup> {
        let is_sent = |id: &str| {
            let queued = self.state.queued.lock();
            queued
                .iter()
                .any(|sent| sent.meta.as_ref().unwrap().client_request_id == id)
        };
        if *self.state.lookups_fail_after_send.lock() && is_sent(&query.client_request_id) {
            return ready_rpc(Err(ClientError::Transport("link down".into())));
        }
        if *self.state.empty_lookups.lock() {
            return ready_rpc(Ok(v1::ReceiptLookup::default()));
        }
        let malformed = *self.state.malformed_receipts.lock();
        let lookup = self.inner.get_receipt(query);
        Box::pin(async move {
            let mut answer = lookup.await?;
            if let Some(v1::receipt_lookup::Lookup::Receipt(receipt)) = &mut answer.lookup {
                malformed.spoil(receipt);
            }
            Ok(answer)
        })
    }

    fn send(&self, request: v1::SendRequest) -> Rpc<v1::Receipt> {
        if request.delivery_mode != Some(v1::SendDeliveryMode::Queue as i32) {
            return self.inner.send(request);
        }
        self.state.queued.lock().push(request.clone());
        if *self.state.queue_accept_any_fence.lock() {
            *self.state.delivered.lock() += 1;
            return ready_rpc(Ok(completed(
                request.meta.as_ref(),
                "queue_item",
                "q-fenced",
            )));
        }
        let id = request
            .meta
            .as_ref()
            .map(|m| m.client_request_id.clone())
            .unwrap_or_default();
        if self.state.fail_ids.lock().contains(&id) {
            return ready_rpc(Err(ClientError::Transport("reply lost".into())));
        }
        if let Some(current) = *self.state.moved_owner_epoch.lock() {
            let target = request.meta.as_ref().and_then(|m| m.target.clone());
            if target.as_ref().map(|t| t.owner_epoch) != Some(current) {
                return ready_rpc(Ok(v1::Receipt {
                    client_request_id: id,
                    target,
                    phase: Some(v1::ReceiptPhase::Rejected as i32),
                    revision: current,
                    issue: Some(v1::Issue {
                        code: Some(v1::IssueCode::RevisionConflict as i32),
                        current_revision: Some(current),
                        ..Default::default()
                    }),
                    ..Default::default()
                }));
            }
        }
        let mode = std::mem::take(&mut *self.state.queue_mode.lock());
        let state = self.state.clone();
        let deliver = move |call: Rpc<v1::Receipt>| -> Rpc<v1::Receipt> {
            Box::pin(async move {
                let mut receipt = call.await?;
                state.malformed_receipts.lock().spoil(&mut receipt);
                *state.delivered.lock() += 1;
                let mut lost = state.lost_replies.lock();
                if *lost > 0 {
                    *lost -= 1;
                    return Err(ClientError::Transport("reply lost".into()));
                }
                Ok(receipt)
            })
        };
        match mode {
            QueueMode::Delegate => deliver(self.inner.send(request)),
            QueueMode::Fail => {
                *self.state.queue_mode.lock() = QueueMode::Fail;
                ready_rpc(Err(ClientError::Transport("reply lost".into())))
            }
            QueueMode::Gate { entered, release } => {
                let inner = self.inner.clone();
                Box::pin(async move {
                    let _ = entered.send(());
                    let _ = release.await;
                    deliver(inner.send(request)).await
                })
            }
        }
    }

    fn docs_index(&self, request: v1::DocsIndexRequest) -> Rpc<v1::DocsIndexResponse> {
        self.state.docs_index_requests.lock().push(request.clone());
        match self.state.docs_index_resp.lock().clone() {
            Some(resp) => ready_rpc(Ok(resp)),
            None => self.inner.docs_index(request),
        }
    }

    fn docs_for_files(&self, request: v1::DocsForFilesRequest) -> Rpc<v1::DocsForFilesResponse> {
        self.state
            .docs_for_files_requests
            .lock()
            .push(request.clone());
        match self.state.docs_for_files_resp.lock().clone() {
            Some(resp) => ready_rpc(Ok(resp)),
            None => self.inner.docs_for_files(request),
        }
    }

    fn docs_search(&self, request: v1::DocsSearchRequest) -> Rpc<v1::DocsSearchResponse> {
        self.state.docs_search_requests.lock().push(request.clone());
        match self.state.docs_search_resp.lock().clone() {
            Some(resp) => ready_rpc(Ok(resp)),
            None => self.inner.docs_search(request),
        }
    }

    fn docs_read(&self, request: v1::DocsReadRequest) -> Rpc<v1::DocsReadResponse> {
        self.state.docs_read_requests.lock().push(request.clone());
        match self.state.docs_read_resp.lock().clone() {
            Some(result) => ready_rpc(result),
            None => self.inner.docs_read(request),
        }
    }

    fn docs_list_stale(&self, request: v1::DocsListStaleRequest) -> Rpc<v1::DocsListStaleResponse> {
        match self.state.docs_stale_resp.lock().clone() {
            Some(resp) => ready_rpc(Ok(resp)),
            None => self.inner.docs_list_stale(request),
        }
    }

    fn docs_mark_verified(&self, request: v1::DocsMarkVerifiedRequest) -> Rpc<v1::Receipt> {
        let receipt = completed(request.meta.as_ref(), "doc", &request.doc_id);
        self.state.docs_mark_verified_requests.lock().push(request);
        ready_rpc(Ok(receipt))
    }

    fn docs_upsert(&self, request: v1::DocsUpsertRequest) -> Rpc<v1::Receipt> {
        let receipt = completed(request.meta.as_ref(), "doc", &request.rel_path);
        self.state.docs_upsert_requests.lock().push(request);
        ready_rpc(Ok(receipt))
    }

    fn docs_rebuild_index(&self, request: v1::DocsRebuildIndexRequest) -> Rpc<v1::Receipt> {
        let receipt = completed(request.meta.as_ref(), "docs_index", "rebuilt");
        self.state.docs_rebuild_requests.lock().push(request);
        ready_rpc(Ok(receipt))
    }

    fn register_push_token(&self, request: v1::RegisterPushTokenRequest) -> Rpc<v1::Receipt> {
        let receipt = completed(request.meta.as_ref(), "push_tokens", &request.device_id);
        self.state.push_token_requests.lock().push(request);
        ready_rpc(Ok(receipt))
    }

    fn fetch_artifact(&self, _request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
        if let Some(error) = self.state.artifact_open_error.lock().take() {
            return ready_rpc(Err(error));
        }
        let chunks = std::mem::take(&mut *self.state.artifact.lock());
        ready_rpc(Ok(Box::pin(tokio_stream::iter(chunks)) as ArtifactStream))
    }
}

/// A non-Shadow session (no `ShadowControls`) over a Shadow world with scripted Wave 4 RPCs.
pub(super) fn fake_session(
    state: Arc<FakeState>,
) -> (Arc<MobileSession>, akort_client::ShadowControls) {
    let (connected, controls) = fake_client(state);
    let session = session_on(connected, Arc::new(MobileDeviceStorage::in_memory()));
    ready(&session);
    (session, controls)
}

pub(super) fn session_on(
    host: ConnectedClient,
    storage: Arc<MobileDeviceStorage>,
) -> Arc<MobileSession> {
    MobileSession::from_connected(host, test_scope(), storage, DEFAULT_MAX_ROWS).unwrap()
}

pub(super) fn fake_client(
    state: Arc<FakeState>,
) -> (ConnectedClient, akort_client::ShadowControls) {
    let (backend, controls) = ShadowBackend::atlas();
    let backend = backend.with_device_id(test_scope().device_id);
    let connected = ConnectedClient {
        client: Arc::new(FakeClient {
            inner: Arc::new(backend),
            state,
        }),
        shadow: None,
        host_pins: None,
        mesh: None,
    };
    (connected, controls)
}

fn source_input(id: &str, identity: &str, priority: u32) -> MobileAccountSourceInput {
    MobileAccountSourceInput {
        id: Some(id.to_owned()),
        revision: 0,
        kind: MobileAccountSourceKind::Custom,
        harness_key: "local_v1".to_owned(),
        label: format!("Source {id}"),
        priority,
        enabled: true,
        base_url: Some("https://proxy.example:8443".to_owned()),
        secret_ref: None,
        upstream_identity: identity.to_owned(),
        refresh_owner: MobileAccountRefreshOwner::None,
        home_path: None,
        generation: 1,
        client_key_ref: None,
    }
}

fn source_row<'a>(page: &'a MobileAccountSourcesPage, id: &str) -> &'a MobileAccountSourceRow {
    page.rows
        .iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("{id} listed: {:?}", page.rows))
}

#[test]
fn wave4_constants_match_the_shared_caps() {
    assert_eq!(DEFAULT_MAX_ROWS, 200);
    assert_eq!(MAX_MOBILE_ARTIFACT_BYTES, 16 * 1024 * 1024);
    assert_eq!(MAX_MOBILE_ATTACHMENTS_PER_ITEM, 16);
    assert_eq!(MAX_MOBILE_ATTACHMENT_METADATA_BYTES, 1024);
    assert_eq!(MAX_MOBILE_TRANSCRIPT_ATTACHMENTS_BYTES, 16 * 1024);
}

#[test]
fn account_sources_add_list_enable_reorder_and_remove_against_shadow() {
    let on_a_phone = shadow_session().add_account_source(source_input("src-a", "u-a", 0));
    assert!(
        matches!(on_a_phone, Err(MobileError::Unauthorized { .. })),
        "only the owner's own device manages accounts: {on_a_phone:?}"
    );

    let session = shadow_session_on("device-desktop".to_owned());
    for (id, identity, priority) in [("src-a", "u-a", 0), ("src-b", "u-b", 1)] {
        let added = session
            .add_account_source(source_input(id, identity, priority))
            .unwrap();
        assert!(is_completed(&added), "{added:?}");
    }

    let page = session.refresh_account_sources(None).unwrap();
    assert!(page.complete);
    let a = source_row(&page, "src-a");
    assert_eq!(
        (a.kind, a.refresh_owner, a.enabled, a.generation),
        (
            MobileAccountSourceKind::Custom,
            MobileAccountRefreshOwner::None,
            true,
            1
        )
    );
    assert_eq!(a.base_url.as_deref(), Some("https://proxy.example:8443"));
    let snap = session
        .wait_until(
            |s| {
                ["src-a", "src-b"]
                    .iter()
                    .all(|id| s.account_sources.iter().any(|r| r.id == *id))
            },
            TIMEOUT,
        )
        .unwrap();
    assert!(
        snap.account_sources
            .iter()
            .any(|r| r.id == ACCOUNT_STUDIO_GPU)
    );

    let disabled = session
        .set_account_source_enabled("src-a".to_owned(), false)
        .unwrap();
    assert!(is_completed(&disabled), "{disabled:?}");
    let page = session.refresh_account_sources(None).unwrap();
    assert!(!source_row(&page, "src-a").enabled);
    assert!(matches!(
        session.set_account_source_enabled("src-missing".to_owned(), true),
        Err(MobileError::NotFound { .. })
    ));

    let mut relabeled = source_input("src-b", "u-b", 1);
    relabeled.label = "Renamed".to_owned();
    let updated = session.update_account_source(relabeled).unwrap();
    assert!(is_completed(&updated), "{updated:?}");

    let reordered = session
        .reorder_account_sources(
            "local_v1".to_owned(),
            vec![
                "src-b".to_owned(),
                "src-a".to_owned(),
                ACCOUNT_STUDIO_GPU.to_owned(),
            ],
        )
        .unwrap();
    assert!(is_completed(&reordered), "{reordered:?}");
    let page = session.refresh_account_sources(None).unwrap();
    assert_eq!(source_row(&page, "src-b").priority, 0);
    assert_eq!(source_row(&page, "src-a").priority, 1);
    assert_eq!(source_row(&page, ACCOUNT_STUDIO_GPU).priority, 2);

    let partial = session
        .reorder_account_sources(
            "local_v1".to_owned(),
            vec!["src-a".to_owned(), ACCOUNT_STUDIO_GPU.to_owned()],
        )
        .unwrap();
    assert_eq!(partial.phase, MobileReceiptPhase::Rejected);

    let removed = session.remove_account_source("src-b".to_owned()).unwrap();
    assert!(is_completed(&removed), "{removed:?}");
    let page = session.refresh_account_sources(None).unwrap();
    assert!(!source_row(&page, "src-b").enabled, "removal disables");
}

fn quota(account_key: &str, window_key: &str, used: f64) -> (String, v1::QuotaWindow) {
    let id = format!("quota-{account_key}-{window_key}");
    (
        id.clone(),
        v1::QuotaWindow {
            r#ref: wire_ref("quota", &id, 1),
            account_key: account_key.to_owned(),
            window_key: window_key.to_owned(),
            used_fraction: used,
            resets_at: Some(prost_types::Timestamp {
                seconds: 1_800_000_000,
                nanos: 0,
            }),
            measured_at: None,
        },
    )
}

#[test]
fn account_source_rows_join_5h_7d_windows_cooldown_and_pins_from_the_client() {
    let source = v1::AccountSource {
        r#ref: wire_ref("account_sources", "src-north", 3),
        kind: Some(v1::AccountSourceKind::Cliproxy as i32),
        harness_key: "codex".to_owned(),
        label: "North".to_owned(),
        priority: 2,
        enabled: true,
        upstream_identity: "north".to_owned(),
        refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
        generation: 3,
        ..Default::default()
    };
    let account = v1::Account {
        r#ref: wire_ref("account", "codex:north", 1),
        harness_key: "codex".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    };
    let pin = v1::Pin {
        agent_id: "agent-1".to_owned(),
        account_key: "codex:north".to_owned(),
        ..Default::default()
    };
    let snap = StoreSnapshot {
        account_sources: Arc::new([("src-north".to_owned(), source)].into()),
        accounts: Arc::new([("codex:north".to_owned(), account)].into()),
        quotas: Arc::new(
            [
                quota("codex:north", "five_hour", 0.25),
                quota("codex:north", "weekly", 0.75),
                quota("codex:other", "5h", 0.5),
            ]
            .into(),
        ),
        pins: Arc::new([("agent-1".to_owned(), pin)].into()),
        ..Default::default()
    };

    let projected = project_store_snapshot(&snap, false, DEFAULT_MAX_ROWS);
    let row = &projected.account_sources[0];
    assert_eq!(
        (row.id.as_str(), row.kind, row.priority, row.generation),
        ("src-north", MobileAccountSourceKind::CliProxy, 2, 3)
    );
    assert_eq!(row.account_id.as_deref(), Some("codex:north"));
    assert_eq!(
        row.account_status,
        Some(MobileAccountLifecycleStatus::Cooldown)
    );
    assert_eq!(row.in_cooldown, Some(true));
    assert_eq!(row.active_pins, 1);
    assert_eq!(row.window_5h.as_ref().map(|w| w.used_fraction), Some(0.25));
    assert_eq!(row.window_7d.as_ref().map(|w| w.used_fraction), Some(0.75));
    assert_eq!(
        row.window_5h.as_ref().and_then(|w| w.resets_at_ms),
        Some(1_800_000_000_000)
    );
    assert_eq!(row.quotas.len(), 2, "only the joined account's windows");

    let bounded = project_store_snapshot(
        &StoreSnapshot {
            account_sources: Arc::new(
                (0..3)
                    .map(|i| {
                        let id = format!("src-{i}");
                        let s = v1::AccountSource {
                            r#ref: wire_ref("account_sources", &id, 1),
                            ..Default::default()
                        };
                        (id, s)
                    })
                    .collect(),
            ),
            ..Default::default()
        },
        false,
        2,
    );
    assert_eq!(bounded.account_sources.len(), 2);
    assert!(bounded.truncated);
}

#[test]
fn scarce_model_approval_is_typed_then_approved_or_denied_and_policy_round_trips() {
    let session = shadow_session();
    let controls = session.shadow_controls().unwrap();
    let seed = |request_id: &str| {
        let controls = controls.clone();
        let request_id = request_id.to_owned();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(controls.inject(ScenarioInput::SeedModelApprovalPending {
                request_id,
                agent_id: AGENT_MAP_VIEW.to_owned(),
                mission_id: MISSION_LIVE.to_owned(),
                role_key: ROLE.to_owned(),
                model_key: SCARCE_MODEL.to_owned(),
                account_id: APPROVAL_ACCOUNT.to_owned(),
                account_generation: 1,
                policy_revision: 1,
            }))
            .unwrap();
    };

    session.open_mission_tree(MISSION_LIVE.to_owned(), AGENT_COORDINATOR.to_owned());
    seed("appr-1");
    let snap = session
        .wait_until(
            |s| {
                s.needs_you
                    .iter()
                    .any(|r| r.request_id == "appr-1" && r.agent_title.is_some())
            },
            TIMEOUT,
        )
        .unwrap();
    let card = snap
        .needs_you
        .iter()
        .find(|r| r.request_id == "appr-1")
        .unwrap();
    assert_eq!(card.typed_kind, MobileNeedsYouKind::ModelApproval);
    assert_eq!(card.mission_id.as_deref(), Some(MISSION_LIVE));
    assert!(card.agent_title.is_some());
    assert!(card.browser_origin.is_none());
    let detail = card.model_approval.clone().expect("model approval detail");
    assert_eq!(detail.role_key, ROLE);
    assert_eq!(detail.binding.selected_model, SCARCE_MODEL);
    assert_eq!(detail.binding.account_id, APPROVAL_ACCOUNT);

    let approved = session
        .approve_model("appr-1".to_owned(), detail.binding.clone())
        .unwrap();
    assert!(is_completed(&approved), "{approved:?}");
    session
        .wait_until(
            |s| !s.needs_you.iter().any(|r| r.request_id == "appr-1"),
            TIMEOUT,
        )
        .unwrap();

    seed("appr-2");
    session
        .wait_until(
            |s| s.needs_you.iter().any(|r| r.request_id == "appr-2"),
            TIMEOUT,
        )
        .unwrap();
    let denied = session.deny_model("appr-2".to_owned()).unwrap();
    assert!(is_completed(&denied), "{denied:?}");
    let unknown = session.deny_model("appr-nope".to_owned()).unwrap();
    assert_eq!(unknown.phase, MobileReceiptPhase::Rejected);

    let scarce = session
        .get_model_approval_policy(ROLE.to_owned(), SCARCE_MODEL.to_owned())
        .unwrap();
    assert!(scarce.require_owner_approval);
    assert_eq!(scarce.policy_revision, 1);
    let set = session
        .set_model_approval_policy(MobileModelApprovalPolicy {
            role_key: ROLE.to_owned(),
            model_key: "haiku".to_owned(),
            require_owner_approval: true,
            min_remaining_quota_pct: Some(10),
            policy_revision: 1,
        })
        .unwrap();
    assert!(is_completed(&set), "{set:?}");
    assert_eq!(set.revision, 2);
    let read_back = session
        .get_model_approval_policy(ROLE.to_owned(), "haiku".to_owned())
        .unwrap();
    assert_eq!(read_back.min_remaining_quota_pct, Some(10));
    let snap = session
        .wait_until(|s| !s.model_approval_policies.is_empty(), TIMEOUT)
        .unwrap();
    assert!(
        snap.model_approval_policies
            .iter()
            .any(|p| p.model_key == "haiku")
    );
}

fn tab_binding(id: &str, approval: v1::ExternalOriginApproval) -> v1::BrowserTabBinding {
    v1::BrowserTabBinding {
        r#ref: wire_ref("tab_binding", id, 2),
        actor_id: AGENT_MAP_VIEW.to_owned(),
        mission_id: MISSION_LIVE.to_owned(),
        profile_id: "profile-1".to_owned(),
        tab_id: format!("tab-{id}"),
        frame_id: "frame-0".to_owned(),
        document_id: "doc-1".to_owned(),
        origin: "https://maps.example".to_owned(),
        attachment: Some(v1::BrowserTabAttachment::UserAttached as i32),
        external_origin_approval: Some(approval as i32),
    }
}

#[test]
fn browser_origin_cards_project_their_binding_and_answers_reach_the_wire() {
    let request = v1::OwnerRequest {
        r#ref: wire_ref("requests", "req-origin", 1),
        source_id: "agent-x".to_owned(),
        blocking: true,
        source_mission_id: Some(MISSION_LIVE.to_owned()),
        source_mission_title: Some("Live courier".to_owned()),
        body: Some(v1::owner_request::Body::BrowserOrigin(
            v1::BrowserOriginApprovalBody {
                binding: Some(tab_binding("bind-1", v1::ExternalOriginApproval::Pending)),
                tool: Some(v1::BrowserTool::Navigate as i32),
                target_origin: "https://pay.example".to_owned(),
                summary: "Open the payment page".to_owned(),
            },
        )),
        ..Default::default()
    };
    let snap = StoreSnapshot {
        requests: Arc::new([("req-origin".to_owned(), request)].into()),
        ..Default::default()
    };
    let projected = project_store_snapshot(&snap, false, DEFAULT_MAX_ROWS);
    let card = &projected.needs_you[0];
    assert_eq!(card.typed_kind, MobileNeedsYouKind::BrowserOrigin);
    assert_eq!(card.mission_title.as_deref(), Some("Live courier"));
    let detail = card.browser_origin.as_ref().expect("browser origin detail");
    assert_eq!(detail.tool, "Navigate");
    assert_eq!(detail.target_origin, "https://pay.example");
    let binding = detail.binding.as_ref().unwrap();
    assert_eq!(
        (binding.attachment, binding.external_origin_approval),
        (
            MobileBrowserTabAttachment::UserAttached,
            MobileExternalOriginApproval::Pending
        )
    );

    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let receipt = session
        .answer_browser_origin_approval("req-origin".to_owned(), MobileApprovalDecision::Deny)
        .unwrap();
    assert!(is_completed(&receipt));
    let answered = state.answered.lock();
    assert_eq!(answered[0].request_id, "req-origin");
    assert_eq!(
        answered[0].answer.as_ref().and_then(|a| a.answer.clone()),
        Some(v1::request_answer::Answer::Approval(
            v1::ApprovalDecision::Deny as i32
        ))
    );
}

#[test]
fn tab_bindings_refresh_into_the_page_and_the_snapshot() {
    let state = Arc::new(FakeState::default());
    *state.tab_bindings.lock() = vec![
        tab_binding("bind-1", v1::ExternalOriginApproval::Approved),
        tab_binding("bind-2", v1::ExternalOriginApproval::NotRequired),
    ];
    let (session, _) = fake_session(state);
    let page = session.refresh_tab_bindings(None).unwrap();
    assert!(page.complete);
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.rows[0].id, "bind-1");
    assert_eq!(page.rows[0].revision, 2);
    assert_eq!(
        page.rows[0].external_origin_approval,
        MobileExternalOriginApproval::Approved
    );
    let snap = session.snapshot();
    assert_eq!(snap.tab_bindings.len(), 2);
    assert_eq!(snap.tab_bindings[1].tab_id, "tab-bind-2");
}

fn attachment(id: &str, sha256: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.to_owned(),
        media_type: "image/png".to_owned(),
        byte_size: 2048,
        sha256: sha256.to_owned(),
        name: format!("{id}.png"),
        width: Some(640),
        height: Some(480),
        artifact: wire_ref("artifact", &format!("art-{id}"), 1),
    }
}

fn transcript_item(ordinal: u64, attachments: Vec<v1::Attachment>) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: wire_ref("transcript_item", &format!("ti-{ordinal}"), 1),
        thread_id: THREAD_MAP_VIEW.to_owned(),
        turn_id: "turn-1".to_owned(),
        wave_id: String::new(),
        ordinal,
        occurred_at: None,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: AGENT_MAP_VIEW.to_owned(),
            text: format!("item {ordinal}"),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
            author_label: Some("Map view".to_owned()),
        })),
        attachments,
        citations: Vec::new(),
    }
}

#[test]
fn transcript_projection_keeps_attachment_metadata_only_and_drops_cap_violations() {
    let digest = "a".repeat(64);
    let ok = project_transcript_item(&transcript_item(1, vec![attachment("a1", &digest)]));
    assert_eq!(
        ok.body,
        MobileTranscriptBody::Text {
            author_id: AGENT_MAP_VIEW.to_owned(),
            author_role: Some("Agent".to_owned()),
            author_label: Some("Map view".to_owned()),
            text: "item 1".to_owned(),
            continuation_id: None,
        }
    );
    assert_eq!(
        ok.attachments,
        vec![MobileAttachment {
            id: "a1".to_owned(),
            media_type: "image/png".to_owned(),
            byte_size: 2048,
            sha256: digest.clone(),
            name: "a1.png".to_owned(),
            width: Some(640),
            height: Some(480),
            artifact_id: Some("art-a1".to_owned()),
        }]
    );

    let too_many: Vec<_> = (0..20)
        .map(|i| attachment(&format!("a{i}"), &digest))
        .collect();
    let capped = project_transcript_item(&transcript_item(2, too_many));
    assert_eq!(capped.attachments.len(), MAX_MOBILE_ATTACHMENTS_PER_ITEM);

    let mixed = vec![
        attachment("good", &digest),
        attachment("bad-digest", "NOT-HEX"),
        attachment("good", &digest),
        attachment("huge", &digest).tap_name("x".repeat(2 * MAX_MOBILE_ATTACHMENT_METADATA_BYTES)),
    ];
    let cleaned = project_transcript_item(&transcript_item(3, mixed));
    assert_eq!(
        cleaned
            .attachments
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["good"],
        "invalid, duplicate and oversized metadata is dropped"
    );
}

trait TapName {
    fn tap_name(self, name: String) -> Self;
}

impl TapName for v1::Attachment {
    fn tap_name(mut self, name: String) -> Self {
        self.name = name;
        self
    }
}

#[test]
fn bounded_transcript_reads_project_pages_and_propagate_strict_rejection() {
    let digest = "b".repeat(64);
    let state = Arc::new(FakeState::default());
    *state.transcript.lock() = Some(v1::ListTranscriptResponse {
        rows: vec![
            transcript_item(4, vec![attachment("a1", &digest)]),
            transcript_item(5, Vec::new()),
        ],
        page: Some(v1::PageInfo {
            next_page_token: String::new(),
            has_more: true,
            total_count_hint: None,
        }),
        at: None,
        next_after_ordinal: Some(5),
    });
    let (session, _) = fake_session(state.clone());
    let page = session
        .list_transcript_page(
            THREAD_MAP_VIEW.to_owned(),
            10,
            String::new(),
            Some(3),
            None,
            Some(1500),
            Some(2),
        )
        .unwrap();
    assert_eq!(
        page.items.iter().map(|i| i.ordinal).collect::<Vec<_>>(),
        [4, 5]
    );
    assert!(page.has_more && page.truncated);
    assert_eq!(page.next_after_ordinal, Some(5));
    assert_eq!(
        page.items[0].attachments[0].artifact_id.as_deref(),
        Some("art-a1")
    );

    assert!(matches!(
        session.list_transcript_page(
            THREAD_MAP_VIEW.to_owned(),
            10,
            String::new(),
            Some(1),
            Some(2),
            None,
            None
        ),
        Err(MobileError::InvalidArgument { .. })
    ));

    let over_cap: Vec<_> = (0..17)
        .map(|i| attachment(&format!("x{i}"), &digest))
        .collect();
    *state.transcript.lock() = Some(v1::ListTranscriptResponse {
        rows: vec![transcript_item(6, over_cap)],
        ..Default::default()
    });
    assert!(matches!(
        session.list_transcript_page(
            THREAD_MAP_VIEW.to_owned(),
            10,
            String::new(),
            None,
            Some(1),
            None,
            None
        ),
        Err(MobileError::InvalidArgument { .. })
    ));
}

fn chunk(
    offset: u64,
    data: &[u8],
    total: u64,
    sha: &str,
    last: bool,
) -> Result<v1::ArtifactChunk, ClientError> {
    Ok(v1::ArtifactChunk {
        offset,
        data: data.to_vec(),
        final_chunk: last,
        total_bytes: total,
        sha256: sha.to_owned(),
    })
}

#[test]
fn fetch_artifact_streams_under_the_cap_and_verifies_framing_and_digest() {
    let bytes = b"hello artifact bytes".to_vec();
    let sha = sha256_hex(&bytes);
    let total = bytes.len() as u64;
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let fetch = |chunks: Vec<Result<v1::ArtifactChunk, ClientError>>, max: Option<u64>| {
        *state.artifact.lock() = chunks;
        session.fetch_artifact("art-1".to_owned(), sha.clone(), max)
    };

    let fetched = fetch(
        vec![
            chunk(0, &bytes[..5], total, &sha, false),
            chunk(5, &bytes[5..], total, &sha.to_uppercase(), true),
        ],
        None,
    )
    .unwrap();
    assert_eq!(fetched.bytes, bytes);
    assert_eq!(
        (fetched.total_bytes, fetched.sha256.as_str()),
        (total, sha.as_str())
    );

    let over = fetch(vec![chunk(0, &bytes, total, &sha, true)], Some(total - 1));
    assert!(
        matches!(over, Err(MobileError::InvalidArgument { .. })),
        "{over:?}"
    );
    let zero = fetch(Vec::new(), Some(0));
    assert!(matches!(zero, Err(MobileError::InvalidArgument { .. })));

    let other = "c".repeat(64);
    let header = fetch(vec![chunk(0, &bytes, total, &other, true)], None);
    assert!(
        matches!(header, Err(MobileError::Conflict { .. })),
        "{header:?}"
    );
    let mut tampered = bytes.clone();
    tampered[0] ^= 1;
    let body = fetch(vec![chunk(0, &tampered, total, &sha, true)], None);
    assert!(
        matches!(body, Err(MobileError::Conflict { .. })),
        "{body:?}"
    );

    let gap = fetch(
        vec![
            chunk(0, &bytes[..5], total, &sha, false),
            chunk(6, &bytes[6..], total, &sha, true),
        ],
        None,
    );
    assert!(matches!(gap, Err(MobileError::Transport { .. })), "{gap:?}");
    let short = fetch(vec![chunk(0, &bytes[..5], total, &sha, true)], None);
    assert!(
        matches!(short, Err(MobileError::Transport { .. })),
        "{short:?}"
    );
    let overflow = fetch(vec![chunk(0, &bytes, total - 2, &sha, true)], None);
    assert!(
        matches!(overflow, Err(MobileError::Transport { .. })),
        "{overflow:?}"
    );
    let truncated = fetch(vec![chunk(0, &bytes[..5], total, &sha, false)], None);
    assert!(
        matches!(truncated, Err(MobileError::Transport { .. })),
        "{truncated:?}"
    );
    let peer = fetch(vec![Err(ClientError::Transport("reset".into()))], None);
    assert!(matches!(peer, Err(MobileError::Transport { .. })));

    let bad_digest = session.fetch_artifact("art-1".to_owned(), "nope".to_owned(), None);
    assert!(matches!(
        bad_digest,
        Err(MobileError::InvalidArgument { .. })
    ));
}

fn inject(controls: &akort_client::ShadowControls, input: ScenarioInput) {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(controls.inject(input))
        .unwrap();
}

#[test]
fn design_gate_attach_approve_revise_waive_against_shadow() {
    let session = shadow_session();
    let controls = session.shadow_controls().unwrap();
    let digest = "d".repeat(64);
    let path = "web/map.akd";
    inject(
        &controls,
        ScenarioInput::SetProjectRoot {
            project_id: PROJECT_ATLAS.to_owned(),
            root_path: "/repo".to_owned(),
        },
    );
    inject(
        &controls,
        ScenarioInput::SeedDesignFile {
            path: format!("/repo/{path}"),
            content_digest: digest.clone(),
            valid_json: true,
        },
    );
    let node = NODE_MAP_VIEW.to_owned();
    let attached = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(session.store().attach_design_path(&node, path, &digest))
        .unwrap();
    assert!(
        matches!(
            attached.phase(),
            v1::ReceiptPhase::Completed | v1::ReceiptPhase::Accepted
        ),
        "{attached:?}"
    );

    let gate = session.refresh_design_gate(node.clone()).unwrap();
    assert_eq!(gate.node_id, NODE_MAP_VIEW);
    assert_eq!(gate.state, MobileDesignGateState::Pending);
    let artifact = gate.artifact.clone().expect("design artifact metadata");
    assert_eq!(
        artifact.source,
        MobileDesignArtifactSource::Path {
            path: path.to_owned()
        }
    );
    assert_eq!(artifact.content_digest, digest);
    let snap = session
        .wait_until(|s| !s.design_gates.is_empty(), TIMEOUT)
        .unwrap();
    assert_eq!(snap.design_gates[0].node_id, NODE_MAP_VIEW);

    let reviewed = gate
        .node_structural_revision
        .expect("the gate carries the node's structural revision");
    assert_eq!(
        snap.design_gates[0].node_structural_revision,
        Some(reviewed)
    );
    let stale = session
        .approve_design(
            node.clone(),
            reviewed + 1,
            artifact.revision,
            digest.clone(),
        )
        .unwrap();
    assert_eq!(stale.phase, MobileReceiptPhase::Rejected);
    let approved = session
        .approve_design(node.clone(), reviewed, artifact.revision, digest.clone())
        .unwrap();
    assert!(is_completed(&approved), "{approved:?}");
    assert_eq!(
        session.refresh_design_gate(node.clone()).unwrap().state,
        MobileDesignGateState::Approved
    );

    let revised = session
        .revise_design(
            node.clone(),
            reviewed,
            artifact.revision,
            "Tighter spacing".to_owned(),
        )
        .unwrap();
    assert!(is_completed(&revised), "{revised:?}");
    assert_eq!(
        session.refresh_design_gate(node.clone()).unwrap().state,
        MobileDesignGateState::Revise
    );

    let waived = session
        .waive_design_gate(node.clone(), reviewed, "Backend-only change".to_owned())
        .unwrap();
    assert!(is_completed(&waived), "{waived:?}");
    let gate = session.refresh_design_gate(node.clone()).unwrap();
    assert_eq!(gate.state, MobileDesignGateState::Waived);
}

#[test]
fn plan_adoption_lane_inspection_and_thread_read_grants() {
    let state = Arc::new(FakeState::default());
    *state.lane.lock() = Some(v1::LaneInspection {
        target: Some(v1::Target {
            environment_id: ENV_LOCAL.to_owned(),
            mission_id: Some(MISSION_LIVE.to_owned()),
            node_id: Some(NODE_MAP_VIEW.to_owned()),
            ..Default::default()
        }),
        untriaged_count: 2,
        blocking_open_count: 1,
        review_rounds: 3,
        verdict: Some(v1::Verdict::RequestChanges as i32),
        reviewed_sha: Some("f".repeat(40)),
        adoption: Some(v1::PlanAdoption {
            agent_id: AGENT_MAP_VIEW.to_owned(),
            node_id: NODE_MAP_VIEW.to_owned(),
            adopted_at_sha: "a".repeat(40),
            dirty_snapshot_ref: wire_ref("dirty_snapshot", "dirty-1", 1),
            adopted_at: None,
        }),
        ..Default::default()
    });
    let (session, _) = fake_session(state.clone());
    let adopted = session
        .adopt_agent(NODE_MAP_VIEW.to_owned(), AGENT_MAP_VIEW.to_owned())
        .unwrap();
    assert!(is_completed(&adopted));
    assert_eq!(state.adopted.lock()[0].agent_id, AGENT_MAP_VIEW);

    let lane = session.inspect_lane(NODE_MAP_VIEW.to_owned()).unwrap();
    assert_eq!(
        (
            lane.untriaged_count,
            lane.blocking_open_count,
            lane.review_rounds
        ),
        (2, 1, 3)
    );
    assert_eq!(lane.verdict.as_deref(), Some("RequestChanges"));
    assert!(
        lane.node_structural_revision.is_some(),
        "lane carries the node's structural revision"
    );
    assert_eq!(lane.mission_id.as_deref(), Some(MISSION_LIVE));
    let adoption = lane.adoption.expect("adoption");
    assert_eq!(adoption.dirty_snapshot_id.as_deref(), Some("dirty-1"));
    let snap = session
        .wait_until(|s| !s.plan_adoptions.is_empty(), TIMEOUT)
        .unwrap();
    assert_eq!(snap.plan_adoptions[0].node_id, NODE_MAP_VIEW);

    let shadow = shadow_session();
    let created = shadow
        .create_thread_read_grant(
            THREAD_MAP_VIEW.to_owned(),
            AGENT_MAP_VIEW.to_owned(),
            MobileThreadReadGranteeKind::Agent,
        )
        .unwrap();
    assert!(is_completed(&created), "{created:?}");
    let grant_id = created.result_id.clone().expect("grant id");
    let page = shadow.refresh_thread_read_grants(None).unwrap();
    let grant = page.rows.iter().find(|g| g.id == grant_id).expect("listed");
    assert_eq!(grant.thread_id, THREAD_MAP_VIEW);
    assert_eq!(grant.grantee_kind, MobileThreadReadGranteeKind::Agent);
    assert!(grant.revoked_at_ms.is_none());
    assert!(
        shadow
            .snapshot()
            .thread_read_grants
            .iter()
            .any(|g| g.id == grant_id)
    );

    let revoked = shadow.revoke_thread_read_grant(grant_id.clone()).unwrap();
    assert!(is_completed(&revoked), "{revoked:?}");
    let page = shadow.refresh_thread_read_grants(None).unwrap();
    let grant = page.rows.iter().find(|g| g.id == grant_id).expect("listed");
    assert!(grant.revoked_at_ms.is_some());
    let missing = shadow
        .revoke_thread_read_grant("trg-missing".to_owned())
        .unwrap();
    assert_eq!(missing.phase, MobileReceiptPhase::Rejected);
}

#[test]
fn context_handoff_notice_route_restart_failback_and_mission_handoff() {
    let session = shadow_session();
    session.open_thread_transcript(THREAD_MAP_VIEW.to_owned());
    let thread = THREAD_MAP_VIEW.to_owned();
    session
        .wait_until(
            {
                let store = session.store().clone();
                move |_| store.snapshot().latest_handoff(THREAD_MAP_VIEW).is_some()
            },
            TIMEOUT,
        )
        .unwrap();
    let notice = session.latest_handoff(thread.clone()).expect("handoff");
    assert_eq!(notice.reason, MobileHandoffReason::Quota);
    assert_eq!(notice.cache_impact, Some(MobileCacheImpact::Partial));
    assert_eq!(notice.context_policy, Some(MobileContextPolicy::Keep));
    assert_eq!(notice.from_account_key, ACCOUNT_CODEX_STUDIO);
    assert_eq!(notice.to_account_key, ACCOUNT_NORTH);
    assert_eq!(notice.summary_stats.map(|s| s.tokens_before), Some(1800));
    let items = session.thread_transcript(thread.clone(), 2);
    assert_eq!(items.len(), 2);
    assert!(matches!(
        items.last().unwrap().body,
        MobileTranscriptBody::Handoff { .. }
    ));
    assert!(session.thread_transcript(thread.clone(), 0).len() <= 1);
    assert!(session.latest_handoff("thread-none".to_owned()).is_none());

    let route = MobileRouteTarget {
        environment_id: ENV_LOCAL.to_owned(),
        harness_key: HARNESS_CODEX.to_owned(),
        model_key: MODEL_GPT5.to_owned(),
        pool_key: POOL_CODEX_ATLAS.to_owned(),
        effort_key: None,
        execution_mode: MobileRouteExecutionMode::LocalExecution,
    };
    let routed = session
        .set_agent_route(
            AGENT_MAP_VIEW.to_owned(),
            route,
            MobileApplyTiming::NextTurn,
            MobileContextPolicy::Compact,
        )
        .unwrap();
    assert!(
        matches!(
            routed.phase,
            MobileReceiptPhase::Completed | MobileReceiptPhase::Accepted
        ),
        "{routed:?}"
    );
    let restarted = session
        .restart_agent(AGENT_MAP_VIEW.to_owned(), MobileContextPolicy::Fresh)
        .unwrap();
    assert_ne!(restarted.phase, MobileReceiptPhase::Failed, "{restarted:?}");
    let failback = session
        .failback_agent(AGENT_MAP_VIEW.to_owned(), 99)
        .unwrap();
    assert_eq!(failback.phase, MobileReceiptPhase::Rejected, "{failback:?}");
    let handoff = session
        .handoff_mission(MISSION_LIVE.to_owned(), ENV_STUDIO.to_owned(), None, 1)
        .unwrap();
    assert_eq!(handoff.phase, MobileReceiptPhase::Rejected, "{handoff:?}");
    let fenced = session
        .handoff_mission(
            MISSION_LIVE.to_owned(),
            ENV_STUDIO.to_owned(),
            Some(MobileRef {
                kind: "checkpoint".to_owned(),
                id: "cp-unknown".to_owned(),
                revision: 1,
            }),
            1,
        )
        .unwrap();
    assert_eq!(fenced.phase, MobileReceiptPhase::Rejected, "{fenced:?}");
}

#[test]
fn roi_summary_and_delegation_efficiency_come_from_the_client() {
    let session = shadow_session();
    let summary = session
        .refresh_mission_roi(MISSION_LIVE.to_owned())
        .unwrap();
    assert_eq!(summary.mission_id, MISSION_LIVE);
    let snap = session
        .wait_until(|s| !s.mission_roi_summaries.is_empty(), TIMEOUT)
        .unwrap();
    assert_eq!(snap.mission_roi_summaries[0], summary);
    let store_value = session.store().snapshot().delegation_efficiency();
    assert_eq!(
        session.snapshot().delegation_efficiency,
        MobileDelegationEfficiency::from(store_value)
    );
    assert!(matches!(
        session.refresh_mission_roi(String::new()),
        Err(MobileError::InvalidArgument { .. } | MobileError::NotFound { .. })
    ));
}

#[test]
fn docs_service_rpcs_wire_through_akort_store_without_atlas_fallback() {
    let state = Arc::new(FakeState::default());
    let sample_meta = v1::DocMeta {
        id: "arch-overview".to_owned(),
        kind: Some(v1::DocKind::Overview as i32),
        title: "Architecture overview".to_owned(),
        summary: "Core crate layout".to_owned(),
        owns_paths: vec!["crates/akort-mobile-ffi/**".to_owned()],
        tags: vec!["architecture".to_owned()],
        last_verified_commit: "a".repeat(40),
        stale: false,
        stale_files: Vec::new(),
        token_estimate: 120,
        revision: 3,
        rel_path: "overview.md".to_owned(),
    };
    let stale_meta = v1::DocMeta {
        id: "reconnect-runbook".to_owned(),
        kind: Some(v1::DocKind::Runbook as i32),
        title: "Reconnect runbook".to_owned(),
        summary: "Steps when sync drops".to_owned(),
        owns_paths: vec!["src/sync.rs".to_owned()],
        tags: vec!["runbook".to_owned()],
        last_verified_commit: "b".repeat(40),
        stale: true,
        stale_files: vec!["src/sync.rs".to_owned()],
        token_estimate: 80,
        revision: 2,
        rel_path: "runbook.md".to_owned(),
    };
    *state.docs_index_resp.lock() = Some(v1::DocsIndexResponse {
        rows: vec![sample_meta.clone()],
        page: Some(v1::PageInfo {
            next_page_token: "cursor-2".to_owned(),
            has_more: true,
            total_count_hint: Some(2),
        }),
        at: None,
    });
    *state.docs_stale_resp.lock() = Some(v1::DocsListStaleResponse {
        rows: vec![stale_meta.clone()],
        page: Some(v1::PageInfo::default()),
        at: None,
    });
    *state.docs_search_resp.lock() = Some(v1::DocsSearchResponse {
        rows: vec![v1::DocSectionHit {
            doc_id: "reconnect-runbook".to_owned(),
            rel_path: "runbook.md".to_owned(),
            heading: "Check stream".to_owned(),
            snippet: "Confirm stream reconnects".to_owned(),
            score: 4.5,
            section_slug: "check-stream".to_owned(),
            token_estimate: 30,
        }],
        page: Some(v1::PageInfo {
            next_page_token: "search-2".to_owned(),
            has_more: true,
            total_count_hint: None,
        }),
        at: None,
    });
    *state.docs_for_files_resp.lock() = Some(v1::DocsForFilesResponse {
        rows: vec![sample_meta.clone()],
        truncated: true,
    });
    *state.docs_read_resp.lock() = Some(Ok(v1::DocsReadResponse {
        meta: Some(stale_meta.clone()),
        content: Some(v1::docs_read_response::Content::Toc(v1::DocToc {
            entries: vec![v1::DocTocEntry {
                heading: "Reconnect runbook".to_owned(),
                level: 1,
                token_estimate: 20,
            }],
        })),
    }));

    let (session, _) = fake_session(state.clone());
    let project = PROJECT_ATLAS.to_owned();

    let index = session
        .list_docs(
            project.clone(),
            Some(MobileDocKind::Overview),
            10,
            "cursor-1".to_owned(),
        )
        .unwrap();
    assert_eq!(index.rows.len(), 1);
    assert_eq!(index.rows[0].id, "arch-overview");
    assert_eq!(index.rows[0].kind, MobileDocKind::Overview);
    assert_eq!(index.next_page_token, "cursor-2");
    assert!(index.has_more);
    let idx_req = state.docs_index_requests.lock().pop().unwrap();
    assert_eq!(idx_req.kind, Some(v1::DocKind::Overview as i32));
    assert_eq!(idx_req.window.unwrap().page.unwrap().page_token, "cursor-1");

    let stale = session
        .list_stale_docs(project.clone(), 10, String::new())
        .unwrap();
    assert_eq!(stale.rows.len(), 1);
    assert!(stale.rows[0].stale);
    assert_eq!(stale.rows[0].stale_files, ["src/sync.rs"]);

    let search = session
        .search_docs(
            project.clone(),
            "reconnect".to_owned(),
            Some(MobileDocKind::Runbook),
            5,
            "search-1".to_owned(),
        )
        .unwrap();
    assert_eq!(search.rows.len(), 1);
    assert_eq!(search.rows[0].doc_id, "reconnect-runbook");
    assert_eq!(search.next_page_token, "search-2");
    assert!(search.has_more);

    let for_files = session
        .docs_for_files(
            project.clone(),
            vec!["crates/akort-mobile-ffi/src/docs.rs".to_owned()],
        )
        .unwrap();
    assert_eq!(for_files.rows.len(), 1);
    assert!(for_files.truncated);

    let toc = session
        .read_doc(project.clone(), "reconnect-runbook".to_owned(), true, None)
        .unwrap();
    assert!(matches!(toc.content, MobileDocContent::Toc { ref entries } if entries.len() == 1));

    *state.docs_read_resp.lock() = Some(Ok(v1::DocsReadResponse {
        meta: Some(stale_meta),
        content: Some(v1::docs_read_response::Content::Body(
            "## Check stream\nConfirm stream reconnects".to_owned(),
        )),
    }));
    let section = session
        .read_doc(
            project.clone(),
            "reconnect-runbook".to_owned(),
            false,
            Some("check-stream".to_owned()),
        )
        .unwrap();
    assert!(
        matches!(section.content, MobileDocContent::Body { ref markdown } if markdown.contains("Check stream"))
    );

    let verified = session
        .mark_doc_verified(
            project.clone(),
            "reconnect-runbook".to_owned(),
            "deadbeef".to_owned(),
        )
        .unwrap();
    assert!(is_completed(&verified));
    assert_eq!(state.docs_mark_verified_requests.lock().len(), 1);

    let upserted = session
        .upsert_doc(
            project.clone(),
            "notes.md".to_owned(),
            "# Notes\n".to_owned(),
            3,
        )
        .unwrap();
    assert!(is_completed(&upserted));
    assert_eq!(state.docs_upsert_requests.lock()[0].expected_revision, 3);

    let rebuilt = session.rebuild_docs_index(project.clone()).unwrap();
    assert!(is_completed(&rebuilt));
    assert_eq!(state.docs_rebuild_requests.lock().len(), 1);

    assert!(matches!(
        session.list_docs(String::new(), None, 10, String::new()),
        Err(MobileError::InvalidArgument { .. })
    ));

    // ShadowBackend implements DocsService directly (no Atlas fallback) and surfaces real store errors.
    let shadow_direct = shadow_session();
    let shadow_empty = shadow_direct
        .list_docs(project.clone(), None, 10, String::new())
        .unwrap();
    assert!(shadow_empty.rows.is_empty());
    assert!(!shadow_empty.has_more);
    assert!(matches!(
        shadow_direct.read_doc(project.clone(), "missing-doc".to_owned(), false, None),
        Err(MobileError::Internal { ref message }) if message.contains("ISSUE_CODE_NOT_FOUND")
    ));
    let shadow_controls = shadow_direct.shadow_controls().unwrap();
    inject(
        &shadow_controls,
        ScenarioInput::SetProjectRoot {
            project_id: project.clone(),
            root_path: "/repo".to_owned(),
        },
    );
    let shadow_doc = "---\nid: shadow-parity\nkind: overview\ntitle: Shadow Parity\nsummary: Direct ShadowBackend doc\nowns_paths: [crates/akort-mobile-ffi/src/docs.rs]\ntags: [shadow]\nlast_verified_commit:\n---\n# Shadow Parity\nServed by ShadowBackend.\n";
    let shadow_upserted = shadow_direct
        .upsert_doc(
            project.clone(),
            "shadow-parity.md".to_owned(),
            shadow_doc.to_owned(),
            0,
        )
        .unwrap();
    assert!(is_completed(&shadow_upserted));
    let shadow_listed = shadow_direct
        .list_docs(project.clone(), None, 10, String::new())
        .unwrap();
    assert_eq!(shadow_listed.rows.len(), 1);
    assert_eq!(shadow_listed.rows[0].id, "shadow-parity");
    let shadow_read = shadow_direct
        .read_doc(project.clone(), "shadow-parity".to_owned(), false, None)
        .unwrap();
    assert!(
        matches!(shadow_read.content, MobileDocContent::Body { ref markdown } if markdown.contains("Served by ShadowBackend."))
    );

    let unsupported_state = Arc::new(FakeState::default());
    *unsupported_state.docs_read_resp.lock() = Some(Err(ClientError::IncompatibleProtocol(
        "docs_read unsupported".to_owned(),
    )));
    let (unsupported, _) = fake_session(unsupported_state);
    assert!(matches!(
        unsupported.read_doc(project, "reconnect-runbook".to_owned(), false, None),
        Err(MobileError::Unsupported { .. })
    ));
}

#[test]
fn update_status_projects_and_every_update_action_reaches_the_wire() {
    let state = Arc::new(FakeState::default());
    let candidate = v1::UpdateCandidate {
        version: "1.1.0".to_owned(),
        source_sha: "a".repeat(40),
        min_schema_version: 7,
        target: "x86_64-unknown-linux-gnu".to_owned(),
        sha256: "b".repeat(64),
        size_bytes: 1024,
        changelog: "Fixes".to_owned(),
        url: "https://updates.example/1.1.0".to_owned(),
    };
    *state.update_status.lock() = Some(v1::UpdateStatus {
        current_version: "1.0.0".to_owned(),
        current_source_sha: "c".repeat(40),
        phase: Some(v1::UpdatePhase::Available as i32),
        policy: Some(v1::UpdatePolicy {
            auto_check: true,
            auto_stage: false,
            channel: Some(v1::UpdateChannel::Beta as i32),
            drain_grace_secs: 30,
            manifest_url: None,
        }),
        available: Some(candidate),
        progress: Some(v1::UpdateProgress {
            downloaded_bytes: 10,
            total_bytes: 1024,
        }),
        pending_target: Some(v1::UpdateApplyTarget::Daemon as i32),
        ..Default::default()
    });

    let old_host = Arc::new(FakeState::default());
    let (unsupported, _) = fake_session(old_host.clone());
    *old_host.no_updater.lock() = true;
    assert!(matches!(
        unsupported.refresh_update_status(),
        Err(MobileError::Unsupported { .. })
    ));

    let (session, _) = fake_session(state.clone());
    let status = session.refresh_update_status().unwrap();
    assert_eq!(status.phase, MobileUpdatePhase::Available);
    assert_eq!(
        status.policy.as_ref().unwrap().channel,
        MobileUpdateChannel::Beta
    );
    assert_eq!(status.available.as_ref().unwrap().version, "1.1.0");
    assert_eq!(status.progress.unwrap().total_bytes, 1024);
    assert_eq!(status.pending_target, Some(MobileUpdateApplyTarget::Daemon));
    assert_eq!(session.snapshot().update_status, Some(status));

    for receipt in [
        session.check_for_update(Some("https://updates.example/manifest".to_owned())),
        session.stage_update("1.1.0".to_owned()),
        session.apply_update(
            "1.1.0".to_owned(),
            Some(MobileUpdateApplyTarget::Daemon),
            Some(MobileUpdateDrainMode::HibernateNow),
            Some(45),
        ),
        session.cancel_update(Some("1.1.0".to_owned())),
        session.set_update_policy(MobileUpdatePolicy {
            auto_check: false,
            auto_stage: true,
            channel: MobileUpdateChannel::Stable,
            drain_grace_secs: 60,
            manifest_url: None,
        }),
    ] {
        assert!(is_completed(&receipt.unwrap()));
    }
    assert_eq!(
        *state.update_calls.lock(),
        [
            "check_for_update",
            "stage_update",
            "apply_update",
            "cancel_update",
            "set_update_policy"
        ]
    );
    let applied = state.applied.lock()[0].clone();
    assert_eq!(
        (applied.apply_target, applied.drain_mode, applied.grace_secs),
        (
            Some(v1::UpdateApplyTarget::Daemon as i32),
            Some(v1::UpdateDrainMode::HibernateNow as i32),
            Some(45)
        )
    );
    let policy = state.policies.lock()[0].policy.clone().unwrap();
    assert_eq!(policy.channel, Some(v1::UpdateChannel::Stable as i32));
    assert_eq!(policy.drain_grace_secs, 60);
}

#[test]
fn offline_outbox_entries_can_be_edited_and_cancelled() {
    let session = shadow_session();
    load_agents(&session);
    session.set_offline(true);
    let queued = session
        .queue_message_fenced(
            ENV_LOCAL.to_owned(),
            THREAD_COORDINATOR.to_owned(),
            "first draft".to_owned(),
            new_request_id(),
        )
        .unwrap();
    assert_eq!(queued.phase, MobileReceiptPhase::PendingOffline);
    let id = queued.client_request_id;

    let edited = session
        .edit_outbox_entry(id.clone(), "second draft".to_owned())
        .unwrap();
    assert_eq!(
        (edited.client_request_id.as_str(), edited.body.as_str()),
        (id.as_str(), "second draft")
    );
    let snap = session
        .wait_until(
            |s| s.outbox.first().is_some_and(|e| e.body == "second draft"),
            TIMEOUT,
        )
        .unwrap();
    assert_eq!(snap.outbox.len(), 1);
    assert!(matches!(
        session.edit_outbox_entry(id.clone(), "   ".to_owned()),
        Err(MobileError::InvalidArgument { .. })
    ));
    assert!(matches!(
        session.edit_outbox_entry("missing".to_owned(), "x".to_owned()),
        Err(MobileError::NotFound { .. })
    ));

    assert!(session.cancel_outbox_entry(id.clone()).unwrap());
    assert!(!session.cancel_outbox_entry(id).unwrap());
    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
    session
        .wait_until(|s| s.outbox.is_empty(), TIMEOUT)
        .unwrap();

    session.close();
    assert!(matches!(
        session.cancel_outbox_entry("x".to_owned()),
        Err(MobileError::Closed)
    ));
}

#[test]
fn offline_guard_rejects_every_wave4_remote_action() {
    let session = shadow_session();
    session.set_offline(true);
    let s = || String::from("x");
    let route = MobileRouteTarget {
        environment_id: s(),
        harness_key: s(),
        model_key: s(),
        pool_key: s(),
        effort_key: None,
        execution_mode: MobileRouteExecutionMode::LocalExecution,
    };
    let binding = MobileModelApprovalBinding {
        route_spec: s(),
        selected_model: s(),
        reasoning_effort: s(),
        account_id: s(),
        account_generation: 1,
        policy_revision: 1,
        role_key: s(),
    };
    let policy = MobileModelApprovalPolicy {
        role_key: s(),
        model_key: s(),
        require_owner_approval: true,
        min_remaining_quota_pct: None,
        policy_revision: 1,
    };
    let update_policy = MobileUpdatePolicy {
        auto_check: true,
        auto_stage: true,
        channel: MobileUpdateChannel::Stable,
        drain_grace_secs: 1,
        manifest_url: None,
    };
    let results: Vec<(&str, Option<MobileError>)> = vec![
        (
            "refresh_account_sources",
            session.refresh_account_sources(None).err(),
        ),
        (
            "add_account_source",
            session.add_account_source(source_input("a", "u", 0)).err(),
        ),
        (
            "update_account_source",
            session
                .update_account_source(source_input("a", "u", 0))
                .err(),
        ),
        (
            "set_account_source_enabled",
            session.set_account_source_enabled(s(), true).err(),
        ),
        (
            "remove_account_source",
            session.remove_account_source(s()).err(),
        ),
        (
            "reorder_account_sources",
            session.reorder_account_sources(s(), vec![]).err(),
        ),
        ("approve_model", session.approve_model(s(), binding).err()),
        ("deny_model", session.deny_model(s()).err()),
        (
            "get_model_approval_policy",
            session.get_model_approval_policy(s(), s()).err(),
        ),
        (
            "set_model_approval_policy",
            session.set_model_approval_policy(policy).err(),
        ),
        (
            "answer_browser_origin_approval",
            session
                .answer_browser_origin_approval(s(), MobileApprovalDecision::AllowOnce)
                .err(),
        ),
        (
            "refresh_tab_bindings",
            session.refresh_tab_bindings(None).err(),
        ),
        (
            "fetch_artifact",
            session.fetch_artifact(s(), s(), None).err(),
        ),
        (
            "refresh_design_gate",
            session.refresh_design_gate(s()).err(),
        ),
        (
            "approve_design",
            session.approve_design(s(), 1, 1, s()).err(),
        ),
        ("revise_design", session.revise_design(s(), 1, 1, s()).err()),
        (
            "waive_design_gate",
            session.waive_design_gate(s(), 1, s()).err(),
        ),
        ("adopt_agent", session.adopt_agent(s(), s()).err()),
        ("inspect_lane", session.inspect_lane(s()).err()),
        (
            "refresh_thread_read_grants",
            session.refresh_thread_read_grants(None).err(),
        ),
        (
            "create_thread_read_grant",
            session
                .create_thread_read_grant(s(), s(), MobileThreadReadGranteeKind::Principal)
                .err(),
        ),
        (
            "revoke_thread_read_grant",
            session.revoke_thread_read_grant(s()).err(),
        ),
        (
            "set_agent_route",
            session
                .set_agent_route(
                    s(),
                    route,
                    MobileApplyTiming::Immediate,
                    MobileContextPolicy::Keep,
                )
                .err(),
        ),
        (
            "restart_agent",
            session.restart_agent(s(), MobileContextPolicy::Keep).err(),
        ),
        ("failback_agent", session.failback_agent(s(), 1).err()),
        (
            "handoff_mission",
            session.handoff_mission(s(), s(), None, 1).err(),
        ),
        (
            "refresh_mission_roi",
            session.refresh_mission_roi(s()).err(),
        ),
        (
            "list_docs",
            session.list_docs(s(), None, 1, String::new()).err(),
        ),
        (
            "search_docs",
            session.search_docs(s(), s(), None, 1, String::new()).err(),
        ),
        ("read_doc", session.read_doc(s(), s(), false, None).err()),
        (
            "list_stale_docs",
            session.list_stale_docs(s(), 1, String::new()).err(),
        ),
        (
            "docs_for_files",
            session.docs_for_files(s(), vec![s()]).err(),
        ),
        (
            "mark_doc_verified",
            session
                .mark_doc_verified(s(), s(), "deadbeef".to_owned())
                .err(),
        ),
        ("upsert_doc", session.upsert_doc(s(), s(), s(), 0).err()),
        ("rebuild_docs_index", session.rebuild_docs_index(s()).err()),
        ("revoke_device", session.revoke_device(s()).err()),
        (
            "register_push_token",
            session
                .register_push_token(MobilePushPlatform::Ios, s(), MobilePushPrivacy::Generic)
                .err(),
        ),
        (
            "unregister_push_token",
            session
                .unregister_push_token(Some(MobilePushPlatform::Ios))
                .err(),
        ),
        (
            "list_transcript_page",
            session
                .list_transcript_page(s(), 10, String::new(), None, None, None, None)
                .err(),
        ),
        (
            "list_missions_page",
            session.list_missions_page(None, 10, String::new()).err(),
        ),
        (
            "list_requests_page",
            session.list_requests_page(None, 10, String::new()).err(),
        ),
        (
            "list_devices_page",
            session.list_devices_page(10, String::new()).err(),
        ),
        (
            "list_markers_page",
            session.list_markers_page(s(), None).err(),
        ),
        (
            "refresh_update_status",
            session.refresh_update_status().err(),
        ),
        ("check_for_update", session.check_for_update(None).err()),
        ("stage_update", session.stage_update(s()).err()),
        (
            "apply_update",
            session.apply_update(s(), None, None, None).err(),
        ),
        ("cancel_update", session.cancel_update(None).err()),
        (
            "set_update_policy",
            session.set_update_policy(update_policy).err(),
        ),
    ];
    for (action, error) in results {
        assert_eq!(
            error,
            Some(MobileError::OfflineActionForbidden {
                action: action.to_owned()
            }),
            "{action}"
        );
    }
}

#[test]
fn route_execution_mode_round_trips_onto_the_wire() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    for (mode, environment_id) in [
        (MobileRouteExecutionMode::LocalExecution, ENV_LOCAL),
        (MobileRouteExecutionMode::RemoteInference, ENV_STUDIO),
    ] {
        session
            .set_agent_route(
                AGENT_MAP_VIEW.to_owned(),
                MobileRouteTarget {
                    environment_id: environment_id.to_owned(),
                    harness_key: HARNESS_CODEX.to_owned(),
                    model_key: MODEL_GPT5.to_owned(),
                    pool_key: POOL_CODEX_ATLAS.to_owned(),
                    effort_key: None,
                    execution_mode: mode,
                },
                MobileApplyTiming::Immediate,
                MobileContextPolicy::Keep,
            )
            .unwrap();
    }
    let modes: Vec<_> = state
        .routes
        .lock()
        .iter()
        .map(|r| r.target_route.as_ref().and_then(|t| t.execution_mode))
        .collect();
    assert_eq!(
        modes,
        [
            Some(v1::RouteExecutionMode::LocalExecution as i32),
            Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32),
        ]
    );
    let inbound = MobileRouteTarget::from(&v1::RouteTarget::default());
    assert_eq!(
        inbound.execution_mode,
        MobileRouteExecutionMode::LocalExecution,
        "an absent wire mode reads as local execution"
    );
}

fn queue_offline(session: &Arc<MobileSession>, body: &str) -> String {
    queue_offline_in(session, THREAD_COORDINATOR, body)
}

pub(super) fn queue_offline_in(
    session: &Arc<MobileSession>,
    thread_id: &str,
    body: &str,
) -> String {
    load_agents(session);
    session.set_offline(true);
    let receipt = session
        .queue_message_fenced(
            ENV_LOCAL.to_owned(),
            thread_id.to_owned(),
            body.to_owned(),
            new_request_id(),
        )
        .unwrap();
    assert_eq!(receipt.phase, MobileReceiptPhase::PendingOffline);
    session.set_offline(false);
    receipt.client_request_id
}

/// A thread belongs to a mission only once the agents of its tree are loaded.
pub(super) fn load_agents(session: &Arc<MobileSession>) {
    session.open_mission_tree(MISSION_LIVE.to_owned(), AGENT_COORDINATOR.to_owned());
    session
        .wait_until(
            |s| {
                let loaded = |id: &str| s.agents.iter().any(|agent| agent.id == id);
                loaded(AGENT_COORDINATOR) && loaded(AGENT_MAP_VIEW)
            },
            TIMEOUT,
        )
        .unwrap();
}

pub(super) fn send_error(session: &Arc<MobileSession>, id: &str) -> Option<String> {
    let outbox = session.snapshot().outbox;
    let draft = outbox.into_iter().find(|e| e.client_request_id == id);
    draft.expect("the draft is in the outbox").send_error
}

fn is_conflict<T: std::fmt::Debug>(result: Result<T, MobileError>) -> bool {
    matches!(result, Err(MobileError::Conflict { .. }))
}

#[test]
fn outbox_edit_and_cancel_are_refused_while_flush_owns_the_entry() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let id = queue_offline(&session, "original body");

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *state.queue_mode.lock() = QueueMode::Gate {
        entered: entered_tx,
        release: release_rx,
    };
    let flusher = {
        let session = session.clone();
        std::thread::spawn(move || session.flush_outbox())
    };
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("flush reached the queued send");

    assert!(is_conflict(
        session.edit_outbox_entry(id.clone(), "edited body".to_owned())
    ));
    assert!(is_conflict(session.cancel_outbox_entry(id.clone())));
    assert_eq!(
        session.snapshot().outbox[0].body,
        "original body",
        "a refused edit changes nothing"
    );

    release_tx.send(()).unwrap();
    let receipts = flusher.join().unwrap().unwrap();
    let sent = receipts
        .iter()
        .find(|r| r.client_request_id == id)
        .expect("receipt for the queued entry");
    assert!(
        matches!(
            sent.phase,
            MobileReceiptPhase::Completed | MobileReceiptPhase::Accepted
        ),
        "{sent:?}"
    );
    assert_eq!(state.queued.lock().len(), 1, "delivered exactly once");
    let staged = state.staged.lock();
    assert!(staged.iter().any(|chunk| chunk == b"original body"));
    assert!(!staged.iter().any(|chunk| chunk == b"edited body"));
    drop(staged);
    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
    assert!(!session.cancel_outbox_entry(id).unwrap(), "already sent");
}

#[test]
fn outbox_edit_and_cancel_are_refused_while_an_uncertain_send_awaits_reconciliation() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let id = queue_offline(&session, "uncertain body");
    *state.queue_mode.lock() = QueueMode::Fail;

    assert!(session.flush_outbox().unwrap().is_empty());
    assert!(send_error(&session, &id).unwrap().contains("reply lost"));
    let scope = session.scope().clone();
    assert!(session.storage().has_pending_intent(&scope, &id));
    assert!(session.store().snapshot().pending.contains_key(&id));

    assert!(is_conflict(
        session.edit_outbox_entry(id.clone(), "changed".to_owned())
    ));
    assert!(is_conflict(session.cancel_outbox_entry(id.clone())));
    assert!(
        session.storage().has_pending_intent(&scope, &id),
        "the intent stays for reconciliation"
    );
    let outbox = session.snapshot().outbox;
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].body, "uncertain body");
}

#[test]
fn closing_views_releases_their_interests() {
    let session = shadow_session();
    let thread = THREAD_MAP_VIEW.to_owned();
    let interests = |session: &Arc<MobileSession>| -> Vec<String> {
        session
            .store()
            .snapshot()
            .interests
            .iter()
            .map(|i| i.interest_id.clone())
            .collect()
    };
    session.open_thread_transcript(thread.clone());
    session.open_thread_queue(thread.clone());
    session.open_mission_tree(MISSION_LIVE.to_owned(), AGENT_COORDINATOR.to_owned());
    let opened = interests(&session);
    for id in [
        format!("transcript-{thread}"),
        format!("queue-{thread}"),
        format!("tree-{MISSION_LIVE}"),
    ] {
        assert!(opened.contains(&id), "{id} in {opened:?}");
    }

    session.close_thread_transcript(thread.clone());
    session.close_thread_queue(thread.clone());
    session.close_mission_tree(MISSION_LIVE.to_owned());
    let closed = interests(&session);
    assert!(
        closed.iter().all(|id| !id.starts_with("transcript-")
            && !id.starts_with("queue-")
            && !id.starts_with("tree-")),
        "{closed:?}"
    );
}

#[test]
fn agent_rows_carry_their_authoritative_mission() {
    let session = shadow_session();
    session.open_mission_tree(MISSION_LIVE.to_owned(), AGENT_COORDINATOR.to_owned());
    let snap = session
        .wait_until(|s| s.agents.iter().any(|a| a.id == AGENT_MAP_VIEW), TIMEOUT)
        .unwrap();
    let row = snap.agents.iter().find(|a| a.id == AGENT_MAP_VIEW).unwrap();
    assert_eq!(
        row.mission_id,
        session.store().snapshot().agent_mission(AGENT_MAP_VIEW)
    );
    assert!(row.mission_id.is_some());
}

#[test]
fn agent_rows_carry_their_plan_node_id_from_owner_and_live_adoption() {
    let agent = |id: &str, parent: Option<&str>| v1::Agent {
        r#ref: wire_ref("agent", id, 1),
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{id}"),
        title: id.to_owned(),
        ..Default::default()
    };
    let node = |id: &str, owner: &str| v1::PlanNode {
        id: id.to_owned(),
        owner: owner.to_owned(),
        ..Default::default()
    };
    let adoption = |node: &str, agent: &str| v1::PlanAdoption {
        node_id: node.to_owned(),
        agent_id: agent.to_owned(),
        ..Default::default()
    };
    let snap = StoreSnapshot {
        agents: Arc::new(
            [
                ("agent-owned".to_owned(), agent("agent-owned", None)),
                (
                    "agent-adopted".to_owned(),
                    agent("agent-adopted", Some("agent-owned")),
                ),
                (
                    "agent-unassigned".to_owned(),
                    agent("agent-unassigned", Some("agent-owned")),
                ),
                ("agent-moved".to_owned(), agent("agent-moved", None)),
            ]
            .into(),
        ),
        plan_nodes: Arc::new(
            [
                ("node-owned".to_owned(), node("node-owned", "agent-owned")),
                ("node-adopted".to_owned(), node("node-adopted", "")),
                (
                    "node-moved".to_owned(),
                    node("node-moved", "agent-owner-elsewhere"),
                ),
                ("node-other".to_owned(), node("node-other", "")),
            ]
            .into(),
        ),
        plan_adoptions: Arc::new(
            [
                (
                    "node-adopted".to_owned(),
                    adoption("node-adopted", "agent-adopted"),
                ),
                (
                    "node-moved".to_owned(),
                    adoption("node-moved", "agent-moved"),
                ),
                (
                    "node-other".to_owned(),
                    adoption("node-other", "agent-owned"),
                ),
            ]
            .into(),
        ),
        ..Default::default()
    };
    let projected = project_store_snapshot(&snap, false, DEFAULT_MAX_ROWS);
    let plan_node = |id: &str| {
        projected
            .agents
            .iter()
            .find(|a| a.id == id)
            .unwrap_or_else(|| panic!("{id} projected"))
            .plan_node_id
            .clone()
    };
    assert_eq!(plan_node("agent-owned").as_deref(), Some("node-owned"));
    assert_eq!(plan_node("agent-adopted").as_deref(), Some("node-adopted"));
    assert_eq!(plan_node("agent-unassigned"), None);
    assert_eq!(
        plan_node("agent-moved"),
        None,
        "owner moved on, so the adoption is no longer live"
    );
}

#[test]
fn discard_retired_intents_with_no_ids_keeps_the_warning_until_ids_are_passed() {
    let dir = std::env::temp_dir().join(format!("akort-retired-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let env = "env-retired";
    let scope = DeviceScope {
        environment_id: env.to_owned(),
        principal_id: "principal-retired".to_owned(),
        device_id: "device-retired-old".to_owned(),
    };
    let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    let queued = storage
        .enqueue_offline_queue_fenced(&scope, "thread-1", "queued under the old enrollment", 0, 0)
        .unwrap();
    let owner = ["principal-retired", "device-retired-current"];
    let framed: Vec<u8> = owner
        .iter()
        .flat_map(|id| [&(id.len() as u64).to_be_bytes()[..], id.as_bytes()].concat())
        .collect();
    let hosts_json = serde_json::json!({ "owner": owner, "content": {
        env: {
            "env_id": env,
            "address": "100.64.0.7:7443",
            "device_id": "device-retired-current",
            "origin_ed25519_pub": vec![0u8; 32],
            "spki_sha256": vec![0u8; 32],
            "rotation_record": Vec::<u8>::new(),
            "rotation_signature": Vec::<u8>::new(),
            "scopes": ["read"],
            "paired_at_ms": 1,
            "needs_reconfirm": false,
            "modes": { "coordination_url": null, "public": null, "order": ["Direct"] },
            "rotation_seq": 0,
            "current_not_after_ms": 0,
            "coord": null,
            "device_ed25519_pub": vec![0u8; 32],
            "retired_device_ids": ["device-retired-old"]
        }
    }});
    std::fs::write(
        dir.join(format!("hosts__{}.json", sha256_hex(&framed))),
        serde_json::to_vec(&hosts_json).unwrap(),
    )
    .unwrap();

    let hosts = MobileHosts::open(
        Some(dir.to_string_lossy().into_owned()),
        "device-retired-current".to_owned(),
        "principal-retired".to_owned(),
        "Pixel 9".to_owned(),
        Box::new(InMemorySecretStore::new()),
    )
    .unwrap();
    assert_eq!(
        hosts
            .host(env.to_owned())
            .unwrap()
            .unwrap()
            .retired_intent_count,
        Some(1)
    );
    let before = hosts.retired_intents(env.to_owned()).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].client_request_id, queued.client_request_id);

    assert_eq!(
        hosts
            .discard_retired_intents(env.to_owned(), vec![])
            .unwrap(),
        0
    );
    assert_eq!(hosts.retired_intents(env.to_owned()).unwrap(), before);
    assert_eq!(
        hosts
            .host(env.to_owned())
            .unwrap()
            .unwrap()
            .retired_intent_count,
        Some(1)
    );

    let ids = before.into_iter().map(|e| e.client_request_id).collect();
    assert_eq!(
        hosts.discard_retired_intents(env.to_owned(), ids).unwrap(),
        1
    );
    assert!(hosts.retired_intents(env.to_owned()).unwrap().is_empty());
    assert_eq!(
        hosts
            .host(env.to_owned())
            .unwrap()
            .unwrap()
            .retired_intent_count,
        Some(0)
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn harness_rows_project_status_and_canonical_capability_columns() {
    let harness = v1::Harness {
        r#ref: wire_ref("harness", HARNESS_CODEX, 4),
        harness_key: HARNESS_CODEX.to_owned(),
        label: "Codex".to_owned(),
        adapter_key: "codex-cli".to_owned(),
        connection: Some(v1::HarnessConnection::Available as i32),
        handshake_verified: true,
        permission_reviewed: false,
        model_count: 3,
        account_count: 2,
    };
    let snap = StoreSnapshot {
        harnesses: Arc::new([(HARNESS_CODEX.to_owned(), harness)].into()),
        ..Default::default()
    };
    let projected = project_store_snapshot(&snap, false, DEFAULT_MAX_ROWS);
    let row = &projected.harnesses[0];
    assert_eq!(
        (
            row.id.as_str(),
            row.revision,
            row.display_name.as_str(),
            row.status
        ),
        ("codex", 4, "Codex", MobileHarnessConnection::Available)
    );
    assert_eq!((row.model_count, row.account_count), (3, 2));
    assert_eq!(MOBILE_CAPABILITY_KEYS.len(), 9);
    assert_eq!(row.capabilities, vec![MobileCapabilitySupport::Unknown; 9]);

    let session = shadow_session();
    let columns = session
        .refresh_harness_capabilities(HARNESS_CODEX.to_owned())
        .unwrap();
    assert_eq!(columns.len(), 9);
    assert!(
        columns
            .iter()
            .any(|c| *c != MobileCapabilitySupport::Unknown),
        "{columns:?}"
    );
    session.store().open_interest(akort_client::InterestSpec {
        interest_id: "routing-test".to_owned(),
        collection: akort_client::Collection::Routing,
        target: v1::Target {
            environment_id: ENV_LOCAL.to_owned(),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 200,
    });
    let expected = columns.clone();
    session
        .wait_until(
            move |s| {
                s.harnesses
                    .iter()
                    .any(|h| h.harness_key == HARNESS_CODEX && h.capabilities == expected)
            },
            TIMEOUT,
        )
        .unwrap();
}

#[test]
fn recovery_leads_page_and_resume_with_a_caller_key() {
    let session = shadow_session();
    let controls = session.shadow_controls().unwrap();
    let agents = vec![AGENT_LOCATION_STREAM.to_owned(), AGENT_MAP_VIEW.to_owned()];
    inject(
        &controls,
        ScenarioInput::LinkDown {
            agent_ids: agents.clone(),
        },
    );
    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: agents.clone(),
        },
    );
    let snap = session
        .wait_until(
            |s| {
                s.recovery_banner
                    .as_ref()
                    .is_some_and(|b| b.unresolved_count == 2)
            },
            TIMEOUT,
        )
        .unwrap();
    let recovery_id = snap.recovery_banner.unwrap().recovery_id;

    let first = session
        .list_recovery_leads_page(recovery_id.clone(), 1, String::new())
        .unwrap();
    assert_eq!(first.leads.len(), 1);
    assert!(first.has_more);
    let second = session
        .list_recovery_leads_page(recovery_id.clone(), 1, first.next_page_token.clone())
        .unwrap();
    assert_eq!(second.leads.len(), 1);
    assert_ne!(first.leads[0].lead_id, second.leads[0].lead_id);

    assert!(matches!(
        session.resume_all_with_key(recovery_id.clone(), agents.clone(), "  ".to_owned()),
        Err(MobileError::InvalidArgument { .. })
    ));
    let key = uuid::Uuid::now_v7().to_string();
    let resumed = session
        .resume_all_with_key(recovery_id.clone(), agents.clone(), key.clone())
        .unwrap();
    assert_eq!(resumed.recovery_id, recovery_id);
    let replay = session
        .resume_all_with_key(recovery_id, agents, key)
        .unwrap();
    assert_eq!(replay.outcomes, resumed.outcomes, "the key deduplicates");
}

#[test]
fn fetch_artifact_rejects_anything_after_the_final_chunk() {
    let bytes = b"final then more".to_vec();
    let sha = sha256_hex(&bytes);
    let total = bytes.len() as u64;
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    for trailing in [
        chunk(total, b"", total, &sha, false),
        Err(ClientError::Transport("late reset".into())),
    ] {
        *state.artifact.lock() = vec![chunk(0, &bytes, total, &sha, true), trailing];
        let result = session.fetch_artifact("art-1".to_owned(), sha.clone(), None);
        assert!(
            matches!(result, Err(MobileError::Transport { .. })),
            "{result:?}"
        );
    }
    *state.artifact.lock() = Vec::new();
    assert!(matches!(
        session.fetch_artifact("art-1".to_owned(), sha, None),
        Err(MobileError::Transport { .. })
    ));
}

#[test]
fn restore_settling_a_queued_send_never_leaves_an_editable_row() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let id = queue_offline(&session, "settles on restore");
    *state.queue_mode.lock() = QueueMode::Fail;
    assert!(session.flush_outbox().unwrap().is_empty());
    assert!(send_error(&session, &id).unwrap().contains("reply lost"));
    let scope = session.scope().clone();
    assert!(session.storage().has_pending_intent(&scope, &id));

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *state.queue_mode.lock() = QueueMode::Gate {
        entered: entered_tx,
        release: release_rx,
    };
    let flusher = {
        let session = session.clone();
        std::thread::spawn(move || session.flush_outbox())
    };
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("restore resends the reconciled intent");
    assert!(is_conflict(
        session.edit_outbox_entry(id.clone(), "late edit".to_owned())
    ));
    assert!(is_conflict(session.cancel_outbox_entry(id.clone())));

    release_tx.send(()).unwrap();
    let receipts = flusher.join().unwrap().unwrap();
    assert!(receipts.iter().any(|r| r.client_request_id == id));
    assert_eq!(*state.delivered.lock(), 1, "delivered exactly once");
    assert!(!session.storage().has_pending_intent(&scope, &id));
    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
    assert!(matches!(
        session.edit_outbox_entry(id.clone(), "after".to_owned()),
        Err(MobileError::NotFound { .. })
    ));
    assert!(!session.cancel_outbox_entry(id).unwrap());
    assert!(
        !state
            .staged
            .lock()
            .iter()
            .any(|chunk| chunk.as_slice() == b"late edit")
    );
}

#[test]
fn a_receipt_retires_the_queued_row_and_its_intent_in_the_same_write() {
    use akort_client::{DeviceStorage, LocalBatch, PendingIntent};
    let storage = MobileDeviceStorage::in_memory();
    let scope = test_scope();
    let entry = storage
        .enqueue_offline_queue_fenced(&scope, THREAD_COORDINATOR, "settled elsewhere", 0, 0)
        .unwrap();
    let id = entry.client_request_id;
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut put = LocalBatch::new(scope.clone());
    put.put_intents.push(PendingIntent {
        client_request_id: id.clone(),
        method: "send".to_owned(),
        payload: Vec::new(),
    });
    rt.block_on(storage.commit(put)).unwrap();
    assert!(is_conflict(storage.edit_offline_queue(&scope, &id, "edit")));

    let mut settle = LocalBatch::new(scope.clone());
    settle.remove_intents.push(id.clone());
    settle.settled.push(v1::Receipt {
        client_request_id: id.clone(),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..Default::default()
    });
    rt.block_on(storage.commit(settle)).unwrap();
    assert!(storage.list_offline_queue(&scope).unwrap().is_empty());
    assert_eq!(
        storage.edit_offline_queue(&scope, &id, "edit").unwrap(),
        None
    );
    assert!(!storage.cancel_offline_queue(&scope, &id).unwrap());
}

#[test]
fn fetch_artifact_rejects_empty_non_final_chunks_but_serves_empty_artifacts() {
    let bytes = b"abc".to_vec();
    let sha = sha256_hex(&bytes);
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    for chunks in [
        vec![
            chunk(0, b"", 3, &sha, false),
            chunk(0, &bytes, 3, &sha, true),
        ],
        vec![
            chunk(0, &bytes, 3, &sha, false),
            chunk(3, b"", 3, &sha, true),
        ],
    ] {
        *state.artifact.lock() = chunks;
        let result = session.fetch_artifact("art-1".to_owned(), sha.clone(), None);
        assert!(
            matches!(result, Err(MobileError::Transport { .. })),
            "{result:?}"
        );
    }
    let empty_sha = sha256_hex(b"");
    *state.artifact.lock() = vec![chunk(0, b"", 0, &empty_sha, true)];
    let empty = session
        .fetch_artifact("art-0".to_owned(), empty_sha, None)
        .unwrap();
    assert_eq!((empty.total_bytes, empty.bytes.len()), (0, 0));
}

#[test]
fn partially_settled_restore_retires_the_delivered_row_and_guards_the_rest() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let settled = queue_offline(&session, "first body");
    let failing = queue_offline_in(&session, THREAD_MAP_VIEW, "second body");
    *state.fail_ids.lock() = [settled.clone(), failing.clone()].into();
    assert!(session.flush_outbox().unwrap().is_empty());
    let scope = session.scope().clone();
    assert!(session.storage().has_pending_intent(&scope, &settled));
    assert!(session.storage().has_pending_intent(&scope, &failing));

    *state.fail_ids.lock() = [failing.clone()].into();
    let receipts = session.flush_outbox().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].client_request_id, settled);
    assert!(
        send_error(&session, &failing)
            .unwrap()
            .contains("reply lost")
    );
    assert_eq!(*state.delivered.lock(), 1);
    assert!(!session.storage().has_pending_intent(&scope, &settled));
    assert!(matches!(
        session.edit_outbox_entry(settled.clone(), "too late".to_owned()),
        Err(MobileError::NotFound { .. })
    ));
    assert!(!session.cancel_outbox_entry(settled.clone()).unwrap());
    assert!(is_conflict(
        session.edit_outbox_entry(failing.clone(), "changed".to_owned())
    ));
    assert!(is_conflict(session.cancel_outbox_entry(failing.clone())));
    assert_eq!(
        session
            .snapshot()
            .outbox
            .iter()
            .map(|e| e.client_request_id.clone())
            .collect::<Vec<_>>(),
        std::slice::from_ref(&failing)
    );

    state.fail_ids.lock().clear();
    session.flush_outbox().unwrap();
    assert_eq!(*state.delivered.lock(), 2);
    assert!(!session.storage().has_pending_intent(&scope, &failing));
    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
}

#[test]
fn streamed_artifact_protocol_errors_map_by_kind_not_to_unsupported() {
    let sha = "a".repeat(64);
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    for (message, expect) in [
        (
            "artifact sha256 mismatch: declared x, computed y",
            "conflict",
        ),
        (
            "artifact chunk sha256 differs from expected_sha256",
            "conflict",
        ),
        ("artifact total_bytes 99 exceeds cap 10", "invalid"),
        (
            "artifact chunk offset 5 is not contiguous at 3",
            "transport",
        ),
        ("empty non-final artifact chunk", "transport"),
    ] {
        *state.artifact.lock() = vec![Err(ClientError::IncompatibleProtocol(message.into()))];
        let result = session.fetch_artifact("art-1".to_owned(), sha.clone(), None);
        let matched = match expect {
            "conflict" => matches!(result, Err(MobileError::Conflict { .. })),
            "invalid" => matches!(result, Err(MobileError::InvalidArgument { .. })),
            _ => matches!(result, Err(MobileError::Transport { .. })),
        };
        assert!(matched, "{message}: {result:?}");
    }
    *state.artifact_open_error.lock() = Some(ClientError::IncompatibleProtocol(
        "fetch_artifact unsupported by this backend".into(),
    ));
    assert!(matches!(
        session.fetch_artifact("art-1".to_owned(), sha, None),
        Err(MobileError::Unsupported { .. })
    ));
}

#[test]
fn revoke_device_and_list_devices_page_wire_through_akort_store() {
    let session = shadow_session();
    let before = session.list_devices_page(20, String::new()).unwrap();
    assert!(
        !before.rows.is_empty(),
        "atlas fixture includes paired devices"
    );
    let target_id = before.rows[0].id.clone();

    assert!(matches!(
        session.revoke_device("   ".to_owned()),
        Err(MobileError::InvalidArgument { .. })
    ));
    assert!(matches!(
        session.revoke_device("bad\nid".to_owned()),
        Err(MobileError::InvalidArgument { .. })
    ));

    let receipt = session.revoke_device(target_id.clone()).unwrap();
    assert!(is_completed(&receipt));

    let after = session.list_devices_page(20, String::new()).unwrap();
    let revoked = after
        .rows
        .iter()
        .find(|d| d.id == target_id)
        .expect("revoked device listed");
    assert!(revoked.revoked);
    session.close();
}

#[test]
fn register_and_unregister_push_token_wire_through_akort_store() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());

    for bad in ["", "   ", "bad token", "bad\ntoken", &"x".repeat(4097)] {
        assert!(matches!(
            session.register_push_token(
                MobilePushPlatform::Ios,
                bad.to_owned(),
                MobilePushPrivacy::Generic,
            ),
            Err(MobileError::InvalidArgument { .. })
        ));
    }

    let reg_ios = session
        .register_push_token(
            MobilePushPlatform::Ios,
            "apns-token-abcdef".to_owned(),
            MobilePushPrivacy::Generic,
        )
        .unwrap();
    assert!(is_completed(&reg_ios));

    let reg_android = session
        .register_push_token(
            MobilePushPlatform::Android,
            "fcm-token-123456".to_owned(),
            MobilePushPrivacy::Typed,
        )
        .unwrap();
    assert!(is_completed(&reg_android));

    let unreg = session
        .unregister_push_token(Some(MobilePushPlatform::Android))
        .unwrap();
    assert!(is_completed(&unreg));

    let recorded = state.push_token_requests.lock();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].device_id, session.scope().device_id);
    assert_eq!(recorded[0].platform, "ios");
    assert_eq!(recorded[0].token, "apns-token-abcdef");
    assert_eq!(recorded[0].topic.as_deref(), Some("privacy:generic"));
    assert!(!recorded[0].unregister);

    assert_eq!(recorded[1].platform, "android");
    assert_eq!(recorded[1].token, "fcm-token-123456");
    assert_eq!(recorded[1].topic.as_deref(), Some("privacy:typed"));
    assert!(!recorded[1].unregister);

    assert_eq!(recorded[2].platform, "android");
    assert!(recorded[2].token.is_empty());
    assert!(recorded[2].unregister);
    session.close();
}

#[test]
fn cursor_paged_reads_forward_page_size_and_page_token() {
    let state = Arc::new(FakeState::default());
    *state.transcript.lock() = Some(v1::ListTranscriptResponse {
        rows: vec![v1::TranscriptItem {
            r#ref: wire_ref("transcript", "item-1", 1),
            thread_id: THREAD_COORDINATOR.to_owned(),
            turn_id: "turn-1".to_owned(),
            ordinal: 1,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                text: "hello paged".to_owned(),
                ..Default::default()
            })),
            ..Default::default()
        }],
        page: Some(v1::PageInfo {
            next_page_token: "tok-2".to_owned(),
            has_more: true,
            total_count_hint: Some(5),
        }),
        at: None,
        next_after_ordinal: Some(1),
    });

    let (session, _) = fake_session(state.clone());
    let page = session
        .list_transcript_page(
            THREAD_COORDINATOR.to_owned(),
            10,
            "tok-1".to_owned(),
            Some(0),
            None,
            Some(500),
            Some(10),
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.next_page_token, "tok-2");
    assert!(page.has_more);
    assert!(page.truncated);
    assert_eq!(page.next_after_ordinal, Some(1));

    let req = state.transcript_requests.lock().pop().unwrap();
    let req_page = req.window.unwrap().page.unwrap();
    assert_eq!(req_page.page_size, 10);
    assert_eq!(req_page.page_token, "tok-1");

    let missions = session.list_missions_page(None, 1, String::new()).unwrap();
    assert_eq!(missions.rows.len(), 1);
    if missions.has_more {
        let next = session
            .list_missions_page(None, 1, missions.next_page_token.clone())
            .unwrap();
        assert!(!next.rows.is_empty());
        assert_ne!(next.rows[0].id, missions.rows[0].id);
    }

    let requests = session.list_requests_page(None, 10, String::new()).unwrap();
    assert!(!requests.rows.is_empty());

    let markers = session
        .list_markers_page(THREAD_COORDINATOR.to_owned(), None)
        .unwrap();
    assert!(markers.complete);
    session.close();
}

#[test]
fn suspend_resume_and_fenced_outbox_auto_flush() {
    let state = Arc::new(FakeState::default());
    *state.queue_accept_any_fence.lock() = true;
    let (session, _) = fake_session(state.clone());

    assert!(!session.is_suspended());
    session.suspend().unwrap();
    assert!(session.is_suspended());
    assert!(session.is_offline());

    session
        .storage()
        .enqueue_offline_queue_fenced(
            session.scope(),
            THREAD_COORDINATOR,
            "queued while backgrounded",
            42,
            9,
        )
        .unwrap();
    assert_eq!(session.storage().offline_pending_count(session.scope()), 1);

    // Resuming re-establishes sync and automatically flushes the fenced outbox entry.
    session.resume().unwrap();
    assert!(!session.is_suspended());
    session
        .wait_until(
            |s| s.connection == MobileConnectionState::Live && s.outbox.is_empty(),
            TIMEOUT,
        )
        .unwrap();
    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
    assert_eq!(*state.delivered.lock(), 1);

    let wire = state.queued.lock().pop().expect("wire queue request");
    let meta = wire.meta.expect("meta");
    assert_eq!(meta.expected_revision, 42);
    assert_eq!(meta.target.expect("target").owner_epoch, 9);
    session.close();
}

/// The refused draft is on screen with its reason, survives another flush unsent, and leaves only when discarded.
fn assert_refused_until_discarded(
    session: &Arc<MobileSession>,
    state: &FakeState,
    id: &str,
    body: &str,
) {
    let sends = state.queued.lock().len();
    let outbox = session.snapshot().outbox;
    assert_eq!(outbox.len(), 1);
    assert_eq!(
        (
            outbox[0].client_request_id.as_str(),
            outbox[0].body.as_str(),
            outbox[0].refused_code.as_deref(),
        ),
        (id, body, Some("RevisionConflict"))
    );
    assert!(session.flush_outbox().unwrap().is_empty());
    assert_eq!(state.queued.lock().len(), sends, "never sent again");
    assert_eq!(session.snapshot().outbox.len(), 1);
    assert!(is_conflict(
        session.edit_outbox_entry(id.to_owned(), "changed".to_owned())
    ));
    assert!(session.cancel_outbox_entry(id.to_owned()).unwrap());
    assert!(session.snapshot().outbox.is_empty());
}

#[test]
fn a_draft_from_before_a_change_of_owner_is_refused_on_reconnect_and_stays_visible() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let id = queue_offline(&session, "for the old owner");
    *state.moved_owner_epoch.lock() = Some(2);

    let receipts = session.flush_outbox().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].phase, MobileReceiptPhase::Rejected);
    assert_eq!(*state.delivered.lock(), 0);
    assert_refused_until_discarded(&session, &state, &id, "for the old owner");
    session.close();
}

#[test]
fn a_lost_send_refused_after_a_change_of_owner_stays_visible() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let id = queue_offline(&session, "sent into the void");
    *state.queue_mode.lock() = QueueMode::Fail;
    assert!(session.flush_outbox().unwrap().is_empty());
    assert!(send_error(&session, &id).unwrap().contains("reply lost"));
    assert!(session.storage().has_pending_intent(session.scope(), &id));

    *state.queue_mode.lock() = QueueMode::Delegate;
    *state.moved_owner_epoch.lock() = Some(2);
    session.flush_outbox().unwrap();
    assert!(!session.storage().has_pending_intent(session.scope(), &id));
    assert_eq!(*state.delivered.lock(), 0);
    assert_refused_until_discarded(&session, &state, &id, "sent into the void");
    session.close();
}

#[test]
fn a_draft_with_the_same_owner_is_delivered_although_the_agent_moved() {
    let state = Arc::new(FakeState::default());
    let (session, controls) = fake_session(state.clone());
    load_agents(&session);
    let snap = session.snapshot();
    let owner_epoch = session.store().snapshot().missions[MISSION_LIVE].owner_epoch;
    assert_ne!(owner_epoch, 0, "a mission always has an owner epoch");
    let revision = |snap: &MobileSnapshot| {
        let mut agents = snap.agents.iter();
        agents.find(|a| a.id == AGENT_COORDINATOR).unwrap().revision
    };
    let before = revision(&snap);

    session.set_offline(true);
    session
        .queue_message_fenced(
            ENV_LOCAL.to_owned(),
            THREAD_COORDINATOR.to_owned(),
            "still yours".to_owned(),
            new_request_id(),
        )
        .unwrap();
    inject(
        &controls,
        ScenarioInput::LinkDown {
            agent_ids: vec![AGENT_COORDINATOR.to_owned()],
        },
    );
    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: Vec::new(),
        },
    );
    session.set_offline(false);
    session
        .wait_until(move |s| revision(s) > before, TIMEOUT)
        .unwrap();

    let receipts = session.flush_outbox().unwrap();
    assert_eq!(receipts.len(), 1);
    assert!(is_completed(&receipts[0]), "{:?}", receipts[0]);
    let wire = state.queued.lock().pop().expect("wire send request");
    let meta = wire.meta.expect("meta");
    assert_eq!(meta.expected_revision, 0);
    assert_eq!(meta.target.expect("target").owner_epoch, owner_epoch);
    assert!(session.snapshot().outbox.is_empty());
    session.close();
}

#[test]
fn reconnect_after_transport_drop_auto_flushes_outbox() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());

    // Inject a transient reconnect failure, queue an offline message, and trigger reconnect.
    *state.sync_fail_next.lock() = 1;
    session
        .storage()
        .enqueue_offline_queue_fenced(
            session.scope(),
            THREAD_COORDINATOR,
            "queued during link drop",
            0,
            0,
        )
        .unwrap();
    assert_eq!(session.storage().offline_pending_count(session.scope()), 1);

    session.store().reconnect_now();
    if let Err(err) = session.wait_until(
        |s| s.connection == MobileConnectionState::Live && s.outbox.is_empty(),
        TIMEOUT,
    ) {
        panic!(
            "wait_until failed ({err:?}): conn={:?} pending={} sync_fail_next={} delivered={} queued={}",
            session.snapshot().connection,
            session.storage().offline_pending_count(session.scope()),
            *state.sync_fail_next.lock(),
            *state.delivered.lock(),
            state.queued.lock().len(),
        );
    }
    assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
    assert_eq!(*state.delivered.lock(), 1);
    session.close();
}
