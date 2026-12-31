//! F25 and F11 in the mission crate, and the lead with one child that the sibling tests share.

use akort_proto::v1::{self, AgentState};
use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::*;
use crate::mission::completion::DeliveryEnd;
use crate::mission::envelope::{
    ENVELOPE_SAFE_RESTART, decode_claimed_intent, encode_intent, with_envelope,
};
use crate::mission::{
    AgentOutboxPayload, ClaimSettlement, OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_STEER,
    fail_dispatched, settle_dispatched,
};
use crate::state::{
    ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, DaemonState, agent_state,
};
use crate::storage::run_detached;

pub(in crate::mission) const LEAD: &str = "lead";
pub(in crate::mission) const CHILD: &str = "child";
pub(in crate::mission) const TURN: &str = "turn-1";
const MISSION: &str = "mission";

/// Runs `work` in one transaction of an empty ledger.
pub(in crate::mission) fn in_ledger(work: impl FnOnce(&mut Tx) -> Result<(), Rejection>) {
    let now = Utc.timestamp_opt(1_000, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, work)
        .expect("ledger")
        .expect("work");
}

fn put_agent(tx: &mut Tx, id: &str, role: &str, parent: Option<&str>, meta: AgentMeta) {
    let state = match meta.turn_settled {
        true => AgentState::Waiting,
        false => AgentState::Running,
    };
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{id}"),
        title: id.to_owned(),
        role_key: role.to_owned(),
        state: Some(state as i32),
        ..Default::default()
    });
    tx.internal().agents.insert(id.to_owned(), meta);
}

/// A waiting lead and its pinned child, whose turn [`TURN`] at `generation` is open unless `settled`.
pub(in crate::mission) fn put_family(tx: &mut Tx, role: &str, generation: u64, settled: bool) {
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", MISSION, 1)),
        root_id: LEAD.to_owned(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        ..Default::default()
    });
    let meta = |turn_generation, turn_settled| AgentMeta {
        mission_id: MISSION.to_owned(),
        turn_id: TURN.to_owned(),
        turn_generation,
        turn_settled,
        ..Default::default()
    };
    put_agent(tx, LEAD, "coordinator", None, meta(1, true));
    put_agent(tx, CHILD, role, Some(LEAD), meta(generation, settled));
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", CHILD, 1)),
        agent_id: CHILD.to_owned(),
        generation: 1,
        account_key: "account".to_owned(),
        route: Some(v1::RouteTarget {
            harness_key: "codex".to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    });
}

pub(in crate::mission) fn child_meta<'t>(tx: &'t mut Tx) -> &'t mut AgentMeta {
    tx.internal().agents.get_mut(CHILD).expect("child")
}

pub(in crate::mission) fn child_state(tx: &Tx) -> Option<AgentState> {
    agent_state(tx.get::<v1::Agent>(CHILD).expect("child"))
}

/// What the lead was told about its child's endings.
pub(in crate::mission) fn notices(tx: &Tx) -> Vec<String> {
    let inbox = &tx.internal_ref().agents[LEAD].system_inbox;
    let told = inbox
        .iter()
        .filter(|wake| wake.key.starts_with(&format!("child_result:{CHILD}:")));
    told.map(|wake| wake.text.clone()).collect()
}

/// The child failed once and its lead has one notice that says why.
pub(in crate::mission) fn assert_failed_once(tx: &Tx, reason: &str, case: &str) {
    assert_eq!(child_state(tx), Some(AgentState::Failed), "{case}");
    assert_eq!(tx.internal_ref().agents[CHILD].terminal_seq, 1, "{case}");
    let told = notices(tx);
    assert_eq!(told.len(), 1, "{case}: {told:?}");
    assert!(told[0].contains(reason), "{case}: {told:?}");
}

/// The child has not ended and its lead heard nothing.
pub(in crate::mission) fn assert_goes_on(tx: &Tx, case: &str) {
    assert_eq!(child_state(tx), Some(AgentState::Waiting), "{case}");
    assert_eq!(tx.internal_ref().agents[CHILD].terminal_seq, 0, "{case}");
    assert_eq!(notices(tx), Vec::<String>::new(), "{case}");
}

/// A claimed outbox row of the child, `safe_restart` naming the generation such a Steer began.
pub(in crate::mission) fn claimed(
    tx: &mut Tx,
    kind: &str,
    payload: &AgentOutboxPayload,
    safe_restart: Option<u64>,
) -> Result<ClaimSettlement, Rejection> {
    let mut bytes = encode_intent(tx, CHILD, payload)?;
    if let Some(generation) = safe_restart {
        bytes = with_envelope(&bytes, ENVELOPE_SAFE_RESTART, &generation)?;
    }
    let key = format!("{kind}:1");
    tx.sql
        .execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, ?4, 'claimed', 1, 0)",
            params![key, kind, CHILD, bytes],
        )
        .expect("outbox row");
    Ok(decode_claimed_intent(key, 1, &bytes)?.settlement())
}

