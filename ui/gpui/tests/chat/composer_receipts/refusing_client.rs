//! Shadow client whose commands can be refused, delayed or lost on the way in or out.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use akort_client::{AkortClient, ClientError, Inbound, Rpc};
use akort_gpui::v1;
use tokio::sync::oneshot;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;

/// What happens to one send, steer, route switch or request answer.
pub enum Fault {
    None,
    /// Reaches the host only once released.
    HoldRequest(oneshot::Receiver<()>),
    /// Takes effect at once; the reply waits.
    HoldReply(oneshot::Receiver<()>),
    /// Takes effect at once; the reply is lost.
    LoseReply,
    /// Never reaches the host.
    LoseRequest,
    /// The host refuses it outright.
    Refuse,
    /// The host answers with a rejection receipt that carries this issue.
    Reject(Box<v1::Issue>),
}

impl Fault {
    pub fn reject_invalid() -> Self {
        Self::Reject(Box::new(v1::Issue {
            code: Some(v1::IssueCode::InvalidArgument as i32),
            ..Default::default()
        }))
    }
}

#[derive(Default)]
pub struct Faults {
    pub refuse_next_edit: AtomicBool,
    /// Receipts are neither streamed nor found by lookup.
    pub hide_receipts: AtomicBool,
    /// Request changes are not streamed, so the store keeps the rows it has.
    pub hide_requests: AtomicBool,
    pub refuse_request_lists: AtomicBool,
    /// The task that uploads the next message body dies.
    pub panic_on_next_stage: AtomicBool,
    /// This request is on the second page of every request list, or on none.
    pub paged_out: Mutex<Option<PagedOut>>,
    pub next: Mutex<VecDeque<Fault>>,
    /// Like `next`, for request answers only.
    pub next_answer: Mutex<VecDeque<Fault>>,
    /// Like `next`, for new missions only.
    pub next_create: Mutex<VecDeque<Fault>>,
    /// Client request ID of every send, steer and route switch, in order.
    pub sent: Mutex<Vec<String>>,
    /// Sends with attachments that got this far, whatever fault met them.
    pub attachment_sends: AtomicUsize,
}

