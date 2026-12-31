//! T65: calls left open by a killed daemon end as ambiguous on every path that ends their attempt.

use akort_daemon_kernel::tool_outputs::{CallKey, call_identity, open_call};

use super::boot::{ExitedHost, open_attempt_seed};
use super::*;
use crate::hibernation::{HeldPass, Hibernator, Reconciled};
use crate::memory::FakeSampler;
use crate::pool::{FakeAdapter, RuntimeClass, SessionKey, SessionLaunch};
use crate::session_store as store;
use crate::state::{ActiveAttempt, AttemptDaemon, AttemptKind, OwnerRecovery};

const CALLS: [&str; 2] = ["call-1", "call-2"];

fn session() -> SessionKey {
    SessionKey {
        agent_id: ROOT.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct-1".into(),
    }
}

fn item_id(call: &str) -> String {
    format!("transcript-{call}")
}

/// A warm session whose open attempt of `kind` has two open calls, as a daemon killed in mid-turn leaves it.
async fn killed_with_open_calls(label: &str, kind: AttemptKind) -> (FinishedRig, ActiveAttempt) {
    let mut rig = FinishedRig::new(label).await;
    let launch = SessionLaunch {
        external_session_id: "ext-open-calls".into(),
        pid: Some(42_002),
        start_identity: Some("open-calls-proc".into()),
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: "bind-open-calls".into(),
    };
    let attempt = store::write(&rig.daemon, move |tx| {
        put_root_pin(tx, "claude", "claude-sonnet");
        let handle = store::create_warm(tx, &session(), &launch, 0)?;
        store::put_session_process(tx, &session(), &launch, handle.session_gen);
        let mut attempt = open_attempt_seed(handle.session_gen, launch.session_bind_token);
        attempt.kind = kind;
        let meta = tx.internal().agents.get_mut(ROOT).expect("root meta");
        *meta = agent_meta(&attempt.turn_id, attempt.turn_generation, false);
        meta.active_attempt = Some(attempt.clone());
        crate::mission::set_agent_state(tx, ROOT, v1::AgentState::Running)
            .map_err(|rejection| store::StoreError::Corrupt(format!("{rejection:?}")))?;
        let thread = format!("thread-{ROOT}");
        for call in CALLS {
            let key = CallKey {
                intent_key: &attempt.intent_key,
                turn_generation: attempt.turn_generation,
                call_id: call,
            };
            open_call(tx, key, &item_id(call), &thread)?;
            let newest = tx.transcripts().max_ordinal(&thread)?;
            let identity = call_identity(&attempt.intent_key, attempt.turn_generation, call);
            let summary = v1::ToolSummary {
                tool_key: "bash".into(),
                summary: "ls".into(),
                outcome: Some(v1::ToolOutcome::Pending as i32),
                detail_ref: Some(tx.make_ref("tool_call", &identity, 1)),
            };
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &item_id(call), 1)),
                thread_id: thread.clone(),
                ordinal: newest + 1,
                body: Some(v1::transcript_item::Body::Tool(summary)),
                ..Default::default()
            });
        }
        Ok(attempt)
    })
    .await
    .expect("seed the open calls");

    // The state directory opens again only once nothing holds its first daemon.
    let spare = TempDir::new("open-calls-spare");
    rig.daemon.shutdown();
    rig.daemon = AkortDaemon::open(DaemonConfig::new(&spare.0)).expect("open the spare");
    rig.ledger = TurnLedger::manual(rig.daemon.clone());
    let state = DaemonConfig::new(rig._dir.0.join("state")).with_clock(ts::clock());
    let reopened = AkortDaemon::open(state).expect("reopen");
    rig.ledger = TurnLedger::manual(reopened.clone());
    std::mem::replace(&mut rig.daemon, reopened).shutdown();
    assert_eq!(calls(&rig).await, all("open", false, "Pending"));
    (rig, attempt)
}

