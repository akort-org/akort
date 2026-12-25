use std::collections::BTreeMap;
use std::sync::Arc;

use crate::common::*;
use akort_client::shadow::atlas::*;
use akort_client::{
    AkortStore, BackendMode, Collection, ConnectionState, GrpcAuth, InterestPhase, InterestSpec,
    MemoryDeviceStorage, QueueEdit, ScenarioInput, StoreSnapshot, connect, connect_with_auth, v1,
};

fn live(snapshot: &StoreSnapshot, interest: &str) -> bool {
    snapshot
        .interest(interest)
        .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
}

fn queue_interest() -> InterestSpec {
    InterestSpec {
        interest_id: "queue-coordinator".into(),
        collection: Collection::Queue,
        target: v1::Target {
            thread_id: Some(THREAD_COORDINATOR.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    }
}

async fn started() -> (
    Arc<dyn akort_client::AkortClient>,
    akort_client::ShadowControls,
    AkortStore,
) {
    let connected = connect_with_auth(BackendMode::Shadow, Some(GrpcAuth::owner(DEVICE, "")))
        .await
        .unwrap();
    let controls = connected.shadow.clone().expect("shadow controls");
    let store = AkortStore::new(connected.client.clone(), scope());
    store.open_environment_interest();
    store.open_interest(queue_interest());
    store.open_interest(InterestSpec {
        interest_id: "tree-live".into(),
        collection: Collection::Agents,
        target: v1::Target {
            mission_id: Some(MISSION_LIVE.into()),
            entity_id: Some(AGENT_COORDINATOR.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 200,
    });
    store.start();
    until(&store, |s| {
        live(s, "environment") && live(s, "queue-coordinator") && live(s, "tree-live")
    })
    .await;
    (connected.client, controls, store)
}

/// Every acknowledgment is strictly increasing per `(interest_id, generation)`.
fn assert_ack_order(acks: &[v1::AckFrame]) {
    let mut last: BTreeMap<(String, u64), u64> = BTreeMap::new();
    for ack in acks {
        let key = (ack.interest_id.clone(), ack.generation);
        if let Some(prev) = last.get(&key) {
            assert!(ack.cursor > *prev, "ack regressed: {ack:?}");
        }
        last.insert(key, ack.cursor);
    }
}

#[tokio::test]
async fn store_projects_the_atlas_snapshot_and_live_deltas() {
    let (_client, controls, store) = started().await;
    let s = store.snapshot();
    assert_eq!(s.connection, ConnectionState::Live);
    assert_eq!(s.missions.len(), 4);
    assert_eq!(s.agents.len() as u64, LIVE_COURIER_AGENT_COUNT);
    let counts = s.missions[MISSION_LIVE].counts.unwrap();
    assert_eq!((counts.running, counts.waiting), (18, 6));
    let open = s.open_requests();
    assert_eq!(open.len(), 2);
    assert!(open[0].blocking);
    assert_eq!(s.queue_view(THREAD_COORDINATOR).len(), 2);
    assert_eq!(s.untriaged(NODE_MAP_VIEW).len(), 2);
    assert_eq!(s.prs.len(), 4);
    assert_eq!(s.pins_on(ACCOUNT_NORTH), 8);
    assert!(s.recovery_banner().is_none());

    store.set_draft(THREAD_COORDINATOR, COORDINATOR_DRAFT);
    let receipt = store
        .queue_message(THREAD_COORDINATOR, "Re-run the replay suite")
        .await
        .unwrap();
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    let s = until(&store, |s| {
        s.queue_view(THREAD_COORDINATOR)
            .iter()
            .filter(|q| !q.tentative)
            .count()
            == 3
            && s.pending.is_empty()
    })
    .await;
    assert_eq!(
        s.drafts[THREAD_COORDINATOR], COORDINATOR_DRAFT,
        "draft stays distinct from the queue"
    );

    let before = store.snapshot().revision;
    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    let s = until(&store, |s| {
        s.agents[AGENT_EVENTS].state == Some(v1::AgentState::Done as i32)
    })
    .await;
    assert!(s.revision > before);
    assert_eq!(s.waves[WAVE_03].finished_count, 5);

    within(store.flush_cursors()).await.unwrap();
    within(async {
        while controls.acks().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let acks = controls.acks();
    let s = store.snapshot();
    assert_ack_order(&acks);
    let applied = |id: &str| s.interest(id).unwrap().applied_cursor.unwrap();
    for ack in &acks {
        assert!(
            ack.cursor <= applied(&ack.interest_id),
            "ack never precedes application"
        );
    }
    store.close();
}

#[tokio::test]
async fn tentative_queue_edits_resolve_through_the_reducer() {
    let (_client, _controls, store) = started().await;
    let held = store
        .edit_queue("queue-001", QueueEdit::SetHeld(true))
        .await
        .unwrap();
    assert_eq!(phase(&held), v1::ReceiptPhase::Completed);
    let s = until(&store, |s| {
        s.queue.get("queue-001").is_some_and(|q| q.held) && s.pending.is_empty()
    })
    .await;
    assert!(s.queue_view(THREAD_COORDINATOR)[0].held);
    let removed = store
        .edit_queue("queue-002", QueueEdit::Remove)
        .await
        .unwrap();
    assert_eq!(phase(&removed), v1::ReceiptPhase::Completed);
    until(&store, |s| !s.queue.contains_key("queue-002")).await;
    let s = until(&store, |s| s.pending.is_empty()).await;
    assert_eq!(s.queue_view(THREAD_COORDINATOR).len(), 1);
    store.close();
}

#[tokio::test]
async fn lost_queue_reply_reconciles_to_exactly_one_item() {
    let (client, controls, store) = started().await;
    let storage = MemoryDeviceStorage::new();
    let detached = AkortStore::with_storage(client.clone(), scope(), Arc::new(storage.clone()));
    let staged = detached
        .stage(
            v1::StagePurpose::MessageBody,
            b"Check the offline banner".to_vec(),
        )
        .await
        .unwrap();
    inject(&controls, ScenarioInput::LoseNextReply).await;
    let request = v1::QueueRequest {
        meta: meta(
            v1::Target {
                thread_id: Some(THREAD_COORDINATOR.into()),
                ..target()
            },
            0,
        ),
        message_ref: Some(staged),
    };
    let receipt = detached
        .submit(akort_client::Command::Queue(request))
        .await
        .unwrap();
    assert_eq!(
        phase(&receipt),
        v1::ReceiptPhase::Completed,
        "reconciled by GetReceipt"
    );
    assert_eq!(
        controls.dispatch_count("queue"),
        1,
        "one dispatch, no resend"
    );
    assert!(
        storage.state(&scope()).intents.is_empty(),
        "outbox cleared after settlement"
    );
    until(&store, |s| s.queue_view(THREAD_COORDINATOR).len() == 3).await;
    store.close();
}

#[tokio::test]
async fn reconnect_resumes_each_interest_in_a_fresh_generation() {
    let (_client, controls, store) = started().await;
    let before = store
        .snapshot()
        .interest("queue-coordinator")
        .unwrap()
        .generation;
    inject(&controls, ScenarioInput::DisconnectClients).await;
    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: AGENT_EVENTS.into(),
        },
    )
    .await;
    let after = until(&store, move |s| {
        live(s, "environment")
            && s.interest("queue-coordinator")
                .is_some_and(|i| i.generation > before)
            && s.agents[AGENT_EVENTS].state == Some(v1::AgentState::Done as i32)
    })
    .await;
    assert_eq!(after.connection, ConnectionState::Live);
    assert_eq!(
        after.waves[WAVE_03].finished_count, 5,
        "missed delta replayed once"
    );
    let acks = controls.acks();
    assert_ack_order(&acks);
    store
        .queue_message(THREAD_COORDINATOR, "after reconnect")
        .await
        .unwrap();
    until(&store, |s| {
        s.queue_view(THREAD_COORDINATOR)
            .iter()
            .filter(|q| !q.tentative)
            .count()
            == 3
    })
    .await;

    store.reconnect_now();
    until(&store, |s| {
        live(s, "tree-live") && s.interest("tree-live").unwrap().generation >= 3
    })
    .await;
    assert!(controls.session_count() >= 1);
    store.close();
}

#[tokio::test]
async fn zero_count_batch_wins_over_a_delayed_attempt_page() {
    let (client, controls, store) = started().await;
    let leads = vec![AGENT_CLIENT.to_owned(), AGENT_QUALITY.to_owned()];
    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: leads.clone(),
        },
    )
    .await;
    let s = until(&store, |s| s.recovery_banner().is_some()).await;
    let banner = s.recovery_banner().unwrap();
    assert_eq!((banner.unresolved_count, banner.total_leads), (2, 2));

    let delayed = client
        .resume_all(v1::ResumeAllRequest {
            recovery_id: banner.recovery_id.clone(),
            lead_ids: vec![AGENT_CLIENT.into()],
            idempotency_key: akort_proto::new_request_id(),
        })
        .await
        .unwrap();
    assert_eq!(delayed.remaining_unresolved, 1);

    let response = store
        .resume_all(&banner.recovery_id, vec![AGENT_QUALITY.into()])
        .await
        .unwrap();
    assert_eq!(response.remaining_unresolved, 0);
    let rid = banner.recovery_id.clone();
    until(&store, move |s| {
        s.recovery_batches
            .get(&rid)
            .is_some_and(|b| b.unresolved_count == 0)
    })
    .await;
    assert!(store.snapshot().recovery_banner().is_none());

    store.merge_resume_outcomes(&delayed);
    let s = store.snapshot();
    assert!(
        s.recovery_banner().is_none(),
        "attempt snapshot never reopens a cleared batch"
    );
    assert_eq!(s.recovery_batches[&banner.recovery_id].unresolved_count, 0);
    let outcome = &s.recovery_outcomes[&(banner.recovery_id.clone(), AGENT_CLIENT.to_owned())];
    assert_eq!(
        outcome.status,
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed as i32)
    );
    store.close();
}

#[tokio::test]
async fn resume_all_pages_all_four_outcomes_and_retries_only_unresolved() {
    let (client, controls, store) = started().await;
    let leads = vec![
        AGENT_CLIENT.to_owned(),
        AGENT_EVENTS.to_owned(),
        "agent-sr-1".to_owned(),
    ];
    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: leads,
        },
    )
    .await;
    inject(
        &controls,
        ScenarioInput::LinkDown {
            agent_ids: vec![AGENT_EVENTS.into()],
        },
    )
    .await;
    let paused = store.pause_tree(MISSION_SEARCH).await.unwrap();
    assert_eq!(phase(&paused), v1::ReceiptPhase::Completed);
    let s = until(&store, |s| s.recovery_banner().is_some()).await;
    let rid = s.recovery_banner().unwrap().recovery_id;

    let request = v1::ResumeAllRequest {
        recovery_id: rid.clone(),
        lead_ids: vec![
            AGENT_CLIENT.into(),
            AGENT_EVENTS.into(),
            "agent-sr-1".into(),
            AGENT_PR_WATCH.into(),
        ],
        idempotency_key: akort_proto::new_request_id(),
    };
    inject(&controls, ScenarioInput::LoseNextReply).await;
    let first = store.resume_all_with(request.clone()).await.unwrap();
    assert_eq!(
        controls.dispatch_count("resume_all"),
        1,
        "lost reply replays the same key without dispatch"
    );
    assert_eq!(first.remaining_unresolved, 2);

    let mut statuses = Vec::new();
    let mut token = String::new();
    loop {
        let page = store
            .list_recovery_outcomes(v1::ListRecoveryOutcomesRequest {
                recovery_id: rid.clone(),
                idempotency_key: request.idempotency_key.clone(),
                page: Some(v1::PageRequest {
                    page_size: 1,
                    page_token: token,
                }),
            })
            .await
            .unwrap();
        assert_eq!(page.outcomes.len(), 1);
        statuses.extend(page.outcomes.iter().map(|o| {
            (
                o.lead_id.clone(),
                v1::RecoveryOutcomeStatus::try_from(o.status.unwrap()).unwrap(),
                o.error_class,
            )
        }));
        let info = page.page_info.unwrap();
        if !info.has_more {
            break;
        }
        token = info.next_page_token;
    }
    use v1::RecoveryOutcomeStatus::*;
    assert_eq!(
        statuses,
        [
            (AGENT_CLIENT.to_owned(), RecoveryOutcomeResumed, None),
            (
                AGENT_EVENTS.to_owned(),
                RecoveryOutcomeFailedRetryable,
                Some(v1::ErrorClass::TransientNetwork as i32)
            ),
            ("agent-sr-1".to_owned(), RecoveryOutcomeStillPaused, None),
            (AGENT_PR_WATCH.to_owned(), RecoveryOutcomeSkipped, None),
        ]
    );

    let mut changed = request.clone();
    changed.lead_ids.pop();
    assert!(matches!(
        client.resume_all(changed).await,
        Err(akort_client::ClientError::Conflict(_))
    ));

    let wait_rid = rid.clone();
    let s = until(&store, move |s| {
        s.recovery_batches
            .get(&wait_rid)
            .is_some_and(|b| b.unresolved_count == 2)
    })
    .await;
    assert_eq!(
        s.recovery_banner().unwrap().unresolved_count,
        2,
        "banner follows the confirmed batch"
    );

    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: vec![],
        },
    )
    .await;
    store.resume_tree(MISSION_SEARCH).await.unwrap();
    let retried = store.retry_unresolved(&rid).await.unwrap();
    assert_eq!(retried.len(), 1);
    assert_eq!(
        retried[0].outcomes.len(),
        2,
        "only unresolved leads, under a fresh key"
    );
    let wait_rid = rid.clone();
    until(&store, move |s| {
        s.recovery_batches
            .get(&wait_rid)
            .is_some_and(|b| b.unresolved_count == 0)
    })
    .await;
    assert!(store.snapshot().recovery_banner().is_none());
    store.close();
}

#[tokio::test]
async fn dismissing_the_banner_keeps_the_batch() {
    let (_client, controls, store) = started().await;
    inject(
        &controls,
        ScenarioInput::LinkUp {
            recovery_paused: vec![AGENT_CLIENT.into()],
        },
    )
    .await;
    let s = until(&store, |s| s.recovery_banner().is_some()).await;
    let rid = s.recovery_banner().unwrap().recovery_id;
    store.dismiss_recovery(&rid);
    let s = store.snapshot();
    assert!(s.recovery_banner().is_none());
    assert_eq!(s.recovery_batches[&rid].unresolved_count, 1);
    store.close();
}

#[test]
fn handles_are_shareable_across_ui_threads() {
    fn shareable<T: Send + Sync + 'static>() {}
    shareable::<AkortStore>();
    shareable::<StoreSnapshot>();
    shareable::<akort_client::ShadowControls>();
    shareable::<akort_client::GrpcTransport>();
}

#[tokio::test]
async fn starting_twice_keeps_one_stream() {
    let (_client, controls, store) = started().await;
    store.start();
    store
        .queue_message(THREAD_COORDINATOR, "one stream")
        .await
        .unwrap();
    until(&store, |s| {
        s.queue_view(THREAD_COORDINATOR)
            .iter()
            .filter(|q| !q.tentative)
            .count()
            == 3
    })
    .await;
    assert_eq!(controls.session_count(), 1);
    store.close();
}

#[tokio::test]
async fn grpc_mode_never_falls_back_to_shadow() {
    let connected = connect(BackendMode::Grpc {
        endpoint: "grpc://127.0.0.1:1".into(),
    })
    .await
    .unwrap();
    assert!(connected.shadow.is_none());
    let error = connected
        .client
        .list_missions(v1::ListMissionsRequest::default())
        .await
        .unwrap_err();
    assert!(
        error.is_transport(),
        "a down daemon is a transport error, not a Shadow session: {error:?}"
    );
    assert_eq!(BackendMode::parse("shadow").unwrap(), BackendMode::Shadow);
    assert!(BackendMode::parse("http://x").is_err());
}

#[tokio::test]
async fn store_fetches_new_collections_and_projects_read_helpers() {
    let (_client, _controls, store) = started().await;
    let s = store.snapshot();
    assert!(!s.plan_edges.is_empty(), "plan_edges loaded");
    assert!(!s.quotas.is_empty(), "quotas loaded");
    assert!(!s.harnesses.is_empty(), "harnesses loaded");
    assert!(!s.models.is_empty(), "models loaded");
    assert!(!s.pools.is_empty(), "pools loaded");
    assert!(!s.connection_routes.is_empty(), "connection_routes loaded");

    let route_state = s.agent_route_state(AGENT_MAP_VIEW);
    assert!(route_state.pin.is_some());
    assert!(route_state.account.is_some());

    let routes = s.environment_routes(ENV_LOCAL);
    assert!(!routes.is_empty());
    assert!(s.preferred_route(ENV_LOCAL).is_some());

    let req = s.open_requests()[0];
    let src = s.needs_you_source(req);
    assert!(src.mission_id.is_some());
    assert!(src.agent_title.is_some());
    store.close();
}

#[tokio::test]
async fn edit_queue_replace_and_move_before_roundtrip() {
    let (_client, _controls, store) = started().await;
    let replaced = store
        .edit_queue(
            "queue-001",
            QueueEdit::Replace("Updated prompt text".into()),
        )
        .await
        .unwrap();
    assert_eq!(phase(&replaced), v1::ReceiptPhase::Completed);

    let moved = store
        .edit_queue("queue-002", QueueEdit::MoveBefore(Some("queue-001".into())))
        .await
        .unwrap();
    assert_eq!(phase(&moved), v1::ReceiptPhase::Completed);

    let s = until(&store, |s| {
        let view = s.queue_view(THREAD_COORDINATOR);
        view.len() == 2 && view[0].item_id == "queue-002" && s.pending.is_empty()
    })
    .await;
    assert_eq!(s.queue_view(THREAD_COORDINATOR)[1].item_id, "queue-001");
    store.close();
}

#[tokio::test]
async fn pause_and_resume_tree_use_current_mission_revision() {
    use akort_client::{DeviceScope, DeviceStorage, LocalBatch, LocalState, PendingIntent, Rpc};
    use parking_lot::Mutex;
    use prost::Message;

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

    let connected = connect_with_auth(BackendMode::Shadow, Some(GrpcAuth::owner(DEVICE, "")))
        .await
        .unwrap();
    let storage = RecordingStorage::default();
    let store = AkortStore::with_storage(connected.client, scope(), Arc::new(storage.clone()));
    store.open_environment_interest();
    store.start();
    let s = until(&store, |s| live(s, "environment")).await;

    let rev_before_pause = s.missions[MISSION_SEARCH].r#ref.as_ref().unwrap().revision;
    assert!(rev_before_pause > 0);
    let pause_receipt = store.pause_tree(MISSION_SEARCH).await.unwrap();
    assert_eq!(phase(&pause_receipt), v1::ReceiptPhase::Completed);

    let s = until(&store, move |s| {
        s.missions[MISSION_SEARCH].r#ref.as_ref().unwrap().revision > rev_before_pause
    })
    .await;
    let rev_before_resume = s.missions[MISSION_SEARCH].r#ref.as_ref().unwrap().revision;
    let resume_receipt = store.resume_tree(MISSION_SEARCH).await.unwrap();
    assert_eq!(phase(&resume_receipt), v1::ReceiptPhase::Completed);

    let recorded = storage.intents.lock().clone();
    let pause_intent = recorded
        .iter()
        .find(|i| i.method == "pause_tree")
        .expect("pause_tree intent");
    let pause_req = v1::PauseTreeRequest::decode(pause_intent.payload.as_slice()).unwrap();
    assert_eq!(pause_req.meta.unwrap().expected_revision, rev_before_pause);

    let resume_intent = recorded
        .iter()
        .find(|i| i.method == "resume_tree")
        .expect("resume_tree intent");
    let resume_req = v1::ResumeTreeRequest::decode(resume_intent.payload.as_slice()).unwrap();
    assert_eq!(
        resume_req.meta.unwrap().expected_revision,
        rev_before_resume
    );
    store.close();
}

#[tokio::test]
async fn store_fetches_and_caches_the_mission_roi_summary() {
    let (_client, _controls, store) = started().await;
    assert!(store.snapshot().roi_summaries.is_empty());
    let summary = store.mission_roi_summary(MISSION_LIVE).await.unwrap();
    assert_eq!(summary.observed_cost_micros, 8_420_000);
    let cached = store.snapshot().roi_summaries[MISSION_LIVE].clone();
    assert_eq!(cached, summary);
    assert!(
        store.mission_roi_summary("").await.is_err(),
        "an empty mission id is rejected and nothing is cached for it"
    );
    assert_eq!(store.snapshot().roi_summaries.len(), 1);
    store.close();
}

mod wave4 {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use akort_client::shadow::atlas::*;
    use akort_client::{
        AkortClient, AkortStore, ArtifactStream, ClientError, Collection, Command, ConnectionState,
        DeviceScope, DeviceStorage, Inbound, InterestPhase, InterestSpec, LocalBatch, LocalState,
        MemoryDeviceStorage, PendingIntent, Rpc, ShadowBackend, StoreSnapshot, v1,
    };
    use parking_lot::Mutex;
    use prost::Message;
    use tokio::sync::{mpsc, oneshot, watch};
    use tokio_stream::StreamExt;
    use tokio_stream::wrappers::ReceiverStream;

    use crate::common::{DEVICE, phase, scope, target, until, within};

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
                responses: Mutex::new(MockResponses::default()),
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

