#![allow(dead_code)]

pub mod project_parity;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortClient, AkortStore, DeviceScope, ShadowBackend, ShadowControls, v1};

pub const DEVICE: &str = "device-desktop";

pub fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "principal-owner".to_owned(),
        device_id: DEVICE.to_owned(),
    }
}

pub fn shadow() -> (Arc<dyn AkortClient>, ShadowControls) {
    let (backend, controls) = ShadowBackend::atlas();
    (Arc::new(backend.with_device_id(DEVICE)), controls)
}

pub fn target() -> v1::Target {
    v1::Target {
        environment_id: ENV_LOCAL.to_owned(),
        ..Default::default()
    }
}

pub fn meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(target),
        expected_revision,
        device_id: DEVICE.to_owned(),
    })
}

pub fn window(page_size: u32, token: &str) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(target()),
        page: Some(v1::PageRequest {
            page_size,
            page_token: token.to_owned(),
        }),
        ..Default::default()
    })
}

pub fn phase(receipt: &v1::Receipt) -> v1::ReceiptPhase {
    receipt
        .phase
        .and_then(|p| v1::ReceiptPhase::try_from(p).ok())
        .expect("receipt phase")
}

pub fn issue_code(receipt: &v1::Receipt) -> Option<v1::IssueCode> {
    receipt
        .issue
        .as_ref()
        .and_then(|i| i.code)
        .and_then(|c| v1::IssueCode::try_from(c).ok())
}

pub fn state(agent: &v1::Agent) -> v1::AgentState {
    agent
        .state
        .and_then(|s| v1::AgentState::try_from(s).ok())
        .expect("agent state")
}

/// A send that waits in its agent's queue.
pub fn queued_send(meta: Option<v1::CommandMeta>, message_ref: v1::Ref) -> v1::SendRequest {
    v1::SendRequest {
        meta,
        message_ref: Some(message_ref),
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        ..Default::default()
    }
}

