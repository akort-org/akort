//! Shadow client that serves some threads from a long made-up transcript, page by page.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use akort_client::{AkortClient, ClientError, Inbound, Rpc};
use akort_gpui::v1::{self, transcript_item::Body};
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

/// What happens to one request for an older page.
pub enum Page {
    Serve,
    /// Answered only once released.
    Hold(oneshot::Receiver<()>),
    Refuse,
    /// The task that loads it dies.
    Die,
}

#[derive(Clone, Copy)]
pub struct Thread {
    /// Messages 1 to `messages` exist.
    pub messages: u64,
    /// The host serves at most this many as the newest page.
    pub newest: u64,
    /// The host serves at most this many as an older page.
    pub page: u64,
    /// Messages draw nothing.
    pub is_blank: bool,
    /// The first message quotes the second.
    pub quote: Option<(u64, u64)>,
    /// Makes the message of a thread at an ordinal, in place of the usual words.
    pub make: Option<fn(&str, u64) -> v1::TranscriptItem>,
}

#[derive(Default)]
pub struct PagedHost {
    pub threads: Mutex<HashMap<String, Thread>>,
    /// Plans for the next older pages of each thread; served when there is none.
    pub next: Mutex<HashMap<String, VecDeque<Page>>>,
    /// Requests for older pages, each as the thread and the message that it precedes.
    pub asked: Mutex<Vec<(String, u64)>>,
}

pub fn message_id(thread_id: &str, ordinal: u64) -> String {
    format!("{thread_id}-{ordinal:06}")
}

fn message(thread_id: &str, ordinal: u64, thread: Thread) -> v1::TranscriptItem {
    if let Some(make) = thread.make {
        return make(thread_id, ordinal);
    }
    let lines = (0..ordinal % 4).map(|line| format!("\n\nLine {line} of {ordinal}"));
    let text = format!("Message {ordinal}{}", lines.collect::<String>());
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript_item".to_owned(),
            id: message_id(thread_id, ordinal),
            revision: 1,
            ..Default::default()
        }),
        thread_id: thread_id.to_owned(),
        ordinal,
        body: (!thread.is_blank).then(|| {
            Body::Text(v1::TextSegment {
                text,
                ..Default::default()
            })
        }),
        citations: thread
            .quote
            .filter(|(quoting, _)| *quoting == ordinal)
            .map(|(_, source)| v1::MessageCitation {
                id: "quote".to_owned(),
                source_item_id: message_id(thread_id, source),
                quoted_text: "words".to_owned(),
                ..Default::default()
            })
            .into_iter()
            .collect(),
        ..Default::default()
    }
}

impl PagedHost {
    /// The ID that a thread's message at `ordinal` has.
    pub fn id_of(&self, thread_id: &str, ordinal: u64) -> String {
        let make = self
            .threads
            .lock()
            .unwrap()
            .get(thread_id)
            .and_then(|t| t.make);
        let made = make.and_then(|make| make(thread_id, ordinal).r#ref);
        made.map_or_else(|| message_id(thread_id, ordinal), |made| made.id)
    }

    pub fn plan(&self, thread_id: &str, page: Page) {
        let mut next = self.next.lock().unwrap();
        next.entry(thread_id.to_owned())
            .or_default()
            .push_back(page);
    }

    pub fn asked_for(&self, thread_id: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|(id, _)| id == thread_id).count()
    }
}

pub struct PagedClient {
    pub inner: Arc<dyn AkortClient>,
    pub host: Arc<PagedHost>,
}

impl PagedClient {
    fn page(&self, mut request: v1::ListTranscriptRequest) -> Rpc<v1::ListTranscriptResponse> {
        let window = request.window.clone().unwrap_or_default();
        let thread_id = window.target.and_then(|target| target.thread_id);
        let thread = thread_id.and_then(|id| {
            let threads = self.host.threads.lock().unwrap();
            Some((id.clone(), *threads.get(&id)?))
        });
        let Some((id, thread)) = thread else {
            return self.inner.list_transcript(request);
        };
        let asked = window.page.unwrap_or_default();
        let before: Option<u64> = (!asked.page_token.is_empty())
            .then(|| asked.page_token.parse().expect("a token of this host"));
        let plan = before.map(|before| {
            self.host.asked.lock().unwrap().push((id.clone(), before));
            let mut next = self.host.next.lock().unwrap();
            let planned = next.get_mut(&id).and_then(VecDeque::pop_front);
            planned.unwrap_or(Page::Serve)
        });
        if let Some(page) = request.window.as_mut().and_then(|w| w.page.as_mut()) {
            page.page_token.clear();
        }
        // The shadow knows the cursor of the answer.
        let answer = self.inner.list_transcript(request);
        Box::pin(async move {
            match plan {
                None | Some(Page::Serve) => {}
                Some(Page::Hold(release)) => {
                    release.await.ok();
                }
                Some(Page::Refuse) => return Err(ClientError::Transport("link down".into())),
                Some(Page::Die) => panic!("planned fault"),
            }
            let end = before.unwrap_or(thread.messages + 1);
            let most = if before.is_some() {
                thread.page
            } else {
                thread.newest
            };
            let first = end.saturating_sub(most.min(asked.page_size.into())).max(1);
            let has_more = first > 1;
            let mut answer = answer.await?;
            answer.rows = (first..end).map(|at| message(&id, at, thread)).collect();
            answer.page = Some(v1::PageInfo {
                has_more,
                next_page_token: if has_more {
                    first.to_string()
                } else {
                    String::new()
                },
                ..Default::default()
            });
            Ok(answer)
        })
    }
}

