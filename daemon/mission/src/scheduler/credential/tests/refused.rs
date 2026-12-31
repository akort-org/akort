//! T45: the provider refuses the first task before it accepts it.

use super::rig::*;
use super::*;
use crate::mission::{AgentOutboxPayload, OUTBOX_KIND_STEER};

#[test]
fn a_refused_task_reaches_the_second_account_once_under_its_own_key() {
    for signal in [login(), quota()] {
        pinned(|tx| {
            second_account(tx);
            let (key, delivery) = deliver(tx);
            let task = message(tx, &key);
            refuse(tx, &delivery, &signal);

            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
            assert_eq!(hold(tx), None);
            assert_eq!(state(tx), Some(AgentState::Running));
            assert_eq!(tx.internal_ref().agents[AGENT].active_attempt, None);
            assert_eq!(inbox(tx, AGENT), Vec::<String>::new(), "no extra wake");
            assert_eq!(open_sends(tx, AGENT), std::slice::from_ref(&key));
            assert_eq!(message(tx, &key), task);
            let pin = tx.get::<v1::Pin>(AGENT).expect("pin").generation;
            assert_eq!(payload(tx, &key)["origin"]["pin_gen"], pin);
            claim(tx, &key);
            let login = signal.http_status == Some(401);
            assert_eq!(marked(tx), login);
            let account = tx.get::<v1::Account>(ACCOUNT).expect("account");
            let cooled = v1::AccountLifecycleStatus::AccountStatusCooldown as i32;
            assert_eq!(account.status == Some(cooled), !login);
        });
    }
}

#[test]
fn a_moved_fence_writes_nothing() {
    pinned(|tx| {
        second_account(tx);
        let (key, mut delivery) = deliver(tx);
        delivery.claim.claim_generation += 1;
        let refused = OutageClose {
            agent_id: AGENT,
            attempt: &delivery.attempt,
            pin_generation: delivery.pin_generation,
            signal: &login(),
        };
        let recorded = credential_rejected(tx, &refused, Some(&delivery.claim));
        assert!(!recorded.expect("fenced"));
        assert_eq!(row_state(tx, &key), "claimed");
        assert!(!marked(tx));
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
    });
}

/// Refused with nobody else to run it: the hold, and the Send still pending behind it.
fn refused_alone(tx: &mut Tx) -> String {
    let (key, delivery) = deliver(tx);
    refuse(tx, &delivery, &login());
    assert_eq!(hold(tx), Some(credential()));
    assert_eq!(state(tx), Some(AgentState::NeedsYou));
    assert_eq!(row_state(tx, &key), "pending");
    assert!(blocked_by_hold(tx, &key));
    key
}

#[test]
fn a_sign_in_runs_the_held_task_once() {
    pinned(|tx| {
        let key = refused_alone(tx);
        let markers = markers(tx);
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert!(markers[0].contains(ACCOUNT), "{markers:?}");
        for _ in 0..2 {
            sign_in(tx);
            assert!(!marked(tx));
            assert_eq!(hold(tx), None);
            assert_eq!(state(tx), Some(AgentState::Running));
            assert_eq!(inbox(tx, AGENT), ["credential-restored:acct-1:1"]);
            assert_eq!(
                open_sends(tx, AGENT),
                std::slice::from_ref(&key),
                "the notice joins it"
            );
        }
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
        claim(tx, &key);
    });
}

#[test]
fn a_free_account_takes_the_held_task_in_one_transaction() {
    pinned(|tx| {
        let key = refused_alone(tx);
        let task = message(tx, &key);
        second_account(tx);
        for _ in 0..2 {
            free(tx, SECOND);
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(SECOND));
            assert_eq!(hold(tx), None);
            assert_eq!(state(tx), Some(AgentState::Running));
            assert_eq!(inbox(tx, AGENT), Vec::<String>::new());
            assert_eq!(open_sends(tx, AGENT), std::slice::from_ref(&key));
        }
        assert_eq!(message(tx, &key), task);
        claim(tx, &key);
    });
}

#[test]
fn a_free_account_changes_nothing_behind_a_fence() {
    let fences: [fn(&mut Tx); 2] = [stop, |tx| set_pause(tx, v1::PausePhase::Paused)];
    for fence in fences {
        pinned(|tx| {
            let key = refused_alone(tx);
            fence(tx);
            second_account(tx);
            let look = |tx: &Tx| {
                (
                    tx.internal_ref().agents[AGENT].clone(),
                    tx.get::<v1::Agent>(AGENT).cloned(),
                    tx.get::<v1::Pin>(AGENT).cloned(),
                    payload(tx, &key),
                )
            };
            let before = look(tx);
            free(tx, SECOND);
            assert_eq!(retry_held(tx, AGENT).expect("retry"), HeldRetry::Fenced);
            assert_eq!(look(tx), before);
        });
    }
}

