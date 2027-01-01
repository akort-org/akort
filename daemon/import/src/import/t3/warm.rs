// SPDX-License-Identifier: AGPL-3.0-only
//! Parallel reads that bring the largest tables of a cold database into the system's file cache.

#[cfg(test)]
mod tests;

use std::ffi::c_int;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode};

use super::schema::Schema;
use super::sqlite::{OpenedSqlite, Twin};
use super::threads::sql::json_text;

const SUBAGENTS: &str = "orchestration_v2_projection_subagents";
const PROVIDER_THREADS: &str = "orchestration_v2_projection_provider_threads";
const PROVIDER_SESSIONS: &str = "orchestration_v2_projection_provider_sessions";
/// Virtual machine steps between two looks at the clock.
const TICK: c_int = 1_000;

#[derive(Debug, Clone, Copy)]
struct Limits {
    /// A table whose row numbers span less than this is left alone.
    min_span: u64,
    /// Row numbers per range; more in a table with large gaps.
    range: u64,
    /// Per table, like the caps of the reads that follow.
    rows: usize,
    threads: usize,
    time: Duration,
}

impl Limits {
    const DEFAULT: Self = Self {
        min_span: 2_000,
        range: 500,
        rows: 200_000,
        threads: 16,
        time: Duration::from_secs(10),
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Failure {
    reason: &'static str,
    /// The extended SQLite error code.
    code: Option<c_int>,
}

impl Failure {
    const DEADLINE: Self = Self::new("umcode_warm_deadline");

    const fn new(reason: &'static str) -> Self {
        Self { reason, code: None }
    }

    fn sql(reason: &'static str, err: &rusqlite::Error) -> Self {
        if err.sqlite_error_code() == Some(ErrorCode::OperationInterrupted) {
            return Self::DEADLINE;
        }
        Self {
            reason,
            code: err.sqlite_extended_error_code(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Warmed {
    rows: usize,
    threads: usize,
    /// The first one; the other threads still finish their work.
    failure: Option<Failure>,
}

struct Table {
    name: &'static str,
    sql: String,
    rows: AtomicUsize,
}

struct Range<'t> {
    table: &'t Table,
    first: i64,
    last: i64,
}

/// Reads the large tables once and discards the rows; `main` is the open read transaction.
pub(super) fn warm(opened: &OpenedSqlite, main: &Connection, schema: &Schema) {
    #[cfg(not(test))]
    let limits = Limits::DEFAULT;
    #[cfg(test)]
    let limits = tests::limits();
    let Some(twin) = opened.twin() else {
        tracing::debug!(reason = "umcode_warm_private_copy");
        return;
    };
    let started = Instant::now();
    let warmed = run(&twin, main, schema, limits);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let Warmed { rows, threads, .. } = warmed;
    if let Some(Failure { reason, code }) = warmed.failure {
        tracing::warn!(reason, ?code, rows, threads, elapsed_ms);
    } else if threads > 0 {
        tracing::debug!(rows, threads, elapsed_ms, "warmed the Umcode database");
    }
}

fn run(twin: &Twin<'_>, main: &Connection, schema: &Schema, limits: Limits) -> Warmed {
    let deadline = Instant::now() + limits.time;
    let tables = tables(schema);
    let mut failure = None;
    let mut ranges = Vec::new();
    for table in &tables {
        match split(main, table, limits) {
            Ok(found) => ranges.extend(found),
            Err(err) => {
                failure = failure.or(Some(Failure::sql("umcode_warm_span_failed", &err)));
            }
        }
    }
    let next = AtomicUsize::new(0);
    let work = || read_ranges(twin, &ranges, &next, limits.rows, deadline).err();
    let threads = thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..limits.threads.min(ranges.len()) {
            let worker = thread::Builder::new().name("umcode-warm".to_owned());
            match worker.spawn_scoped(scope, work) {
                Ok(worker) => workers.push(worker),
                Err(_) => {
                    failure = failure.or(Some(Failure::new("umcode_warm_thread_failed")));
                    break;
                }
            }
        }
        let started = workers.len();
        for worker in workers {
            let panicked = |_| Some(Failure::new("umcode_warm_panicked"));
            let failed = worker.join().unwrap_or_else(panicked);
            failure = failure.or(failed);
        }
        started
    });
    let read = |table: &Table| table.rows.load(Ordering::Relaxed).min(limits.rows);
    Warmed {
        rows: tables.iter().map(read).sum(),
        threads,
        failure,
    }
}

/// The tables this source has, each with a select of what the family and ownership reads need.
fn tables(schema: &Schema) -> Vec<Table> {
    let links = ["thread_id", "child_thread_id", "subagent_id", "started_at"];
    let links = links.into_iter().filter(|name| schema.has(SUBAGENTS, name));
    let links = links.map(|name| format!("\"{name}\"")).collect();
    // Only a use of the whole JSON reads its overflow pages; its length is in the row header.
    let payload = |table: &str| -> Vec<String> {
        let json = schema.has(table, "payload_json");
        let json = json.then(|| schema.text(table, "payload_json"));
        json.map(|json| json_text(&json, "$.nativeSessionId"))
            .into_iter()
            .collect()
    };
    let columns: [(_, Vec<String>); 3] = [
        (SUBAGENTS, links),
        (PROVIDER_THREADS, payload(PROVIDER_THREADS)),
        (PROVIDER_SESSIONS, payload(PROVIDER_SESSIONS)),
    ];
    columns
        .into_iter()
        .filter(|(_, columns)| !columns.is_empty())
        .map(|(name, columns)| Table {
            name,
            sql: format!(
                "SELECT {} FROM \"{name}\" WHERE rowid BETWEEN ?1 AND ?2",
                columns.join(", ")
            ),
            rows: AtomicUsize::new(0),
        })
        .collect()
}

/// Splits the row numbers of a table; their count is bounded however far apart the rows are.
fn split<'t>(
    main: &Connection,
    table: &'t Table,
    limits: Limits,
) -> rusqlite::Result<Vec<Range<'t>>> {
    let name = table.name;
    // Two statements, because SQLite scans the table for a minimum and a maximum in one.
    let ends =
        format!("SELECT (SELECT min(rowid) FROM \"{name}\"), (SELECT max(rowid) FROM \"{name}\")");
    let ends = main.query_row(&ends, [], |row| {
        let (first, end): (Option<i64>, Option<i64>) = (row.get(0)?, row.get(1)?);
        Ok(first.zip(end))
    })?;
    let Some((mut first, end)) = ends else {
        return Ok(Vec::new());
    };
    let span = end.abs_diff(first).saturating_add(1);
    if span < limits.min_span {
        return Ok(Vec::new());
    }
    let rows = u64::try_from(limits.rows).unwrap_or(u64::MAX);
    let most = (rows / limits.range).max(1);
    let step = limits.range.max(span.div_ceil(most));
    let mut ranges = Vec::new();
    loop {
        let last = first.saturating_add_unsigned(step - 1).min(end);
        ranges.push(Range { table, first, last });
        if last == end {
            return Ok(ranges);
        }
        first = last + 1;
    }
}

/// The body of one thread: takes ranges until none is left.
fn read_ranges(
    twin: &Twin<'_>,
    ranges: &[Range<'_>],
    next: &AtomicUsize,
    cap: usize,
    deadline: Instant,
) -> Result<(), Failure> {
    let is_late = move || Instant::now() >= deadline;
    if is_late() {
        return Err(Failure::DEADLINE);
    }
    let open_failed = |_| Failure::new("umcode_warm_open_failed");
    let mut conn = twin.connect().map_err(open_failed)?;
    let read_failed = |err: rusqlite::Error| Failure::sql("umcode_warm_read_failed", &err);
    conn.progress_handler(TICK, Some(is_late))
        .map_err(read_failed)?;
    while let Some(range) = ranges.get(next.fetch_add(1, Ordering::Relaxed)) {
        if is_late() {
            return Err(Failure::DEADLINE);
        }
        read_range(&conn, range, cap).map_err(read_failed)?;
    }
    Ok(())
}

fn read_range(conn: &Connection, range: &Range<'_>, cap: usize) -> rusqlite::Result<()> {
    let read = &range.table.rows;
    if read.load(Ordering::Relaxed) >= cap {
        return Ok(());
    }
    let mut stmt = conn.prepare_cached(&range.table.sql)?;
    let mut rows = stmt.query([range.first, range.last])?;
    // A step computes every column, so the values need not be fetched.
    while rows.next()?.is_some() {
        if read.fetch_add(1, Ordering::Relaxed) >= cap {
            break;
        }
    }
    Ok(())
}