/// A well-formed row of a host's provider catalog, which is never empty.
pub fn provider_descriptor() -> v1::ProviderDescriptor {
    v1::ProviderDescriptor {
        provider_key: "claude".into(),
        harness_key: "claude".into(),
        label: "Claude".into(),
        badge: Some(v1::ProviderBadge {
            letters: "Cl".into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Bounds an event-driven await so a broken invariant fails instead of hanging.
pub async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), future)
        .await
        .expect("timed out waiting for an event-driven condition")
}

/// Finds an Atlas / Live courier tracking agent by paging the coordinator's subtree.
pub async fn agent(client: &Arc<dyn AkortClient>, id: &str) -> v1::Agent {
    let mission_root = akort_client::shadow::atlas::AGENT_COORDINATOR;
    let mut token = String::new();
    loop {
        let page = client
            .list_subtree(v1::ListSubtreeRequest {
                window: window(200, &token),
                root_id: mission_root.to_owned(),
                min_depth: 0,
                max_depth: 0,
            })
            .await
            .unwrap();
        if let Some(found) = page
            .rows
            .iter()
            .find(|a| a.r#ref.as_ref().is_some_and(|r| r.id == id))
        {
            return found.clone();
        }
        let info = page.page.unwrap();
        if !info.has_more {
            panic!("agent {id} not found");
        }
        token = info.next_page_token;
    }
}

pub async fn pin(client: &Arc<dyn AkortClient>, agent_id: &str) -> Option<v1::Pin> {
    client
        .list_pins(v1::ListPinsRequest {
            window: window(10, ""),
            account_key: None,
            agent_id: Some(agent_id.to_owned()),
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .next()
}

pub async fn pins_on(client: &Arc<dyn AkortClient>, account: &str) -> Vec<v1::Pin> {
    client
        .list_pins(v1::ListPinsRequest {
            window: window(500, ""),
            account_key: Some(account.to_owned()),
            agent_id: None,
        })
        .await
        .unwrap()
        .rows
}

pub async fn account(client: &Arc<dyn AkortClient>, key: &str) -> v1::Account {
    client
        .list_accounts(v1::ListAccountsRequest {
            window: window(100, ""),
            harness_key: None,
            pool_key: None,
        })
        .await
        .unwrap()
        .rows
        .into_iter()
        .find(|a| a.r#ref.as_ref().is_some_and(|r| r.id == key))
        .expect("account")
}

pub fn store(client: &Arc<dyn AkortClient>) -> AkortStore {
    AkortStore::new(client.clone(), scope())
}

pub async fn inject(controls: &ShadowControls, input: akort_client::ScenarioInput) {
    controls.inject(input).await.unwrap();
}

/// Awaits the first store snapshot satisfying `pred`, driven by change notifications.
pub async fn until(
    store: &AkortStore,
    pred: impl Fn(&akort_client::StoreSnapshot) -> bool + Send + 'static,
) -> Arc<akort_client::StoreSnapshot> {
    within(store.wait_for(pred)).await.expect("store closed")
}

pub fn strip_windows_verbatim(path: &std::path::Path) -> std::path::PathBuf {
    akort_proto::strip_windows_verbatim_drive(path.to_str().expect("utf8 path")).into()
}

/// Makes `dir` a git repository with one commit.
pub fn init_git_repo(dir: &std::path::Path) {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.email=seam@akort.test",
                "-c",
                "user.name=seam",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), "seam\n").expect("readme");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "init"]);
}

pub struct TempDir(pub std::path::PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-test-{tag}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(strip_windows_verbatim(
            &std::fs::canonicalize(&dir).expect("canonical temp dir"),
        ))
    }

    /// A folder that can host isolated missions.
    pub fn git_repo(tag: &str) -> Self {
        let dir = Self::new(tag);
        init_git_repo(&dir.0);
        dir
    }

    pub fn path_str(&self) -> String {
        self.0.to_str().expect("utf8 path").to_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn live_env(s: &akort_client::StoreSnapshot) -> bool {
    interest_live(s, "environment")
}

pub fn interest_live(s: &akort_client::StoreSnapshot, interest_id: &str) -> bool {
    s.interest(interest_id)
        .is_some_and(|i| i.phase == akort_client::InterestPhase::Live && i.applied_cursor.is_some())
}

pub fn project_id(p: &v1::Project) -> &str {
    p.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

pub fn project_rev(p: &v1::Project) -> u64 {
    p.r#ref.as_ref().map_or(0, |r| r.revision)
}

pub fn tracked_folder(path: impl Into<String>, name: &str) -> v1::TrackedFolder {
    v1::TrackedFolder {
        path: path.into(),
        name: name.into(),
    }
}

pub fn project_icon(kind: u8, val: &str, color: &str) -> v1::ProjectIcon {
    use v1::project_icon::Kind::{Emoji, Lucide, Monogram};
    let (v, c) = (val.to_owned(), color.to_owned());
    let k = match kind {
        0 => Lucide(v1::ProjectIconLucide { name: v, color: c }),
        1 => Emoji(v1::ProjectIconEmoji { emoji: v, color: c }),
        _ => Monogram(v1::ProjectIconMonogram { text: v, color: c }),
    };
    v1::ProjectIcon { kind: Some(k) }
}

pub fn project_row(id: &str, rev: u64, name: &str) -> v1::Project {
    let r = v1::Ref {
        environment_id: ENV_LOCAL.into(),
        kind: "projects".into(),
        id: id.into(),
        revision: rev,
    };
    v1::Project {
        r#ref: Some(r),
        name: name.into(),
        settings: Some(Default::default()),
        ..Default::default()
    }
}

pub struct LiveDaemon {
    pub daemon: Arc<akort_daemon_runtime::daemon::AkortDaemon>,
    pub endpoint: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    _server: tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
    _dir: TempDir,
}

impl LiveDaemon {
    pub async fn start_atlas() -> Self {
        let _dir = TempDir::new("live");
        let clock = Arc::new(akort_daemon_kernel::clock::ManualClock::new(
            akort_client::shadow::atlas::epoch_time(),
        ));
        let cfg = akort_daemon_runtime::daemon::DaemonConfig::new(&_dir.0)
            .with_clock(clock)
            .with_atlas_seed()
            .with_account_providers(akort_daemon_harness::test_support::account_port())
            .with_trusted_local_device(Some(DEVICE.to_owned()));
        let daemon = akort_daemon_runtime::daemon::AkortDaemon::open(cfg).expect("open daemon");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let endpoint = format!("grpc://{}", listener.local_addr().expect("addr"));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let d = daemon.clone();
        let _server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            d,
            async {
                let _ = stopped.await;
            },
        ));
        Self {
            daemon,
            endpoint,
            stop: Some(stop),
            _server,
            _dir,
        }
    }
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.daemon.shutdown();
    }
}

