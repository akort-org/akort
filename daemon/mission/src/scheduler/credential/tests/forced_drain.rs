//! A forced drain or disconnect is one decision: refused as a whole while an agent is bound to the account, else done.

use super::exhausted::left_warm;
use super::rig::*;
use super::route_moves::force_status;
use super::*;
use crate::mission::{AgentOutboxPayload, OUTBOX_KIND_STEER};
use crate::turns::clear_attempt_in_tx;
use v1::AccountLifecycleStatus::{
    AccountStatusDisconnected as Disconnected, AccountStatusDraining as Draining,
};

const IDLE: &str = "a2";

/// [`AGENT`] and the idle [`IDLE`] on [`ACCOUNT`]; the other account has a warm session of [`AGENT`].
fn two_agents(body: impl FnOnce(&mut Tx)) {
    pinned(|tx| {
        agent(tx, IDLE, "thread-2");
        pin_to(tx, IDLE, route(), ACCOUNT);
        second_account(tx);
        left_warm(tx, SECOND);
        body(tx);
    });
}

fn pins(tx: &Tx) -> [Option<v1::Pin>; 2] {
    [AGENT, IDLE].map(|id| tx.get::<v1::Pin>(id).cloned())
}

fn refused(tx: &mut Tx, why: &str) {
    for status in [Draining, Disconnected] {
        let account = tx.get::<v1::Account>(ACCOUNT).cloned();
        let before = (pins(tx), account, tx.internal_ref().clone());
        let refusal = force_status(tx, status).expect_err("an agent is bound");
        assert_eq!(refusal.code(), Some(IssueCode::OwnershipUncertain));
        assert_eq!(refusal.issue().blocker_count, Some(1));
        let provider = refusal.issue().provider.as_ref().expect("reason");
        assert!(provider.reason_code.contains(why), "{provider:?}");
        let account = tx.get::<v1::Account>(ACCOUNT).cloned();
        assert_eq!((pins(tx), account, tx.internal_ref().clone()), before);
    }
}

fn accepted(tx: &mut Tx) {
    force_status(tx, Disconnected).expect("nobody is bound");
    for id in [AGENT, IDLE] {
        assert_eq!(pinned_account(tx, id).as_deref(), Some(SECOND), "{id}");
    }
    let account = tx.get::<v1::Account>(ACCOUNT).expect("account");
    assert_eq!(account.status, Some(Disconnected as i32));
    assert_eq!(account.pending_status, None);
}

#[test]
fn a_reserved_send_refuses_the_drain_until_its_turn_is_over() {
    two_agents(|tx| {
        let key = send(tx, AGENT, THREAD);
        let held = claim(tx, &key);
        refused(tx, "is taking a message");
        let delivery = reserve_as(tx, held, AttemptKind::Send);
        refused(tx, "is taking a message");
        assert_eq!(row_state(tx, &key), "claimed");

        let done = "UPDATE outbox SET state = 'done' WHERE intent_key = ?1";
        tx.sql.execute(done, [&key]).expect("accepted");
        refused(tx, "is taking a message");
        let cleared = clear_attempt_in_tx(tx, AGENT, |open| {
            open.intent_key == delivery.attempt.intent_key
        });
        assert!(cleared.is_some());
        accepted(tx);
    });
}

#[test]
fn a_pending_safe_restart_refuses_the_drain_until_it_is_done() {
    let steer = AgentOutboxPayload::Steer {
        agent_id: AGENT.into(),
        thread_id: THREAD.into(),
        turn_id: "turn-next".into(),
        turn_generation: 1,
        method: v1::SteerMethod::SafeRestart as i32,
        payload_text: "go".into(),
        attachments: Vec::new(),
        promoted_item_id: None,
        command_id: "c1".into(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 1,
    };
    let steer = serde_json::to_vec(&steer).expect("json");
    two_agents(|tx| {
        tx.enqueue("steer:1", OUTBOX_KIND_STEER, ("agents", AGENT), steer);
        flush(tx);
        refused(tx, "is restarting");
        assert_eq!(row_state(tx, "steer:1"), "pending");

        let done = "UPDATE outbox SET state = 'done' WHERE intent_key = 'steer:1'";
        tx.sql.execute(done, []).expect("the restart is over");
        accepted(tx);
    });
}
