use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_agents_run_in_separate_hosts_with_interleaved_streams() {
    let scratch = Scratch::new("cx-mux");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let (a, b) = (key("agent-a"), key("agent-b"));
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, lb) = spawn_session(&adapter, &scratch, &b, |b| b).await;
    assert_ne!(
        la.control_channel_uri, lb.control_channel_uri,
        "two agents never share one sandboxed host"
    );
    assert_ne!(la.external_session_id, lb.external_session_id);
    assert_eq!(
        (
            la.pid,
            la.start_identity.as_ref(),
            la.process_group_token.as_ref()
        ),
        (None, None, None)
    );
    assert_eq!(scratch.host_dirs().len(), 2, "one host per agent");
    assert_eq!(adapter.containment_mode(&la), Some(containment().1));
    let (_, la2) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    assert_eq!(
        la2.control_channel_uri, la.control_channel_uri,
        "one agent's sessions multiplex its own host"
    );
    assert_ne!(la2.external_session_id, la.external_session_id);
    assert_eq!(scratch.host_dirs().len(), 2);
    for (agent, launch) in [("agent-a", &la), ("agent-b", &lb)] {
        let dir = socket_dir(launch.control_channel_uri.as_deref().unwrap());
        assert!(
            dir.starts_with(scratch.state_dir().join("agent-home").join(agent)),
            "{dir:?} is not in {agent}'s home"
        );
    }

    let text_a = "alpha beta gamma delta epsilon zeta eta theta tool";
    let text_b = "one two three four five six seven eight edit";
    let (ta, tb) = (attempt("a1"), attempt("b1"));
    let (turn_a, turn_b) = (turn(&ta, text_a), turn(&tb, text_b));
    let (acked_a, acked_b) = tokio::join!(
        adapter.deliver_turn(&la, &turn_a),
        adapter.deliver_turn(&lb, &turn_b),
    );
    let (acked_a, acked_b) = (acked_a.unwrap(), acked_b.unwrap());
    assert_ne!(acked_a.runtime_ack_id, acked_b.runtime_ack_id);
    assert_eq!(recorder.settled("turn-a1").await, TurnOutcome::Completed);
    assert_eq!(recorder.settled("turn-b1").await, TurnOutcome::Completed);

    assert_eq!(recorder.text_of("turn-a1"), expected_echo(text_a));
    assert_eq!(recorder.text_of("turn-b1"), expected_echo(text_b));
    let seen = recorder.seen();
    let text_agents: Vec<&str> = seen
        .iter()
        .filter(|(_, s)| matches!(s, Seen::Text(..)))
        .map(|(agent, _)| agent.as_str())
        .collect();
    for (agent, s) in &seen {
        if let Seen::Text(turn_id, _) = s {
            assert_eq!(
                agent,
                if turn_id == "turn-a1" {
                    "agent-a"
                } else {
                    "agent-b"
                }
            );
        }
    }
    let switches = text_agents.windows(2).filter(|w| w[0] != w[1]).count();
    assert!(switches >= 2, "streams did not interleave: {text_agents:?}");
    assert!(seen.contains(&(
        "agent-a".into(),
        Seen::Tool("turn-a1".into(), "shell".into())
    )));
    assert!(seen.contains(&("agent-a".into(), Seen::Command("echo hi".into()))));
    assert!(seen.contains(&("agent-b".into(), Seen::FileEdit("src/lib.rs".into(), 3))));
    for agent in ["agent-a", "agent-b"] {
        assert!(
            seen.iter().any(|(who, s)| who == agent
                && matches!(s, Seen::Usage(u) if u.context_tokens > 100 && u.cumulative_input_tokens >= u.context_tokens)),
            "no usage for {agent}: {seen:?}"
        );
    }
    let usage_a = seen
        .iter()
        .find_map(|(who, s)| match s {
            Seen::Usage(u) if who == "agent-a" => Some(u.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        usage_a.session,
        Some(a.sample_session(binding_a.session_gen))
    );
    let call = usage_a.call.expect("codex reports per-call tokens");
    assert_eq!(call.call_key, "intent-a1");
    assert_eq!(call.uncached_input_tokens, 100 + text_a.len() as u64);
    assert_eq!(call.output_tokens, text_a.split_whitespace().count() as u64);

    let retried = adapter.deliver_turn(&la, &turn(&ta, text_a)).await.unwrap();
    assert_eq!(retried, acked_a);
    let uri = la.control_channel_uri.as_deref().unwrap();
    assert_eq!(
        turn_starts(uri, "intent-a1"),
        1,
        "a retried intent was replayed"
    );
    assert_eq!(
        adapter.reconcile_turn(&la, "intent-a1").await,
        TurnReconcile::Accepted(acked_a)
    );
    assert_eq!(
        adapter.reconcile_turn(&la, "intent-never").await,
        TurnReconcile::NotExecuted
    );
    assert_eq!(recorder.settles_of("turn-a1"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_usage_snapshot_is_counted_once_across_turns() {
    let scratch = Scratch::new("cx-resend");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let mut calls = Vec::new();
    for (name, text) in [("r1", "hello resend"), ("r2", "again")] {
        let attempt = attempt(name);
        adapter
            .deliver_turn(&launch, &turn(&attempt, text))
            .await
            .unwrap();
        let turn_id = format!("turn-{name}");
        assert_eq!(recorder.settled(&turn_id).await, TurnOutcome::Completed);
        let call = recorder
            .seen
            .lock()
            .iter()
            .filter_map(|(_, seen)| match seen {
                Seen::Usage(usage) => usage.call.clone(),
                _ => None,
            })
            .find(|call| call.call_key == attempt.intent_key)
            .expect("usage for the turn");
        calls.push((
            call.uncached_input_tokens,
            call.cached_read_tokens,
            call.output_tokens,
        ));
    }
    assert_eq!(
        calls,
        [(100 + 12, 0, 2), (100 + 5, 0, 1)],
        "the resent snapshot (same last, unchanged total) adds nothing, in its turn or the next"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_interrupts_the_running_turn() {
    let scratch = Scratch::new("cx-cancel");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let slow = attempt("slow");
    adapter
        .deliver_turn(&launch, &turn(&slow, "slow stream"))
        .await
        .unwrap();
    recorder.first_text("turn-slow").await;
    adapter.cancel_turn(&launch, &slow).await.unwrap();
    assert_eq!(recorder.settled("turn-slow").await, TurnOutcome::Cancelled);
    let unknown = attempt("never-delivered");
    adapter.cancel_turn(&launch, &unknown).await.unwrap();

    let next = attempt("after");
    adapter
        .deliver_turn(&launch, &turn(&next, "still here"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-after").await, TurnOutcome::Completed);
    assert_eq!(recorder.settles_of("turn-slow"), 1);
    assert_eq!(
        adapter.cancel_turn(&launch, &next).await,
        Ok(()),
        "cancelling a settled turn is a benign race"
    );

    let rejected = attempt("rejected");
    let refused = adapter
        .deliver_turn(&launch, &turn(&rejected, "reject this"))
        .await;
    assert!(
        matches!(refused, Err(PoolError::TurnRejected(_))),
        "{refused:?}"
    );
    assert_eq!(
        adapter.reconcile_turn(&launch, "intent-rejected").await,
        TurnReconcile::NotExecuted
    );

    let pinned = attempt("pinned");
    adapter
        .deliver_turn(&launch, &turn(&pinned, "slow pinned"))
        .await
        .unwrap();
    recorder.first_text("turn-pinned").await;
    let refused = adapter.cancel_turn(&launch, &pinned).await;
    assert!(
        matches!(refused, Err(PoolError::TurnRejected(_))),
        "{refused:?}"
    );
}

pub(super) fn usage_call(
    recorder: &Recorder,
    intent_key: &str,
) -> akort_daemon_kernel::usage::CallUsage {
    recorder
        .seen()
        .into_iter()
        .find_map(|(_, seen)| match seen {
            Seen::Usage(usage) => usage.call.filter(|call| call.call_key == intent_key),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no usage for {intent_key}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_is_reported_under_its_attempt() {
    let scratch = Scratch::new("cx-attempt-usage");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    for name in ["u1", "u2"] {
        adapter
            .deliver_turn(&launch, &turn(&attempt(name), "count me"))
            .await
            .unwrap();
        assert_eq!(
            recorder.settled(&format!("turn-{name}")).await,
            TurnOutcome::Completed
        );
    }
    let attempts: Vec<String> = recorder
        .seen()
        .into_iter()
        .filter_map(|(_, seen)| match seen {
            Seen::AttemptUsage(turn_id) => Some(turn_id),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, ["turn-u1", "turn-u2"]);
    assert_eq!(usage_call(&recorder, "intent-u2").output_tokens, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_errors_are_classified_with_their_retry_evidence() {
    let scratch = Scratch::new("cx-errors");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let cases = [
        ("usage", ErrorClass::MacroQuotaExhausted),
        ("rate", ErrorClass::MicroRateLimit),
        ("net", ErrorClass::TransientNetwork),
        ("auth", ErrorClass::FatalConfig),
        ("overload", ErrorClass::ProviderOutage),
    ];
    for (kind, class) in cases {
        let attempt = attempt(kind);
        adapter
            .deliver_turn(&launch, &turn(&attempt, &format!("go fail:{kind}")))
            .await
            .unwrap();
        let outcome = recorder.settled(&attempt.turn_id).await;
        assert!(
            matches!(outcome, TurnOutcome::Failed(_)),
            "{kind}: {outcome:?}"
        );
        let seen = recorder.seen();
        let error_at = seen
            .iter()
            .position(|(_, s)| matches!(s, Seen::ProviderError(id, _) if *id == attempt.turn_id))
            .unwrap_or_else(|| panic!("{kind}: no provider error: {seen:?}"));
        let settled_at = seen
            .iter()
            .position(|(_, s)| matches!(s, Seen::Settled(id, _) if *id == attempt.turn_id))
            .unwrap();
        assert!(
            error_at < settled_at,
            "{kind}: the signal precedes the terminal event"
        );
        let Seen::ProviderError(_, signal) = &seen[error_at].1 else {
            unreachable!()
        };
        assert_eq!(classify(signal), class, "{kind}: {signal:?}");
        assert!(signal.reason_code.starts_with("codex:"));
        match kind {
            "usage" => {
                assert_eq!(signal.retry_after_ms, Some(51 * 3_600_000 + 300_000));
                assert!(signal.resets_at.is_some());
            }
            "rate" => assert_eq!(signal.retry_after_ms, Some(20_000)),
            _ => assert_eq!(signal.retry_after_ms, None),
        }
    }
    let healthy = attempt("healthy");
    adapter
        .deliver_turn(&launch, &turn(&healthy, "all good"))
        .await
        .unwrap();
    recorder.settled("turn-healthy").await;
    assert!(
        !recorder
            .seen()
            .iter()
            .any(|(_, s)| matches!(s, Seen::ProviderError(id, _) if id == "turn-healthy")),
        "a completed turn is no provider error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_injects_into_the_running_turn_when_the_version_is_pinned() {
    let scratch = Scratch::new("cx-steer");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let running = attempt("steered");
    adapter
        .deliver_turn(&launch, &turn(&running, "slow stream"))
        .await
        .unwrap();
    recorder.first_text("turn-steered").await;

    adapter
        .steer_turn(&launch, &running, "redirect now")
        .await
        .unwrap();
    recorder
        .until(|seen| {
            seen.iter().any(|(_, s)| {
                matches!(s, Seen::Text(id, delta) if id == "turn-steered" && delta.contains("steer<redirect now>"))
            })
        })
        .await;
    let steers = requests(&uri, "turn/steer");
    assert_eq!(steers.len(), 1);
    assert_eq!(
        Some(
            steers[0]["params"]["expectedTurnId"]
                .as_str()
                .unwrap()
                .to_owned()
        ),
        adapter.turn_identity(&launch, &running).await
    );

    let never = attempt("never-delivered");
    assert!(matches!(
        adapter.steer_turn(&launch, &never, "x").await,
        Err(PoolError::TurnRejected(_))
    ));
    adapter.cancel_turn(&launch, &running).await.unwrap();
    assert_eq!(
        recorder.settled("turn-steered").await,
        TurnOutcome::Cancelled
    );
    assert!(
        matches!(
            adapter.steer_turn(&launch, &running, "too late").await,
            Err(PoolError::TurnRejected(_))
        ),
        "a settled turn cannot be steered"
    );
    assert_eq!(requests(&uri, "turn/steer").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_is_unsupported_without_a_pin_or_below_it() {
    let scratch = Scratch::new("cx-nosteer");
    for pin in [None, Some((9, 0, 0))] {
        let recorder = Arc::new(Recorder::default());
        let adapter = scratch.adapter_with(&recorder, |config| config.steer_since = pin);
        let a = key("agent-a");
        let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
        let running = attempt("plain");
        adapter
            .deliver_turn(&launch, &turn(&running, "slow stream"))
            .await
            .unwrap();
        recorder.first_text("turn-plain").await;
        assert_eq!(
            adapter.steer_turn(&launch, &running, "redirect").await,
            Err(PoolError::Unsupported("steer_turn")),
            "pin {pin:?}"
        );
        let uri = launch.control_channel_uri.clone().unwrap();
        assert!(requests(&uri, "turn/steer").is_empty());
        adapter.cancel_turn(&launch, &running).await.unwrap();
        assert_eq!(recorder.settled("turn-plain").await, TurnOutcome::Cancelled);
        adapter.terminate(&launch).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreported_executed_model_is_empty_never_the_requested_model() {
    let scratch = Scratch::new("cx-unreported-model");
    let script = scratch.0.join("mock-without-model.py");
    let source = MOCK_APP_SERVER.replacen("\"model\": params.get(\"model\") or \"mock\", ", "", 1);
    assert_ne!(
        source, MOCK_APP_SERVER,
        "mock must report a model by default"
    );
    common::write_program(&script, source);
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| config.binary = script);
    let a = key("agent-a");
    let spec = LaunchSpec {
        model: Some("gpt-6.2".into()),
        ..scratch.spec()
    };
    let binding = SessionBinding::fresh(adapter.prepare(&a, &spec).await.unwrap());
    let launch = adapter.spawn(&a, &spec, &binding).await.unwrap();
    binding.check(RuntimeClass::Multiplexed, &launch).unwrap();
    let running = attempt("model");
    adapter
        .deliver_turn(&launch, &turn(&running, "say hi"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-model").await, TurnOutcome::Completed);
    let uri = launch.control_channel_uri.clone().unwrap();
    assert_eq!(
        requests(&uri, "thread/start")[0]["params"]["model"],
        "gpt-6.2"
    );
    let call = usage_call(&recorder, "intent-model");
    assert_eq!(call.model_key, "", "requested gpt-6.2 is never echoed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_burst_past_the_bound_never_starves_a_reply() {
    let scratch = Scratch::new("cx-burst");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        config.ingress_bytes = 16 * 1024;
        config.ingress_spill_bytes = 512 * 1024;
    });
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let running = attempt("burst");
    recorder.gate.send_replace(false);
    adapter
        .deliver_turn(&launch, &turn(&running, "slow burst"))
        .await
        .unwrap();
    recorder.first_text("turn-burst").await;

    // The pump is stalled and the 128 KiB burst is past the 16 KiB bound, yet this reply still arrives.
    adapter
        .steer_turn(&launch, &running, "redirect")
        .await
        .expect("a reply queued behind the burst is still read");

    recorder.gate.send_replace(true);
    recorder
        .until(|seen| {
            ["steer<redirect>", "burst#15"].iter().all(|marker| {
                seen.iter().any(|(_, s)| {
                    matches!(s, Seen::Text(id, delta) if id == "turn-burst" && delta.contains(marker))
                })
            })
        })
        .await;
    let text = recorder.text_of("turn-burst");
    let burst: Vec<&str> = text
        .split(' ')
        .filter(|word| word.starts_with("burst#"))
        .collect();
    assert_eq!(
        burst.iter().take(16).copied().collect::<Vec<_>>(),
        (0..16).map(|i| format!("burst#{i}")).collect::<Vec<_>>(),
        "no delta of the burst was lost or reordered"
    );
    assert_eq!(text.matches('x').count(), 16 * 8192);
    adapter.cancel_turn(&launch, &running).await.unwrap();
    assert_eq!(recorder.settled("turn-burst").await, TurnOutcome::Cancelled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_past_the_spill_bound_drops_the_connection_not_events() {
    let scratch = Scratch::new("cx-spill");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        config.ingress_bytes = 16 * 1024;
        config.ingress_spill_bytes = 32 * 1024;
        config.exit_grace = Duration::from_millis(50);
    });
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let running = attempt("flood");
    recorder.gate.send_replace(false);
    adapter
        .deliver_turn(&launch, &turn(&running, "slow burst"))
        .await
        .unwrap();
    recorder.first_text("turn-flood").await;
    let steered = adapter.steer_turn(&launch, &running, "redirect").await;
    // A timeout would be an error too, with the connection still open.
    let dropped = format!(
        "{:?}",
        steered.expect_err("the flood comes before the reply")
    );
    // The second one if the drop came before the steer was written.
    let reasons = ["ingress exceeded its bound", "connection writer stopped"];
    assert!(
        reasons.iter().any(|reason| dropped.contains(reason)),
        "{dropped}"
    );
    recorder.gate.send_replace(true);
    let _ = adapter.terminate(&launch).await;
    assert!(
        !recorder
            .seen()
            .iter()
            .any(|(_, s)| matches!(s, Seen::Settled(..))),
        "a dropped connection proves nothing about the turn"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_turn_start_is_classified_before_acceptance() {
    let scratch = Scratch::new("cx-reject");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let limited = attempt("limited");
    let refused = adapter
        .deliver_turn(&launch, &turn(&limited, "go reject:usage"))
        .await;
    assert!(
        matches!(&refused, Err(PoolError::Refused { error, .. }) if matches!(**error, PoolError::TurnRejected(_))),
        "a turn/start error response is a typed refusal: {refused:?}"
    );
    let signal = recorder
        .seen()
        .into_iter()
        .find_map(|(_, seen)| match seen {
            Seen::ProviderError(id, signal) if id == "turn-limited" => Some(signal),
            _ => None,
        })
        .expect("the rejection is reported through on_provider_error");
    assert_eq!(classify(&signal), ErrorClass::MacroQuotaExhausted);
    assert_eq!(signal.retry_after_ms, Some(51 * 3_600_000 + 300_000));
    assert_eq!(
        recorder.settles_of("turn-limited"),
        0,
        "it was never accepted"
    );
    assert_eq!(
        adapter.reconcile_turn(&launch, "intent-limited").await,
        TurnReconcile::NotExecuted
    );

    let plain = attempt("plain");
    let refused = adapter
        .deliver_turn(&launch, &turn(&plain, "reject this"))
        .await;
    assert!(matches!(refused, Err(PoolError::TurnRejected(_))));
    assert!(
        !recorder
            .seen()
            .iter()
            .any(|(_, s)| matches!(s, Seen::ProviderError(id, _) if id == "turn-plain")),
        "a rejection without provider evidence is not a provider error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgent_words_that_codex_sends_outside_its_stream_are_in_the_chat() {
    let scratch = Scratch::new("cx-aside");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let (_, launch) = spawn_session(&adapter, &scratch, &key("agent-a"), |b| b).await;
    adapter
        .deliver_turn(&launch, &turn(&attempt("t"), "aside two"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-t").await, TurnOutcome::Completed);
    let expected = format!("\n\nmade-up words\n\n{}", expected_echo("aside two"));
    assert_eq!(recorder.text_of("turn-t"), expected);
}
