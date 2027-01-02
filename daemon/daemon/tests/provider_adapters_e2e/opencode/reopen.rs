use super::*;

/// A running prompt on a fresh adapter's host, then the adapter dropped as if akortd restarted.
struct Reopened {
    fixture: Fixture,
    binding: SessionBinding,
    launch: SessionLaunch,
    host: Host,
    id: String,
    attempt: TurnAttempt,
}

async fn running_then_reopened(auto_deliver: bool) -> Reopened {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let first = fixture.adapter(&recorder);
    let (binding, launch) = open(&first, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    host.auto_deliver.store(auto_deliver, Ordering::SeqCst);
    let request = turn("intent-1", "turn-1", "long job");
    first.deliver_turn(&launch, &request).await.unwrap();
    let id = first
        .turn_identity(&launch, &request.attempt)
        .await
        .unwrap();
    drop(first);
    Reopened {
        fixture,
        binding,
        launch,
        host,
        id,
        attempt: request.attempt,
    }
}

impl Reopened {
    async fn adapter(&self) -> (OpenCodeServe, Arc<Recorder>, SessionLaunch) {
        let recorder = Arc::new(Recorder::default());
        let adapter = self.fixture.adapter(&recorder);
        let launch = adapter
            .reattach(&key("agent-a"), &self.binding)
            .await
            .unwrap()
            .launch;
        (adapter, recorder, launch)
    }

    fn session(&self) -> String {
        self.launch.external_session_id.clone()
    }
}

#[tokio::test]
async fn cancel_provider_turn_acts_only_on_a_prompt_the_host_proves() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let session = a.external_session_id.clone();

    let running = turn("intent-1", "turn-1", "long job");
    assert_eq!(adapter.turn_identity(&a, &running.attempt).await, None);
    let ack = adapter.deliver_turn(&a, &running).await.unwrap();
    let id = adapter.turn_identity(&a, &running.attempt).await.unwrap();
    assert_eq!(id, ack.runtime_ack_id);
    assert!(matches!(
        adapter.steer_turn(&a, &running.attempt, "more").await,
        Err(PoolError::Unsupported(_))
    ));

    let stranger = turn("intent-x", "turn-x", "never sent").attempt;
    for (attempt, claimed) in [(&running.attempt, "msg_wrong"), (&stranger, id.as_str())] {
        assert_eq!(
            adapter.cancel_provider_turn(&a, attempt, claimed).await,
            CancelOutcome::Unknown
        );
    }
    let mut ghost = a.clone();
    ghost.external_session_id = "ses_unattached".into();
    assert_eq!(
        adapter
            .cancel_provider_turn(&ghost, &running.attempt, &id)
            .await,
        CancelOutcome::Unknown
    );
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &running.attempt, &id)
            .await,
        CancelOutcome::Unknown,
        "a running prompt cannot be interrupted without risking its successor"
    );
    assert!(host.state.lock().interrupts.is_empty());

    host.finish(&session, "succeeded", None);
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Completed);
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &running.attempt, &id)
            .await,
        CancelOutcome::AlreadyTerminal,
        "the idle marker after the prompt is the proof it ended"
    );

    host.auto_deliver.store(false, Ordering::SeqCst);
    let queued = turn("intent-2", "turn-2", "queued");
    adapter.deliver_turn(&a, &queued).await.unwrap();
    let queued_id = adapter.turn_identity(&a, &queued.attempt).await.unwrap();
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &queued.attempt, &queued_id)
            .await,
        CancelOutcome::Cancelled
    );
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Cancelled);
    assert!(host.state.lock().inbox[&session].is_empty());
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &queued.attempt, &queued_id)
            .await,
        CancelOutcome::Unknown,
        "a prompt the host no longer holds is not proven either way"
    );
    assert!(host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn a_reopened_daemon_never_interrupts_a_session_for_one_prompt() {
    let reopened = running_then_reopened(true).await;
    let (fresh, _, launch) = reopened.adapter().await;
    assert_eq!(fresh.turn_identity(&launch, &reopened.attempt).await, None);

    let stranger = turn("intent-x", "turn-x", "never sent").attempt;
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &stranger, &reopened.id)
            .await,
        CancelOutcome::Unknown
    );
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::Unknown
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());

    reopened
        .host
        .finish(&reopened.session(), "interrupted", None);
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn a_successor_racing_the_cancel_is_never_interrupted() {
    let reopened = running_then_reopened(false).await;
    let (fresh, _, launch) = reopened.adapter().await;
    reopened.host.state.lock().deliver_on_inbox_drop = true;
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::Unknown,
        "the drop was a no-op because the prompt was delivered first"
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());
    assert!(
        reopened
            .host
            .state
            .lock()
            .running
            .contains(&reopened.session())
    );
}