pub enum ProjectListMode {
    Forward,
    Incompatible,
    Empty,
}

type PauseGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// Replaces one RPC of a `HookedClient` while set.
pub struct Hook<Q, R>(parking_lot::Mutex<Option<HookFn<Q, R>>>);

type HookFn<Q, R> = Arc<dyn Fn(Q) -> akort_client::Rpc<R> + Send + Sync>;

impl<Q, R> Default for Hook<Q, R> {
    fn default() -> Self {
        Self(parking_lot::Mutex::new(None))
    }
}

impl<Q, R> Hook<Q, R> {
    pub fn set(&self, hook: impl Fn(Q) -> akort_client::Rpc<R> + Send + Sync + 'static) {
        *self.0.lock() = Some(Arc::new(hook));
    }

    fn get(&self) -> Option<HookFn<Q, R>> {
        self.0.lock().clone()
    }
}

#[derive(Default)]
pub struct Hooks {
    pub list_missions: Hook<v1::ListMissionsRequest, v1::ListMissionsResponse>,
    pub list_subtree: Hook<v1::ListSubtreeRequest, v1::ListSubtreeResponse>,
    pub list_transcript: Hook<v1::ListTranscriptRequest, v1::ListTranscriptResponse>,
    pub stage_batch: Hook<v1::StageBatchRequest, v1::Receipt>,
    pub send: Hook<v1::SendRequest, v1::Receipt>,
}

pub struct HookedClient {
    base: Arc<dyn AkortClient>,
    pub hooks: Hooks,
    pub acks: Arc<parking_lot::Mutex<Vec<v1::AckFrame>>>,
    pub list_mode: parking_lot::Mutex<ProjectListMode>,
    get_project_gate: parking_lot::Mutex<Option<PauseGate>>,
    stream_tx: parking_lot::Mutex<
        Option<tokio::sync::mpsc::Sender<Result<v1::ServerFrame, akort_client::ClientError>>>,
    >,
    gens: Arc<parking_lot::Mutex<std::collections::BTreeMap<String, u64>>>,
    manual_stream: bool,
}

impl HookedClient {
    pub fn wrap(base: Arc<dyn AkortClient>, manual_stream: bool) -> Arc<Self> {
        Arc::new(Self {
            base,
            hooks: Hooks::default(),
            acks: Arc::default(),
            list_mode: parking_lot::Mutex::new(ProjectListMode::Forward),
            get_project_gate: parking_lot::Mutex::new(None),
            stream_tx: parking_lot::Mutex::new(None),
            gens: Arc::new(parking_lot::Mutex::new(std::collections::BTreeMap::new())),
            manual_stream,
        })
    }

    pub fn pause_next_get_project(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let ((tx1, rx1), (tx2, rx2)) = (
            tokio::sync::oneshot::channel(),
            tokio::sync::oneshot::channel(),
        );
        *self.get_project_gate.lock() = Some((tx1, rx2));
        (rx1, tx2)
    }

    /// Fails a manual stream the way a dropped connection does.
    pub async fn drop_stream(&self) {
        let tx = self.stream_tx.lock().take().expect("stream active");
        let lost = akort_client::ClientError::Transport("connection lost".into());
        tx.send(Err(lost)).await.unwrap();
    }

    pub async fn push_delta(&self, interest_id: &str, cursor: u64, change: v1::event::Change) {
        self.push_event(interest_id, cursor, None, change).await;
    }