    fn ref_of(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
        Some(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            revision,
            environment_id: String::new(),
        })
    }

    fn digest() -> String {
        "a".repeat(64)
    }

    fn thread_target() -> v1::Target {
        v1::Target {
            thread_id: Some(THREAD_COORDINATOR.into()),
            ..target()
        }
    }

    fn account_source(id: &str, generation: u64, priority: u32) -> v1::AccountSource {
        v1::AccountSource {
            r#ref: ref_of("account_source", id, generation),
            kind: Some(v1::AccountSourceKind::Custom as i32),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            harness_key: "claude".into(),
            label: format!("source {id}"),
            priority,
            enabled: true,
            base_url: Some("https://api.example.com".into()),
            upstream_identity: format!("upstream-{id}"),
            generation,
            ..Default::default()
        }
    }

    fn model_policy(role: &str, model: &str) -> v1::ModelApprovalPolicy {
        v1::ModelApprovalPolicy {
            role_key: role.into(),
            model_key: model.into(),
            require_owner_approval: true,
            policy_revision: 1,
            ..Default::default()
        }
    }

    fn model_binding() -> v1::ModelApprovalBinding {
        v1::ModelApprovalBinding {
            role_key: "reviewer".into(),
            route_spec: "route-a".into(),
            selected_model: "gpt-5".into(),
            reasoning_effort: "high".into(),
            account_id: ACCOUNT_NORTH.into(),
            account_generation: 1,
            policy_revision: 1,
        }
    }

    fn tab_binding(id: &str, mission_id: &str) -> v1::BrowserTabBinding {
        v1::BrowserTabBinding {
            r#ref: ref_of("tab_binding", id, 1),
            actor_id: "actor".into(),
            mission_id: mission_id.into(),
            origin: "https://example.test".into(),
            attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
            ..Default::default()
        }
    }

    fn grant(id: &str, thread_id: &str, grantee_id: &str) -> v1::ThreadReadGrant {
        v1::ThreadReadGrant {
            r#ref: ref_of("thread_read_grant", id, 1),
            thread_id: thread_id.into(),
            grantee_id: grantee_id.into(),
            granted_by: "principal-owner".into(),
            grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
            ..Default::default()
        }
    }

    fn manifest(id: &str) -> v1::ImportManifest {
        v1::ImportManifest {
            r#ref: ref_of("imports", id, 1),
            source_ref: ref_of("imports", "src-1", 1),
            status: Some(v1::ImportStatus::Previewed as i32),
            item_count: 2,
            ..Default::default()
        }
    }

    fn import_item(id: &str, manifest_id: &str) -> v1::ImportItem {
        v1::ImportItem {
            r#ref: ref_of("import_item", id, 1),
            manifest_id: manifest_id.into(),
            source_path: format!("/tmp/{id}"),
            disposition: Some(v1::ImportItemDisposition::New as i32),
            ..Default::default()
        }
    }

    fn guide_entry(id: &str, pr_id: &str, ordinal: u64) -> v1::GuideEntry {
        v1::GuideEntry {
            r#ref: ref_of("guide_entry", id, 1),
            pr_id: pr_id.into(),
            ordinal,
            title: "Witness".into(),
            summary: "Review entry".into(),
            ..Default::default()
        }
    }

    fn design_artifact(node_id: &str, id: &str, revision: u64) -> v1::DesignArtifact {
        v1::DesignArtifact {
            r#ref: ref_of("design_artifact", id, revision),
            plan_id: "plan-1".into(),
            node_id: node_id.into(),
            source: Some(v1::design_artifact::Source::Path(
                "ui/flow.akort.design.json".into(),
            )),
            content_digest: digest(),
            revision,
        }
    }

    fn design_gate(node_id: &str, artifact: &v1::DesignArtifact) -> v1::DesignGate {
        v1::DesignGate {
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.into(),
                node_id: Some(node_id.into()),
                entity_id: Some(node_id.into()),
                ..Default::default()
            }),
            state: Some(v1::DesignGateState::Pending as i32),
            artifact: Some(artifact.clone()),
            ..Default::default()
        }
    }

    fn update_status() -> v1::UpdateStatus {
        v1::UpdateStatus {
            current_version: "1.0.0".into(),
            current_source_sha: "a".repeat(40),
            phase: Some(v1::UpdatePhase::Available as i32),
            policy: Some(v1::UpdatePolicy {
                auto_check: true,
                auto_stage: false,
                channel: Some(v1::UpdateChannel::Stable as i32),
                drain_grace_secs: 30,
                manifest_url: None,
            }),
            available: Some(v1::UpdateCandidate {
                version: "1.1.0".into(),
                source_sha: "b".repeat(40),
                min_schema_version: 1,
                target: "desktop".into(),
                sha256: digest(),
                size_bytes: 10,
                changelog: "notes".into(),
                url: "https://updates.example.com/1.1.0".into(),
            }),
            ..Default::default()
        }
    }

    fn attachment(id: &str) -> v1::Attachment {
        v1::Attachment {
            id: id.into(),
            media_type: "image/png".into(),
            byte_size: 10,
            sha256: digest(),
            artifact: ref_of("artifact", id, 1),
            ..Default::default()
        }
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
            list_projects(ListProjectsRequest) -> ListProjectsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse; list_waves(ListWavesRequest) -> ListWavesResponse;
            list_queue(ListQueueRequest) -> ListQueueResponse; list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse;
            list_requests(ListRequestsRequest) -> ListRequestsResponse; list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse;
            get_receipt(ReceiptQuery) -> ReceiptLookup; create_project(CreateProjectRequest) -> Receipt; create_mission(CreateMissionRequest) -> Receipt;
            archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt; queue(QueueRequest) -> Receipt; edit_queue(EditQueueRequest) -> Receipt;
            steer(SteerRequest) -> Receipt; update_stage(UpdateStageRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt; ask_parent(AskParentRequest) -> Receipt;
            escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt; list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse;
            list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse; list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse;
            list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
            stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt;
            pause_tree(PauseTreeRequest) -> Receipt; resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt;
            list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
            list_nodes(ListNodesRequest) -> ListNodesResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse; list_delta(ListDeltaRequest) -> ListDeltaResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse;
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
            discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
            update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt;
            list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse; list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse;
            list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse; begin_pairing(BeginPairingRequest) -> Receipt;
            pair_device(PairDeviceRequest) -> Receipt; revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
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
            send_with_attachments(SendWithAttachmentsRequest);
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
                let stream = tokio_stream::iter(
                    chunks.into_iter().map(Ok::<v1::ArtifactChunk, ClientError>),
                );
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

    #[tokio::test]
    async fn wave4_hydration_populates_all_collections() {
        let (client, state) = mock_with_state();
        {
            let mut r = state.responses.lock();
            r.list_account_sources = Some(Ok(v1::ListAccountSourcesResponse {
                rows: vec![account_source("src-1", 1, 0), account_source("src-2", 1, 1)],
                ..Default::default()
            }));
            r.list_imports = Some(Ok(v1::ListImportsResponse {
                rows: vec![manifest("imp-1")],
                ..Default::default()
            }));
            r.list_thread_read_grants = Some(Ok(v1::ListThreadReadGrantsResponse {
                rows: vec![grant("g-1", THREAD_COORDINATOR, "agent-a")],
                ..Default::default()
            }));
            r.get_update_status = Some(Ok(update_status()));
            r.list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
                rows: vec![tab_binding("tab-1", MISSION_LIVE)],
                ..Default::default()
            }));
        }

        let store = started(client).await;
        let s = store.snapshot();
        assert_eq!(s.account_sources.len(), 2);
        assert_eq!(
            s.account_sources_for_harness("claude")
                .iter()
                .map(|source| source.r#ref.as_ref().unwrap().id.as_str())
                .collect::<Vec<_>>(),
            ["src-1", "src-2"]
        );
        assert_eq!(s.import_manifests.len(), 1);
        assert_eq!(s.import_manifests["imp-1"].item_count, 2);
        assert_eq!(s.thread_read_grants.len(), 1);
        assert_eq!(
            s.active_thread_read_grants(THREAD_COORDINATOR)
                .first()
                .unwrap()
                .grantee_id,
            "agent-a"
        );
        let status = s.update_status().expect("update status hydrated");
        assert_eq!(status.current_version, "1.0.0");
        assert_eq!(s.update_phase(), Some(v1::UpdatePhase::Available));
        assert!(s.has_available_update());
        assert!(!s.has_staged_update());
        assert_eq!(s.tab_bindings.len(), 1);
        assert_eq!(s.tab_bindings_for_mission(MISSION_LIVE).len(), 1);
        assert_eq!(s.rejected_malformed_events, 0);
        for method in [
            "list_account_sources",
            "list_imports",
            "list_thread_read_grants",
            "get_update_status",
            "list_tab_bindings",
        ] {
            assert_eq!(state.call_count(method), 1, "{method}");
        }
        store.close();
    }

    #[tokio::test]
    async fn wave4_hydration_treats_incompatible_protocol_as_absent() {
        let (client, state) = mock_with_state();
        let incompatible = || ClientError::IncompatibleProtocol("not served".into());
        {
            let mut r = state.responses.lock();
            r.list_account_sources = Some(Err(incompatible()));
            r.list_imports = Some(Err(incompatible()));
            r.list_thread_read_grants = Some(Err(incompatible()));
            r.get_update_status = Some(Err(incompatible()));
            r.list_tab_bindings = Some(Err(incompatible()));
        }

        let store = started(client).await;
        let s = store.snapshot();
        assert_eq!(s.connection, ConnectionState::Live);
        assert!(s.account_sources.is_empty());
        assert!(s.import_manifests.is_empty());
        assert!(s.thread_read_grants.is_empty());
        assert!(s.update_status.is_none());
        assert!(s.tab_bindings.is_empty());
        assert_eq!(s.rejected_malformed_events, 0);
        store.close();
    }

    #[tokio::test]
    async fn wave4_hydration_rebases_on_real_errors() {
        for error in [
            ClientError::Transport("offline".into()),
            ClientError::NotFound("gone".into()),
        ] {
            let (client, state) = mock_with_state();
            state.responses.lock().list_imports = Some(Err(error.clone()));
            state.silent_resubscribe.store(true, Ordering::SeqCst);
            let store = AkortStore::new(client, scope());
            store.open_environment_interest();
            store.start();
            state.wait_for_subscribes(2).await;
            let subs = state.subscribes.lock().clone();
            assert_eq!(subs.len(), 2, "{error:?}");
            assert_eq!(subs[1].generation, subs[0].generation + 1, "{error:?}");
            let s = store.snapshot();
            assert!(!live(&s, "environment"), "must not silently succeed");
            assert_eq!(s.connection, ConnectionState::Live);
            assert_eq!(state.call_count("list_imports"), 1);
            store.close();
        }
    }

    #[tokio::test]
    async fn wave4_hydration_rejects_malformed_and_oversized_rows() {
        let (client, state) = mock_with_state();
        let mut bad_source = account_source("bad", 1, 0);
        bad_source.harness_key = "nope".into();
        let mut oversized_manifest = manifest("huge");
        oversized_manifest.source_ref = ref_of("imports", &"s".repeat(1200), 1);
        let bad_grant = v1::ThreadReadGrant {
            r#ref: ref_of("thread_read_grant", "bad-grant", 1),
            thread_id: String::new(),
            grantee_id: "agent-a".into(),
            grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
            ..Default::default()
        };
        let mut bad_binding = tab_binding("bad-tab", MISSION_LIVE);
        bad_binding.attachment = None;
        let mut oversized_status = update_status();
        oversized_status.last_error = Some("e".repeat(20_000));
        {
            let mut r = state.responses.lock();
            r.list_account_sources = Some(Ok(v1::ListAccountSourcesResponse {
                rows: vec![account_source("src-ok", 1, 0), bad_source],
                ..Default::default()
            }));
            r.list_imports = Some(Ok(v1::ListImportsResponse {
                rows: vec![manifest("imp-ok"), oversized_manifest],
                ..Default::default()
            }));
            r.list_thread_read_grants = Some(Ok(v1::ListThreadReadGrantsResponse {
                rows: vec![grant("g-ok", THREAD_COORDINATOR, "agent-a"), bad_grant],
                ..Default::default()
            }));
            r.get_update_status = Some(Ok(oversized_status));
            r.list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
                rows: vec![tab_binding("tab-ok", MISSION_LIVE), bad_binding],
                ..Default::default()
            }));
        }

        let store = started(client).await;
        let s = store.snapshot();
        assert_eq!(s.rejected_malformed_events, 5);
        assert_eq!(
            s.account_sources
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["src-ok"]
        );
        assert_eq!(
            s.import_manifests
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["imp-ok"]
        );
        assert_eq!(
            s.thread_read_grants
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["g-ok"]
        );
        assert_eq!(
            s.tab_bindings
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["tab-ok"]
        );
        assert!(s.update_status.is_none());
        store.close();
    }

    #[tokio::test]
    async fn wave4_account_sources_reads_and_commands_round_trip() {
        let (client, state) = mock_with_state();
        state.responses.lock().list_account_sources = Some(Ok(v1::ListAccountSourcesResponse {
            rows: vec![account_source("src-1", 1, 1), account_source("src-2", 1, 0)],
            accounts_root: Some("/srv/akort/accounts".into()),
            ..Default::default()
        }));
        let store = AkortStore::new(client, scope());
        assert_eq!(store.snapshot().accounts_root, None);

        let listed = store.refresh_account_sources().await.unwrap();
        assert_eq!(listed.rows.len(), 2);
        assert!(listed.complete);
        assert_eq!(listed.next_page_token, None);
        let s = store.snapshot();
        assert_eq!(s.accounts_root.as_deref(), Some("/srv/akort/accounts"));
        assert_eq!(s.account_sources.len(), 2);
        let order: Vec<&str> = s
            .account_sources_for_harness("claude")
            .iter()
            .map(|source| source.r#ref.as_ref().unwrap().id.as_str())
            .collect();
        assert_eq!(order, ["src-2", "src-1"]);
        let request: v1::ListAccountSourcesRequest = last_decoded(&state, "list_account_sources");
        assert_eq!(
            request.window.unwrap().target.unwrap().environment_id,
            ENV_LOCAL
        );

        state.responses.lock().list_account_sources = Some(Ok(v1::ListAccountSourcesResponse {
            rows: vec![account_source("src-2", 1, 0)],
            ..Default::default()
        }));
        store.refresh_account_sources().await.unwrap();
        assert_eq!(
            store
                .snapshot()
                .account_sources
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["src-2"]
        );
        let root = &store.snapshot().accounts_root;
        assert_eq!(*root, None, "a host that reports no folder shows none");

        let added = account_source("src-3", 1, 2);
        done(store.add_account_source(added.clone())).await;
        let request: v1::AddAccountSourceRequest = last_decoded(&state, "add_account_source");
        assert_eq!(request.source.unwrap(), added);
        let meta = request.meta.unwrap();
        assert_eq!(meta.device_id, DEVICE);
        assert_eq!(meta.target.unwrap().environment_id, ENV_LOCAL);

        let mut updated = account_source("src-3", 2, 1);
        updated.label = "renamed".into();
        done(store.update_account_source(updated.clone())).await;
        let request: v1::UpdateAccountSourceRequest = last_decoded(&state, "update_account_source");
        assert_eq!(request.source.unwrap(), updated);

        done(store.remove_account_source("src-3")).await;
        let request: v1::RemoveAccountSourceRequest = last_decoded(&state, "remove_account_source");
        assert_eq!(request.source_id, "src-3");

        done(store.reorder_account_sources("claude", vec!["src-2".into(), "src-1".into()])).await;
        let request: v1::ReorderAccountSourcesRequest =
            last_decoded(&state, "reorder_account_sources");
        assert_eq!(request.harness_key, "claude");
        assert_eq!(request.source_ids, ["src-2", "src-1"]);
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn wave4_needs_you_grants_and_policy_round_trip() {
        let (client, state) = mock_with_state();
        let policy = model_policy("reviewer", MODEL_GPT5);
        state.responses.lock().get_model_approval_policy = Some(Ok(policy.clone()));
        state.responses.lock().list_thread_read_grants =
            Some(Ok(v1::ListThreadReadGrantsResponse {
                rows: vec![
                    grant("g-1", THREAD_COORDINATOR, "agent-a"),
                    grant("g-2", THREAD_COORDINATOR, "agent-b"),
                ],
                ..Default::default()
            }));
        let store = AkortStore::new(client, scope());

        let fetched = store
            .model_approval_policy("reviewer", MODEL_GPT5)
            .await
            .unwrap();
        assert_eq!(fetched, policy);
        let request: v1::GetModelApprovalPolicyRequest =
            last_decoded(&state, "get_model_approval_policy");
        assert_eq!(
            (request.role_key.as_str(), request.model_key.as_str()),
            ("reviewer", MODEL_GPT5)
        );
        let s = store.snapshot();
        assert_eq!(
            s.model_approval_policies[&("reviewer".into(), MODEL_GPT5.into())],
            policy
        );

        let new_policy = v1::ModelApprovalPolicy {
            role_key: "builder".into(),
            model_key: MODEL_GPT5.into(),
            policy_revision: 2,
            ..Default::default()
        };
        done(store.set_model_approval_policy(new_policy.clone())).await;
        let request: v1::SetModelApprovalPolicyRequest =
            last_decoded(&state, "set_model_approval_policy");
        assert_eq!(request.meta.unwrap().expected_revision, 2);
        assert_eq!(request.policy.unwrap(), new_policy);

        let binding = model_binding();
        done(store.approve_model("req-1", binding.clone())).await;
        let request: v1::ApproveModelRequest = last_decoded(&state, "approve_model");
        assert_eq!(request.request_id, "req-1");
        assert_eq!(request.binding.unwrap(), binding);
        assert_eq!(
            request.meta.unwrap().target.unwrap().entity_id.as_deref(),
            Some("req-1")
        );

        done(store.deny_model("req-1")).await;
        let request: v1::DenyModelRequest = last_decoded(&state, "deny_model");
        assert_eq!(request.request_id, "req-1");

        done(store.answer_browser_origin_approval("req-2", v1::ApprovalDecision::AllowOnce)).await;
        let request: v1::AnswerRequestRequest = last_decoded(&state, "answer_request");
        assert_eq!(request.request_id, "req-2");
        assert_eq!(
            request.answer.unwrap().answer,
            Some(v1::request_answer::Answer::Approval(
                v1::ApprovalDecision::AllowOnce as i32
            ))
        );

        done(store.create_thread_read_grant(
            THREAD_COORDINATOR,
            "agent-a",
            v1::ThreadReadGranteeKind::Agent,
        ))
        .await;
        let request: v1::CreateThreadReadGrantRequest =
            last_decoded(&state, "create_thread_read_grant");
        assert_eq!(request.thread_id, THREAD_COORDINATOR);
        assert_eq!(request.grantee_id, "agent-a");
        assert_eq!(
            request.grantee_kind,
            Some(v1::ThreadReadGranteeKind::Agent as i32)
        );
        let meta = request.meta.unwrap();
        assert_eq!(
            meta.target.unwrap().thread_id.as_deref(),
            Some(THREAD_COORDINATOR)
        );

        done(store.revoke_thread_read_grant("g-1")).await;
        let request: v1::RevokeThreadReadGrantRequest =
            last_decoded(&state, "revoke_thread_read_grant");
        assert_eq!(request.grant_id, "g-1");

        let listed = store.refresh_thread_read_grants().await.unwrap();
        assert_eq!(listed.rows.len(), 2);
        assert!(listed.complete);
        assert_eq!(listed.next_page_token, None);
        let s = store.snapshot();
        assert_eq!(s.thread_read_grants.len(), 2);
        assert_eq!(s.active_thread_read_grants(THREAD_COORDINATOR).len(), 2);
        assert_eq!(s.thread_read_grants_for_grantee("agent-b").len(), 1);
        assert!(s.pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn wave4_lane_inspection_without_adoption_evicts_the_cached_adopter() {
        let (client, state) = mock_with_state();
        let adoption = v1::PlanAdoption {
            node_id: NODE_MAP_VIEW.into(),
            agent_id: AGENT_MAP_VIEW.into(),
            adopted_at_sha: "b".repeat(40),
            ..Default::default()
        };
        let inspect = |adoption: Option<v1::PlanAdoption>| {
            state.responses.lock().lane_inspect = Some(Ok(v1::LaneInspection {
                target: Some(target()),
                adoption,
                ..Default::default()
            }));
        };
        let store = AkortStore::new(client, scope());

        inspect(Some(adoption.clone()));
        store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
        assert_eq!(
            store.snapshot().plan_adoption(NODE_MAP_VIEW),
            Some(&adoption)
        );

        inspect(None);
        store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
        let s = store.snapshot();
        assert_eq!(s.plan_adoption(NODE_MAP_VIEW), None);
        assert!(s.plan_adoptions.is_empty());
        assert!(s.adoptions_for_agent(AGENT_MAP_VIEW).is_empty());

        let readopted = v1::PlanAdoption {
            agent_id: AGENT_LOCATION_STREAM.into(),
            ..adoption
        };
        inspect(Some(readopted.clone()));
        store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
        assert_eq!(
            store.snapshot().live_plan_adoptions(),
            vec![&readopted],
            "a later adoption is cached again"
        );
        store.close();
    }

    #[tokio::test]
    async fn wave4_adopt_plan_tree_and_design_round_trip() {
        let (client, state) = mock_with_state();
        let artifact = design_artifact(NODE_MAP_VIEW, "art-1", 2);
        let gate = design_gate(NODE_MAP_VIEW, &artifact);
        let lane_gate = v1::LaneGate {
            target: Some(target()),
            eligible: true,
            head_sha: "a".repeat(40),
            blocker_count: 0,
            ..Default::default()
        };
        let adoption = v1::PlanAdoption {
            node_id: NODE_MAP_VIEW.into(),
            agent_id: AGENT_MAP_VIEW.into(),
            adopted_at_sha: "b".repeat(40),
            ..Default::default()
        };
        {
            let mut r = state.responses.lock();
            r.lane_inspect = Some(Ok(v1::LaneInspection {
                target: Some(target()),
                gate: Some(lane_gate.clone()),
                adoption: Some(adoption.clone()),
                ..Default::default()
            }));
            r.get_design_gate = Some(Ok(gate.clone()));
        }
        let store = AkortStore::new(client, scope());

        let inspection = store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
        assert_eq!(inspection.gate.unwrap(), lane_gate);
        let s = store.snapshot();
        assert_eq!(s.lane_gates[&NODE_MAP_VIEW.to_owned()], lane_gate);
        assert_eq!(s.plan_adoption(NODE_MAP_VIEW), Some(&adoption));
        assert_eq!(s.adoptions_for_agent(AGENT_MAP_VIEW), vec![&adoption]);
        let request: v1::Target = last_decoded(&state, "lane_inspect");
        assert_eq!(request.node_id.as_deref(), Some(NODE_MAP_VIEW));

        done(store.adopt_agent(NODE_POSITION_EVENT, AGENT_LOCATION_STREAM)).await;
        let request: v1::AdoptAgentRequest = last_decoded(&state, "adopt_agent");
        assert_eq!(request.agent_id, AGENT_LOCATION_STREAM);
        assert_eq!(
            request.meta.unwrap().target.unwrap().node_id.as_deref(),
            Some(NODE_POSITION_EVENT)
        );

        done(store.update_scope(
            AGENT_LOCATION_STREAM,
            MISSION_LIVE,
            3,
            v1::LeadScopePatch {
                objective: Some("Ship the map".into()),
                ..Default::default()
            },
        ))
        .await;
        let request: v1::UpdateScopeRequest = last_decoded(&state, "update_scope");
        assert_eq!(request.expected_revision, 3);
        assert_eq!(
            request.patch.unwrap().objective.as_deref(),
            Some("Ship the map")
        );
        let meta = request.meta.unwrap();
        assert_eq!(meta.expected_revision, 3);
        let scope_target = meta.target.unwrap();
        assert_eq!(
            scope_target.entity_id.as_deref(),
            Some(AGENT_LOCATION_STREAM)
        );
        assert_eq!(scope_target.mission_id.as_deref(), Some(MISSION_LIVE));

        done(store.open_wave(
            AGENT_LOCATION_STREAM,
            "wave-new",
            Some(v1::WaveRule::All),
            Some(2),
            Some(v1::WaveFailurePolicy::FailFast),
        ))
        .await;
        let request: v1::OpenWaveRequest = last_decoded(&state, "open_wave");
        assert_eq!(request.wave_id, "wave-new");
        assert_eq!(request.parent_id, AGENT_LOCATION_STREAM);
        assert_eq!(request.rule, Some(v1::WaveRule::All as i32));
        assert_eq!(request.expected_count, Some(2));
        assert_eq!(
            request.failure_policy,
            Some(v1::WaveFailurePolicy::FailFast as i32)
        );

        done(store.seal_wave("wave-new", 4)).await;
        let request: v1::SealWaveRequest = last_decoded(&state, "seal_wave");
        assert_eq!(request.wave_id, "wave-new");
        assert_eq!(request.expected_generation, 4);
        assert_eq!(
            request.meta.unwrap().target.unwrap().entity_id.as_deref(),
            Some("wave-new")
        );

        done(store.notify_watcher_parent(
            "watch-1",
            2,
            "trigger-a",
            "idem-1",
            ref_of("landing_stage", "stage-1", 1),
        ))
        .await;
        let request: v1::NotifyWatcherParentRequest = last_decoded(&state, "notify_watcher_parent");
        assert_eq!(request.watcher_id, "watch-1");
        assert_eq!(request.watcher_generation, 2);
        assert_eq!(request.trigger_key, "trigger-a");
        assert_eq!(request.notification_idempotency_key, "idem-1");
        assert_eq!(request.result_ref.unwrap().id, "stage-1");

        done(store.declare_resource("gpu", 3)).await;
        let request: v1::DeclareResourceRequest = last_decoded(&state, "declare_resource");
        assert_eq!(request.resource_key, "gpu");
        assert_eq!(request.capacity, 3);

        let attestation = v1::LaneAttestation {
            head_sha: "b".repeat(40),
            diffstat: "1 file changed".into(),
            tests_passed: 12,
            tests_failed: 0,
            ..Default::default()
        };
        done(store.mark_done_with_attestation(NODE_MAP_VIEW, attestation.clone())).await;
        let request: v1::MarkDoneRequest = last_decoded(&state, "mark_done");
        assert_eq!(request.attestation.unwrap(), attestation);
        assert_eq!(
            request.meta.unwrap().target.unwrap().node_id.as_deref(),
            Some(NODE_MAP_VIEW)
        );

        done(store.attach_design_path(NODE_MAP_VIEW, "ui/flow.akort.design.json", &digest())).await;
        let request: v1::AttachDesignRequest = last_decoded(&state, "attach_design");
        assert_eq!(
            request.source,
            Some(v1::attach_design_request::Source::Path(
                "ui/flow.akort.design.json".into()
            ))
        );
        assert_eq!(request.content_digest, digest());
        let meta = request.meta.unwrap();
        assert_eq!(
            meta.target.as_ref().unwrap().node_id.as_deref(),
            Some(NODE_MAP_VIEW)
        );
        assert_eq!(
            meta.target.unwrap().entity_id.as_deref(),
            Some(NODE_MAP_VIEW)
        );

        done(store.attach_design_external(NODE_MAP_VIEW, ".figma/flow", &digest())).await;
        let request: v1::AttachDesignRequest = last_decoded(&state, "attach_design");
        assert_eq!(
            request.source,
            Some(v1::attach_design_request::Source::ExternalRef(
                ".figma/flow".into()
            ))
        );
        assert_eq!(state.call_count("attach_design"), 2);

        let fetched = store.design_gate(NODE_MAP_VIEW).await.unwrap();
        assert_eq!(fetched, gate);
        let s = store.snapshot();
        assert_eq!(s.design_gate(NODE_MAP_VIEW), Some(&gate));
        assert_eq!(s.design_artifact("art-1"), Some(&artifact));
        assert_eq!(s.design_artifacts_for_node(NODE_MAP_VIEW), vec![&artifact]);
        assert!(
            matches!(
                s.design_artifact("art-1").unwrap().source,
                Some(v1::design_artifact::Source::Path(_))
            ),
            "lightweight metadata only; no inline bytes"
        );
        let request: v1::Target = last_decoded(&state, "get_design_gate");
        assert_eq!(request.node_id.as_deref(), Some(NODE_MAP_VIEW));
        assert_eq!(request.entity_id.as_deref(), Some(NODE_MAP_VIEW));

        done(store.approve_design(NODE_MAP_VIEW, 7, 2, &digest())).await;
        let request: v1::ApproveDesignRequest = last_decoded(&state, "approve_design");
        assert_eq!(request.artifact_revision, 2);
        assert_eq!(request.content_digest, digest());
        assert_eq!(request.meta.unwrap().expected_revision, 7);

        done(store.revise_design(NODE_MAP_VIEW, 7, 2, "tighten spacing")).await;
        let request: v1::ReviseDesignRequest = last_decoded(&state, "revise_design");
        assert_eq!(request.artifact_revision, 2);
        assert_eq!(request.feedback, "tighten spacing");
        assert_eq!(request.meta.unwrap().expected_revision, 7);

        done(store.waive_design_gate(NODE_MAP_VIEW, 7, "owner approved")).await;
        let request: v1::WaiveDesignGateRequest = last_decoded(&state, "waive_design_gate");
        assert_eq!(request.reason, "owner approved");
        let meta = request.meta.unwrap();
        assert_eq!(meta.expected_revision, 7);
        assert_eq!(meta.target.unwrap().node_id.as_deref(), Some(NODE_MAP_VIEW));
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn wave4_updates_imports_guides_tabs_and_bridge_round_trip() {
        let (client, state) = mock_with_state();
        state.responses.lock().get_update_status = Some(Ok(update_status()));
        state.responses.lock().list_imports = Some(Ok(v1::ListImportsResponse {
            rows: vec![manifest("imp-1"), manifest("imp-2")],
            ..Default::default()
        }));
        state.responses.lock().list_import_items = Some(Ok(v1::ListImportItemsResponse {
            rows: vec![
                import_item("ii-1", "imp-1"),
                import_item("ii-wrong", "imp-2"),
            ],
            ..Default::default()
        }));
        state.responses.lock().list_review_guide = Some(Ok(v1::ListReviewGuideResponse {
            rows: vec![
                guide_entry("g-1", PR_248, 1),
                guide_entry("g-2", PR_248, 2),
                guide_entry("g-other", PR_193, 1),
            ],
            ..Default::default()
        }));
        state.responses.lock().list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
            rows: vec![
                tab_binding("tab-1", MISSION_LIVE),
                tab_binding("tab-2", MISSION_SEARCH),
            ],
            ..Default::default()
        }));
        let store = AkortStore::new(client, scope());

        let status = store.refresh_update_status().await.unwrap();
        assert_eq!(status.current_version, "1.0.0");
        let s = store.snapshot();
        assert_eq!(s.update_status(), Some(&status));
        assert_eq!(s.update_phase(), Some(v1::UpdatePhase::Available));
        assert!(s.has_available_update());
        let request: v1::GetUpdateStatusRequest = last_decoded(&state, "get_update_status");
        assert_eq!(request.target.unwrap().environment_id, ENV_LOCAL);

        done(store.check_for_update(Some("https://updates.example.com/manifest.json".into())))
            .await;
        let request: v1::CheckForUpdateRequest = last_decoded(&state, "check_for_update");
        assert_eq!(
            request.manifest_url.as_deref(),
            Some("https://updates.example.com/manifest.json")
        );

        done(store.stage_update("1.1.0")).await;
        let request: v1::StageUpdateRequest = last_decoded(&state, "stage_update");
        assert_eq!(request.version, "1.1.0");

        done(store.apply_update(
            "1.1.0",
            Some(v1::UpdateApplyTarget::Daemon),
            Some(v1::UpdateDrainMode::HibernateNow),
            Some(15),
        ))
        .await;
        let request: v1::ApplyUpdateRequest = last_decoded(&state, "apply_update");
        assert_eq!(request.version, "1.1.0");
        assert_eq!(
            request.apply_target,
            Some(v1::UpdateApplyTarget::Daemon as i32)
        );
        assert_eq!(
            request.drain_mode,
            Some(v1::UpdateDrainMode::HibernateNow as i32)
        );
        assert_eq!(request.grace_secs, Some(15));

        done(store.cancel_update(Some("1.1.0".into()))).await;
        let request: v1::CancelUpdateRequest = last_decoded(&state, "cancel_update");
        assert_eq!(request.version.as_deref(), Some("1.1.0"));

        let policy = v1::UpdatePolicy {
            auto_check: true,
            auto_stage: true,
            channel: Some(v1::UpdateChannel::Beta as i32),
            drain_grace_secs: 5,
            manifest_url: Some("https://updates.example.com/beta.json".into()),
        };
        done(store.set_update_policy(policy.clone())).await;
        let request: v1::SetUpdatePolicyRequest = last_decoded(&state, "set_update_policy");
        assert_eq!(request.policy.unwrap(), policy);

        let manifests = store.refresh_imports().await.unwrap();
        assert_eq!(manifests.rows.len(), 2);
        assert!(manifests.complete);
        assert_eq!(manifests.next_page_token, None);
        assert_eq!(store.snapshot().import_manifests.len(), 2);

        let manifest_ref = ref_of("imports", "imp-1", 1).unwrap();
        let rejected_before = store.snapshot().rejected_malformed_events;
        let items = store.import_items(manifest_ref.clone()).await.unwrap();
        assert!(items.complete);
        assert_eq!(items.next_page_token, None);
        assert_eq!(items.rows.len(), 1);
        assert_eq!(items.rows[0].r#ref.as_ref().unwrap().id, "ii-1");
        let s = store.snapshot();
        assert_eq!(s.import_items_for_manifest("imp-1").len(), 1);
        assert!(s.import_items_for_manifest("imp-2").is_empty());
        assert_eq!(s.rejected_malformed_events, rejected_before + 1);
        let request: v1::ListImportItemsRequest = last_decoded(&state, "list_import_items");
        assert_eq!(request.manifest_ref.unwrap().id, "imp-1");

        let source_ref = ref_of("imports", "src-1", 1).unwrap();
        done(store.preview_import(source_ref.clone())).await;
        let request: v1::PreviewImportRequest = last_decoded(&state, "preview_import");
        assert_eq!(request.source_ref.unwrap().id, "src-1");

        done(store.stage_import(manifest_ref.clone(), v1::DuplicatePolicy::Skip)).await;
        let request: v1::StageImportRequest = last_decoded(&state, "stage_import");
        assert_eq!(request.manifest_ref.unwrap().id, "imp-1");
        assert_eq!(request.meta.unwrap().expected_revision, 1);
        assert_eq!(
            request.duplicate_policy,
            Some(v1::DuplicatePolicy::Skip as i32)
        );

        done(store.commit_import(manifest_ref.clone())).await;
        let request: v1::CommitImportRequest = last_decoded(&state, "commit_import");
        assert_eq!(request.manifest_ref.unwrap().id, "imp-1");
        assert_eq!(request.meta.unwrap().expected_revision, 1);

        done(store.cancel_import(manifest_ref)).await;
        let request: v1::CancelImportRequest = last_decoded(&state, "cancel_import");
        assert_eq!(request.manifest_ref.unwrap().id, "imp-1");
        assert_eq!(request.meta.unwrap().expected_revision, 1);

        let copy_ref = ref_of("projects", "copy-1", 1).unwrap();
        done(store.remove_import(copy_ref, 4)).await;
        let request: v1::RemoveImportRequest = last_decoded(&state, "remove_import");
        assert_eq!(request.copy_ref.unwrap().id, "copy-1");
        assert_eq!(request.meta.unwrap().expected_revision, 4);

        done(store.generate_guide(PR_248, &"b".repeat(40))).await;
        let request: v1::GenerateGuideRequest = last_decoded(&state, "generate_guide");
        assert_eq!(request.head_sha, "b".repeat(40));
        assert_eq!(
            request.meta.unwrap().target.unwrap().entity_id.as_deref(),
            Some(PR_248)
        );

        let rejected_before = store.snapshot().rejected_malformed_events;
        let entries = store.review_guide(PR_248).await.unwrap();
        assert!(entries.complete);
        assert_eq!(entries.next_page_token, None);
        assert_eq!(
            entries
                .rows
                .iter()
                .map(|entry| entry.r#ref.as_ref().unwrap().id.as_str())
                .collect::<Vec<_>>(),
            ["g-1", "g-2"]
        );
        let s = store.snapshot();
        assert_eq!(s.pr_guide(PR_248).len(), 2);
        assert!(s.pr_guide(PR_193).is_empty());
        assert_eq!(s.rejected_malformed_events, rejected_before + 1);
        let request: v1::ListReviewGuideRequest = last_decoded(&state, "list_review_guide");
        assert_eq!(request.pr_id, PR_248);

        let binding = tab_binding("tab-3", MISSION_LIVE);
        done(store.bind_tab(binding.clone())).await;
        let request: v1::BindTabRequest = last_decoded(&state, "bind_tab");
        assert_eq!(request.binding.unwrap(), binding);
        assert_eq!(
            request.meta.unwrap().target.unwrap().mission_id.as_deref(),
            Some(MISSION_LIVE)
        );

        done(store.unbind_tab("tab-3")).await;
        let request: v1::UnbindTabRequest = last_decoded(&state, "unbind_tab");
        assert_eq!(request.binding_id, "tab-3");

        let listed = store.refresh_tab_bindings().await.unwrap();
        assert_eq!(listed.rows.len(), 2);
        assert!(listed.complete);
        assert_eq!(listed.next_page_token, None);
        let s = store.snapshot();
        assert_eq!(s.tab_bindings.len(), 2);
        assert_eq!(s.tab_bindings_for_mission(MISSION_LIVE).len(), 1);
        assert_eq!(s.tab_bindings_for_actor("actor").len(), 2);

        done(store.revoke_bridge_token("tok-1")).await;
        let request: v1::RevokeBridgeTokenRequest = last_decoded(&state, "revoke_bridge_token");
        assert_eq!(request.token_id, "tok-1");
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn frozen_fetch_artifact_streams_without_touching_the_snapshot() {
        let (client, state) = mock_with_state();
        state.responses.lock().fetch_artifact = Some(vec![
            v1::ArtifactChunk {
                offset: 0,
                data: b"hello".to_vec(),
                final_chunk: false,
                total_bytes: 10,
                sha256: digest(),
            },
            v1::ArtifactChunk {
                offset: 5,
                data: b"world".to_vec(),
                final_chunk: true,
                total_bytes: 10,
                sha256: digest(),
            },
        ]);
        let store = AkortStore::new(client, scope());
        let before = store.snapshot();

        let mut stream = store
            .fetch_artifact(target(), "artifact-1", &digest(), 0)
            .await
            .unwrap();
        let mut chunks = Vec::new();
        while let Some(chunk) = stream.next().await {
            chunks.push(chunk.unwrap());
        }
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].data, b"hello");
        assert!(!chunks[0].final_chunk);
        assert_eq!(chunks[1].data, b"world");
        assert!(chunks[1].final_chunk);
        assert_eq!(state.fetch_calls.load(Ordering::SeqCst), 1);
        let request: v1::FetchArtifactRequest = last_decoded(&state, "fetch_artifact");
        assert_eq!(request.artifact_id, "artifact-1");
        assert_eq!(request.expected_sha256, digest());
        assert_eq!(request.offset, 0);
        assert_eq!(request.target.unwrap().environment_id, ENV_LOCAL);
        assert!(
            matches!(
                store
                    .fetch_artifact(target(), "artifact-1", &digest(), 7)
                    .await,
                Err(ClientError::InvalidArgument(_))
            ),
            "offset resume is not served"
        );
        assert!(Arc::ptr_eq(&before, &store.snapshot()));
        assert!(store.snapshot().transcript.is_empty());
        assert!(store.snapshot().design_artifacts.is_empty());

        assert!(matches!(
            store.fetch_artifact(target(), "", &digest(), 0).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.fetch_artifact(target(), "artifact-1", "bad", 0).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(
            state.fetch_calls.load(Ordering::SeqCst),
            1,
            "invalid builders reject before transport"
        );
        store.close();
    }

    #[tokio::test]
    async fn bounded_transcript_rejects_bad_bounds_and_attachments() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());
        let valid_bounds = || v1::TranscriptReadBounds {
            start: Some(v1::transcript_read_bounds::Start::Tail(2)),
            max_tokens: Some(100),
            max_items: Some(10),
        };
        for bounds in [
            v1::TranscriptReadBounds {
                max_tokens: Some(2_001),
                ..Default::default()
            },
            v1::TranscriptReadBounds {
                max_items: Some(65),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                store.list_transcript_bounded(thread_target(), bounds).await,
                Err(ClientError::InvalidArgument(_))
            ));
        }
        for selector in [
            target(),
            v1::Target {
                entity_id: Some("agent-a".into()),
                ..thread_target()
            },
            v1::Target {
                thread_id: Some(" ".into()),
                ..target()
            },
        ] {
            assert!(
                matches!(
                    store
                        .list_transcript_bounded(selector.clone(), valid_bounds())
                        .await,
                    Err(ClientError::InvalidArgument(_))
                ),
                "exactly one non-empty thread_id or entity_id: {selector:?}"
            );
        }
        assert_eq!(
            state.call_count("list_transcript"),
            0,
            "invalid bounds reject before transport"
        );

        let item = |attachments| v1::TranscriptItem {
            r#ref: ref_of("transcript_item", "ti-1", 1),
            thread_id: THREAD_COORDINATOR.into(),
            ordinal: 1,
            attachments,
            ..Default::default()
        };
        let too_many: Vec<v1::Attachment> = (0..17).map(|i| attachment(&format!("a{i}"))).collect();
        state.responses.lock().list_transcript = Some(Ok(v1::ListTranscriptResponse {
            rows: vec![item(too_many)],
            ..Default::default()
        }));
        assert!(matches!(
            store
                .list_transcript_bounded(thread_target(), valid_bounds())
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(store.snapshot().transcript.is_empty());
        assert_eq!(store.snapshot().rejected_malformed_events, 1);
        assert_eq!(state.call_count("list_transcript"), 1);

        let mut oversized = attachment("oversized");
        oversized.name = "n".repeat(1_100);
        state.responses.lock().list_transcript = Some(Ok(v1::ListTranscriptResponse {
            rows: vec![item(vec![oversized])],
            ..Default::default()
        }));
        assert!(matches!(
            store
                .list_transcript_bounded(thread_target(), valid_bounds())
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(store.snapshot().transcript.is_empty());
        assert_eq!(store.snapshot().rejected_malformed_events, 2);
        assert_eq!(state.call_count("list_transcript"), 2);

        state.responses.lock().list_transcript = Some(Ok(v1::ListTranscriptResponse {
            rows: vec![item(vec![attachment("ok")])],
            ..Default::default()
        }));
        let response = store
            .list_transcript_bounded(thread_target(), valid_bounds())
            .await
            .unwrap();
        assert_eq!(response.rows.len(), 1);
        assert_eq!(response.rows[0].attachments.len(), 1);
        assert!(
            store.snapshot().transcript.is_empty(),
            "bounded transcript reads are never cached"
        );
        assert_eq!(store.snapshot().rejected_malformed_events, 2);
        let request: v1::ListTranscriptRequest = last_decoded(&state, "list_transcript");
        assert_eq!(request.bounds.unwrap().max_items, Some(10));
        store.close();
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

    #[tokio::test]
    async fn outbox_intents_round_trip_and_settle_without_leaking_pending() {
        let (client, state) = mock_with_state();
        let storage = RecordingStorage::default();
        let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));

        let source = account_source("src-1", 1, 0);
        let (release_tx, release_rx) = oneshot::channel();
        *state.hold_next.lock() = Some(release_rx);
        let task = {
            let store = store.clone();
            let source = source.clone();
            tokio::spawn(async move { store.add_account_source(source).await })
        };
        until(&store, |s| {
            s.pending.values().any(|p| {
                p.method == "add_account_source" && p.phase == akort_client::PendingPhase::Sending
            })
        })
        .await;
        release_tx.send(()).unwrap();
        let receipt = task.await.unwrap().unwrap();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
        until(&store, |s| s.pending.is_empty()).await;

        let recorded = storage.intents.lock().clone();
        let intent = recorded
            .iter()
            .find(|intent| intent.method == "add_account_source")
            .expect("add_account_source intent");
        match Command::decode(&intent.method, &intent.payload).expect("roundtrip") {
            Command::AddAccountSource(request) => {
                let meta = request.meta.unwrap();
                assert_eq!(meta.client_request_id, intent.client_request_id);
                assert_eq!(meta.device_id, DEVICE);
                assert_eq!(meta.target.unwrap().environment_id, ENV_LOCAL);
                assert_eq!(request.source.unwrap(), source);
            }
            other => panic!("unexpected command {other:?}"),
        }
        assert!(storage.inner.state(&scope()).intents.is_empty());

        let (release_tx, release_rx) = oneshot::channel();
        *state.hold_next.lock() = Some(release_rx);
        let task = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .apply_update(
                        "1.1.0",
                        Some(v1::UpdateApplyTarget::Daemon),
                        Some(v1::UpdateDrainMode::WaitActiveTurns),
                        Some(30),
                    )
                    .await
            })
        };
        until(&store, |s| {
            s.pending.values().any(|p| p.method == "apply_update")
        })
        .await;
        release_tx.send(()).unwrap();
        let receipt = task.await.unwrap().unwrap();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
        until(&store, |s| s.pending.is_empty()).await;
        let recorded = storage.intents.lock().clone();
        let intent = recorded
            .iter()
            .find(|intent| intent.method == "apply_update")
            .expect("apply_update intent");
        match Command::decode(&intent.method, &intent.payload).expect("roundtrip") {
            Command::ApplyUpdate(request) => {
                assert_eq!(request.version, "1.1.0");
                assert_eq!(
                    request.apply_target,
                    Some(v1::UpdateApplyTarget::Daemon as i32)
                );
                assert_eq!(
                    request.drain_mode,
                    Some(v1::UpdateDrainMode::WaitActiveTurns as i32)
                );
                assert_eq!(request.grace_secs, Some(30));
                assert_eq!(
                    request.meta.unwrap().client_request_id,
                    intent.client_request_id
                );
            }
            other => panic!("unexpected command {other:?}"),
        }
        assert!(storage.inner.state(&scope()).intents.is_empty());

        let (release_tx, release_rx) = oneshot::channel();
        *state.hold_next.lock() = Some(release_rx);
        let task = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .create_thread_read_grant(
                        THREAD_COORDINATOR,
                        "agent-a",
                        v1::ThreadReadGranteeKind::Agent,
                    )
                    .await
            })
        };
        until(&store, |s| {
            s.pending
                .values()
                .any(|p| p.method == "create_thread_read_grant")
        })
        .await;
        release_tx.send(()).unwrap();
        let receipt = task.await.unwrap().unwrap();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
        until(&store, |s| s.pending.is_empty()).await;
        let recorded = storage.intents.lock().clone();
        let intent = recorded
            .iter()
            .find(|intent| intent.method == "create_thread_read_grant")
            .expect("create_thread_read_grant intent");
        match Command::decode(&intent.method, &intent.payload).expect("roundtrip") {
            Command::CreateThreadReadGrant(request) => {
                assert_eq!(request.thread_id, THREAD_COORDINATOR);
                assert_eq!(request.grantee_id, "agent-a");
                assert_eq!(
                    request.grantee_kind,
                    Some(v1::ThreadReadGranteeKind::Agent as i32)
                );
                let meta = request.meta.unwrap();
                assert_eq!(
                    meta.target.unwrap().thread_id.as_deref(),
                    Some(THREAD_COORDINATOR)
                );
            }
            other => panic!("unexpected command {other:?}"),
        }
        assert!(storage.inner.state(&scope()).intents.is_empty());
        assert!(store.snapshot().pending.is_empty());
    }

    #[tokio::test]
    async fn invalid_wave4_builders_fail_before_storage_and_transport() {
        let (client, state) = mock_with_state();
        let storage = RecordingStorage::default();
        let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));

        let mut bad_source = account_source("src-1", 1, 0);
        bad_source.harness_key = "nope".into();
        assert!(matches!(
            store.add_account_source(bad_source).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .update_account_source(account_source("src-1", 0, 0))
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.reorder_account_sources("claude", vec![]).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .reorder_account_sources("claude", vec!["a".into(), "a".into()])
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.remove_account_source(" ").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.model_approval_policy("", MODEL_GPT5).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .approve_model(
                    "req-1",
                    v1::ModelApprovalBinding {
                        route_spec: String::new(),
                        ..model_binding()
                    },
                )
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.deny_model("").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .answer_browser_origin_approval("", v1::ApprovalDecision::Deny)
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .create_thread_read_grant(THREAD_COORDINATOR, "", v1::ThreadReadGranteeKind::Agent)
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.revoke_thread_read_grant("").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.adopt_agent(NODE_MAP_VIEW, "").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .update_scope(
                    AGENT_MAP_VIEW,
                    MISSION_LIVE,
                    1,
                    v1::LeadScopePatch {
                        plan_node_id: Some(NODE_MAP_VIEW.into()),
                        clear_plan_node_id: true,
                        ..Default::default()
                    },
                )
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .open_wave(AGENT_MAP_VIEW, "wave-x", None, Some(0), None)
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.seal_wave("", 1).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.notify_watcher_parent("w", 1, "", "k", None).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.declare_resource("gpu", 0).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .mark_done_with_attestation(
                    NODE_MAP_VIEW,
                    v1::LaneAttestation {
                        head_sha: "not-a-sha".into(),
                        ..Default::default()
                    },
                )
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .attach_design_path(NODE_MAP_VIEW, "ui/flow.json", &digest())
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .attach_design_external(NODE_MAP_VIEW, "", &digest())
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.approve_design(NODE_MAP_VIEW, 1, 0, &digest()).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.revise_design(NODE_MAP_VIEW, 1, 0, "fix").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .waive_design_gate(NODE_MAP_VIEW, 1, &"r".repeat(1_025))
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.bind_tab(v1::BrowserTabBinding::default()).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.unbind_tab("").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.revoke_bridge_token("").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.check_for_update(Some(String::new())).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.stage_update(" ").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.apply_update("", None, None, None).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.preview_import(v1::Ref::default()).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .stage_import(v1::Ref::default(), v1::DuplicatePolicy::Skip)
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.commit_import(v1::Ref::default()).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.cancel_import(v1::Ref::default()).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.remove_import(v1::Ref::default(), 1).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.generate_guide(PR_248, "bad").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .list_transcript_bounded(
                    target(),
                    v1::TranscriptReadBounds {
                        max_items: Some(0),
                        ..Default::default()
                    },
                )
                .await,
            Err(ClientError::InvalidArgument(_))
        ));

        assert!(
            state.calls.lock().is_empty(),
            "no builder failure reached transport: {:?}",
            state
                .calls
                .lock()
                .iter()
                .map(|(method, _)| method.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(storage.inner.commit_count(), 0);
        assert!(storage.intents.lock().is_empty());
        assert!(store.snapshot().pending.is_empty());
        assert_eq!(
            store.snapshot().rejected_malformed_events,
            0,
            "no malformed rows were touched"
        );
    }

    fn grants_response(
        rows: Vec<v1::ThreadReadGrant>,
    ) -> Option<Result<v1::ListThreadReadGrantsResponse, ClientError>> {
        Some(Ok(v1::ListThreadReadGrantsResponse {
            rows,
            ..Default::default()
        }))
    }

    fn revoked_grant(id: &str, thread_id: &str, grantee_id: &str) -> v1::ThreadReadGrant {
        v1::ThreadReadGrant {
            r#ref: ref_of("thread_read_grant", id, 2),
            revoked_at: Some(Default::default()),
            ..grant(id, thread_id, grantee_id)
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
            "set_model_approval_policy" => {
                decode::<v1::SetModelApprovalPolicyRequest>(payload).meta
            }
            other => panic!("no meta decoder for {other}"),
        };
        meta.expect("command meta").expected_revision
    }

    #[tokio::test]
    async fn f707_owner_only_wave4_reads_never_block_paired_device_hydration() {
        let (client, state) = mock_with_state();
        let denied =
            || ClientError::Unauthorized("owner-only read denied for paired device".into());
        {
            let mut r = state.responses.lock();
            r.list_account_sources = Some(Err(denied()));
            r.get_update_status = Some(Err(denied()));
            r.list_tab_bindings = Some(Err(denied()));
            r.list_thread_read_grants = Some(Err(denied()));
            r.list_imports = Some(Err(denied()));
        }

        let store = started(client).await;
        let s = store.snapshot();
        assert_eq!(s.connection, ConnectionState::Live);
        assert!(!s.missions.is_empty(), "core collections still hydrate");
        assert!(s.account_sources.is_empty());
        assert!(s.update_status.is_none());
        assert!(s.tab_bindings.is_empty());
        assert!(s.thread_read_grants.is_empty());
        assert!(s.import_manifests.is_empty());
        assert_eq!(s.rejected_malformed_events, 0);
        let subs = state.subscribes.lock().clone();
        assert_eq!(
            subs.len(),
            1,
            "no rebase loop on PermissionDenied: {subs:?}"
        );
        for method in [
            "list_account_sources",
            "get_update_status",
            "list_tab_bindings",
            "list_thread_read_grants",
            "list_imports",
        ] {
            assert_eq!(state.call_count(method), 1, "{method} read exactly once");
        }
        store.close();
    }

    #[tokio::test]
    async fn f708_import_transitions_send_the_manifest_cas_revision() {
        let (client, state) = mock_with_state();
        let storage = RecordingStorage::default();
        let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));

        let uncached = ref_of("imports", "imp-9", 0).unwrap();
        let copy = ref_of("projects", "copy-1", 1).unwrap();
        for result in [
            store
                .stage_import(uncached.clone(), v1::DuplicatePolicy::Skip)
                .await,
            store.commit_import(uncached.clone()).await,
            store.cancel_import(uncached.clone()).await,
            store.remove_import(copy.clone(), 0).await,
            store
                .stage_import(
                    ref_of("import_manifest", "imp-9", 2).unwrap(),
                    v1::DuplicatePolicy::Skip,
                )
                .await,
            store
                .remove_import(ref_of("prs", "copy-1", 1).unwrap(), 2)
                .await,
        ] {
            assert!(
                matches!(result, Err(ClientError::InvalidArgument(_))),
                "{result:?}"
            );
        }
        assert_untouched(&state, &storage, &store);

        done(store.stage_import(
            ref_of("imports", "imp-1", 5).unwrap(),
            v1::DuplicatePolicy::Skip,
        ))
        .await;
        assert_eq!(expected_revision(&state, "stage_import"), 5);
        done(store.commit_import(ref_of("imports", "imp-1", 6).unwrap())).await;
        assert_eq!(expected_revision(&state, "commit_import"), 6);
        done(store.cancel_import(ref_of("imports", "imp-1", 7).unwrap())).await;
        assert_eq!(expected_revision(&state, "cancel_import"), 7);
        done(store.remove_import(copy.clone(), 8)).await;
        assert_eq!(expected_revision(&state, "remove_import"), 8);
        let threads_copy = ref_of("threads", "copy-t", 1).unwrap();
        done(store.remove_import(threads_copy, 8)).await;
        assert_eq!(state.call_count("remove_import"), 2);

        {
            let mut r = state.responses.lock();
            r.list_imports = Some(Ok(v1::ListImportsResponse {
                rows: vec![v1::ImportManifest {
                    r#ref: ref_of("imports", "imp-1", 3),
                    ..manifest("imp-1")
                }],
                ..Default::default()
            }));
            r.list_import_items = Some(Ok(v1::ListImportItemsResponse {
                rows: vec![v1::ImportItem {
                    copy_ref: Some(copy.clone()),
                    ..import_item("ii-1", "imp-1")
                }],
                ..Default::default()
            }));
        }
        store.refresh_imports().await.unwrap();
        store
            .import_items(ref_of("imports", "imp-1", 3).unwrap())
            .await
            .unwrap();
        let cached = ref_of("imports", "imp-1", 0).unwrap();
        done(store.stage_import(cached.clone(), v1::DuplicatePolicy::Replace)).await;
        assert_eq!(expected_revision(&state, "stage_import"), 3);
        done(store.commit_import(cached.clone())).await;
        assert_eq!(expected_revision(&state, "commit_import"), 3);
        done(store.cancel_import(cached)).await;
        assert_eq!(expected_revision(&state, "cancel_import"), 3);
        done(store.remove_import(copy, 0)).await;
        assert_eq!(expected_revision(&state, "remove_import"), 3);

        done(store.stage_import(
            ref_of("imports", "imp-1", 9).unwrap(),
            v1::DuplicatePolicy::Skip,
        ))
        .await;
        assert_eq!(
            expected_revision(&state, "stage_import"),
            9,
            "an explicit revision wins over the cache"
        );

        let staged = storage
            .intents
            .lock()
            .iter()
            .filter(|intent| intent.method == "stage_import")
            .map(
                |intent| match Command::decode(&intent.method, &intent.payload) {
                    Some(Command::StageImport(request)) => request.meta.unwrap().expected_revision,
                    other => panic!("unexpected {other:?}"),
                },
            )
            .collect::<Vec<_>>();
        assert_eq!(staged, [5, 3, 9], "the outbox persists the CAS revision");
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn f709_design_decisions_carry_the_reviewed_revision_after_the_cache_moves() {
        let (client, state) = mock_with_state();
        let store = started(client).await;
        let reviewed = store.snapshot().plan_nodes[NODE_MAP_VIEW].clone();
        assert!(reviewed.structural_revision > 0);
        let reviewed_revision = reviewed.structural_revision;

        let moved = v1::PlanNode {
            revision: reviewed.revision + 1,
            structural_revision: reviewed_revision + 5,
            ..reviewed.clone()
        };
        state.emit(v1::event::Change::PlanNode(moved)).await;
        until(&store, move |s| {
            s.plan_nodes
                .get(NODE_MAP_VIEW)
                .is_some_and(|n| n.structural_revision == reviewed_revision + 5)
        })
        .await;

        done(store.approve_design(NODE_MAP_VIEW, reviewed_revision, 2, &digest())).await;
        assert_eq!(
            expected_revision(&state, "approve_design"),
            reviewed_revision,
            "the owner's reviewed revision, never the newer cached one"
        );
        done(store.revise_design(NODE_MAP_VIEW, reviewed_revision, 2, "tighten spacing")).await;
        assert_eq!(
            expected_revision(&state, "revise_design"),
            reviewed_revision
        );
        done(store.waive_design_gate(NODE_MAP_VIEW, reviewed_revision, "owner approved")).await;
        assert_eq!(
            expected_revision(&state, "waive_design_gate"),
            reviewed_revision
        );
        done(store.attach_design_external(NODE_MAP_VIEW, ".figma/flow", &digest())).await;
        assert_eq!(
            expected_revision(&state, "attach_design"),
            reviewed_revision + 5,
            "an attach is not an owner review and guards the cached structural revision"
        );
        store.close();
    }

    #[tokio::test]
    async fn f710_model_policy_writes_guard_the_policy_revision() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());
        let cached = v1::ModelApprovalPolicy {
            policy_revision: 4,
            ..model_policy("reviewer", MODEL_GPT5)
        };
        state.responses.lock().get_model_approval_policy = Some(Ok(cached.clone()));
        store
            .model_approval_policy("reviewer", MODEL_GPT5)
            .await
            .unwrap();

        let update = v1::ModelApprovalPolicy {
            require_owner_approval: false,
            ..cached.clone()
        };
        done(store.set_model_approval_policy(update.clone())).await;
        assert_eq!(expected_revision(&state, "set_model_approval_policy"), 4);

        done(store.set_model_approval_policy(v1::ModelApprovalPolicy {
            policy_revision: 3,
            ..update.clone()
        }))
        .await;
        assert_eq!(
            expected_revision(&state, "set_model_approval_policy"),
            3,
            "the caller's stale revision is sent as-is so the daemon can reject it"
        );

        let before = state.call_count("set_model_approval_policy");
        assert!(matches!(
            store
                .set_model_approval_policy(v1::ModelApprovalPolicy {
                    policy_revision: 0,
                    ..update
                })
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(state.call_count("set_model_approval_policy"), before);
        store.close();
    }

    #[tokio::test]
    async fn f712_wave4_refreshes_and_hydration_follow_every_page() {
        const ROWS: usize = 55;
        let (client, state) = mock_with_state();
        state.page_size.store(20, Ordering::SeqCst);
        let grants: Vec<_> = (0..ROWS)
            .map(|i| {
                grant(
                    &format!("g-{i:03}"),
                    THREAD_COORDINATOR,
                    &format!("agent-{i}"),
                )
            })
            .collect();
        {
            let mut r = state.responses.lock();
            r.list_thread_read_grants = grants_response(grants.clone());
            r.list_account_sources = Some(Ok(v1::ListAccountSourcesResponse {
                rows: (0..ROWS)
                    .map(|i| account_source(&format!("src-{i:03}"), 1, i as u32))
                    .collect(),
                ..Default::default()
            }));
            r.list_imports = Some(Ok(v1::ListImportsResponse {
                rows: (0..ROWS)
                    .map(|i| manifest(&format!("imp-{i:03}")))
                    .collect(),
                ..Default::default()
            }));
            r.list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
                rows: (0..ROWS)
                    .map(|i| tab_binding(&format!("tab-{i:03}"), MISSION_LIVE))
                    .collect(),
                ..Default::default()
            }));
        }

        let store = started(client).await;
        let s = store.snapshot();
        assert_eq!(s.thread_read_grants.len(), ROWS);
        assert_eq!(s.account_sources.len(), ROWS);
        assert_eq!(s.import_manifests.len(), ROWS);
        assert_eq!(s.tab_bindings.len(), ROWS);
        for method in [
            "list_thread_read_grants",
            "list_account_sources",
            "list_imports",
            "list_tab_bindings",
        ] {
            assert_eq!(state.call_count(method), 3, "{method} pages");
        }
        let tokens = |state: &MockState| {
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
                .collect::<Vec<_>>()
        };
        assert_eq!(tokens(&state), ["", "20", "40"]);

        let mut remaining = grants;
        remaining.truncate(51);
        state.responses.lock().list_thread_read_grants = grants_response(remaining);
        let listed = store.refresh_thread_read_grants().await.unwrap();
        assert_eq!(listed.rows.len(), 51);
        assert!(listed.complete);
        assert_eq!(listed.next_page_token, None);
        let s = store.snapshot();
        assert_eq!(
            s.thread_read_grants.len(),
            51,
            "a complete refresh replaces"
        );
        assert!(!s.thread_read_grants.contains_key("g-054"));
        assert_eq!(tokens(&state)[3..], ["", "20", "40"]);

        let sources = store.refresh_account_sources().await.unwrap();
        assert_eq!((sources.rows.len(), sources.complete), (ROWS, true));
        let imports = store.refresh_imports().await.unwrap();
        assert_eq!((imports.rows.len(), imports.complete), (ROWS, true));
        let tabs = store.refresh_tab_bindings().await.unwrap();
        assert_eq!((tabs.rows.len(), tabs.complete), (ROWS, true));
        for method in ["list_account_sources", "list_imports", "list_tab_bindings"] {
            assert_eq!(state.call_count(method), 6, "{method} refresh pages");
        }
        store.close();
    }

    #[tokio::test]
    async fn a_policy_refresh_reads_every_page_and_never_goes_back_a_revision() {
        let policy = |id: usize, revision: u64| v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "policy".into(),
                id: format!("policy-{id}"),
                revision,
                ..Default::default()
            }),
            scope: Some(v1::fallback_policy::Scope::RoleKey(format!("role-{id}"))),
            ..Default::default()
        };
        let listed = |revision: u64| {
            Some(Ok(v1::ListPoliciesResponse {
                rows: (0..5).map(|id| policy(id, revision)).collect(),
                ..Default::default()
            }))
        };
        let (client, state) = mock_with_state();
        state.page_size.store(2, Ordering::SeqCst);
        let store = AkortStore::new(client, scope());

        state.responses.lock().list_policies = listed(1);
        let release = state.hold_read("list_policies");
        let older = tokio::spawn({
            let store = store.clone();
            async move { store.refresh_policies().await }
        });
        state.wait_for_calls("list_policies", 1).await;

        state.responses.lock().list_policies = listed(2);
        let newer = store.refresh_policies().await.unwrap();
        assert_eq!((newer.rows.len(), newer.complete), (5, true));
        assert_eq!(store.snapshot().policies["policy-4"], policy(4, 2));

        state.responses.lock().list_policies = listed(1);
        release.send(()).unwrap();
        older.await.unwrap().unwrap();
        let snapshot = store.snapshot();
        assert_eq!(snapshot.policies.len(), 5);
        assert!(
            snapshot
                .policies
                .values()
                .all(|p| p.r#ref.as_ref().is_some_and(|r| r.revision == 2)),
            "a late older reply is ignored"
        );
        store.close();
    }

    #[tokio::test]
    async fn f713_an_older_refresh_never_overwrites_a_newer_one() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());
        let active = grant("g-1", THREAD_COORDINATOR, "agent-a");
        let revoked = revoked_grant("g-1", THREAD_COORDINATOR, "agent-a");

        state.responses.lock().list_thread_read_grants = grants_response(vec![active.clone()]);
        let release = state.hold_read("list_thread_read_grants");
        let older = tokio::spawn({
            let store = store.clone();
            async move { store.refresh_thread_read_grants().await }
        });
        state.wait_for_calls("list_thread_read_grants", 1).await;

        state.responses.lock().list_thread_read_grants = grants_response(vec![revoked.clone()]);
        let newer = store.refresh_thread_read_grants().await.unwrap();
        assert_eq!(newer.rows, vec![revoked.clone()]);
        assert!(
            store
                .snapshot()
                .active_thread_read_grants(THREAD_COORDINATOR)
                .is_empty()
        );

        release.send(()).unwrap();
        let older_rows = older.await.unwrap().unwrap();
        assert_eq!(
            older_rows.rows,
            vec![active],
            "the late caller still sees its own rows"
        );
        let s = store.snapshot();
        assert_eq!(
            s.thread_read_grants["g-1"], revoked,
            "the newer refresh wins"
        );
        assert!(s.active_thread_read_grants(THREAD_COORDINATOR).is_empty());
        store.close();
    }

    #[tokio::test]
    async fn f713_a_delayed_snapshot_never_overwrites_a_newer_refresh() {
        let (client, state) = mock_with_state();
        let active = grant("g-1", THREAD_COORDINATOR, "agent-a");
        let revoked = revoked_grant("g-1", THREAD_COORDINATOR, "agent-a");
        state.responses.lock().list_thread_read_grants = grants_response(vec![active]);
        let release = state.hold_read("list_thread_read_grants");

        let store = AkortStore::new(client, scope());
        store.open_environment_interest();
        store.start();
        state.wait_for_calls("list_thread_read_grants", 1).await;

        state.responses.lock().list_thread_read_grants = grants_response(vec![revoked.clone()]);
        store.refresh_thread_read_grants().await.unwrap();
        release.send(()).unwrap();
        let s = until(&store, |s| live(s, "environment")).await;
        assert_eq!(
            s.thread_read_grants["g-1"], revoked,
            "the snapshot cut before the refresh must not resurrect the grant"
        );
        assert!(s.active_thread_read_grants(THREAD_COORDINATOR).is_empty());
        store.close();
    }

    #[tokio::test]
    async fn f713_scoped_interests_merge_instead_of_wiping_grants() {
        let (client, state) = mock_with_state();
        state.responses.lock().list_thread_read_grants = grants_response(vec![
            grant("g-1", THREAD_COORDINATOR, "agent-a"),
            grant("g-2", "thread-other", "agent-b"),
        ]);
        let store = started(client).await;
        assert_eq!(keys(&store.snapshot().thread_read_grants), ["g-1", "g-2"]);

        state.responses.lock().list_thread_read_grants =
            grants_response(vec![grant("g-3", THREAD_COORDINATOR, "agent-c")]);
        for (interest_id, target) in [
            (
                "scoped-mission",
                v1::Target {
                    mission_id: Some(MISSION_LIVE.into()),
                    ..Default::default()
                },
            ),
            (
                "scoped-thread",
                v1::Target {
                    thread_id: Some(THREAD_COORDINATOR.into()),
                    ..Default::default()
                },
            ),
        ] {
            store.open_interest(InterestSpec {
                interest_id: interest_id.into(),
                collection: Collection::Missions,
                target,
                filter: String::new(),
                page_size: 0,
            });
        }
        let s = until(&store, |s| {
            live(s, "scoped-mission") && live(s, "scoped-thread")
        })
        .await;
        assert_eq!(
            keys(&s.thread_read_grants),
            ["g-1", "g-2", "g-3"],
            "a scoped listing is partial and merges"
        );

        store.refresh_thread_read_grants().await.unwrap();
        assert_eq!(
            keys(&store.snapshot().thread_read_grants),
            ["g-3"],
            "an unscoped complete refresh stays authoritative"
        );
        store.close();
    }

    #[tokio::test]
    async fn f721_update_scope_needs_an_explicit_or_cached_mission() {
        let (client, state) = mock_with_state();
        let storage = RecordingStorage::default();
        let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));
        let patch = || v1::LeadScopePatch {
            objective: Some("Ship the map".into()),
            ..Default::default()
        };
        assert!(
            store
                .snapshot()
                .agent_mission(AGENT_LOCATION_STREAM)
                .is_none()
        );
        assert!(matches!(
            store
                .update_scope(AGENT_LOCATION_STREAM, "", 2, patch())
                .await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert_untouched(&state, &storage, &store);

        done(store.update_scope(AGENT_LOCATION_STREAM, MISSION_SEARCH, 2, patch())).await;
        let request: v1::UpdateScopeRequest = last_decoded(&state, "update_scope");
        let meta = request.meta.unwrap();
        assert_eq!(meta.expected_revision, 2);
        let scope_target = meta.target.unwrap();
        assert_eq!(scope_target.mission_id.as_deref(), Some(MISSION_SEARCH));
        assert_eq!(
            scope_target.entity_id.as_deref(),
            Some(AGENT_LOCATION_STREAM)
        );
        store.close();

        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());
        store.open_interest(InterestSpec {
            interest_id: "tree-live".into(),
            collection: Collection::Agents,
            target: v1::Target {
                mission_id: Some(MISSION_LIVE.into()),
                entity_id: Some(AGENT_COORDINATOR.into()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 200,
        });
        store.open_environment_interest();
        store.start();
        let s = until(&store, |s| live(s, "tree-live") && live(s, "environment")).await;
        assert_eq!(
            s.agent_mission(AGENT_LOCATION_STREAM).as_deref(),
            Some(MISSION_LIVE)
        );
        done(store.update_scope(AGENT_LOCATION_STREAM, "", 2, patch())).await;
        let request: v1::UpdateScopeRequest = last_decoded(&state, "update_scope");
        assert_eq!(
            request.meta.unwrap().target.unwrap().mission_id.as_deref(),
            Some(MISSION_LIVE),
            "falls back to the cached agent ancestry"
        );
        store.close();
    }

    fn many_grants(count: usize) -> Vec<v1::ThreadReadGrant> {
        (0..count)
            .map(|i| {
                grant(
                    &format!("g-{i:05}"),
                    THREAD_COORDINATOR,
                    &format!("agent-{i}"),
                )
            })
            .collect()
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

    #[tokio::test]
    async fn f712_grant_refresh_stops_at_the_row_cap_and_resumes_from_its_token() {
        const MAX: usize = akort_client::MAX_THREAD_READ_GRANTS;
        let grants = many_grants(MAX + 76);
        let (client, state) = mock_with_state();
        state.page_size.store(64, Ordering::SeqCst);
        state.responses.lock().list_thread_read_grants = grants_response(grants.clone());
        let store = AkortStore::new(client, scope());

        let first = store.refresh_thread_read_grants().await.unwrap();
        assert_eq!(first.rows.len(), MAX, "never more than the row cap");
        assert_eq!(first.rows[..], grants[..MAX]);
        assert!(!first.complete);
        let token = first.next_page_token.clone().expect("a resumable token");
        assert_eq!(token, MAX.to_string());
        let first_calls = state.call_count("list_thread_read_grants");
        assert!(store.snapshot().thread_read_grants.len() <= MAX);

        let rest = store.refresh_thread_read_grants_from(&token).await.unwrap();
        assert_eq!(
            rest.rows[..],
            grants[MAX..],
            "the resumed read fetches the rest"
        );
        assert!(rest.complete);
        assert_eq!(rest.next_page_token, None);
        assert_eq!(grant_page_tokens(&state)[first_calls], token);
        assert!(store.snapshot().thread_read_grants.len() <= MAX);
        store.close();
    }

    #[tokio::test]
    async fn f712_an_overfull_grant_page_is_truncated_to_the_row_cap() {
        const MAX: usize = akort_client::MAX_THREAD_READ_GRANTS;
        let grants = many_grants(MAX + 76);
        let (client, state) = mock_with_state();
        state.responses.lock().list_thread_read_grants = grants_response(grants.clone());
        let store = AkortStore::new(client, scope());

        let listed = store.refresh_thread_read_grants().await.unwrap();
        assert_eq!(state.call_count("list_thread_read_grants"), 1);
        assert_eq!(listed.rows[..], grants[..MAX], "the peer ignored page_size");
        assert!(!listed.complete);
        assert_eq!(
            listed.next_page_token, None,
            "no token resumes after rows the peer sent past the cap"
        );
        assert_eq!(store.snapshot().thread_read_grants.len(), MAX);
        store.close();
    }

    #[tokio::test]
    async fn f713_a_scoped_read_never_suppresses_the_in_flight_initial_global_snapshot() {
        let (client, state) = mock_with_state();
        let newer = v1::ThreadReadGrant {
            r#ref: ref_of("thread_read_grant", "g-1", 2),
            granted_by: "principal-newer".into(),
            ..grant("g-1", THREAD_COORDINATOR, "agent-a")
        };
        let scoped_only = grant("g-4", THREAD_COORDINATOR, "agent-d");
        state.responses.lock().list_thread_read_grants = grants_response(vec![
            grant("g-1", THREAD_COORDINATOR, "agent-a"),
            grant("g-2", THREAD_COORDINATOR, "agent-b"),
            grant("g-3", "thread-other", "agent-c"),
        ]);
        let release = state.hold_read("list_thread_read_grants");
        let store = AkortStore::new(client, scope());
        store.open_environment_interest();
        store.start();
        state.wait_for_calls("list_thread_read_grants", 1).await;

        state.responses.lock().list_thread_read_grants =
            grants_response(vec![newer.clone(), scoped_only.clone()]);
        store.open_interest(InterestSpec {
            interest_id: "scoped-mission".into(),
            collection: Collection::Missions,
            target: v1::Target {
                mission_id: Some(MISSION_LIVE.into()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 0,
        });
        let s = until(&store, |s| live(s, "scoped-mission")).await;
        assert!(
            !live(&s, "environment"),
            "the global snapshot is still held"
        );
        assert_eq!(keys(&s.thread_read_grants), ["g-1", "g-4"]);

        release.send(()).unwrap();
        let s = until(&store, |s| live(s, "environment")).await;
        assert_eq!(
            keys(&s.thread_read_grants),
            ["g-1", "g-2", "g-3", "g-4"],
            "the delayed global snapshot installs global grants without dropping a brand-new grant confirmed by a newer scoped read"
        );
        assert_eq!(
            s.thread_read_grants["g-1"], newer,
            "the newer scoped revision survives the older global snapshot"
        );
        assert_eq!(
            s.thread_read_grants["g-4"], scoped_only,
            "the grant present only in the newer scoped read survives the delayed global snapshot"
        );

        // A later global refresh issued after the scoped read still authoritatively replaces.
        state.responses.lock().list_thread_read_grants = grants_response(vec![
            newer.clone(),
            grant("g-2", THREAD_COORDINATOR, "agent-b"),
        ]);
        let refreshed = store.refresh_thread_read_grants().await.unwrap();
        assert!(refreshed.complete);
        assert_eq!(
            keys(&store.snapshot().thread_read_grants),
            ["g-1", "g-2"],
            "a newer global refresh still removes server-deleted grants"
        );
        store.close();
    }

    #[tokio::test]
    async fn f728_a_model_approval_without_a_primary_model_reaches_needs_you() {
        let (client, state) = mock_with_state();
        let store = started(client).await;
        let rejected = store.snapshot().rejected_malformed_events;
        let body = v1::ModelApprovalBody {
            role_key: "reviewer".into(),
            primary_model: String::new(),
            binding: Some(model_binding()),
        };
        state
            .emit(v1::event::Change::OwnerRequest(v1::OwnerRequest {
                r#ref: ref_of("owner_request", "req-f728", 1),
                blocking: true,
                body: Some(v1::owner_request::Body::ModelApproval(body.clone())),
                ..Default::default()
            }))
            .await;
        let s = until(&store, move |s| {
            s.requests.contains_key("req-f728") || s.rejected_malformed_events > rejected
        })
        .await;
        assert_eq!(
            s.rejected_malformed_events, rejected,
            "the request is admitted"
        );
        let approvals = s.open_model_approvals();
        let (_, found) = approvals
            .iter()
            .find(|(req, _)| req.r#ref.as_ref().is_some_and(|r| r.id == "req-f728"))
            .expect("listed in open model approvals");
        assert_eq!(*found, &body);
        store.close();
    }

    async fn superseded_malformed_read_fails<T: Send + 'static>(
        store: &AkortStore,
        state: &MockState,
        method: &str,
        read: impl Fn(&AkortStore) -> Rpc<T>,
        respond: impl Fn(&mut MockResponses, bool),
    ) -> T {
        respond(&mut state.responses.lock(), false);
        let release = state.hold_read(method);
        let calls = state.call_count(method);
        let older = tokio::spawn(read(store));
        state.wait_for_calls(method, calls + 1).await;

        respond(&mut state.responses.lock(), true);
        let newer = read(store)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e:?}"));
        let rejected = store.snapshot().rejected_malformed_events;
        release.send(()).unwrap();
        let older = older.await.unwrap();
        assert!(
            matches!(older, Err(ClientError::InvalidArgument(_))),
            "{method}: a superseded malformed read still fails"
        );
        assert_eq!(
            store.snapshot().rejected_malformed_events,
            rejected + 1,
            "{method}: and is still counted"
        );
        newer
    }

    #[tokio::test]
    async fn f729_superseded_malformed_reads_still_fail_and_count() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());

        let gate = design_gate(NODE_MAP_VIEW, &design_artifact(NODE_MAP_VIEW, "art-1", 2));
        let valid = gate.clone();
        let newer = superseded_malformed_read_fails(
            &store,
            &state,
            "get_design_gate",
            |store| store.design_gate(NODE_MAP_VIEW),
            move |r, ok| {
                r.get_design_gate = Some(Ok(v1::DesignGate {
                    state: if ok { gate.state } else { Some(999) },
                    ..gate.clone()
                }));
            },
        )
        .await;
        assert_eq!(newer, valid);
        assert_eq!(store.snapshot().design_gate(NODE_MAP_VIEW), Some(&valid));

        let policy = model_policy("reviewer", MODEL_GPT5);
        let valid = policy.clone();
        let newer = superseded_malformed_read_fails(
            &store,
            &state,
            "get_model_approval_policy",
            |store| store.model_approval_policy("reviewer", MODEL_GPT5),
            move |r, ok| {
                r.get_model_approval_policy = Some(Ok(v1::ModelApprovalPolicy {
                    role_key: if ok {
                        policy.role_key.clone()
                    } else {
                        "r".repeat(2 * akort_client::MAX_MODEL_APPROVAL_POLICY_ROW_BYTES)
                    },
                    ..policy.clone()
                }));
            },
        )
        .await;
        assert_eq!(newer, valid);
        assert_eq!(
            store.snapshot().model_approval_policies[&("reviewer".into(), MODEL_GPT5.into())],
            valid
        );

        let newer = superseded_malformed_read_fails(
            &store,
            &state,
            "get_update_status",
            |store| store.refresh_update_status(),
            |r, ok| {
                let mut status = update_status();
                if !ok {
                    status.last_error = Some("e".repeat(20_000));
                }
                r.get_update_status = Some(Ok(status));
            },
        )
        .await;
        assert_eq!(newer, update_status());
        assert_eq!(store.snapshot().update_status(), Some(&update_status()));
        store.close();
    }

    #[tokio::test]
    async fn f730_an_in_flight_guide_read_never_clears_a_later_invalidation() {
        let (client, state) = mock_with_state();
        let store = started(client).await;
        let guide = |id: &str| {
            Some(Ok(v1::ListReviewGuideResponse {
                rows: vec![guide_entry(id, PR_248, 1)],
                ..Default::default()
            }))
        };
        state.responses.lock().list_review_guide = guide("g-stale");
        let release = state.hold_read("list_review_guide");
        let calls = state.call_count("list_review_guide");
        let in_flight = tokio::spawn({
            let store = store.clone();
            async move { store.review_guide(PR_248).await }
        });
        state.wait_for_calls("list_review_guide", calls + 1).await;

        state
            .emit(v1::event::Change::Invalidated(v1::Ref {
                kind: "guides".into(),
                id: format!("guide-{PR_248}-0000"),
                revision: 1,
                environment_id: String::new(),
            }))
            .await;
        until(&store, |s| s.is_pr_guide_stale(PR_248)).await;
        release.send(()).unwrap();
        let listed = in_flight.await.unwrap().unwrap();
        assert_eq!(listed.rows.len(), 1, "the caller still sees its own rows");
        let s = store.snapshot();
        assert!(s.pr_guide(PR_248).is_empty(), "stale rows never land");
        assert!(
            s.is_pr_guide_stale(PR_248),
            "the read issued before the invalidation keeps the stale mark"
        );

        state.responses.lock().list_review_guide = guide("g-fresh");
        let fresh = store.review_guide(PR_248).await.unwrap();
        assert!(fresh.complete);
        let s = store.snapshot();
        assert!(
            !s.is_pr_guide_stale(PR_248),
            "a read issued after it clears the mark"
        );
        assert_eq!(
            s.pr_guide(PR_248)
                .iter()
                .map(|e| e.r#ref.as_ref().unwrap().id.as_str())
                .collect::<Vec<_>>(),
            ["g-fresh"]
        );
        store.close();
    }

    fn pr_check(id: &str, pr_id: &str, name: &str, revision: u64) -> v1::PrCheck {
        v1::PrCheck {
            r#ref: ref_of("pr_check", id, revision),
            pr_id: pr_id.into(),
            name: name.into(),
            status: Some(v1::CheckStatus::Success as i32),
            ..Default::default()
        }
    }

    fn pr_thread(id: &str, pr_id: &str, revision: u64) -> v1::ReviewThread {
        v1::ReviewThread {
            r#ref: ref_of("review_thread", id, revision),
            pr_id: pr_id.into(),
            ..Default::default()
        }
    }

    fn changed_file(id: &str, pr_id: &str, path: &str, revision: u64) -> v1::ChangedFile {
        v1::ChangedFile {
            r#ref: ref_of("pr_change", id, revision),
            pr_id: pr_id.into(),
            path: path.into(),
            change: Some(v1::FileChangeKind::Modified as i32),
            ..Default::default()
        }
    }

    fn hunk(id: &str, file_id: &str, ordinal: u64, revision: u64) -> v1::Hunk {
        v1::Hunk {
            r#ref: ref_of("pr_hunk", id, revision),
            file_id: file_id.into(),
            ordinal,
            ..Default::default()
        }
    }

    fn marker(id: &str, thread_id: &str, ordinal: u64, revision: u64) -> v1::Marker {
        v1::Marker {
            r#ref: ref_of("marker", id, revision),
            thread_id: thread_id.into(),
            ordinal,
            label: format!("label-{id}"),
            ..Default::default()
        }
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

    fn deleted(kind: &str, id: &str) -> v1::event::Change {
        v1::event::Change::Deleted(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            revision: 99,
            environment_id: String::new(),
        })
    }

    #[tokio::test]
    async fn docs_reads_target_the_project_and_reject_bad_input_before_transport() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());
        let page = v1::PageRequest {
            page_size: 10,
            page_token: "t1".into(),
        };

        store
            .docs_index("proj-1", Some(v1::DocKind::Runbook), page.clone())
            .await
            .unwrap();
        let request: v1::DocsIndexRequest = last_decoded(&state, "docs_index");
        let window = request.window.unwrap();
        let scoped = window.target.unwrap();
        assert_eq!(scoped.project_id.as_deref(), Some("proj-1"));
        assert_eq!(scoped.environment_id, target().environment_id);
        assert_eq!(window.page, Some(page.clone()));
        assert_eq!(request.kind, Some(v1::DocKind::Runbook as i32));
        store
            .docs_index("", None, v1::PageRequest::default())
            .await
            .unwrap();
        let request: v1::DocsIndexRequest = last_decoded(&state, "docs_index");
        assert_eq!(request.kind, None);
        assert_eq!(
            request.window.unwrap().target.unwrap().project_id,
            None,
            "an empty project id leaves the environment scope"
        );

        state.responses.lock().docs_for_files = Some(Ok(v1::DocsForFilesResponse {
            rows: vec![v1::DocMeta::default()],
            truncated: true,
        }));
        let hit = store
            .docs_for_files("proj-1", vec!["src/a.rs".into()])
            .await
            .unwrap();
        assert!(hit.truncated);
        let request: v1::DocsForFilesRequest = last_decoded(&state, "docs_for_files");
        assert_eq!(request.paths, ["src/a.rs"]);
        assert_eq!(
            request.target.unwrap().project_id.as_deref(),
            Some("proj-1")
        );

        store
            .docs_search("proj-1", "locks", Some(v1::DocKind::Decision), page.clone())
            .await
            .unwrap();
        let request: v1::DocsSearchRequest = last_decoded(&state, "docs_search");
        assert_eq!(request.query, "locks");
        assert_eq!(request.kind, Some(v1::DocKind::Decision as i32));
        assert_eq!(request.window.unwrap().page, Some(page.clone()));

        store
            .docs_read("proj-1", "doc-1", false, Some("Intro".into()))
            .await
            .unwrap();
        let request: v1::DocsReadRequest = last_decoded(&state, "docs_read");
        assert_eq!(request.doc_id, "doc-1");
        assert_eq!(request.section.as_deref(), Some("Intro"));
        assert_eq!(
            request.target.unwrap().project_id.as_deref(),
            Some("proj-1")
        );
        store
            .docs_read("proj-1", "doc-1", true, None)
            .await
            .unwrap();
        assert!(last_decoded::<v1::DocsReadRequest>(&state, "docs_read").toc_only);

        store.docs_list_stale("proj-1", page).await.unwrap();
        let request: v1::DocsListStaleRequest = last_decoded(&state, "docs_list_stale");
        assert_eq!(
            request
                .window
                .unwrap()
                .target
                .unwrap()
                .project_id
                .as_deref(),
            Some("proj-1")
        );

        let counts = |state: &MockState| {
            [
                "docs_for_files",
                "docs_search",
                "docs_read",
                "docs_list_stale",
            ]
            .map(|m| state.call_count(m))
        };
        store.docs_for_files("proj-1", vec![]).await.unwrap();
        let request: v1::DocsForFilesRequest = last_decoded(&state, "docs_for_files");
        assert!(
            request.paths.is_empty(),
            "an empty path list reaches the daemon as the invariant-docs query"
        );
        let before = counts(&state);
        assert!(
            store
                .docs_for_files("proj-1", vec![" ".into()])
                .await
                .is_err()
        );
        assert!(
            store
                .docs_for_files("proj-1", vec!["a".into(), " ".into()])
                .await
                .is_err()
        );
        assert!(
            store
                .docs_search("proj-1", " ", None, v1::PageRequest::default())
                .await
                .is_err()
        );
        assert!(store.docs_read("proj-1", "", false, None).await.is_err());
        assert!(
            store
                .docs_read("proj-1", "doc-1", true, Some("Intro".into()))
                .await
                .is_err()
        );
        assert_eq!(counts(&state), before, "nothing reached the transport");
        store.close();
    }

    #[tokio::test]
    async fn docs_commands_bind_the_outbox_and_settle_receipts() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());

        let receipt =
            done(store.docs_upsert("proj-1", "domain/overview.md", b"# Overview".to_vec(), 2))
                .await;
        let request: v1::DocsUpsertRequest = last_decoded(&state, "docs_upsert");
        let meta = request.meta.clone().unwrap();
        assert!(!meta.client_request_id.is_empty());
        assert_eq!(receipt.client_request_id, meta.client_request_id);
        assert_eq!(meta.device_id, DEVICE);
        assert_eq!(meta.target.unwrap().project_id.as_deref(), Some("proj-1"));
        assert_eq!(request.rel_path, "domain/overview.md");
        assert_eq!(request.body, b"# Overview");
        assert_eq!(request.expected_revision, 2);

        done(store.docs_mark_verified("proj-1", "doc-1", "abcdef1")).await;
        let request: v1::DocsMarkVerifiedRequest = last_decoded(&state, "docs_mark_verified");
        assert_eq!(
            (request.doc_id.as_str(), request.commit.as_str()),
            ("doc-1", "abcdef1")
        );
        assert_eq!(
            request.meta.unwrap().target.unwrap().project_id.as_deref(),
            Some("proj-1")
        );

        done(store.docs_rebuild_index("proj-1")).await;
        let request: v1::DocsRebuildIndexRequest = last_decoded(&state, "docs_rebuild_index");
        assert_eq!(
            request.meta.unwrap().target.unwrap().project_id.as_deref(),
            Some("proj-1")
        );

        done(store.set_project_repo("proj-1", "/srv/repo")).await;
        let request: v1::SetProjectRepoRequest = last_decoded(&state, "set_project_repo");
        assert_eq!(
            (request.project_id.as_str(), request.repo_root.as_str()),
            ("proj-1", "/srv/repo")
        );
        assert!(store.snapshot().pending.is_empty(), "receipts settled");

        let sent = |state: &MockState| {
            [
                "docs_upsert",
                "docs_mark_verified",
                "docs_rebuild_index",
                "set_project_repo",
            ]
            .map(|m| state.call_count(m))
        };
        let before = sent(&state);
        assert!(
            store
                .docs_upsert("proj-1", "../x.md", vec![], 0)
                .await
                .is_err()
        );
        assert!(
            store
                .docs_upsert("proj-1", "notes.txt", vec![], 0)
                .await
                .is_err()
        );
        assert!(
            store
                .docs_upsert("proj-1", "a.md", vec![0; 64 * 1024 + 1], 0)
                .await
                .is_err()
        );
        assert!(
            store
                .docs_mark_verified("proj-1", "doc/1", "abcdef1")
                .await
                .is_err()
        );
        assert!(
            store
                .docs_mark_verified("proj-1", "doc-1", "xyz")
                .await
                .is_err()
        );
        assert!(store.set_project_repo("", "/srv/repo").await.is_err());
        assert!(store.set_project_repo("proj-1", " ").await.is_err());
        assert_eq!(
            sent(&state),
            before,
            "invalid commands never reach the outbox"
        );
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn upload_artifact_carries_thread_and_mission_scope() {
        let (client, state) = mock_with_state();
        state.responses.lock().upload_artifact = Some(Ok(v1::UploadArtifactResponse {
            artifact_ref: ref_of("artifacts", "art-1", 1),
            sha256: digest(),
            size_bytes: 2,
        }));
        let store = AkortStore::new(client, scope());

        let uploaded = store
            .upload_artifact(
                "text/plain",
                "a.txt",
                b"hi".to_vec(),
                Some(THREAD_COORDINATOR.into()),
                Some(MISSION_LIVE.into()),
            )
            .await
            .unwrap();
        assert_eq!(rid_of(&uploaded.artifact_ref), "art-1");
        let request: v1::UploadArtifactRequest = last_decoded(&state, "upload_artifact");
        let scoped = request.target.unwrap();
        assert_eq!(scoped.environment_id, target().environment_id);
        assert_eq!(scoped.thread_id.as_deref(), Some(THREAD_COORDINATOR));
        assert_eq!(scoped.mission_id.as_deref(), Some(MISSION_LIVE));
        assert_eq!(request.thread_id.as_deref(), Some(THREAD_COORDINATOR));
        assert_eq!(request.data, b"hi");

        store
            .upload_artifact("text/plain", "b.txt", vec![], None, None)
            .await
            .unwrap();
        let request: v1::UploadArtifactRequest = last_decoded(&state, "upload_artifact");
        assert_eq!(request.target.unwrap().thread_id, None);

        store
            .upload_artifact("text/plain", "", vec![1], None, None)
            .await
            .unwrap();
        let request: v1::UploadArtifactRequest = last_decoded(&state, "upload_artifact");
        assert_eq!(request.filename, "", "an anonymous upload is accepted");

        let before = state.call_count("upload_artifact");
        assert!(
            store
                .upload_artifact("nonsense", "a.txt", vec![], None, None)
                .await
                .is_err()
        );
        for bad in ["../a.txt", "a/b", "a\\b", "a\nb", &"n".repeat(513)] {
            assert!(
                store
                    .upload_artifact("text/plain", bad, vec![], None, None)
                    .await
                    .is_err(),
                "name {bad:?}"
            );
        }
        assert_eq!(state.call_count("upload_artifact"), before);
        store.close();
    }

    #[tokio::test]
    async fn send_with_attachments_validates_refs_before_anything_is_staged() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());
        let artifact = ref_of("artifacts", "art-1", 1).unwrap();
        let message = ref_of("staged", "msg-1", 1).unwrap();

        let receipt = done(store.send_with_attachments(
            THREAD_COORDINATOR,
            message.clone(),
            vec![artifact.clone()],
        ))
        .await;
        let request: v1::SendWithAttachmentsRequest = last_decoded(&state, "send_with_attachments");
        let meta = request.meta.clone().unwrap();
        assert_eq!(receipt.client_request_id, meta.client_request_id);
        assert_eq!(
            meta.target.unwrap().thread_id.as_deref(),
            Some(THREAD_COORDINATOR)
        );
        assert_eq!(rid_of(&request.send.unwrap().message_ref), "msg-1");
        assert_eq!(request.attachment_refs, vec![artifact.clone()]);

        assert!(
            store
                .send_with_attachments("", message.clone(), vec![artifact.clone()])
                .await
                .is_err()
        );
        assert!(
            store
                .send_with_attachments(
                    THREAD_COORDINATOR,
                    message.clone(),
                    vec![artifact.clone(), artifact.clone()]
                )
                .await
                .is_err()
        );
        assert_eq!(state.call_count("send_with_attachments"), 1);

        done(store.send_message_with_attachments(
            THREAD_COORDINATOR,
            "look at this",
            vec![artifact.clone()],
        ))
        .await;
        assert_eq!(
            state.call_count("stage_batch"),
            1,
            "the body is staged once"
        );
        let request: v1::SendWithAttachmentsRequest = last_decoded(&state, "send_with_attachments");
        assert!(!rid_of(&request.send.unwrap().message_ref).is_empty());
        assert_eq!(request.attachment_refs, vec![artifact.clone()]);

        let imports = ref_of("imports", "imp-1", 1).unwrap();
        assert!(
            store
                .send_message_with_attachments(THREAD_COORDINATOR, "x", vec![imports])
                .await
                .is_err()
        );
        assert!(
            store
                .send_message_with_attachments("", "x", vec![artifact.clone()])
                .await
                .is_err()
        );
        assert!(
            store
                .send_message_with_attachments(
                    THREAD_COORDINATOR,
                    "x",
                    vec![artifact.clone(), artifact]
                )
                .await
                .is_err()
        );
        assert_eq!(
            state.call_count("stage_batch"),
            1,
            "bad refs never stage an orphan body"
        );
        assert_eq!(state.call_count("send_with_attachments"), 2);
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn register_push_token_registers_and_unregisters_devices() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());

        done(store.register_push_token(
            "phone-1",
            "ios",
            "apns-token",
            None,
            Some("app.akort".into()),
            false,
        ))
        .await;
        let request: v1::RegisterPushTokenRequest = last_decoded(&state, "register_push_token");
        assert_eq!(
            (
                request.device_id.as_str(),
                request.platform.as_str(),
                request.token.as_str()
            ),
            ("phone-1", "ios", "apns-token")
        );
        assert_eq!(request.topic.as_deref(), Some("app.akort"));
        assert!(!request.unregister);
        assert!(!request.meta.unwrap().client_request_id.is_empty());

        done(store.register_push_token(
            "phone-2",
            "android",
            "fcm-token",
            Some("https://push.example".into()),
            None,
            false,
        ))
        .await;
        let request: v1::RegisterPushTokenRequest = last_decoded(&state, "register_push_token");
        assert_eq!(request.platform, "android");
        assert_eq!(request.endpoint.as_deref(), Some("https://push.example"));

        done(store.register_push_token("phone-1", "", "", None, None, true)).await;
        assert!(
            last_decoded::<v1::RegisterPushTokenRequest>(&state, "register_push_token").unregister
        );

        assert!(
            store
                .register_push_token("phone-1", "windows", "tok", None, None, false)
                .await
                .is_err()
        );
        assert!(
            store
                .register_push_token("phone-1", "ios", "", None, None, false)
                .await
                .is_err()
        );
        assert!(
            store
                .register_push_token("", "ios", "tok", None, None, false)
                .await
                .is_err()
        );
        assert_eq!(state.call_count("register_push_token"), 3);
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn launch_local_account_login_by_source_or_provider() {
        let (client, state) = mock_with_state();
        let store = AkortStore::new(client, scope());

        done(store.launch_local_account_login("src-1", "", None, None)).await;
        let request: v1::LaunchLocalAccountLoginRequest =
            last_decoded(&state, "launch_local_account_login");
        assert_eq!(request.source_id, "src-1");
        assert!(request.provider_key.is_empty());

        done(store.launch_local_account_login(
            "",
            "claude",
            Some("work".into()),
            Some("http://127.0.0.1:1/cb".into()),
        ))
        .await;
        let request: v1::LaunchLocalAccountLoginRequest =
            last_decoded(&state, "launch_local_account_login");
        assert_eq!(request.provider_key, "claude");
        assert_eq!(request.login_profile.as_deref(), Some("work"));
        assert_eq!(
            request.callback_uri.as_deref(),
            Some("http://127.0.0.1:1/cb")
        );
        assert!(!request.meta.unwrap().client_request_id.is_empty());

        assert!(
            store
                .launch_local_account_login("", "", None, None)
                .await
                .is_err()
        );
        assert!(
            store
                .launch_local_account_login("", "nope", None, None)
                .await
                .is_err()
        );
        assert_eq!(request.account_name, None);
        assert_eq!(state.call_count("launch_local_account_login"), 2);

        done(store.launch_named_account_login("codex", "Client work")).await;
        let request: v1::LaunchLocalAccountLoginRequest =
            last_decoded(&state, "launch_local_account_login");
        assert_eq!(request.account_name.as_deref(), Some("Client work"));
        assert_eq!(request.provider_key, "codex");
        assert!(request.source_id.is_empty());
        for (provider, name) in [("codex", "a/b"), ("codex", " "), ("", "Work")] {
            let refused = store.launch_named_account_login(provider, name).await;
            assert!(matches!(refused, Err(ClientError::InvalidArgument(_))));
        }
        assert_eq!(state.call_count("launch_local_account_login"), 3);
        store.close();
    }

    #[tokio::test]
    async fn mint_bridge_token_carries_a_fresh_identity_and_validates_input() {
        let (client, state) = mock_with_state();
        state.responses.lock().mint_bridge_token = Some(Ok(v1::MintBridgeTokenResponse {
            token_id: "tok-1".into(),
            token_path: "/tmp/tok-1".into(),
            ..Default::default()
        }));
        let store = AkortStore::new(client, scope());

        let minted = store
            .mint_bridge_token("profile-1", Some(60))
            .await
            .unwrap();
        assert_eq!(minted.token_id, "tok-1");
        store.mint_bridge_token("profile-1", None).await.unwrap();
        let requests: Vec<v1::MintBridgeTokenRequest> = state
            .recorded("mint_bridge_token")
            .iter()
            .map(|p| decode(p))
            .collect();
        assert_eq!(requests.len(), 2);
        let meta = requests[0].meta.clone().unwrap();
        assert!(!meta.client_request_id.is_empty());
        assert_eq!(meta.device_id, DEVICE);
        assert_eq!(meta.target.unwrap().environment_id, target().environment_id);
        assert_eq!(meta.expected_revision, 0);
        assert_eq!(requests[0].profile_id, "profile-1");
        assert_eq!(requests[0].ttl_secs, Some(60));
        assert_eq!(requests[1].ttl_secs, None);
        assert_ne!(
            requests[1].meta.as_ref().unwrap().client_request_id,
            meta.client_request_id,
            "every mint is a distinct request"
        );

        assert!(store.mint_bridge_token("", Some(60)).await.is_err());
        assert!(
            store
                .mint_bridge_token("bad:profile", Some(60))
                .await
                .is_err()
        );
        assert!(store.mint_bridge_token("profile-1", Some(0)).await.is_err());
        assert_eq!(state.call_count("mint_bridge_token"), 2);
        store.close();
    }

    #[tokio::test]
    async fn pr_checks_snapshot_pages_and_filters_to_the_scoped_pr() {
        let (client, state) = mock_with_state();
        state.page_size.store(2, Ordering::SeqCst);
        let mut malformed = pr_check("c-bad", PR_248, "", 1);
        malformed.status = None;
        state.responses.lock().list_pr_checks = Some(Ok(v1::ListPrChecksResponse {
            rows: vec![
                pr_check("c-3", PR_248, "lint", 1),
                pr_check("c-1", PR_248, "build", 1),
                pr_check("c-2", PR_248, "build", 1),
                malformed,
                pr_check("c-x", PR_193, "foreign", 1),
                pr_check("c-4", PR_248, "test", 1),
            ],
            ..Default::default()
        }));
        let store = started(client).await;
        store.open_interest(InterestSpec {
            interest_id: "checks".into(),
            collection: Collection::PrChecks,
            target: v1::Target {
                entity_id: Some(PR_248.into()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 2,
        });
        let s = until(&store, |s| live(s, "checks")).await;
        assert_eq!(
            page_tokens(&state, "list_pr_checks", |r: v1::ListPrChecksRequest| r
                .window),
            ["", "2", "4"]
        );
        let requests: Vec<v1::ListPrChecksRequest> = state
            .recorded("list_pr_checks")
            .iter()
            .map(|p| decode(p))
            .collect();
        assert!(requests.iter().all(|r| r.pr_id == PR_248));
        assert_eq!(
            ids(&s.pr_checks(PR_248), |c| rid_of(&c.r#ref)),
            ["c-1", "c-2", "c-3", "c-4"],
            "sorted by name then id"
        );
        assert!(s.pr_checks(PR_193).is_empty());
        assert_eq!(
            s.rejected_malformed_events, 2,
            "malformed and foreign rows are counted"
        );

        store.open_interest(InterestSpec {
            interest_id: "checks-all".into(),
            collection: Collection::PrChecks,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 2,
        });
        let s = until(&store, |s| live(s, "checks-all")).await;
        let unscoped: v1::ListPrChecksRequest = last_decoded(&state, "list_pr_checks");
        assert_eq!(unscoped.pr_id, "", "an unscoped interest lists every PR");
        assert_eq!(
            s.pr_checks(PR_193).len(),
            1,
            "the unscoped listing keeps every PR"
        );
        store.close();
    }

    #[tokio::test]
    async fn pr_checks_refresh_replaces_merges_and_keeps_newer_rows() {
        let (client, state) = mock_with_state();
        state.page_size.store(2, Ordering::SeqCst);
        let set = |rows: Vec<v1::PrCheck>| {
            state.responses.lock().list_pr_checks = Some(Ok(v1::ListPrChecksResponse {
                rows,
                ..Default::default()
            }));
        };
        let store = started(client).await;
        set(vec![
            pr_check("c-1", PR_248, "a", 5),
            pr_check("c-2", PR_248, "b", 1),
            pr_check("c-3", PR_248, "c", 1),
            pr_check("c-4", PR_248, "d", 1),
            pr_check("c-9", PR_193, "other", 1),
        ]);
        let listed = store.pr_checks(PR_248).await.unwrap();
        assert!(listed.complete);
        assert_eq!(listed.rows.len(), 4, "rows of other PRs are filtered out");
        assert_eq!(store.snapshot().pr_checks(PR_248).len(), 4);
        assert!(store.snapshot().pr_checks(PR_193).is_empty());
        assert_eq!(store.snapshot().rejected_malformed_events, 1);

        let seeded = vec![pr_check("c-9", PR_193, "other", 1)];
        set(seeded);
        store.pr_checks(PR_193).await.unwrap();

        set(vec![
            pr_check("c-1", PR_248, "a", 3),
            pr_check("c-2", PR_248, "b", 2),
            pr_check("c-5", PR_248, "e", 1),
        ]);
        let listed = store.pr_checks(PR_248).await.unwrap();
        assert!(listed.complete && listed.next_page_token.is_none());
        let s = store.snapshot();
        assert_eq!(
            ids(&s.pr_checks(PR_248), |c| rid_of(&c.r#ref)),
            ["c-1", "c-2", "c-5"],
            "a complete first page drops what the peer dropped"
        );
        assert_eq!(
            s.pr_checks
                .get("c-1")
                .map(|c| c.r#ref.as_ref().unwrap().revision),
            Some(5),
            "an older listed revision never regresses a newer cached row"
        );
        assert_eq!(s.pr_checks(PR_193).len(), 1, "another PR's rows stay");

        set(vec![
            pr_check("c-1", PR_248, "a", 5),
            pr_check("c-2", PR_248, "b", 2),
            pr_check("c-5", PR_248, "e", 1),
            pr_check("c-6", PR_248, "f", 1),
        ]);
        let tail = store.pr_checks_from(PR_248, "2").await.unwrap();
        assert_eq!(
            ids(&tail.rows.iter().collect::<Vec<_>>(), |c| rid_of(&c.r#ref)),
            ["c-5", "c-6"]
        );
        assert_eq!(
            ids(&store.snapshot().pr_checks(PR_248), |c| rid_of(&c.r#ref)),
            ["c-1", "c-2", "c-5", "c-6"],
            "a continuation page merges"
        );

        assert!(store.pr_checks("").await.is_err());
        assert!(store.pr_checks_from("", "2").await.is_err());
        state.responses.lock().list_pr_checks = Some(Err(ClientError::Transport("down".into())));
        assert!(store.pr_checks(PR_248).await.is_err());
        assert_eq!(
            store.snapshot().pr_checks(PR_248).len(),
            4,
            "a failed read keeps the cache"
        );

        state.emit(deleted("pr_check", "c-2")).await;
        let s = until(&store, |s| s.pr_checks(PR_248).len() == 3).await;
        assert_eq!(
            ids(&s.pr_checks(PR_248), |c| rid_of(&c.r#ref)),
            ["c-1", "c-5", "c-6"]
        );
        state.emit(deleted("pr_checks", "c-1")).await;
        until(&store, |s| s.pr_checks(PR_248).len() == 2).await;
        store.close();
    }

    fn set_pr_checks(state: &MockState, rows: Vec<v1::PrCheck>) {
        state.responses.lock().list_pr_checks = Some(Ok(v1::ListPrChecksResponse {
            rows,
            ..Default::default()
        }));
    }

    fn pr_check_ids(store: &AkortStore, pr_id: &str) -> Vec<String> {
        let snapshot = store.snapshot();
        ids(&snapshot.pr_checks(pr_id), |c| rid_of(&c.r#ref))
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn an_older_scoped_refresh_cannot_drop_rows_a_newer_global_snapshot_added() {
        let (client, state) = mock_with_state();
        let store = started(client).await;
        set_pr_checks(&state, vec![pr_check("c-1", PR_248, "a", 1)]);
        let release = state.hold_read("list_pr_checks");
        let calls = state.call_count("list_pr_checks");
        let older = tokio::spawn(store.pr_checks(PR_248));
        state.wait_for_calls("list_pr_checks", calls + 1).await;

        set_pr_checks(
            &state,
            vec![
                pr_check("c-1", PR_248, "a", 1),
                pr_check("c-2", PR_248, "b", 1),
            ],
        );
        store.open_interest(InterestSpec {
            interest_id: "checks-all".into(),
            collection: Collection::PrChecks,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
        until(&store, |s| live(s, "checks-all")).await;
        assert_eq!(pr_check_ids(&store, PR_248), ["c-1", "c-2"]);

        release.send(()).unwrap();
        let stale = older.await.unwrap().unwrap();
        assert_eq!(stale.rows.len(), 1, "the older read returns what it read");
        assert_eq!(
            pr_check_ids(&store, PR_248),
            ["c-1", "c-2"],
            "the older scoped read never lands over the newer global snapshot"
        );
        store.close();
    }

    #[tokio::test]
    async fn an_older_scoped_refresh_cannot_overwrite_a_newer_one_of_the_same_scope() {
        let (client, state) = mock_with_state();
        let store = started(client).await;
        set_pr_checks(&state, vec![pr_check("c-1", PR_248, "a", 1)]);
        let release = state.hold_read("list_pr_checks");
        let calls = state.call_count("list_pr_checks");
        let older = tokio::spawn(store.pr_checks(PR_248));
        state.wait_for_calls("list_pr_checks", calls + 1).await;

        set_pr_checks(
            &state,
            vec![
                pr_check("c-1", PR_248, "a", 1),
                pr_check("c-2", PR_248, "b", 1),
            ],
        );
        store.pr_checks(PR_248).await.unwrap();
        assert_eq!(pr_check_ids(&store, PR_248), ["c-1", "c-2"]);

        release.send(()).unwrap();
        older.await.unwrap().unwrap();
        assert_eq!(
            pr_check_ids(&store, PR_248),
            ["c-1", "c-2"],
            "the older scoped read never lands over the newer one"
        );
        store.close();
    }

    #[tokio::test]
    async fn pr_threads_and_changes_snapshot_refresh_and_delete() {
        let (client, state) = mock_with_state();
        state.page_size.store(2, Ordering::SeqCst);
        {
            let mut r = state.responses.lock();
            r.list_threads = Some(Ok(v1::ListThreadsResponse {
                rows: vec![
                    pr_thread("t-3", PR_248, 1),
                    pr_thread("t-1", PR_248, 1),
                    pr_thread("t-2", PR_248, 1),
                    pr_thread("t-x", PR_193, 1),
                ],
                ..Default::default()
            }));
            r.list_changes = Some(Ok(v1::ListChangesResponse {
                rows: vec![
                    changed_file("f-1", PR_248, "src/z.rs", 1),
                    changed_file("f-2", PR_248, "src/a.rs", 1),
                    changed_file("f-3", PR_248, "src/a.rs", 1),
                    changed_file("f-x", PR_193, "src/other.rs", 1),
                ],
                ..Default::default()
            }));
        }
        let store = started(client).await;
        for (id, collection) in [
            ("threads", Collection::PrThreads),
            ("changes", Collection::PrChanges),
        ] {
            store.open_interest(InterestSpec {
                interest_id: id.into(),
                collection,
                target: v1::Target {
                    entity_id: Some(PR_248.into()),
                    ..Default::default()
                },
                filter: String::new(),
                page_size: 2,
            });
        }
        let s = until(&store, |s| live(s, "threads") && live(s, "changes")).await;
        assert_eq!(
            page_tokens(&state, "list_threads", |r: v1::ListThreadsRequest| r.window),
            ["", "2"]
        );
        assert_eq!(
            page_tokens(&state, "list_changes", |r: v1::ListChangesRequest| r.window),
            ["", "2"]
        );
        assert_eq!(
            ids(&s.pr_threads(PR_248), |t| rid_of(&t.r#ref)),
            ["t-1", "t-2", "t-3"]
        );
        assert_eq!(
            ids(&s.pr_changes(PR_248), |f| rid_of(&f.r#ref)),
            ["f-2", "f-3", "f-1"],
            "sorted by path then id"
        );
        assert_eq!(s.rejected_malformed_events, 2);

        state.responses.lock().list_threads = Some(Ok(v1::ListThreadsResponse {
            rows: vec![pr_thread("t-2", PR_248, 2), pr_thread("t-4", PR_248, 1)],
            ..Default::default()
        }));
        let listed = store.pr_threads(PR_248).await.unwrap();
        assert!(listed.complete);
        assert_eq!(
            ids(&store.snapshot().pr_threads(PR_248), |t| rid_of(&t.r#ref)),
            ["t-2", "t-4"]
        );
        state.responses.lock().list_threads = Some(Ok(v1::ListThreadsResponse {
            rows: vec![
                pr_thread("t-5", PR_248, 1),
                pr_thread("t-6", PR_248, 1),
                pr_thread("t-7", PR_248, 1),
            ],
            ..Default::default()
        }));
        store.pr_threads_from(PR_248, "2").await.unwrap();
        assert_eq!(
            ids(&store.snapshot().pr_threads(PR_248), |t| rid_of(&t.r#ref)),
            ["t-2", "t-4", "t-7"]
        );

        state.responses.lock().list_changes = Some(Ok(v1::ListChangesResponse {
            rows: vec![
                changed_file("f-1", PR_248, "src/z.rs", 2),
                changed_file("f-bad", PR_248, "", 1),
            ],
            ..Default::default()
        }));
        let listed = store.pr_changes(PR_248).await.unwrap();
        assert_eq!(listed.rows.len(), 1, "the malformed file is dropped");
        let s = store.snapshot();
        assert_eq!(ids(&s.pr_changes(PR_248), |f| rid_of(&f.r#ref)), ["f-1"]);
        assert_eq!(s.rejected_malformed_events, 3);
        state.responses.lock().list_changes = Some(Ok(v1::ListChangesResponse {
            rows: vec![
                changed_file("f-0", PR_248, "src/a.rs", 1),
                changed_file("f-9", PR_248, "src/b.rs", 1),
                changed_file("f-8", PR_248, "src/c.rs", 1),
            ],
            ..Default::default()
        }));
        store.pr_changes_from(PR_248, "2").await.unwrap();
        assert_eq!(
            ids(&store.snapshot().pr_changes(PR_248), |f| rid_of(&f.r#ref)),
            ["f-8", "f-1"]
        );

        state.emit(deleted("review_thread", "t-2")).await;
        state.emit(deleted("pr_change", "f-1")).await;
        let s = until(&store, |s| {
            s.pr_threads(PR_248).len() == 2 && s.pr_changes(PR_248).len() == 1
        })
        .await;
        assert_eq!(ids(&s.pr_changes(PR_248), |f| rid_of(&f.r#ref)), ["f-8"]);
        assert!(store.pr_threads("").await.is_err());
        assert!(store.pr_changes_from("", "2").await.is_err());
        store.close();
    }

    #[tokio::test]
    async fn pr_hunks_and_markers_snapshot_refresh_and_delete() {
        let (client, state) = mock_with_state();
        state.page_size.store(2, Ordering::SeqCst);
        {
            let mut r = state.responses.lock();
            r.list_hunks = Some(Ok(v1::ListHunksResponse {
                rows: vec![
                    hunk("h-3", "file-1", 2, 1),
                    hunk("h-1", "file-1", 0, 1),
                    hunk("h-2", "file-1", 0, 1),
                    hunk("h-x", "file-2", 0, 1),
                ],
                ..Default::default()
            }));
            r.list_markers = Some(Ok(v1::ListMarkersResponse {
                rows: vec![
                    marker("m-3", THREAD_COORDINATOR, 2, 1),
                    marker("m-1", THREAD_COORDINATOR, 1, 1),
                    marker("m-2", THREAD_COORDINATOR, 1, 1),
                    marker("m-x", "thread-other", 1, 1),
                ],
                ..Default::default()
            }));
        }
        let store = started(client).await;
        store.open_interest(InterestSpec {
            interest_id: "hunks".into(),
            collection: Collection::PrHunks,
            target: v1::Target {
                entity_id: Some("file-1".into()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 2,
        });
        store.open_interest(InterestSpec {
            interest_id: "markers".into(),
            collection: Collection::Markers,
            target: v1::Target {
                thread_id: Some(THREAD_COORDINATOR.into()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 2,
        });
        let s = until(&store, |s| live(s, "hunks") && live(s, "markers")).await;
        let requests: Vec<v1::ListHunksRequest> = state
            .recorded("list_hunks")
            .iter()
            .map(|p| decode(p))
            .collect();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.file_id == "file-1"));
        assert_eq!(
            page_tokens(&state, "list_markers", |r: v1::ListMarkersRequest| r.window),
            ["", "2"]
        );
        assert_eq!(
            ids(&s.pr_hunks("file-1"), |h| rid_of(&h.r#ref)),
            ["h-1", "h-2", "h-3"],
            "sorted by ordinal then id"
        );
        assert_eq!(
            ids(&s.thread_markers(THREAD_COORDINATOR), |m| rid_of(&m.r#ref)),
            ["m-1", "m-2", "m-3"]
        );
        assert!(s.pr_hunks("file-2").is_empty());
        assert!(s.thread_markers("thread-other").is_empty());
        assert_eq!(s.rejected_malformed_events, 2);

        let mut unlabeled = marker("m-bad", THREAD_COORDINATOR, 1, 1);
        unlabeled.label.clear();
        state.responses.lock().list_markers = Some(Ok(v1::ListMarkersResponse {
            rows: vec![
                marker("m-2", THREAD_COORDINATOR, 1, 2),
                unlabeled,
                marker("m-4", THREAD_COORDINATOR, 3, 1),
            ],
            ..Default::default()
        }));
        let listed = store.markers(THREAD_COORDINATOR).await.unwrap();
        assert_eq!(listed.rows.len(), 2);
        let s = store.snapshot();
        assert_eq!(
            ids(&s.thread_markers(THREAD_COORDINATOR), |m| rid_of(&m.r#ref)),
            ["m-2", "m-4"]
        );
        assert_eq!(s.rejected_malformed_events, 3);
        state.responses.lock().list_markers = Some(Ok(v1::ListMarkersResponse {
            rows: vec![
                marker("m-5", THREAD_COORDINATOR, 0, 1),
                marker("m-6", THREAD_COORDINATOR, 4, 1),
                marker("m-7", THREAD_COORDINATOR, 5, 1),
            ],
            ..Default::default()
        }));
        store.markers_from(THREAD_COORDINATOR, "2").await.unwrap();
        assert_eq!(
            ids(&store.snapshot().thread_markers(THREAD_COORDINATOR), |m| {
                rid_of(&m.r#ref)
            }),
            ["m-2", "m-4", "m-7"]
        );

        state.responses.lock().list_hunks = Some(Ok(v1::ListHunksResponse {
            rows: vec![hunk("h-1", "file-1", 0, 3), hunk("h-4", "file-1", 4, 1)],
            ..Default::default()
        }));
        store.pr_hunks("file-1").await.unwrap();
        assert_eq!(
            ids(&store.snapshot().pr_hunks("file-1"), |h| rid_of(&h.r#ref)),
            ["h-1", "h-4"]
        );
        state.responses.lock().list_hunks = Some(Ok(v1::ListHunksResponse {
            rows: vec![
                hunk("h-5", "file-1", 5, 1),
                hunk("h-6", "file-1", 6, 1),
                hunk("h-7", "file-1", 7, 1),
            ],
            ..Default::default()
        }));
        store.pr_hunks_from("file-1", "2").await.unwrap();
        assert_eq!(store.snapshot().pr_hunks("file-1").len(), 3);

        state.emit(deleted("hunk", "h-1")).await;
        state.emit(deleted("markers", "m-2")).await;
        let s = until(&store, |s| {
            s.pr_hunks("file-1").len() == 2 && s.thread_markers(THREAD_COORDINATOR).len() == 2
        })
        .await;
        assert_eq!(
            ids(&s.pr_hunks("file-1"), |h| rid_of(&h.r#ref)),
            ["h-4", "h-7"]
        );
        assert!(store.pr_hunks("").await.is_err());
        assert!(store.markers_from("", "2").await.is_err());
        store.close();
    }

    fn valid_scheduled_task(id: &str, project_id: &str, rev: u64) -> v1::ScheduledTask {
        v1::ScheduledTask {
            id: id.into(),
            project_id: project_id.into(),
            title: format!("Task {id}"),
            prompt: "Run checks".into(),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 60_000 },
                )),
            }),
            enabled: true,
            last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
            revision: rev,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn scheduled_tasks_stale_refresh_preserves_live_creates_and_deletions() {
        let (client, state) = mock_with_state();
        let task_a = valid_scheduled_task("task-a", "proj-1", 1);
        let task_b = valid_scheduled_task("task-b", "proj-1", 1);
        let task_c = valid_scheduled_task("task-c", "proj-1", 1);
        let cursor = |c: u64| {
            Some(v1::Cursor {
                environment_id: ENV_LOCAL.into(),
                stream_epoch: "epoch-1".into(),
                cursor: c,
            })
        };

        state.cursor.store(1, Ordering::SeqCst);
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_a.clone()],
            page: None,
            at: cursor(1),
        }));

        let store = started(client).await;
        until(&store, |s| s.scheduled_tasks.contains_key("task-a")).await;

        // Start a refresh that captures `[task_a]` at cursor 1, then pause it in flight.
        let release_stale = state.hold_read("list_scheduled_tasks");
        let calls_before = state.call_count("list_scheduled_tasks");
        let stale_refresh = tokio::spawn({
            let store = store.clone();
            async move { store.refresh_scheduled_tasks(Some("proj-1")).await }
        });
        state
            .wait_for_calls("list_scheduled_tasks", calls_before + 1)
            .await;

        // While the refresh is in flight, live stream creates `task-b` (cursor 2) and deletes `task-a` (cursor 3).
        state
            .emit(v1::event::Change::ScheduledTask(task_b.clone()))
            .await;
        until(&store, |s| s.scheduled_tasks.contains_key("task-b")).await;

        state
            .emit(v1::event::Change::Deleted(v1::Ref {
                kind: "scheduled_task".into(),
                id: "task-a".into(),
                revision: 2,
                environment_id: ENV_LOCAL.into(),
            }))
            .await;
        until(&store, |s| !s.scheduled_tasks.contains_key("task-a")).await;

        // Release the stale cursor-1 response: it must neither erase `task-b` nor resurrect `task-a`.
        release_stale.send(()).unwrap();
        let stale_listed = stale_refresh.await.unwrap().unwrap();
        assert_eq!(stale_listed.rows.len(), 1);
        let snap = store.snapshot();
        assert!(
            snap.scheduled_tasks.contains_key("task-b"),
            "stale refresh must not erase newly created task-b"
        );
        assert!(
            !snap.scheduled_tasks.contains_key("task-a"),
            "stale refresh must not resurrect deleted task-a"
        );

        // A subsequent refresh at cursor 4 (>= committed cursor 3) installs cleanly.
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_b.clone(), task_c.clone()],
            page: None,
            at: cursor(4),
        }));
        let fresh = store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
        assert_eq!(fresh.rows.len(), 2);
        let snap = store.snapshot();
        assert!(snap.scheduled_tasks.contains_key("task-b"));
        assert!(snap.scheduled_tasks.contains_key("task-c"));
        assert!(!snap.scheduled_tasks.contains_key("task-a"));
        store.close();
    }

    #[tokio::test]
    async fn scheduled_tasks_stale_project_refresh_preserves_filtered_live_updates() {
        let (client, state) = mock_with_state();
        let task_old = valid_scheduled_task("task-old", "proj-1", 1);
        let task_new = valid_scheduled_task("task-new", "proj-1", 1);
        let task_fresh = valid_scheduled_task("task-fresh", "proj-1", 1);
        let cursor = |c: u64| {
            Some(v1::Cursor {
                environment_id: ENV_LOCAL.into(),
                stream_epoch: "epoch-1".into(),
                cursor: c,
            })
        };

        state.cursor.store(1, Ordering::SeqCst);
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_old.clone()],
            page: None,
            at: cursor(1),
        }));

        // Prefix-filtered project interest does not advance the full-coverage project watermark.
        let store = AkortStore::new(client, scope());
        store.open_interest(InterestSpec {
            interest_id: "sched-filtered".into(),
            collection: Collection::ScheduledTasks,
            target: v1::Target {
                project_id: Some("proj-1".into()),
                ..Default::default()
            },
            filter: "task-".into(),
            page_size: 0,
        });
        store.start();
        until(&store, |s| {
            live(s, "sched-filtered") && s.scheduled_tasks.contains_key("task-old")
        })
        .await;

        // Capture a project-scoped refresh at C0=1 containing `[task-old]` and pause it in flight.
        let release_stale = state.hold_read("list_scheduled_tasks");
        let calls_before = state.call_count("list_scheduled_tasks");
        let stale_refresh = tokio::spawn({
            let store = store.clone();
            async move { store.refresh_scheduled_tasks(Some("proj-1")).await }
        });
        state
            .wait_for_calls("list_scheduled_tasks", calls_before + 1)
            .await;

        // Live create at C1=2 and live delete at C2=3 arrive over the filtered interest.
        state
            .emit_for(
                "sched-filtered",
                v1::event::Change::ScheduledTask(task_new.clone()),
            )
            .await;
        until(&store, |s| s.scheduled_tasks.contains_key("task-new")).await;

        state
            .emit_for(
                "sched-filtered",
                v1::event::Change::Deleted(v1::Ref {
                    kind: "scheduled_task".into(),
                    id: "task-old".into(),
                    revision: 2,
                    environment_id: ENV_LOCAL.into(),
                }),
            )
            .await;
        until(&store, |s| !s.scheduled_tasks.contains_key("task-old")).await;

        // Delivering the stale C0=1 project refresh must not erase task-new or resurrect task-old.
        release_stale.send(()).unwrap();
        let stale_listed = stale_refresh.await.unwrap().unwrap();
        assert_eq!(stale_listed.rows.len(), 1);
        let snap = store.snapshot();
        assert!(
            snap.scheduled_tasks.contains_key("task-new"),
            "stale project refresh must not erase filtered live create"
        );
        assert!(
            !snap.scheduled_tasks.contains_key("task-old"),
            "stale project refresh must not resurrect filtered live delete"
        );

        // Stale empty project refresh at C0=1 also preserves task-new.
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![],
            page: None,
            at: cursor(1),
        }));
        store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
        assert!(
            store.snapshot().scheduled_tasks.contains_key("task-new"),
            "stale empty project refresh must not erase task-new"
        );

        // Stale global refresh at C0=1 also preserves task-new and does not resurrect task-old.
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_old.clone()],
            page: None,
            at: cursor(1),
        }));
        store.refresh_scheduled_tasks(None).await.unwrap();
        let snap = store.snapshot();
        assert!(snap.scheduled_tasks.contains_key("task-new"));
        assert!(!snap.scheduled_tasks.contains_key("task-old"));

        // Fresh project refresh at C3=4 installs cleanly.
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_new.clone(), task_fresh.clone()],
            page: None,
            at: cursor(4),
        }));
        store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
        let snap = store.snapshot();
        assert!(snap.scheduled_tasks.contains_key("task-new"));
        assert!(snap.scheduled_tasks.contains_key("task-fresh"));
        assert!(!snap.scheduled_tasks.contains_key("task-old"));
        store.close();
    }

    #[tokio::test]
    async fn scheduled_tasks_filtered_replay_gap_prunes_deleted_and_preserves_outside_and_newer() {
        let (client, state) = mock_with_state();
        let task_gap_del = valid_scheduled_task("task-gap-del", "proj-1", 1);
        let other_keep = valid_scheduled_task("other-keep", "proj-1", 1);
        let task_newer = valid_scheduled_task("task-newer", "proj-1", 1);
        let other_at_4 = valid_scheduled_task("other-at-4", "proj-1", 1);
        let cursor = |c: u64| {
            Some(v1::Cursor {
                environment_id: ENV_LOCAL.into(),
                stream_epoch: "epoch-1".into(),
                cursor: c,
            })
        };

        state.cursor.store(1, Ordering::SeqCst);
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_gap_del.clone()],
            page: None,
            at: cursor(1),
        }));

        let store = AkortStore::new(client, scope());
        store.open_interest(InterestSpec {
            interest_id: "sched-filtered".into(),
            collection: Collection::ScheduledTasks,
            target: v1::Target {
                project_id: Some("proj-1".into()),
                ..Default::default()
            },
            filter: "task-".into(),
            page_size: 0,
        });
        store.start();
        until(&store, |s| {
            live(s, "sched-filtered") && s.scheduled_tasks.contains_key("task-gap-del")
        })
        .await;

        // Seed a sibling task outside the `"task-"` prefix via a separate non-covering interest.
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![other_keep.clone()],
            page: None,
            at: cursor(1),
        }));
        store.open_interest(InterestSpec {
            interest_id: "sched-other".into(),
            collection: Collection::ScheduledTasks,
            target: v1::Target {
                project_id: Some("proj-1".into()),
                ..Default::default()
            },
            filter: "other-".into(),
            page_size: 0,
        });
        until(&store, |s| {
            live(s, "sched-other") && s.scheduled_tasks.contains_key("other-keep")
        })
        .await;

        // Simulate replay gap on `sched-filtered` where `task-gap-del` was deleted before C_gap=5.
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![],
            page: None,
            at: cursor(5),
        }));
        let release_gap_snap = state.hold_read("list_scheduled_tasks");
        let calls_before = state.call_count("list_scheduled_tasks");
        let subs_before = state.subscribes.lock().len();
        let gen_before = store
            .snapshot()
            .interest("sched-filtered")
            .expect("sched-filtered status")
            .generation;

        let tx = state.events.lock().clone().expect("sync stream open");
        tx.send(Ok(v1::ServerFrame {
            frame: Some(v1::server_frame::Frame::Gap(v1::GapFrame {
                interest_id: "sched-filtered".into(),
                generation: gen_before,
                from_cursor: 1,
                to_cursor: 5,
                reason: "replay_gap".into(),
            })),
        }))
        .await
        .expect("deliver gap");

        state.wait_for_subscribes(subs_before + 1).await;
        state
            .wait_for_calls("list_scheduled_tasks", calls_before + 1)
            .await;

        // While the replacement snapshot at C_gap=5 is in flight, a newer live delta arrives at
        // C_newer=6 on the matching `sched-filtered` interest (buffered until snapshot install).
        state.cursor.store(5, Ordering::SeqCst);
        state
            .emit_for(
                "sched-filtered",
                v1::event::Change::ScheduledTask(task_newer.clone()),
            )
            .await;

        // Release the replacement snapshot at C_gap=5 and wait for `sched-filtered` to return to Live.
        release_gap_snap.send(()).unwrap();
        until(&store, move |s| {
            s.interest("sched-filtered").is_some_and(|i| {
                i.generation > gen_before
                    && i.phase == InterestPhase::Live
                    && i.applied_cursor.is_some()
            }) && s.scheduled_tasks.contains_key("task-newer")
        })
        .await;

        let snap = store.snapshot();
        assert!(
            !snap.scheduled_tasks.contains_key("task-gap-del"),
            "task-gap-del inside (proj-1, \"task-\") must be pruned across replay gap"
        );
        assert!(
            snap.scheduled_tasks.contains_key("other-keep"),
            "other-keep outside \"task-\" prefix filter must not be pruned"
        );
        assert!(
            snap.scheduled_tasks.contains_key("task-newer"),
            "task-newer with live upsert at C_newer=6 > C_gap=5 must be preserved"
        );

        // A delayed project refresh at cursor 4 must NOT resurrect `task-gap-del` or any unseen
        // `task-` row covered by the complete prefix snapshot at cursor 5, while unrelated rows
        // (`other-at-4`) outside `"task-"` still merge cleanly.
        let task_unseen_at_4 = valid_scheduled_task("task-unseen-at-4", "proj-1", 1);
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![
                other_keep.clone(),
                other_at_4.clone(),
                task_gap_del.clone(),
                task_unseen_at_4.clone(),
            ],
            page: None,
            at: cursor(4),
        }));
        store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
        let snap = store.snapshot();
        assert!(
            snap.scheduled_tasks.contains_key("other-at-4"),
            "covering refresh at cursor 4 must not be rejected by prefix-only snapshot at cursor 5"
        );
        assert!(snap.scheduled_tasks.contains_key("other-keep"));
        assert!(snap.scheduled_tasks.contains_key("task-newer"));
        assert!(
            !snap.scheduled_tasks.contains_key("task-gap-del"),
            "delayed project refresh at cursor 4 must not resurrect task pruned at cursor 5"
        );
        assert!(
            !snap.scheduled_tasks.contains_key("task-unseen-at-4"),
            "delayed project refresh at cursor 4 must not resurrect unseen task inside newer prefix filter"
        );
        store.close();
    }

    #[tokio::test]
    async fn project_scoped_all_snapshot_populates_scheduled_tasks_and_advances_watermark() {
        let (client, state) = mock_with_state();
        let task_p1 = valid_scheduled_task("task-p1", "proj-1", 1);
        let task_p2 = valid_scheduled_task("task-p2", "proj-2", 1);
        let task_p2_extra = valid_scheduled_task("task-p2-extra", "proj-2", 1);
        let task_stale = valid_scheduled_task("task-stale", "proj-1", 1);
        let task_fresh = valid_scheduled_task("task-fresh", "proj-1", 1);
        let cursor = |c: u64| {
            Some(v1::Cursor {
                environment_id: ENV_LOCAL.into(),
                stream_epoch: "epoch-1".into(),
                cursor: c,
            })
        };

        let store = AkortStore::new(client, scope());
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_p2.clone()],
            page: None,
            at: cursor(1),
        }));
        store.refresh_scheduled_tasks(Some("proj-2")).await.unwrap();

        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_p1.clone(), task_p2_extra.clone()],
            page: None,
            at: cursor(5),
        }));
        let calls_before = state.call_count("list_scheduled_tasks");
        store.open_interest(InterestSpec {
            interest_id: "all-proj-1".into(),
            collection: Collection::All,
            target: v1::Target {
                project_id: Some("proj-1".into()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 0,
        });
        store.start();
        until(&store, |s| {
            live(s, "all-proj-1") && s.scheduled_tasks.contains_key("task-p1")
        })
        .await;

        assert_eq!(state.call_count("list_scheduled_tasks"), calls_before + 1);
        let req: v1::ListScheduledTasksRequest = last_decoded(&state, "list_scheduled_tasks");
        assert_eq!(req.project_id.as_deref(), Some("proj-1"));
        assert_eq!(req.scheduled_task_id, None);
        assert_eq!(req.enabled_only, None);
        assert_eq!(
            req.window.unwrap().target.unwrap().project_id.as_deref(),
            Some("proj-1")
        );

        let snap = store.snapshot();
        assert!(
            snap.scheduled_tasks.contains_key("task-p1"),
            "project-scoped All initial snapshot must populate existing proj-1 tasks"
        );
        assert!(
            snap.scheduled_tasks.contains_key("task-p2"),
            "project-scoped All initial snapshot must not prune proj-2 tasks"
        );
        assert!(
            !snap.scheduled_tasks.contains_key("task-p2-extra"),
            "project-scoped All initial snapshot must exclude other projects' tasks"
        );

        store.close_interest("all-proj-1");
        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_stale.clone()],
            page: None,
            at: cursor(4),
        }));
        store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
        let snap = store.snapshot();
        assert!(snap.scheduled_tasks.contains_key("task-p1"));
        assert!(
            !snap.scheduled_tasks.contains_key("task-stale"),
            "stale proj-1 refresh at cursor 4 must be rejected by watermark advanced at cursor 5"
        );

        state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
            rows: vec![task_p1.clone(), task_fresh.clone()],
            page: None,
            at: cursor(6),
        }));
        store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
        let snap = store.snapshot();
        assert!(snap.scheduled_tasks.contains_key("task-p1"));
        assert!(snap.scheduled_tasks.contains_key("task-fresh"));
        assert!(snap.scheduled_tasks.contains_key("task-p2"));
        assert!(!snap.scheduled_tasks.contains_key("task-stale"));
        store.close();
    }

    #[tokio::test]
    async fn scheduled_tasks_row_budget_wire_validation_and_live_upsert_cap() {
        // P1 #7: a valid maximum-size task passes admission; an oversized task is rejected.
        let mut snap = StoreSnapshot::default();
        let max_valid = v1::ScheduledTask {
            id: "sched-max-valid-0001".into(),
            project_id: "proj-max-valid-0001".into(),
            bound_mission_id: Some("mission-max-valid-0001".into()),
            title: "t".repeat(akort_proto::MAX_SCHEDULE_TITLE_BYTES),
            prompt: "p".repeat(akort_proto::MAX_SCHEDULE_PROMPT_BYTES),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "0 9 * * 1-5".into(),
                    timezone: "z".repeat(akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES),
                })),
            }),
            enabled: true,
            last_run_status: Some(v1::ScheduledTaskRunStatus::Failed as i32),
            last_run_mission_id: Some("mission-last-run-0001".into()),
            last_error: Some("e".repeat(akort_proto::MAX_SCHEDULE_ERROR_BYTES)),
            client_request_id: "0195f2c0-0000-7000-8000-000000000001".into(),
            revision: 1,
            ..Default::default()
        };
        snap.apply_change(v1::event::Change::ScheduledTask(max_valid.clone()));
        assert_eq!(snap.rejected_malformed_events, 0);
        assert!(snap.scheduled_tasks.contains_key(&max_valid.id));

        let mut oversized = max_valid.clone();
        oversized.id = "sched-oversized".into();
        oversized.prompt = "p".repeat(akort_proto::MAX_SCHEDULE_TASK_RECORD_BYTES + 1);
        snap.apply_change(v1::event::Change::ScheduledTask(oversized));
        assert_eq!(snap.rejected_malformed_events, 1);
        assert!(!snap.scheduled_tasks.contains_key("sched-oversized"));

        // P2 F1009: reject missing trigger, missing trigger kind, unknown run status, and >7 weekdays.
        let mut no_trigger = valid_scheduled_task("sched-no-trigger", "proj-1", 1);
        no_trigger.trigger = None;
        snap.apply_change(v1::event::Change::ScheduledTask(no_trigger));
        assert_eq!(snap.rejected_malformed_events, 2);
        assert!(!snap.scheduled_tasks.contains_key("sched-no-trigger"));

        let mut empty_trigger = valid_scheduled_task("sched-empty-trigger", "proj-1", 1);
        empty_trigger.trigger = Some(v1::ScheduledTaskTrigger { kind: None });
        snap.apply_change(v1::event::Change::ScheduledTask(empty_trigger));
        assert_eq!(snap.rejected_malformed_events, 3);
        assert!(!snap.scheduled_tasks.contains_key("sched-empty-trigger"));

        let mut bad_status = valid_scheduled_task("sched-bad-status", "proj-1", 1);
        bad_status.last_run_status = Some(99);
        snap.apply_change(v1::event::Change::ScheduledTask(bad_status));
        assert_eq!(snap.rejected_malformed_events, 4);
        assert!(!snap.scheduled_tasks.contains_key("sched-bad-status"));

        let mut missing_status = valid_scheduled_task("sched-missing-status", "proj-1", 1);
        missing_status.last_run_status = None;
        snap.apply_change(v1::event::Change::ScheduledTask(missing_status));
        assert_eq!(snap.rejected_malformed_events, 5);
        assert!(!snap.scheduled_tasks.contains_key("sched-missing-status"));

        let mut too_many_weekdays = valid_scheduled_task("sched-bad-weekdays", "proj-1", 1);
        too_many_weekdays.trigger = Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                v1::FixedTimeTrigger {
                    time_of_day: "09:00".into(),
                    weekdays: vec![0, 1, 2, 3, 4, 5, 6, 7],
                    timezone: "UTC".into(),
                },
            )),
        });
        snap.apply_change(v1::event::Change::ScheduledTask(too_many_weekdays));
        assert_eq!(snap.rejected_malformed_events, 6);
        assert!(!snap.scheduled_tasks.contains_key("sched-bad-weekdays"));

        // P2 F1014: live upserts enforce the 1,024-row cap.
        const MAX_ROWS: usize = 1024;
        let mut capped = StoreSnapshot::default();
        for i in 0..=MAX_ROWS {
            let task = valid_scheduled_task(&format!("sched-{i:04}"), "proj-1", 1);
            capped.apply_change(v1::event::Change::ScheduledTask(task));
        }
        assert_eq!(capped.rejected_malformed_events, 0);
        assert_eq!(capped.scheduled_tasks.len(), MAX_ROWS);
        assert!(!capped.scheduled_tasks.contains_key("sched-0000"));
        assert!(
            capped
                .scheduled_tasks
                .contains_key(&format!("sched-{MAX_ROWS:04}"))
        );
    }
}

