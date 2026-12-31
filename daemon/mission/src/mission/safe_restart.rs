use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};
use akort_provider_types::launch::TurnAttempt;
use prost::Message;
use rusqlite::{OptionalExtension, params};

use super::agent_state::{refresh_mission, set_agent_state};
use super::envelope::{
    ENVELOPE_FRESH_CONTEXT, ENVELOPE_PRE_RESERVATION, ENVELOPE_RESERVED, ENVELOPE_SAFE_RESTART,
    envelope, with_envelope,
};
use super::intents::AgentOutboxPayload;
use super::interrupted_turn::settle_interrupted_turn;
use super::owner_recovery::agent_dispatch_held;
use super::settlement::claim_held;
use super::{citations, delivery};
use crate::error::issue;
use crate::ledger::{bump, mission_of_agent};
use crate::outbox::OUTBOX_KIND_SEND;
use crate::storage::Tx;

/// Why a claimed Steer may not act on the agent now; `None` while its claim, Stop/Pause/lease fence, pin and turn
/// generation all still hold. Checked in the same tx that acts, so a Stop or Restart committed after the claim wins.
#[doc(hidden)]
pub fn steer_fence_in_tx(
    tx: &Tx,
    agent_id: &str,
    intent_key: &str,
    claim_generation: u64,
    pin_generation: u64,
    turn_generation: u64,
) -> Result<Option<SteerFence>, crate::error::Rejection> {
    if !claim_held(tx, intent_key, claim_generation)? {
        return Ok(Some(SteerFence::Moved("claim moved".into())));
    }
    match crate::harness::session_store::resume_fence(tx, agent_id) {
        Some(crate::harness::session_store::ResumeFence::Stopped) => {
            return Ok(Some(SteerFence::Moved("agent stopped".into())));
        }
        Some(fence) => return Ok(Some(SteerFence::Wait(format!("{fence:?}")))),
        None => {}
    }
    if tx.get::<v1::Pin>(agent_id).map(|pin| pin.generation) != Some(pin_generation) {
        return Ok(Some(SteerFence::Moved("pin moved".into())));
    }
    if agent_dispatch_held(tx, agent_id)? {
        return Ok(Some(SteerFence::Wait("the agent is held".into())));
    }
    let live = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.turn_generation);
    Ok((live != Some(turn_generation)).then(|| {
        SteerFence::Moved(format!(
            "turn generation is {live:?}, not {turn_generation}"
        ))
    }))
}

/// A Steer fenced out of acting: `Moved` can never act (it never ran), `Wait` may once the fence lifts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum SteerFence {
    Moved(String),
    Wait(String),
}

/// How `begin_safe_restart_in_tx` left a SafeRestart Steer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum SafeRestartBegin {
    /// This Steer owns `generation`, recorded on its outbox row.
    Begun(u64),
    /// The old turn is still open or a Pause/lease fence holds.
    Wait(String),
    /// Stopped, restarted or superseded: the steer turn can never start.
    Fenced(String),
}