pub(in crate::mission) fn restart_of(turn_generation: u64) -> AgentOutboxPayload {
    AgentOutboxPayload::RestartAgent {
        agent_id: CHILD.to_owned(),
        thread_id: format!("thread-{CHILD}"),
        turn_id: TURN.to_owned(),
        turn_generation,
        context_policy: v1::ContextPolicy::Keep as i32,
        command_id: "command".to_owned(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 1,
    }
}

pub(in crate::mission) fn steer_of(method: v1::SteerMethod) -> AgentOutboxPayload {
    AgentOutboxPayload::Steer {
        agent_id: CHILD.to_owned(),
        thread_id: format!("thread-{CHILD}"),
        turn_id: TURN.to_owned(),
        turn_generation: 1,
        method: method as i32,
        payload_text: "go".to_owned(),
        attachments: Vec::new(),
        promoted_item_id: None,
        command_id: "command".to_owned(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 1,
    }
}

fn open_turn(tx: &mut Tx, intent_key: &str) -> TurnAttempt {
    child_meta(tx).active_attempt = Some(ActiveAttempt {
        intent_key: intent_key.to_owned(),
        turn_id: TURN.to_owned(),
        turn_generation: 1,
        kind: AttemptKind::Seed,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: String::new(),
        pin_generation: 1,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    });
    TurnAttempt {
        intent_key: intent_key.to_owned(),
        turn_id: TURN.to_owned(),
        turn_generation: 1,
    }
}

#[test]
fn an_interrupted_turn_nothing_continues_fails_the_agent_and_tells_its_parent() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, false);
        let turn = open_turn(tx, "seed:1");
        settle_interrupted_turn(tx, CHILD, &turn, 1, RUNTIME_GONE_REASON)?;
        let meta = child_meta(tx);
        assert!(meta.turn_settled && meta.active_attempt.is_none());
        let end = meta.last_turn_end.clone().expect("the ending is recorded");
        assert_eq!((end.turn_generation, end.completed), (1, false));
        assert_failed_once(tx, RUNTIME_GONE_REASON, "interrupted");
        Ok(())
    });
}

/// Boot settles a seed whose restart row is still open: the row keeps the agent until it closes, and then decides.
#[test]
fn a_restart_row_that_outlives_its_turn_judges_the_ending_when_it_closes() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, false);
        let row = claimed(tx, OUTBOX_KIND_RESTART_AGENT, &restart_of(1), None)?;
        let turn = open_turn(tx, &row.intent_key);
        settle_interrupted_turn(tx, CHILD, &turn, 1, RUNTIME_GONE_REASON)?;
        assert_goes_on(tx, "the restart row is open");
        settle_dispatched(tx, row, None)?;
        assert_failed_once(tx, RUNTIME_GONE_REASON, "the restart row closed");
        Ok(())
    });
}

/// The turn a SafeRestart began has the old turn's id, whose completed ending must not count for it.
#[test]
fn a_begun_safe_restart_that_never_ran_fails_the_agent_with_the_reason() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 2, false);
        child_meta(tx).last_turn_end = Some(completed_at(1));
        let steer = steer_of(v1::SteerMethod::SafeRestart);
        let row = claimed(tx, OUTBOX_KIND_STEER, &steer, Some(2))?;
        assert!(fail_dispatched(
            tx,
            row,
            "the provider refused".into(),
            None
        )?);
        assert!(child_meta(tx).turn_settled);
        assert_failed_once(tx, "the provider refused", "safe restart");
        Ok(())
    });
}

pub(in crate::mission) fn completed_at(turn_generation: u64) -> TurnEnd {
    TurnEnd {
        turn_id: TURN.to_owned(),
        turn_generation,
        completed: true,
        reason: None,
    }
}

#[test]
fn a_completed_turn_of_an_older_generation_with_the_same_id_completes_nothing() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 2, true);
        child_meta(tx).last_turn_end = Some(completed_at(1));
        completion::on_delivery_ended(tx, CHILD, "send:1", DeliveryEnd::Stale)?;
        assert_goes_on(tx, "generation 1 of 2");
        child_meta(tx).last_turn_end = Some(completed_at(2));
        completion::on_delivery_ended(tx, CHILD, "send:1", DeliveryEnd::Stale)?;
        assert_eq!(child_state(tx), Some(AgentState::Done));
        assert_eq!(notices(tx).len(), 1);
        Ok(())
    });
}