/// Wave 4 review fixes against an in-process `akortd` over loopback gRPC (`GrpcTransport` + `AkortStore`).
mod real_daemon {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use akort_client::shadow::atlas::{ENV_LOCAL, NODE_MAP_VIEW, NODE_POSITION_EVENT};
    use akort_client::{
        AkortClient, AkortStore, BackendMode, ClientError, ConnectionState, DeviceScope, GrpcAuth,
        InterestPhase, StoreSnapshot, connect_with_auth, v1,
    };
    use akort_daemon::fixture::ids;
    use akort_daemon::{AkortDaemon, DaemonConfig, DaemonError};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use crate::common::{DEVICE, issue_code, phase, scope, target, until};

    const ROLE: &str = "implementer";
    const MODEL: &str = "gpt-6.3-astra";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Live {
        daemon: Arc<AkortDaemon>,
        endpoint: String,
        stop: Option<oneshot::Sender<()>>,
        server: Option<JoinHandle<Result<(), DaemonError>>>,
        _dir: TempDir,
    }

    impl Live {
        async fn start() -> Self {
            let dir = TempDir::new("store-live");
            let daemon = AkortDaemon::open(
                DaemonConfig::new(&dir.0)
                    .with_atlas_seed()
                    .with_trusted_local_device(Some(DEVICE.to_owned())),
            )
            .expect("open seeded daemon");
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback");
            let endpoint = format!("grpc://{}", listener.local_addr().expect("local addr"));
            let (stop, stopped) = oneshot::channel::<()>();
            let server = tokio::spawn(akort_daemon::serve_with_shutdown(
                listener,
                daemon.clone(),
                async {
                    let _ = stopped.await;
                },
            ));
            Self {
                daemon,
                endpoint,
                stop: Some(stop),
                server: Some(server),
                _dir: dir,
            }
        }