#[tokio::test]
async fn an_active_session_without_our_marker_is_never_terminal() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let session = launch.external_session_id.clone();
    let done = turn("intent-1", "turn-1", "ended without a marker");
    adapter.deliver_turn(&launch, &done).await.unwrap();
    let done_id = adapter.turn_identity(&launch, &done.attempt).await.unwrap();
    host.emit(
        "session.execution.succeeded",
        session_data(&launch, json!({})),
    );
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Completed);
    let later = turn("intent-2", "turn-2", "now running");
    adapter.deliver_turn(&launch, &later).await.unwrap();
    assert!(host.state.lock().running.contains(&session));

    assert_eq!(
        adapter
            .cancel_provider_turn(&launch, &done.attempt, &done_id)
            .await,
        CancelOutcome::Unknown,
        "a successor running does not prove the earlier prompt ended"
    );
    assert!(host.state.lock().interrupts.is_empty());

    host.finish(&session, "succeeded", None);
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Completed);
    assert_eq!(
        adapter
            .cancel_provider_turn(&launch, &done.attempt, &done_id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
}

#[tokio::test]
async fn an_open_turn_the_host_does_not_run_is_unproven() {
    let reopened = running_then_reopened(true).await;
    reopened
        .host
        .state
        .lock()
        .running
        .remove(&reopened.session());
    let (fresh, _, launch) = reopened.adapter().await;
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::Unknown,
        "no idle marker and no running execution proves neither state"
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn reconcile_never_reports_non_execution_without_atomic_negative_proof() {
    let reopened = running_then_reopened(false).await;
    let (fresh, _, launch) = reopened.adapter().await;
    let accepted = TurnReconcile::Accepted(akort_providers::pool::TurnAccepted {
        runtime_ack_id: reopened.id.clone(),
    });

    reopened.host.state.lock().deliver_after_history_miss = true;
    assert_eq!(
        fresh.reconcile_turn(&launch, "intent-1").await,
        accepted,
        "a prompt delivered between the history and inbox reads was executed"
    );

    reopened.host.state.lock().malformed_inbox = true;
    let unreadable = fresh.reconcile_turn(&launch, "never-sent").await;
    assert!(
        matches!(unreadable, TurnReconcile::Unknown(_)),
        "{unreadable:?}"
    );
    reopened.host.state.lock().malformed_inbox = false;
    assert_eq!(
        fresh.reconcile_turn(&launch, "never-sent").await,
        TurnReconcile::NotExecuted
    );
}

#[tokio::test]
async fn idle_markers_are_read_across_pages() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let session = a.external_session_id.clone();
    let request = turn("intent-1", "turn-1", "job");
    adapter.deliver_turn(&a, &request).await.unwrap();
    let id = adapter.turn_identity(&a, &request.attempt).await.unwrap();
    for _ in 0..3 {
        host.finish(&session, "succeeded", None);
        host.state.lock().running.insert(session.clone());
    }
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &request.attempt, &id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert!(host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn resume_tracking_adopts_a_running_prompt_and_refuses_what_the_host_cannot_prove() {
    let reopened = running_then_reopened(true).await;
    let session = reopened.session();
    let (fresh, recorder, launch) = reopened.adapter().await;
    let host = &reopened.host;

    for claimed in [None, Some("msg_wrong")] {
        assert!(matches!(
            fresh
                .resume_tracking(&launch, &reopened.attempt, claimed)
                .await,
            Err(PoolError::BindingMismatch(_))
        ));
    }
    host.state.lock().running.remove(&session);
    let unproven = fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await;
    assert!(
        matches!(unproven, Err(PoolError::Launch(_))),
        "{unproven:?}"
    );
    host.state.lock().running.insert(session.clone());

    fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await
        .unwrap();
    fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await
        .unwrap();
    host.emit(
        "session.text.delta",
        session_data(&launch, json!({ "delta": "carried on" })),
    );
    let ended = |step: &str| {
        session_data(
            &launch,
            json!({ "assistantMessageID": step, "tokens": { "input": 5, "output": 1 } }),
        )
    };
    host.emit("session.step.ended", ended("msg_unseen"));
    host.emit(
        "session.step.started",
        session_data(
            &launch,
            json!({ "assistantMessageID": "msg_seen", "model": { "providerID": "anthropic", "id": "sonnet" } }),
        ),
    );
    host.emit("session.step.ended", ended("msg_seen"));
    host.finish(&session, "succeeded", None);
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Completed);
    assert_eq!(recorder.text_of("turn-1"), "carried on");
    let usage = recorder.attempt_usage.lock().clone();
    assert_eq!(usage.len(), 1, "a step first seen ending has no model");
    let call = usage[0].2.call.clone().unwrap();
    assert_eq!(
        (call.call_key.as_str(), call.model_key.as_str()),
        ("intent-1#msg_seen", "anthropic/sonnet")
    );
    fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await
        .unwrap();
    assert_eq!(recorder.settled_count("turn-1"), 1);
}

#[tokio::test]
async fn resume_tracking_settles_a_turn_the_host_closed_while_akortd_was_away() {
    use akort_proto::v1::ErrorClass;
    for (outcome, error, expected) in [
        ("succeeded", None, TurnOutcome::Completed),
        ("interrupted", None, TurnOutcome::Cancelled),
        (
            "failed",
            Some(json!({ "type": "APIError", "message": "upstream down", "statusCode": 503 })),
            TurnOutcome::Failed("upstream down".into()),
        ),
    ] {
        let reopened = running_then_reopened(true).await;
        reopened.host.finish(&reopened.session(), outcome, error);
        let (fresh, recorder, launch) = reopened.adapter().await;
        fresh
            .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
            .await
            .unwrap();
        assert_eq!(recorder.settled("turn-1").await, expected, "{outcome}");
        let signals = recorder.errors_of("turn-1");
        match outcome {
            "failed" => assert_eq!(classify(&signals[0]), ErrorClass::ProviderOutage),
            _ => assert!(signals.is_empty(), "{outcome}"),
        }
        assert_eq!(recorder.settled_count("turn-1"), 1);
    }
}

#[tokio::test]
async fn resume_tracking_refuses_when_the_event_stream_is_lost() {
    let fixture = Fixture::new();
    let first_recorder = Arc::new(Recorder::default());
    let first = fixture.adapter(&first_recorder);
    let (binding_a, launch_a) = open(&first, &fixture, "agent-a", "ws-a").await;
    let (binding_b, launch_b) = open(&first, &fixture, "agent-b", "ws-b").await;
    let host = fixture.world.only_host();
    let turn_a = turn("intent-a", "turn-a", "job a");
    let turn_b = turn("intent-b", "turn-b", "job b");
    first.deliver_turn(&launch_a, &turn_a).await.unwrap();
    first.deliver_turn(&launch_b, &turn_b).await.unwrap();
    let id_a = first
        .turn_identity(&launch_a, &turn_a.attempt)
        .await
        .unwrap();
    let id_b = first
        .turn_identity(&launch_b, &turn_b.attempt)
        .await
        .unwrap();
    drop(first);

    let recorder = Arc::new(Recorder::default());
    let fresh = fixture.adapter(&recorder);
    let launch_a = fresh
        .reattach(&key("agent-a"), &binding_a)
        .await
        .unwrap()
        .launch;
    let launch_b = fresh
        .reattach(&key("agent-b"), &binding_b)
        .await
        .unwrap()
        .launch;
    fresh
        .resume_tracking(&launch_b, &turn_b.attempt, Some(&id_b))
        .await
        .unwrap();

    host.cut_streams();
    assert_eq!(
        recorder.settled("turn-b").await,
        TurnOutcome::Failed("opencode event stream ended".into())
    );
    let lost = fresh
        .resume_tracking(&launch_a, &turn_a.attempt, Some(&id_a))
        .await;
    assert!(
        matches!(lost, Err(PoolError::Launch(_))),
        "a turn the stream cannot report must not look tracked: {lost:?}"
    );
    assert_eq!(recorder.settled_count("turn-a"), 0);
}

/// Where in an adoption the event stream is cut: the request that is held back while it happens.
const ADOPTION_CUTS: [(&str, usize); 4] = [
    ("history", 0),
    ("history", 1),
    ("history", 2),
    ("active", 2),
];

#[tokio::test]
async fn a_stream_lost_at_any_point_of_adoption_discards_the_turn_silently() {
    for (kind, skip) in ADOPTION_CUTS {
        let fixture = Fixture::new();
        let first = fixture.adapter(&Arc::new(Recorder::default()));
        let (binding_a, launch_a) = open(&first, &fixture, "agent-a", "ws-a").await;
        let (binding_b, launch_b) = open(&first, &fixture, "agent-b", "ws-b").await;
        let host = fixture.world.only_host();
        let turn_a = turn("intent-a", "turn-a", "job a");
        let turn_b = turn("intent-b", "turn-b", "job b");
        first.deliver_turn(&launch_a, &turn_a).await.unwrap();
        first.deliver_turn(&launch_b, &turn_b).await.unwrap();
        let id_a = first
            .turn_identity(&launch_a, &turn_a.attempt)
            .await
            .unwrap();
        let id_b = first
            .turn_identity(&launch_b, &turn_b.attempt)
            .await
            .unwrap();
        drop(first);

        let recorder = Arc::new(Recorder::default());
        let fresh = fixture.adapter(&recorder);
        let launch_a = fresh
            .reattach(&key("agent-a"), &binding_a)
            .await
            .unwrap()
            .launch;
        let launch_b = fresh
            .reattach(&key("agent-b"), &binding_b)
            .await
            .unwrap()
            .launch;
        fresh
            .resume_tracking(&launch_b, &turn_b.attempt, Some(&id_b))
            .await
            .unwrap();

        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        host.state.lock().gate = Some(Gate {
            kind,
            session: (kind == "history").then(|| launch_a.external_session_id.clone()),
            skip,
            entered: entered.clone(),
            release: release.clone(),
        });
        let adopting = fresh.resume_tracking(&launch_a, &turn_a.attempt, Some(&id_a));
        let losing = async {
            entered.notified().await;
            host.cut_streams();
            // The tracked turn on the same stream failing proves the loss was handled for every session.
            assert_eq!(
                recorder.settled("turn-b").await,
                TurnOutcome::Failed("opencode event stream ended".into()),
                "{kind} {skip}"
            );
            release.notify_one();
        };
        let (adopted, ()) = tokio::join!(adopting, losing);
        assert!(
            matches!(adopted, Err(PoolError::Launch(_))),
            "{kind} {skip}: {adopted:?}"
        );
        let heard_of_a = recorder.seen.lock().iter().any(|(_, seen)| match seen {
            Seen::Text(id, _) | Seen::Error(id, _) | Seen::Settled(id, _) => id == "turn-a",
            Seen::Tool(id, _) | Seen::Result(id, _) => id == "turn-a",
        });
        assert!(!heard_of_a, "{kind} {skip}: {:?}", recorder.seen.lock());
        assert!(recorder.attempt_usage.lock().is_empty());
    }
}
