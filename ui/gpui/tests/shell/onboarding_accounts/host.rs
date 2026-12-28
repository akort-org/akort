//! Setup on a live session over the in-memory host, whose computer, providers and answers a test can script.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, ClientError, DeviceScope, Inbound,
    MemoryDeviceStorage, Rpc, connect, v1,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, ManagementView, OnboardingStep, bootstrap_store};
use akort_gpui::views::onboarding::reset_onboarding_ui_state;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, px, size,
};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

/// The account behind the made-up Claude login.
pub const UUID: &str = "0f7d6a52-93d1-4c7b-8e55-1b2c3d4e5f60";

/// A login in `folder` that is known by `key`.
pub fn login(
    provider: &str,
    folder: &str,
    key: &str,
    strength: v1::LoginKeyStrength,
) -> v1::DetectedLogin {
    v1::DetectedLogin {
        provider_key: provider.to_owned(),
        source_path: format!("/home/me/{folder}"),
        keys: vec![v1::DetectedLoginKey {
            key: key.to_owned(),
            strength: Some(strength as i32),
        }],
    }
}

pub fn claude_login() -> v1::DetectedLogin {
    let key = format!("claude-acct:{UUID}");
    login("claude", ".claude", &key, v1::LoginKeyStrength::Account)
}

pub fn codex_login() -> v1::DetectedLogin {
    login(
        "codex",
        ".codex",
        "codex-token",
        v1::LoginKeyStrength::Token,
    )
}

pub fn two_logins() -> Vec<v1::DetectedLogin> {
    vec![claude_login(), codex_login()]
}

pub fn synthetic_provider() -> v1::ProviderDescriptor {
    v1::ProviderDescriptor {
        provider_key: "synthetic".to_owned(),
        harness_key: "synthetic".to_owned(),
        label: "Synthetic".to_owned(),
        account_label: "Synthetic".to_owned(),
        badge: Some(v1::ProviderBadge {
            letters: "Sy".to_owned(),
            fill_rgb: 0x1E222D,
            edge_rgb: 0x32394B,
            text_rgb: 0xD5D9E4,
        }),
        hooks: Some(v1::ProviderHooks::default()),
        ..Default::default()
    }
}

pub fn uncopyable_synthetic() -> v1::LocalLoginIssue {
    v1::LocalLoginIssue {
        provider_key: "synthetic".to_owned(),
        source_path: "/home/me/.local/share/synthetic".to_owned(),
        reason: "Synthetic logins only work inside Synthetic for now".to_owned(),
        uncopyable: true,
    }
}

/// What the host says when it is asked for its accounts and providers.
#[derive(Default)]
pub enum Listing {
    #[default]
    Ready,
    /// An older Akort neither lists its providers nor searches.
    HostTooOld,
    Denied,
}

/// The host's answer to the next copy or sign-in; without one, the in-memory host answers itself.
pub enum Answer {
    Accept,
    Refuse(v1::IssueCode),
    AlreadyIs(&'static str),
    Lose,
    /// Passes the request on once the test lets it.
    After(oneshot::Receiver<()>),
}

pub type EditProviders = fn(&mut Vec<v1::ProviderDescriptor>);

#[derive(Default)]
pub struct Host {
    pub listing: Mutex<Listing>,
    /// Changes the providers the in-memory host lists.
    pub edit_providers: Mutex<Option<EditProviders>>,
    /// What every search finds.
    pub scan: Mutex<v1::LocalLoginScan>,
    /// The next search ends once the test lets it.
    pub held_search: Mutex<Option<oneshot::Receiver<()>>>,
    pub copy_answers: Mutex<VecDeque<Option<Answer>>>,
    pub sign_in_answers: Mutex<VecDeque<Answer>>,
    pub copies: Mutex<Vec<v1::AddAccountSourceRequest>>,
    pub sign_ins: Mutex<Vec<v1::LaunchLocalAccountLoginRequest>>,
    /// The in-memory host drops the interaction mode, so the requests themselves are kept.
    pub launches: Mutex<Vec<v1::CreateMissionRequest>>,
}

impl Host {
    pub fn with(logins: Vec<v1::DetectedLogin>) -> Self {
        let host = Self::default();
        host.scan.lock().logins = logins;
        host
    }

