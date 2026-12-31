use crate::common::{DEVICE, phase, provider_descriptor, scope, target, until, within};
use akort_client::shadow::atlas::*;
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, ClientError, Collection, Command, ConnectionState,
    DeviceScope, DeviceStorage, Inbound, InterestPhase, InterestSpec, LocalBatch, LocalState,
    MemoryDeviceStorage, PendingIntent, ProviderListing, Rpc, ShadowBackend, StoreSnapshot, v1,
};
use parking_lot::Mutex;
use prost::Message;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

mod commands;
mod guards;
mod hydration;
mod outbox;
mod pr_rows;
mod refreshes;
mod round_trips;
mod rows;
mod scheduled;

use rows::*;

fn live(snapshot: &StoreSnapshot, interest: &str) -> bool {
    snapshot
        .interest(interest)
        .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
}

#[derive(Default)]
struct MockResponses {
    list_account_sources: Option<Result<v1::ListAccountSourcesResponse, ClientError>>,
    list_policies: Option<Result<v1::ListPoliciesResponse, ClientError>>,
    list_imports: Option<Result<v1::ListImportsResponse, ClientError>>,
    list_import_items: Option<Result<v1::ListImportItemsResponse, ClientError>>,
    list_review_guide: Option<Result<v1::ListReviewGuideResponse, ClientError>>,
    list_thread_read_grants: Option<Result<v1::ListThreadReadGrantsResponse, ClientError>>,
    list_tab_bindings: Option<Result<v1::ListTabBindingsResponse, ClientError>>,
    get_update_status: Option<Result<v1::UpdateStatus, ClientError>>,
    get_model_approval_policy: Option<Result<v1::ModelApprovalPolicy, ClientError>>,
    list_transcript: Option<Result<v1::ListTranscriptResponse, ClientError>>,
    lane_inspect: Option<Result<v1::LaneInspection, ClientError>>,
    get_design_gate: Option<Result<v1::DesignGate, ClientError>>,
    fetch_artifact: Option<Vec<v1::ArtifactChunk>>,
    list_pr_checks: Option<Result<v1::ListPrChecksResponse, ClientError>>,
    list_threads: Option<Result<v1::ListThreadsResponse, ClientError>>,
    list_changes: Option<Result<v1::ListChangesResponse, ClientError>>,
    list_hunks: Option<Result<v1::ListHunksResponse, ClientError>>,
    list_markers: Option<Result<v1::ListMarkersResponse, ClientError>>,
    list_scheduled_tasks: Option<Result<v1::ListScheduledTasksResponse, ClientError>>,
    list_project_records: Option<Result<v1::ListProjectRecordsResponse, ClientError>>,
    docs_index: Option<Result<v1::DocsIndexResponse, ClientError>>,
    docs_for_files: Option<Result<v1::DocsForFilesResponse, ClientError>>,
    docs_search: Option<Result<v1::DocsSearchResponse, ClientError>>,
    docs_read: Option<Result<v1::DocsReadResponse, ClientError>>,
    docs_list_stale: Option<Result<v1::DocsListStaleResponse, ClientError>>,
    upload_artifact: Option<Result<v1::UploadArtifactResponse, ClientError>>,
    mint_bridge_token: Option<Result<v1::MintBridgeTokenResponse, ClientError>>,
}

struct MockState {
    calls: Mutex<Vec<(String, Vec<u8>)>>,
    subscribes: Mutex<Vec<v1::SubscribeRequest>>,
    acks: Mutex<Vec<v1::AckFrame>>,
    subscribe_count: watch::Sender<usize>,
    hold_next: Mutex<Option<oneshot::Receiver<()>>>,
    silent_resubscribe: AtomicBool,
    responses: Mutex<MockResponses>,
    fetch_calls: AtomicUsize,
    call_seq: watch::Sender<usize>,
    read_holds: Mutex<Vec<(String, oneshot::Receiver<()>)>>,
    page_size: AtomicUsize,
    events: Mutex<Option<mpsc::Sender<Result<v1::ServerFrame, ClientError>>>>,
    cursor: AtomicU64,
}

