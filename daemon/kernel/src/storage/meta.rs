//! Ledger metadata, WAL truncation and schema version.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::error::DaemonError;

#[doc(hidden)]
pub fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(DaemonError::from)
}

#[doc(hidden)]
pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Folds the whole WAL into the main file and truncates it, failing unless every frame was checkpointed.
pub(super) fn checkpoint_truncate(conn: &Connection) -> Result<(), DaemonError> {
    let (busy, log, checkpointed): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if !wal_truncated(busy, log, checkpointed) {
        return Err(DaemonError::Invalid(format!(
            "wal_checkpoint(TRUNCATE) incomplete (busy={busy}, log={log}, checkpointed={checkpointed})"
        )));
    }
    Ok(())
}

/// A TRUNCATE checkpoint only succeeded when nothing blocked it and the WAL it reports is empty.
pub(super) fn wal_truncated(busy: i64, log: i64, checkpointed: i64) -> bool {
    busy == 0 && log == 0 && checkpointed == 0
}

/// The highest applied migration in the database at `db_path`, or 0 when it has no `schema_migrations` table.
pub fn schema_version(db_path: &Path) -> Result<u32, DaemonError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    schema_version_conn(&conn)
}

#[doc(hidden)]
pub fn schema_version_conn(conn: &Connection) -> Result<u32, DaemonError> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;
    u32::try_from(version)
        .map_err(|_| DaemonError::Invalid(format!("schema version {version} is out of range")))
}
