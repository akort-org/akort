use super::tests::*;
use super::*;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::pool::{TurnObserver, TurnOutcome};
use crate::settle::SettlementBridge;
use crate::transcript::Output;

#[tokio::test]
async fn a_refused_cold_resume_fails_the_send_once_and_a_new_turn_resumes() {
    use crate::hibernation::{DispatchGate, DispatchGateDecision};

    let dir = TempDir::new("runner-resume-refused-cwd");
    let rig = rig("runner-resume-refused", FixedSpec(Ok(dir.0.clone()))).await;
    ts::seed(&rig.daemon, ts::handle(&rig.key, HandleState::Hibernated)).await;
    rig.adapter
        .inner
        .fail_next_launch(PoolError::LaunchRefused("claude: no MCP bridge".into()));
    rig.enqueue_command("cmd-1", "hello").await;
    assert!(matches!(
        rig.hibernator.await_dispatchable("a1").await,
        DispatchGateDecision::Blocked(DispatchBlock::ResumeRefused { .. })
    ));

    let refused = rig.drain().await;
    assert_eq!((refused.failed, refused.retryable), (1, 0), "{refused:?}");
    let again = rig.drain().await;
    assert_eq!(
        (again.claimed, again.failed, again.retryable),
        (0, 0, 0),
        "nothing left to retry: {again:?}"
    );
    assert!(rig.adapter.turns().is_empty());

    pin_governed(&rig.daemon, &rig.key).await;
    rig.enqueue_command("cmd-2", "after the fix").await;
    assert_eq!(
        rig.hibernator.await_dispatchable("a1").await,
        DispatchGateDecision::Ready
    );
    let resumed = rig.drain().await;
    assert_eq!((resumed.settled, resumed.failed), (1, 0), "{resumed:?}");
    let turns = rig.adapter.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].1.text, "after the fix");
}

#[tokio::test]
async fn a_dispatch_dropped_mid_spawn_leaves_the_launch_to_the_shutdown_drain() {
    let dir = TempDir::new("runner-drop-mid-spawn-cwd");
    let rig = rig("runner-drop-mid-spawn", FixedSpec(Ok(dir.0.clone()))).await;
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
    let claimed = rig.dispatch(send("hi")).await;

    tokio::select! {
        biased;
        () = entered.notified() => {}
        result = rig.runner.dispatch(claimed) => panic!("dispatch finished before spawn: {result:?}"),
    }
    let now = tokio::time::Instant::now();
    let ((), ()) = tokio::join!(
        rig.hibernator.drain(
            now + std::time::Duration::from_secs(30),
            now + std::time::Duration::from_secs(60)
        ),
        async { release.notify_one() },
    );

    let handles = store::write(&rig.daemon, |tx| store::list_for_agent(tx.sql, "a1"))
        .await
        .unwrap();
    assert_eq!(handles.len(), 1);
    assert_eq!(
        handles[0].state,
        HandleState::Warm,
        "the launch ran to its recorded state"
    );
    assert_eq!(rig.adapter.inner.total_live_sessions(), 1);
    assert!(
        rig.adapter.turns().is_empty(),
        "the stopped worker delivered nothing"
    );
}

#[tokio::test]
async fn a_settled_turn_returns_the_agent_to_waiting_and_the_next_send_dispatches() {
    let rig = rig("runner-settle", no_spec()).await;
    rig.warm().await;
    rig.enqueue_command("cmd-1", "one").await;
    assert_eq!(rig.drain().await.settled, 1);
    assert_eq!(
        turn_state(&rig.daemon),
        (Some(v1::AgentState::Running), "turn-a1-1".into(), false)
    );

    let attempt = rig.adapter.turns()[0].1.attempt.clone();
    SettlementBridge::new(rig.ledger.clone())
        .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
        .await;
    if let Some(ticket) = rig.ledger.ticket(&attempt.intent_key) {
        ticket.wait().await;
    }

    assert_eq!(
        turn_state(&rig.daemon),
        (Some(v1::AgentState::Waiting), "turn-a1-1".into(), true)
    );
    rig.enqueue_command("cmd-2", "two").await;
    assert_eq!(rig.drain().await.settled, 1);
    assert_eq!(rig.adapter.turns().len(), 2);
}

