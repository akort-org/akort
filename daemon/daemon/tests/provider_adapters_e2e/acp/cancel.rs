use super::*;

#[tokio::test]
async fn cancel_stops_the_running_turn_and_drops_a_queued_one() {
    let world = World::new("cancel");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    adapter
        .deliver_turn(&session, &turn("slow", "SLOW please"))
        .await
        .unwrap();
    adapter
        .deliver_turn(&session, &turn("queued", "never runs"))
        .await
        .unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;
    adapter
        .cancel_turn(&session, &turn("queued", "").attempt)
        .await
        .unwrap();
    adapter
        .cancel_turn(&session, &turn("slow", "").attempt)
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "slow").await,
        TurnOutcome::Cancelled
    );
    assert_eq!(
        world.recorder.settled("agent-a", "queued").await,
        TurnOutcome::Cancelled
    );
    assert_eq!(world.received_method("session/cancel").len(), 1);
    assert_eq!(world.received_method("session/prompt").len(), 1);
}

#[tokio::test]
async fn cancel_provider_turn_follows_the_prompt_id_this_daemon_delivered() {
    let world = World::new("identity");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let slow = turn("slow", "SLOW please");
    assert_eq!(adapter.turn_identity(&session, &slow.attempt).await, None);
    adapter.deliver_turn(&session, &slow).await.unwrap();
    let id = adapter
        .turn_identity(&session, &slow.attempt)
        .await
        .unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;

    let stranger = turn("stranger", "").attempt;
    assert_eq!(
        adapter.cancel_provider_turn(&session, &stranger, &id).await,
        CancelOutcome::Unknown
    );
    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &slow.attempt, "prompt:wrong")
            .await,
        CancelOutcome::Unknown
    );
    assert!(matches!(
        adapter
            .resume_tracking(&session, &slow.attempt, Some("prompt:wrong"))
            .await,
        Err(PoolError::BindingMismatch(_))
    ));
    adapter
        .resume_tracking(&session, &slow.attempt, Some(&id))
        .await
        .unwrap();
    assert!(world.received_method("session/cancel").is_empty());

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &slow.attempt, &id)
            .await,
        CancelOutcome::Cancelled
    );
    assert_eq!(
        world.recorder.settled("agent-a", "slow").await,
        TurnOutcome::Cancelled
    );
    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &slow.attempt, &id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert_eq!(world.received_method("session/cancel").len(), 1);
}

#[tokio::test]
async fn reserved_cancel_across_reopen_holds() {
    let world = World::new("reopen");
    let first = world.adapter(&["--multiplex"]);
    let (binding, launched) = launch(&first, &world, "agent-a").await;
    let slow = turn("slow", "SLOW please");
    first.deliver_turn(&launched, &slow).await.unwrap();
    let id = first.turn_identity(&launched, &slow.attempt).await.unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;
    drop(first);

    let fresh = world.adapter(&["--multiplex"]);
    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    let adopted = reattached.launch;

    for intent in ["slow", "never-sent"] {
        let outcome = fresh.reconcile_turn(&adopted, intent).await;
        assert!(
            matches!(outcome, TurnReconcile::Unknown(_)),
            "an empty book after reattach proves nothing about {intent}: {outcome:?}"
        );
    }
    assert_eq!(fresh.turn_identity(&adopted, &slow.attempt).await, None);
    assert_eq!(
        fresh
            .cancel_provider_turn(&adopted, &slow.attempt, &id)
            .await,
        CancelOutcome::Unknown
    );
    let resumed = fresh
        .resume_tracking(&adopted, &slow.attempt, Some(&id))
        .await;
    assert!(
        matches!(resumed, Err(PoolError::Unsupported(_))),
        "{resumed:?}"
    );

    // The reply to this launch proves that the agent has read everything the reconnect sent.
    let (_, created) = launch(&fresh, &world, "agent-b").await;
    assert_eq!(
        world.received_method("session/cancel").len(),
        1,
        "only the reconnect cancels the prompt nobody can follow"
    );
    assert!(
        matches!(
            fresh.reconcile_turn(&created, "never-sent").await,
            TurnReconcile::Unknown(_)
        ),
        "no session's in-process record is provider proof of non-execution"
    );
}