    fn list(
        &self,
        request: v1::ListAccountSourcesRequest,
        inner: &dyn AkortClient,
    ) -> Rpc<v1::ListAccountSourcesResponse> {
        let too_old = match *self.listing.lock() {
            Listing::Ready => false,
            Listing::HostTooOld => true,
            Listing::Denied => {
                return Box::pin(async { Err(ClientError::Unauthorized("not an owner".into())) });
            }
        };
        let searches = request.scan_local_logins;
        let scan = (searches && !too_old).then(|| self.scan.lock().clone());
        let held = searches.then(|| self.held_search.lock().take()).flatten();
        let edit = *self.edit_providers.lock();
        let listed = inner.list_account_sources(request);
        Box::pin(async move {
            if let Some(held) = held {
                held.await.expect("the test lets the search end");
            }
            let mut page = listed.await?;
            page.local_logins = scan;
            if too_old {
                page.providers.clear();
            }
            if let Some(edit) = edit {
                edit(&mut page.providers);
            }
            Ok(page)
        })
    }
}

struct ScriptedClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

/// `pass_on` asks the in-memory host.
fn scripted(
    meta: Option<v1::CommandMeta>,
    answer: Option<Answer>,
    pass_on: Rpc<v1::Receipt>,
) -> Rpc<v1::Receipt> {
    let refused = |code, existing: Option<&str>| {
        let issue = v1::Issue {
            code: Some(code as i32),
            blockers: existing.map(|id| v1::Ref {
                kind: "account_sources".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        (v1::ReceiptPhase::Rejected, Some(issue))
    };
    let (phase, issue) = match answer {
        None => return pass_on,
        Some(Answer::After(released)) => {
            return Box::pin(async move {
                released.await.expect("the test lets the answer go");
                pass_on.await
            });
        }
        Some(Answer::Lose) => {
            return Box::pin(async { Err(ClientError::Transport("host down".into())) });
        }
        Some(Answer::Accept) => (v1::ReceiptPhase::Accepted, None),
        Some(Answer::Refuse(code)) => refused(code, None),
        Some(Answer::AlreadyIs(id)) => refused(v1::IssueCode::GateBlocked, Some(id)),
    };
    let receipt = v1::Receipt {
        client_request_id: meta.unwrap_or_default().client_request_id,
        phase: Some(phase as i32),
        issue,
        ..Default::default()
    };
    Box::pin(async { Ok(receipt) })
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
                self.host.copies.lock().push(request.clone());
                let answer = self.host.copy_answers.lock().pop_front().flatten();
                scripted(request.meta.clone(), answer, self.inner.add_account_source(request))
            }

            fn create_mission(&self, request: v1::CreateMissionRequest) -> Rpc<v1::Receipt> {
                self.host.launches.lock().push(request.clone());
                self.inner.create_mission(request)
            }

            fn list_account_sources(
                &self,
                request: v1::ListAccountSourcesRequest,
            ) -> Rpc<v1::ListAccountSourcesResponse> {
                self.host.list(request, &*self.inner)
            }

            fn launch_local_account_login(
                &self,
                request: v1::LaunchLocalAccountLoginRequest,
            ) -> Rpc<v1::Receipt> {
                self.host.sign_ins.lock().push(request.clone());
                let answer = self.host.sign_in_answers.lock().pop_front();
                scripted(
                    request.meta.clone(),
                    answer,
                    self.inner.launch_local_account_login(request),
                )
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
    list_projects(ListProjectsRequest) -> ListProjectsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse;
    list_waves(ListWavesRequest) -> ListWavesResponse; list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse;
    list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse;
    list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse; get_receipt(ReceiptQuery) -> ReceiptLookup; create_project(CreateProjectRequest) -> Receipt;
    preview_import(PreviewImportRequest) -> Receipt; stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt;
    queue(QueueRequest) -> Receipt; edit_queue(EditQueueRequest) -> Receipt; steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt;
    update_stage(UpdateStageRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt;
    set_permissions(SetPermissionsRequest) -> Receipt; create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse;
    list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse; list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse; list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt;
    stop_agent(StopAgentRequest) -> Receipt; stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt;
    restart_agent(RestartAgentRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt; open_wave(OpenWaveRequest) -> Receipt;
    seal_wave(SealWaveRequest) -> Receipt; notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse;
    resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse; list_nodes(ListNodesRequest) -> ListNodesResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse;
    list_delta(ListDeltaRequest) -> ListDeltaResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse; list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse;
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
    discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt;
    get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy; set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt; approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt;
    reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse;
    list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse; begin_pairing(BeginPairingRequest) -> Receipt;
    pair_device(PairDeviceRequest) -> Receipt; revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt; release_lease(ReleaseLeaseRequest) -> Receipt;
    cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt; search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt; invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse;
    mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse; revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus; check_for_update(CheckForUpdateRequest) -> Receipt;
    stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt; cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
    list_devices(ListDevicesRequest) -> ListDevicesResponse; pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt;
    handoff_mission(HandoffMissionRequest) -> Receipt;
}

/// Step 01 in a window, over a host without account sources.
pub struct Setup {
    pub host: Arc<Host>,
    pub session: Entity<DesktopSession>,
    pub vcx: VisualTestContext,
    client: Arc<dyn AkortClient>,
    rt: Arc<tokio::runtime::Runtime>,
}

impl Setup {
    pub fn open(cx: &mut TestAppContext, logins: Vec<v1::DetectedLogin>) -> Self {
        Self::on(cx, Host::with(logins))
    }

    pub fn on(cx: &mut TestAppContext, host: Host) -> Self {
        reset_onboarding_ui_state();
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let host = Arc::new(host);
        let (client, store, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = Arc::new(ScriptedClient {
                inner: connected.client.clone(),
                host: host.clone(),
            });
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let storage = Arc::new(MemoryDeviceStorage::new());
            let store = AkortStore::with_storage(client, scope, storage);
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (connected.client, store, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            let mut s = DesktopSession::new(rt.clone(), store, None, "Host", mission_id, false, cx);
            s.projects_loaded = true;
            s.open_management(
                Some(ManagementView::Onboarding(OnboardingStep::Connect)),
                cx,
            );
            s
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut setup = Self {
            host,
            session,
            vcx: vcx.clone(),
            client,
            rt,
        };
        setup.resize(1512.0, 960.0);
        setup.settle();
        setup
    }

    pub fn resize(&mut self, w: f32, h: f32) {
        self.vcx.simulate_resize(size(px(w), px(h)));
        self.vcx.run_until_parked();
    }

    /// Lets every request made so far finish and its answer reach the page.
    pub fn settle(&mut self) {
        for _ in 0..6 {
            self.rt.block_on(async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            });
            self.vcx.run_until_parked();
        }
    }

    /// The host already has this account, and the session has read it.
    pub fn has_account(&mut self, id: &str, name: &str, identity: &str) {
        let provider = id.split('-').next().expect("a provider").to_owned();
        let request = v1::AddAccountSourceRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: uuid::Uuid::now_v7().to_string(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.to_owned(),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: "desktop-local".to_owned(),
            }),
            source: Some(v1::AccountSource {
                r#ref: Some(v1::Ref {
                    kind: "account_sources".to_owned(),
                    id: id.to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                kind: Some(v1::AccountSourceKind::Local as i32),
                harness_key: provider,
                label: name.to_owned(),
                enabled: true,
                upstream_identity: identity.to_owned(),
                refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
                generation: 1,
                ..Default::default()
            }),
            import_source_path: None,
        };
        let receipt = self
            .rt
            .block_on(self.client.add_account_source(request))
            .expect("the host answers");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
        self.refresh();
    }

    /// The session reads the host's accounts and providers again, without a search.
    pub fn refresh(&mut self) {
        self.session
            .update(&mut self.vcx, |s, cx| s.refresh_account_sources(cx));
        self.settle();
    }

    /// The host's computer has these logins from now on, and the user searches again.
    pub fn check_again(&mut self, logins: Vec<v1::DetectedLogin>) {
        self.host.scan.lock().logins = logins;
        self.click("accounts-check-again");
        self.settle();
    }

    pub fn has(&mut self, id: impl Into<String>) -> bool {
        self.vcx.debug_bounds(leak(id.into())).is_some()
    }

    pub fn bounds(&mut self, id: impl Into<String>) -> Bounds<Pixels> {
        let id = leak(id.into());
        self.vcx.debug_bounds(id).unwrap_or_else(|| panic!("{id}"))
    }

    pub fn click(&mut self, id: impl Into<String>) {
        let center = self.bounds(id).center();
        self.vcx.simulate_click(center, Modifiers::none());
        self.vcx.run_until_parked();
    }

    /// Replaces the name of the row `id` by typing.
    pub fn rename(&mut self, id: &str, name: &str) {
        self.click(format!("accounts-name-{id}"));
        self.vcx.simulate_keystrokes("ctrl-a backspace");
        self.vcx.simulate_input(name);
        self.vcx.run_until_parked();
    }

    pub fn show(&mut self, step: OnboardingStep) {
        self.session.update(&mut self.vcx, |s, cx| {
            s.open_management(Some(ManagementView::Onboarding(step)), cx);
        });
        self.vcx.run_until_parked();
    }

    pub fn step(&self) -> Option<OnboardingStep> {
        self.session
            .read_with(&self.vcx, |s, _| match s.active_management {
                Some(ManagementView::Onboarding(step)) => Some(step),
                _ => None,
            })
    }
}

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}