#[tokio::test]
async fn a_second_send_waits_for_the_open_attempt_and_a_superseded_settle_is_dropped() {
    let rig = rig("runner-settle-stale", no_spec()).await;
    rig.warm().await;
    rig.enqueue_command("cmd-1", "one").await;
    assert_eq!(rig.drain().await.settled, 1);
    let first = rig.adapter.turns()[0].1.attempt.clone();

    rig.enqueue_command("cmd-2", "two").await;
    for _ in 0..2 {
        let report = rig.drain().await;
        assert_eq!(
            (report.settled, report.retryable),
            (0, 1),
            "LD2: one open attempt per agent; the second Send is requeued once per drain: {report:?}"
        );
    }
    assert_eq!(rig.adapter.turns().len(), 1);

    let bridge = SettlementBridge::new(rig.ledger.clone());
    let ticket = rig.ledger.ticket(&first.intent_key).expect("first attempt");
    bridge
        .on_turn_settled("a1", &first, TurnOutcome::Completed)
        .await;
    assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Settled));
    assert_eq!(rig.drain().await.settled, 1, "the waiting Send delivers");
    assert_eq!(rig.adapter.turns().len(), 2);

    // A settle for an attempt whose turn has since moved on is dropped and leaves the new turn alone.
    let stale = TurnAttempt {
        intent_key: "superseded".into(),
        ..first
    };
    rig.ledger.expect("a1", &stale, 1);
    rig.ledger.started(&stale.intent_key).await;
    let ticket = rig.ledger.ticket(&stale.intent_key).expect("stale attempt");
    bridge
        .on_turn_settled("a1", &stale, TurnOutcome::Completed)
        .await;
    assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Dropped));
    assert_eq!(
        turn_state(&rig.daemon),
        (Some(v1::AgentState::Running), "turn-a1-2".into(), false)
    );
}

#[tokio::test]
async fn a_settle_before_the_ack_commits_is_held_then_applied() {
    let rig = rig("runner-settle-early", no_spec()).await;
    rig.warm().await;
    *rig.adapter.settle_on_accept.lock() =
        Some(Arc::new(SettlementBridge::new(rig.ledger.clone())));
    rig.enqueue_command("cmd-1", "one").await;

    assert_eq!(rig.drain().await.settled, 1);
    let intent_key = rig.adapter.turns()[0].1.attempt.intent_key.clone();
    if let Some(ticket) = rig.ledger.ticket(&intent_key) {
        ticket.wait().await;
    }

    assert_eq!(
        turn_state(&rig.daemon),
        (Some(v1::AgentState::Waiting), "turn-a1-1".into(), true)
    );
}

#[tokio::test]
async fn a_refused_launch_is_permanent_and_never_retried() {
    let dir = TempDir::new("runner-refused-cwd");
    let rig = rig("runner-refused", FixedSpec(Ok(dir.0.clone()))).await;
    rig.adapter
        .inner
        .fail_next_launch(PoolError::LaunchRefused("claude: binary not found".into()));

    let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

    assert!(
        matches!(failed, Err(DispatchError::Permanent(_))),
        "{failed:?}"
    );
    assert!(
        matches!(
            rig.runner.reconcile("intent-1").await,
            Ok(ReconcileOutcome::NotExecuted)
        ),
        "the claim never reserved a delivery, so it provably never ran"
    );
    assert!(rig.adapter.turns().is_empty());
}

#[tokio::test]
async fn reconcile_of_an_unknown_intent_stays_uncertain() {
    let rig = rig("runner-reconcile-unknown", no_spec()).await;
    assert!(matches!(
        rig.runner.reconcile("never-seen").await,
        Ok(ReconcileOutcome::Uncertain(_))
    ));
}

async fn edit_identity(
    daemon: &AkortDaemon,
    edit: impl FnOnce(&mut v1::Agent, &mut v1::RouteTarget, &mut crate::state::AgentMeta)
    + Send
    + 'static,
) {
    store::write(daemon, move |tx| {
        let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
        let mut pin = tx.get::<v1::Pin>("a1").cloned().unwrap();
        let mut meta = tx.internal_ref().agents.get("a1").cloned().unwrap();
        edit(&mut agent, pin.route.as_mut().unwrap(), &mut meta);
        tx.put(agent);
        tx.put(pin);
        tx.internal().agents.insert("a1".into(), meta);
        Ok(())
    })
    .await
    .unwrap();
}