#[derive(Clone, Copy)]
pub enum PagedOut {
    Second(&'static str),
    Unlisted(&'static str),
}

impl PagedOut {
    /// Splits one complete listing the way a host with more requests would.
    fn split(
        self,
        second_page: bool,
        mut listed: v1::ListRequestsResponse,
    ) -> v1::ListRequestsResponse {
        const TOKEN: &str = "second-page";
        let (id, listed_later) = match self {
            Self::Second(id) => (id, true),
            Self::Unlisted(id) => (id, false),
        };
        let is_it = |row: &v1::OwnerRequest| row.r#ref.as_ref().is_some_and(|r| r.id == id);
        listed.rows.retain(|row| is_it(row) == second_page);
        listed.page = Some(v1::PageInfo {
            has_more: listed_later && !second_page,
            next_page_token: if second_page { "" } else { TOKEN }.to_owned(),
            ..Default::default()
        });
        listed
    }
}

impl Faults {
    fn is_hiding(&self) -> bool {
        self.hide_receipts.load(Ordering::SeqCst)
    }

    fn apply(
        &self,
        meta: Option<&v1::CommandMeta>,
        call: impl FnOnce() -> Rpc<v1::Receipt> + Send + 'static,
    ) -> Rpc<v1::Receipt> {
        let id = meta.map(|meta| meta.client_request_id.clone());
        let id = id.unwrap_or_default();
        self.sent.lock().unwrap().push(id.clone());
        run(&self.next, id, call)
    }
}

fn rejection(client_request_id: String, issue: v1::Issue) -> v1::Receipt {
    v1::Receipt {
        client_request_id,
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        issue: Some(issue),
        ..Default::default()
    }
}

/// Runs `call` under the next fault planned in `faults`.
fn run(
    faults: &Mutex<VecDeque<Fault>>,
    id: String,
    call: impl FnOnce() -> Rpc<v1::Receipt> + Send + 'static,
) -> Rpc<v1::Receipt> {
    let fault = faults.lock().unwrap().pop_front().unwrap_or(Fault::None);
    Box::pin(async move {
        match fault {
            Fault::None => call().await,
            Fault::HoldRequest(release) => {
                release.await.ok();
                call().await
            }
            Fault::HoldReply(release) => {
                let reply = call().await;
                release.await.ok();
                reply
            }
            Fault::LoseReply => {
                call().await?;
                Err(ClientError::Transport("link down".into()))
            }
            Fault::LoseRequest => Err(ClientError::Transport("link down".into())),
            Fault::Refuse => Err(ClientError::InvalidArgument("refused".into())),
            Fault::Reject(issue) => Ok(rejection(id, *issue)),
        }
    })
}

pub struct RefusingClient {
    pub inner: Arc<dyn AkortClient>,
    pub faults: Arc<Faults>,
}

/// The daemon accepts any custom text; the shadow only knows option keys, so send it one.
fn as_shadow_answer(mut request: v1::AnswerRequestRequest) -> v1::AnswerRequestRequest {
    use v1::request_answer::Answer;
    if let Some(answer) = request.answer.as_mut()
        && matches!(answer.answer, Some(Answer::CustomRef(_)))
    {
        answer.answer = Some(Answer::OptionKey("every-5s".to_owned()));
    }
    request
}

fn censor(mut frame: v1::ServerFrame, faults: &Faults) -> v1::ServerFrame {
    if let Some(v1::server_frame::Frame::Delta(delta)) = &mut frame.frame
        && let Some(event) = &mut delta.event
    {
        let hidden = match event.change {
            Some(v1::event::Change::Receipt(_)) => faults.is_hiding(),
            Some(v1::event::Change::OwnerRequest(_)) => faults.hide_requests.load(Ordering::SeqCst),
            _ => false,
        };
        if hidden {
            event.change = None;
        }
    }
    frame
}

macro_rules! delegate_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for RefusingClient {
            $( fn $method(&self, r: v1::$req) -> Rpc<v1::$resp> { self.inner.$method(r) } )*
            fn sync_events(&self, out: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let (events, faults) = (self.inner.sync_events(out), self.faults.clone());
                Box::pin(async move {
                    let frames = events.await?.map(move |frame| {
                        frame.map(|frame| censor(frame, &faults))
                    });
                    Ok(Box::pin(frames) as Inbound)
                })
            }
            fn edit_queue(&self, request: v1::EditQueueRequest) -> Rpc<v1::Receipt> {
                if self.faults.refuse_next_edit.swap(false, Ordering::SeqCst) {
                    return Box::pin(async { Err(ClientError::InvalidArgument("claimed".into())) });
                }
                self.inner.edit_queue(request)
            }
            fn answer_request(&self, request: v1::AnswerRequestRequest) -> Rpc<v1::Receipt> {
                let id = request.meta.as_ref().map(|meta| meta.client_request_id.clone());
                let inner = self.inner.clone();
                run(&self.faults.next_answer, id.unwrap_or_default(), move || {
                    inner.answer_request(as_shadow_answer(request))
                })
            }
            fn create_mission(&self, r: v1::CreateMissionRequest) -> Rpc<v1::Receipt> {
                let id = r.meta.as_ref().map(|meta| meta.client_request_id.clone());
                let inner = self.inner.clone();
                run(&self.faults.next_create, id.unwrap_or_default(), move || inner.create_mission(r))
            }
            fn send(&self, r: v1::SendRequest) -> Rpc<v1::Receipt> {
                let inner = self.inner.clone();
                self.faults.apply(r.meta.clone().as_ref(), move || inner.send(r))
            }
            fn send_with_attachments(&self, r: v1::SendWithAttachmentsRequest) -> Rpc<v1::Receipt> {
                let inner = self.inner.clone();
                let meta = r.meta.clone().or_else(|| r.send.as_ref()?.meta.clone());
                self.faults.attachment_sends.fetch_add(1, Ordering::SeqCst);
                self.faults.apply(meta.as_ref(), move || inner.send_with_attachments(r))
            }
            fn steer(&self, r: v1::SteerRequest) -> Rpc<v1::Receipt> {
                let inner = self.inner.clone();
                self.faults.apply(r.meta.clone().as_ref(), move || inner.steer(r))
            }
            fn set_agent_route(&self, r: v1::SetAgentRouteRequest) -> Rpc<v1::Receipt> {
                let inner = self.inner.clone();
                self.faults.apply(r.meta.clone().as_ref(), move || inner.set_agent_route(r))
            }
            fn list_requests(&self, mut r: v1::ListRequestsRequest) -> Rpc<v1::ListRequestsResponse> {
                if self.faults.refuse_request_lists.load(Ordering::SeqCst) {
                    return Box::pin(async { Err(ClientError::Transport("link down".into())) });
                }
                let Some(paged_out) = *self.faults.paged_out.lock().unwrap() else {
                    return self.inner.list_requests(r);
                };
                let page = r.window.as_mut().and_then(|window| window.page.as_mut());
                let token = page.map(|page| std::mem::take(&mut page.page_token));
                let listed = self.inner.list_requests(r);
                let second_page = token.is_some_and(|token| !token.is_empty());
                Box::pin(async move { Ok(paged_out.split(second_page, listed.await?)) })
            }
            fn stage_batch(&self, r: v1::StageBatchRequest) -> Rpc<v1::Receipt> {
                assert!(
                    !self.faults.panic_on_next_stage.swap(false, Ordering::SeqCst),
                    "planned fault"
                );
                self.inner.stage_batch(r)
            }
            fn get_receipt(&self, r: v1::ReceiptQuery) -> Rpc<v1::ReceiptLookup> {
                if self.faults.is_hiding() {
                    return Box::pin(async { Err(ClientError::Transport("link down".into())) });
                }
                self.inner.get_receipt(r)
            }
        }
    };
}

delegate_client! {
    list_projects(ListProjectsRequest) -> ListProjectsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse; list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse;
    upload_artifact(UploadArtifactRequest) -> UploadArtifactResponse; create_project(CreateProjectRequest) -> Receipt; preview_import(PreviewImportRequest) -> Receipt;
    stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt; remove_import(RemoveImportRequest) -> Receipt;
    archive_mission(ArchiveMissionRequest) -> Receipt; queue(QueueRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt;
    update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt;
    create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
    list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
    list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt;
    pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt;
    open_wave(OpenWaveRequest) -> Receipt; seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse;
    list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_nodes(ListNodesRequest) -> ListNodesResponse;
    list_edges(ListEdgesRequest) -> ListEdgesResponse; list_delta(ListDeltaRequest) -> ListDeltaResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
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
    list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt; discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt;
    set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt; update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt;
    set_account_status(SetAccountStatusRequest) -> Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy; set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt;
    approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt; list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt; reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse;
    list_routes(ListRoutesRequest) -> ListRoutesResponse; list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse; list_waiters(ListWaitersRequest) -> ListWaitersResponse;
    list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse; begin_pairing(BeginPairingRequest) -> Receipt; pair_device(PairDeviceRequest) -> Receipt;
    revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt; dispatch_branch(DispatchBranchRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt;
    search(SearchRequest) -> SearchResponse; list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt;
    invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus;
    check_for_update(CheckForUpdateRequest) -> Receipt; stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}