        async fn client(&self, auth: GrpcAuth) -> Arc<dyn AkortClient> {
            let connected = connect_with_auth(
                BackendMode::parse(&self.endpoint).expect("grpc endpoint"),
                Some(auth),
            )
            .await
            .expect("connect");
            assert!(connected.shadow.is_none(), "gRPC never carries Shadow");
            connected.client
        }

        fn node(&self, node_id: &str) -> v1::PlanNode {
            self.daemon
                .read(|s| s.get::<v1::PlanNode>(node_id).cloned())
                .expect("plan node")
        }
    }

    impl Drop for Live {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(server) = self.server.take() {
                server.abort();
            }
            self.daemon.shutdown();
        }
    }

    fn live(snapshot: &StoreSnapshot, interest: &str) -> bool {
        snapshot
            .interest(interest)
            .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
    }

    async fn environment_store(client: Arc<dyn AkortClient>, scope: DeviceScope) -> AkortStore {
        let store = AkortStore::new(client, scope);
        store.open_environment_interest();
        store.start();
        until(&store, |s| live(s, "environment")).await;
        store
    }

    fn completed(result: Result<v1::Receipt, ClientError>, what: &str) -> v1::Receipt {
        let receipt = result.unwrap_or_else(|error| panic!("{what}: {error:?}"));
        assert_eq!(
            phase(&receipt),
            v1::ReceiptPhase::Completed,
            "{what}: {receipt:?}"
        );
        receipt
    }

    fn revision_conflict(result: Result<v1::Receipt, ClientError>, what: &str) {
        match result {
            Ok(receipt) => {
                assert_ne!(
                    phase(&receipt),
                    v1::ReceiptPhase::Completed,
                    "{what}: {receipt:?}"
                );
                assert_eq!(
                    issue_code(&receipt),
                    Some(v1::IssueCode::RevisionConflict),
                    "{what}: {receipt:?}"
                );
            }
            Err(ClientError::Conflict(_)) => {}
            Err(other) => panic!("{what}: expected a revision conflict, got {other:?}"),
        }
    }

    fn make_repo(root: &Path) -> String {
        std::fs::create_dir_all(root.join(".git")).expect("git dir");
        std::fs::create_dir_all(root.join("src")).expect("src dir");
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("source file");
        std::fs::canonicalize(root)
            .expect("canonical repo")
            .to_string_lossy()
            .into_owned()
    }

    fn manifest_revision(store: &AkortStore, manifest_id: &str) -> u64 {
        store
            .snapshot()
            .import_manifests
            .get(manifest_id)
            .and_then(|m| m.r#ref.as_ref())
            .map_or(0, |r| r.revision)
    }

    async fn preview(store: &AkortStore, repo: &str) -> v1::Ref {
        let receipt = completed(
            store
                .preview_import(v1::Ref {
                    kind: "repo".into(),
                    id: repo.into(),
                    ..Default::default()
                })
                .await,
            "preview_import",
        );
        let manifest = receipt.result.expect("manifest ref");
        assert_eq!(manifest.kind, "imports");
        manifest
    }

    #[tokio::test]
    async fn f707_paired_non_owner_device_reaches_live_against_a_real_daemon() {
        let live_daemon = Live::start().await;
        let client = live_daemon
            .client(GrpcAuth::new(
                "principal-owner",
                ids::DEVICE_PHONE,
                ids::DEVICE_PHONE_CREDENTIAL,
            ))
            .await;
        let window = || {
            Some(v1::Window {
                target: Some(target()),
                ..Default::default()
            })
        };
        let denied = client
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: window(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(denied, Err(ClientError::Unauthorized(_))),
            "the daemon keeps account sources owner-only: {denied:?}"
        );
        let denied = client
            .get_update_status(v1::GetUpdateStatusRequest {
                target: Some(target()),
            })
            .await;
        assert!(
            matches!(denied, Err(ClientError::Unauthorized(_))),
            "the daemon keeps update status owner-only: {denied:?}"
        );

        let store = environment_store(
            client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "principal-owner".to_owned(),
                device_id: ids::DEVICE_PHONE.to_owned(),
            },
        )
        .await;
        let s = store.snapshot();
        assert_eq!(s.connection, ConnectionState::Live);
        assert!(!s.missions.is_empty(), "core collections hydrate");
        assert!(s.account_sources.is_empty());
        assert!(s.update_status.is_none());
        let paired_generation = s.interest("environment").unwrap().generation;

        let owner = GrpcAuth::owner(DEVICE, live_daemon.daemon.owner_session_token());
        let control = environment_store(live_daemon.client(owner).await, scope()).await;
        assert_eq!(
            paired_generation,
            control
                .snapshot()
                .interest("environment")
                .unwrap()
                .generation,
            "the paired device went live in the owner's first generation: no PermissionDenied rebase"
        );
        control.close();
        store.close();
    }

    #[tokio::test]
    async fn f708_f709_f710_owner_cas_transitions_succeed_against_a_real_daemon() {
        let live_daemon = Live::start().await;
        let owner = GrpcAuth::owner(DEVICE, live_daemon.daemon.owner_session_token());
        let client = live_daemon.client(owner).await;
        let store = environment_store(client.clone(), scope()).await;

        // F710: the store guards `policy.policy_revision` as `meta.expected_revision`.
        let initial = store.model_approval_policy(ROLE, MODEL).await.unwrap();
        assert_eq!(initial.policy_revision, 1);
        completed(
            store
                .set_model_approval_policy(v1::ModelApprovalPolicy {
                    require_owner_approval: false,
                    min_remaining_quota_pct: Some(20),
                    ..initial.clone()
                })
                .await,
            "set policy at revision 1",
        );
        let second = store.model_approval_policy(ROLE, MODEL).await.unwrap();
        assert_eq!(second.policy_revision, 2);
        assert!(!second.require_owner_approval);
        revision_conflict(
            store
                .set_model_approval_policy(v1::ModelApprovalPolicy {
                    require_owner_approval: true,
                    ..initial
                })
                .await,
            "stale policy revision 1",
        );
        let unchanged = store.model_approval_policy(ROLE, MODEL).await.unwrap();
        assert_eq!(unchanged, second, "the stale write changed nothing");
        completed(
            store
                .set_model_approval_policy(v1::ModelApprovalPolicy {
                    require_owner_approval: true,
                    min_remaining_quota_pct: None,
                    ..second
                })
                .await,
            "set policy at revision 2",
        );
        assert_eq!(
            store
                .model_approval_policy(ROLE, MODEL)
                .await
                .unwrap()
                .policy_revision,
            3
        );

        // F709: design decisions guard `structural_revision`, never the node's `revision`.
        let seeded = live_daemon.node(NODE_MAP_VIEW);
        assert_ne!(
            seeded.revision, seeded.structural_revision,
            "the seed separates the node's revisions"
        );
        let digest = "c".repeat(64);
        completed(
            store
                .attach_design_external(NODE_MAP_VIEW, "figma:map-view", &digest)
                .await,
            "attach design",
        );
        let gate = store.design_gate(NODE_MAP_VIEW).await.unwrap();
        assert_eq!(gate.state, Some(v1::DesignGateState::Pending as i32));
        let artifact_revision = gate.artifact.as_ref().expect("artifact").revision;
        let node = live_daemon.node(NODE_MAP_VIEW);
        assert_ne!(node.revision, node.structural_revision);
        let structural = node.structural_revision;
        until(&store, move |s| {
            s.plan_nodes
                .get(NODE_MAP_VIEW)
                .is_some_and(|n| n.structural_revision == structural)
        })
        .await;

        let wrong_guard = client
            .approve_design(v1::ApproveDesignRequest {
                meta: crate::common::meta(
                    v1::Target {
                        node_id: Some(NODE_MAP_VIEW.into()),
                        entity_id: Some(NODE_MAP_VIEW.into()),
                        ..target()
                    },
                    node.revision,
                ),
                artifact_revision,
                content_digest: digest.clone(),
            })
            .await;
        revision_conflict(wrong_guard, "approve guarded by node.revision");
        completed(
            store
                .approve_design(NODE_MAP_VIEW, structural, artifact_revision, &digest)
                .await,
            "approve design",
        );
        let gate = store.design_gate(NODE_MAP_VIEW).await.unwrap();
        assert_eq!(gate.state, Some(v1::DesignGateState::Approved as i32));

        let revised_digest = "d".repeat(64);
        completed(
            store
                .attach_design_external(NODE_MAP_VIEW, "figma:map-view-2", &revised_digest)
                .await,
            "attach second design",
        );
        let gate = store.design_gate(NODE_MAP_VIEW).await.unwrap();
        let revised_revision = gate.artifact.as_ref().expect("artifact").revision;
        assert!(revised_revision > artifact_revision);
        let structural = live_daemon.node(NODE_MAP_VIEW).structural_revision;
        until(&store, move |s| {
            s.plan_nodes
                .get(NODE_MAP_VIEW)
                .is_some_and(|n| n.structural_revision == structural)
        })
        .await;
        completed(
            store
                .revise_design(
                    NODE_MAP_VIEW,
                    structural,
                    revised_revision,
                    "tighten spacing",
                )
                .await,
            "revise design",
        );
        completed(
            store
                .waive_design_gate(NODE_MAP_VIEW, structural, "owner accepts the current map")
                .await,
            "waive design gate",
        );

        // F708: import transitions carry the manifest revision, explicit or cached.
        let source = TempDir::new("store-import-src");
        let repo = make_repo(&source.0.join("repo-a"));
        let manifest = preview(&store, &repo).await;
        store.refresh_imports().await.unwrap();
        assert_eq!(manifest_revision(&store, &manifest.id), 1);
        let cached = v1::Ref {
            revision: 0,
            environment_id: String::new(),
            ..manifest.clone()
        };
        completed(
            store
                .stage_import(cached.clone(), v1::DuplicatePolicy::Skip)
                .await,
            "stage import (cached revision)",
        );
        store.refresh_imports().await.unwrap();
        assert_eq!(manifest_revision(&store, &manifest.id), 2);
        revision_conflict(
            store
                .commit_import(v1::Ref {
                    revision: 1,
                    ..cached.clone()
                })
                .await,
            "commit with a stale explicit revision",
        );
        let committed = completed(
            store.commit_import(cached.clone()).await,
            "commit import (cached revision)",
        );
        let copy = committed.result.expect("copy ref");
        assert!(
            ["projects", "threads"].contains(&copy.kind.as_str()),
            "{copy:?}"
        );
        store.refresh_imports().await.unwrap();
        let revision = manifest_revision(&store, &manifest.id);
        assert_eq!(revision, 3);
        completed(
            store.remove_import(copy, revision).await,
            "remove import (explicit revision)",
        );

        let repo_b = make_repo(&source.0.join("repo-b"));
        let second = preview(&store, &repo_b).await;
        completed(
            store
                .stage_import(
                    v1::Ref {
                        revision: 1,
                        ..second.clone()
                    },
                    v1::DuplicatePolicy::Skip,
                )
                .await,
            "stage import (explicit revision)",
        );
        store.refresh_imports().await.unwrap();
        completed(
            store
                .cancel_import(v1::Ref {
                    revision: 0,
                    ..second
                })
                .await,
            "cancel import (cached revision)",
        );
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }

    #[tokio::test]
    async fn f727_f709_pre_attach_waiver_reads_back_and_stale_reviews_conflict_against_a_real_daemon()
     {
        let live_daemon = Live::start().await;
        let owner = GrpcAuth::owner(DEVICE, live_daemon.daemon.owner_session_token());
        let client = live_daemon.client(owner).await;
        let store = environment_store(client.clone(), scope()).await;
        let node_id = NODE_POSITION_EVENT;
        let waived_state = Some(v1::DesignGateState::Waived as i32);
        let reviewed = live_daemon.node(node_id).structural_revision;

        // F727: a waiver recorded before any artifact reads back as a sourceless gate.
        let waived = completed(
            store
                .waive_design_gate(node_id, reviewed, "pre-attach waiver")
                .await,
            "pre-attach waiver",
        );
        let gate = store
            .design_gate(node_id)
            .await
            .expect("a sourceless waived gate reads back");
        assert_eq!(gate.state, waived_state);
        let artifact = gate.artifact.as_ref().expect("the gate revision carrier");
        assert!(artifact.source.is_none());
        assert_eq!(artifact.revision, waived.revision);
        let s = store.snapshot();
        assert_eq!(s.design_gate(node_id), Some(&gate));
        assert!(
            s.design_artifacts.values().all(|a| a.source.is_some()),
            "no sourceless artifact is cached"
        );
        assert!(s.design_artifacts_for_node(node_id).is_empty());
        completed(
            store
                .revise_design(node_id, reviewed, artifact.revision, "revoke waiver")
                .await,
            "revoke the pre-attach waiver",
        );
        assert_ne!(
            store.design_gate(node_id).await.unwrap().state,
            waived_state
        );

        // F709: once the node's structure moves, the old reviewed revision conflicts instead of waiving the newer node.
        let node = live_daemon.node(node_id);
        completed(
            client
                .edit_node(v1::EditNodeRequest {
                    meta: crate::common::meta(
                        v1::Target {
                            node_id: Some(node_id.into()),
                            entity_id: Some(node_id.into()),
                            ..target()
                        },
                        node.revision,
                    ),
                    patch_ref: Some(v1::Ref {
                        kind: "exclusive_resource".into(),
                        id: "gpu-f709".into(),
                        ..Default::default()
                    }),
                })
                .await,
            "move the node's structure",
        );
        let moved = live_daemon.node(node_id).structural_revision;
        assert!(moved > reviewed);
        until(&store, move |s| {
            s.plan_nodes
                .get(node_id)
                .is_some_and(|n| n.structural_revision == moved)
        })
        .await;
        revision_conflict(
            store
                .waive_design_gate(node_id, reviewed, "stale review")
                .await,
            "waive at the stale reviewed revision",
        );
        assert_ne!(
            store.design_gate(node_id).await.unwrap().state,
            waived_state,
            "the stale waiver changed nothing"
        );
        completed(
            store
                .waive_design_gate(node_id, moved, "fresh review")
                .await,
            "waive at the current structural revision",
        );
        assert_eq!(
            store.design_gate(node_id).await.unwrap().state,
            waived_state
        );
        assert!(store.snapshot().pending.is_empty());
        store.close();
    }
}

