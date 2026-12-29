//! Deletes the oldest logged events, one bounded transaction per call.

use rusqlite::{Connection, TransactionBehavior, params};

use super::event_usage::{self, LOGGED_BYTES};
use super::events::LogBounds;
use super::log_bounds;
use super::writer::Writer;
use crate::error::DaemonError;

/// What the log may keep, and how much one transaction may delete; bytes are as stored, after compression.
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
pub struct PruneLimits {
    pub max_age_ms: i64,
    pub max_logged_bytes: i64,
    pub batch_rows: u64,
    pub batch_bytes: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct Removed {
    pub rows: u64,
    pub bytes: i64,
}

impl Removed {
    #[doc(hidden)]
    pub fn add(&mut self, other: Removed) {
        self.rows += other.rows;
        self.bytes += other.bytes;
    }
}

/// One committed batch; an event both too old and over the cap counts as aged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct PrunedBatch {
    pub aged: Removed,
    pub oversize: Removed,
    pub pruned_through: u64,
    /// Bytes still logged.
    pub logged_bytes: i64,
    /// The next event is due too, but did not fit this batch.
    pub more: bool,
}

const DELETE: &str = "DELETE FROM event_log
     WHERE environment_id = ?1 AND stream_epoch = ?2 AND cursor <= ?3";
const RAISE_FLOOR: &str =
    "INSERT INTO event_log_floor (environment_id, stream_epoch, pruned_through)
     VALUES (?1, ?2, ?3)
     ON CONFLICT (environment_id, stream_epoch)
     DO UPDATE SET pruned_through = MAX(pruned_through, excluded.pruned_through)";

impl Writer {
    /// Deletes one batch of the oldest events past a limit; the projection stays unlocked, as neither its rows nor the head change.
    #[doc(hidden)]
    pub fn prune_events(
        &mut self,
        limits: &PruneLimits,
        now_ms: i64,
    ) -> Result<PrunedBatch, DaemonError> {
        let sql = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let bounds = log_bounds(&sql, &self.env, &self.epoch)?;
        let batch = due(&sql, &self.env, &self.epoch, limits, now_ms, bounds)?;
        let rows = batch.aged.rows + batch.oversize.rows;
        if rows == 0 {
            return Ok(batch);
        }
        let through = batch.pruned_through as i64;
        let deleted = sql
            .prepare_cached(DELETE)?
            .execute(params![self.env, self.epoch, through])?;
        if deleted as u64 != rows {
            return Err(DaemonError::Corrupt(format!(
                "pruning the event log through {through} counted {rows} events but deleted {deleted}"
            )));
        }
        sql.prepare_cached(RAISE_FLOOR)?
            .execute(params![self.env, self.epoch, through])?;
        event_usage::add(&sql, -(batch.aged.bytes + batch.oversize.bytes))?;
        sql.commit()?;
        Ok(batch)
    }
}

/// The batch to delete: every event up to its `pruned_through`.
fn due(
    sql: &Connection,
    env: &str,
    epoch: &str,
    limits: &PruneLimits,
    now_ms: i64,
    bounds: LogBounds,
) -> Result<PrunedBatch, DaemonError> {
    let (logged_bytes, legacy_ms) = event_usage::read(sql)?;
    let mut batch = PrunedBatch {
        pruned_through: bounds.pruned_through,
        logged_bytes,
        ..Default::default()
    };
    // Oldest first and never the newest event; stepping ends at the first event kept.
    let mut stmt = sql.prepare_cached(&format!(
        "SELECT cursor, {LOGGED_BYTES}, committed_at_ms FROM event_log
         WHERE environment_id = ?1 AND stream_epoch = ?2 AND cursor < ?3 ORDER BY cursor"
    ))?;
    let mut events = stmt.query(params![env, epoch, bounds.head as i64])?;
    while let Some(event) = events.next()? {
        let (cursor, bytes): (i64, i64) = (event.get(0)?, event.get(1)?);
        let committed_ms = event.get::<_, Option<i64>>(2)?.unwrap_or(legacy_ms);
        let aged = now_ms.saturating_sub(committed_ms) > limits.max_age_ms;
        if !aged && batch.logged_bytes <= limits.max_logged_bytes {
            break;
        }
        let taken = Removed {
            rows: batch.aged.rows + batch.oversize.rows,
            bytes: batch.aged.bytes + batch.oversize.bytes,
        };
        let full = taken.rows >= limits.batch_rows || taken.bytes + bytes > limits.batch_bytes;
        // An event larger than a whole batch goes alone, or nothing past it would ever be pruned.
        if taken.rows > 0 && full {
            batch.more = true;
            break;
        }
        let reason = if aged {
            &mut batch.aged
        } else {
            &mut batch.oversize
        };
        reason.add(Removed { rows: 1, bytes });
        batch.logged_bytes -= bytes;
        batch.pruned_through = cursor as u64;
    }
    Ok(batch)
}
