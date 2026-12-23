//! A scripted host with rows and an event log, whose mission lists wait for the test to answer them.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::v1::client_frame::Frame as Out;
use akort_client::v1::event::Change;
use akort_client::v1::server_frame::Frame;
use akort_client::{
    AkortClient, AkortStore, ClientError, Inbound, InterestStatus, MemoryDeviceStorage, Rpc,
    StoreSnapshot, v1,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

use crate::common::{live_env, scope, until, within};

pub const INTEREST: &str = "environment";
pub const EPOCH: &str = "e1";
/// Two of these fit in the store's 4 MiB buffer, three do not.
const BIG: usize = 3 * 512 * 1024;
const FRAMES: usize = 1024;

type Key = (&'static str, String);
type ServerTx = mpsc::Sender<Result<v1::ServerFrame, ClientError>>;
/// A `list_missions` call that waits for the test to answer it.
pub type Load = oneshot::Sender<v1::ListMissionsResponse>;

fn entity(kind: &str, id: &str, revision: u64) -> v1::Ref {
    v1::Ref {
        kind: kind.into(),
        id: id.into(),
        revision,
        environment_id: scope().environment_id,
    }
}

pub fn mission(id: &str, revision: u64) -> Change {
    Change::Mission(v1::Mission {
        r#ref: Some(entity("missions", id, revision)),
        title: format!("{id} at {revision}"),
        ..Default::default()
    })
}

pub fn project(id: &str, revision: u64) -> Change {
    Change::Project(v1::Project {
        r#ref: Some(entity("projects", id, revision)),
        name: format!("{id} at {revision}"),
        settings: Some(Default::default()),
        ..Default::default()
    })
}

pub fn task(id: &str, revision: u64) -> Change {
    let every = v1::IntervalTrigger { every_ms: 60_000 };
    Change::ScheduledTask(v1::ScheduledTask {
        id: id.into(),
        project_id: "p-2".into(),
        title: format!("{id} at {revision}"),
        prompt: "Run checks".into(),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Interval(every)),
        }),
        last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
        revision,
        ..Default::default()
    })
}

/// As the daemon sends it: a deletion carries no revision.
pub fn deleted(kind: &str, id: &str) -> Change {
    Change::Deleted(entity(kind, id, 0))
}

#[derive(Default)]
pub struct World {
    rows: BTreeMap<Key, Change>,
    /// Event `n` has cursor `n + 1`.
    log: Vec<v1::Event>,
    /// Events up to this cursor are no longer in the log.
    pub log_floor: u64,
    stream: Option<ServerTx>,
    /// The generation that gets live deltas.
    served: Option<u64>,
    subscribes: Vec<v1::SubscribeRequest>,
    /// Commits a change around every request, so that no moment of a load is quiet.
    is_busy: bool,
    /// Leaves subscribes unanswered.
    pub is_mute: bool,
    /// How many more replays end in a `lag`.
    pub lags: u32,
    noise: u64,
}

impl World {
    pub fn head(&self) -> u64 {
        self.log.len() as u64
    }

    fn at(&self) -> Option<v1::Cursor> {
        Some(v1::Cursor {
            environment_id: scope().environment_id,
            stream_epoch: EPOCH.into(),
            cursor: self.head(),
        })
    }

    fn send(&self, frame: Frame) {
        if let Some(stream) = &self.stream {
            stream
                .try_send(Ok(v1::ServerFrame { frame: Some(frame) }))
                .expect("the stream holds every frame of a test");
        }
    }

    fn delta(&self, generation: u64, cursor: u64) -> Frame {
        Frame::Delta(v1::DeltaFrame {
            cursor,
            interest_id: INTEREST.into(),
            generation,
            event: Some(self.log[cursor as usize - 1].clone()),
        })
    }

