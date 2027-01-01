// SPDX-License-Identifier: AGPL-3.0-only
//! The guarded reader: every statement on an Umcode thread table goes through it.

mod budget;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;
use rusqlite::{CachedStatement, Connection, ErrorCode, Row, StatementStatus, ToSql};

pub(super) use self::budget::meter;
use self::budget::{Allowance, FamilyBudget, Limits};
use super::report::Report;
use crate::error::{Rejection, invalid, unsupported};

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
    Family,
    FamilyThreads,
}

impl Access {
    fn may_list_threads(self) -> bool {
        matches!(self, Self::ThreadList | Self::FamilyThreads)
    }

    fn is_family(self) -> bool {
        matches!(self, Self::Family | Self::FamilyThreads)
    }
}

struct ReadBudget {
    limits: Limits,
    rows: Cell<u64>,
    bytes: Cell<u64>,
    steps: Cell<u64>,
    exhausted: Cell<bool>,
}

impl ReadBudget {
    fn steps_left(&self) -> u64 {
        let spent = self.steps.get();
        self.limits.outline_steps.saturating_sub(spent)
    }
}

/// Runs a statement only when its query plan is indexed, and warns about each one it refuses.
pub(super) struct Reader<'c> {
    conn: &'c Connection,
    shapes: RefCell<HashMap<String, Shape>>,
    reported: RefCell<HashSet<(&'static str, &'static str)>>,
    budget: ReadBudget,
    family: Rc<FamilyBudget>,
    report: Rc<Report>,
}

impl<'c> Reader<'c> {
    pub(super) fn new(conn: &'c Connection) -> Self {
        Self::with_limits(conn, Limits::DEFAULT)
    }

    /// A reader of the second database of a scan; both add to one report and one family budget.
    pub(super) fn beside(conn: &'c Connection, first: &Reader<'_>) -> Self {
        Self {
            family: Rc::clone(&first.family),
            report: Rc::clone(&first.report),
            ..Self::new(conn)
        }
    }

    fn with_limits(conn: &'c Connection, limits: Limits) -> Self {
        Self {
            conn,
            shapes: RefCell::default(),
            reported: RefCell::default(),
            budget: ReadBudget {
                limits,
                rows: Cell::new(0),
                bytes: Cell::new(0),
                steps: Cell::new(0),
                exhausted: Cell::new(false),
            },
            family: Rc::new(FamilyBudget::new(limits.family, limits.ownership)),
            report: Rc::default(),
        }
    }
}