#[tokio::test]
async fn scheduled_tasks_round_trip_and_stream_against_shadow() {
    let (client, _controls, store) = started().await;
    assert!(store.snapshot().scheduled_tasks.is_empty());

    let err = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            title: Some("Too fast".into()),
            prompt: Some("ping".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 59_999 },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, akort_client::ClientError::InvalidArgument(_)));

    let err = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            title: Some("   ".into()),
            prompt: Some("ping".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 60_000 },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, akort_client::ClientError::InvalidArgument(_)));

    let created = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Nightly audit".into()),
            prompt: Some("Run the nightly audit.".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 120_000 },
                )),
            }),
            enabled: Some(true),
            fresh_session: Some(true),
            max_iterations: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&created), v1::ReceiptPhase::Completed);
    let task_id = created.result.unwrap().id;
    let tid = task_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&tid)).await;
    let task = &s.scheduled_tasks[&task_id];
    assert_eq!(task.title, "Nightly audit");
    assert_eq!(task.project_id, "proj-1");
    assert!(task.enabled);
    assert!(task.fresh_session);
    assert!(task.next_run_at_ms.is_some());
    assert_eq!(task.max_iterations, Some(2));
    assert_eq!(task.run_count, 0);
    assert_eq!(task.revision, 1);

    let listed = store
        .list_scheduled_tasks(v1::ListScheduledTasksRequest {
            project_id: Some("proj-1".into()),
            enabled_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(listed.rows.len(), 1);
    assert_eq!(listed.rows[0].id, task_id);

    let other_project = store
        .list_scheduled_tasks(v1::ListScheduledTasksRequest {
            project_id: Some("proj-other".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(other_project.rows.is_empty());

    let paused = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(task_id.clone()),
            enabled: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&paused), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| !t.enabled && t.revision == 2)
    })
    .await;
    assert!(s.scheduled_tasks[&task_id].next_run_at_ms.is_none());

    let disabled_list = store
        .list_scheduled_tasks(v1::ListScheduledTasksRequest {
            enabled_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(disabled_list.rows.is_empty());

    let resumed = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(task_id.clone()),
            enabled: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&resumed), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| t.enabled && t.next_run_at_ms.is_some() && t.revision == 3)
    })
    .await;

    let run1 = store.run_scheduled_task_now(&task_id).await.unwrap();
    assert_eq!(phase(&run1), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| t.run_count == 1)
    })
    .await;
    let task = &s.scheduled_tasks[&task_id];
    assert_eq!(
        task.last_run_status,
        Some(v1::ScheduledTaskRunStatus::Succeeded as i32)
    );
    assert!(task.enabled);
    assert!(task.last_run_at_ms.is_some());

    let run2 = store.run_scheduled_task_now(&task_id).await.unwrap();
    assert_eq!(phase(&run2), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| t.run_count == 2 && !t.enabled)
    })
    .await;
    assert!(s.scheduled_tasks[&task_id].next_run_at_ms.is_none());

    let once_receipt = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("One-shot".into()),
            prompt: Some("Once only.".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: 9_999_999_999_000,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let once_id = once_receipt.result.unwrap().id;
    let oid = once_id.clone();
    until(&store, move |s| s.scheduled_tasks.contains_key(&oid)).await;
    let once_run = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_run), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&oid)
            .is_some_and(|t| !t.enabled && t.run_count == 1 && t.next_run_at_ms.is_none())
    })
    .await;
    assert_eq!(s.scheduled_tasks.len(), 2);

    let observer = AkortStore::new(client.clone(), scope());
    observer.open_environment_interest();
    observer.start();
    let tid = task_id.clone();
    let oid = once_id.clone();
    until(&observer, move |s| {
        live(s, "environment")
            && s.scheduled_tasks.contains_key(&tid)
            && s.scheduled_tasks.contains_key(&oid)
    })
    .await;
    let refreshed = observer
        .refresh_scheduled_tasks(Some("proj-1"))
        .await
        .unwrap();
    assert_eq!(refreshed.rows.len(), 2);
    assert!(refreshed.complete);
    observer.close();

    let deleted = store.delete_scheduled_task(&task_id).await.unwrap();
    assert_eq!(phase(&deleted), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    until(&store, move |s| !s.scheduled_tasks.contains_key(&tid)).await;
    store.close();
}

