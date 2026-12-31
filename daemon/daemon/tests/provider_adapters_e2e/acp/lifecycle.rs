use super::*;

#[tokio::test]
async fn negotiated_multiplexing_runs_two_sessions_on_one_host() {
    let world = World::new("mux");
    let adapter = world.adapter(&["--multiplex"]);
    let (_, a) = launch(&adapter, &world, "agent-a").await;
    let (_, b) = launch(&adapter, &world, "agent-b").await;
    assert_eq!(a.control_channel_uri, b.control_channel_uri);
    assert_ne!(a.external_session_id, b.external_session_id);
    assert_eq!(pids(&world.received_method("session/new")).len(), 1);
    assert_eq!(world.host_records().len(), 1);

    let (turn_a, turn_b) = (turn("ia", "hello a"), turn("ib", "hello b"));
    let (ack_a, ack_b) = tokio::join!(
        adapter.deliver_turn(&a, &turn_a),
        adapter.deliver_turn(&b, &turn_b),
    );
    let ack_a = ack_a.unwrap();
    ack_b.unwrap();
    assert_eq!(
        adapter.deliver_turn(&a, &turn("ia", "hello a")).await,
        Ok(ack_a.clone())
    );
    assert_eq!(
        world.recorder.settled("agent-a", "ia").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        world.recorder.settled("agent-b", "ib").await,
        TurnOutcome::Completed
    );
    assert_eq!(world.received_method("session/prompt").len(), 2);
    assert_eq!(
        world.recorder.of("agent-a")[..2],
        [
            Seen::Tool(
                "ia".into(),
                ToolCallEvent {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    arguments_json: r#"{"path":"a.rs"}"#.into(),
                }
            ),
            Seen::Text(
                "ia".into(),
                format!("echo[{}]:hello a", a.external_session_id)
            ),
        ]
    );
    assert!(world.recorder.of("agent-b").contains(&Seen::Text(
        "ib".into(),
        format!("echo[{}]:hello b", b.external_session_id)
    )));
    assert_eq!(
        adapter.reconcile_turn(&a, "ia").await,
        TurnReconcile::Accepted(ack_a)
    );
    assert!(
        matches!(
            adapter.reconcile_turn(&a, "never").await,
            TurnReconcile::Unknown(_)
        ),
        "ACP cannot prove an agent never received a prompt"
    );

    assert_eq!(adapter.terminate(&a).await, Ok(TerminateOutcome::Unbound));
    assert!(
        adapter.terminate(&a).await.is_err(),
        "an already-dropped binding proves nothing a second time"
    );
    let host = &world.host_records()[0];
    assert!(alive(
        host["pid"].as_u64().unwrap(),
        host["start_identity"].as_str().unwrap()
    ));
}

#[tokio::test]
async fn a_missing_binary_or_relative_cwd_is_a_permanent_refusal() {
    let world = World::new("refuse");
    let missing = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            binary: world.root.join("no-such-agent"),
            ..world.config(&[])
        },
    );
    let refused = missing.prepare(&key("agent-a"), &world.spec()).await;
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    assert!(world.host_records().is_empty());

    let adapter = world.adapter(&[]);
    let prepared = adapter
        .prepare(&key("agent-a"), &world.spec())
        .await
        .unwrap();
    let relative = LaunchSpec {
        cwd: PathBuf::from("relative"),
        ..LaunchSpec::default()
    };
    let refused = adapter
        .spawn(&key("agent-a"), &relative, &SessionBinding::fresh(prepared))
        .await;
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    assert!(world.received_method("session/new").is_empty());
}

