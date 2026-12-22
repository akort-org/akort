//! Scale counters: what one transcript delta copies, and how many revisions a burst of ready frames publishes.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use akort_client::v1::event::Change;
use akort_client::v1::server_frame::Frame;
use akort_client::{
    AkortClient, AkortStore, ClientError, Collection, Inbound, InterestSpec, Rpc, StoreSnapshot, v1,
};
use common::{interest_live, scope, until};
use tokio::sync::mpsc;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

const THREADS: usize = 100;
const AGENTS: usize = 200;
const BURST: u64 = 200;
const INTEREST: &str = "thread-live";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Copies {
    bodies: usize,
    other_threads: usize,
}

const fn copies(bodies: usize, other_threads: usize) -> Copies {
    Copies {
        bodies,
        other_threads,
    }
}

/// Per row count: append, edit newest, edit middle; the budget is `copies(1, 0)` for each.
const BASE_COPIES: [(usize, [Copies; 3]); 2] = [
    (
        1_000,
        [copies(1_001, 990), copies(1_000, 990), copies(1_000, 990)],
    ),
    (
        100_000,
        [
            copies(100_001, 99_000),
            copies(100_000, 99_000),
            copies(100_000, 99_000),
        ],
    ),
];
const BASE_DELTA_BURST_REVISIONS: u64 = 200;
const BASE_CURSOR_BURST_REVISIONS: u64 = 200;

fn entity(kind: &str, id: String, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.into(),
        id,
        revision,
        environment_id: scope().environment_id,
    })
}

fn thread_id(thread: usize) -> String {
    format!("thread-{thread:03}")
}

