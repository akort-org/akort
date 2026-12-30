//! How many bytes `event_log` holds, kept as one running total so retention never sums the log.

use rusqlite::{Connection, params};

use crate::error::DaemonError;

/// One event's share of `event_log_usage.logged_bytes`, over its row as stored, after compression; [`logged_bytes`] is the same sum before the insert.
pub(super) const LOGGED_BYTES: &str = "octet_length(body) + COALESCE(octet_length(scope), 0)";

/// `body` as stored, after compression.
pub(super) fn logged_bytes(body: &[u8], scope: &[u8]) -> i64 {
    (body.len() + scope.len()) as i64
}

/// Migration 0020: totals the events already logged and dates them all to `migrated_at_ms`, rewriting none.
pub(super) fn start(conn: &Connection, migrated_at_ms: i64) -> Result<(), DaemonError> {
    conn.execute(
        &format!(
            "INSERT INTO event_log_usage (singleton, logged_bytes, legacy_committed_at_ms)
             SELECT 1, COALESCE(SUM({LOGGED_BYTES}), 0), ?1 FROM event_log"
        ),
        params![migrated_at_ms],
    )?;
    Ok(())
}

/// `(logged_bytes, legacy_committed_at_ms)`.
pub(super) fn read(conn: &Connection) -> Result<(i64, i64), DaemonError> {
    let read =
        "SELECT logged_bytes, legacy_committed_at_ms FROM event_log_usage WHERE singleton = 1";
    Ok(conn
        .prepare_cached(read)?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?)
}

/// Adds a flush's bytes, or takes a prune's away as a negative count.
pub(super) fn add(conn: &Connection, bytes: i64) -> Result<(), DaemonError> {
    let changed = conn
        .prepare_cached(
            "UPDATE event_log_usage SET logged_bytes = logged_bytes + ?1 WHERE singleton = 1",
        )?
        .execute([bytes])?;
    if changed != 1 {
        return Err(DaemonError::Corrupt("event_log_usage has no row".into()));
    }
    Ok(())
}