async fn mismatch_events(daemon: &AkortDaemon) -> i64 {
    store::write(daemon, |tx| {
        Ok(tx.sql.query_row(
            "SELECT COUNT(*) FROM guardrail_events WHERE kind = 'executed_model_mismatch'",
            [],
            |row| row.get::<_, i64>(0),
        )?)
    })
    .await
    .unwrap()
}

fn executed(model: &str) -> crate::mcp::advisories::UsageSample {
    crate::mcp::advisories::UsageSample {
        call: Some(crate::mcp::advisories::CallUsage {
            call_key: "call-1".into(),
            model_key: model.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn the_gate_fails_closed_on_missing_identity_and_unhonored_effort() {
    type Edit = fn(&mut v1::Agent, &mut v1::RouteTarget, &mut crate::state::AgentMeta);
    let cases: [(&str, Edit, &str); 4] = [
        (
            "model",
            |_, route, _| route.model_key.clear(),
            "route identity",
        ),
        (
            "role",
            |agent, _, _| agent.role_key.clear(),
            "route identity",
        ),
        (
            "mission",
            |_, _, meta| meta.mission_id.clear(),
            "route identity",
        ),
        (
            "effort",
            |_, route, _| route.effort_key = Some("high".into()),
            "reasoning effort cannot be enforced by the runtime adapter",
        ),
    ];
    for (label, edit, expected) in cases {
        let rig = rig(&format!("runner-gate-{label}"), no_spec()).await;
        rig.warm().await;
        edit_identity(&rig.daemon, edit).await;
        let intent = rig.dispatch(send("hello")).await;

        let result = rig.runner.dispatch(intent).await;

        assert!(
            matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.contains(expected)),
            "{label}: {result:?}"
        );
        assert!(rig.adapter.turns().is_empty(), "{label}: never delivered");
        assert!(rig.runner.dispatched_policy("intent-1").is_none());
    }
}

#[tokio::test]
async fn a_full_account_still_delivers_on_its_existing_pin() {
    let rig = rig("runner-gate-full", no_spec()).await;
    rig.warm().await;
    store::write(&rig.daemon, |tx| {
        let mut account = tx.get::<v1::Account>("acct").cloned().unwrap();
        account.slots_used = Some(1);
        account.slots_total = Some(1);
        tx.put(account);
        Ok(())
    })
    .await
    .unwrap();
    rig.enqueue_send("hello").await;

    let report = rig.drain().await;

    assert_eq!((report.settled, report.failed), (1, 0), "{report:?}");
    assert_eq!(rig.adapter.turns().len(), 1);
}

#[tokio::test]
async fn a_restart_is_gated_before_any_retire_launch_or_seed() {
    let rig = rig("runner-gate-restart", no_spec()).await;
    rig.warm().await;
    edit_identity(&rig.daemon, |_, route, _| {
        route.effort_key = Some("high".into())
    })
    .await;
    let restart = rig
        .dispatch(AgentDispatchAction::RestartAgent {
            context_policy: v1::ContextPolicy::Fresh,
        })
        .await;

    let result = rig.runner.dispatch(restart).await;

    assert!(
        matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.contains("reasoning effort")),
        "{result:?}"
    );
    assert!(rig.adapter.turns().is_empty());
    assert!(
        rig.adapter.inner.calls().is_empty(),
        "nothing retired or launched"
    );
    assert!(rig.runner.dispatched_policy("intent-1").is_none());
}

#[tokio::test]
async fn a_strict_executed_model_mismatch_fails_the_agent_without_settling() {
    let rig = rig("runner-mismatch-strict", no_spec()).await;
    rig.warm().await;
    edit_identity(&rig.daemon, |agent, _, _| {
        agent.role_key = "reviewer".into()
    })
    .await;
    rig.enqueue_send("hello").await;
    assert_eq!(rig.drain().await.settled, 1);
    let attempt = rig.adapter.turns()[0].1.attempt.clone();
    assert!(rig.runner.dispatched_policy(&attempt.intent_key).is_some());
    let rows = transcript_rows(&rig.daemon);

    rig.ledger
        .record_usage("a1", &attempt, executed("some-other-model"));
    rig.ledger
        .push_output("a1", &attempt, Output::Text("untrusted output".into()))
        .await;
    let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
    SettlementBridge::new(rig.ledger.clone())
        .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
        .await;

    assert_eq!(
        ticket.wait().await,
        Some(crate::settle::Settled::MismatchBlocked)
    );
    assert_eq!(
        mismatch_events(&rig.daemon).await,
        1,
        "the guardrail commits"
    );
    assert_eq!(
        transcript_rows(&rig.daemon),
        rows,
        "F521: the unverified terminal output is never committed"
    );
    assert_eq!(
        turn_state(&rig.daemon),
        (Some(v1::AgentState::Failed), "turn-a1-1".into(), true)
    );
    assert!(rig.open_attempt_cleared());
    assert!(
        rig.runner.dispatched_policy(&attempt.intent_key).is_none(),
        "F532: the settle evicts the dispatched governance"
    );
}

/// What the agent wrote: a daemon marker, such as the one for a root that failed, is no output.
fn transcript_rows(daemon: &AkortDaemon) -> usize {
    let rows = ts::agent_rows(daemon).into_iter();
    rows.filter(|row| !matches!(row.body, Some(v1::transcript_item::Body::Marker(_))))
        .count()
}

#[tokio::test]
async fn a_strict_turn_without_executed_model_evidence_fails_closed() {
    let rig = rig("runner-mismatch-unreported", no_spec()).await;
    rig.warm().await;
    edit_identity(&rig.daemon, |agent, _, _| {
        agent.role_key = "reviewer".into()
    })
    .await;
    rig.enqueue_send("hello").await;
    assert_eq!(rig.drain().await.settled, 1);
    let attempt = rig.adapter.turns()[0].1.attempt.clone();
    let rows = transcript_rows(&rig.daemon);

    rig.ledger.record_usage("a1", &attempt, executed(""));
    rig.ledger
        .push_output("a1", &attempt, Output::Text("untrusted output".into()))
        .await;
    let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
    SettlementBridge::new(rig.ledger.clone())
        .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
        .await;

    assert_eq!(
        ticket.wait().await,
        Some(crate::settle::Settled::MismatchBlocked)
    );
    let executed_model: String = store::write(&rig.daemon, |tx| {
        Ok(tx.sql.query_row(
            "SELECT json_extract(detail, '$.executed_model') FROM guardrail_events
                 WHERE kind = 'executed_model_mismatch'",
            [],
            |row| row.get(0),
        )?)
    })
    .await
    .unwrap();
    assert_eq!(
        executed_model, "",
        "missing evidence is recorded as the empty model"
    );
    assert_eq!(transcript_rows(&rig.daemon), rows);
    assert_eq!(
        turn_state(&rig.daemon),
        (Some(v1::AgentState::Failed), "turn-a1-1".into(), true)
    );
    assert!(rig.open_attempt_cleared());
}

#[tokio::test]
async fn a_lenient_turn_without_executed_model_evidence_settles_unrecorded() {
    let rig = rig("runner-lenient-unreported", no_spec()).await;
    rig.warm().await;
    rig.enqueue_send("hello").await;
    assert_eq!(rig.drain().await.settled, 1);
    let attempt = rig.adapter.turns()[0].1.attempt.clone();
    let rows = transcript_rows(&rig.daemon);

    rig.ledger
        .push_output("a1", &attempt, Output::Text("output".into()))
        .await;
    let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
    SettlementBridge::new(rig.ledger.clone())
        .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
        .await;

    assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Settled));
    assert_eq!(mismatch_events(&rig.daemon).await, 0);
    assert!(transcript_rows(&rig.daemon) > rows, "the output commits");
}

