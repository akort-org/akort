//! What a claim does with its intent and its agent when the agent's folder has failed.

use akort_daemon_kernel::test_support::TempDir;

use super::*;
use crate::harness::session_store::DispatchBlock;
use crate::mission::envelope::{ENVELOPE_PROMOTED_ITEM, with_envelope};
use crate::mission::interrupted_turn::tests::{
    CHILD, LEAD, TURN, assert_failed_once, assert_goes_on, child_state, in_ledger, notices,
    put_family, restart_of, steer_of,
};
use crate::mission::{
    IntentClaim, OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND, OUTBOX_KIND_STEER, claim_intent,
    completion, waves,
};
use crate::turns::clear_attempt_in_tx;

const OTHER: &str = "send:other";

fn send_to(agent_id: &str) -> AgentOutboxPayload {
    AgentOutboxPayload::Send {
        agent_id: agent_id.to_owned(),
        thread_id: format!("thread-{agent_id}"),
        turn_id: "turn-2".to_owned(),
        turn_generation: 2,
        payload_text: "go".to_owned(),
        attachments: Vec::new(),
        command_id: "command".to_owned(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 2,
    }
}

fn restart(agent_id: &str) -> AgentOutboxPayload {
    AgentOutboxPayload::RestartAgent {
        agent_id: agent_id.to_owned(),
        thread_id: format!("thread-{agent_id}"),
        turn_id: TURN.to_owned(),
        turn_generation: 1,
        context_policy: v1::ContextPolicy::Keep as i32,
        command_id: "command".to_owned(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 1,
    }
}

fn wake_key(agent_id: &str) -> String {
    format!("{}{agent_id}:1", waves::WAKE_KEY_PREFIX)
}

fn failed_checkout(tx: &mut Tx, agent_id: &str) {
    let checkout = worktree(CheckoutState::Failed, Path::new("/nowhere"));
    own(tx, agent_id, checkout);
}

/// Leaves one pending Send, restart or wake for the agent and answers its key.
fn intent(tx: &mut Tx, agent_id: &str, name: &str) -> Result<String, Rejection> {
    match name {
        "send" => {
            pend(tx, agent_id, OUTBOX_KIND_SEND, "send:1", &send_to(agent_id))?;
            Ok("send:1".to_owned())
        }
        "restart" => {
            meta_of(tx, agent_id).turn_settled = false;
            let kind = OUTBOX_KIND_RESTART_AGENT;
            pend(tx, agent_id, kind, "restart:1", &restart(agent_id))?;
            Ok("restart:1".to_owned())
        }
        "wake" => {
            waves::push_system_notice(tx, agent_id, "news", "news".into(), None)?;
            let key = wake_key(agent_id);
            pend(tx, agent_id, OUTBOX_KIND_SEND, &key, &send_to(agent_id))?;
            Ok(key)
        }
        _ => {
            let steer = steer_of(v1::SteerMethod::SafeRestart);
            pend(tx, agent_id, OUTBOX_KIND_STEER, "steer:1", &steer)?;
            Ok("steer:1".to_owned())
        }
    }
}

fn failure_markers(tx: &Tx, agent_id: &str) -> Vec<String> {
    let thread = format!("thread-{agent_id}");
    let rows = tx.transcripts().thread_range(&thread, 0..=u64::MAX);
    let labels = rows.expect("rows").into_iter().filter_map(|item| {
        let Some(v1::transcript_item::Body::Marker(marker)) = item.body else {
            return None;
        };
        Some(marker.label)
    });
    labels
        .filter(|label| label.starts_with("The agent failed"))
        .collect()
}

#[test]
fn a_child_without_a_folder_fails_once_and_its_intent_is_settled_once() {
    for name in ["send", "restart", "wake", "safe restart"] {
        in_ledger(|tx| {
            put_family(tx, "implementer", 1, true);
            failed_checkout(tx, CHILD);
            pend(tx, CHILD, OUTBOX_KIND_SEND, OTHER, &send_to(CHILD))?;
            let key = intent(tx, CHILD, name)?;
            meta_of(tx, CHILD).failback_pending = true;

            assert!(matches!(claim_intent(tx, &key, true)?, IntentClaim::Stale));
            assert_eq!(
                (row(tx, &key), row(tx, OTHER)),
                ("done".into(), "done".into())
            );
            assert_failed_once(tx, ERROR, name);
            assert!(meta_of(tx, CHILD).turn_settled, "{name}");
            assert!(meta_of(tx, CHILD).failback_pending, "{name}");
            assert_eq!(waves::inbox_holds(tx, CHILD, "news"), name == "wake");
            assert_eq!(stored(tx, CHILD).state, CheckoutState::Failed, "{name}");

            assert!(matches!(claim_intent(tx, &key, true)?, IntentClaim::Gone));
            assert_failed_once(tx, ERROR, name);
            Ok(())
        });
    }
}

#[test]
fn a_root_without_a_folder_fails_once_and_its_thread_says_why() {
    for name in ["send", "restart", "wake"] {
        in_ledger(|tx| {
            put_family(tx, "implementer", 1, true);
            failed_checkout(tx, LEAD);
            let key = intent(tx, LEAD, name)?;
            assert!(matches!(claim_intent(tx, &key, true)?, IntentClaim::Stale));
            assert_eq!(row(tx, &key), "done", "{name}");
            let state = tx.get::<v1::Agent>(LEAD).and_then(agent_state);
            assert_eq!(state, Some(v1::AgentState::Failed), "{name}");
            assert_eq!(meta_of(tx, LEAD).terminal_seq, 1, "{name}");
            let told = failure_markers(tx, LEAD);
            assert!(
                told.len() == 1 && told[0].contains(ERROR),
                "{name}: {told:?}"
            );
            Ok(())
        });
    }
}

/// Starting it would reopen the agent and ask for the folder again, and its Send would outlive the ending.
#[test]
fn the_next_queued_message_is_not_started_by_the_failure() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        failed_checkout(tx, CHILD);
        tx.put(v1::QueueItem {
            r#ref: Some(tx.make_ref("queue", "q1", 1)),
            thread_id: format!("thread-{CHILD}"),
            ..Default::default()
        });
        let key = intent(tx, CHILD, "send")?;
        claim_intent(tx, &key, true)?;
        assert_failed_once(tx, ERROR, "queue");
        let item = tx.get::<v1::QueueItem>("q1").expect("item");
        assert!(item.claim_id.is_none() && !item.held);
        assert!(!tx.has_staged_outbox_for(("agents", CHILD), &[OUTBOX_KIND_SEND]));
        assert_eq!(stored(tx, CHILD).generation, 4);
        Ok(())
    });
}

