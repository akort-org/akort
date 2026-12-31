//! T8's turns and F25's boot path: a child whose turn did not complete fails once, and its lead hears why.

use super::boot::{ExitedHost, open_attempt_seed};
use super::*;
use crate::hibernation::{Hibernator, Reconciled};
use crate::memory::FakeSampler;
use crate::pool::{FakeAdapter, RuntimeClass, SessionKey, SessionLaunch};

const CHILD: &str = "child-fin";

/// The root gets a child that runs `turn_id`.
async fn put_child(rig: &FinishedRig, harness: &'static str, turn_id: &'static str) {
    rig.host_ok(move |tx| {
        tx.internal()
            .agents
            .insert(CHILD.into(), agent_meta(turn_id, 1, false));
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", CHILD, 1)),
            parent_id: Some(ROOT.into()),
            thread_id: format!("thread-{CHILD}"),
            title: "Worker".into(),
            role_key: "implementer".into(),
            state: Some(v1::AgentState::Running as i32),
            ..Default::default()
        });
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", CHILD, 1)),
            agent_id: CHILD.into(),
            generation: PIN_GEN,
            route: Some(v1::RouteTarget {
                harness_key: harness.into(),
                model_key: "gpt-5".into(),
                pool_key: "pool-1".into(),
                ..Default::default()
            }),
            account_key: "acct-1".into(),
            ..Default::default()
        });
        Ok(())
    })
    .await;
}

fn assert_failed_once(rig: &FinishedRig, reason: &str, case: &str) {
    let (state, settled, told) = rig.daemon.read(|s| {
        let meta = &s.internal.agents[CHILD];
        let prefix = format!("child_result:{CHILD}:");
        let inbox = s.internal.agents[ROOT].system_inbox.iter();
        let told: Vec<String> = inbox
            .filter(|wake| wake.key.starts_with(&prefix))
            .map(|wake| wake.text.clone())
            .collect();
        let state = s.get::<v1::Agent>(CHILD).and_then(|agent| agent.state);
        let settled = meta.turn_settled && meta.active_attempt.is_none();
        (state, settled, told)
    });
    assert_eq!(state, Some(v1::AgentState::Failed as i32), "{case}");
    assert!(settled, "{case}");
    assert_eq!(told.len(), 1, "{case}: {told:?}");
    assert!(told[0].contains(reason), "{case}: {told:?}");
}

struct Case {
    name: &'static str,
    text: Option<&'static str>,
    http_status: Option<u16>,
    executed_model: Option<&'static str>,
    outcome: TurnOutcome,
    settled: Settled,
    reason: &'static str,
}

fn cases() -> Vec<Case> {
    let failed = || TurnOutcome::Failed("provider error".into());
    let case = |name, outcome, reason| Case {
        name,
        text: None,
        http_status: None,
        executed_model: None,
        outcome,
        settled: Settled::Settled,
        reason,
    };
    vec![
        case("failed", failed(), "codex failed before it answered"),
        Case {
            text: Some("half an answer"),
            ..case(
                "failed after text",
                failed(),
                "codex stopped before its turn finished",
            )
        },
        Case {
            text: Some("half an answer"),
            http_status: Some(500),
            ..case("failed after text with a status", failed(), "(HTTP 500)")
        },
        case(
            "not run",
            TurnOutcome::NotRun(NotRun::SessionOver("codex")),
            "the codex session ended before it took the message",
        ),
        Case {
            executed_model: Some("substituted-model"),
            settled: Settled::MismatchBlocked,
            ..case(
                "model mismatch",
                TurnOutcome::Completed,
                "substituted-model",
            )
        },
    ]
}

fn strict_governance() -> DispatchedGovernance {
    let route = v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: "gpt-5".into(),
        ..Default::default()
    };
    DispatchedGovernance {
        policy: EffectivePolicy::default_for(&route.model_key),
        mission_id: MISSION.into(),
        agent_id: CHILD.into(),
        plan_node_id: None,
        role: "reviewer".into(),
        adapter_key: route.harness_key.clone(),
        route,
        account_id: "acct-1".into(),
        credential_epoch: None,
        endpoint_fingerprint: None,
        chain_entry: ChainEntry::Standard,
    }
}

#[tokio::test]
async fn a_turn_that_did_not_complete_fails_the_child_and_tells_its_lead_why() {
    for case in cases() {
        let rig = FinishedRig::new("fin-child-failed").await;
        put_child(&rig, "codex", "turn-child").await;
        let attempt = TurnAttempt {
            intent_key: "intent-child".into(),
            turn_id: "turn-child".into(),
            turn_generation: 1,
        };
        rig.ledger.expect(CHILD, &attempt, PIN_GEN);
        rig.ledger.started(&attempt.intent_key).await;
        if let Some(text) = case.text {
            rig.ledger
                .push_output(CHILD, &attempt, Output::Text(text.into()))
                .await;
        }
        if case.http_status.is_some() {
            let signal = ProviderSignal {
                http_status: case.http_status,
                ..Default::default()
            };
            rig.ledger.record_provider_signal(CHILD, &attempt, signal);
        }
        if let Some(model) = case.executed_model {
            rig.ledger
                .record_dispatched_governance(&attempt.intent_key, strict_governance());
            let sample = UsageSample {
                call: Some(CallUsage {
                    call_key: "call-1".into(),
                    model_key: model.into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            rig.ledger.record_usage(CHILD, &attempt, sample);
        }
        rig.ledger.settled(CHILD, &attempt, case.outcome);
        let report = rig.ledger.tick().await;
        let expected = vec![(attempt.intent_key.clone(), case.settled)];
        assert_eq!(report.terminals, expected, "{}", case.name);
        assert_failed_once(&rig, case.reason, case.name);
    }
}

#[tokio::test]
async fn a_seed_cut_off_by_a_crash_fails_its_child_at_boot() {
    let rig = FinishedRig::new("fin-child-boot").await;
    put_child(&rig, "claude", "turn-boot").await;
    let key = SessionKey {
        agent_id: CHILD.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct-1".into(),
    };
    let launch = SessionLaunch {
        external_session_id: "ext-child-1".into(),
        pid: Some(42_001),
        start_identity: Some("boot-child".into()),
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: "bind-child-1".into(),
    };
    let session = key.clone();
    crate::session_store::write(&rig.daemon, move |tx| {
        let handle = crate::session_store::create_warm(tx, &session, &launch, 0)?;
        crate::session_store::put_session_process(tx, &session, &launch, handle.session_gen);
        let seed = open_attempt_seed(handle.session_gen, launch.session_bind_token);
        let meta = tx.internal().agents.get_mut(CHILD).expect("child meta");
        meta.active_attempt = Some(seed);
        Ok(())
    })
    .await
    .expect("seed the open turn");
    let hibernator = Hibernator::new(
        rig.daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        ts::clock(),
        Arc::new(ExitedHost),
    )
    .with_adapter(
        "claude",
        Arc::new(FakeAdapter::new(
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )),
    );
    assert_eq!(
        hibernator.reconcile_on_boot().await.expect("reconcile"),
        vec![(key, Reconciled::SeedSettledInterrupted)]
    );
    assert_failed_once(&rig, crate::mission::RUNTIME_GONE_REASON, "boot");
}