#[test]
fn a_rejection_of_an_older_login_marks_and_holds_nothing() {
    pinned(|tx| {
        second_account(tx);
        let (key, delivery) = deliver(tx);
        tx.sql
            .execute("UPDATE account_sources SET credential_epoch = 2", [])
            .expect("signed in again");
        let before = state(tx);
        refuse(tx, &delivery, &login());
        assert!(!marked(tx));
        assert_eq!((hold(tx), state(tx)), (None, before));
        assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
        assert_eq!(inbox(tx, AGENT), Vec::<String>::new());
        assert_eq!(open_sends(tx, AGENT), std::slice::from_ref(&key));
        claim(tx, &key);
    });
}

/// An unpinned agent with a queued message, whose role runs on the shared pool.
fn waiter(tx: &mut Tx) {
    agent(tx, "waiter", "thread-w");
    tx.put(v1::Harness {
        r#ref: Some(tx.make_ref("harnesses", "codex", 1)),
        harness_key: "codex".into(),
        connection: Some(v1::HarnessConnection::Connected as i32),
        ..Default::default()
    });
    tx.put(v1::FallbackPolicy {
        r#ref: Some(tx.make_ref("policies", "p1", 1)),
        scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
        primary: Some(route()),
        ..Default::default()
    });
    tx.internal()
        .queued_send_meta
        .insert("q1".into(), Default::default());
    tx.put(v1::QueueItem {
        r#ref: Some(tx.make_ref("queue", "q1", 1)),
        thread_id: "thread-w".into(),
        ..Default::default()
    });
}

/// Clearing the reservation retries the waiter at once, while the refusal is still being handled.
#[test]
fn a_waiter_retried_meanwhile_never_gets_the_rejected_account() {
    pinned(|tx| {
        deliver(tx);
        waiter(tx);
        crate::turns::clear_attempt_in_tx(tx, AGENT, |_| true);
        let freed = pinned_account(tx, "waiter");
        assert_eq!(freed.as_deref(), Some(ACCOUNT), "an open account is taken");
    });
    for second in [false, true] {
        pinned(|tx| {
            if second {
                second_account(tx);
            }
            let (_, delivery) = deliver(tx);
            waiter(tx);
            refuse(tx, &delivery, &login());
            let expected = second.then_some(SECOND);
            assert_eq!(pinned_account(tx, "waiter").as_deref(), expected);
            free(tx, ACCOUNT);
            assert_eq!(pinned_account(tx, "waiter").as_deref(), expected);
        });
    }
}

#[test]
fn a_person_who_names_the_rejected_account_is_told_why() {
    use crate::scheduler::accounts::{resolve_route_account, sourced_ranked_accounts};
    pinned(|tx| {
        second_account(tx);
        assert!(mark_rejected(tx, ACCOUNT, &login()).expect("marked"));
        let named = resolve_route_account(tx, AGENT, &route(), Some(ACCOUNT));
        let refusal = named.expect_err("refused");
        assert_eq!(refusal.code(), Some(IssueCode::GateBlocked));
        let why = &refusal
            .issue()
            .provider
            .as_ref()
            .expect("reason")
            .reason_code;
        assert!(
            why.contains("rejected the login of account acct-1"),
            "{why}"
        );
        let any = resolve_route_account(tx, AGENT, &route(), None);
        assert_eq!(any.expect("another account"), SECOND);
        let ranked = sourced_ranked_accounts(tx, &Default::default(), "pool");
        assert_eq!(ranked.expect("ranked"), [SECOND]);
    });
}

/// The handoff gate moves no agent away from an open restart, and a Steer that restarts the turn is bound to its pin.
#[test]
fn a_refused_restart_is_held_and_keeps_its_pin() {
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
    for (outbox_kind, kind, body) in [
        (OUTBOX_KIND_RESTART_AGENT, AttemptKind::Seed, b"{}".to_vec()),
        (OUTBOX_KIND_STEER, AttemptKind::SafeRestart, steer),
    ] {
        pinned(|tx| {
            second_account(tx);
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
                     VALUES ('restart:1', ?1, 'agents', ?2, ?3, 'claimed', 1, 0)",
                    params![outbox_kind, AGENT, body],
                )
                .expect("restart row");
            let claim = OutboxClaim {
                intent_key: "restart:1".into(),
                claim_generation: 1,
            };
            let delivery = reserve_as(tx, claim, kind);
            let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
            meta.turn_settled = false;
            let before = payload(tx, "restart:1");
            refuse(tx, &delivery, &login());
            free(tx, SECOND);
            let stays = retry_held(tx, AGENT).expect("retry").stays();
            assert!(stays, "{outbox_kind}");
            assert_eq!(hold(tx), Some(credential()));
            assert_eq!(pinned_account(tx, AGENT).as_deref(), Some(ACCOUNT));
            assert_eq!(row_state(tx, "restart:1"), "pending");
            assert_eq!(payload(tx, "restart:1"), before);
            sign_in(tx);
            assert_eq!(hold(tx), None);
            assert_eq!(state(tx), Some(AgentState::Running));
            assert_eq!(row_state(tx, "restart:1"), "pending");
        });
    }
}