/// Row `seq` of the environment; rows are dealt to the threads in turn.
fn row(seq: usize, revision: u64, text: &str) -> v1::TranscriptItem {
    let ordinal = seq / THREADS + 1;
    v1::TranscriptItem {
        r#ref: entity("transcript_item", row_id(seq), revision),
        thread_id: thread_id(seq % THREADS),
        turn_id: format!("turn-{:03}-{:05}", seq % THREADS, ordinal / 4),
        ordinal: ordinal as u64,
        occurred_at: Some(prost_types::Timestamp {
            seconds: 1_790_000_000 + seq as i64,
            nanos: 0,
        }),
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: format!("agent-{:03}", seq % AGENTS),
            text: text.into(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn row_id(seq: usize) -> String {
    format!("item-{seq:08}")
}

fn fixture(rows: usize) -> StoreSnapshot {
    let mut snap = StoreSnapshot::default();
    let agents: BTreeMap<_, _> = (0..AGENTS)
        .map(|n| {
            let id = format!("agent-{n:03}");
            let agent = v1::Agent {
                r#ref: entity("agent", id.clone(), 1),
                thread_id: thread_id(n % THREADS),
                title: format!("Agent {n}"),
                ..Default::default()
            };
            (id, agent)
        })
        .collect();
    snap.agents = Arc::new(agents);
    for seq in 0..rows {
        let text = format!("Message {seq}: replayed the suite and compared its output.");
        Arc::make_mut(&mut snap.transcript).insert(row_id(seq), row(seq, 1, &text));
    }
    snap
}

/// Names of the collections other than `transcript` that `next` no longer shares with `prev`.
fn unshared(prev: &StoreSnapshot, next: &StoreSnapshot) -> Vec<&'static str> {
    macro_rules! compare {
        ($($field:ident)*) => {
            [$((stringify!($field), Arc::ptr_eq(&prev.$field, &next.$field))),*]
        };
    }
    let shared = compare! {
        agents interests projects missions waves queue threads_with_older truncated_lists requests
        plan_nodes plan_edges findings lane_gates file_locks prs pins accounts quotas harnesses
        models pools route_events policies usage_samples environments connection_routes receipts
        pending drafts stale tab_bindings markers scheduled_tasks
    };
    shared
        .into_iter()
        .filter_map(|(name, is_shared)| (!is_shared).then_some(name))
        .collect()
}

/// Applies `item` to a clone of `prev`, which stays held as the published snapshot does.
fn measure(prev: &StoreSnapshot, item: v1::TranscriptItem) -> (Copies, Vec<&'static str>) {
    let (thread, id) = (
        item.thread_id.clone(),
        item.r#ref.as_ref().unwrap().id.clone(),
    );
    let mut next = prev.clone();
    next.apply_change(Change::TranscriptItem(item.clone()));
    assert_eq!(next.transcript.get(&id), Some(&item), "the delta landed");
    assert_ne!(
        prev.transcript.get(&id),
        Some(&item),
        "the held snapshot is unchanged"
    );

    let held: HashSet<*const v1::TranscriptItem> =
        prev.transcript.values().map(std::ptr::from_ref).collect();
    let mut found = copies(0, 0);
    for item in next.transcript.values() {
        if !held.contains(&std::ptr::from_ref(item)) {
            found.bodies += 1;
            found.other_threads += usize::from(item.thread_id != thread);
        }
    }
    (found, unshared(prev, &next))
}

#[test]
fn one_transcript_delta_copies() {
    let mut mismatches = Vec::new();
    println!(
        "{:>7} | {:<11} | {:>13} | {:>16} | unshared collections",
        "rows", "delta", "bodies copied", "of other threads"
    );
    for (rows, expected) in BASE_COPIES {
        let snap = fixture(rows);
        assert_eq!((snap.transcript.len(), snap.agents.len()), (rows, AGENTS));
        let longer = "Message edited: the answer kept streaming and is now a good deal longer.";
        let deltas = [
            ("append", row(rows, 1, "A new message.")),
            ("edit newest", row(rows - 1, 2, longer)),
            ("edit middle", row(rows / 2, 2, longer)),
        ];
        for ((name, item), expected) in deltas.into_iter().zip(expected) {
            let (found, unshared) = measure(&snap, item);
            println!(
                "{rows:>7} | {name:<11} | {:>13} | {:>16} | {unshared:?}",
                found.bodies, found.other_threads
            );
            if found != expected || !unshared.is_empty() {
                mismatches.push(format!(
                    "{rows} rows, {name}: {found:?}, expected {expected:?}; unshared {unshared:?}"
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}

type ServerTx = mpsc::Sender<Result<v1::ServerFrame, ClientError>>;

/// A peer with one empty thread, whose event stream the test writes.
#[derive(Default)]
struct ScriptedPeer {
    stream: Arc<parking_lot::Mutex<Option<(ServerTx, u64)>>>,
}

impl ScriptedPeer {
    /// Queues every frame without yielding, so that all of them are ready when the store next reads.
    fn push_ready(&self, frames: impl Fn(u64) -> Vec<Frame>) {
        let stream = self.stream.lock();
        let (tx, generation) = stream.as_ref().expect("subscribed");
        for frame in frames(*generation) {
            tx.try_send(server_frame(frame))
                .expect("the stream holds the whole burst");
        }
    }
}

fn server_frame(frame: Frame) -> Result<v1::ServerFrame, ClientError> {
    Ok(v1::ServerFrame { frame: Some(frame) })
}

macro_rules! unserved {
    ($( $resp:ident { $( $method:ident($req:ident) )* } )*) => {
        $($( fn $method(&self, _: v1::$req) -> Rpc<v1::$resp> {
            Box::pin(async { Err(ClientError::IncompatibleProtocol(stringify!($method).into())) })
        } )*)*
    };
}

impl AkortClient for ScriptedPeer {
    unserved! {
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
            list_import_items(ListImportItemsRequest) } ListMissionsResponse { list_missions(ListMissionsRequest) } ListWavesResponse {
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

    fn sync_events(&self, mut outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
        let (tx, rx) = mpsc::channel(BURST as usize + 8);
        let stream = self.stream.clone();
        tokio::spawn(async move {
            while let Some(frame) = outbound.next().await {
                if let Some(v1::client_frame::Frame::Subscribe(request)) = frame.frame {
                    *stream.lock() = Some((tx.clone(), request.generation));
                    let ready = Frame::Ready(v1::SubscribeReady {
                        interest_id: request.interest_id,
                        generation: request.generation,
                        snapshot_cursor: 0,
                    });
                    let _ = tx.send(server_frame(ready)).await;
                }
            }
        });
        Box::pin(async { Ok(Box::pin(ReceiverStream::new(rx)) as Inbound) })
    }
}

fn delta(generation: u64, cursor: u64) -> Frame {
    let item = v1::TranscriptItem {
        thread_id: thread_id(0),
        ..row(cursor as usize, 1, "Streamed.")
    };
    Frame::Delta(v1::DeltaFrame {
        cursor,
        interest_id: INTEREST.into(),
        generation,
        event: Some(v1::Event {
            event_id: format!("event-{cursor}"),
            client_request_id: None,
            change: Some(Change::TranscriptItem(item)),
        }),
    })
}

fn caught_up(generation: u64, cursor: u64) -> Frame {
    Frame::CaughtUp(v1::CaughtUpFrame {
        interest_id: INTEREST.into(),
        generation,
        cursor,
    })
}

/// Revisions published while the store takes in one ready frame for each of the next `BURST` cursors.
async fn burst_revisions(
    store: &AkortStore,
    peer: &ScriptedPeer,
    frame: fn(u64, u64) -> Frame,
) -> u64 {
    let before = store.snapshot();
    let applied = before.interest(INTEREST).unwrap().applied_cursor.unwrap();
    let last = applied + BURST;
    peer.push_ready(|generation| {
        (applied + 1..=last)
            .map(|cursor| frame(generation, cursor))
            .collect()
    });
    until(store, move |s| {
        s.interest(INTEREST)
            .is_some_and(|i| i.applied_cursor == Some(last))
    })
    .await;
    store.snapshot().revision - before.revision
}

#[tokio::test]
async fn revisions_published_by_a_burst_of_ready_frames() {
    let peer = Arc::new(ScriptedPeer::default());
    let store = AkortStore::new(peer.clone(), scope());
    store.open_interest(InterestSpec {
        interest_id: INTEREST.into(),
        collection: Collection::Transcript,
        target: v1::Target {
            thread_id: Some(thread_id(0)),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    });
    store.start();
    until(&store, |s| interest_live(s, INTEREST)).await;

    let deltas = burst_revisions(&store, &peer, delta).await;
    assert_eq!(store.snapshot().transcript.len() as u64, BURST);
    let cursors = burst_revisions(&store, &peer, caught_up).await;
    assert_eq!(store.snapshot().transcript.len() as u64, BURST);
    store.close();

    println!("{BURST} ready frames | revisions published");
    println!("transcript deltas | {deltas}");
    println!("cursor only       | {cursors}");
    assert_eq!(
        (deltas, cursors),
        (BASE_DELTA_BURST_REVISIONS, BASE_CURSOR_BURST_REVISIONS)
    );
}
