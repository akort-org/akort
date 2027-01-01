// SPDX-License-Identifier: AGPL-3.0-only
//! Opener and shape probe for the fork orchestration database.

#[cfg(test)]
pub(super) mod tests;

use std::collections::HashSet;
use std::path::Path;

use akort_proto::v1::IssueCode;
use rusqlite::Connection;

use super::sqlite::{OpenError, OpenedSqlite, open_sqlite_in};
use crate::error::Rejection;
use crate::import::snapshots::Dir;

pub(super) const FORK_DIR: &str = "fork";
pub(super) const FORK_DB: &str = "orchestration.sqlite";
const KNOWN_USER_VERSION: i64 = 25;

type Required = (&'static str, &'static [&'static str]);

const MEMBER_TABLES: [Required; 2] = [
    (
        "fork_orch_members",
        &["thread_id", "role_slug", "reservation_id"],
    ),
    ("fork_orch_reservations", &["id", "role_slug"]),
];
/// What the family index reads of a member row beside its key.
const MEMBER_LINKS: [&str; 6] = [
    "root_thread_id",
    "parent_thread_id",
    "depth",
    "kind",
    "ended_at",
    "deleted_at",
];
const ROLE_TABLES: [Required; 1] = [("fork_orch_roles", &["slug", "inherits_from"])];
const TODO_TABLES: [Required; 1] = [(
    "fork_orch_todos",
    &[
        "thread_id",
        "id",
        "title",
        "status",
        "front_state",
        "why",
        "unpark_condition",
        "close_reason",
        "sort_key",
    ],
)];
const PLAN_NODES: &str = "fork_orch_plan_nodes";
const PLAN_TABLES: [Required; 5] = [
    (
        "fork_orch_plans",
        &["plan_id", "root_thread_id", "title", "state"],
    ),
    (
        PLAN_NODES,
        &[
            "plan_id",
            "node_id",
            "title",
            "kind",
            "status",
            "thread_id",
            "verified_head_sha",
            "sort_key",
        ],
    ),
    (
        "fork_orch_plan_edges",
        &["plan_id", "node_id", "depends_on"],
    ),
    (
        "fork_orch_plan_decisions",
        &[
            "plan_id",
            "decision_id",
            "node_id",
            "question",
            "status",
            "answer",
        ],
    ),
    (
        "fork_orch_plan_findings",
        &[
            "plan_id",
            "finding_id",
            "severity",
            "summary",
            "node_id",
            "status",
            "deferred_by",
            "note",
        ],
    ),
];

/// What an older version may lack; every other table and column an import reads is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct ForkShape {
    /// The parent, root and end of each `fork_orch_members` row.
    pub member_links: bool,
    /// `fork_orch_roles`, since version 2.
    pub roles: bool,
    /// `fork_orch_todos`, since version 3.
    pub todos: bool,
    /// The plans, nodes, edges, decisions and findings tables, since version 5.
    pub plans: bool,
    /// `fork_orch_plan_nodes.last_thread_id`, since version 7.
    pub node_last_thread_id: bool,
    /// `fork_orch_plan_nodes.attested_sha`, since version 10.
    pub node_attested_sha: bool,
    /// `fork_orch_plan_nodes.compacted_into`, since version 24.
    pub node_compacted_into: bool,
}

/// Its connection stays in the read transaction of the probe, so read from it without a new one.
pub(super) struct OpenedFork {
    pub sqlite: OpenedSqlite,
    pub shape: ForkShape,
}

pub(super) enum ForkDb {
    Absent,
    Unreadable,
    Ready(Box<OpenedFork>),
}

#[derive(Debug)]
enum Fault {
    Open(Option<IssueCode>),
    Sql(Option<rusqlite::ErrorCode>),
    MissingTable(&'static str),
    MissingColumn(&'static str, &'static str),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open(code) => write!(f, "Open({code:?})"),
            Self::Sql(code) => write!(f, "Sql({code:?})"),
            Self::MissingTable(table) => write!(f, "MissingTable({table:?})"),
            Self::MissingColumn(table, column) => write!(f, "MissingColumn({table:?}, {column:?})"),
        }
    }
}