fn settled_count(world: &World, intent_key: &str) -> usize {
    world
        .recorder
        .seen
        .lock()
        .iter()
        .filter(|(_, seen)| matches!(seen, Seen::Settled(key, _) if key == intent_key))
        .count()
}

async fn slow_running(
    adapter: &AntigravityAcp,
    world: &World,
    session: &SessionLaunch,
    intent: &str,
) -> TurnRequest {
    let request = turn(intent, "SLOW please");
    adapter.deliver_turn(session, &request).await.unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text(intent.into(), "working".into()))
        })
        .await;
    request
}

#[tokio::test]
async fn a_cancel_is_done_only_when_the_prompt_answers_and_never_reaches_its_successor() {
    let world = World::new("cancel-order");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let first = slow_running(&adapter, &world, &session, "first").await;
    let first_id = adapter
        .turn_identity(&session, &first.attempt)
        .await
        .unwrap();
    let second = turn("second", "SLOW again");
    adapter.deliver_turn(&session, &second).await.unwrap();
    let second_id = adapter
        .turn_identity(&session, &second.attempt)
        .await
        .unwrap();

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &second.attempt, &second_id)
            .await,
        CancelOutcome::Cancelled,
        "a queued prompt is dropped without ever being sent"
    );
    assert_eq!(
        world.recorder.settled("agent-a", "second").await,
        TurnOutcome::Cancelled
    );
    assert!(world.received_method("session/cancel").is_empty());

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &first.attempt, &first_id)
            .await,
        CancelOutcome::Cancelled
    );
    assert_eq!(
        settled_count(&world, "first"),
        1,
        "the answer to the cancelled prompt had already settled it when the cancel returned"
    );
    assert_eq!(
        world.recorder.settled("agent-a", "first").await,
        TurnOutcome::Cancelled
    );

    let third = slow_running(&adapter, &world, &session, "third").await;
    assert_eq!(world.received_method("session/cancel").len(), 1);
    assert_eq!(world.received_method("session/prompt").len(), 2);
    assert_eq!(settled_count(&world, "third"), 0);
    adapter.cancel_turn(&session, &third.attempt).await.unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "third").await,
        TurnOutcome::Cancelled
    );
}

#[tokio::test]
async fn a_cancel_the_agent_never_answers_is_unproven() {
    let world = World::new("stubborn");
    let adapter = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            cancel_deadline: Duration::from_millis(300),
            ..world.config(&[])
        },
    )
    .with_observer(world.recorder.clone());
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let stubborn = turn("stubborn", "STUBBORN please");
    adapter.deliver_turn(&session, &stubborn).await.unwrap();
    let id = adapter
        .turn_identity(&session, &stubborn.attempt)
        .await
        .unwrap();
    world
        .recorder
        .until("stubborn turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("stubborn".into(), "stubborn".into()))
        })
        .await;

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &stubborn.attempt, &id)
            .await,
        CancelOutcome::Unknown
    );
    assert_eq!(world.received_method("session/cancel").len(), 1);
    assert_eq!(settled_count(&world, "stubborn"), 0);
}

#[tokio::test]
async fn an_error_followed_by_eof_is_reported_before_the_prompt_settles() {
    let world = World::new("error-eof");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let error = serde_json::json!({ "code": 429, "message": "rate limited", "data": { "retryAfterMs": 5000 } });
    world
        .recorder
        .hold_errors
        .store(true, std::sync::atomic::Ordering::SeqCst);
    adapter
        .deliver_turn(&session, &turn("boom", &format!("FAILEOF {error}")))
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(20),
        world.recorder.error_entered.notified(),
    )
    .await
    .expect("the provider error is never reported");

    let early = tokio::time::timeout(
        Duration::from_millis(300),
        world.recorder.settled("agent-a", "boom"),
    )
    .await;
    assert!(
        early.is_err(),
        "the host closing settled the prompt while its error was still being reported: {early:?}"
    );
    world.recorder.error_release.notify_one();
    assert!(matches!(
        world.recorder.settled("agent-a", "boom").await,
        TurnOutcome::Failed(_)
    ));
    let signals = world.recorder.errors_of("boom");
    assert_eq!(signals.len(), 1, "{signals:?}");
    assert_eq!(signals[0].retry_after_ms, Some(5_000));
    assert_eq!(settled_count(&world, "boom"), 1);
}

