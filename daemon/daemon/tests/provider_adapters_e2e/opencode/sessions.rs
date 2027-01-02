use super::*;

#[tokio::test]
async fn an_opencode_that_does_not_run_under_akorts_rules_starts_no_agent() {
    fn allow(action: &str) -> Value {
        json!({ "action": action, "resource": "*", "effect": "allow" })
    }
    type Change = fn(&mut Vec<Value>);
    let cases: [(&str, Change, bool); 8] = [
        ("as given", |_| {}, true),
        (
            "a build agent of the project, overruled",
            |rules| rules.insert(0, allow("*")),
            true,
        ),
        (
            "one more tool is forbidden behind ours",
            |rules| rules.push(json!({ "action": "x", "resource": "*", "effect": "deny" })),
            true,
        ),
        ("another order", |rules| rules.swap(1, 2), false),
        ("the settings have no effect", |rules| rules.clear(), false),
        ("one rule is missing", |rules| drop(rules.pop()), false),
        (
            "a tool is allowed behind ours",
            |rules| rules.push(allow("question")),
            false,
        ),
        (
            "everything is allowed behind ours",
            |rules| rules.push(allow("*")),
            false,
        ),
    ];
    for (name, change, starts) in cases {
        let fixture = Fixture::new();
        let adapter = fixture.adapter(&Arc::default());
        let (k, spec) = (key("agent-a"), fixture.spec("ws-a"));
        let binding = SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap());
        let host = fixture.world.only_host();
        change(&mut host.rules.lock());
        match (adapter.spawn(&k, &spec, &binding).await, starts) {
            (Ok(_), true) => {
                let asked = host.state.lock().asked_rules.clone();
                assert_eq!(asked, [spec.cwd.display().to_string()], "{name}");
            }
            (Err(PoolError::LaunchRefused(words)), false) => {
                let refusal = "OpenCode 2.6.7 does not keep to the tools that Akort allows";
                assert!(words.starts_with(refusal), "{name}: {words}");
                assert!(!words.contains("question"), "{name}: {words}");
                let again = SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap());
                let resumed = adapter.resume(&k, &spec, "ses_any", &again).await;
                assert_eq!(resumed, Err(PoolError::LaunchRefused(words)), "{name}");
                assert!(
                    host.state.lock().sessions.is_empty(),
                    "{name}: a session was made"
                );
            }
            (launched, _) => panic!("{name}: {launched:?}"),
        }
    }
    println!("variants: 8");
}

