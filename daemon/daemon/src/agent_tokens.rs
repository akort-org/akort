use akort_proto::v1;
use rusqlite::params;

use crate::error::Rejection;
use crate::storage::Tx;

/// Revokes every bearer minted for `agent_id` inside the caller's write transaction.
pub fn revoke_agent_tokens_in_tx(tx: &mut Tx, agent_id: &str) -> Result<u64, Rejection> {
    let changed = tx
        .sql
        .execute(
            "UPDATE agent_tokens SET revoked = 1 WHERE agent_id = ?1 AND revoked = 0",
            params![agent_id],
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    Ok(changed as u64)
}

/// Revokes `token_id` inside the caller's write transaction; true when it was live.
pub fn revoke_token_in_tx(tx: &mut Tx, token_id: &str) -> Result<bool, Rejection> {
    let changed = tx
        .sql
        .execute(
            "UPDATE agent_tokens SET revoked = 1 WHERE token_id = ?1 AND revoked = 0",
            params![token_id],
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    Ok(changed > 0)
}

/// Highest pin generation ever issued to `agent_id`: the live pin, any minted bearer, the persisted mark and, while the mark is
/// uninitialised, durable history (route events, handoff packets). The only reader every mark writer goes through.
pub fn pin_floor(tx: &Tx, agent_id: &str) -> Result<u64, Rejection> {
    let minted: i64 = tx
        .sql
        .query_row(
            "SELECT COALESCE(MAX(pin_generation), 0) FROM agent_tokens WHERE agent_id = ?1",
            params![agent_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    let live = tx.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation);
    let marked = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map_or(0, |meta| meta.pin_high_water);
    let minted =
        u64::try_from(minted).map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    let history = match marked {
        0 => issued_history_floor(tx, agent_id)?,
        _ => 0,
    };
    Ok(live.max(minted).max(marked).max(history))
}

/// The only writer of `pin_high_water`: records `generation` as issued on top of the full `pin_floor`, so initialising the
/// mark can never skip history. A missing agent record has no durable home for it.
pub(crate) fn record_issued_pin(
    tx: &mut Tx,
    agent_id: &str,
    generation: u64,
) -> Result<(), Rejection> {
    let mark = pin_floor(tx, agent_id)?.max(generation);
    if let Some(meta) = tx.internal().agents.get_mut(agent_id)
        && meta.pin_high_water < mark
    {
        meta.pin_high_water = mark;
    }
    Ok(())
}

/// The highest generation durable history shows issued to an agent that carries no mark yet: route events and handoff packets.
fn issued_history_floor(tx: &Tx, agent_id: &str) -> Result<u64, Rejection> {
    let routed = tx
        .rows::<v1::RouteEvent>()
        .values()
        .filter(|event| event.agent_id == agent_id)
        .map(|event| event.pin_generation)
        .max()
        .unwrap_or(0);
    let Some(thread_id) = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.thread_id.as_str())
        .filter(|thread_id| !thread_id.is_empty())
    else {
        return Ok(routed);
    };
    let packeted: i64 = tx
        .sql
        .query_row(
            "SELECT COALESCE(MAX(to_generation), 0) FROM handoff_packets WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    Ok(routed.max(u64::try_from(packeted).unwrap_or(0)))
}

/// Generation for a pin about to be installed: strictly above every one issued before, and recorded as issued in this tx.
pub fn next_pin_generation(tx: &mut Tx, agent_id: &str, proposed: u64) -> Result<u64, Rejection> {
    let generation = proposed.max(pin_floor(tx, agent_id)? + 1);
    record_issued_pin(tx, agent_id, generation)?;
    Ok(generation)
}
