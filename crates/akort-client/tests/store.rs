mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::shadow::atlas::*;
use akort_client::{
    AkortStore, BackendMode, Collection, ConnectionState, GrpcAuth, InterestPhase, InterestSpec,
    MemoryDeviceStorage, QueueEdit, ScenarioInput, StoreSnapshot, connect, connect_with_auth, v1,
};
use common::*;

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

    let acks = controls.acks();
    assert!(!acks.is_empty());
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use akort_client::shadow::atlas::*;
    use akort_client::{
        AkortClient, AkortStore, ArtifactStream, ClientError, Command, ConnectionState,
        DeviceScope, DeviceStorage, Inbound, InterestPhase, LocalBatch, LocalState,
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
    }

    impl Default for MockState {
        fn default() -> Self {
            let (subscribe_count, _) = watch::channel(0);
            Self {
                calls: Mutex::new(Vec::new()),
                subscribes: Mutex::new(Vec::new()),
                acks: Mutex::new(Vec::new()),
                subscribe_count,
                hold_next: Mutex::new(None),
                silent_resubscribe: AtomicBool::new(false),
                responses: Mutex::new(MockResponses::default()),
                fetch_calls: AtomicUsize::new(0),
            }
        }
    }

    impl MockState {
        fn record(&self, method: &str, payload: &[u8]) {
            self.calls
                .lock()
                .push((method.to_owned(), payload.to_vec()));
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
            r#ref: ref_of("import_manifest", id, 1),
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
                    Box::pin(async move {
                        state.record(stringify!($method), &payload);
                        let response = state.responses.lock().$method.clone();
                        match response {
                            Some(result) => result,
                            None => $default,
                        }
                    })
                }
            )*
        };
    }

    impl AkortClient for MockClient {
        delegate_unary! {
            list_projects(ListProjectsRequest) -> ListProjectsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse; list_waves(ListWavesRequest) -> ListWavesResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse;
            list_queue(ListQueueRequest) -> ListQueueResponse; list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse; list_todos(ListTodosRequest) -> ListTodosResponse;
            list_requests(ListRequestsRequest) -> ListRequestsResponse; list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse; list_chunks(ListChunksRequest) -> ListChunksResponse;
            stage_batch(StageBatchRequest) -> Receipt; get_receipt(ReceiptQuery) -> ReceiptLookup; create_project(CreateProjectRequest) -> Receipt; create_mission(CreateMissionRequest) -> Receipt;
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
            compact_plan(CompactPlanRequest) -> Receipt; list_prs(ListPrsRequest) -> ListPrsResponse; list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_threads(ListThreadsRequest) -> ListThreadsResponse;
            list_changes(ListChangesRequest) -> ListChangesResponse; list_hunks(ListHunksRequest) -> ListHunksResponse; link_pr(LinkPrRequest) -> Receipt; unlink_pr(UnlinkPrRequest) -> Receipt;
            watch_pr(WatchPrRequest) -> Receipt; reply(ReplyRequest) -> Receipt; resolve_thread(ResolveThreadRequest) -> Receipt; approve_pr(ApprovePrRequest) -> Receipt;
            withdraw_merge(WithdrawMergeRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse; list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse;
            list_accounts(ListAccountsRequest) -> ListAccountsResponse; list_pins(ListPinsRequest) -> ListPinsResponse; list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse;
            get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse; list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse;
            list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse; list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse; register_harness(RegisterHarnessRequest) -> Receipt;
            discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
            update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt;
            list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse; list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse;
            list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse; begin_pairing(BeginPairingRequest) -> Receipt;
            pair_device(PairDeviceRequest) -> Receipt; revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
            dispatch_branch(DispatchBranchRequest) -> Receipt; handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt;
            acquire_lease(AcquireLeaseRequest) -> Receipt; release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt;
            search(SearchRequest) -> SearchResponse; invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;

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
        }

        mock_response_methods! {
            list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse, Ok(v1::ListAccountSourcesResponse::default());
            list_imports(ListImportsRequest) -> ListImportsResponse, Ok(v1::ListImportsResponse::default());
            list_import_items(ListImportItemsRequest) -> ListImportItemsResponse, Ok(v1::ListImportItemsResponse::default());
            list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse, Ok(v1::ListReviewGuideResponse::default());
            list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse, Ok(v1::ListThreadReadGrantsResponse::default());
            list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse, Ok(v1::ListTabBindingsResponse::default());
            get_update_status(GetUpdateStatusRequest) -> UpdateStatus, Ok(v1::UpdateStatus::default());
            get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy, Ok(v1::ModelApprovalPolicy::default());
            list_transcript(ListTranscriptRequest) -> ListTranscriptResponse, Ok(v1::ListTranscriptResponse::default());
            lane_inspect(Target) -> LaneInspection, Ok(v1::LaneInspection::default());
            get_design_gate(Target) -> DesignGate, Ok(v1::DesignGate::default());
        }

        fn sync_events(&self, mut outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
            let state = self.state.clone();
            Box::pin(async move {
                let (tx, rx) = mpsc::channel(64);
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
            ClientError::Unauthorized("denied".into()),
            ClientError::Transport("offline".into()),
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
            ..Default::default()
        }));
        let store = AkortStore::new(client, scope());

        let rows = store.refresh_account_sources().await.unwrap();
        assert_eq!(rows.len(), 2);
        let s = store.snapshot();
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

        let rows = store.refresh_thread_read_grants().await.unwrap();
        assert_eq!(rows.len(), 2);
        let s = store.snapshot();
        assert_eq!(s.thread_read_grants.len(), 2);
        assert_eq!(s.active_thread_read_grants(THREAD_COORDINATOR).len(), 2);
        assert_eq!(s.thread_read_grants_for_grantee("agent-b").len(), 1);
        assert!(s.pending.is_empty());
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
        assert_eq!(
            meta.target.unwrap().entity_id.as_deref(),
            Some(AGENT_LOCATION_STREAM)
        );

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

        done(store.approve_design(NODE_MAP_VIEW, 2, &digest())).await;
        let request: v1::ApproveDesignRequest = last_decoded(&state, "approve_design");
        assert_eq!(request.artifact_revision, 2);
        assert_eq!(request.content_digest, digest());

        done(store.revise_design(NODE_MAP_VIEW, 2, "tighten spacing")).await;
        let request: v1::ReviseDesignRequest = last_decoded(&state, "revise_design");
        assert_eq!(request.artifact_revision, 2);
        assert_eq!(request.feedback, "tighten spacing");

        done(store.waive_design_gate(NODE_MAP_VIEW, "owner approved")).await;
        let request: v1::WaiveDesignGateRequest = last_decoded(&state, "waive_design_gate");
        assert_eq!(request.reason, "owner approved");
        assert_eq!(
            request.meta.unwrap().target.unwrap().node_id.as_deref(),
            Some(NODE_MAP_VIEW)
        );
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
        assert_eq!(manifests.len(), 2);
        assert_eq!(store.snapshot().import_manifests.len(), 2);

        let manifest_ref = ref_of("import_manifest", "imp-1", 1).unwrap();
        let rejected_before = store.snapshot().rejected_malformed_events;
        let items = store.import_items(manifest_ref.clone()).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].r#ref.as_ref().unwrap().id, "ii-1");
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
        assert_eq!(
            request.duplicate_policy,
            Some(v1::DuplicatePolicy::Skip as i32)
        );

        done(store.commit_import(manifest_ref.clone())).await;
        let request: v1::CommitImportRequest = last_decoded(&state, "commit_import");
        assert_eq!(request.manifest_ref.unwrap().id, "imp-1");

        done(store.cancel_import(manifest_ref)).await;
        let request: v1::CancelImportRequest = last_decoded(&state, "cancel_import");
        assert_eq!(request.manifest_ref.unwrap().id, "imp-1");

        let copy_ref = ref_of("imports", "copy-1", 1).unwrap();
        done(store.remove_import(copy_ref)).await;
        let request: v1::RemoveImportRequest = last_decoded(&state, "remove_import");
        assert_eq!(request.copy_ref.unwrap().id, "copy-1");

        done(store.generate_guide(PR_248, &"b".repeat(40))).await;
        let request: v1::GenerateGuideRequest = last_decoded(&state, "generate_guide");
        assert_eq!(request.head_sha, "b".repeat(40));
        assert_eq!(
            request.meta.unwrap().target.unwrap().entity_id.as_deref(),
            Some(PR_248)
        );

        let rejected_before = store.snapshot().rejected_malformed_events;
        let entries = store.review_guide(PR_248).await.unwrap();
        assert_eq!(
            entries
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

        let rows = store.refresh_tab_bindings().await.unwrap();
        assert_eq!(rows.len(), 2);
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
                offset: 7,
                data: b"hello".to_vec(),
                final_chunk: false,
                total_bytes: 12,
                sha256: digest(),
            },
            v1::ArtifactChunk {
                offset: 12,
                data: b"world".to_vec(),
                final_chunk: true,
                total_bytes: 12,
                sha256: digest(),
            },
        ]);
        let store = AkortStore::new(client, scope());
        let before = store.snapshot();

        let mut stream = store
            .fetch_artifact(target(), "artifact-1", &digest(), 7)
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
        assert_eq!(request.offset, 7);
        assert_eq!(request.target.unwrap().environment_id, ENV_LOCAL);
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
                store.list_transcript_bounded(target(), bounds).await,
                Err(ClientError::InvalidArgument(_))
            ));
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
                .list_transcript_bounded(target(), valid_bounds())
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
                .list_transcript_bounded(target(), valid_bounds())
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
            .list_transcript_bounded(target(), valid_bounds())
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
            store.approve_design(NODE_MAP_VIEW, 0, &digest()).await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store.revise_design(NODE_MAP_VIEW, 0, "fix").await,
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            store
                .waive_design_gate(NODE_MAP_VIEW, &"r".repeat(1_025))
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
            store.remove_import(v1::Ref::default()).await,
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
}
