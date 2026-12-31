// SPDX-License-Identifier: AGPL-3.0-only
//! The statements and row readers behind the family evidence.

use rusqlite::Row;

use super::RowSource;
use super::evidence::{Evidence, Member, SubLink, Thread};
use crate::import::t3::raw::Relation;
use crate::import::t3::reader::{MAX_ID_BYTES, Query, ReadError, Reader, id_too_long_sql};
use crate::import::t3::schema::Schema;
use crate::import::t3::threads::bounds::whole_sql;
use crate::import::t3::threads::sql::{
    V2_THREADS, column, id_columns, payload_text, relation_sql, unset_sql, warn_capped,
};

pub(super) const V1_THREADS: &str = "projection_threads";
pub(super) const SUBAGENTS: &str = "orchestration_v2_projection_subagents";
pub(super) const MEMBERS: &str = "fork_orch_members";
const TIME_BYTES: usize = 64;

pub(super) struct ThreadSql {
    pub list: &'static str,
    pub lookup: &'static str,
    pub sql: String,
}

/// The select of one thread table for `thread_row`, or None when the source has no such table.
pub(super) fn thread_sql(schema: &Schema, source: RowSource) -> Option<ThreadSql> {
    let (table, list, lookup) = match source {
        RowSource::V2 => (V2_THREADS, "family_threads_v2", "family_thread_v2"),
        RowSource::V1 => (V1_THREADS, "family_threads_v1", "family_thread_v1"),
        RowSource::Messages => return None,
    };
    if !schema.has(table, "thread_id") {
        return None;
    }
    let has_lineage = source == RowSource::V2 && schema.has(table, "payload_json");
    let lineage = |path: &str| {
        if has_lineage {
            payload_text(path)
        } else {
            "NULL".to_owned()
        }
    };
    let relation = if has_lineage {
        relation_sql()
    } else {
        "NULL".to_owned()
    };
    let ([id, parent, root], too_long) = id_columns([
        "thread_id".to_owned(),
        lineage("$.lineage.parentThreadId"),
        lineage("$.lineage.rootThreadId"),
    ]);
    let is_set = |name: &str| format!("NOT {}", unset_sql(&column(schema, table, name)));
    let sql = format!(
        "SELECT {id}, {parent}, {root}, {relation}, {}, {}, {too_long} FROM \"{table}\"",
        is_set("deleted_at"),
        is_set("archived_at")
    );
    Some(ThreadSql { list, lookup, sql })
}

/// The id unless it is missing or over the limit, the row, and whether any id in it is over the limit.
pub(super) fn thread_row(
    row: &Row<'_>,
    source: RowSource,
) -> rusqlite::Result<(Option<String>, Thread, bool)> {
    let lineage = match row.get::<_, Option<String>>(3)?.as_deref() {
        Some("fork") => Some(Relation::Fork),
        Some("side_chat") => Some(Relation::SideChat),
        Some("subagent") => Some(Relation::Subagent),
        Some("top") => Some(Relation::Top),
        _ => None,
    };
    let thread = Thread {
        row: source,
        lineage,
        parent: row.get(1)?,
        root: row.get(2)?,
        deleted: row.get(4)?,
        archived: row.get(5)?,
    };
    Ok((row.get(0)?, thread, row.get(6)?))
}

pub(super) fn member_columns() -> String {
    let ([parent, root], _) =
        id_columns(["parent_thread_id".to_owned(), "root_thread_id".to_owned()]);
    let too_long = id_too_long_sql(&[
        "thread_id".to_owned(),
        "parent_thread_id".to_owned(),
        "root_thread_id".to_owned(),
    ]);
    format!(
        "{parent}, {root}, NOT {}, {too_long}",
        unset_sql("deleted_at")
    )
}

/// The columns of `member_columns` from `at`, and whether an id is over the limit.
pub(super) fn member_row(row: &Row<'_>, at: usize) -> rusqlite::Result<(Member, bool)> {
    let member = Member {
        parent: row.get(at)?,
        root: row.get(at + 1)?,
        deleted: row.get(at + 2)?,
    };
    Ok((member, row.get(at + 3)?))
}

pub(super) fn sub_columns(schema: &Schema) -> String {
    let ([child, parent, id], too_long) = id_columns([
        "child_thread_id".to_owned(),
        "thread_id".to_owned(),
        "subagent_id".to_owned(),
    ]);
    let started = whole_sql(&column(schema, SUBAGENTS, "started_at"), TIME_BYTES);
    format!("{child}, {parent}, {id}, {started}, {too_long}")
}

/// Adds the row of `sub_columns` from `at`; true when an id in it is over the limit.
pub(super) fn sub_row(row: &Row<'_>, at: usize, found: &mut Evidence) -> rusqlite::Result<bool> {
    let child: Option<String> = row.get(at)?;
    let link = SubLink {
        parent: row.get(at + 1)?,
        id: row.get::<_, Option<String>>(at + 2)?.unwrap_or_default(),
        started: row.get::<_, Option<String>>(at + 3)?.unwrap_or_default(),
    };
    if let Some(child) = child.filter(|child| !child.is_empty())
        && link.parent.as_deref() != Some(child.as_str())
    {
        found.add_sub(child, link);
    }
    row.get(at + 4)
}

/// The key of a page, or NULL when it cannot be compared with the next one or is over the limit.
pub(super) fn key_sql(column: &str) -> String {
    format!(
        "CASE WHEN typeof({column}) = 'text' AND length(CAST({column} AS BLOB)) <= {MAX_ID_BYTES} THEN {column} END"
    )
}

/// How much of a table `pages` has read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pages {
    Complete,
    /// A cap, a spent budget or a failure after the first page left rows unread.
    Partial,
    /// The first page was refused or failed.
    Unreadable,
}

/// Reads up to `cap` rows by key, with bindings for the last key, the limit and the rows to skip.
pub(super) fn pages(
    reader: &Reader<'_>,
    query: &Query<'_>,
    cap: usize,
    page: usize,
    mut on_row: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
) -> Pages {
    let (mut after, mut skip, mut read, mut long) = (String::new(), 0, 0, 0);
    let mut is_first = true;
    let outcome = loop {
        // At the cap, one more row tells a cut read from a complete one.
        let limit = page.min(cap - read);
        let limits = (sql_int(limit.max(1)), sql_int(skip));
        let next = Query {
            name: query.name,
            sql: query.sql,
        };
        let keys = reader.family_rows(next, &[&after, &limits.0, &limits.1], |row| {
            if limit > 0 {
                long += usize::from(on_row(row)?);
            }
            row.get::<_, Option<String>>(0)
        });
        let mut keys = match keys {
            Ok(keys) => keys,
            Err(ReadError::NoIndex(_) | ReadError::Sql) if is_first => break Pages::Unreadable,
            Err(_) => break Pages::Partial,
        };
        is_first = false;
        if limit == 0 && !keys.is_empty() {
            warn_capped("umcode_family_capped", query.name, read + 1, read);
            break Pages::Partial;
        }
        let found = keys.len();
        if found < limit.max(1) {
            break Pages::Complete;
        }
        read += found;
        match keys.iter().rposition(Option::is_some) {
            Some(at) => {
                after = keys.swap_remove(at).unwrap_or_default();
                skip = found - 1 - at;
            }
            // Rows without a usable key are passed by number.
            None => skip += found,
        }
    };
    reader.ids_too_long(query.name, long);
    outcome
}

fn sql_int(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}
