use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use crate::error::{issue, not_found};
use crate::storage::Tx;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    Settled,
    Duplicate,
    /// Recorded against an archived node: no reopen, no new effect, no wake.
    ArchivedObservation {
        conflicting: bool,
    },
    AlreadyObserved,
}

fn is_archived(
    sql: &rusqlite::Connection,
    mission_id: &str,
    node_id: &str,
) -> Result<bool, crate::error::Rejection> {
    sql.query_row(
        "SELECT 1 FROM archived_plan_nodes WHERE mission_id = ?1 AND node_id = ?2",
        params![mission_id, node_id],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
    .map_err(|_| issue(IssueCode::Unsupported))
}

/// Settles by effect key and original node ID before any live-node validation.
#[doc(hidden)]
pub fn settle_effect(
    tx: &mut Tx,
    effect_key: &str,
    observation_id: &str,
    outcome: &str,
) -> Result<SettleOutcome, crate::error::Rejection> {
    let row: Option<(String, String, String, Option<String>)> = tx
        .sql
        .query_row(
            "SELECT mission_id, target_id, state, outcome FROM effect_ledger WHERE effect_key = ?1",
            params![effect_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let (mission_id, node_id, state, terminal) = row.ok_or_else(not_found)?;
    let seen: bool = tx
        .sql
        .query_row(
            "SELECT 1 FROM effect_observations WHERE effect_key = ?1 AND observation_id = ?2",
            params![effect_key, observation_id],
            |_| Ok(()),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?
        .is_some();
    if seen {
        return Ok(SettleOutcome::AlreadyObserved);
    }
    let archived = is_archived(tx.sql, &mission_id, &node_id)?;
    let conflicting = terminal.as_deref().is_some_and(|t| t != outcome);
    tx.sql
        .execute(
            "INSERT INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![effect_key, observation_id, outcome, archived, conflicting, tx.next_cursor as i64],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if archived {
        return Ok(SettleOutcome::ArchivedObservation { conflicting });
    }
    if state == "settled" {
        return Ok(SettleOutcome::Duplicate);
    }
    tx.sql
        .execute(
            "UPDATE effect_ledger SET state = 'settled', outcome = ?2, settled_observation_id = ?3, settled_cursor = ?4 WHERE effect_key = ?1",
            params![effect_key, outcome, observation_id, tx.next_cursor as i64],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1",
            params![effect_key],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(SettleOutcome::Settled)
}