impl Default for MockState {
    fn default() -> Self {
        let (subscribe_count, _) = watch::channel(0);
        let (call_seq, _) = watch::channel(0);
        Self {
            calls: Mutex::new(Vec::new()),
            subscribes: Mutex::new(Vec::new()),
            acks: Mutex::new(Vec::new()),
            subscribe_count,
            hold_next: Mutex::new(None),
            silent_resubscribe: AtomicBool::new(false),
            responses: Mutex::new(MockResponses {
                list_account_sources: Some(Ok(account_sources(Vec::new()))),
                ..Default::default()
            }),
            fetch_calls: AtomicUsize::new(0),
            call_seq,
            read_holds: Mutex::new(Vec::new()),
            page_size: AtomicUsize::new(0),
            events: Mutex::new(None),
            cursor: AtomicU64::new(0),
        }
    }
}

impl MockState {
    fn record(&self, method: &str, payload: &[u8]) {
        let len = {
            let mut calls = self.calls.lock();
            calls.push((method.to_owned(), payload.to_vec()));
            calls.len()
        };
        self.call_seq.send_replace(len);
    }

    /// Parks the next `method` read until the returned sender fires; the response is captured at call time.
    fn hold_read(&self, method: &str) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        self.read_holds.lock().push((method.to_owned(), rx));
        tx
    }

    /// Claims the hold for this `method` call at call time, so concurrent callers never race for it.
    fn take_hold(&self, method: &str) -> Option<oneshot::Receiver<()>> {
        let mut holds = self.read_holds.lock();
        holds
            .iter()
            .position(|(name, _)| name == method)
            .map(|i| holds.remove(i).1)
    }

    /// Pushes one live delta on the `environment` interest's current generation.
    async fn emit(&self, change: v1::event::Change) {
        self.emit_for("environment", change).await;
    }

    /// Pushes one live delta on `interest_id`'s current generation.
    async fn emit_for(&self, interest_id: &str, change: v1::event::Change) {
        let generation = self
            .subscribes
            .lock()
            .iter()
            .rev()
            .find(|s| s.interest_id == interest_id)
            .unwrap_or_else(|| panic!("{interest_id} subscribed"))
            .generation;
        let cursor = self.cursor.fetch_add(1, Ordering::SeqCst) + 1;
        let tx = self.events.lock().clone().expect("sync stream open");
        tx.send(Ok(v1::ServerFrame {
            frame: Some(v1::server_frame::Frame::Delta(v1::DeltaFrame {
                cursor,
                interest_id: interest_id.into(),
                generation,
                event: Some(v1::Event {
                    event_id: format!("evt-{cursor}"),
                    client_request_id: None,
                    change: Some(change),
                }),
            })),
        }))
        .await
        .expect("deliver delta");
    }

    /// Serves `rows` one page at a time, keyed by a numeric offset token; a page honors the smaller of the mock's and the caller's size.
    fn page<T>(
        &self,
        mut rows: Vec<T>,
        token: &str,
        requested: u32,
    ) -> (Vec<T>, Option<v1::PageInfo>) {
        let size = match (self.page_size.load(Ordering::SeqCst), requested as usize) {
            (0, _) => return (rows, None),
            (size, 0) => size,
            (size, asked) => size.min(asked),
        };
        let start = token.parse::<usize>().unwrap_or(0).min(rows.len());
        let end = (start + size).min(rows.len());
        let has_more = end < rows.len();
        let page: Vec<T> = rows.drain(start..end).collect();
        let info = v1::PageInfo {
            next_page_token: if has_more {
                end.to_string()
            } else {
                String::new()
            },
            has_more,
            total_count_hint: None,
        };
        (page, Some(info))
    }

    async fn wait_for_calls(&self, method: &str, count: usize) {
        let mut rx = self.call_seq.subscribe();
        loop {
            rx.borrow_and_update();
            if self.call_count(method) >= count {
                return;
            }
            within(rx.changed())
                .await
                .expect("mock call sender dropped");
        }
    }

    fn recorded(&self, method: &str) -> Vec<Vec<u8>> {
        self.calls
            .lock()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, payload)| payload.clone())
            .collect()
    }

    fn call_count(&self, method: &str) -> usize {
        self.recorded(method).len()
    }

    async fn wait_for_subscribes(&self, count: usize) {
        let mut rx = self.subscribe_count.subscribe();
        loop {
            if *rx.borrow_and_update() >= count {
                return;
            }
            within(rx.changed())
                .await
                .expect("mock subscribe sender dropped");
        }
    }
}