/// Gates (`test-worker`, `claude-sonnet`) on owner approval and approves one `Once` binding for `a1`'s live pin.
async fn approve_once(daemon: &AkortDaemon) {
    store::write(daemon, |tx| {
        let now_ms = tx.now.timestamp_millis();
        governance::put_policy(tx.sql, "test-worker", "claude-sonnet", true, None, now_ms)
            .map_err(refused)?;
        let route = tx.get::<v1::Pin>("a1").unwrap().route.clone().unwrap();
        let input = GovernanceInput {
            kind: DispatchKind::FreshLaunch,
            requester: ApprovalRequester {
                mission_id: "m1",
                agent_id: "a1",
            },
            role: "test-worker",
            route: &route,
            adapter_key: &route.harness_key,
            dispatch_account_key: "acct",
            endpoint_fingerprint: None,
            chain_entry: ChainEntry::Standard,
            standard_primary_model: None,
        };
        let live = governance::DispatchLiveState {
            state: tx.state(),
            now_ms,
        };
        let decision = governance::evaluate(tx.sql, &input, &live, now_ms).map_err(refused)?;
        let governance::GovernanceDecision::NeedsOwnerApproval {
            approval_id, tuple, ..
        } = decision
        else {
            panic!("the gated route needs the owner: {decision:?}");
        };
        governance::decide_approval(
            tx.sql,
            "test-worker",
            &approval_id,
            &tuple,
            true,
            "owner",
            now_ms,
        )
        .map_err(refused)
    })
    .await
    .unwrap();
}