/// SafeRestart's start: with the steer's claim, fences and pin rechecked here, the old turn settled at the Steer's
/// generation moves to the next one once, and the row records that it owns it, so a retry resumes rather than restarts.
#[doc(hidden)]
pub fn begin_safe_restart_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
    claim_generation: u64,
    pin_generation: u64,
    old_generation: u64,
) -> Result<SafeRestartBegin, crate::error::Rejection> {
    let owned = safe_restart_owner(tx, intent_key)?;
    let checked_at = owned.unwrap_or(old_generation);
    match steer_fence_in_tx(
        tx,
        agent_id,
        intent_key,
        claim_generation,
        pin_generation,
        checked_at,
    )? {
        Some(SteerFence::Moved(why)) => return Ok(SafeRestartBegin::Fenced(why)),
        Some(SteerFence::Wait(why)) => return Ok(SafeRestartBegin::Wait(why)),
        None => {}
    }
    if let Some(generation) = owned {
        return Ok(SafeRestartBegin::Begun(generation));
    }
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return Ok(SafeRestartBegin::Fenced("agent has no meta".into()));
    };
    if meta.active_attempt.is_some() || !meta.turn_settled {
        return Ok(SafeRestartBegin::Wait("old turn not settled yet".into()));
    }
    let next = old_generation + 1;
    meta.turn_generation = next;
    meta.turn_settled = false;
    let payload: Vec<u8> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            params![intent_key],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let stamped = with_envelope(&payload, ENVELOPE_SAFE_RESTART, &next)?;
    tx.sql
        .execute(
            "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1",
            params![intent_key, stamped],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if envelope::<bool>(&payload, ENVELOPE_FRESH_CONTEXT) == Some(true)
        && let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned()
    {
        let (cmd_id, owner_item_id) = match serde_json::from_slice::<AgentOutboxPayload>(&payload) {
            Ok(AgentOutboxPayload::Steer {
                command_id,
                result_ref_bytes,
                ..
            }) => {
                let item_id = (!result_ref_bytes.is_empty())
                    .then(|| v1::Ref::decode(result_ref_bytes.as_slice()).ok())
                    .flatten()
                    .filter(|r| r.kind == "transcript" && !r.id.is_empty())
                    .map(|r| r.id);
                (command_id, item_id)
            }
            _ => (tx.next_id("clear"), None),
        };
        delivery::apply_fresh_context_in_tx(tx, &agent, &cmd_id)?;
        if let Some(item_id) = owner_item_id
            && let Some(mut owner_item) = tx
                .transcripts()
                .get(&item_id)
                .map_err(crate::transcript::unreadable)?
        {
            owner_item.ordinal = citations::next_ordinal(tx, &agent.thread_id)?;
            bump(&mut owner_item.r#ref);
            tx.put(owner_item);
        }
    }
    set_agent_state(tx, agent_id, AgentState::Running)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(SafeRestartBegin::Begun(next))
}

/// The generation a SafeRestart Steer started, from its own outbox row.
/// Stamps the claim whose delivery `reserve_delivery` just reserved, in that tx.
pub(crate) fn stamp_delivery_reserved(
    tx: &mut Tx,
    intent_key: &str,
    claim_generation: u64,
) -> Result<(), crate::error::Rejection> {
    let payload: Vec<u8> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            params![intent_key],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let stamped = with_envelope(&payload, ENVELOPE_RESERVED, &claim_generation)?;
    tx.sql
        .execute(
            "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1",
            params![intent_key, stamped],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(())
}

/// A claimed Send provably never reached a runtime only when its current claim was minted with pre-reservation
/// evidence, never had its delivery reserved, and no durable attempt names it; unmarked or undecodable claims stay uncertain.
#[doc(hidden)]
pub fn send_never_reserved(tx: &Tx, intent_key: &str) -> Result<bool, crate::error::Rejection> {
    let row: Option<(Vec<u8>, i64, String)> = tx
        .sql
        .query_row(
            "SELECT payload, claim_generation, target_id FROM outbox
             WHERE intent_key = ?1 AND kind = ?2 AND state = 'claimed' AND target_kind = 'agents'",
            params![intent_key, OUTBOX_KIND_SEND],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let Some((payload, generation, agent_id)) = row else {
        return Ok(false);
    };
    let generation = generation.max(0) as u64;
    if envelope::<u64>(&payload, ENVELOPE_PRE_RESERVATION) != Some(generation)
        || envelope::<u64>(&payload, ENVELOPE_RESERVED) == Some(generation)
    {
        return Ok(false);
    }
    let attempt_open = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .and_then(|meta| meta.active_attempt.as_ref())
        .is_some_and(|attempt| attempt.intent_key == intent_key);
    Ok(!attempt_open)
}

#[doc(hidden)]
pub fn safe_restart_owner(
    tx: &Tx,
    intent_key: &str,
) -> Result<Option<u64>, crate::error::Rejection> {
    let payload: Option<Vec<u8>> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            params![intent_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(payload.and_then(|payload| envelope::<u64>(&payload, ENVELOPE_SAFE_RESTART)))
}

/// A begun SafeRestart that proved it never ran: its own turn ends for `reason`, so the agent is not left Running nothing.
pub(super) fn end_unexecuted_safe_restart(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
    reason: &str,
) -> Result<(), crate::error::Rejection> {
    let Some(generation) = safe_restart_owner(tx, intent_key)? else {
        return Ok(());
    };
    let Some(meta) = tx.internal_ref().agents.get(agent_id).cloned() else {
        return Ok(());
    };
    if meta.turn_generation != generation || meta.turn_settled || meta.active_attempt.is_some() {
        return Ok(());
    }
    let pin_generation = tx
        .get::<v1::Pin>(agent_id)
        .map(|pin| pin.generation)
        .unwrap_or_default();
    let turn = TurnAttempt {
        intent_key: intent_key.to_owned(),
        turn_id: meta.turn_id,
        turn_generation: generation,
    };
    match settle_interrupted_turn(tx, agent_id, &turn, pin_generation, reason) {
        Ok(()) => Ok(()),
        Err(rejection)
            if [IssueCode::StaleTurn, IssueCode::OwnershipUncertain]
                .iter()
                .any(|code| rejection.issue().code == Some(*code as i32)) =>
        {
            tracing::warn!(%agent_id, %intent_key, ?rejection, "an unexecuted safe restart left its turn open");
            Ok(())
        }
        Err(rejection) => Err(rejection),
    }
}