/// Its first task, for example: "try again" would otherwise bring the child back without it.
#[test]
fn a_queued_message_that_never_started_goes_back_unheld() {
    in_ledger(|tx| {
        put_family(tx, "implementer", 1, true);
        failed_checkout(tx, CHILD);
        let key = intent(tx, CHILD, "send")?;
        tx.put(v1::QueueItem {
            r#ref: Some(tx.make_ref("queue", "task", 1)),
            thread_id: format!("thread-{CHILD}"),
            claim_id: Some(key.clone()),
            ..Default::default()
        });
        let bytes = encode_intent(tx, CHILD, &send_to(CHILD))?;
        let bytes = with_envelope(&bytes, ENVELOPE_PROMOTED_ITEM, &"task".to_owned())?;
        tx.sql
            .execute(
                "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1",
                params![key, bytes],
            )
            .expect("promoted");
        assert!(matches!(claim_intent(tx, &key, true)?, IntentClaim::Stale));
        assert_failed_once(tx, ERROR, "promoted");
        let item = tx.get::<v1::QueueItem>("task").expect("item");
        assert!(item.claim_id.is_none() && !item.held);
        assert!(!tx.has_staged_outbox_for(("agents", CHILD), &[OUTBOX_KIND_SEND]));
        Ok(())
    });
}

/// A failed watcher would never hear its next trigger.
#[test]
fn a_watcher_only_loses_the_intent() {
    in_ledger(|tx| {
        put_family(tx, "watcher", 1, true);
        failed_checkout(tx, LEAD);
        share(tx, CHILD, LEAD);
        let key = intent(tx, CHILD, "wake")?;
        assert!(matches!(claim_intent(tx, &key, true)?, IntentClaim::Stale));
        assert_eq!(row(tx, &key), "done");
        assert_goes_on(tx, "watcher");
        assert!(waves::inbox_holds(tx, CHILD, "news"));
        Ok(())
    });
}