#[tokio::test]
async fn non_multiplexing_agents_get_one_host_per_session() {
    let world = World::new("solo");
    let adapter = world.adapter(&[]);
    let (_, a) = launch(&adapter, &world, "agent-a").await;
    let (_, b) = launch(&adapter, &world, "agent-b").await;
    assert_ne!(a.control_channel_uri, b.control_channel_uri);
    assert_eq!(pids(&world.received_method("session/new")).len(), 2);
    assert_eq!(world.host_records().len(), 2);

    assert_eq!(
        adapter.terminate(&a).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_eq!(world.host_records().len(), 1);
    assert!(adapter.deliver_turn(&a, &turn("late", "x")).await.is_err());
}

#[tokio::test]
async fn an_adopted_single_session_host_is_not_running_only_after_its_exit_is_seen() {
    let world = World::new("solo-adopted");
    let first = world.adapter(&[]);
    let (binding, _) = launch(&first, &world, "agent-a").await;
    drop(first);
    let fresh = world.adapter(&[]);
    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    assert_eq!(
        fresh.terminate(&reattached.launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(world.host_records().is_empty());
}

#[tokio::test]
async fn a_terminated_session_rejects_turns_but_a_dead_host_stays_transient() {
    let world = World::new("mux");
    let adapter = world.adapter(&["--multiplex"]);
    let (_, a) = launch(&adapter, &world, "agent-a").await;
    let (_, b) = launch(&adapter, &world, "agent-b").await;
    adapter.terminate(&a).await.unwrap();
    assert!(matches!(
        adapter.deliver_turn(&a, &turn("late", "x")).await,
        Err(PoolError::TurnRejected(_))
    ));

    adapter
        .deliver_turn(&b, &turn("slow", "SLOW please"))
        .await
        .unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;
    let record = &world.host_records()[0];
    let host = SessionLaunch {
        pid: record["pid"].as_u64().map(|pid| pid as u32),
        start_identity: record["start_identity"].as_str().map(str::to_owned),
        external_session_id: "kill".into(),
        control_channel_uri: None,
        session_bind_token: String::new(),
        process_group_token: None,
    };
    terminate_verified(&ProcfsHost, &host).unwrap();
    assert!(matches!(
        world.recorder.settled("agent-b", "slow").await,
        TurnOutcome::Failed(_)
    ));
    assert!(matches!(
        adapter.deliver_turn(&b, &turn("after", "y")).await,
        Err(PoolError::Launch(_))
    ));
    assert!(matches!(
        adapter.cancel_turn(&b, &turn("after", "").attempt).await,
        Err(PoolError::Launch(_))
    ));
}

#[tokio::test]
async fn load_session_resumes_natively_on_a_fresh_host() {
    let world = World::new("load");
    let adapter = world.adapter(&["--load-session"]);
    let (_, first) = launch(&adapter, &world, "agent-a").await;
    assert_eq!(
        adapter.terminate(&first).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(world.host_records().is_empty());

    let binding = rebind(&adapter, &world, "agent-a").await;
    assert_ne!(binding.control_channel_uri, first.control_channel_uri);
    let resumed = adapter
        .resume(
            &key("agent-a"),
            &world.spec(),
            &first.external_session_id,
            &binding,
        )
        .await
        .unwrap();
    binding.check(RuntimeClass::Multiplexed, &resumed).unwrap();
    assert_eq!(resumed.external_session_id, first.external_session_id);
    let loads = world.received_method("session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(
        loads[0].1["params"]["sessionId"],
        first.external_session_id.as_str()
    );

    adapter
        .deliver_turn(&resumed, &turn("after-load", "again"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "after-load").await,
        TurnOutcome::Completed
    );
    assert!(
        !world
            .recorder
            .of("agent-a")
            .iter()
            .any(|seen| matches!(seen, Seen::Text(_, text) if text.contains("history"))),
        "history streamed during session/load must not reach the turn observer"
    );
}

#[tokio::test]
async fn without_load_session_resume_refuses_and_the_next_turn_carries_the_replay() {
    let world = World::new("replay");
    let adapter = world.adapter(&[]);
    let (_, first) = launch(&adapter, &world, "agent-a").await;
    adapter.terminate(&first).await.unwrap();

    let binding = rebind(&adapter, &world, "agent-a").await;
    let refused = adapter
        .resume(
            &key("agent-a"),
            &world.spec(),
            &first.external_session_id,
            &binding,
        )
        .await;
    assert!(
        matches!(refused, Err(PoolError::ResumeUnsupported(_))),
        "{refused:?}"
    );
    assert!(world.received_method("session/load").is_empty());

    let fresh = adapter
        .spawn(&key("agent-a"), &world.spec(), &binding)
        .await
        .unwrap();
    assert_ne!(fresh.external_session_id, first.external_session_id);
    let replay = HandoffReplay {
        packet_id: "hibernation:agent-a:1".into(),
        covered_from: 1,
        covered_to: 2,
        summary: None,
        messages: vec![ReplayMessage {
            ordinal: 1,
            role: ReplayRole::Owner,
            text: "REPLAYED-CONTEXT-42".into(),
        }],
    };
    let first_turn = TurnRequest {
        replay: Some(replay),
        ..turn("wake", "continue")
    };
    adapter.deliver_turn(&fresh, &first_turn).await.unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "wake").await,
        TurnOutcome::Completed
    );
    let prompts = world.received_method("session/prompt");
    let blocks = prompts[0].1["params"]["prompt"].as_array().unwrap().clone();
    assert_eq!(blocks.len(), 2);
    let replayed = blocks[0]["text"].as_str().unwrap();
    assert!(replayed.contains("<akort-handoff") && replayed.contains("REPLAYED-CONTEXT-42"));
    assert_eq!(blocks[1]["text"], "continue");
}

#[tokio::test]
async fn permission_requests_are_answered_with_a_reject_option() {
    let world = World::new("perm");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    adapter
        .deliver_turn(&session, &turn("perm", "PERMISSION needed"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "perm").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        world.permission_answers(),
        vec![serde_json::json!({ "outcome": { "outcome": "selected", "optionId": "no" } })]
    );
}

#[tokio::test]
async fn a_fresh_supervisor_reattaches_the_live_host_and_refuses_mismatches() {
    let world = World::new("reattach");
    let first = world.adapter(&["--multiplex"]);
    let (binding, launched) = launch(&first, &world, "agent-a").await;
    drop(first);

    let fresh = world.adapter(&["--multiplex"]);
    assert_eq!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    session_bind_token: new_bind_token(),
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch),
        "ACP keeps bindings akortd-side, so an unknown token never proves absence"
    );
    let silent_host = SessionBinding {
        control_channel_uri: binding
            .control_channel_uri
            .as_ref()
            .map(|uri| format!("{uri}-gone")),
        ..binding.clone()
    };
    assert_ne!(
        fresh.reattach(&key("agent-a"), &silent_host).await,
        Err(ReattachRefused::Absent),
        "a host that does not answer never proves absence"
    );
    let mismatched = [
        SessionBinding {
            session_gen: binding.session_gen + 1,
            ..binding.clone()
        },
        SessionBinding {
            resume_attempt_id: "other".into(),
            ..binding.clone()
        },
    ];
    for wrong in &mismatched {
        assert_eq!(
            fresh.reattach(&key("agent-a"), wrong).await,
            Err(ReattachRefused::Mismatch),
            "{wrong:?}"
        );
    }
    let foreign = SessionKey {
        account_key: "acct-other".into(),
        ..key("agent-a")
    };
    assert_eq!(
        fresh.reattach(&foreign, &binding).await,
        Err(ReattachRefused::Mismatch)
    );
    assert_eq!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    control_channel_uri: None,
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::NotReconnectable)
    );

    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    assert_eq!(reattached.launch, launched);
    assert_eq!(reattached.session_gen, binding.session_gen);
    assert_eq!(world.received_method("initialize").len(), 1);
    fresh
        .deliver_turn(&reattached.launch, &turn("post-restart", "still there?"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "post-restart").await,
        TurnOutcome::Completed
    );
}