macro_rules! delegate_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for PagedClient {
            $( fn $method(&self, r: v1::$req) -> Rpc<v1::$resp> { self.inner.$method(r) } )*
            fn sync_events(&self, out: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(out)
            }
            fn list_transcript(&self, r: v1::ListTranscriptRequest) -> Rpc<v1::ListTranscriptResponse> {
                self.page(r)
            }
        }
    };
}

delegate_client! {
    list_project_records(ListProjectRecordsRequest) -> ListProjectRecordsResponse; list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    upload_artifact(UploadArtifactRequest) -> UploadArtifactResponse; preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt; remove_import(RemoveImportRequest) -> Receipt;
    create_mission(CreateMissionRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt;
    update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt;
    create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
    list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
    list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt;
    pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt;
    open_wave(OpenWaveRequest) -> Receipt; seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
    list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_nodes(ListNodesRequest) -> ListNodesResponse;
    list_edges(ListEdgesRequest) -> ListEdgesResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
    list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse; list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; list_contracts(ListContractsRequest) -> ListContractsResponse; list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse;
    get_lane_gate(Target) -> LaneGate; lane_inspect(Target) -> LaneInspection; get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport;
    edit_node(EditNodeRequest) -> Receipt; review_delta(ReviewDeltaRequest) -> Receipt; run_ready(RunReadyRequest) -> Receipt; grant_files(GrantFilesRequest) -> Receipt;
    release_files(ReleaseFilesRequest) -> Receipt; publish_contract(PublishContractRequest) -> Receipt; plan_verify_lane(PlanVerifyLaneRequest) -> Receipt; review_submit(ReviewSubmitRequest) -> Receipt;
    triage_finding(TriageFindingRequest) -> Receipt; update_finding(UpdateFindingRequest) -> Receipt; mark_done(MarkDoneRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt;
    retry_landing(RetryLandingRequest) -> Receipt; compact_plan(CompactPlanRequest) -> Receipt; update_scope(UpdateScopeRequest) -> Receipt; adopt_agent(AdoptAgentRequest) -> Receipt;
    attach_design(AttachDesignRequest) -> Receipt; get_design_gate(Target) -> DesignGate; approve_design(ApproveDesignRequest) -> Receipt; revise_design(ReviseDesignRequest) -> Receipt;
    waive_design_gate(WaiveDesignGateRequest) -> Receipt; list_prs(ListPrsRequest) -> ListPrsResponse; list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    list_threads(ListThreadsRequest) -> ListThreadsResponse; list_changes(ListChangesRequest) -> ListChangesResponse; list_hunks(ListHunksRequest) -> ListHunksResponse; link_pr(LinkPrRequest) -> Receipt;
    unlink_pr(UnlinkPrRequest) -> Receipt; watch_pr(WatchPrRequest) -> Receipt; generate_guide(GenerateGuideRequest) -> Receipt; reply(ReplyRequest) -> Receipt;
    resolve_thread(ResolveThreadRequest) -> Receipt; approve_pr(ApprovePrRequest) -> Receipt; withdraw_merge(WithdrawMergeRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse;
    list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse; list_accounts(ListAccountsRequest) -> ListAccountsResponse; list_pins(ListPinsRequest) -> ListPinsResponse;
    list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse; get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
    list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse; list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse;
    list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt; discover_models(DiscoverModelsRequest) -> Receipt;
    set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt; update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt;
    set_account_status(SetAccountStatusRequest) -> Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy; set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
    approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt; list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt; reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    list_routes(ListRoutesRequest) -> ListRoutesResponse; list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse; list_waiters(ListWaitersRequest) -> ListWaitersResponse;
    list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt; dispatch_branch(DispatchBranchRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt;
    search(SearchRequest) -> SearchResponse; list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt;
    invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
    check_for_update(CheckForUpdateRequest) -> Receipt; stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt; send(SendRequest) -> Receipt;
    steer(SteerRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt; list_requests(ListRequestsRequest) -> ListRequestsResponse; stage_batch(StageBatchRequest) -> Receipt;
    get_receipt(ReceiptQuery) -> ReceiptLookup;
}
