//! F73: an idle agent whose account has no quota left goes on under another one with its next Send.

use super::rig::*;
use super::*;
use crate::handoff::Route;
use crate::harness::session_store::{self as store, DispatchBlock};
use crate::mission::{IntentClaim, claim_intent, waves};
use crate::outbox::OUTBOX_KIND_CANCEL_TURN;
use crate::scheduler::install_pin;
use crate::scheduler::outage::cool_account;
use crate::scheduler::{requeue_off_exhausted_in_tx, unbound_from_pin};
use crate::session::{Prepared, SessionBinding, SessionLaunch};

const THIRD: &str = "acct-3";

fn cool(tx: &mut Tx, account: &str) {
    let reset = tx.now + chrono::Duration::hours(5);
    cool_account(tx, account, crate::clock::ts(reset));
}

fn use_up(tx: &mut Tx, account: &str) {
    tx.put(v1::QuotaWindow {
        r#ref: Some(tx.make_ref("quotas", &format!("q-{account}"), 1)),
        account_key: account.into(),
        window_key: "five_hour".into(),
        used_fraction: 1.0,
        ..Default::default()
    });
}

fn generation(tx: &Tx) -> u64 {
    tx.get::<v1::Pin>(AGENT).expect("pin").generation
}

#[test]
fn a_message_takes_an_idle_agent_off_an_exhausted_account() {
    let ways: [fn(&mut Tx, &str); 2] = [cool, use_up];
    for exhaust in ways {
        pinned(|tx| {
            second_account(tx);
            exhaust(tx, ACCOUNT);
            let key = send(tx, AGENT, THREAD);
            let (task, before) = (message(tx, &key), state(tx));
            claim(tx, &key);
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
            assert_eq!(payload(tx, &key)["origin"]["pin_gen"], generation(tx));
            assert_eq!(message(tx, &key), task);
            assert_eq!(state(tx), before);
            assert_eq!(hold(tx), None);
            assert_eq!(open_sends(tx, AGENT), std::slice::from_ref(&key));
            assert_eq!(inbox(tx, AGENT), Vec::<String>::new(), "no extra wake");
            let again = claim_intent(tx, &key, true).expect("claim");
            assert!(matches!(again, IntentClaim::Gone), "delivered once");
        });
    }
}

#[test]
fn a_notice_takes_an_idle_agent_off_an_exhausted_account() {
    pinned(|tx| {
        second_account(tx);
        cool(tx, ACCOUNT);
        waves::enqueue_system_wake(tx, AGENT, "k", "news".into(), None).expect("wake");
        let open = open_sends(tx, AGENT);
        assert_eq!(open.len(), 1, "{open:?}");
        claim(tx, &open[0]);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert_eq!(open_sends(tx, AGENT), open);
        assert_eq!(inbox(tx, AGENT), ["k"]);
    });
}

/// A route a person chose is the agent's current pin and nothing more, as for an agent with an open turn.
#[test]
fn a_chosen_account_is_left_too_once_it_is_exhausted() {
    pinned(|tx| {
        second_account(tx);
        let kind = v1::RouteEventKind::ManualSwitch;
        install_pin(tx, AGENT, route(), ACCOUNT, kind, None, "test").expect("pin");
        cool(tx, ACCOUNT);
        let key = send(tx, AGENT, THREAD);
        claim(tx, &key);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
    });
}

/// The claim goes on under the old pin, where the governance gate refuses it with its reason.
#[test]
fn without_a_free_account_the_claim_keeps_its_pin() {
    let others: [fn(&mut Tx); 2] = [
        |_| {},
        |tx| {
            second_account(tx);
            use_up(tx, SECOND);
        },
    ];
    for other in others {
        pinned(|tx| {
            other(tx);
            cool(tx, ACCOUNT);
            let key = send(tx, AGENT, THREAD);
            let before = generation(tx);
            claim(tx, &key);
            assert_eq!(generation(tx), before);
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
            assert_eq!(row_state(tx, &key), "claimed");
        });
    }
}

#[test]
fn a_paused_agent_moves_only_after_the_pause() {
    pinned(|tx| {
        second_account(tx);
        cool(tx, ACCOUNT);
        let key = send(tx, AGENT, THREAD);
        set_pause(tx, v1::PausePhase::Paused);
        let waits = claim_intent(tx, &key, true).expect("claim");
        assert!(matches!(waits, IntentClaim::Blocked(DispatchBlock::Paused)));
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
        set_pause(tx, v1::PausePhase::Live);
        claim(tx, &key);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
    });
}

/// Both rows follow the one move; while the first is claimed, not even a second exhaustion moves the pin under it.
#[test]
fn two_sends_together_move_the_agent_once() {
    pinned(|tx| {
        second_account(tx);
        account(tx, THIRD, 2, "codex", "pool");
        cool(tx, ACCOUNT);
        let first = send(tx, AGENT, THREAD);
        tx.sql
            .execute(
                "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                 SELECT 'send:second', kind, target_kind, target_id, payload, state, created_cursor
                 FROM outbox WHERE intent_key = ?1",
                [&first],
            )
            .expect("second row");
        claim(tx, &first);
        let moved = generation(tx);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert_eq!(payload(tx, "send:second")["origin"]["pin_gen"], moved);
        cool(tx, SECOND);
        claim(tx, "send:second");
        assert_eq!(generation(tx), moved);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
    });
}