impl From<rusqlite::Error> for Fault {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sql(err.sqlite_error_code())
    }
}

/// Fails only for the WAL size limit; every other fault is `Unreadable`.
pub(super) fn open_fork(main: &Dir, state_dir: &Path) -> Result<ForkDb, Rejection> {
    if is_absent(main, FORK_DIR) {
        return Ok(ForkDb::Absent);
    }
    let dir = match main.child(FORK_DIR) {
        Ok(dir) => dir,
        Err(rejection) => return Ok(unreadable(&Fault::Open(rejection.code()))),
    };
    if is_absent(&dir, FORK_DB) {
        return Ok(ForkDb::Absent);
    }
    let sqlite = match open_sqlite_in(dir, FORK_DB, "fork", state_dir) {
        Ok(sqlite) => sqlite,
        Err(OpenError::Other(rejection)) => {
            return Ok(unreadable(&Fault::Open(rejection.code())));
        }
        Err(limit @ OpenError::WalTooLarge) => return Err(limit.into()),
    };
    Ok(match probe(&sqlite.conn) {
        Ok(shape) => ForkDb::Ready(Box::new(OpenedFork { sqlite, shape })),
        Err(fault) => unreadable(&fault),
    })
}

/// True only for "not found"; `Dir::stat` would report a denied lookup the same way.
fn is_absent(dir: &Dir, name: &str) -> bool {
    matches!(dir.open_file_ro(name), Ok(None))
}

fn unreadable(fault: &Fault) -> ForkDb {
    tracing::warn!(reason = "umcode_fork_unreadable", %fault);
    ForkDb::Unreadable
}

/// Leaves its read transaction open; it ends with the connection.
fn probe(conn: &Connection) -> Result<ForkShape, Fault> {
    conn.execute_batch("BEGIN DEFERRED")?;
    if !has_tables(conn, &MEMBER_TABLES)? {
        return Err(Fault::MissingTable(MEMBER_TABLES[0].0));
    }
    let member = columns(conn, MEMBER_TABLES[0].0)?;
    let node = columns(conn, PLAN_NODES)?;
    let shape = ForkShape {
        member_links: MEMBER_LINKS.iter().all(|name| member.contains(*name)),
        roles: has_tables(conn, &ROLE_TABLES)?,
        todos: has_tables(conn, &TODO_TABLES)?,
        plans: has_tables(conn, &PLAN_TABLES)?,
        node_last_thread_id: node.contains("last_thread_id"),
        node_attested_sha: node.contains("attested_sha"),
        node_compacted_into: node.contains("compacted_into"),
    };
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if user_version > KNOWN_USER_VERSION {
        tracing::warn!(
            reason = "umcode_fork_newer",
            user_version,
            known = KNOWN_USER_VERSION
        );
    }
    Ok(shape)
}

/// False when the whole group is absent; a group that is only partly there is a fault.
fn has_tables(conn: &Connection, group: &[Required]) -> Result<bool, Fault> {
    let mut missing = None;
    let mut found = false;
    for (table, required) in group {
        let columns = columns(conn, table)?;
        if columns.is_empty() {
            missing = Some(*table);
            continue;
        }
        found = true;
        if let Some(column) = required.iter().find(|name| !columns.contains(**name)) {
            return Err(Fault::MissingColumn(table, column));
        }
    }
    match missing {
        Some(table) if found => Err(Fault::MissingTable(table)),
        _ => Ok(found),
    }
}

/// Empty when there is no such table.
fn columns(conn: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    conn.prepare_cached(
        "SELECT c.name FROM sqlite_master AS t JOIN pragma_table_info(t.name) AS c
         WHERE t.type = 'table' AND t.name = ?1",
    )?
    .query_map([table], |row| row.get(0))?
    .collect()
}