#[tokio::test]
async fn an_opencode_below_the_lowest_version_is_refused_by_name_at_once() {
    // The start of what the real programs answer; after it the stand-in answers like 2.6.7, so waiting on would pass.
    let old = [
        ("1.19.6", 200, "<!doctype html>\n<html lang=\"en\""),
        ("2.0.5", 404, ""),
        ("2.2.7", 200, r#"{"version":"2.2.7","pid":3}"#),
    ];
    assert_eq!(old.len(), 3);
    for (version, status, body) in old {
        let fixture = Fixture::new();
        let adapter = fixture.adapter(&Arc::default());
        fixture
            .world
            .first_info
            .lock()
            .push_back((status, body.to_owned()));
        let refused = adapter
            .prepare(&key("agent-a"), &fixture.spec("ws-a"))
            .await;
        let Err(PoolError::LaunchRefused(words)) = &refused else {
            panic!("{version}: {refused:?}");
        };
        assert!(
            words.starts_with("Akort needs OpenCode 2.3.0 or newer"),
            "{version}: {words}"
        );
        assert!(words.contains("@opencode/cli"), "{version}: {words}");
        assert!(!words.contains("doctype"), "{version}: {words}");
    }
    println!("variants: 3");
}

#[tokio::test]
async fn a_host_that_says_it_is_still_starting_is_waited_for() {
    let fixture = Fixture::new();
    let adapter = fixture.adapter(&Arc::default());
    let starting = &recorded()["starting"];
    assert_eq!(starting["status"], 503);
    let starting = (503, starting["body"].to_string());
    fixture
        .world
        .first_info
        .lock()
        .extend([starting.clone(), starting]);
    open(&adapter, &fixture, "agent-a", "ws-a").await;
    assert!(fixture.world.only_host().first_info.lock().is_empty());
}

#[tokio::test]
async fn concurrent_sessions_share_one_host_with_interleaved_events() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding_a, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let (_, b) = open(&adapter, &fixture, "agent-b", "ws-b").await;

    let host = fixture.world.only_host();
    assert_eq!(a.control_channel_uri, b.control_channel_uri);
    assert_ne!(a.external_session_id, b.external_session_id);
    assert!(a.pid.is_none() && a.start_identity.is_none() && a.process_group_token.is_none());
    {
        let state = host.state.lock();
        let session = &state.sessions[&a.external_session_id];
        assert_eq!(
            session["metadata"]["akort"]["session_bind_token"],
            binding_a.session_bind_token.as_str()
        );
        assert_eq!(
            session["location"]["directory"],
            fixture.root.join("ws-a").to_str().unwrap()
        );
    }

    let turn_a = turn("intent-a", "turn-a", "hello a");
    let turn_b = turn("intent-b", "turn-b", "hello b");
    let (ack_a, ack_b) = tokio::join!(
        adapter.deliver_turn(&a, &turn_a),
        adapter.deliver_turn(&b, &turn_b)
    );
    let (ack_a, ack_b) = (ack_a.unwrap(), ack_b.unwrap());
    assert_ne!(ack_a, ack_b);
    assert_eq!(adapter.deliver_turn(&a, &turn_a).await.unwrap(), ack_a);
    assert_eq!(host.prompt_count(), 2);

    let delta = |launch: &SessionLaunch, text: &str| {
        host.emit(
            "session.text.delta",
            session_data(
                launch,
                json!({ "assistantMessageID": "msg_x", "ordinal": 0, "delta": text }),
            ),
        );
    };
    host.emit(
        "session.text.delta",
        json!({ "sessionID": "ses_foreign", "delta": "stray" }),
    );
    delta(&a, "A1");
    delta(&b, "B1");
    host.emit(
        "session.tool.input.started",
        session_data(&b, json!({ "id": "call-1", "name": "read" })),
    );
    delta(&a, "A2");
    host.emit(
        "session.tool.called",
        session_data(&b, json!({ "id": "call-1", "input": { "path": "x" } })),
    );
    delta(&b, "B2");
    host.emit(
        "session.step.started",
        session_data(
            &a,
            json!({ "assistantMessageID": "msg_step1", "model": { "providerID": "anthropic", "id": "sonnet" } }),
        ),
    );
    host.emit(
        "session.step.ended",
        session_data(
            &a,
            json!({ "assistantMessageID": "msg_step1", "finish": "stop", "cost": 0, "tokens": { "input": 100, "output": 20, "reasoning": 0, "cache": { "read": 30, "write": 0 } } }),
        ),
    );
    host.emit("session.execution.succeeded", session_data(&b, json!({})));
    host.emit(
        "session.execution.failed",
        session_data(
            &a,
            json!({ "error": { "type": "x", "message": "rate limited" } }),
        ),
    );

    assert_eq!(recorder.settled("turn-b").await, TurnOutcome::Completed);
    assert_eq!(
        recorder.settled("turn-a").await,
        TurnOutcome::Failed("rate limited".into())
    );
    assert_eq!(recorder.text_of("turn-a"), "A1A2");
    assert_eq!(recorder.text_of("turn-b"), "B1B2");
    assert!(
        recorder
            .seen
            .lock()
            .iter()
            .any(|(agent, seen)| agent == "agent-b"
                && *seen
                    == Seen::Tool(
                        "turn-b".into(),
                        ToolCallEvent {
                            id: "call-1".into(),
                            name: "read".into(),
                            arguments_json: r#"{"path":"x"}"#.into(),
                        }
                    ))
    );
    assert!(
        recorder.usage.lock().is_empty(),
        "usage must be keyed by attempt"
    );
    let usage = recorder.attempt_usage.lock().clone();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].0, "agent-a");
    assert_eq!(usage[0].1, turn_a.attempt);
    assert_eq!(usage[0].2.context_tokens, 150);
    assert_eq!(usage[0].2.cumulative_input_tokens, 130);
    assert_eq!(
        usage[0].2.session,
        Some(key("agent-a").sample_session(binding_a.session_gen))
    );
    let call = usage[0]
        .2
        .call
        .clone()
        .expect("opencode reports per-step tokens");
    assert_eq!(
        (
            call.call_key.as_str(),
            call.uncached_input_tokens,
            call.cached_read_tokens,
            call.output_tokens,
            call.cost_micros
        ),
        ("intent-a#msg_step1", 100, 30, 20, None),
        "a zero opencode cost is unpriced, not free"
    );
    assert_eq!(call.model_key, "anthropic/sonnet");
    host.emit("session.execution.succeeded", session_data(&a, json!({})));
    assert_eq!(recorder.settled_count("turn-a"), 1);

    assert_eq!(
        adapter.reconcile_turn(&a, "intent-a").await,
        TurnReconcile::Accepted(ack_a)
    );
    assert_eq!(
        adapter.reconcile_turn(&a, "never-sent").await,
        TurnReconcile::NotExecuted
    );
}