#[derive(Clone)]
struct MockClient {
    base: Arc<dyn AkortClient>,
    state: Arc<MockState>,
}

fn mock() -> (MockClient, Arc<MockState>) {
    let (backend, _) = ShadowBackend::atlas();
    let base: Arc<dyn AkortClient> = Arc::new(backend.with_device_id(DEVICE));
    let state = Arc::new(MockState::default());
    (
        MockClient {
            base,
            state: state.clone(),
        },
        state,
    )
}

impl MockClient {
    fn record_command<T: Message>(
        &self,
        method: &'static str,
        meta: Option<v1::CommandMeta>,
        request: &T,
    ) -> Rpc<v1::Receipt> {
        let state = self.state.clone();
        state.record(method, &request.encode_to_vec());
        Box::pin(async move {
            let held = state.hold_next.lock().take();
            if let Some(rx) = held {
                let _ = rx.await;
            }
            let meta = meta.unwrap_or_default();
            Ok(v1::Receipt {
                client_request_id: meta.client_request_id,
                target: meta.target,
                phase: Some(v1::ReceiptPhase::Completed as i32),
                revision: 1,
                committed_at: None,
                result: None,
                issue: None,
            })
        })
    }
}

fn decode<T: Message + Default>(bytes: &[u8]) -> T {
    T::decode(bytes).expect("decode recorded request")
}

fn last_decoded<T: Message + Default>(state: &MockState, method: &str) -> T {
    let payloads = state.recorded(method);
    let last = payloads.last().expect("recorded call");
    decode(last)
}

macro_rules! delegate_unary {
        ($( $method:ident($req:ident) -> $resp:ident; )*) => {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.base.$method(request)
                }
            )*
        };
    }

macro_rules! mock_receipt_methods {
        ($( $method:ident($req:ident); )*) => {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::Receipt> {
                    let meta = request.meta.clone();
                    self.record_command(stringify!($method), meta, &request)
                }
            )*
        };
    }

macro_rules! mock_response_methods {
        ($( $method:ident($req:ident) -> $resp:ident, $default:expr; )*) => {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let state = self.state.clone();
                    let payload = request.encode_to_vec();
                    let response = state.responses.lock().$method.clone();
                    let held = state.take_hold(stringify!($method));
                    Box::pin(async move {
                        state.record(stringify!($method), &payload);
                        if let Some(rx) = held {
                            let _ = rx.await;
                        }
                        match response {
                            Some(result) => result,
                            None => $default,
                        }
                    })
                }
            )*
        };
    }

macro_rules! mock_paged_methods {
        ($( $method:ident($req:ident) -> $resp:ident; )*) => {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let state = self.state.clone();
                    let payload = request.encode_to_vec();
                    let page = request.window.as_ref().and_then(|w| w.page.clone()).unwrap_or_default();
                    let response = state.responses.lock().$method.clone();
                    let held = state.take_hold(stringify!($method));
                    state.record(stringify!($method), &payload);
                    Box::pin(async move {
                        if let Some(rx) = held {
                            let _ = rx.await;
                        }
                        match response {
                            Some(Ok(mut full)) => {
                                let (rows, page) = state.page(
                                    std::mem::take(&mut full.rows),
                                    &page.page_token,
                                    page.page_size,
                                );
                                full.rows = rows;
                                if page.is_some() {
                                    full.page = page;
                                }
                                Ok(full)
                            }
                            Some(Err(error)) => Err(error),
                            None => Ok(Default::default()),
                        }
                    })
                }
            )*
        };
    }