#[tokio::test]
async fn transport_loss_during_a_cancel_is_unproven() {
    let world = World::new("cancel-loss");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let dying = turn("dying", "DIEONCANCEL please");
    adapter.deliver_turn(&session, &dying).await.unwrap();
    let id = adapter
        .turn_identity(&session, &dying.attempt)
        .await
        .unwrap();
    world
        .recorder
        .until("dying turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("dying".into(), "dying".into()))
        })
        .await;

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &dying.attempt, &id)
            .await,
        CancelOutcome::Unknown,
        "the host dying says nothing about whether the prompt was cancelled"
    );
    assert!(matches!(
        world.recorder.settled("agent-a", "dying").await,
        TurnOutcome::Failed(_)
    ));
}

#[tokio::test]
async fn a_cancel_stuck_behind_the_session_is_unproven_at_its_deadline() {
    let world = World::new("cancel-stuck");
    let adapter = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            cancel_deadline: Duration::from_millis(300),
            ..world.config(&[])
        },
    )
    .with_observer(world.recorder.clone());
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let wedge = turn("wedge", "WEDGE now");
    let big = turn("big", &"x".repeat(400_000));
    adapter.deliver_turn(&session, &wedge).await.unwrap();
    adapter.deliver_turn(&session, &big).await.unwrap();
    let id = adapter.turn_identity(&session, &big.attempt).await.unwrap();
    // The agent stops reading after answering, so the pump ends up blocked writing the next prompt.
    assert_eq!(
        world.recorder.settled("agent-a", "wedge").await,
        TurnOutcome::Completed
    );

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        adapter.cancel_provider_turn(&session, &big.attempt, &id),
    )
    .await
    .expect("a cancel must give up at its deadline");
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(settled_count(&world, "big"), 0);
}

#[tokio::test]
async fn a_cancel_that_gave_up_still_fences_the_successor() {
    let world = World::new("cancel-fence");
    let adapter = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            cancel_deadline: Duration::from_millis(300),
            ..world.config(&[])
        },
    )
    .with_observer(world.recorder.clone());
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let deaf = turn("deaf", "DEAF now");
    let next = turn("next", "echo me");
    adapter.deliver_turn(&session, &deaf).await.unwrap();
    adapter.deliver_turn(&session, &next).await.unwrap();
    world
        .recorder
        .until("deaf turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("deaf".into(), "deaf".into()))
        })
        .await;

    // The agent has stopped reading, so cancels pile up in the pipe until one write cannot finish.
    let mut gave_up = false;
    for _ in 0..20_000 {
        if adapter.cancel_turn(&session, &deaf.attempt).await.is_err() {
            gave_up = true;
            break;
        }
    }
    assert!(gave_up, "the pipe never filled");

    std::fs::write(world.root.join("store/answer"), b"").unwrap();
    let early = tokio::time::timeout(
        Duration::from_millis(300),
        world.recorder.settled("agent-a", "deaf"),
    )
    .await;
    assert!(
        early.is_err(),
        "the prompt finished, freeing its successor, while its cancel write was still pending"
    );

    std::fs::write(world.root.join("store/resume"), b"").unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "deaf").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        world.recorder.settled("agent-a", "next").await,
        TurnOutcome::Completed
    );
    let received = world.received();
    let next_at = received
        .iter()
        .position(|(_, m)| {
            m["method"] == "session/prompt" && m["params"]["prompt"][0]["text"] == "echo me"
        })
        .expect("the successor reached the agent");
    assert!(
        received[..next_at]
            .iter()
            .any(|(_, m)| m["method"] == "session/cancel")
    );
    assert!(
        received[next_at..]
            .iter()
            .all(|(_, m)| m["method"] != "session/cancel"),
        "a cancel was written after the successor started"
    );
}
