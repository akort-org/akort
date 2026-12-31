use akort_provider_types::launch::TurnAttempt;
use chrono::{TimeZone, Utc};

use super::*;
use crate::outbox::{OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND};
use crate::state::{
    ActiveAttempt, AgentHold, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, DaemonState,
    MissionMeta, agent_state,
};
use crate::storage::run_detached;

const AGENT: &str = "a1";
const ACCOUNT: &str = "acct-1";

fn credential() -> HoldReason {
    HoldReason::Credential {
        account: ACCOUNT.into(),
    }
}

fn outage() -> HoldReason {
    HoldReason::Outage {
        account: ACCOUNT.into(),
        class: v1::ErrorClass::MacroQuotaExhausted as i32,
        retry_after_until_ms: None,
        resets_at: None,
    }
}

fn settle_failed() -> HoldReason {
    HoldReason::SettleFailed {
        attempt: ActiveAttempt {
            intent_key: "send:1".into(),
            turn_id: "t".into(),
            turn_generation: 1,
            kind: AttemptKind::Send,
            key: AttemptKey::default(),
            session_gen: 1,
            session_bind_token: String::new(),
            pin_generation: 1,
            phase: AttemptPhase::Reserved,
        },
        usage: Vec::new(),
        truncated_bytes: 0,
        truncated_rows: 0,
    }
}

/// Runs `body` on a live mission whose agent is in `state` under `hold`, with an overlay where the state allows one.
fn held(state: AgentState, hold: Option<HoldReason>, body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        tx.internal()
            .missions
            .insert("m1".into(), MissionMeta::default());
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m1", 1)),
            root_id: AGENT.into(),
            pause_phase: Some(v1::PausePhase::Live as i32),
            ..Default::default()
        });
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", AGENT, 1)),
            thread_id: "thread-1".into(),
            state: Some(state as i32),
            overlay: Some(v1::ReconnectingOverlay::default()),
            ..Default::default()
        });
        let meta = AgentMeta {
            mission_id: "m1".into(),
            turn_settled: true,
            hold: hold.map(|reason| AgentHold {
                reason,
                since_ms: 0,
            }),
            ..Default::default()
        };
        tx.internal().agents.insert(AGENT.into(), meta);
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
}

fn hold(tx: &Tx) -> Option<HoldReason> {
    let hold = tx.internal_ref().agents[AGENT].hold.clone();
    hold.map(|hold| hold.reason)
}

fn state(tx: &Tx) -> Option<AgentState> {
    agent_state(tx.get::<v1::Agent>(AGENT).expect("agent"))
}

fn ask(tx: &mut Tx) {
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", "r1", 1)),
        source_id: AGENT.into(),
        blocking: true,
        ..Default::default()
    });
}

fn pending(tx: &mut Tx, kind: &'static str) {
    tx.enqueue(format!("{kind}:1"), kind, ("agents", AGENT), Vec::new());
}

#[test]
fn leaving_ends_a_credential_or_outage_hold_only() {
    for (reason, stays) in [
        (credential(), false),
        (outage(), false),
        (settle_failed(), true),
    ] {
        held(AgentState::Waiting, Some(reason.clone()), |tx| {
            leave_hold(tx, AGENT).expect("leave");
            assert_eq!(hold(tx), stays.then_some(reason));
            assert_eq!(tx.get::<v1::Agent>(AGENT).expect("agent").overlay, None);
        });
    }
}

#[test]
fn leaving_chooses_the_state_from_what_is_open() {
    type Open = fn(&mut Tx);
    let cases: [(Open, AgentState); 5] = [
        (|_| {}, AgentState::Waiting),
        (|tx| pending(tx, OUTBOX_KIND_SEND), AgentState::Running),
        (
            |tx| pending(tx, OUTBOX_KIND_RESTART_AGENT),
            AgentState::Running,
        ),
        (ask, AgentState::NeedsYou),
        (
            |tx| {
                ask(tx);
                pending(tx, OUTBOX_KIND_SEND);
            },
            AgentState::NeedsYou,
        ),
    ];
    for (index, (open, expected)) in cases.into_iter().enumerate() {
        held(AgentState::Queued, Some(credential()), |tx| {
            open(tx);
            leave_hold(tx, AGENT).expect("leave");
            assert_eq!(state(tx), Some(expected), "case {index}");
            let counts = tx.get::<v1::Mission>("m1").expect("mission").counts;
            assert!(counts.is_some(), "the mission was refreshed");
        });
    }
}

#[test]
fn leaving_keeps_the_state_of_an_agent_that_ended_or_is_stopping() {
    for (before, stopping) in [
        (AgentState::Stopped, true),
        (AgentState::Stopped, false),
        (AgentState::Done, false),
        (AgentState::Failed, false),
        (AgentState::Running, true),
    ] {
        held(before, Some(credential()), |tx| {
            let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
            meta.explicit_stop = stopping;
            leave_hold(tx, AGENT).expect("leave");
            assert_eq!(hold(tx), None);
            assert_eq!(tx.get::<v1::Agent>(AGENT).expect("agent").overlay, None);
            assert_eq!(state(tx), Some(before));
        });
    }
}

#[test]
fn a_retry_reports_why_the_hold_stays() {
    for reason in [None, Some(outage()), Some(settle_failed())] {
        held(AgentState::Waiting, reason.clone(), |tx| {
            assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::NotHeld);
            assert_eq!(hold(tx), reason);
        });
    }
    held(AgentState::NeedsYou, Some(credential()), |tx| {
        let account = ACCOUNT.to_owned();
        let nobody = HeldRetry::NobodyAdmits { account };
        assert_eq!(retry_held(tx, AGENT).expect("retry"), nobody);
        let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
        meta.explicit_stop = true;
        assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::Fenced);
        assert_eq!(hold(tx), Some(credential()));
    });
}

/// Checked inside the refusing transaction, so a rollback cannot hide a hold that was cleared.
#[test]
fn a_resume_nobody_admits_keeps_the_hold_and_names_the_account() {
    for before in [AgentState::NeedsYou, AgentState::Queued] {
        held(before, Some(credential()), |tx| {
            let request = v1::ResumeAgentRequest {
                meta: Some(v1::CommandMeta {
                    target: Some(v1::Target {
                        entity_id: Some(AGENT.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let Err(refusal) = crate::mission::resume_agent(tx, &request) else {
                panic!("{before:?}: nobody admits the agent");
            };
            assert_eq!(refusal.code(), Some(IssueCode::GateBlocked));
            let provider = refusal.issue().provider.as_ref().expect("reason");
            assert!(provider.reason_code.contains(ACCOUNT), "{provider:?}");
            assert_eq!(hold(tx), Some(credential()));
            assert_eq!(state(tx), Some(before));
        });
    }
}

#[test]
fn the_unfinished_entry_points_refuse() {
    held(AgentState::Waiting, None, |tx| {
        let attempt = TurnAttempt {
            intent_key: "send:1".into(),
            turn_id: "t".into(),
            turn_generation: 1,
        };
        let rejected = OutageClose {
            agent_id: AGENT,
            attempt: &attempt,
            pin_generation: 1,
            signal: &crate::harness::ProviderSignal::default(),
        };
        let refusal = credential_rejected(tx, &rejected, None).expect_err("refused");
        assert_eq!(refusal.code(), Some(IssueCode::Unsupported));
        let refusal = credential_restored_in_tx(tx, ACCOUNT).expect_err("refused");
        assert_eq!(refusal.code(), Some(IssueCode::Unsupported));
    });
}