#[tokio::test]
async fn cancel_interrupts_a_running_turn_and_drops_a_queued_one() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();

    let running = turn("intent-1", "turn-1", "long job");
    adapter.deliver_turn(&a, &running).await.unwrap();
    host.emit(
        "session.text.delta",
        session_data(&a, json!({ "delta": "partial" })),
    );
    adapter.cancel_turn(&a, &running.attempt).await.unwrap();
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Cancelled);
    assert_eq!(recorder.text_of("turn-1"), "partial");
    assert_eq!(
        host.state.lock().interrupts,
        vec![a.external_session_id.clone()]
    );

    host.auto_deliver.store(false, Ordering::SeqCst);
    let queued = turn("intent-2", "turn-2", "queued");
    adapter.deliver_turn(&a, &queued).await.unwrap();
    assert_eq!(host.state.lock().inbox[&a.external_session_id].len(), 1);
    adapter.cancel_turn(&a, &queued.attempt).await.unwrap();
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Cancelled);
    assert!(host.state.lock().inbox[&a.external_session_id].is_empty());
    assert_eq!(host.state.lock().interrupts.len(), 1);
    assert_eq!(recorder.settled_count("turn-2"), 1);
}

#[tokio::test]
async fn turn_time_refusals_split_into_turn_rejected_and_transient_launch() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let request = turn("intent-1", "turn-1", "hello");

    host.refuse_with.store(400, Ordering::SeqCst);
    assert!(matches!(
        adapter.deliver_turn(&a, &request).await,
        Err(PoolError::TurnRejected(_))
    ));
    for status in [503, 429, 408] {
        host.refuse_with.store(status, Ordering::SeqCst);
        assert!(
            matches!(
                adapter.deliver_turn(&a, &request).await,
                Err(PoolError::Launch(_))
            ),
            "status {status}"
        );
    }
    assert_eq!(host.prompt_count(), 0);

    let mut ghost = a.clone();
    ghost.external_session_id = "ses_unattached".into();
    assert!(matches!(
        adapter.deliver_turn(&ghost, &request).await,
        Err(PoolError::TurnRejected(_))
    ));

    host.refuse_with.store(0, Ordering::SeqCst);
    adapter.deliver_turn(&a, &request).await.unwrap();
    host.emit(
        "session.text.delta",
        session_data(&a, json!({ "delta": "partial" })),
    );
    host.refuse_with.store(404, Ordering::SeqCst);
    assert!(matches!(
        adapter.cancel_turn(&a, &request.attempt).await,
        Err(PoolError::TurnRejected(_))
    ));
    host.refuse_with.store(502, Ordering::SeqCst);
    assert!(matches!(
        adapter.cancel_turn(&a, &request.attempt).await,
        Err(PoolError::Launch(_))
    ));
}

#[tokio::test]
async fn a_fresh_adapter_reattaches_and_refuses_mismatched_bindings() {
    let fixture = Fixture::new();
    let first_recorder = Arc::new(Recorder::default());
    let first = fixture.adapter(&first_recorder);
    let (binding, launch) = open(&first, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let delivered = turn("intent-1", "turn-1", "before restart");
    let ack = first.deliver_turn(&launch, &delivered).await.unwrap();
    drop(first);

    let recorder = Arc::new(Recorder::default());
    let fresh = fixture.adapter(&recorder);
    assert!(matches!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    session_bind_token: "bind:other".into(),
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch)
    ));
    assert!(matches!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    control_channel_uri: Some("http://127.0.0.1:1".into()),
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch)
    ));
    for refused in [
        SessionBinding {
            session_gen: binding.session_gen + 1,
            ..binding.clone()
        },
        SessionBinding {
            resume_attempt_id: "other-attempt".into(),
            ..binding.clone()
        },
    ] {
        assert!(matches!(
            fresh.reattach(&key("agent-a"), &refused).await,
            Err(ReattachRefused::Mismatch)
        ));
    }
    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    assert_eq!(reattached.launch, launch);
    assert_eq!(reattached.session_gen, binding.session_gen);
    assert_eq!(fixture.world.starts(), 1);

    assert_eq!(
        fresh.reconcile_turn(&reattached.launch, "intent-1").await,
        TurnReconcile::Accepted(ack.clone())
    );
    assert_eq!(
        fresh
            .deliver_turn(&reattached.launch, &delivered)
            .await
            .unwrap(),
        ack
    );
    assert_eq!(host.prompt_count(), 1);

    host.emit(
        "session.execution.succeeded",
        session_data(&launch, json!({})),
    );
    let next = turn("intent-2", "turn-2", "after restart");
    fresh.deliver_turn(&reattached.launch, &next).await.unwrap();
    host.wait_until(|state| state.prompts.len() == 2).await;
    host.emit(
        "session.text.delta",
        session_data(&launch, json!({ "delta": "still here" })),
    );
    host.emit(
        "session.execution.succeeded",
        session_data(&launch, json!({})),
    );
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Completed);
    assert_eq!(recorder.text_of("turn-2"), "still here");
    assert_eq!(first_recorder.settled_count("turn-2"), 0);

    fresh.terminate(&reattached.launch).await.unwrap();
    assert!(host.alive.load(Ordering::SeqCst));
    let after_terminate = fixture.adapter(&recorder);
    assert!(matches!(
        after_terminate.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Absent)
    ));
}