async fn binding_states(daemon: &AkortDaemon) -> Vec<String> {
    store::write(daemon, |tx| {
        let mut statement = tx
            .sql
            .prepare("SELECT state FROM model_approval_bindings ORDER BY approval_id")?;
        let states = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(states)
    })
    .await
    .unwrap()
}

fn restart_policy() -> AgentDispatchAction {
    AgentDispatchAction::RestartAgent {
        context_policy: v1::ContextPolicy::Fresh,
    }
}

#[tokio::test]
async fn a_stale_restart_never_spends_a_once_approval() {
    let dir = TempDir::new("runner-restart-stale-cwd");
    let rig = rig("runner-restart-stale", FixedSpec(Ok(dir.0.clone()))).await;
    approve_once(&rig.daemon).await;
    let restart = rig.dispatch(restart_policy()).await;
    rig.daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET claim_generation = 2 WHERE intent_key = 'intent-1'",
                    [],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let stale = rig.runner.dispatch(restart.clone()).await;

    assert!(stale.is_err(), "{stale:?}");
    assert_eq!(binding_states(&rig.daemon).await, ["approved"]);
    assert!(rig.adapter.inner.calls().is_empty());
    assert!(rig.adapter.turns().is_empty());

    let current = rig
        .runner
        .dispatch(AgentDispatch {
            claim_generation: 2,
            ..restart
        })
        .await;

    assert!(current.is_ok(), "{current:?}");
    assert_eq!(rig.adapter.turns().len(), 1);
    assert_eq!(
        binding_states(&rig.daemon).await,
        ["used"],
        "the seed tx spends the approval"
    );
}