/// `(state, ended, transcript outcome)` of each call.
async fn calls(rig: &FinishedRig) -> Vec<(String, bool, String)> {
    let stored = store::write(&rig.daemon, |tx| {
        CALLS
            .into_iter()
            .map(|call| {
                let (state, ended) = tx.sql.query_row(
                    "SELECT state, ended FROM tool_outputs WHERE item_id = ?1",
                    [item_id(call)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let item = tx.transcripts().get(&item_id(call))?.expect("the row");
                let Some(v1::transcript_item::Body::Tool(tool)) = item.body else {
                    panic!("{call} is no tool row");
                };
                Ok((state, ended, format!("{:?}", tool.outcome())))
            })
            .collect::<Result<Vec<_>, store::StoreError>>()
    });
    stored.await.expect("calls")
}

fn all(state: &str, ended: bool, outcome: &str) -> Vec<(String, bool, String)> {
    vec![(state.into(), ended, outcome.into()); CALLS.len()]
}

fn hibernator(rig: &FinishedRig) -> Hibernator {
    let class = RuntimeClass::PerSessionSubprocess;
    Hibernator::new(
        rig.daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        ts::clock(),
        Arc::new(ExitedHost),
    )
    .with_adapter("claude", Arc::new(FakeAdapter::new("claude", class)))
}

fn assert_attempt_over(rig: &FinishedRig) {
    let open = rig
        .daemon
        .read(|s| s.internal.agents[ROOT].active_attempt.clone());
    assert_eq!(open, None);
}

#[tokio::test]
async fn an_attempt_released_at_boot_leaves_no_open_call() {
    let (rig, _) = killed_with_open_calls("calls-released", AttemptKind::Seed).await;
    let booted = hibernator(&rig).reconcile_on_boot().await;
    assert_eq!(
        booted.expect("reconcile"),
        vec![(session(), Reconciled::SeedSettledInterrupted)]
    );
    assert_attempt_over(&rig);
    assert_eq!(calls(&rig).await, all("ambiguous", true, "Ambiguous"));
}

#[tokio::test]
async fn an_attempt_the_owner_recovers_leaves_no_open_call() {
    let (rig, attempt) = killed_with_open_calls("calls-recovered", AttemptKind::Send).await;
    let hibernator = hibernator(&rig);
    let booted = hibernator.reconcile_on_boot().await;
    assert_eq!(
        booted.expect("reconcile"),
        vec![(session(), Reconciled::RecoveryHold)]
    );
    assert_eq!(calls(&rig).await, all("open", false, "Pending"), "held");

    let instance = hibernator.instance().to_owned();
    let hold_id = store::write(&rig.daemon, move |tx| {
        let hold_id = store::session_hold_id(tx, &session()).expect("hold id");
        let meta = tx.internal().agents.get_mut(ROOT).expect("root meta");
        meta.attempt_daemon = Some(AttemptDaemon {
            intent_key: attempt.intent_key,
            turn_id: attempt.turn_id,
            turn_generation: attempt.turn_generation,
            instance,
            in_process: true,
        });
        meta.owner_recovery
            .push(OwnerRecovery { hold_id, claim: 0 });
        Ok(hold_id)
    })
    .await
    .expect("the owner's request");
    let (handle, process) = store::write(&rig.daemon, |tx| {
        let handle = store::load(tx.sql, &session())?.expect("handle");
        Ok((handle, store::session_process(tx, &session())))
    })
    .await
    .expect("the held session");
    let recovered = hibernator
        .reconcile_held(handle, process, HeldPass::OwnerRequested { hold_id })
        .await;
    assert_eq!(recovered.expect("recover"), Reconciled::ReleasedCold);
    assert_attempt_over(&rig);
    assert_eq!(calls(&rig).await, all("ambiguous", true, "Ambiguous"));
}

#[tokio::test]
async fn an_attempt_a_newer_turn_replaced_leaves_no_open_call() {
    let (rig, attempt) = killed_with_open_calls("calls-replaced", AttemptKind::Send).await;
    let booted = hibernator(&rig).reconcile_on_boot().await;
    assert_eq!(
        booted.expect("reconcile"),
        vec![(session(), Reconciled::RecoveryHold)]
    );
    let turn = TurnAttempt {
        intent_key: attempt.intent_key,
        turn_id: attempt.turn_id,
        turn_generation: attempt.turn_generation,
    };
    rig.ledger.expect(ROOT, &turn, PIN_GEN);
    rig.ledger.started(&turn.intent_key).await;
    rig.host_ok(|tx| {
        let meta = tx.internal().agents.get_mut(ROOT).expect("root meta");
        meta.turn_id = "turn-newer".into();
        meta.turn_generation += 1;
        Ok(())
    })
    .await;
    assert_eq!(
        rig.settle_outcome(&turn, TurnOutcome::Completed).await,
        Settled::Dropped
    );
    assert_attempt_over(&rig);
    assert_eq!(calls(&rig).await, all("ambiguous", true, "Ambiguous"));
}
