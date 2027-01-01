//! F119: an idle agent whose account is closed goes on under another one with its next Send; a drained one keeps it.

use super::moves::{FALLBACK, fallback_chain};
use super::rig::*;
use super::*;
use crate::routing::governance::RejectReason;
use crate::scheduler::account_status::set_account_status;
use crate::scheduler::{Closed, leave_before_claim, refused_as_closed, requeue_off_closed_in_tx};
use v1::AccountLifecycleStatus as Status;

type Change = fn(&mut Tx);

fn change(tx: &mut Tx, change: impl FnOnce(&mut v1::Account)) {
    let mut account = tx.get::<v1::Account>(ACCOUNT).cloned().expect("account");
    change(&mut account);
    tx.put(account);
}

fn reject(tx: &mut Tx) {
    assert!(mark_rejected(tx, ACCOUNT, &login()).expect("marked"));
}

fn disable(tx: &mut Tx) {
    change(tx, |account| {
        account.status = Some(Status::AccountStatusDisabled as i32)
    });
}

/// The account itself stays Active.
fn switch_source_off(tx: &mut Tx) {
    let sql = "UPDATE account_sources SET enabled = 0 WHERE account_id = ?1";
    assert_eq!(tx.sql.execute(sql, [ACCOUNT]).expect("source"), 1);
}

fn disconnect(tx: &mut Tx) {
    change(tx, |account| {
        account.status = Some(Status::AccountStatusDisconnected as i32)
    });
}

fn sicken(tx: &mut Tx) {
    change(tx, |account| {
        account.health = Some(v1::AccountHealth::Unhealthy as i32)
    });
}

fn forget(tx: &mut Tx) {
    tx.remove::<v1::Account>(ACCOUNT).expect("account");
}

fn use_up(tx: &mut Tx) {
    tx.put(v1::QuotaWindow {
        r#ref: Some(tx.make_ref("quotas", "q-1", 1)),
        account_key: ACCOUNT.into(),
        window_key: "five_hour".into(),
        used_fraction: 1.0,
        ..Default::default()
    });
}

/// The owner stops the account for new work and keeps its agents there.
fn drain(tx: &mut Tx) {
    let request = v1::SetAccountStatusRequest {
        account_id: ACCOUNT.into(),
        harness_id: "codex".into(),
        status: Some(Status::AccountStatusDraining as i32),
        drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
        ..Default::default()
    };
    set_account_status(tx, &request, None).expect("draining");
}

/// Each way an account closes: the change, the event's cause and reason, and what the owner reads.
const WAYS: [(Change, ErrorClass, &str, &str); 6] = [
    (
        reject,
        ErrorClass::FatalConfig,
        "login_rejected",
        "rejected the login of account acct-1",
    ),
    (
        disable,
        ErrorClass::FatalConfig,
        "account_disabled",
        "acct-1 is disabled",
    ),
    (
        switch_source_off,
        ErrorClass::FatalConfig,
        "account_disabled",
        "acct-1 is disabled",
    ),
    (
        sicken,
        ErrorClass::ProviderOutage,
        "account_unhealthy",
        "acct-1 is unhealthy",
    ),
    (
        disconnect,
        ErrorClass::FatalConfig,
        "account_disconnected",
        "acct-1 is disconnected",
    ),
    (
        forget,
        ErrorClass::FatalConfig,
        "account_missing",
        "acct-1 no longer exists",
    ),
];

fn pin(tx: &Tx) -> v1::Pin {
    tx.get::<v1::Pin>(AGENT).cloned().expect("pin")
}

fn refusal(tx: &Tx) -> String {
    let closed = refused_as_closed(tx, ACCOUNT, &RejectReason::AccountIneligible);
    let text = closed
        .expect("readable")
        .expect("closed")
        .refusal(tx, ACCOUNT);
    text.expect("a reason of its own")
}

#[test]
fn a_message_takes_an_idle_agent_off_a_closed_account() {
    for (close, cause, reason, _) in WAYS {
        pinned(|tx| {
            second_account(tx);
            close(tx);
            let key = send(tx, AGENT, THREAD);
            let task = message(tx, &key);
            claim(tx, &key);
            let now = pin(tx);
            assert_eq!(now.account_key, SECOND, "{reason}");
            assert_eq!(payload(tx, &key)["origin"]["pin_gen"], now.generation);
            assert_eq!(message(tx, &key), task, "{reason}");
            assert_eq!(hold(tx), None, "{reason}");
            assert_eq!(inbox(tx, AGENT), Vec::<String>::new(), "{reason}");
            assert_eq!(open_sends(tx, AGENT), [key], "{reason}");
            let mut events = tx.rows::<v1::RouteEvent>().values();
            let event = events
                .find(|event| event.agent_id == AGENT && event.pin_generation == now.generation)
                .expect("route event");
            assert_eq!(event.cause, Some(cause as i32), "{reason}");
            assert_eq!(event.reason_code, format!("tier1_pool_rollover:{reason}"));
        });
    }
}

#[test]
fn an_account_closed_after_the_claim_gives_the_send_back() {
    for (close, _, reason, _) in WAYS {
        pinned(|tx| {
            second_account(tx);
            let (key, delivery) = deliver(tx);
            close(tx);
            let moved =
                requeue_off_closed_in_tx(tx, AGENT, &delivery.claim, delivery.pin_generation);
            assert!(moved.expect("requeue"), "{reason}");
            assert_eq!(pin(tx).account_key, SECOND, "{reason}");
            assert_eq!(row_state(tx, &key), "pending", "{reason}");
            assert_eq!(tx.internal_ref().agents[AGENT].active_attempt, None);
            claim(tx, &key);
        });
    }
}

