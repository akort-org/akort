// SPDX-License-Identifier: AGPL-3.0-only
//! The guarded reader: every statement on an Umcode thread table goes through it.
#![allow(dead_code)]

#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, ToSql};

use crate::error::{Rejection, invalid, unsupported};

const OUTLINE_MAX_ROWS: u64 = 100_000;
const OUTLINE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// A longer id skips its row; it is never cut or looked up.
pub(super) const MAX_ID_BYTES: usize = 512;
const THREAD_LISTS: [&str; 2] = ["orchestration_v2_projection_threads", "projection_threads"];

pub(super) struct Query<'a> {
    pub name: &'static str,
    pub sql: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadError {
    NoIndex(&'static str),
    Budget,
    Sql,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Indexed,
    ListsThreads,
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Metered,
    Content,
    ThreadList,
}

struct ReadBudget {
    max_rows: u64,
    max_bytes: u64,
    rows: Cell<u64>,
    bytes: Cell<u64>,
    exhausted: Cell<bool>,
}

/// Runs a statement only when its query plan is indexed, and warns about each one it refuses.
pub(super) struct Reader<'c> {
    conn: &'c Connection,
    shapes: RefCell<HashMap<String, Shape>>,
    reported: RefCell<HashSet<(&'static str, &'static str)>>,
    budget: ReadBudget,
}

impl<'c> Reader<'c> {
    pub(super) fn new(conn: &'c Connection) -> Self {
        Self::with_budget(conn, OUTLINE_MAX_ROWS, OUTLINE_MAX_BYTES)
    }

    fn with_budget(conn: &'c Connection, max_rows: u64, max_bytes: u64) -> Self {
        Self {
            conn,
            shapes: RefCell::default(),
            reported: RefCell::default(),
            budget: ReadBudget {
                max_rows,
                max_bytes,
                rows: Cell::new(0),
                bytes: Cell::new(0),
                exhausted: Cell::new(false),
            },
        }
    }
}