impl Reader<'_> {
    pub(super) fn report(&self) -> &Report {
        &self.report
    }

    pub(super) fn ids_too_long(&self, query: &'static str, count: usize) {
        self.report.lost("umcode_id_too_long", Some(query), count);
    }

    /// True once a statement was refused, failed or stopped; its warning is already out.
    pub(super) fn failed_any(&self) -> bool {
        let reported = self.reported.borrow();
        reported
            .iter()
            .any(|(reason, _)| *reason != "umcode_reader_unmetered")
    }

    /// Like `failed_any`, without the reads that only a budget stopped.
    pub(super) fn is_unreadable(&self) -> bool {
        const BROKEN: [&str; 2] = ["umcode_query_failed", "umcode_query_refused"];
        let reported = self.reported.borrow();
        reported.iter().any(|(reason, _)| BROKEN.contains(reason))
    }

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

    /// Feeds rows to `on_row` until it returns false, outside the outline budget: messages only.
    pub(super) fn content_until(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        on_row: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
    ) -> Result<(), ReadError> {
        self.each(&q, args, Access::Content, on_row)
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

    /// Feeds rows to `on_row` until it returns false; it may scan one of the two thread tables at the top level.
    pub(super) fn list_threads_until(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        on_row: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
    ) -> Result<(), ReadError> {
        self.each(&q, args, Access::ThreadList, on_row)
    }

    /// Like `list_threads_until`, charged to the budget of `family_rows`.
    pub(super) fn family_threads_until(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        on_row: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
    ) -> Result<(), ReadError> {
        self.each(&q, args, Access::FamilyThreads, on_row)
    }

    /// Indexed rows, charged to the budget that family and ownership reads of both databases share.
    pub(super) fn family_rows<T>(
        &self,
        q: Query<'_>,
        args: &[&dyn ToSql],
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, ReadError> {
        self.collect(&q, args, Access::Family, map)
    }

    /// Ends the family reads, so `family_rows` may now spend the part kept for ownership.
    pub(super) fn release_ownership_reserve(&self) {
        self.family.release();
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
        on_row: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
    ) -> Result<(), ReadError> {
        if access == Access::Metered && self.budget.exhausted.get() {
            return Err(ReadError::Budget);
        }
        if access.is_family() && self.family.is_spent() {
            return Err(self.family_spent(q.name));
        }
        let failed = |err: rusqlite::Error| self.failed(q.name, &err);
        match self.shape(q.sql, args).map_err(failed)? {
            Shape::Indexed => {}
            Shape::ListsThreads if access.may_list_threads() => {}
            Shape::ListsThreads | Shape::Refused => {
                return Err(self.refused(q.name));
            }
        }
        let mut stmt = self.conn.prepare_cached(q.sql).map_err(failed)?;
        stmt.reset_status(StatementStatus::VmStep);
        let granted = self.grant(access);
        let allowance = Allowance::grant(granted);
        let read = self.feed(&mut stmt, q.name, args, access, on_row);
        let steps = u64::from(stmt.get_status(StatementStatus::VmStep).unsigned_abs());
        if access == Access::Metered {
            self.budget.steps.set(self.budget.steps.get() + steps);
        }
        if access.is_family() {
            self.family.add_steps(steps);
        }
        if allowance.was_ignored(steps) && self.first_report("umcode_reader_unmetered", q.name) {
            tracing::warn!(reason = "umcode_reader_unmetered", query = q.name, steps);
        }
        if allowance.is_used_up() {
            return Err(self.out_of_steps(q.name, access, steps, granted));
        }
        read
    }

    fn grant(&self, access: Access) -> u64 {
        let limits = &self.budget.limits;
        match access {
            Access::Metered => limits.statement_steps.min(self.budget.steps_left()),
            Access::Content => limits.statement_steps,
            Access::ThreadList => limits.list_steps,
            Access::Family => limits.statement_steps.min(self.family.steps_left()),
            Access::FamilyThreads => limits.list_steps.min(self.family.steps_left()),
        }
    }

    fn feed(
        &self,
        stmt: &mut CachedStatement<'_>,
        name: &'static str,
        args: &[&dyn ToSql],
        access: Access,
        mut on_row: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
    ) -> Result<(), ReadError> {
        let failed = |err: rusqlite::Error| match err.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) => ReadError::Budget,
            _ => self.failed(name, &err),
        };
        let mut rows = stmt.query(args).map_err(failed)?;
        while let Some(row) = rows.next().map_err(failed)? {
            if access == Access::Metered {
                self.charge(text_bytes(row).map_err(failed)?)?;
            }
            if access.is_family() && !self.family.take_row(text_bytes(row).map_err(failed)?) {
                return Err(self.family_spent(name));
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
        // Without this guarantee a bound value could give the execution another plan than this one.
        self.conn
            .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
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
        if budget.rows.get() <= budget.limits.rows && budget.bytes.get() <= budget.limits.bytes {
            return Ok(());
        }
        Err(self.outline_spent())
    }

    fn outline_spent(&self) -> ReadError {
        let budget = &self.budget;
        budget.exhausted.set(true);
        tracing::warn!(
            reason = "umcode_read_budget",
            rows = budget.rows.get(),
            bytes = budget.bytes.get(),
            steps = budget.steps.get(),
            max_rows = budget.limits.rows,
            max_bytes = budget.limits.bytes,
            max_steps = budget.limits.outline_steps
        );
        ReadError::Budget
    }

    /// Both readers share this budget, but only the one whose read it stopped has failed.
    fn family_spent(&self, query: &'static str) -> ReadError {
        self.first_report("umcode_family_budget", query);
        self.family.warn_spent();
        ReadError::Budget
    }

    fn out_of_steps(
        &self,
        query: &'static str,
        access: Access,
        steps: u64,
        max_steps: u64,
    ) -> ReadError {
        if access == Access::Metered && self.budget.steps_left() == 0 {
            return self.outline_spent();
        }
        if access.is_family() && self.family.steps_left() == 0 {
            return self.family_spent(query);
        }
        if self.first_report("umcode_statement_budget", query) {
            tracing::warn!(reason = "umcode_statement_budget", query, steps, max_steps);
        }
        ReadError::Budget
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

    /// Reports a table that lacks what a read needs, which counts as a failed read.
    pub(super) fn unusable(&self, reason: &'static str, query: &'static str) {
        if self.first_report(reason, query) {
            tracing::warn!(reason, query);
        }
    }

    /// The error for a query that no index can answer.
    pub(super) fn refused(&self, query: &'static str) -> ReadError {
        if self.first_report("umcode_query_refused", query) {
            tracing::warn!(reason = "umcode_query_refused", query);
        }
        ReadError::NoIndex(query)
    }

    fn first_report(&self, reason: &'static str, query: &'static str) -> bool {
        self.reported.borrow_mut().insert((reason, query))
    }
}

/// Automatic indexes, bloom filters and skip-scans may read a whole table without a `SCAN` line of their own.
fn classify(plan: &[(i64, String)]) -> Shape {
    let mut shape = Shape::Indexed;
    for (parent, detail) in plan {
        if detail.contains(" USING AUTOMATIC ")
            || detail.contains("(ANY(")
            || detail.starts_with("BLOOM FILTER")
        {
            return Shape::Refused;
        }
        // For a lone `min` or `max`, SQLite also calls a read of the whole table a search.
        if detail.starts_with("SEARCH") && !detail.contains(" USING ") {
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

/// A thread without its messages would look empty, so an unreadable message table ends the import.
pub(super) fn messages_unreadable(err: ReadError) -> Rejection {
    match err {
        ReadError::NoIndex(_) => unsupported().with_reason(
            "This Umcode database has no message index. Start Umcode once, then import again.",
        ),
        ReadError::Budget => unsupported()
            .with_reason("A thread in this Umcode database has too many messages to import."),
        ReadError::Sql => invalid(),
    }
}