    /// Commits `change` as an event of at least `bytes` and delivers it.
    pub fn commit(&mut self, change: Change, bytes: usize) {
        match &change {
            Change::Mission(row) => {
                let id = row.r#ref.as_ref().unwrap().id.clone();
                self.rows.insert(("missions", id), change.clone());
            }
            Change::Project(row) => {
                let id = row.r#ref.as_ref().unwrap().id.clone();
                self.rows.insert(("projects", id), change.clone());
            }
            Change::ScheduledTask(row) => {
                self.rows
                    .insert(("scheduled_tasks", row.id.clone()), change.clone());
            }
            Change::Deleted(row) => {
                self.rows
                    .retain(|(kind, id), _| (*kind, id) != (row.kind.as_str(), &row.id));
            }
            other => panic!("the fixture has no rows of {other:?}"),
        }
        let cursor = self.head() + 1;
        self.log.push(v1::Event {
            event_id: format!("{}:{cursor}", "x".repeat(bytes)),
            client_request_id: None,
            change: Some(change),
        });
        if let Some(generation) = self.served {
            self.send(self.delta(generation, cursor));
        }
    }

    fn make_noise(&mut self) {
        if self.is_busy {
            self.noise += 1;
            self.commit(mission("m-noise", self.noise), 0);
        }
    }

    /// Answers like the daemon's `serve_interest`: replay after a known cursor, else a fresh cut.
    fn subscribe(&mut self, request: v1::SubscribeRequest) {
        let (generation, after) = (request.generation, request.after_cursor);
        self.subscribes.push(request);
        self.served = None;
        if self.is_mute {
            return;
        }
        self.make_noise();
        let head = self.head();
        let start = after.unwrap_or(head);
        self.send(Frame::Ready(v1::SubscribeReady {
            interest_id: INTEREST.into(),
            generation,
            snapshot_cursor: start,
        }));
        if start < self.log_floor {
            self.send(Frame::Gap(v1::GapFrame {
                interest_id: INTEREST.into(),
                generation,
                from_cursor: start,
                to_cursor: head,
                reason: "replay_unavailable".into(),
            }));
            return;
        }
        for cursor in start + 1..=head {
            self.send(self.delta(generation, cursor));
        }
        self.send(Frame::CaughtUp(v1::CaughtUpFrame {
            interest_id: INTEREST.into(),
            generation,
            cursor: head,
        }));
        self.served = Some(generation);
        if after.is_some() && self.lags > 0 {
            self.lags -= 1;
            self.lag();
            return;
        }
        self.make_noise();
    }

    /// The live channel falls behind: changes commit unseen, then a gap ends the generation.
    pub fn lag(&mut self) {
        let generation = self.served.take().expect("a served generation");
        let from_cursor = self.head();
        (0..3).for_each(|_| self.make_noise());
        self.send(Frame::Gap(v1::GapFrame {
            interest_id: INTEREST.into(),
            generation,
            from_cursor,
            to_cursor: self.head(),
            reason: "overflow".into(),
        }));
    }

    fn missions(&self) -> Vec<v1::Mission> {
        let rows = self.rows.values();
        rows.filter_map(|row| match row {
            Change::Mission(row) => Some(row.clone()),
            _ => None,
        })
        .collect()
    }

    fn projects(&self) -> Vec<v1::Project> {
        let rows = self.rows.values();
        rows.filter_map(|row| match row {
            Change::Project(row) => Some(row.clone()),
            _ => None,
        })
        .collect()
    }

    fn tasks(&self) -> Vec<v1::ScheduledTask> {
        let rows = self.rows.values();
        rows.filter_map(|row| match row {
            Change::ScheduledTask(row) => Some(row.clone()),
            _ => None,
        })
        .collect()
    }
}

/// A host with an event log; the test commits its changes and answers its mission lists.
pub struct Host {
    pub world: Arc<Mutex<World>>,
    loads: mpsc::UnboundedSender<Load>,
    waiting: tokio::sync::Mutex<mpsc::UnboundedReceiver<Load>>,
}

