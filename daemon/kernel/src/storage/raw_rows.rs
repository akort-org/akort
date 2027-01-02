//! Tables written with plain SQL: temporary triggers note each changed row, and the writer turns every note into one event.

use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use rusqlite::Connection;

use super::staged::Staged;
use crate::error::DaemonError;
use crate::event_scope::{NODE_PIPELINING_KIND, event_scope, non_empty};
use crate::state::{DaemonState, Entity};

pub(super) struct RawTable {
    /// Also the kind of its events.
    pub(super) table: &'static str,
    /// The event id is these columns, joined with a slash; the key of an existing row never changes.
    key: &'static [&'static str],
}

const fn raw(table: &'static str, key: &'static [&'static str]) -> RawTable {
    RawTable { table, key }
}

pub(super) const RAW_TABLES: [RawTable; 5] = [
    raw("account_sources", &["account_id"]),
    raw("browser_tab_policies", &["binding_id"]),
    raw("thread_read_grants", &["grant_id"]),
    raw("model_approval_policies", &["role", "model"]),
    raw(NODE_PIPELINING_KIND, &["node_id"]),
];

/// Installs the note and its triggers on the writer's connection; neither is part of the database file.
pub(super) fn watch(conn: &Connection) -> Result<(), DaemonError> {
    let mut sql = String::from(
        "CREATE TEMP TABLE raw_row_notes (seq INTEGER PRIMARY KEY, kind TEXT NOT NULL, id TEXT NOT NULL, UNIQUE (kind, id));",
    );
    for RawTable { table, key } in RAW_TABLES {
        for (write, row) in [("INSERT", "NEW"), ("UPDATE", "NEW"), ("DELETE", "OLD")] {
            let columns: Vec<String> = key.iter().map(|column| format!("{row}.{column}")).collect();
            let id = columns.join(" || '/' || ");
            // Not OR IGNORE: the conflict rule of the statement that fires a trigger overrides it.
            sql.push_str(&format!(
                "CREATE TEMP TRIGGER note_{table}_{write} AFTER {write} ON main.{table} BEGIN
                   INSERT INTO raw_row_notes (kind, id) VALUES ('{table}', {id}) ON CONFLICT (kind, id) DO NOTHING; END;"
            ));
        }
    }
    Ok(conn.execute_batch(&sql)?)
}

/// Stages one event per noted row, scoped by the state about to be committed, and empties the note.
pub(super) fn announce(
    sql: &Connection,
    env: &str,
    state: &DaemonState,
    staged: &mut Staged,
) -> Result<(), DaemonError> {
    let noted: Vec<(String, String)> = sql
        .prepare_cached("SELECT kind, id FROM raw_row_notes ORDER BY seq")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    if noted.is_empty() {
        return Ok(());
    }
    sql.prepare_cached("DELETE FROM raw_row_notes")?
        .execute([])?;
    let deleted = deleted_nodes(staged);
    let mut events = Vec::with_capacity(noted.len());
    for (kind, id) in noted {
        let change = Change::Invalidated(v1::Ref {
            kind: kind.clone(),
            id: id.clone(),
            revision: 0,
            environment_id: env.to_owned(),
        });
        let scope = event_scope(state, &change);
        let is_unscoped = kind == NODE_PIPELINING_KIND
            && (state.get::<v1::PlanNode>(&id).is_none() || non_empty(&scope.mission_id).is_none());
        if !is_unscoped {
            events.push((change, scope));
        } else if !deleted.contains(&id) {
            tracing::error!(
                code = "raw_row_without_node",
                table = %kind,
                key = %id,
                "a changed row belongs to no plan node with a mission; nobody is told of the change"
            );
        }
    }
    staged.events.extend(events);
    Ok(())
}

/// The plan nodes this transaction deleted, savepoints included: that scoped deletion speaks for their rows.
fn deleted_nodes(staged: &Staged) -> BTreeSet<String> {
    let flushed = staged.flushed.batch.iter().flat_map(|batch| &batch.events);
    let flushed = flushed.filter_map(|(_, event, _)| event.change.as_ref());
    let pending = staged.events.iter().map(|(change, _)| change);
    let gone = flushed.chain(pending).filter_map(|change| match change {
        Change::Deleted(gone) if gone.kind == v1::PlanNode::KIND => Some(gone.id.clone()),
        _ => None,
    });
    gone.collect()
}