    /// `push_delta` for a change that a request caused.
    pub async fn push_event(
        &self,
        interest_id: &str,
        cursor: u64,
        request_id: Option<&str>,
        change: v1::event::Change,
    ) {
        let generation = self.generation(interest_id);
        let delta = v1::DeltaFrame {
            cursor,
            interest_id: interest_id.into(),
            generation,
            event: Some(v1::Event {
                event_id: format!("epoch-edge:{cursor}"),
                client_request_id: request_id.map(str::to_owned),
                change: Some(change),
            }),
        };
        self.push_frame(v1::server_frame::Frame::Delta(delta)).await;
    }

    /// Tells the store that changes of the interest were lost.
    pub async fn push_gap(&self, interest_id: &str, reason: &str) {
        let gap = v1::GapFrame {
            interest_id: interest_id.into(),
            generation: self.generation(interest_id),
            reason: reason.into(),
            ..Default::default()
        };
        self.push_frame(v1::server_frame::Frame::Gap(gap)).await;
    }

    pub fn generation(&self, interest_id: &str) -> u64 {
        let gens = self.gens.lock();
        *gens.get(interest_id).expect("subscribed interest")
    }

    async fn push_frame(&self, frame: v1::server_frame::Frame) {
        let tx = self.stream_tx.lock().clone().expect("stream active");
        let frame = v1::ServerFrame { frame: Some(frame) };
        tx.send(Ok(frame)).await.unwrap();
    }
}

macro_rules! fwd_hook {
    ($( $m:ident ( $req:ident ) -> $resp:ident ; )*) => {
        $( fn $m(&self, r: v1::$req) -> akort_client::Rpc<v1::$resp> { self.base.$m(r) } )*
    };
}

macro_rules! hookable {
    ($( $m:ident ( $req:ident ) -> $resp:ident ; )*) => {
        $( fn $m(&self, r: v1::$req) -> akort_client::Rpc<v1::$resp> {
            match self.hooks.$m.get() {
                Some(hook) => hook(r),
                None => self.base.$m(r),
            }
        } )*
    };
}

impl AkortClient for HookedClient {
    hookable! {
        list_missions(ListMissionsRequest)->ListMissionsResponse;
        list_subtree(ListSubtreeRequest)->ListSubtreeResponse;
        list_transcript(ListTranscriptRequest)->ListTranscriptResponse;
        stage_batch(StageBatchRequest)->Receipt;
        send(SendRequest)->Receipt;
    }

