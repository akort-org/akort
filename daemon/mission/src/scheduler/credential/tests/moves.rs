//! F40 and what decides where a held agent goes.

use super::rig::*;
use super::*;
use crate::scheduler::install_pin;

fn origin(tx: &Tx, key: &str) -> serde_json::Value {
    payload(tx, key)["origin"]["pin_gen"].clone()
}

/// F40: the pin, the Send and the hold change together, and a second release finds nothing to do.
#[test]
fn a_retry_switches_the_account_and_restamps_the_send() {
    pinned(|tx| {
        let first = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
        let key = send(tx, AGENT, THREAD);
        assert_eq!(origin(tx, &key), first.generation);
        hold_for_login(tx, AGENT);
        second_account(tx);
        assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::Moved);
        let next = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
        assert_eq!(
            (next.account_key.as_str(), next.route.clone()),
            (SECOND, first.route)
        );
        assert!(next.generation > first.generation);
        assert_eq!(origin(tx, &key), next.generation);

        let look = |tx: &Tx| {
            let agent = tx.get::<v1::Agent>(AGENT).cloned();
            (
                tx.internal_ref().agents[AGENT].clone(),
                agent,
                payload(tx, &key),
            )
        };
        let moved = look(tx);
        assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::NotHeld);
        sign_in(tx);
        assert_eq!(look(tx), moved, "the second release is a no-op");
        assert_eq!(inbox(tx, AGENT), Vec::<String>::new());
        claim(tx, &key);
    });
}

/// Moving one agent frees the account it leaves, which retries the other in the middle of that move.
#[test]
fn two_held_agents_move_with_one_delivery_each() {
    pinned(|tx| {
        agent(tx, "a2", "thread-2");
        pin_to(tx, "a2", route(), ACCOUNT);
        let keys = [send(tx, AGENT, THREAD), send(tx, "a2", "thread-2")];
        hold_for_login(tx, AGENT);
        hold_for_login(tx, "a2");
        second_account(tx);
        free(tx, SECOND);
        for (id, key) in [AGENT, "a2"].into_iter().zip(&keys) {
            assert_eq!(pinned_account(tx, id).as_deref(), Some(SECOND), "{id}");
            assert_eq!(hold_of(tx, id), None, "{id}");
            assert_eq!(state_of(tx, id), Some(AgentState::Running), "{id}");
            assert_eq!(inbox(tx, id), Vec::<String>::new(), "{id}");
            assert_eq!(open_sends(tx, id), std::slice::from_ref(key), "{id}");
            claim(tx, key);
        }
    });
}

/// A person may pin the held agent to another account; its Send still names the pin before that.
#[test]
fn a_held_agent_pinned_elsewhere_goes_on_there() {
    pinned(|tx| {
        let key = send(tx, AGENT, THREAD);
        hold_for_login(tx, AGENT);
        second_account(tx);
        let kind = v1::RouteEventKind::ManualSwitch;
        let pin = install_pin(tx, AGENT, route(), SECOND, kind, None, "test").expect("pin");
        assert_ne!(origin(tx, &key), pin.generation);
        assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::Moved);
        assert_eq!(tx.get::<v1::Pin>(AGENT), Some(&pin), "the chosen pin stays");
        assert_eq!(hold(tx), None);
        assert_eq!(origin(tx, &key), pin.generation);
        claim(tx, &key);
    });
}

pub const FALLBACK: &str = "acct-3";

/// A chain whose first entry runs on a linked host and whose second one is local.
pub fn fallback_chain(tx: &mut Tx, trigger: v1::FallbackTrigger) {
    account(tx, FALLBACK, 0, "claude", "pool-2");
    let local = v1::RouteTarget {
        harness_key: "claude".into(),
        model_key: "sonnet".into(),
        pool_key: "pool-2".into(),
        ..route()
    };
    let remote = v1::RouteTarget {
        environment_id: "linked-host".into(),
        execution_mode: Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32),
        ..local.clone()
    };
    for (ordinal, route) in [(1, remote), (2, local)] {
        tx.put(v1::FallbackEntry {
            r#ref: Some(tx.make_ref("fallback_entries", &format!("c1/{ordinal:06}"), 1)),
            ordinal,
            route: Some(route),
            trigger_override: None,
        });
    }
    let chain = v1::FallbackChain {
        r#ref: Some(tx.make_ref("fallback_chains", "c1", 1)),
        entry_count: 2,
    };
    tx.put(v1::FallbackPolicy {
        r#ref: Some(tx.make_ref("policies", "p1", 1)),
        scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
        primary: Some(route()),
        chain: Some(chain),
        trigger: Some(trigger),
        ..Default::default()
    });
    let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
    meta.policy_id = Some("p1".into());
}

#[test]
fn a_rejected_login_takes_any_local_entry_with_a_trigger() {
    let quota = v1::FallbackTrigger {
        on_macro_quota: true,
        ..Default::default()
    };
    let outage = v1::FallbackTrigger {
        on_provider_outage_after_secs: Some(60),
        ..Default::default()
    };
    for (trigger, moves) in [
        (quota, true),
        (outage, true),
        (v1::FallbackTrigger::default(), false),
    ] {
        pinned(|tx| {
            fallback_chain(tx, trigger);
            let (key, delivery) = deliver(tx);
            let rows = |tx: &Tx| -> i64 {
                let sql = "SELECT COUNT(*) FROM outbox";
                tx.sql.query_row(sql, [], |row| row.get(0)).expect("rows")
            };
            let before = rows(tx);
            refuse(tx, &delivery, &login());
            let expected = if moves { FALLBACK } else { ACCOUNT };
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(expected));
            assert_eq!(hold(tx).is_none(), moves);
            let meta = &tx.internal_ref().agents[AGENT];
            assert_eq!(meta.route_ordinal, if moves { 2 } else { 0 });
            assert!(tx.internal_ref().inference_reservations.is_empty());
            assert_eq!(open_sends(tx, AGENT), [key]);
            assert_eq!(rows(tx), before, "no slot reservation is staged");
        });
    }
}

#[test]
fn a_route_dispatch_would_refuse_takes_no_other_account() {
    pinned(|tx| {
        second_account(tx);
        let effort = v1::RouteTarget {
            effort_key: Some("no-such-effort".into()),
            ..route()
        };
        let refused = crate::routing::governance::effort_refusal(tx.state(), &effort, "env");
        assert!(refused.is_some(), "dispatch refuses this effort");
        pin_to(tx, AGENT, effort, ACCOUNT);
        hold_for_login(tx, AGENT);
        assert!(retry_held(tx, AGENT).expect("retry").stays());
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
    });
}