#[test]
fn two_idle_agents_of_one_account_each_take_their_own_message_along() {
    pinned(|tx| {
        agent(tx, "a2", "thread-2");
        pin_to(tx, "a2", route(), ACCOUNT);
        second_account(tx);
        cool(tx, ACCOUNT);
        let keys = [send(tx, AGENT, THREAD), send(tx, "a2", "thread-2")];
        for (id, key) in [AGENT, "a2"].into_iter().zip(&keys) {
            claim(tx, key);
            assert_eq!(pinned_account(tx, id).as_deref(), Some(SECOND), "{id}");
            assert_eq!(open_sends(tx, id), std::slice::from_ref(key), "{id}");
        }
    });
}

#[test]
fn an_account_exhausted_after_the_claim_gives_the_send_back_once() {
    pinned(|tx| {
        second_account(tx);
        let (key, delivery) = deliver(tx);
        let requeue = |tx: &mut Tx| {
            requeue_off_exhausted_in_tx(tx, AGENT, &delivery.claim, delivery.pin_generation)
                .expect("requeue")
        };
        assert!(!requeue(tx), "the account still has quota");
        assert_eq!(row_state(tx, &key), "claimed");
        cool(tx, ACCOUNT);
        assert!(requeue(tx));
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert_eq!(row_state(tx, &key), "pending");
        assert_eq!(tx.internal_ref().agents[AGENT].active_attempt, None);
        let moved = generation(tx);
        assert!(!requeue(tx), "the claim is gone");
        claim(tx, &key);
        assert_eq!(generation(tx), moved);
        assert_eq!(open_sends(tx, AGENT), [key]);
    });
}

#[test]
fn a_claimed_send_nobody_else_admits_keeps_its_claim_and_attempt() {
    pinned(|tx| {
        let (key, delivery) = deliver(tx);
        cool(tx, ACCOUNT);
        let before = tx.internal_ref().agents[AGENT].clone();
        let moved =
            requeue_off_exhausted_in_tx(tx, AGENT, &delivery.claim, delivery.pin_generation);
        assert!(!moved.expect("requeue"));
        assert_eq!(tx.internal_ref().agents[AGENT], before);
        assert_eq!(row_state(tx, &key), "claimed");
    });
}

#[test]
fn a_send_refused_on_an_earlier_pin_moves_nothing() {
    pinned(|tx| {
        second_account(tx);
        let (key, delivery) = deliver(tx);
        let newer = pin_to(tx, AGENT, route(), ACCOUNT);
        cool(tx, ACCOUNT);
        let moved =
            requeue_off_exhausted_in_tx(tx, AGENT, &delivery.claim, delivery.pin_generation);
        assert!(!moved.expect("requeue"));
        assert_eq!(tx.get::<v1::Pin>(AGENT), Some(&newer));
        assert_eq!(row_state(tx, &key), "claimed");
    });
}

/// A session of [`AGENT`] on `account`, left warm when the agent was switched away; its provider seals the bearer.
pub fn left_warm(tx: &mut Tx, account: &str) {
    let launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "native".into(),
        control_channel_uri: None,
        session_bind_token: SessionBinding::fresh(Prepared::default()).session_bind_token,
        process_group_token: None,
    };
    let key = Route::new(&route(), account).session_key(AGENT);
    store::create_warm(tx, &key, &launch, 1).expect("warm");
}

fn no_restart(tx: &mut Tx) {
    flush(tx);
    assert!(!crate::handoff::restart_open(tx, AGENT).expect("outbox"));
}

#[test]
fn a_warm_session_on_the_only_free_account_keeps_the_send_that_moves_there() {
    pinned(|tx| {
        second_account(tx);
        left_warm(tx, SECOND);
        cool(tx, ACCOUNT);
        let key = send(tx, AGENT, THREAD);
        claim(tx, &key);
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert_eq!(open_sends(tx, AGENT), [key]);
        no_restart(tx);
    });
}

#[test]
fn a_turn_ended_by_quota_goes_on_over_a_warm_session_too() {
    pinned(|tx| {
        second_account(tx);
        left_warm(tx, SECOND);
        let (key, delivery) = deliver(tx);
        refuse(tx, &delivery, &quota());
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert_eq!(hold(tx), None);
        assert_eq!(open_sends(tx, AGENT), [key]);
        no_restart(tx);
    });
    pinned(|tx| {
        second_account(tx);
        left_warm(tx, SECOND);
        let (key, delivery) = deliver(tx);
        cut_off(tx, &delivery, &quota());
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        assert_eq!(hold(tx), None);
        assert_eq!(inbox(tx, AGENT), [format!("rollover-resumed:{key}")]);
        assert_eq!(open_sends(tx, AGENT).len(), 1, "one wake continues it");
        no_restart(tx);
    });
}

#[test]
fn a_warm_session_is_not_taken_from_other_work() {
    type Other = fn(&mut Tx);
    let others: [(&str, Other, bool); 4] = [
        ("nothing", |_| {}, true),
        ("a pause", |tx| set_pause(tx, v1::PausePhase::Paused), false),
        (
            "a restart",
            |tx| pending(tx, OUTBOX_KIND_RESTART_AGENT),
            false,
        ),
        ("a cancel", |tx| pending(tx, OUTBOX_KIND_CANCEL_TURN), false),
    ];
    for (name, other, admits) in others {
        pinned(|tx| {
            second_account(tx);
            left_warm(tx, SECOND);
            other(tx);
            flush(tx);
            let pin = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
            let keep = v1::ContextPolicy::Keep;
            let gate = crate::handoff::failover_gate(tx, &pin, &route(), SECOND, keep);
            let unbound = unbound_from_pin(tx, AGENT).expect("outbox");
            assert_eq!(gate.is_ok() && unbound.is_ok(), admits, "{name}");
        });
    }
}
