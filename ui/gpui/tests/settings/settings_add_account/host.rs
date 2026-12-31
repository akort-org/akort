//! A live session over the in-memory host, whose providers and answers to a sign-in a test can script.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound,
    MemoryDeviceStorage, Rpc, StoreSnapshot, connect, v1,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, SettingsPage, bootstrap_store};
use akort_gpui::text_input::{TextInputConfig, input_for};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels,
    ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px, size,
};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

/// The host's answer to the next sign-in.
pub enum Answer {
    /// Opens it; the account is there only once a test verifies it.
    Open,
    Refuse(v1::IssueCode),
    Lose,
    /// Gives the answer once the test lets it.
    #[allow(dead_code)]
    After(oneshot::Receiver<()>, Box<Answer>),
}

pub type EditProviders = fn(&mut Vec<v1::ProviderDescriptor>);

#[derive(Default)]
pub struct Host {
    pub answers: Mutex<VecDeque<Answer>>,
    pub sign_ins: Mutex<Vec<v1::LaunchLocalAccountLoginRequest>>,
    pub added: Mutex<Vec<v1::AccountSource>>,
    /// Changes the providers the in-memory host lists.
    pub edit_providers: Mutex<Option<EditProviders>>,
}

struct ScriptedClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

fn scripted(request: v1::LaunchLocalAccountLoginRequest, next: Answer) -> Rpc<v1::Receipt> {
    let receipt = match next {
        Answer::Lose => {
            return Box::pin(async { Err(ClientError::Transport("host down".into())) });
        }
        Answer::After(released, next) => {
            return Box::pin(async move {
                released.await.expect("the test lets the answer go");
                scripted(request, *next).await
            });
        }
        Answer::Open => answer(&request, v1::ReceiptPhase::Accepted, None),
        Answer::Refuse(code) => answer(&request, v1::ReceiptPhase::Rejected, Some(code)),
    };
    Box::pin(async { Ok(receipt) })
}

fn answer(
    request: &v1::LaunchLocalAccountLoginRequest,
    phase: v1::ReceiptPhase,
    code: Option<v1::IssueCode>,
) -> v1::Receipt {
    let meta = request.meta.clone().unwrap_or_default();
    v1::Receipt {
        client_request_id: meta.client_request_id,
        phase: Some(phase as i32),
        issue: code.map(|code| v1::Issue {
            code: Some(code as i32),
            ..Default::default()
        }),
        ..Default::default()
    }
}

macro_rules! scripted_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for ScriptedClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn add_account_source(&self, request: v1::AddAccountSourceRequest) -> Rpc<v1::Receipt> {
                self.host.added.lock().extend(request.source.clone());
                self.inner.add_account_source(request)
            }

            fn store_account_secret(
                &self,
                request: v1::StoreAccountSecretRequest,
            ) -> Rpc<v1::StoreAccountSecretResponse> {
                self.inner.store_account_secret(request)
            }

            fn list_account_sources(
                &self,
                request: v1::ListAccountSourcesRequest,
            ) -> Rpc<v1::ListAccountSourcesResponse> {
                let edit = *self.host.edit_providers.lock();
                let listed = self.inner.list_account_sources(request);
                Box::pin(async move {
                    let mut page = listed.await?;
                    if let Some(edit) = edit {
                        edit(&mut page.providers);
                    }
                    Ok(page)
                })
            }

            fn launch_local_account_login(
                &self,
                request: v1::LaunchLocalAccountLoginRequest,
            ) -> Rpc<v1::Receipt> {
                self.host.sign_ins.lock().push(request.clone());
                match self.host.answers.lock().pop_front() {
                    None => self.inner.launch_local_account_login(request),
                    Some(next) => scripted(request, next),
                }
            }

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.inner.fetch_artifact(request)
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