impl AkortClient for MockClient {
    delegate_unary! {
        list_missions(ListMissionsRequest) -> ListMissionsResponse; list_waves(ListWavesRequest) -> ListWavesResponse;
        list_queue(ListQueueRequest) -> ListQueueResponse; list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse;
        list_requests(ListRequestsRequest) -> ListRequestsResponse; list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse;
        get_receipt(ReceiptQuery) -> ReceiptLookup; create_mission(CreateMissionRequest) -> Receipt;
        archive_mission(ArchiveMissionRequest) -> Receipt; edit_queue(EditQueueRequest) -> Receipt;
        steer(SteerRequest) -> Receipt; update_stage(UpdateStageRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt;
        escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
        list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
        list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
        stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt;
        pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt;
        list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
        list_nodes(ListNodesRequest) -> ListNodesResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse;
        list_milestones(ListMilestonesRequest) -> ListMilestonesResponse; list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse; list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; list_contracts(ListContractsRequest) -> ListContractsResponse;
        list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse; get_lane_gate(Target) -> LaneGate; get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport;
        edit_node(EditNodeRequest) -> Receipt; review_delta(ReviewDeltaRequest) -> Receipt; run_ready(RunReadyRequest) -> Receipt; grant_files(GrantFilesRequest) -> Receipt;
        release_files(ReleaseFilesRequest) -> Receipt; publish_contract(PublishContractRequest) -> Receipt; plan_verify_lane(PlanVerifyLaneRequest) -> Receipt; review_submit(ReviewSubmitRequest) -> Receipt;
        triage_finding(TriageFindingRequest) -> Receipt; update_finding(UpdateFindingRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt; retry_landing(RetryLandingRequest) -> Receipt;
        compact_plan(CompactPlanRequest) -> Receipt; list_prs(ListPrsRequest) -> ListPrsResponse;
        link_pr(LinkPrRequest) -> Receipt; unlink_pr(UnlinkPrRequest) -> Receipt;
        watch_pr(WatchPrRequest) -> Receipt; reply(ReplyRequest) -> Receipt; resolve_thread(ResolveThreadRequest) -> Receipt; approve_pr(ApprovePrRequest) -> Receipt;
        withdraw_merge(WithdrawMergeRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse; list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse;
        list_accounts(ListAccountsRequest) -> ListAccountsResponse; list_pins(ListPinsRequest) -> ListPinsResponse; list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse;
        get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
        list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse; list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt;
        discover_models(DiscoverModelsRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
        update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt;
        list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse; list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse;
        list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
        revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
        dispatch_branch(DispatchBranchRequest) -> Receipt; handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
        acquire_lease(AcquireLeaseRequest) -> Receipt; release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt;
        search(SearchRequest) -> SearchResponse; invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;

    }

    mock_receipt_methods! {
        add_account_source(AddAccountSourceRequest);
        update_account_source(UpdateAccountSourceRequest);
        remove_account_source(RemoveAccountSourceRequest);
        reorder_account_sources(ReorderAccountSourcesRequest);
        set_model_approval_policy(SetModelApprovalPolicyRequest);
        approve_model(ApproveModelRequest);
        deny_model(DenyModelRequest);
        answer_request(AnswerRequestRequest);
        create_thread_read_grant(CreateThreadReadGrantRequest);
        revoke_thread_read_grant(RevokeThreadReadGrantRequest);
        adopt_agent(AdoptAgentRequest);
        update_scope(UpdateScopeRequest);
        open_wave(OpenWaveRequest);
        seal_wave(SealWaveRequest);
        notify_watcher_parent(NotifyWatcherParentRequest);
        declare_resource(DeclareResourceRequest);
        mark_done(MarkDoneRequest);
        attach_design(AttachDesignRequest);
        approve_design(ApproveDesignRequest);
        revise_design(ReviseDesignRequest);
        waive_design_gate(WaiveDesignGateRequest);
        bind_tab(BindTabRequest);
        unbind_tab(UnbindTabRequest);
        revoke_bridge_token(RevokeBridgeTokenRequest);
        check_for_update(CheckForUpdateRequest);
        stage_update(StageUpdateRequest);
        apply_update(ApplyUpdateRequest);
        cancel_update(CancelUpdateRequest);
        set_update_policy(SetUpdatePolicyRequest);
        preview_import(PreviewImportRequest);
        stage_import(StageImportRequest);
        commit_import(CommitImportRequest);
        cancel_import(CancelImportRequest);
        remove_import(RemoveImportRequest);
        generate_guide(GenerateGuideRequest);
        docs_upsert(DocsUpsertRequest);
        docs_mark_verified(DocsMarkVerifiedRequest);
        docs_rebuild_index(DocsRebuildIndexRequest);
        set_project_repo(SetProjectRepoRequest);
        send(SendRequest);
        register_push_token(RegisterPushTokenRequest);
        launch_local_account_login(LaunchLocalAccountLoginRequest);
    }

    mock_paged_methods! {
        list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse;
        list_policies(ListPoliciesRequest) -> ListPoliciesResponse;
        list_imports(ListImportsRequest) -> ListImportsResponse;
        list_import_items(ListImportItemsRequest) -> ListImportItemsResponse;
        list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
        list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
        list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse;
        list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse;
        list_threads(ListThreadsRequest) -> ListThreadsResponse;
        list_changes(ListChangesRequest) -> ListChangesResponse;
        list_hunks(ListHunksRequest) -> ListHunksResponse;
        list_markers(ListMarkersRequest) -> ListMarkersResponse;
        list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse;
        list_project_records(ListProjectRecordsRequest) -> ListProjectRecordsResponse;
    }

    mock_response_methods! {
        docs_index(DocsIndexRequest) -> DocsIndexResponse, Ok(Default::default());
        docs_for_files(DocsForFilesRequest) -> DocsForFilesResponse, Ok(Default::default());
        docs_search(DocsSearchRequest) -> DocsSearchResponse, Ok(Default::default());
        docs_read(DocsReadRequest) -> DocsReadResponse, Ok(Default::default());
        docs_list_stale(DocsListStaleRequest) -> DocsListStaleResponse, Ok(Default::default());
        upload_artifact(UploadArtifactRequest) -> UploadArtifactResponse, Ok(Default::default());
        mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse, Ok(Default::default());
        get_update_status(GetUpdateStatusRequest) -> UpdateStatus, Ok(update_status());
        get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy, Ok(v1::ModelApprovalPolicy::default());
        list_transcript(ListTranscriptRequest) -> ListTranscriptResponse, Ok(v1::ListTranscriptResponse::default());
        lane_inspect(Target) -> LaneInspection, Ok(v1::LaneInspection::default());
        get_design_gate(Target) -> DesignGate, Ok(v1::DesignGate::default());
    }

    fn stage_batch(&self, request: v1::StageBatchRequest) -> Rpc<v1::Receipt> {
        self.state.record("stage_batch", &request.encode_to_vec());
        self.base.stage_batch(request)
    }

    fn sync_events(&self, mut outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
        let state = self.state.clone();
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(64);
            *state.events.lock() = Some(tx.clone());
            tokio::spawn(async move {
                while let Some(frame) = outbound.next().await {
                    match frame.frame {
                        Some(v1::client_frame::Frame::Subscribe(request)) => {
                            let first = {
                                let mut subs = state.subscribes.lock();
                                let first =
                                    !subs.iter().any(|s| s.interest_id == request.interest_id);
                                subs.push(request.clone());
                                first
                            };
                            state
                                .subscribe_count
                                .send_replace(state.subscribes.lock().len());
                            if state.silent_resubscribe.load(Ordering::SeqCst) && !first {
                                continue;
                            }
                            let _ = tx
                                .send(Ok(v1::ServerFrame {
                                    frame: Some(v1::server_frame::Frame::Ready(
                                        v1::SubscribeReady {
                                            interest_id: request.interest_id.clone(),
                                            generation: request.generation,
                                            snapshot_cursor: 0,
                                            stream_epoch: "epoch-1".into(),
                                        },
                                    )),
                                }))
                                .await;
                            let _ = tx
                                .send(Ok(v1::ServerFrame {
                                    frame: Some(v1::server_frame::Frame::CaughtUp(
                                        v1::CaughtUpFrame {
                                            interest_id: request.interest_id,
                                            generation: request.generation,
                                            cursor: 0,
                                        },
                                    )),
                                }))
                                .await;
                        }
                        Some(v1::client_frame::Frame::Ack(ack)) => {
                            state.acks.lock().push(ack);
                        }
                        _ => {}
                    }
                }
            });
            Ok(Box::pin(ReceiverStream::new(rx)) as Inbound)
        })
    }

    fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
        let state = self.state.clone();
        Box::pin(async move {
            state.fetch_calls.fetch_add(1, Ordering::SeqCst);
            state.record("fetch_artifact", &request.encode_to_vec());
            let chunks = state
                .responses
                .lock()
                .fetch_artifact
                .clone()
                .unwrap_or_default();
            let stream =
                tokio_stream::iter(chunks.into_iter().map(Ok::<v1::ArtifactChunk, ClientError>));
            Ok(Box::pin(stream) as ArtifactStream)
        })
    }
}

fn mock_with_state() -> (Arc<dyn AkortClient>, Arc<MockState>) {
    let (client, state) = mock();
    (Arc::new(client), state)
}

async fn done(future: Rpc<v1::Receipt>) -> v1::Receipt {
    let receipt = future.await.expect("command succeeds");
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    receipt
}

async fn started(client: Arc<dyn AkortClient>) -> AkortStore {
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    until(&store, |s| live(s, "environment")).await;
    store
}

#[derive(Clone, Default)]
struct RecordingStorage {
    inner: MemoryDeviceStorage,
    intents: Arc<Mutex<Vec<PendingIntent>>>,
}

impl DeviceStorage for RecordingStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.inner.load(scope)
    }
    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        self.intents.lock().extend(batch.put_intents.clone());
        self.inner.commit(batch)
    }
}

