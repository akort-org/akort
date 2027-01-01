//! The other ways an agent changes its route: its pending Send and its hold have to follow.

use super::rig::*;
use super::*;
use crate::mission::completion;
use crate::scheduler::account_status::set_account_status;
use crate::scheduler::failback::failback;
use crate::scheduler::pending_route::apply_manual_route_switch;
use crate::scheduler::turn_boundary::turn_boundary;
use crate::storage::Accepted;

const PRIMARY: &str = "acct-primary";
const PRIMARY_POOL: &str = "pool-primary";

fn origin(tx: &Tx, key: &str) -> serde_json::Value {
    payload(tx, key)["origin"]["pin_gen"].clone()
}

fn pin_generation(tx: &Tx) -> u64 {
    tx.get::<v1::Pin>(AGENT).expect("pin").generation
}

/// Drains [`ACCOUNT`] and moves everyone pinned to it.
fn force_drain(tx: &mut Tx) {
    let accepted = force_drain_to(tx, v1::AccountLifecycleStatus::AccountStatusDraining);
    assert_eq!(accepted.issue, None, "nobody is left behind");
}

/// Asks for `status` of [`ACCOUNT`] with every pin to be moved.
pub fn force_drain_to(tx: &mut Tx, status: v1::AccountLifecycleStatus) -> Accepted {
    let request = v1::SetAccountStatusRequest {
        account_id: ACCOUNT.into(),
        harness_id: "codex".into(),
        status: Some(status as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainForceMigratePins as i32),
        ..Default::default()
    };
    set_account_status(tx, &request, None).expect("drained")
}

/// The agent's policy names a primary route on another harness, which has an account only if a test adds it.
fn put_primary(tx: &mut Tx) {
    let primary = v1::RouteTarget {
        harness_key: "claude".into(),
        model_key: "sonnet".into(),
        pool_key: PRIMARY_POOL.into(),
        ..route()
    };
    tx.put(v1::FallbackPolicy {
        r#ref: Some(tx.make_ref("policies", "p1", 1)),
        scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
        primary: Some(primary),
        ..Default::default()
    });
    let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
    meta.policy_id = Some("p1".into());
}

#[test]
fn a_forced_migration_moves_the_pending_send_and_the_login_hold() {
    for held_for_login in [false, true] {
        pinned(|tx| {
            let key = send(tx, AGENT, THREAD);
            if held_for_login {
                hold_for_login(tx, AGENT);
            }
            second_account(tx);
            force_drain(tx);
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
            assert_eq!(hold(tx), None, "held: {held_for_login}");
            assert_eq!(origin(tx, &key), pin_generation(tx));
            assert_eq!(open_sends(tx, AGENT), std::slice::from_ref(&key));
            claim(tx, &key);
        });
    }
}

#[test]
fn a_forced_migration_only_unpins_a_finished_agent() {
    for ending in [AgentState::Done, AgentState::Failed] {
        pinned(|tx| {
            agent(tx, "a2", "thread-2");
            pin_to(tx, "a2", route(), ACCOUNT);
            completion::finish(tx, "a2", ending, None).expect("finished");
            second_account(tx);
            force_drain(tx);
            assert_eq!(pinned_account(tx, "a2"), None, "{ending:?}");
            assert_eq!(state_of(tx, "a2"), Some(ending));
            assert_eq!(tx.internal_ref().agents["a2"].terminal_seq, 1);
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
        });
    }
}

#[test]
fn a_manual_switch_during_an_outage_keeps_the_pending_send() {
    pinned(|tx| {
        let key = send(tx, AGENT, THREAD);
        let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
        meta.hold = Some(AgentHold {
            reason: outage(),
            since_ms: 0,
        });
        second_account(tx);
        let from = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
        let keep = v1::ContextPolicy::Keep;
        let next = apply_manual_route_switch(tx, AGENT, route(), SECOND, keep, Some(&from), "test")
            .expect("switched");
        assert!(next.generation > from.generation);
        assert_eq!(origin(tx, &key), next.generation);
        leave_hold(tx, AGENT).expect("the outage ends");
        claim(tx, &key);
    });
}

#[test]
fn a_manual_failback_ends_a_login_hold() {
    pinned(|tx| {
        put_primary(tx);
        let key = send(tx, AGENT, THREAD);
        hold_for_login(tx, AGENT);
        account(tx, PRIMARY, 0, "claude", PRIMARY_POOL);
        let request = v1::FailbackRequest {
            meta: command(),
            pin_generation: pin_generation(tx),
        };
        failback(tx, &request).expect("failed back");
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(PRIMARY));
        assert_eq!(hold(tx), None);
        assert_eq!(origin(tx, &key), pin_generation(tx));
        claim(tx, &key);
    });
}

#[test]
fn a_turn_whose_failback_finds_no_account_still_settles() {
    pinned(|tx| {
        put_primary(tx);
        let pin = pin_generation(tx);
        let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
        meta.turn_id = "turn-1".into();
        meta.turn_generation = 1;
        meta.turn_settled = false;
        meta.failback_pending = true;
        let moved = turn_boundary(tx, AGENT, "turn-1", 1, pin).expect("the turn settles");
        assert_eq!(moved, None);
        let meta = &tx.internal_ref().agents[AGENT];
        assert!(meta.turn_settled);
        assert!(meta.failback_pending, "the next turn's end tries again");
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
    });
}