#[tokio::test]
async fn scheduled_tasks_project_filtered_subscription_isolates_live_and_replay() {
    let (client, controls, writer) = started().await;

    let sub_a = AkortStore::new(client.clone(), scope());
    sub_a.open_interest(InterestSpec {
        interest_id: "sched-proj-a".into(),
        collection: Collection::ScheduledTasks,
        target: v1::Target {
            project_id: Some("proj-a".into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    });
    sub_a.start();
    until(&sub_a, |s| live(s, "sched-proj-a")).await;

    let make_req = |project_id: &str, title: &str| v1::UpsertScheduledTaskRequest {
        project_id: Some(project_id.into()),
        title: Some(title.into()),
        prompt: Some(format!("Run {title}")),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                v1::IntervalTrigger { every_ms: 60_000 },
            )),
        }),
        ..Default::default()
    };

    // Create task in proj-b, then task in proj-a: live stream must deliver only proj-a to sub_a.
    let b1_id = writer
        .upsert_scheduled_task(make_req("proj-b", "B1"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let a1_id = writer
        .upsert_scheduled_task(make_req("proj-a", "A1"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;

    let a1_check = a1_id.clone();
    let s = until(&sub_a, move |s| s.scheduled_tasks.contains_key(&a1_check)).await;
    assert!(s.scheduled_tasks.contains_key(&a1_id));
    assert!(
        !s.scheduled_tasks.contains_key(&b1_id),
        "proj-a subscriber must not receive live proj-b upsert"
    );

    // Delete proj-b task and update proj-a task: sub_a stays isolated on live stream.
    let del_b = writer.delete_scheduled_task(&b1_id).await.unwrap();
    assert_eq!(phase(&del_b), v1::ReceiptPhase::Completed);
    let upd_a = writer
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(a1_id.clone()),
            title: Some("A1 updated".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&upd_a), v1::ReceiptPhase::Completed);
    let a1_check = a1_id.clone();
    let s = until(&sub_a, move |s| {
        s.scheduled_tasks
            .get(&a1_check)
            .is_some_and(|t| t.title == "A1 updated")
    })
    .await;
    assert!(!s.scheduled_tasks.contains_key(&b1_id));

    // Also verify replay path on ShadowBackend (after_cursor = Some(0)) isolates proj-b creates & deletes.
    let b2_id = writer
        .upsert_scheduled_task(make_req("proj-b", "B2"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let cursor_before_replay = controls.head().cursor;
    let b3_id = writer
        .upsert_scheduled_task(make_req("proj-b", "B3"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let _ = writer.delete_scheduled_task(&b3_id).await.unwrap();
    let a2_id = writer
        .upsert_scheduled_task(make_req("proj-a", "A2"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let _ = writer.delete_scheduled_task(&a1_id).await.unwrap();

    use tokio_stream::StreamExt;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let mut inbound = client
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap();
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
            interest_id: "replay-proj-a".into(),
            generation: 1,
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.into(),
                project_id: Some("proj-a".into()),
                ..Default::default()
            }),
            collection: Collection::ScheduledTasks.wire().into(),
            after_cursor: Some(cursor_before_replay),
            stream_epoch: Some(controls.head().stream_epoch),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let mut replayed_upserts = Vec::new();
    let mut replayed_deletes = Vec::new();
    while let Some(frame) = within(inbound.next()).await {
        let frame = frame.unwrap();
        match frame.frame {
            Some(v1::server_frame::Frame::Delta(delta)) => match delta.event.and_then(|e| e.change)
            {
                Some(v1::event::Change::ScheduledTask(t)) => replayed_upserts.push(t.id),
                Some(v1::event::Change::Deleted(r)) => replayed_deletes.push(r.id),
                _ => {}
            },
            Some(v1::server_frame::Frame::CaughtUp(_)) => break,
            _ => {}
        }
    }
    assert_eq!(replayed_upserts, vec![a2_id]);
    assert_eq!(replayed_deletes, vec![a1_id]);
    assert!(!replayed_upserts.contains(&b2_id));
    assert!(!replayed_upserts.contains(&b3_id));
    assert!(!replayed_deletes.contains(&b3_id));

    sub_a.close();
    writer.close();
}

#[tokio::test]
async fn scheduled_tasks_shadow_parity_not_found_exhausted_once_and_next_run_preservation() {
    let (_client, controls, store) = started().await;
    let now_ms = controls.now().timestamp_millis();

    // 1. Upsert with unknown non-empty ID must return NotFound (never silently create).
    let missing = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some("sched-does-not-exist".into()),
            project_id: Some("proj-1".into()),
            title: Some("Ghost".into()),
            prompt: Some("Should not exist".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 60_000 },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&missing), v1::ReceiptPhase::Rejected);
    assert_eq!(
        missing.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::NotFound as i32)
    );
    assert!(
        !store
            .snapshot()
            .scheduled_tasks
            .contains_key("sched-does-not-exist")
    );

    // 2. Past Once timestamp rejected on create even when enabled=false.
    let past_once = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Past once".into()),
            prompt: Some("Too late".into()),
            enabled: Some(false),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: now_ms - 1_000,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&past_once), v1::ReceiptPhase::Rejected);
    assert_eq!(
        past_once.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    // 3. Enabled recurring task: run_scheduled_task_now preserves future next_run_at_ms, and rejects once exhausted.
    let recurring_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Recurring".into()),
            prompt: Some("Ping".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 600_000 },
                )),
            }),
            enabled: Some(true),
            max_iterations: Some(2),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let rid = recurring_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&rid)).await;
    let original_next = s.scheduled_tasks[&recurring_id].next_run_at_ms.unwrap();
    assert!(original_next > now_ms);

    // Advance clock slightly (still before original_next), then run_now: original_next must be preserved!
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 30 }).await;
    let run1 = store.run_scheduled_task_now(&recurring_id).await.unwrap();
    assert_eq!(phase(&run1), v1::ReceiptPhase::Completed);
    let rid = recurring_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&rid)
            .is_some_and(|t| t.run_count == 1)
    })
    .await;
    assert_eq!(
        s.scheduled_tasks[&recurring_id].next_run_at_ms,
        Some(original_next),
        "manual run_now must preserve existing future next_run_at_ms"
    );

    // Second run exhausts max_iterations=2.
    let run2 = store.run_scheduled_task_now(&recurring_id).await.unwrap();
    assert_eq!(phase(&run2), v1::ReceiptPhase::Completed);
    let rid = recurring_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&rid)
            .is_some_and(|t| t.run_count == 2 && !t.enabled)
    })
    .await;

    // Third run_now on exhausted max_iterations task must be rejected.
    let run3 = store.run_scheduled_task_now(&recurring_id).await.unwrap();
    assert_eq!(phase(&run3), v1::ReceiptPhase::Rejected);
    assert_eq!(
        run3.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    // Re-enabling without raising max_iterations must be rejected.
    let bad_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(recurring_id.clone()),
            enabled: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_reenable), v1::ReceiptPhase::Rejected);

    // Raising max_iterations allows re-enabling.
    let good_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(recurring_id.clone()),
            enabled: Some(true),
            max_iterations: Some(3),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&good_reenable), v1::ReceiptPhase::Completed);

    // 4. Exhausted Once task rejects second run_now and re-enable without a replacement trigger.
    let future_ms = controls.now().timestamp_millis() + 3_600_000;
    let once_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("One-shot".into()),
            prompt: Some("Once".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: future_ms,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let oid = once_id.clone();
    until(&store, move |s| s.scheduled_tasks.contains_key(&oid)).await;

    let once_run1 = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_run1), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&oid)
            .is_some_and(|t| t.run_count == 1 && !t.enabled)
    })
    .await;

    let once_run2 = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_run2), v1::ReceiptPhase::Rejected);
    assert_eq!(
        once_run2.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    let once_bad_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(once_id.clone()),
            enabled: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&once_bad_reenable), v1::ReceiptPhase::Rejected);

    let once_past_rearm = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(once_id.clone()),
            enabled: Some(true),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: controls.now().timestamp_millis() - 1_000,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&once_past_rearm), v1::ReceiptPhase::Rejected);

    let rearmed_run_at = future_ms + 3_600_000;
    let once_good_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(once_id.clone()),
            enabled: Some(true),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: rearmed_run_at,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&once_good_reenable), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks.get(&oid).is_some_and(|t| {
            t.enabled && t.run_count == 0 && t.next_run_at_ms == Some(rearmed_run_at)
        })
    })
    .await;
    assert_eq!(s.scheduled_tasks[&once_id].run_count, 0);
    assert_eq!(
        s.scheduled_tasks[&once_id].next_run_at_ms,
        Some(rearmed_run_at)
    );

    // Rearmed Once task can be executed again and then returns to exhausted state.
    let once_rearmed_run = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_rearmed_run), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&oid)
            .is_some_and(|t| t.run_count == 1 && !t.enabled && t.next_run_at_ms.is_none())
    })
    .await;

    // 5. FixedTime and Cron triggers compute real strictly-future UTC deadlines (not flat +1h).
    use chrono::{DateTime, Datelike, Timelike, Utc};
    let check_now_ms = controls.now().timestamp_millis();
    let fixed_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Fixed UTC".into()),
            prompt: Some("Daily standup".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "09:30".into(),
                        weekdays: vec![5, 1, 3, 1],
                        timezone: "UTC".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let fid = fixed_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&fid)).await;
    let fixed_task = &s.scheduled_tasks[&fixed_id];
    let fixed_next_ms = fixed_task
        .next_run_at_ms
        .expect("fixed_time next_run_at_ms");
    assert!(fixed_next_ms > check_now_ms);
    let fixed_dt = DateTime::<Utc>::from_timestamp_millis(fixed_next_ms).unwrap();
    assert_eq!(
        (fixed_dt.hour(), fixed_dt.minute(), fixed_dt.second()),
        (9, 30, 0)
    );
    assert!(matches!(
        fixed_dt.weekday().num_days_from_sunday(),
        1 | 3 | 5
    ));
    assert_eq!(
        fixed_task
            .trigger
            .as_ref()
            .and_then(|t| match t.kind.as_ref() {
                Some(v1::scheduled_task_trigger::Kind::FixedTime(ft)) =>
                    Some(ft.weekdays.as_slice()),
                _ => None,
            }),
        Some(&[1, 3, 5][..])
    );

    let bad_fixed = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Bad Fixed".into()),
            prompt: Some("Invalid time".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "25:99".into(),
                        weekdays: vec![1],
                        timezone: "UTC".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_fixed), v1::ReceiptPhase::Rejected);

    let cron_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Cron UTC".into()),
            prompt: Some("Weekday afternoon".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "15 14 * * 1-5".into(),
                    timezone: "UTC".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let cid = cron_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&cid)).await;
    let cron_next_ms = s.scheduled_tasks[&cron_id]
        .next_run_at_ms
        .expect("cron next_run_at_ms");
    assert!(cron_next_ms > check_now_ms);
    let cron_dt = DateTime::<Utc>::from_timestamp_millis(cron_next_ms).unwrap();
    assert_eq!(
        (cron_dt.hour(), cron_dt.minute(), cron_dt.second()),
        (14, 15, 0)
    );
    assert!((1..=5).contains(&cron_dt.weekday().num_days_from_sunday()));

    let unreachable_cron = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Feb 31".into()),
            prompt: Some("Never".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "0 0 31 2 *".into(),
                    timezone: "UTC".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&unreachable_cron), v1::ReceiptPhase::Rejected);

    store.close();
}