impl Reader<'_> {
    /// Indexed rows, charged to the outline budget of this reader.
    pub(super) fn rows<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReadError> {
        self.collect(&q, args, Access::Metered, map)
    }

    /// The first indexed row, charged to the outline budget of this reader.
    pub(super) fn one<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, ReadError> {
        self.first(&q, args, Access::Metered, map)
    }

    /// Like `rows`, outside the outline budget: messages, prompts and results only.
    pub(super) fn content_rows<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReadError> {
        self.collect(&q, args, Access::Content, map)
    }

    /// Like `one`, outside the outline budget: messages, prompts and results only.
    pub(super) fn content_one<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, ReadError> {
        self.first(&q, args, Access::Content, map)
    }

    /// The only entry that may scan, and only one of the two thread tables at the top level.
    pub(super) fn list_threads<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReadError> {
        self.collect(&q, args, Access::ThreadList, map)
    }

    fn collect<T>(
        &self,
        q: &Query<'_>,
        args: &[&dyn ToSql],
        access: Access,
        mut map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReadError> {
        let mut out = Vec::new();
        self.each(q, args, access, |row| {
            out.push(map(row)?);
            Ok(true)
        })?;
        Ok(out)
    }

    fn first<T>(
        &self,
        q: &Query<'_>,
        args: &[&dyn ToSql],
        access: Access,
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, ReadError> {
        let mut map = Some(map);
        let mut out = None;
        self.each(q, args, access, |row| {
            out = map.take().map(|map| map(row)).transpose()?;
            Ok(false)
        })?;
        Ok(out)
    }

    /// Feeds rows to `on_row` until it returns false.
    fn each(
        &self,
        q: &Query<'_>,
        args: &[&dyn ToSql],
        access: Access,
        mut on_row: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
    ) -> Result<(), ReadError> {
        if access == Access::Metered && self.budget.exhausted.get() {
            return Err(ReadError::Budget);
        }
        let failed = |err: rusqlite::Error| self.failed(q.name, &err);
        match self.shape(q.sql, args).map_err(failed)? {
            Shape::Indexed => {}
            Shape::ListsThreads if access == Access::ThreadList => {}
            Shape::ListsThreads | Shape::Refused => {
                if self.first_report("umcode_query_refused", q.name) {
                    tracing::warn!(reason = "umcode_query_refused", query = q.name);
                }
                return Err(ReadError::NoIndex(q.name));
            }
        }
        let mut stmt = self.conn.prepare_cached(q.sql).map_err(failed)?;
        let mut rows = stmt.query(args).map_err(failed)?;
        while let Some(row) = rows.next().map_err(failed)? {
            if access == Access::Metered {
                self.charge(text_bytes(row).map_err(failed)?)?;
            }
            if !on_row(row).map_err(failed)? {
                break;
            }
        }
        Ok(())
    }

    fn shape(&self, sql: &str, args: &[&dyn ToSql]) -> rusqlite::Result<Shape> {
        if let Some(shape) = self.shapes.borrow().get(sql) {
            return Ok(*shape);
        }
        let mut stmt = self.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let plan = stmt
            .query_map(args, |row| {
                Ok((
                    row.get::<_, i64>("parent")?,
                    row.get::<_, String>("detail")?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let shape = classify(&plan);
        self.shapes.borrow_mut().insert(sql.to_owned(), shape);
        Ok(shape)
    }

    fn charge(&self, bytes: u64) -> Result<(), ReadError> {
        let budget = &self.budget;
        budget.rows.set(budget.rows.get() + 1);
        budget.bytes.set(budget.bytes.get().saturating_add(bytes));
        if budget.rows.get() <= budget.max_rows && budget.bytes.get() <= budget.max_bytes {
            return Ok(());
        }
        budget.exhausted.set(true);
        tracing::warn!(
            reason = "umcode_read_budget",
            rows = budget.rows.get(),
            bytes = budget.bytes.get(),
            max_rows = budget.max_rows,
            max_bytes = budget.max_bytes
        );
        Err(ReadError::Budget)
    }

    fn failed(&self, query: &'static str, err: &rusqlite::Error) -> ReadError {
        if self.first_report("umcode_query_failed", query) {
            tracing::warn!(
                reason = "umcode_query_failed",
                query,
                code = ?err.sqlite_error_code()
            );
        }
        ReadError::Sql
    }

    fn first_report(&self, reason: &'static str, query: &'static str) -> bool {
        self.reported.borrow_mut().insert((reason, query))
    }
}

/// Automatic indexes and bloom filters read a whole table without a `SCAN` line of their own.
fn classify(plan: &[(i64, String)]) -> Shape {
    let mut shape = Shape::Indexed;
    for (parent, detail) in plan {
        if detail.contains(" USING AUTOMATIC ") || detail.starts_with("BLOOM FILTER") {
            return Shape::Refused;
        }
        if !detail.starts_with("SCAN") || detail == "SCAN CONSTANT ROW" {
            continue;
        }
        let table = detail.split(' ').nth(1).unwrap_or_default();
        if *parent != 0 || shape == Shape::ListsThreads || !THREAD_LISTS.contains(&table) {
            return Shape::Refused;
        }
        shape = Shape::ListsThreads;
    }
    shape
}

fn text_bytes(row: &Row<'_>) -> rusqlite::Result<u64> {
    let columns = row.as_ref().column_count();
    (0..columns).try_fold(0u64, |sum, index| {
        Ok(sum
            + match row.get_ref(index)? {
                ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.len() as u64,
                ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => 0,
            })
    })
}

/// Selects the id in `column`, or NULL when it is over the limit.
pub(super) fn id_sql(column: &str) -> String {
    format!(
        "CASE WHEN length(CAST({column} AS BLOB)) <= {MAX_ID_BYTES} THEN CAST({column} AS TEXT) END"
    )
}

/// True for a row in which any of `columns` holds an id over the limit.
pub(super) fn id_too_long_sql(columns: &[String]) -> String {
    let checks: Vec<String> = columns
        .iter()
        .map(|column| format!("COALESCE(length(CAST({column} AS BLOB)) > {MAX_ID_BYTES}, 0)"))
        .collect();
    format!("({})", checks.join(" OR "))
}

pub(super) fn warn_ids_too_long(query: &'static str, count: usize) {
    if count > 0 {
        tracing::warn!(reason = "umcode_id_too_long", query, count);
    }
}

/// A thread without its messages would look empty, so an unreadable message table ends the import.
pub(super) fn messages_unreadable(err: ReadError) -> Rejection {
    match err {
        ReadError::NoIndex(_) => unsupported().with_reason(
            "This Umcode database has no message index. Start Umcode once, then import again.",
        ),
        ReadError::Budget | ReadError::Sql => invalid(),
    }
}