fn turn(tx: &mut Tx) -> (String, u64, bool, Option<ActiveAttempt>) {
    let meta = meta_of(tx, CHILD);
    let attempt = meta.active_attempt.clone();
    (
        meta.turn_id.clone(),
        meta.turn_generation,
        meta.turn_settled,
        attempt,
    )
}

#[test]
fn while_an_attempt_is_open_only_the_intent_fails() {
    for name in ["send", "wake", "safe restart"] {
        in_ledger(|tx| {
            put_family(tx, "implementer", 1, false);
            failed_checkout(tx, CHILD);
            meta_of(tx, CHILD).active_attempt = Some(attempt("send:0", 1));
            pend(tx, CHILD, OUTBOX_KIND_SEND, OTHER, &send_to(CHILD))?;
            let key = intent(tx, CHILD, name)?;
            let before = turn(tx);
            assert!(matches!(claim_intent(tx, &key, true)?, IntentClaim::Stale));
            assert_eq!(
                (row(tx, &key), row(tx, OTHER)),
                ("done".into(), "pending".into())
            );
            assert_eq!(turn(tx), before, "{name}");
            assert_eq!(child_state(tx), Some(v1::AgentState::Running), "{name}");
            assert_eq!(meta_of(tx, CHILD).terminal_seq, 0, "{name}");
            assert!(notices(tx).is_empty(), "{name}");
            Ok(())
        });
    }
}

/// A restart in turn 2 of a child whose turn 1 still runs, and a Send behind it.
fn restart_over_an_open_attempt(tx: &mut Tx, checkout: AgentCheckout) -> Result<(), Rejection> {
    put_family(tx, "implementer", 2, false);
    own(tx, CHILD, checkout);
    meta_of(tx, CHILD).active_attempt = Some(attempt("send:0", 1));
    let kind = OUTBOX_KIND_RESTART_AGENT;
    pend(tx, CHILD, kind, "restart:1", &restart_of(2))?;
    pend(tx, CHILD, OUTBOX_KIND_SEND, OTHER, &send_to(CHILD))
}

fn assert_restart_waits(tx: &mut Tx) -> Result<(), Rejection> {
    let before = turn(tx);
    assert!(matches!(
        claim_intent(tx, "restart:1", true)?,
        IntentClaim::Blocked(DispatchBlock::FenceMoved)
    ));
    assert_eq!(row(tx, "restart:1"), "pending");
    assert_eq!(row(tx, OTHER), "pending");
    assert_eq!(turn(tx), before);
    assert_eq!(child_state(tx), Some(v1::AgentState::Running));
    assert_eq!(meta_of(tx, CHILD).terminal_seq, 0);
    Ok(())
}

#[test]
fn a_restart_waits_for_the_open_attempt_and_then_ends_the_agent_once() {
    in_ledger(|tx| {
        let failed = worktree(CheckoutState::Failed, Path::new("/nowhere"));
        restart_over_an_open_attempt(tx, failed)?;
        assert_restart_waits(tx)?;
        assert_restart_waits(tx)?;

        clear_attempt_in_tx(tx, CHILD, |_| true);
        let claim = claim_intent(tx, "restart:1", true)?;
        assert!(matches!(claim, IntentClaim::Stale));
        assert_eq!(row(tx, "restart:1"), "done");
        assert_eq!(row(tx, OTHER), "done");
        assert_failed_once(tx, ERROR, "restart");
        assert!(matches!(
            claim_intent(tx, "restart:1", true)?,
            IntentClaim::Gone
        ));
        assert_failed_once(tx, ERROR, "restart, asked again");
        Ok(())
    });
}

#[test]
fn a_waiting_restart_is_claimed_once_a_message_got_the_folder_back() {
    let dir = TempDir::new("failed-retried");
    in_ledger(|tx| {
        restart_over_an_open_attempt(tx, worktree(CheckoutState::Failed, &dir.0))?;
        assert_restart_waits(tx)?;
        assert!(completion::reopen(tx, CHILD, Cause::Message)?);
        assert_eq!(stored(tx, CHILD).state, CheckoutState::Provisioning);
        assert_restart_waits(tx)?;

        own(tx, CHILD, worktree(CheckoutState::Ready, &dir.0));
        let claim = claim_intent(tx, "restart:1", true)?;
        assert!(matches!(claim, IntentClaim::Claimed(..)));
        assert_eq!(row(tx, "restart:1"), "claimed");
        Ok(())
    });
}