#[test]
fn without_a_free_account_the_refusal_names_the_cause() {
    for (close, _, reason, text) in WAYS {
        pinned(|tx| {
            close(tx);
            let before = pin(tx);
            let key = send(tx, AGENT, THREAD);
            claim(tx, &key);
            assert_eq!(pin(tx), before, "{reason}");
            assert_eq!(row_state(tx, &key), "claimed", "{reason}");
            let why = refusal(tx);
            assert!(why.contains(text), "{why}");
            assert!(!why.contains("quota"), "{why}");
        });
    }
}

#[test]
fn a_draining_account_keeps_its_agent_whatever_else_is_wrong_with_it() {
    let others: [Change; 4] = [|_| {}, reject, sicken, use_up];
    for (index, other) in others.into_iter().enumerate() {
        pinned(|tx| {
            second_account(tx);
            other(tx);
            drain(tx);
            let before = pin(tx);
            let key = send(tx, AGENT, THREAD);
            claim(tx, &key);
            assert_eq!(pin(tx), before, "case {index}");
            let claimed = OutboxClaim {
                intent_key: key.clone(),
                claim_generation: 1,
            };
            let moved = requeue_off_closed_in_tx(tx, AGENT, &claimed, before.generation);
            assert!(!moved.expect("requeue"), "case {index}");
            assert_eq!(pin(tx), before, "case {index}");
            assert_eq!(row_state(tx, &key), "claimed", "case {index}");
            let why = refusal(tx);
            assert!(why.contains("keeps its agents"), "{why}");
        });
    }
}

/// The provider rejects the login of a turn that was claimed before the drain.
#[test]
fn a_login_rejected_on_a_draining_account_holds_the_agent_there() {
    pinned(|tx| {
        second_account(tx);
        let (key, delivery) = deliver(tx);
        drain(tx);
        refuse(tx, &delivery, &login());
        assert_eq!(hold(tx), Some(credential()));
        assert!(retry_held(tx, AGENT).expect("retry").stays());
        free(tx, SECOND);
        assert_eq!(pin(tx).account_key, ACCOUNT);
        assert_eq!(row_state(tx, &key), "pending");
        let markers = markers(tx);
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert!(markers[0].contains("keeps its agents"), "{markers:?}");
    });
}

#[test]
fn a_fence_or_a_restart_keeps_the_agent_on_its_closed_account() {
    let fences: [Change; 3] = [
        stop,
        |tx| set_pause(tx, v1::PausePhase::Paused),
        |tx| {
            pending(tx, OUTBOX_KIND_RESTART_AGENT);
            flush(tx);
        },
    ];
    for (index, fence) in fences.into_iter().enumerate() {
        pinned(|tx| {
            second_account(tx);
            let key = send(tx, AGENT, THREAD);
            disable(tx);
            fence(tx);
            let before = pin(tx);
            let moved = leave_before_claim(tx, AGENT, &key).expect("leave");
            assert!(!moved, "case {index}");
            assert_eq!(pin(tx), before, "case {index}");
            assert_eq!(row_state(tx, &key), "pending", "case {index}");
        });
    }
}

#[test]
fn a_send_refused_on_an_earlier_pin_leaves_the_closed_account_alone() {
    pinned(|tx| {
        second_account(tx);
        let (key, delivery) = deliver(tx);
        let newer = pin_to(tx, AGENT, route(), ACCOUNT);
        disable(tx);
        let moved = requeue_off_closed_in_tx(tx, AGENT, &delivery.claim, delivery.pin_generation);
        assert!(!moved.expect("requeue"));
        assert_eq!(pin(tx), newer);
        assert_eq!(row_state(tx, &key), "claimed");
    });
}

/// An outage entry waits for the outage it names; an account that is off takes any entry with a trigger.
#[test]
fn the_fallback_chain_follows_the_cause() {
    let quota = v1::FallbackTrigger {
        on_macro_quota: true,
        ..Default::default()
    };
    let outage = v1::FallbackTrigger {
        on_provider_outage_after_secs: Some(60),
        ..Default::default()
    };
    let none = v1::FallbackTrigger::default();
    let cases: [(Change, v1::FallbackTrigger, Option<i64>, bool); 8] = [
        (disable, quota, None, true),
        (disable, outage, None, true),
        (disable, none, None, false),
        (sicken, quota, Some(60), false),
        (sicken, outage, None, false),
        (sicken, outage, Some(59), false),
        (sicken, outage, Some(60), true),
        (sicken, none, Some(60), false),
    ];
    for (index, (close, trigger, out_secs, moves)) in cases.into_iter().enumerate() {
        pinned(|tx| {
            fallback_chain(tx, trigger);
            close(tx);
            let since = out_secs.map(|secs| tx.now.timestamp_millis() - secs * 1_000);
            let meta = tx.internal().accounts.get_mut(ACCOUNT).expect("meta");
            meta.outage_since_ms = since;
            let key = send(tx, AGENT, THREAD);
            claim(tx, &key);
            let expected = if moves { FALLBACK } else { ACCOUNT };
            assert_eq!(pin(tx).account_key, expected, "case {index}");
        });
    }
}

#[test]
fn an_open_account_and_a_refusal_for_something_else_close_nothing() {
    pinned(|tx| {
        let ineligible = RejectReason::AccountIneligible;
        let open = refused_as_closed(tx, ACCOUNT, &ineligible);
        assert_eq!(open.expect("readable"), None);
        disable(tx);
        let closed = refused_as_closed(tx, ACCOUNT, &ineligible);
        assert_eq!(closed.expect("readable"), Some(Closed::Disabled));
        for reason in [RejectReason::FallbackOnly, RejectReason::EndpointChanged] {
            let other = refused_as_closed(tx, ACCOUNT, &reason);
            assert_eq!(other.expect("readable"), None);
        }
    });
}
