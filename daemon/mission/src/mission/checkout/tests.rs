use std::path::Path;

use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::*;
use crate::mission::{AgentOutboxPayload, encode_intent};
use crate::state::{ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase};
use crate::storage::run_detached;

mod failed;
mod gate;
mod retry;

const BRANCH: &str = "akort/mission/child";
const ERROR: &str = "the branch is gone";

/// A worktree at generation 4 that was ready before.
fn worktree(state: CheckoutState, path: &Path) -> AgentCheckout {
    let path = path.to_str().expect("utf-8").to_owned();
    AgentCheckout {
        state,
        generation: 4,
        cwd: path.clone(),
        path,
        branch: BRANCH.to_owned(),
        base_branch: Some("main".to_owned()),
        base_sha: Some("base".to_owned()),
        was_ready: true,
        error: (state == CheckoutState::Failed).then(|| ERROR.to_owned()),
        ..Default::default()
    }
}

fn meta_of<'t>(tx: &'t mut Tx, agent_id: &str) -> &'t mut AgentMeta {
    tx.internal().agents.get_mut(agent_id).expect("meta")
}

fn own(tx: &mut Tx, agent_id: &str, checkout: AgentCheckout) {
    meta_of(tx, agent_id).checkout = Some(checkout);
}

fn share(tx: &mut Tx, agent_id: &str, owner: &str) {
    meta_of(tx, agent_id).checkout_from = Some(owner.to_owned());
}

fn stored(tx: &Tx, owner: &str) -> AgentCheckout {
    checkout_of(tx.state(), owner).cloned().expect("checkout")
}

fn attempt(intent_key: &str, turn_generation: u64) -> ActiveAttempt {
    ActiveAttempt {
        intent_key: intent_key.to_owned(),
        turn_id: "turn-1".to_owned(),
        turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 1,
        session_bind_token: String::new(),
        pin_generation: 1,
        phase: AttemptPhase::Reserved,
    }
}

fn pend(
    tx: &mut Tx,
    agent_id: &str,
    kind: &str,
    key: &str,
    payload: &AgentOutboxPayload,
) -> Result<(), Rejection> {
    let bytes = encode_intent(tx, agent_id, payload)?;
    tx.sql
        .execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, ?4, 'pending', 0)",
            params![key, kind, agent_id, bytes],
        )
        .expect("outbox row");
    Ok(())
}

fn row(tx: &Tx, key: &str) -> String {
    let sql = "SELECT state FROM outbox WHERE intent_key = ?1";
    tx.sql.query_row(sql, [key], |row| row.get(0)).expect("row")
}

#[test]
fn a_checkout_is_wanted_while_its_owner_or_a_sharer_is_live() {
    use v1::AgentState::{Done, Running, Waiting};
    let now = Utc.timestamp_opt(0, 0).unwrap();
    for (owner, sharer, expected) in [
        (Running, Done, true),
        (Done, Waiting, true),
        (Done, Done, false),
    ] {
        let mut state = DaemonState::default();
        run_detached(&mut state, "env", now, |tx| {
            for (id, agent, from) in [("a", owner, None), ("b", sharer, Some("a".to_owned()))] {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    state: Some(agent as i32),
                    ..Default::default()
                });
                let meta = AgentMeta {
                    checkout_from: from,
                    ..Default::default()
                };
                tx.internal().agents.insert(id.into(), meta);
            }
            Ok(())
        })
        .expect("ledger")
        .expect("seed");
        assert_eq!(wanted(&state, "a"), expected, "{owner:?} {sharer:?}");
    }
}