#[tokio::test]
async fn a_detached_terminate_is_not_running_only_on_the_hosts_proof() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding_a, la) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let (_, lb) = open(&adapter, &fixture, "agent-b", "ws-b").await;

    let detached = fixture.adapter(&recorder);
    assert_eq!(
        detached.terminate(&la).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(matches!(
        fixture
            .adapter(&recorder)
            .reattach(&key("agent-a"), &binding_a)
            .await,
        Err(ReattachRefused::Absent)
    ));
    for instance in std::fs::read_dir(fixture.root.join("state"))
        .unwrap()
        .flatten()
    {
        let _ = std::fs::remove_file(instance.path().join("bindings.json"));
    }
    assert!(
        matches!(
            detached.terminate(&lb).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "a tagged session missing from the sidecar is never NotRunning"
    );
}

#[tokio::test]
async fn host_listings_never_prove_absence() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let unknown = SessionBinding {
        session_bind_token: "bind:never".into(),
        ..binding.clone()
    };
    for reply in [
        json!({}),
        json!({ "data": "sessions" }),
        json!({ "data": [] }),
    ] {
        *host.list_reply.lock() = Some(reply.clone());
        let fresh = fixture.adapter(&recorder);
        for probe in [&binding, &unknown] {
            assert_eq!(
                fresh.reattach(&key("agent-a"), probe).await,
                Err(ReattachRefused::Mismatch),
                "{reply} {probe:?}"
            );
        }
        assert!(
            matches!(
                fresh.terminate(&launch).await,
                Err(PoolError::BindingMismatch(_))
            ),
            "{reply}"
        );
    }
    *host.list_reply.lock() = None;
    let fresh = fixture.adapter(&recorder);
    assert!(fresh.reattach(&key("agent-a"), &binding).await.is_ok());
}

#[tokio::test]
async fn an_attached_terminate_never_turns_a_host_listing_into_absence() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    for reply in [
        json!({ "data": [] }),
        json!({}),
        json!({ "data": "sessions" }),
    ] {
        let attached = fixture.adapter(&recorder);
        attached.reattach(&key("agent-a"), &binding).await.unwrap();
        *host.list_reply.lock() = Some(reply.clone());
        assert!(attached.terminate(&launch).await.is_err(), "{reply}");
        *host.list_reply.lock() = None;
        assert!(
            fixture
                .adapter(&recorder)
                .reattach(&key("agent-a"), &binding)
                .await
                .is_ok(),
            "{reply}"
        );
    }
    *host.list_reply.lock() = Some(json!({ "data": [] }));
    assert!(matches!(
        adapter.terminate(&launch).await,
        Err(PoolError::BindingMismatch(_))
    ));
    *host.list_reply.lock() = None;
    assert!(
        fixture
            .adapter(&recorder)
            .reattach(&key("agent-a"), &binding)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_tagged_session_missing_from_the_sidecar_is_never_absent() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    for instance in std::fs::read_dir(fixture.root.join("state"))
        .unwrap()
        .flatten()
    {
        let _ = std::fs::remove_file(instance.path().join("bindings.json"));
    }

    assert!(
        matches!(
            adapter.terminate(&launch).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "an empty sidecar on the cached host proves nothing"
    );
    let fresh = fixture.adapter(&recorder);
    assert!(matches!(
        fresh.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Mismatch)
    ));
}