    fwd_hook! {
        list_imports(ListImportsRequest)->ListImportsResponse; list_import_items(ListImportItemsRequest)->ListImportItemsResponse;
        list_waves(ListWavesRequest)->ListWavesResponse;
        list_markers(ListMarkersRequest)->ListMarkersResponse; list_queue(ListQueueRequest)->ListQueueResponse; list_stages(ListStagesRequest)->ListStagesResponse;
        list_checks(ListChecksRequest)->ListChecksResponse; list_todos(ListTodosRequest)->ListTodosResponse; list_requests(ListRequestsRequest)->ListRequestsResponse;
        list_blockers(ListBlockersRequest)->ListBlockersResponse; list_artifacts(ListArtifactsRequest)->ListArtifactsResponse; list_chunks(ListChunksRequest)->ListChunksResponse;
        list_thread_read_grants(ListThreadReadGrantsRequest)->ListThreadReadGrantsResponse; get_receipt(ReceiptQuery)->ReceiptLookup;
        preview_import(PreviewImportRequest)->Receipt; stage_import(StageImportRequest)->Receipt; commit_import(CommitImportRequest)->Receipt;
        cancel_import(CancelImportRequest)->Receipt; remove_import(RemoveImportRequest)->Receipt; create_mission(CreateMissionRequest)->Receipt; archive_mission(ArchiveMissionRequest)->Receipt;
        edit_queue(EditQueueRequest)->Receipt; steer(SteerRequest)->Receipt; answer_request(AnswerRequestRequest)->Receipt;
        update_stage(UpdateStageRequest)->Receipt; update_todo(UpdateTodoRequest)->Receipt; ask_parent(AskParentRequest)->Receipt; escalate(EscalateRequest)->Receipt;
        set_permissions(SetPermissionsRequest)->Receipt; create_thread_read_grant(CreateThreadReadGrantRequest)->Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest)->Receipt;
        list_ancestors(ListAncestorsRequest)->ListAncestorsResponse;
        list_wave_members(ListWaveMembersRequest)->ListWaveMembersResponse; list_watchers(ListWatchersRequest)->ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest)->ListWatcherRunsResponse;
        list_processes(ListProcessesRequest)->ListProcessesResponse; list_logs(ListLogsRequest)->ListLogsResponse; spawn(SpawnRequest)->Receipt; stop_agent(StopAgentRequest)->Receipt;
        stop_subtree(StopSubtreeRequest)->Receipt; stop_all(StopAllRequest)->Receipt; resume_agent(ResumeAgentRequest)->Receipt; restart_agent(RestartAgentRequest)->Receipt;
        pause_tree(PauseTreeRequest)->Receipt; resume_tree(ResumeTreeRequest)->Receipt; set_watcher(SetWatcherRequest)->Receipt; kill_process(KillProcessRequest)->Receipt;
        open_wave(OpenWaveRequest)->Receipt; seal_wave(SealWaveRequest)->Receipt; notify_watcher_parent(NotifyWatcherParentRequest)->Receipt;
        list_recovery_batches(ListRecoveryBatchesRequest)->ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest)->ListRecoveryLeadsResponse;
        resume_all(ResumeAllRequest)->ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest)->ResumeAllResponse; list_nodes(ListNodesRequest)->ListNodesResponse;
        list_edges(ListEdgesRequest)->ListEdgesResponse; list_findings(ListFindingsRequest)->ListFindingsResponse;
        list_milestones(ListMilestonesRequest)->ListMilestonesResponse; list_milestone_range(ListMilestoneRangeRequest)->ListMilestoneRangeResponse;
        list_file_locks(ListFileLocksRequest)->ListFileLocksResponse; list_contracts(ListContractsRequest)->ListContractsResponse; list_landing_stages(ListLandingStagesRequest)->ListLandingStagesResponse;
        get_lane_gate(Target)->LaneGate; lane_inspect(Target)->LaneInspection; get_scope(Target)->LeadScope; check_scope_criteria(Target)->ScopeCriteriaReport;
        edit_node(EditNodeRequest)->Receipt; review_delta(ReviewDeltaRequest)->Receipt; run_ready(RunReadyRequest)->Receipt; grant_files(GrantFilesRequest)->Receipt;
        release_files(ReleaseFilesRequest)->Receipt; publish_contract(PublishContractRequest)->Receipt; plan_verify_lane(PlanVerifyLaneRequest)->Receipt; review_submit(ReviewSubmitRequest)->Receipt;
        triage_finding(TriageFindingRequest)->Receipt; update_finding(UpdateFindingRequest)->Receipt; mark_done(MarkDoneRequest)->Receipt; land_lane(LandLaneRequest)->Receipt;
        retry_landing(RetryLandingRequest)->Receipt; compact_plan(CompactPlanRequest)->Receipt; update_scope(UpdateScopeRequest)->Receipt; adopt_agent(AdoptAgentRequest)->Receipt;
        attach_design(AttachDesignRequest)->Receipt; get_design_gate(Target)->DesignGate; approve_design(ApproveDesignRequest)->Receipt; revise_design(ReviseDesignRequest)->Receipt;
        waive_design_gate(WaiveDesignGateRequest)->Receipt; list_prs(ListPrsRequest)->ListPrsResponse; list_pr_checks(ListPrChecksRequest)->ListPrChecksResponse;
        list_review_guide(ListReviewGuideRequest)->ListReviewGuideResponse; list_threads(ListThreadsRequest)->ListThreadsResponse; list_changes(ListChangesRequest)->ListChangesResponse;
        list_hunks(ListHunksRequest)->ListHunksResponse; link_pr(LinkPrRequest)->Receipt; unlink_pr(UnlinkPrRequest)->Receipt; watch_pr(WatchPrRequest)->Receipt;
        generate_guide(GenerateGuideRequest)->Receipt; reply(ReplyRequest)->Receipt; resolve_thread(ResolveThreadRequest)->Receipt; approve_pr(ApprovePrRequest)->Receipt;
        withdraw_merge(WithdrawMergeRequest)->Receipt; list_harnesses(ListHarnessesRequest)->ListHarnessesResponse; list_models(ListModelsRequest)->ListModelsResponse;
        list_pools(ListPoolsRequest)->ListPoolsResponse; list_accounts(ListAccountsRequest)->ListAccountsResponse; list_pins(ListPinsRequest)->ListPinsResponse;
        list_quotas(ListQuotasRequest)->ListQuotasResponse; list_usage(ListUsageRequest)->ListUsageResponse; get_mission_roi_summary(Target)->MissionRoiSummary;
        list_capabilities(ListCapabilitiesRequest)->ListCapabilitiesResponse; list_policies(ListPoliciesRequest)->ListPoliciesResponse;
        list_fallback_entries(ListFallbackEntriesRequest)->ListFallbackEntriesResponse; list_route_history(ListRouteHistoryRequest)->ListRouteHistoryResponse;
        list_roles(ListRolesRequest)->ListRolesResponse; list_mcp_servers(ListMcpServersRequest)->ListMcpServersResponse; register_harness(RegisterHarnessRequest)->Receipt;
        discover_models(DiscoverModelsRequest)->Receipt; set_fallback_policy(SetFallbackPolicyRequest)->Receipt;
        failback(FailbackRequest)->Receipt; update_role(UpdateRoleRequest)->Receipt; set_mcp_server(SetMcpServerRequest)->Receipt; set_account_status(SetAccountStatusRequest)->Receipt;
        set_agent_route(SetAgentRouteRequest)->Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest)->ModelApprovalPolicy;
        set_model_approval_policy(SetModelApprovalPolicyRequest)->Receipt; approve_model(ApproveModelRequest)->Receipt; deny_model(DenyModelRequest)->Receipt;
        list_account_sources(ListAccountSourcesRequest)->ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest)->Receipt;
        update_account_source(UpdateAccountSourceRequest)->Receipt; remove_account_source(RemoveAccountSourceRequest)->Receipt; reorder_account_sources(ReorderAccountSourcesRequest)->Receipt;
        list_environments(ListEnvironmentsRequest)->ListEnvironmentsResponse; list_routes(ListRoutesRequest)->ListRoutesResponse; list_devices(ListDevicesRequest)->ListDevicesResponse;
        list_leases(ListLeasesRequest)->ListLeasesResponse; list_waiters(ListWaitersRequest)->ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest)->ListHostReceiptsResponse;
        list_handoffs(ListHandoffsRequest)->ListHandoffsResponse;
        revoke_device(RevokeDeviceRequest)->Receipt; link_environment(LinkEnvironmentRequest)->Receipt; unlink_environment(UnlinkEnvironmentRequest)->Receipt;
        dispatch_branch(DispatchBranchRequest)->Receipt; handoff_mission(HandoffMissionRequest)->Receipt; prepare_transfer(PrepareTransferRequest)->Receipt;
        deliver_peer_message(DeliverPeerMessageRequest)->Receipt; acquire_lease(AcquireLeaseRequest)->Receipt; release_lease(ReleaseLeaseRequest)->Receipt;
        cancel_wait(CancelWaitRequest)->Receipt; force_release(ForceReleaseRequest)->Receipt; declare_resource(DeclareResourceRequest)->Receipt;
        search(SearchRequest)->SearchResponse; list_tab_bindings(ListTabBindingsRequest)->ListTabBindingsResponse; bind_tab(BindTabRequest)->Receipt;
        unbind_tab(UnbindTabRequest)->Receipt; invoke_browser_tool(BrowserToolRequest)->BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest)->MintBridgeTokenResponse;
        revoke_bridge_token(RevokeBridgeTokenRequest)->Receipt; get_update_status(GetUpdateStatusRequest)->UpdateStatus; check_for_update(CheckForUpdateRequest)->Receipt;
        stage_update(StageUpdateRequest)->Receipt; apply_update(ApplyUpdateRequest)->Receipt; cancel_update(CancelUpdateRequest)->Receipt; set_update_policy(SetUpdatePolicyRequest)->Receipt;
        list_scheduled_tasks(ListScheduledTasksRequest)->ListScheduledTasksResponse;
        upsert_project(UpsertProjectRequest)->Receipt; update_project(UpdateProjectRequest)->Receipt; get_project_favicon(GetProjectFaviconRequest)->GetProjectFaviconResponse;
    }

    fn get_project(&self, req: v1::GetProjectRequest) -> akort_client::Rpc<v1::GetProjectResponse> {
        let (base, gate) = (self.base.clone(), self.get_project_gate.lock().take());
        Box::pin(async move {
            let response = base.get_project(req).await?;
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.await;
            }
            Ok(response)
        })
    }

    fn list_project_records(
        &self,
        req: v1::ListProjectRecordsRequest,
    ) -> akort_client::Rpc<v1::ListProjectRecordsResponse> {
        match *self.list_mode.lock() {
            ProjectListMode::Forward => self.base.list_project_records(req),
            ProjectListMode::Incompatible => Box::pin(async {
                Err(akort_client::ClientError::IncompatibleProtocol(
                    "no ProjectService".into(),
                ))
            }),
            ProjectListMode::Empty => Box::pin(async {
                Ok(v1::ListProjectRecordsResponse {
                    rows: Vec::new(),
                    page: Some(v1::PageInfo::default()),
                    at: Some(v1::Cursor {
                        environment_id: ENV_LOCAL.into(),
                        stream_epoch: "epoch-empty".into(),
                        cursor: 1,
                    }),
                })
            }),
        }
    }

    fn sync_events(
        &self,
        mut outbound: tokio_stream::wrappers::ReceiverStream<v1::ClientFrame>,
    ) -> akort_client::Rpc<akort_client::Inbound> {
        use tokio_stream::StreamExt;
        if !self.manual_stream {
            return self.base.sync_events(outbound);
        }
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        *self.stream_tx.lock() = Some(tx.clone());
        let (gens, acks) = (self.gens.clone(), self.acks.clone());
        Box::pin(async move {
            tokio::spawn(async move {
                while let Some(frame) = outbound.next().await {
                    if let Some(v1::client_frame::Frame::Ack(ack)) = &frame.frame {
                        acks.lock().push(ack.clone());
                    }
                    if let Some(v1::client_frame::Frame::Subscribe(sub)) = frame.frame {
                        gens.lock().insert(sub.interest_id.clone(), sub.generation);
                        let ready = v1::SubscribeReady {
                            interest_id: sub.interest_id.clone(),
                            generation: sub.generation,
                            snapshot_cursor: 0,
                            stream_epoch: akort_client::shadow::atlas::STREAM_EPOCH.into(),
                        };
                        let caught = v1::CaughtUpFrame {
                            interest_id: sub.interest_id,
                            generation: sub.generation,
                            cursor: 0,
                        };
                        let _ = tx
                            .send(Ok(v1::ServerFrame {
                                frame: Some(v1::server_frame::Frame::Ready(ready)),
                            }))
                            .await;
                        let _ = tx
                            .send(Ok(v1::ServerFrame {
                                frame: Some(v1::server_frame::Frame::CaughtUp(caught)),
                            }))
                            .await;
                    }
                }
            });
            Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)) as akort_client::Inbound)
        })
    }

    fn fetch_artifact(
        &self,
        r: v1::FetchArtifactRequest,
    ) -> akort_client::Rpc<akort_client::ArtifactStream> {
        self.base.fetch_artifact(r)
    }

    fn create_pairing_offer(
        &self,
        r: v1::CreatePairingOfferRequest,
    ) -> akort_client::Rpc<v1::CreatePairingOfferResponse> {
        self.base.create_pairing_offer(r)
    }

    fn pair_with_offer(
        &self,
        o: akort_client::PairingInput,
    ) -> akort_client::Rpc<v1::PairingResult> {
        self.base.pair_with_offer(o)
    }
}