impl Host {
    /// Nine missions, projects and tasks each, and a store that starts to load them.
    pub fn start(is_busy: bool) -> (Arc<Self>, AkortStore, MemoryDeviceStorage) {
        let mut world = World {
            is_busy,
            ..Default::default()
        };
        for n in 1..=9 {
            world.commit(mission(&format!("m-{n}"), 1), 0);
            world.commit(project(&format!("p-{n}"), 1), 0);
            world.commit(task(&format!("t-{n}"), 1), 0);
        }
        let (loads, waiting) = mpsc::unbounded_channel();
        let host = Arc::new(Self {
            world: Arc::new(Mutex::new(world)),
            loads,
            waiting: tokio::sync::Mutex::new(waiting),
        });
        let storage = MemoryDeviceStorage::new();
        let store = AkortStore::with_storage(host.clone(), scope(), Arc::new(storage.clone()));
        store.open_environment_interest();
        store.start();
        (host, store, storage)
    }

    pub fn commit(&self, change: Change) {
        self.world.lock().commit(change, 0);
    }

    pub fn head(&self) -> u64 {
        self.world.lock().head()
    }

    /// Commits more than a load buffers and returns the last cursor that still fits.
    pub fn flood(&self) -> u64 {
        let mut world = self.world.lock();
        world.commit(mission("m-big", 1), BIG);
        world.commit(mission("m-big", 2), BIG);
        let kept = world.head();
        world.commit(mission("m-big", 3), BIG);
        kept
    }

    /// The next load that waits for its missions.
    pub async fn next_load(&self) -> Load {
        within(async { self.waiting.lock().await.recv().await.unwrap() }).await
    }

    /// The missions as they are now.
    pub fn page(&self) -> v1::ListMissionsResponse {
        let world = self.world.lock();
        v1::ListMissionsResponse {
            rows: world.missions(),
            page: None,
            at: world.at(),
        }
    }