#[tokio::test]
async fn a_restart_whose_quota_runs_out_during_relaunch_is_refused_before_the_seed() {
    let dir = TempDir::new("runner-restart-quota-cwd");
    let rig = rig("runner-restart-quota", FixedSpec(Ok(dir.0.clone()))).await;
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
    let restart = rig.dispatch(restart_policy()).await;

    let exhaust = async {
        entered.notified().await;
        store::write(&rig.daemon, |tx| {
            tx.put(v1::QuotaWindow {
                r#ref: Some(tx.make_ref("quotas", "quota-acct-5h", 1)),
                account_key: "acct".into(),
                window_key: "five_hour".into(),
                used_fraction: 1.0,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap();
        release.notify_one();
    };
    let (result, ()) = tokio::join!(rig.runner.dispatch(restart), exhaust);

    assert!(
        matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.starts_with(GOVERNANCE_REFUSAL_PREFIX)),
        "{result:?}"
    );
    assert_eq!(rig.adapter.inner.launch_specs().len(), 1, "relaunched");
    assert!(rig.adapter.turns().is_empty(), "never seeded");
    assert!(rig.open_attempt_cleared());
    let phase = store::write(&rig.daemon, |tx| {
        Ok(store::restart_row(tx, "intent-1")?
            .and_then(|row| row.envelopes.progress)
            .map(|progress| (progress.phase, progress.seed_attempts)))
    })
    .await
    .unwrap();
    assert_eq!(
        phase,
        Some((crate::mission::RestartPhase::Retired, 0)),
        "back to its pre-seed phase, uncounted"
    );
    assert!(rig.runner.dispatched_policy("intent-1").is_none());
}

#[tokio::test]
async fn a_lenient_executed_model_mismatch_is_surfaced_and_settles() {
    let rig = rig("runner-mismatch-lenient", no_spec()).await;
    rig.warm().await;
    rig.enqueue_send("hello").await;
    assert_eq!(rig.drain().await.settled, 1);
    let attempt = rig.adapter.turns()[0].1.attempt.clone();

    rig.ledger
        .record_usage("a1", &attempt, executed("some-other-model"));
    let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
    SettlementBridge::new(rig.ledger.clone())
        .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
        .await;

    assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Settled));
    assert_eq!(mismatch_events(&rig.daemon).await, 1);
    assert_eq!(
        turn_state(&rig.daemon),
        (Some(v1::AgentState::Waiting), "turn-a1-1".into(), true)
    );
    assert!(rig.runner.dispatched_policy(&attempt.intent_key).is_none());
}

#[tokio::test]
async fn migrated_continuation_turn_one_includes_both_role_instructions_and_replay() {
    let rig = rig("runner-migrated-turn-one", no_spec()).await;
    rig.warm().await;
    store::write(&rig.daemon, |tx| {
        let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
        agent.role_key = "coordinator".into();
        tx.put(agent);
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "mig-1", 1)),
            thread_id: "thread-a1".into(),
            turn_id: "mig-turn-1".into(),
            ordinal: 1,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: "owner".into(),
                text: "Original task from t3code".into(),
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                ..Default::default()
            })),
            ..Default::default()
        });
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "mig-2", 1)),
            thread_id: "thread-a1".into(),
            turn_id: "mig-turn-1".into(),
            ordinal: 2,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: "agent".into(),
                text: "Already investigated module A.".into(),
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                ..Default::default()
            })),
            ..Default::default()
        });
        store::write_migrated_thread_meta(
            tx.sql(),
            "a1",
            &store::MigratedThreadMeta {
                source_flavor: "t3code".into(),
                source_thread_id: "src-1".into(),
                source_provider: Some("claude".into()),
                source_model: Some("claude-sonnet".into()),
                native_session_id: None,
                imported_through_ordinal: 2,
            },
        )?;
        Ok(())
    })
    .await
    .unwrap();

    rig.enqueue_command("cmd-1", "Continue with module B").await;
    assert_eq!(rig.drain().await.settled, 1);

    let turns = rig.adapter.turns();
    assert_eq!(turns.len(), 1);
    let first_turn = &turns[0].1;
    assert!(
        first_turn
            .text
            .contains("## Message\nContinue with module B"),
        "expected turn-1 role instructions wrapper, got: {}",
        first_turn.text
    );
    let replay = first_turn
        .replay
        .as_ref()
        .expect("expected migrated continuation replay on turn 1");
    assert_eq!(replay.covered_from, 1);
    assert_eq!(replay.covered_to, 2);
    assert!(
        replay
            .summary
            .as_deref()
            .is_some_and(|s| s.contains("Migrated from t3code (thread src-1)"))
    );

    let attempt = first_turn.attempt.clone();
    SettlementBridge::new(rig.ledger.clone())
        .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
        .await;
    if let Some(ticket) = rig.ledger.ticket(&attempt.intent_key) {
        ticket.wait().await;
    }

    rig.enqueue_command("cmd-2", "Now run checks").await;
    assert_eq!(rig.drain().await.settled, 1);
    let turns = rig.adapter.turns();
    assert_eq!(turns.len(), 2);
    let second_turn = &turns[1].1;
    assert_eq!(second_turn.text, "Now run checks");
    assert_eq!(second_turn.replay, None);
}
