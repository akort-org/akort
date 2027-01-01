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

/// The newest pin generation a bearer of `agent_id` was minted for; 0 when none ever was.
fn newest_bearer_pin(tx: &Tx, agent_id: &str) -> Result<u64, Rejection> {
    let minted: i64 = tx
        .sql
        .query_row(
            "SELECT COALESCE(MAX(pin_generation), 0) FROM agent_tokens WHERE agent_id = ?1",
            params![agent_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    u64::try_from(minted).map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
}

/// Whether the live pin is newer than every bearer of `agent_id`: no session of it holds one this daemon still accepts.
pub fn bearers_outdated(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    let minted = newest_bearer_pin(tx, agent_id)?;
    let live = tx.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation);
    Ok(minted != 0 && minted < live)
}

/// Highest pin generation ever issued to `agent_id`: the live pin, any minted bearer or the persisted mark. The only reader
/// every mark writer goes through.
pub fn pin_floor(tx: &Tx, agent_id: &str) -> Result<u64, Rejection> {
    let minted = newest_bearer_pin(tx, agent_id)?;
    let live = tx.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation);
    let marked = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map_or(0, |meta| meta.pin_high_water);
    Ok(live.max(minted).max(marked))
}

/// The only writer of `pin_high_water`: records `generation` as issued on top of the full `pin_floor`, so the mark never drops
/// below an issued generation. A missing agent record has no durable home for it.
#[doc(hidden)]
pub fn record_issued_pin(tx: &mut Tx, agent_id: &str, generation: u64) -> Result<(), Rejection> {
    let mark = pin_floor(tx, agent_id)?.max(generation);
    if let Some(meta) = tx.internal().agents.get_mut(agent_id)
        && meta.pin_high_water < mark
    {
        meta.pin_high_water = mark;
    }
    Ok(())
}

/// Generation for a pin about to be installed: strictly above every one issued before, and recorded as issued in this tx.
pub fn next_pin_generation(tx: &mut Tx, agent_id: &str, proposed: u64) -> Result<u64, Rejection> {
    let generation = proposed.max(pin_floor(tx, agent_id)? + 1);
    record_issued_pin(tx, agent_id, generation)?;
    Ok(generation)
}