scripted_client! {
    list_scheduled_tasks(ListScheduledTasksRequest) -> ListScheduledTasksResponse; upsert_scheduled_task(UpsertScheduledTaskRequest) -> Receipt; delete_scheduled_task(DeleteScheduledTaskRequest) -> Receipt; run_scheduled_task_now(RunScheduledTaskNowRequest) -> Receipt;
    list_project_records(ListProjectRecordsRequest) -> ListProjectRecordsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse; list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse; get_receipt(ReceiptQuery) -> ReceiptLookup; upsert_project(UpsertProjectRequest) -> Receipt;
    preview_import(PreviewImportRequest) -> Receipt; stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt; create_mission(CreateMissionRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt; steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt;
    set_permissions(SetPermissionsRequest) -> Receipt; create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
    list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse; list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt;
    stop_agent(StopAgentRequest) -> Receipt; stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt;
    restart_agent(RestartAgentRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt; open_wave(OpenWaveRequest) -> Receipt;
    seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
    resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_nodes(ListNodesRequest) -> ListNodesResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse;
    list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse; list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
    list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; list_contracts(ListContractsRequest) -> ListContractsResponse; list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse; get_lane_gate(Target) -> LaneGate;
    lane_inspect(Target) -> LaneInspection; get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport; edit_node(EditNodeRequest) -> Receipt;
    review_delta(ReviewDeltaRequest) -> Receipt; run_ready(RunReadyRequest) -> Receipt; grant_files(GrantFilesRequest) -> Receipt; release_files(ReleaseFilesRequest) -> Receipt;
    publish_contract(PublishContractRequest) -> Receipt; plan_verify_lane(PlanVerifyLaneRequest) -> Receipt; review_submit(ReviewSubmitRequest) -> Receipt; triage_finding(TriageFindingRequest) -> Receipt;
    update_finding(UpdateFindingRequest) -> Receipt; mark_done(MarkDoneRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt; retry_landing(RetryLandingRequest) -> Receipt;
    compact_plan(CompactPlanRequest) -> Receipt; update_scope(UpdateScopeRequest) -> Receipt; adopt_agent(AdoptAgentRequest) -> Receipt; attach_design(AttachDesignRequest) -> Receipt;
    get_design_gate(Target) -> DesignGate; approve_design(ApproveDesignRequest) -> Receipt; revise_design(ReviseDesignRequest) -> Receipt; waive_design_gate(WaiveDesignGateRequest) -> Receipt;
    list_prs(ListPrsRequest) -> ListPrsResponse; list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_threads(ListThreadsRequest) -> ListThreadsResponse; list_changes(ListChangesRequest) -> ListChangesResponse;
    list_hunks(ListHunksRequest) -> ListHunksResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse; list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse;
    link_pr(LinkPrRequest) -> Receipt; unlink_pr(UnlinkPrRequest) -> Receipt; watch_pr(WatchPrRequest) -> Receipt; generate_guide(GenerateGuideRequest) -> Receipt;
    approve_pr(ApprovePrRequest) -> Receipt; withdraw_merge(WithdrawMergeRequest) -> Receipt; reply(ReplyRequest) -> Receipt; resolve_thread(ResolveThreadRequest) -> Receipt;
    stage_batch(StageBatchRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse; list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse;
    list_accounts(ListAccountsRequest) -> ListAccountsResponse; list_pins(ListPinsRequest) -> ListPinsResponse; list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse;
    get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse; list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
    list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse; list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt;
    discover_models(DiscoverModelsRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt;
    get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy; set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt; approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt;
    reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse;
    list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt; release_lease(ReleaseLeaseRequest) -> Receipt;
    cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt; search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt; invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
    mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus; check_for_update(CheckForUpdateRequest) -> Receipt;
    stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
    list_devices(ListDevicesRequest) -> ListDevicesResponse; pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt;
}

pub struct Page {
    pub host: Arc<Host>,
    pub session: Entity<DesktopSession>,
    pub vcx: VisualTestContext,
    /// What the app keeps on this device.
    pub storage: MemoryDeviceStorage,
    store: AkortStore,
    client: Arc<dyn AkortClient>,
    rt: Arc<tokio::runtime::Runtime>,
}

impl Page {
    pub fn open(cx: &mut TestAppContext) -> Self {
        Self::over(cx, |client| client)
    }

    /// Opens the app with `wrap` between it and the in-memory host.
    pub fn over(
        cx: &mut TestAppContext,
        wrap: impl FnOnce(Arc<dyn AkortClient>) -> Arc<dyn AkortClient>,
    ) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let host = Arc::new(Host::default());
        let storage = MemoryDeviceStorage::new();
        let (client, store, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = Arc::new(ScriptedClient {
                inner: wrap(connected.client.clone()),
                host: host.clone(),
            });
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::with_storage(client, scope, Arc::new(storage.clone()));
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (connected.client, store, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            let mut s = DesktopSession::new(
                rt.clone(),
                store.clone(),
                None,
                "Host",
                mission_id,
                false,
                cx,
            );
            s.projects_loaded = true;
            s
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut page = Self {
            host,
            session,
            vcx: vcx.clone(),
            storage,
            store,
            client,
            rt,
        };
        page.resize(1512.0, 1600.0);
        page.until("the accounts folder", |s| s.accounts_root.is_some());
        page
    }

    pub fn resize(&mut self, w: f32, h: f32) {
        self.vcx.simulate_resize(size(px(w), px(h)));
        self.vcx.run_until_parked();
    }

    pub fn show(&mut self, provider: Option<&str>) {
        self.go(SettingsPage::AddAccount(provider.map(str::to_owned)));
    }

    pub fn go(&mut self, page: SettingsPage) {
        self.session
            .update(&mut self.vcx, |s, cx| s.open_settings(page, cx));
        self.vcx.run_until_parked();
    }

    /// Lets every request made so far finish and its answer reach the page.
    pub fn settle(&mut self) {
        for _ in 0..4 {
            self.rt.block_on(async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
            });
            self.vcx.run_until_parked();
        }
    }

    pub fn until(&mut self, what: &str, ready: impl Fn(&StoreSnapshot) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut pass = 0u32;
        loop {
            self.vcx.run_until_parked();
            if self.session.read_with(&self.vcx, |s, _| ready(&s.snapshot)) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            self.settle();
            pass = pass.saturating_add(1);
            if pass >= 32 {
                self.rt
                    .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
            }
        }
    }

    /// Changes what the page sees until the host's next event.
    pub fn edit(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.session.update(&mut self.vcx, |s, cx| {
            let mut snapshot = (*s.snapshot).clone();
            edit(&mut snapshot);
            s.snapshot = Arc::new(snapshot);
            cx.notify();
        });
        self.vcx.run_until_parked();
    }

    /// The host lists its providers like this from now on, and the session has read it.
    pub fn list_providers(&mut self, edit: EditProviders) {
        *self.host.edit_providers.lock() = Some(edit);
        self.session
            .update(&mut self.vcx, |s, cx| s.refresh_account_sources(cx));
        self.settle();
    }

    /// The user finishes the provider's sign-in and the host adds the account.
    pub fn verify(&mut self, provider: &str, name: &str) {
        let command = v1::LaunchLocalAccountLoginRequest {
            meta: self
                .host
                .sign_ins
                .lock()
                .last()
                .and_then(|r| r.meta.clone()),
            provider_key: provider.to_owned(),
            account_name: Some(name.to_owned()),
            ..Default::default()
        };
        let receipt = self
            .rt
            .block_on(self.client.launch_local_account_login(command))
            .expect("the host answers");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Accepted as i32));
    }

    /// The host settles the last sign-in it was asked for; `existing` is the id and label of the account in its way.
    pub fn end_last(
        &mut self,
        phase: v1::ReceiptPhase,
        code: v1::IssueCode,
        existing: Option<(&str, &str)>,
    ) {
        let request = self.host.sign_ins.lock().last().cloned().expect("asked");
        let mut receipt = answer(&request, phase, Some(code));
        if let Some(issue) = &mut receipt.issue {
            issue.blockers = existing.map(|(id, _)| v1::Ref {
                kind: "account_sources".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            });
        }
        self.edit(|snapshot| {
            if let Some((id, label)) = existing {
                let source = v1::AccountSource {
                    label: label.to_owned(),
                    ..Default::default()
                };
                Arc::make_mut(&mut snapshot.account_sources).insert(id.to_owned(), source);
            }
            Arc::make_mut(&mut snapshot.receipts)
                .insert(receipt.client_request_id.clone(), receipt);
        });
    }

    pub fn stored(&self) -> Arc<StoreSnapshot> {
        self.store.snapshot()
    }

    pub fn has(&mut self, id: impl Into<String>) -> bool {
        self.vcx.debug_bounds(leak(id.into())).is_some()
    }

    pub fn bounds(&mut self, id: impl Into<String>) -> Bounds<Pixels> {
        let id = leak(id.into());
        self.vcx.debug_bounds(id).unwrap_or_else(|| panic!("{id}"))
    }

    /// Scrolls `id` into the page, as a click outside it would land on nothing.
    pub fn reveal(&mut self, id: &str) {
        for _ in 0..2 {
            let page = self.bounds("settings-scroll");
            let wanted = self.bounds(id).center().y;
            if wanted > page.top() && wanted < page.bottom() {
                return;
            }
            self.vcx.simulate_event(ScrollEvent {
                position: page.center(),
                delta: ScrollDelta::Pixels(point(px(0.0), page.center().y - wanted)),
                ..Default::default()
            });
            self.vcx.run_until_parked();
        }
    }

    pub fn click(&mut self, id: &str) {
        self.reveal(id);
        let center = self.bounds(id).center();
        self.vcx.simulate_click(center, Modifiers::none());
        self.vcx.run_until_parked();
    }

    /// Both clicks arrive before the page is drawn again when `at_once`.
    pub fn double_click(&mut self, id: &str, at_once: bool) {
        self.reveal(id);
        let position = self.bounds(id).center();
        for click_count in [1, 2] {
            self.vcx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position,
                click_count,
                ..Default::default()
            });
            self.vcx.simulate_event(MouseUpEvent {
                button: MouseButton::Left,
                position,
                click_count,
                ..Default::default()
            });
            if !at_once {
                self.settle();
            }
        }
        self.settle();
    }

    /// Replaces the text of the field `id` by typing.
    pub fn write(&mut self, id: &str, text: &str) {
        self.reveal(id);
        let field = self.bounds(id);
        // The label of a form field is part of its bounds; its input is the lowest 36 px.
        let input = point(field.center().x, field.bottom() - px(18.0));
        self.vcx.simulate_click(input, Modifiers::none());
        self.vcx.simulate_keystrokes("ctrl-a backspace");
        self.vcx.simulate_input(text);
        self.vcx.run_until_parked();
    }

    /// What the field `id` holds.
    pub fn text(&mut self, id: &str) -> String {
        let key = format!("{id}-{}", self.session.entity_id());
        let input = self
            .vcx
            .update(|_, cx| input_for(&key, TextInputConfig::default(), cx));
        input.read_with(&self.vcx, |input, _| input.text().to_owned())
    }

    pub fn page(&self) -> Option<SettingsPage> {
        self.session.read_with(&self.vcx, |s, _| {
            s.settings_open.then(|| s.settings_page.clone())
        })
    }
}

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}