#[tokio::test]
async fn a_restarted_host_gets_a_new_uri_and_old_bindings_are_refused() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let old = fixture.world.only_host();
    adapter
        .deliver_turn(&launch, &turn("intent-1", "turn-1", "in flight"))
        .await
        .unwrap();

    old.crash();
    assert_eq!(
        recorder.settled("turn-1").await,
        TurnOutcome::Failed("opencode event stream ended".into())
    );

    let prepared = adapter
        .prepare(&key("agent-a"), &fixture.spec("ws-a"))
        .await
        .unwrap();
    assert_ne!(prepared.control_channel_uri, launch.control_channel_uri);
    assert_eq!(adapter.supervisor().restarts("acct"), 1);
    assert_eq!(fixture.world.starts(), 2);

    assert!(matches!(
        adapter.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Mismatch)
    ));
    assert!(matches!(
        adapter
            .spawn(&key("agent-a"), &fixture.spec("ws-a"), &binding)
            .await,
        Err(PoolError::BindingMismatch(_))
    ));
    let fresh = fixture.adapter(&recorder);
    assert!(matches!(
        fresh.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Mismatch)
    ));

    let rebound = SessionBinding::fresh(prepared);
    let relaunched = adapter
        .resume(
            &key("agent-a"),
            &fixture.spec("ws-a"),
            &launch.external_session_id,
            &rebound,
        )
        .await;
    assert!(
        matches!(relaunched, Err(PoolError::LaunchRefused(ref message)) if message.contains("no session")),
        "{relaunched:?}"
    );
    let new_host = fixture.world.host(900_001);
    assert!(new_host.state.lock().sessions.is_empty());
}

#[tokio::test]
async fn spawn_refuses_a_missing_workspace_before_touching_the_host() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let spec = fixture.spec("does-not-exist");
    let prepared = adapter.prepare(&key("agent-a"), &spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    assert!(matches!(
        adapter.spawn(&key("agent-a"), &spec, &binding).await,
        Err(PoolError::LaunchRefused(_))
    ));
    assert!(fixture.world.only_host().state.lock().sessions.is_empty());
}

async fn fail_turn(
    adapter: &OpenCodeServe,
    recorder: &Recorder,
    host: &MockHost,
    launch: &SessionLaunch,
    intent: &str,
    error: Value,
) -> Vec<ProviderSignal> {
    let request = turn(intent, &format!("turn-{intent}"), "go");
    adapter.deliver_turn(launch, &request).await.unwrap();
    host.emit(
        "session.execution.failed",
        session_data(launch, json!({ "error": error })),
    );
    assert!(matches!(
        recorder.settled(&request.attempt.turn_id).await,
        TurnOutcome::Failed(_)
    ));
    recorder.errors_of(&request.attempt.turn_id)
}

#[tokio::test]
async fn failed_executions_report_classified_provider_errors_before_settling() {
    use akort_proto::v1::ErrorClass;
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();

    let quota = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "quota",
        json!({ "type": "APIError", "message": "Usage limit reached. Try again in 3 days.", "statusCode": 429 }),
    )
    .await;
    assert_eq!(quota.len(), 1);
    assert_eq!(classify(&quota[0]), ErrorClass::MacroQuotaExhausted);
    assert_eq!(quota[0].retry_after_ms, Some(3 * 86_400_000));
    assert!(quota[0].resets_at.is_some());

    let cooldown = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "cooldown",
        json!({ "type": "APIError", "message": "Rate limit exceeded", "statusCode": 429, "responseHeaders": { "Retry-After-Ms": "20000" } }),
    )
    .await;
    assert_eq!(cooldown.len(), 1);
    assert_eq!(classify(&cooldown[0]), ErrorClass::MicroRateLimit);
    assert_eq!(cooldown[0].retry_after_ms, Some(20_000));

    let throttled = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "throttled",
        json!({ "type": "APIError", "message": "slow down", "data": { "statusCode": 429, "responseHeaders": { "retry-after": "7" } } }),
    )
    .await;
    assert_eq!(throttled[0].retry_after_ms, Some(7_000));

    for (intent, error, class) in [
        (
            "outage",
            json!({ "type": "APIError", "message": "upstream down", "statusCode": 503 }),
            ErrorClass::ProviderOutage,
        ),
        (
            "auth",
            json!({ "type": "ProviderAuthError", "message": "invalid key" }),
            ErrorClass::FatalConfig,
        ),
        (
            "network",
            json!({ "type": "UnknownError", "message": "fetch failed: connect ECONNREFUSED 127.0.0.1:443" }),
            ErrorClass::TransientNetwork,
        ),
    ] {
        let signals = fail_turn(&adapter, &recorder, &host, &a, intent, error).await;
        assert_eq!(signals.len(), 1, "{intent}");
        assert_eq!(classify(&signals[0]), class, "{intent}");
    }

    let aborted = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "aborted",
        json!({ "type": "MessageAbortedError", "message": "aborted by the user" }),
    )
    .await;
    assert!(aborted.is_empty(), "{aborted:?}");
}