#[tokio::test]
async fn scheduled_tasks_shadow_iana_timezone_parity() {
    use akort_client::ScenarioInput;
    use chrono::{TimeZone, Utc};

    let (_client, controls, store) = started().await;
    // Advance virtual clock to June (EDT = UTC-4) before 09:30 America/New_York (13:30Z).
    let june_base = Utc
        .with_ymd_and_hms(2027, 6, 15, 10, 0, 0)
        .single()
        .unwrap();
    let delta_secs = june_base
        .signed_duration_since(controls.now())
        .num_seconds();
    controls
        .inject(ScenarioInput::AdvanceClock {
            seconds: delta_secs,
        })
        .await
        .unwrap();
    let expected_ms = Utc
        .with_ymd_and_hms(2027, 6, 15, 13, 30, 0)
        .single()
        .unwrap()
        .timestamp_millis();

    let fixed_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Fixed NY June".into()),
            prompt: Some("Morning check".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "09:30".into(),
                        weekdays: vec![],
                        timezone: "America/New_York".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let fid = fixed_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&fid)).await;
    assert_eq!(
        s.scheduled_tasks[&fixed_id].next_run_at_ms,
        Some(expected_ms)
    );

    let cron_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Cron NY June".into()),
            prompt: Some("Morning cron".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "30 9 * * *".into(),
                    timezone: "America/New_York".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let cid = cron_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&cid)).await;
    assert_eq!(
        s.scheduled_tasks[&cron_id].next_run_at_ms,
        Some(expected_ms)
    );

    let bad_fixed_tz = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Bad Fixed TZ".into()),
            prompt: Some("Invalid timezone".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "09:30".into(),
                        weekdays: vec![],
                        timezone: "Mars/Olympus".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_fixed_tz), v1::ReceiptPhase::Rejected);

    let bad_cron_tz = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Bad Cron TZ".into()),
            prompt: Some("Invalid timezone".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "30 9 * * *".into(),
                    timezone: "Mars/Olympus".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_cron_tz), v1::ReceiptPhase::Rejected);

    store.close();
}