    /// Resolves once the store took every frame; it handles a frame in the poll that takes it.
    pub async fn drained(&self) {
        within(async {
            let is_drained = || {
                let world = self.world.lock();
                let stream = world.stream.as_ref();
                stream.is_none_or(|s| s.capacity() == s.max_capacity())
            };
            while !is_drained() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    pub fn disconnect(&self) {
        let mut world = self.world.lock();
        world.stream = None;
        world.served = None;
    }

    /// `after_cursor` of every subscribe so far; `None` asks for a load at a fresh cut.
    pub fn subscribes(&self) -> Vec<Option<u64>> {
        let world = self.world.lock();
        world.subscribes.iter().map(|s| s.after_cursor).collect()
    }

    pub async fn wait_for_subscribes(&self, count: usize) {
        within(async {
            while self.subscribes().len() < count {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// Waits until the store applied everything and compares its rows with the host's.
    pub async fn assert_in_step(&self, store: &AkortStore) {
        let world = self.world.clone();
        let seen = until(store, move |s| {
            live_env(s) && status(s).applied_cursor == Some(world.lock().head())
        })
        .await;
        let world = self.world.lock();
        assert!(seen.missions.values().eq(&world.missions()));
        assert!(seen.projects.values().eq(&world.projects()));
        assert!(seen.scheduled_tasks.values().eq(&world.tasks()));
    }
}

pub fn status(snapshot: &StoreSnapshot) -> &InterestStatus {
    snapshot.interest(INTEREST).unwrap()
}

macro_rules! empty {
    ($( $resp:ident { $( $method:ident($req:ident) )* } )*) => {
        $($( fn $method(&self, _: v1::$req) -> Rpc<v1::$resp> {
            Box::pin(async { Ok(v1::$resp::default()) })
        } )*)*
    };
}

impl AkortClient for Host {
    empty! {
        Receipt { stage_batch(StageBatchRequest) create_project(CreateProjectRequest) preview_import(PreviewImportRequest)
            stage_import(StageImportRequest) commit_import(CommitImportRequest) cancel_import(CancelImportRequest) remove_import(RemoveImportRequest)
            create_mission(CreateMissionRequest) archive_mission(ArchiveMissionRequest) send(SendRequest) queue(QueueRequest)
            edit_queue(EditQueueRequest) steer(SteerRequest) answer_request(AnswerRequestRequest) update_stage(UpdateStageRequest)
            update_todo(UpdateTodoRequest) ask_parent(AskParentRequest) escalate(EscalateRequest) set_permissions(SetPermissionsRequest)
            create_thread_read_grant(CreateThreadReadGrantRequest) revoke_thread_read_grant(RevokeThreadReadGrantRequest) spawn(SpawnRequest)
            stop_agent(StopAgentRequest) stop_subtree(StopSubtreeRequest) stop_all(StopAllRequest) resume_agent(ResumeAgentRequest)
            restart_agent(RestartAgentRequest) pause_tree(PauseTreeRequest) resume_tree(ResumeTreeRequest) set_watcher(SetWatcherRequest)
            kill_process(KillProcessRequest) open_wave(OpenWaveRequest) seal_wave(SealWaveRequest) notify_watcher_parent(NotifyWatcherParentRequest)
            edit_node(EditNodeRequest) review_delta(ReviewDeltaRequest) run_ready(RunReadyRequest) grant_files(GrantFilesRequest)
            release_files(ReleaseFilesRequest) publish_contract(PublishContractRequest) plan_verify_lane(PlanVerifyLaneRequest)
            review_submit(ReviewSubmitRequest) triage_finding(TriageFindingRequest) update_finding(UpdateFindingRequest) mark_done(MarkDoneRequest)
            land_lane(LandLaneRequest) retry_landing(RetryLandingRequest) compact_plan(CompactPlanRequest) update_scope(UpdateScopeRequest)
            adopt_agent(AdoptAgentRequest) attach_design(AttachDesignRequest) approve_design(ApproveDesignRequest) revise_design(ReviseDesignRequest)
            waive_design_gate(WaiveDesignGateRequest) link_pr(LinkPrRequest) unlink_pr(UnlinkPrRequest) watch_pr(WatchPrRequest)
            generate_guide(GenerateGuideRequest) reply(ReplyRequest) resolve_thread(ResolveThreadRequest) approve_pr(ApprovePrRequest)
            withdraw_merge(WithdrawMergeRequest) register_harness(RegisterHarnessRequest) discover_models(DiscoverModelsRequest)
            connect_account(ConnectAccountRequest) set_fallback_policy(SetFallbackPolicyRequest) failback(FailbackRequest)
            update_role(UpdateRoleRequest) set_mcp_server(SetMcpServerRequest) set_account_status(SetAccountStatusRequest)
            set_agent_route(SetAgentRouteRequest) set_model_approval_policy(SetModelApprovalPolicyRequest) approve_model(ApproveModelRequest)
            deny_model(DenyModelRequest) add_account_source(AddAccountSourceRequest) update_account_source(UpdateAccountSourceRequest)
            remove_account_source(RemoveAccountSourceRequest) reorder_account_sources(ReorderAccountSourcesRequest) begin_pairing(BeginPairingRequest)
            pair_device(PairDeviceRequest) revoke_device(RevokeDeviceRequest) link_environment(LinkEnvironmentRequest)
            unlink_environment(UnlinkEnvironmentRequest) dispatch_branch(DispatchBranchRequest) handoff_mission(HandoffMissionRequest)
            prepare_transfer(PrepareTransferRequest) deliver_peer_message(DeliverPeerMessageRequest) acquire_lease(AcquireLeaseRequest)
            release_lease(ReleaseLeaseRequest) cancel_wait(CancelWaitRequest) force_release(ForceReleaseRequest)
            declare_resource(DeclareResourceRequest) bind_tab(BindTabRequest) unbind_tab(UnbindTabRequest)
            revoke_bridge_token(RevokeBridgeTokenRequest) check_for_update(CheckForUpdateRequest) stage_update(StageUpdateRequest)
            apply_update(ApplyUpdateRequest) cancel_update(CancelUpdateRequest) set_update_policy(SetUpdatePolicyRequest) }
        ListProjectsResponse { list_projects(ListProjectsRequest) } ListImportsResponse { list_imports(ListImportsRequest) } ListImportItemsResponse {
            list_import_items(ListImportItemsRequest) } ListWavesResponse {
            list_waves(ListWavesRequest) } ListMarkersResponse { list_markers(ListMarkersRequest) } ListQueueResponse { list_queue(ListQueueRequest) }
            ListStagesResponse { list_stages(ListStagesRequest) } ListChecksResponse { list_checks(ListChecksRequest) } ListTodosResponse {
            list_todos(ListTodosRequest) } ListRequestsResponse { list_requests(ListRequestsRequest) } ListBlockersResponse {
            list_blockers(ListBlockersRequest) } ListArtifactsResponse { list_artifacts(ListArtifactsRequest) } ListChunksResponse {
            list_chunks(ListChunksRequest) } ListThreadReadGrantsResponse { list_thread_read_grants(ListThreadReadGrantsRequest) } ReceiptLookup {
            get_receipt(ReceiptQuery) } ListSubtreeResponse { list_subtree(ListSubtreeRequest) } ListAncestorsResponse {
            list_ancestors(ListAncestorsRequest) } ListFoldedMilestonesResponse { list_folded_milestones(ListFoldedMilestonesRequest) }
            ListWaveMembersResponse { list_wave_members(ListWaveMembersRequest) } ListWatchersResponse { list_watchers(ListWatchersRequest) }
            ListWatcherRunsResponse { list_watcher_runs(ListWatcherRunsRequest) } ListProcessesResponse { list_processes(ListProcessesRequest) }
            ListLogsResponse { list_logs(ListLogsRequest) } ListRecoveryBatchesResponse { list_recovery_batches(ListRecoveryBatchesRequest) }
            ListRecoveryLeadsResponse { list_recovery_leads(ListRecoveryLeadsRequest) } ResumeAllResponse { resume_all(ResumeAllRequest)
            list_recovery_outcomes(ListRecoveryOutcomesRequest) } ListNodesResponse { list_nodes(ListNodesRequest) } ListEdgesResponse {
            list_edges(ListEdgesRequest) } ListDeltaResponse { list_delta(ListDeltaRequest) } ListFindingsResponse {
            list_findings(ListFindingsRequest) } ListMilestonesResponse { list_milestones(ListMilestonesRequest) } ListMilestoneRangeResponse {
            list_milestone_range(ListMilestoneRangeRequest) } ListFileLocksResponse { list_file_locks(ListFileLocksRequest) } ListContractsResponse {
            list_contracts(ListContractsRequest) } ListLandingStagesResponse { list_landing_stages(ListLandingStagesRequest) } LaneGate {
            get_lane_gate(Target) } LaneInspection { lane_inspect(Target) } LeadScope { get_scope(Target) } ScopeCriteriaReport {
            check_scope_criteria(Target) } DesignGate { get_design_gate(Target) } ListPrsResponse { list_prs(ListPrsRequest) } ListPrChecksResponse {
            list_pr_checks(ListPrChecksRequest) } ListReviewGuideResponse { list_review_guide(ListReviewGuideRequest) } ListThreadsResponse {
            list_threads(ListThreadsRequest) } ListChangesResponse { list_changes(ListChangesRequest) } ListHunksResponse {
            list_hunks(ListHunksRequest) } ListHarnessesResponse { list_harnesses(ListHarnessesRequest) } ListModelsResponse {
            list_models(ListModelsRequest) } ListPoolsResponse { list_pools(ListPoolsRequest) } ListAccountsResponse {
            list_accounts(ListAccountsRequest) } ListPinsResponse { list_pins(ListPinsRequest) } ListQuotasResponse { list_quotas(ListQuotasRequest) }
            ListUsageResponse { list_usage(ListUsageRequest) } MissionRoiSummary { get_mission_roi_summary(Target) } ListCapabilitiesResponse {
            list_capabilities(ListCapabilitiesRequest) } ListPoliciesResponse { list_policies(ListPoliciesRequest) } ListFallbackEntriesResponse {
            list_fallback_entries(ListFallbackEntriesRequest) } ListRouteHistoryResponse { list_route_history(ListRouteHistoryRequest) }
            ListRolesResponse { list_roles(ListRolesRequest) } ListMcpServersResponse { list_mcp_servers(ListMcpServersRequest) } ModelApprovalPolicy
            { get_model_approval_policy(GetModelApprovalPolicyRequest) } ListAccountSourcesResponse { list_account_sources(ListAccountSourcesRequest)
            } ListEnvironmentsResponse { list_environments(ListEnvironmentsRequest) } ListRoutesResponse { list_routes(ListRoutesRequest) }
            ListDevicesResponse { list_devices(ListDevicesRequest) } ListLeasesResponse { list_leases(ListLeasesRequest) } ListWaitersResponse {
            list_waiters(ListWaitersRequest) } ListHostReceiptsResponse { list_host_receipts(ListHostReceiptsRequest) } ListHandoffsResponse {
            list_handoffs(ListHandoffsRequest) } SearchResponse { search(SearchRequest) } ListTabBindingsResponse {
            list_tab_bindings(ListTabBindingsRequest) } BrowserToolResponse { invoke_browser_tool(BrowserToolRequest) } MintBridgeTokenResponse {
            mint_bridge_token(MintBridgeTokenRequest) } UpdateStatus { get_update_status(GetUpdateStatusRequest) }
    }

    fn list_transcript(&self, _: v1::ListTranscriptRequest) -> Rpc<v1::ListTranscriptResponse> {
        Box::pin(async { Ok(v1::ListTranscriptResponse::default()) })
    }

    fn list_missions(&self, _: v1::ListMissionsRequest) -> Rpc<v1::ListMissionsResponse> {
        let (answer, answered) = oneshot::channel();
        self.loads.send(answer).expect("the test still runs");
        Box::pin(async { answered.await.map_err(|_| ClientError::Closed) })
    }

    fn list_project_records(
        &self,
        _: v1::ListProjectRecordsRequest,
    ) -> Rpc<v1::ListProjectRecordsResponse> {
        let mut world = self.world.lock();
        world.make_noise();
        let response = v1::ListProjectRecordsResponse {
            rows: world.projects(),
            page: None,
            at: world.at(),
        };
        Box::pin(async { Ok(response) })
    }

    fn list_scheduled_tasks(
        &self,
        _: v1::ListScheduledTasksRequest,
    ) -> Rpc<v1::ListScheduledTasksResponse> {
        let mut world = self.world.lock();
        world.make_noise();
        let response = v1::ListScheduledTasksResponse {
            rows: world.tasks(),
            page: None,
            at: world.at(),
        };
        Box::pin(async { Ok(response) })
    }

    fn sync_events(&self, mut outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
        let (tx, rx) = mpsc::channel(FRAMES);
        self.world.lock().stream = Some(tx);
        let world = self.world.clone();
        tokio::spawn(async move {
            while let Some(frame) = outbound.next().await {
                if let Some(Out::Subscribe(request)) = frame.frame {
                    world.lock().subscribe(request);
                }
            }
        });
        Box::pin(async { Ok(Box::pin(ReceiverStream::new(rx)) as Inbound) })
    }
}
