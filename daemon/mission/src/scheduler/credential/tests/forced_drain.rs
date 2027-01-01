//! A forced drain of an account whose agent is still bound to it: the move waits, and completes once that work ends.

use super::exhausted::left_warm;
use super::rig::*;
use super::route_moves::force_drain_to;
use super::*;
use crate::mission::{AgentOutboxPayload, OUTBOX_KIND_STEER};
use crate::scheduler::continue_forced_drains;
use crate::turns::clear_attempt_in_tx;
use v1::AccountLifecycleStatus::{
    AccountStatusActive as Active, AccountStatusDisconnected as Disconnected,
    AccountStatusDraining as Draining,
};

fn status(tx: &Tx) -> Option<i32> {
    tx.get::<v1::Account>(ACCOUNT).expect("account").status
}

fn waits(tx: &Tx) -> bool {
    tx.internal_ref().accounts[ACCOUNT].drain_request.is_some()
}

fn pass(tx: &mut Tx) {
    continue_forced_drains(tx).expect("pass");
}

/// What the drain command says about agents it could not move yet.
fn left_undone(accepted: &crate::storage::Accepted) -> Option<u64> {
    accepted.issue.as_ref()?.blocker_count
}

/// The provider took the reserved turn and has ended it.
fn end_turn(tx: &mut Tx, delivery: &Delivery) {
    let key = &delivery.claim.intent_key;
    let sql = "UPDATE outbox SET state = 'done' WHERE intent_key = ?1";
    tx.sql.execute(sql, [key]).expect("done");
    let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
    meta.turn_id = delivery.attempt.turn_id.clone();
    meta.turn_generation = delivery.attempt.turn_generation;
    meta.turn_settled = true;
    assert!(clear_attempt_in_tx(tx, AGENT, |open| open.intent_key == *key).is_some());
}

#[test]
fn a_reserved_send_keeps_its_pin_until_its_turn_has_ended() {
    for wanted in [Draining, Disconnected] {
        pinned(|tx| {
            second_account(tx);
            left_warm(tx, SECOND);
            let (key, delivery) = deliver(tx);
            let pin = tx.get::<v1::Pin>(AGENT).cloned();

            let accepted = force_drain_to(tx, wanted);

            assert_eq!(left_undone(&accepted), Some(1));
            for _ in 0..2 {
                assert_eq!(tx.get::<v1::Pin>(AGENT).cloned(), pin, "{wanted:?}");
                assert_eq!(status(tx), Some(Draining as i32));
                assert!(waits(tx));
                assert_eq!(row_state(tx, &key), "claimed");
                pass(tx);
            }

            end_turn(tx, &delivery);
            assert_eq!(
                tx.get::<v1::Pin>(AGENT).cloned(),
                pin,
                "the settle still owns it"
            );
            pass(tx);
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
            assert_eq!(status(tx), Some(wanted as i32));
            assert!(!waits(tx));
        });
    }
}

/// Not reserved yet, and given back: the Send itself goes along once it is pending again.
#[test]
fn a_claimed_send_keeps_its_pin_and_follows_the_late_move() {
    pinned(|tx| {
        second_account(tx);
        let key = send(tx, AGENT, THREAD);
        let held = claim(tx, &key);
        assert_eq!(left_undone(&force_drain_to(tx, Draining)), Some(1));
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
        assert!(crate::mission::requeue_claim(tx, &key, held.claim_generation).expect("requeue"));
        pass(tx);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        claim(tx, &key);
        assert_eq!(open_sends(tx, AGENT), [key]);
    });
}

#[test]
fn a_pending_safe_restart_keeps_the_pin_it_was_made_for() {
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
    pinned(|tx| {
        second_account(tx);
        left_warm(tx, SECOND);
        tx.enqueue("steer:1", OUTBOX_KIND_STEER, ("agents", AGENT), steer);
        flush(tx);
        let pin = tx.get::<v1::Pin>(AGENT).cloned();

        let accepted = force_drain_to(tx, Draining);

        assert_eq!(left_undone(&accepted), Some(1));
        pass(tx);
        assert_eq!(tx.get::<v1::Pin>(AGENT).cloned(), pin);
        assert_eq!(row_state(tx, "steer:1"), "pending");

        let done = "UPDATE outbox SET state = 'done' WHERE intent_key = 'steer:1'";
        tx.sql.execute(done, []).expect("the restart is over");
        pass(tx);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert!(!waits(tx));
    });
}

#[test]
fn an_account_made_active_again_moves_nobody_later() {
    pinned(|tx| {
        second_account(tx);
        let (_, delivery) = deliver(tx);
        force_drain_to(tx, Draining);
        assert!(waits(tx));
        let accepted = force_drain_to(tx, Active);
        assert_eq!(accepted.issue, None);
        end_turn(tx, &delivery);
        pass(tx);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
    });
}

#[test]
fn a_drain_that_waits_for_nobody_says_nothing_and_leaves_no_request() {
    pinned(|tx| {
        second_account(tx);
        let accepted = force_drain_to(tx, Disconnected);
        assert_eq!(accepted.issue, None);
        assert!(!waits(tx));
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert_eq!(status(tx), Some(Disconnected as i32));
    });
}