fn keys<V>(map: &std::collections::BTreeMap<String, V>) -> Vec<&str> {
    map.keys().map(String::as_str).collect()
}

fn assert_untouched(state: &MockState, storage: &RecordingStorage, store: &AkortStore) {
    assert!(
        state.calls.lock().is_empty(),
        "rejected before transport: {:?}",
        state
            .calls
            .lock()
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        storage.inner.commit_count(),
        0,
        "rejected before the outbox"
    );
    assert!(storage.intents.lock().is_empty());
    assert!(store.snapshot().pending.is_empty());
}

fn expected_revision(state: &MockState, method: &str) -> u64 {
    let payload = state.recorded(method);
    let payload = payload.last().expect("recorded command");
    let meta = match method {
        "stage_import" => decode::<v1::StageImportRequest>(payload).meta,
        "commit_import" => decode::<v1::CommitImportRequest>(payload).meta,
        "cancel_import" => decode::<v1::CancelImportRequest>(payload).meta,
        "remove_import" => decode::<v1::RemoveImportRequest>(payload).meta,
        "approve_design" => decode::<v1::ApproveDesignRequest>(payload).meta,
        "revise_design" => decode::<v1::ReviseDesignRequest>(payload).meta,
        "waive_design_gate" => decode::<v1::WaiveDesignGateRequest>(payload).meta,
        "attach_design" => decode::<v1::AttachDesignRequest>(payload).meta,
        "set_model_approval_policy" => decode::<v1::SetModelApprovalPolicyRequest>(payload).meta,
        other => panic!("no meta decoder for {other}"),
    };
    meta.expect("command meta").expected_revision
}

fn grant_page_tokens(state: &MockState) -> Vec<String> {
    state
        .recorded("list_thread_read_grants")
        .iter()
        .map(|payload| {
            decode::<v1::ListThreadReadGrantsRequest>(payload)
                .window
                .and_then(|w| w.page)
                .map(|p| p.page_token)
                .unwrap_or_default()
        })
        .collect()
}

fn ids<'a, T>(rows: &[&'a T], id: impl Fn(&'a T) -> &'a str) -> Vec<&'a str> {
    rows.iter().map(|row| id(*row)).collect()
}

fn rid_of(r: &Option<v1::Ref>) -> &str {
    r.as_ref().map_or("", |r| r.id.as_str())
}

fn page_tokens<R: Message + Default>(
    state: &MockState,
    method: &str,
    window: impl Fn(R) -> Option<v1::Window>,
) -> Vec<String> {
    state
        .recorded(method)
        .iter()
        .map(|payload| {
            window(decode::<R>(payload))
                .and_then(|w| w.page)
                .map(|p| p.page_token)
                .unwrap_or_default()
        })
        .collect()
}