#[tokio::test]
async fn prompt_errors_report_classified_provider_evidence_before_settling() {
    use akort_proto::v1::ErrorClass;
    let world = World::new("errors");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;

    let fail = |error: Value| format!("FAIL {error}");
    let cases = [
        (
            "quota",
            serde_json::json!({ "code": -32000, "message": "Quota exhausted, retry in 2 days", "data": { "status": "RESOURCE_EXHAUSTED", "httpStatus": 429 } }),
            Some(ErrorClass::MacroQuotaExhausted),
        ),
        (
            "cooldown",
            serde_json::json!({ "code": 429, "message": "rate limited", "data": { "retryAfterMs": 20000 } }),
            Some(ErrorClass::MicroRateLimit),
        ),
        (
            "outage",
            serde_json::json!({ "code": -32000, "message": "backend", "data": { "statusCode": 503 } }),
            Some(ErrorClass::ProviderOutage),
        ),
        (
            "auth",
            serde_json::json!({ "code": -32000, "message": "login required", "data": { "status": "UNAUTHENTICATED" } }),
            Some(ErrorClass::FatalConfig),
        ),
        (
            "network",
            serde_json::json!({ "code": -32000, "message": "connect ECONNREFUSED 10.0.0.1:443" }),
            Some(ErrorClass::TransientNetwork),
        ),
        (
            "invalid",
            serde_json::json!({ "code": -32602, "message": "invalid params" }),
            None,
        ),
    ];
    for (intent, error, class) in cases {
        adapter
            .deliver_turn(&session, &turn(intent, &fail(error)))
            .await
            .unwrap();
        assert!(matches!(
            world.recorder.settled("agent-a", intent).await,
            TurnOutcome::Failed(_)
        ));
        let signals = world.recorder.errors_of(intent);
        assert_eq!(
            signals.iter().map(classify).collect::<Vec<_>>(),
            class.into_iter().collect::<Vec<_>>(),
            "{intent}: {signals:?}"
        );
    }
    let quota = &world.recorder.errors_of("quota")[0];
    assert_eq!(quota.retry_after_ms, Some(2 * 86_400_000));
    assert!(quota.resets_at.is_some());
    assert_eq!(
        world.recorder.errors_of("cooldown")[0].retry_after_ms,
        Some(20_000)
    );

    adapter
        .deliver_turn(&session, &turn("ok", "hello"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "ok").await,
        TurnOutcome::Completed
    );
    assert!(world.recorder.errors_of("ok").is_empty());
    assert!(
        world.recorder.usage.lock().is_empty(),
        "an agent that names no model reports no usage, so nothing can arm rotation"
    );
    assert!(matches!(
        adapter
            .steer_turn(&session, &turn("ok", "").attempt, "more")
            .await,
        Err(PoolError::Unsupported(_))
    ));
}
