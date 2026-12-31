//! The two hard caps of `tool_outputs`, and what is removed to stay below them.

use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rusqlite::Connection;

use crate::error::DaemonError;

/// Equal to the `CHECK`s of `tool_output_totals`; only tests use smaller ones.
pub(super) struct Caps {
    pub body_bytes: i64,
    /// How much is free once bodies had to be removed, so that not every insert removes some.
    pub body_room: i64,
    pub rows: i64,
}

pub(super) const CAPS: Caps = Caps {
    body_bytes: 512 * 1024 * 1024,
    body_room: 1024 * 1024,
    rows: 200_000,
};

const BODIES_PER_INSERT: i64 = 256;
const ROWS_PER_CALL: i64 = 64;
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// Lives as long as the writer's connection, and rolls back with the recount it stands for.
const IS_COUNTED: &str =
    "SELECT EXISTS (SELECT 1 FROM temp.sqlite_master WHERE name = 'tool_outputs_counted')";
const MARK_COUNTED: &str = "CREATE TEMP TABLE tool_outputs_counted (id INTEGER PRIMARY KEY)";
const RECOUNT: &str = "UPDATE tool_output_totals SET (body_bytes, row_count) =
    (SELECT COALESCE(SUM(LENGTH(body)), 0), COUNT(*) FROM tool_outputs) WHERE id = 1";

const TOTALS: &str = "SELECT body_bytes, row_count FROM tool_output_totals WHERE id = 1";
const SAVE_TOTALS: &str =
    "UPDATE tool_output_totals SET body_bytes = ?1, row_count = ?2 WHERE id = 1";

pub(super) const OLDEST_BODIES: &str = "SELECT rowid, ended, LENGTH(body)
    FROM tool_outputs INDEXED BY tool_outputs_body_idx
    WHERE body IS NOT NULL ORDER BY ended DESC, created_at_ms, rowid LIMIT ?1";
const DROP_ROW: &str = "DELETE FROM tool_outputs WHERE rowid = ?1";
const DROP_BODY: &str = "UPDATE tool_outputs SET body = NULL WHERE rowid = ?1";
pub(super) const DROP_OLDEST_ROWS: &str = "DELETE FROM tool_outputs WHERE rowid IN (
      SELECT rowid FROM tool_outputs INDEXED BY tool_outputs_row_idx
      WHERE state <> 'open' ORDER BY ended DESC, created_at_ms, rowid LIMIT ?1)
    RETURNING LENGTH(body)";

struct Totals {
    body_bytes: i64,
    rows: i64,
}

impl Totals {
    /// The stored totals, recounted first if this connection has not done so yet.
    fn load(sql: &Connection) -> Result<Self, DaemonError> {
        let counted: bool = sql
            .prepare_cached(IS_COUNTED)?
            .query_row([], |row| row.get(0))?;
        if !counted {
            sql.execute(RECOUNT, [])?;
            sql.execute_batch(MARK_COUNTED)?;
        }
        let totals = sql.prepare_cached(TOTALS)?.query_row([], |row| {
            Ok(Self {
                body_bytes: row.get(0)?,
                rows: row.get(1)?,
            })
        })?;
        Ok(totals)
    }

    fn save(&self, sql: &Connection) -> Result<(), DaemonError> {
        sql.prepare_cached(SAVE_TOTALS)?
            .execute([self.body_bytes, self.rows])?;
        Ok(())
    }
}

/// Counts one more row, removing the oldest finished ones if the table is full; `false` when every row is open.
pub(super) fn admit_row(sql: &Connection, caps: &Caps) -> Result<bool, DaemonError> {
    let mut totals = Totals::load(sql)?;
    if totals.rows >= caps.rows {
        drop_oldest_rows(sql, &mut totals)?;
    }
    let admitted = totals.rows < caps.rows;
    totals.rows += i64::from(admitted);
    totals.save(sql)?;
    Ok(admitted)
}

/// Counts a body of `len` bytes, removing the oldest ones if it does not fit; `false` when it still does not.
pub(super) fn admit_body(sql: &Connection, caps: &Caps, len: usize) -> Result<bool, DaemonError> {
    let len = len as i64;
    let mut totals = Totals::load(sql)?;
    if totals.body_bytes + len > caps.body_bytes {
        let kept = caps.body_bytes - caps.body_room.max(len);
        drop_oldest_bodies(sql, &mut totals, kept)?;
    }
    let admitted = totals.body_bytes + len <= caps.body_bytes;
    totals.body_bytes += if admitted { len } else { 0 };
    totals.save(sql)?;
    Ok(admitted)
}

fn drop_oldest_rows(sql: &Connection, totals: &mut Totals) -> Result<(), DaemonError> {
    let dropped: Vec<Option<i64>> = sql
        .prepare_cached(DROP_OLDEST_ROWS)?
        .query_map([ROWS_PER_CALL], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let bodies = dropped.iter().flatten();
    let removed = Removed {
        rows: dropped.len() as i64,
        bodies: bodies.clone().count() as i64,
        bytes: bodies.sum(),
    };
    totals.rows -= removed.rows;
    totals.body_bytes -= removed.bytes;
    report(removed);
    Ok(())
}

/// Removes the oldest bodies until at most `kept` bytes are left; the row of a running attempt stays, so its late results are recognized.
fn drop_oldest_bodies(sql: &Connection, totals: &mut Totals, kept: i64) -> Result<(), DaemonError> {
    let mut oldest = sql.prepare_cached(OLDEST_BODIES)?;
    let mut rows = oldest.query([BODIES_PER_INSERT])?;
    let (mut left, mut chosen) = (totals.body_bytes, Vec::new());
    while left > kept
        && let Some(row) = rows.next()?
    {
        let (id, ended, bytes): (i64, bool, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        left -= bytes;
        chosen.push((id, ended));
    }
    drop(rows);
    let mut removed = Removed {
        rows: 0,
        bodies: chosen.len() as i64,
        bytes: totals.body_bytes - left,
    };
    for (id, ended) in chosen {
        let statement = if ended { DROP_ROW } else { DROP_BODY };
        sql.prepare_cached(statement)?.execute([id])?;
        removed.rows += i64::from(ended);
    }
    totals.rows -= removed.rows;
    totals.body_bytes = left;
    report(removed);
    Ok(())
}

#[derive(Default)]
struct Removed {
    rows: i64,
    bodies: i64,
    bytes: i64,
}

struct Report {
    last: Option<Instant>,
    since: Removed,
}

static REPORT: Mutex<Report> = Mutex::new(Report {
    last: None,
    since: Removed {
        rows: 0,
        bodies: 0,
        bytes: 0,
    },
});

/// Logs what was removed since the last report, at most once a minute.
fn report(removed: Removed) {
    if removed.rows == 0 && removed.bodies == 0 {
        return;
    }
    let mut report = REPORT.lock();
    report.since.rows += removed.rows;
    report.since.bodies += removed.bodies;
    report.since.bytes += removed.bytes;
    if report
        .last
        .is_some_and(|last| last.elapsed() < REPORT_EVERY)
    {
        return;
    }
    report.last = Some(Instant::now());
    let since = std::mem::take(&mut report.since);
    tracing::warn!(
        code = "tool_outputs_pruned",
        rows = since.rows,
        bodies = since.bodies,
        bytes = since.bytes,
        "the oldest tool outputs were removed to save space"
    );
}
