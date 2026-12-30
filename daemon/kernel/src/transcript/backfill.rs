//! Migration 0020's move of transcript rows out of `entities`, inside the migration's own transaction.

use std::path::Path;
use std::time::Instant;

use rusqlite::{Transaction, params};

use super::{corrupt, decode, write};
use crate::error::DaemonError;
use crate::state::ref_id;

/// Bytes free to this process on the filesystem holding a path.
pub(crate) type FreeBytes<'a> = &'a dyn Fn(&Path) -> Result<u64, DaemonError>;

const BATCH_ROWS: i64 = 512;

/// `secure_delete` zeroes every old page, so the WAL holds both copies before the file grows by the new one.
const COPIES: u64 = 4;
/// Index entries, references and page slack of one row, over the same copies.
const ROW_OVERHEAD: u64 = 1_024;
const FIXED_OVERHEAD: u64 = 16 << 20;

/// The next batch by id; `?1` is the last id moved.
const NEXT_BATCH: &str = "SELECT id, body, updated_cursor FROM entities
     WHERE kind = 'transcript' AND id > ?1 ORDER BY id LIMIT ?2";
const FIRST_BATCH: &str = "SELECT id, body, updated_cursor FROM entities
     WHERE kind = 'transcript' ORDER BY id LIMIT ?1";
const STORED: &str = "SELECT COUNT(*), COALESCE(SUM(octet_length(id) + octet_length(body)), 0)
     FROM entities WHERE kind = 'transcript'";
const MOVED: &str = "SELECT COUNT(*) FROM transcript_items";
const DELETE_STORED: &str = "DELETE FROM entities WHERE kind = 'transcript'";

/// Any error leaves the transaction to its caller, which drops it and keeps the 0019 database.
pub(crate) fn run(tx: &Transaction<'_>, free_bytes: FreeBytes<'_>) -> Result<(), DaemonError> {
    let (stored, bytes): (i64, i64) =
        tx.query_row(STORED, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
    if stored == 0 {
        return Ok(());
    }
    let started = Instant::now();
    let needed = needed_bytes(stored as u64, bytes as u64);
    check_space(tx, stored, needed, free_bytes)?;
    tracing::info!(
        rows = stored,
        bytes,
        "moving transcript rows into their own table"
    );
    let copied = copy(tx)?;
    let moved: i64 = tx.query_row(MOVED, [], |row| row.get(0))?;
    let deleted = tx.execute(DELETE_STORED, [])? as i64;
    if [copied, moved, deleted] != [stored; 3] {
        return Err(DaemonError::Corrupt(format!(
            "transcript migration: {stored} rows stored, {copied} copied, {moved} in the new table, {deleted} deleted"
        )));
    }
    tracing::info!(rows = moved, elapsed_ms = %started.elapsed().as_millis(), "moved transcript rows");
    Ok(())
}

pub(crate) fn needed_bytes(rows: u64, bytes: u64) -> u64 {
    bytes
        .saturating_mul(COPIES)
        .saturating_add(rows.saturating_mul(ROW_OVERHEAD))
        .saturating_add(FIXED_OVERHEAD)
}

fn check_space(
    tx: &Transaction<'_>,
    rows: i64,
    needed: u64,
    free_bytes: FreeBytes<'_>,
) -> Result<(), DaemonError> {
    let Some(path) = tx.path() else {
        tracing::warn!("the state database path is not UTF-8; its free space is unchecked");
        return Ok(());
    };
    // An in-memory database has an empty path and no filesystem.
    let Some(dir) = Path::new(path).parent() else {
        return Ok(());
    };
    let available = match free_bytes(dir) {
        Ok(available) => available,
        Err(DaemonError::Unsupported(reason)) => {
            tracing::warn!(%reason, needed, "free space is unknown here; migrating transcript rows unchecked");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if available < needed {
        return Err(DaemonError::Invalid(format!(
            "migrating {rows} transcript rows needs {needed} free bytes in {}, {available} available; the database is unchanged",
            dir.display()
        )));
    }
    Ok(())
}

fn copy(tx: &Transaction<'_>) -> Result<i64, DaemonError> {
    let mut copied = 0;
    let mut last: Option<String> = None;
    loop {
        let batch = batch(tx, last.as_deref())?;
        for (id, body, updated_cursor) in &batch {
            let item = decode(body).map_err(|error| corrupt(id, error))?;
            let named = ref_id(&item.r#ref);
            if named != *id {
                return Err(corrupt(id, format!("its body names {named:?}")));
            }
            write::insert(tx, id, &item, body, *updated_cursor, None)?;
        }
        copied += batch.len() as i64;
        let Some((id, ..)) = batch.into_iter().next_back() else {
            return Ok(copied);
        };
        last = Some(id);
    }
}

type StoredRow = (String, Vec<u8>, i64);

fn batch(tx: &Transaction<'_>, last: Option<&str>) -> Result<Vec<StoredRow>, DaemonError> {
    let mut stmt = tx.prepare_cached(last.map_or(FIRST_BATCH, |_| NEXT_BATCH))?;
    let mut rows = match last {
        None => stmt.query([BATCH_ROWS])?,
        Some(last) => stmt.query(params![last, BATCH_ROWS])?,
    };
    let mut batch = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let body = row.get_ref(1)?.as_blob();
        let body = body.map_err(|error| corrupt(&id, error))?.to_vec();
        batch.push((id, body, row.get(2)?));
    }
    Ok(batch)
}

#[cfg(test)]
mod tests;
