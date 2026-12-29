// SPDX-License-Identifier: AGPL-3.0-only
//! The two thread list statements, the only ones that may scan a thread table.

use rusqlite::Row;

use super::super::provider::extract_model_from_selection;
use super::super::reader::{Query, ReadError, Reader, warn_ids_too_long};
use super::super::schema::Schema;
use super::V1_THREADS;
use super::sql::{
    V2_THREADS, clip_sql, column, id_columns, payload_text, relation_sql, unset_sql, warn_capped,
};
use crate::error::{Rejection, invalid};

const TEXT_CHARS: usize = 512;

/// One row of a thread table; the fallbacks apply where the provider tables name nothing.
pub(super) struct Listed {
    pub thread_id: String,
    pub project_id: Option<String>,
    pub title: Option<String>,
    pub provider_thread: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub fallback_provider: Option<String>,
    pub fallback_model: Option<String>,
    pub root: Option<String>,
    pub fork: bool,
}

fn live_filters(schema: &Schema, table: &str) -> Vec<String> {
    let mut filters = vec!["thread_id IS NOT NULL".to_owned()];
    for column in ["deleted_at", "archived_at"] {
        if schema.has(table, column) {
            filters.push(unset_sql(column));
        }
    }
    filters
}

fn newest_first(schema: &Schema, table: &str) -> &'static str {
    if schema.has(table, "updated_at") {
        "updated_at DESC, thread_id ASC"
    } else {
        "thread_id ASC"
    }
}

/// Lists at most `room` threads; the first column flags a row with an over-long id, which is skipped.
fn list(
    reader: &Reader<'_>,
    query: Query<'_>,
    room: usize,
    mut map: impl FnMut(&Row<'_>) -> rusqlite::Result<Listed>,
) -> Result<Vec<Listed>, ReadError> {
    let name = query.name;
    let mut rows = reader.list_threads(query, &[], |row| {
        if row.get::<_, bool>(0)? {
            return Ok(None);
        }
        map(row).map(Some)
    })?;
    let found = rows.len();
    rows.truncate(room);
    if found > room {
        warn_capped("umcode_threads_capped", name, found, room);
    }
    let read = rows.len();
    let listed: Vec<Listed> = rows.into_iter().flatten().collect();
    warn_ids_too_long(name, read - listed.len());
    Ok(listed)
}

fn filled(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}

pub(super) fn list_v2(
    reader: &Reader<'_>,
    schema: &Schema,
    room: usize,
) -> Result<Vec<Listed>, Rejection> {
    const T: &str = V2_THREADS;
    let has_payload = schema.has(T, "payload_json");
    let payload = |path: &str| {
        if has_payload {
            payload_text(path)
        } else {
            "NULL".to_owned()
        }
    };
    let (relation, step) = if has_payload {
        (
            relation_sql(),
            "COALESCE(CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.workflowStep') END, 0), ",
        )
    } else {
        ("NULL".to_owned(), "")
    };
    let ([id, project, provider_thread, instance, root], too_long) = id_columns([
        column(schema, T, "thread_id"),
        column(schema, T, "project_id"),
        column(schema, T, "active_provider_thread_id"),
        payload("$.modelSelection.instanceId"),
        payload("$.lineage.rootThreadId"),
    ]);
    let text = |name: &str| clip_sql(&schema.text(T, name), TEXT_CHARS);
    let clipped = |path: &str| clip_sql(&payload(path), TEXT_CHARS);
    // Lineage wins: a subagent row only speaks for a thread whose own lineage says nothing.
    let sql_with = |unclaimed: &str| {
        format!(
            "SELECT {too_long}, {id}, {project}, {title}, {default_provider}, {provider_thread}, {created}, {updated},
                    {instance}, {provider}, {model}, {old_model}, {root}, {relation}
             FROM \"{T}\"
             WHERE {live} AND CASE COALESCE({relation}, '')
               WHEN 'top' THEN 1 WHEN 'fork' THEN 1 WHEN '' THEN {unclaimed} ELSE 0 END
             ORDER BY {step}{order} LIMIT {limit}",
            title = text("title"),
            default_provider = text("default_provider"),
            created = text("created_at"),
            updated = text("updated_at"),
            provider = clipped("$.modelSelection.provider"),
            model = clipped("$.modelSelection.model"),
            old_model = clipped("$.model"),
            live = live_filters(schema, T).join(" AND "),
            order = newest_first(schema, T),
            limit = room + 1,
        )
    };
    let map = |row: &Row<'_>| {
        let relation: Option<String> = row.get(13)?;
        Ok(Listed {
            thread_id: row.get(1)?,
            project_id: row.get(2)?,
            title: row.get(3)?,
            provider_thread: row.get(5)?,
            created_at: row.get(6)?,
            updated_at: row.get(7)?,
            fallback_provider: filled(row.get(8)?)
                .or(filled(row.get(9)?))
                .or(filled(row.get(4)?)),
            fallback_model: filled(row.get(10)?).or(filled(row.get(11)?)),
            root: filled(row.get(12)?),
            fork: relation.as_deref() == Some("fork"),
        })
    };
    if schema.has("orchestration_v2_projection_subagents", "child_thread_id") {
        let query = Query {
            name: "threads_v2",
            sql: &sql_with(
                "NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_subagents s WHERE s.child_thread_id = orchestration_v2_projection_threads.thread_id)",
            ),
        };
        match list(reader, query, room, map) {
            // The lineage filter alone still excludes children that record their parent.
            Err(ReadError::NoIndex(_)) => {}
            other => return other.map_err(|_| invalid()),
        }
    }
    let query = Query {
        name: "threads_v2_by_lineage",
        sql: &sql_with("1"),
    };
    list(reader, query, room, map).map_err(|_| invalid())
}

pub(super) fn list_v1(
    reader: &Reader<'_>,
    schema: &Schema,
    room: usize,
) -> Result<Vec<Listed>, Rejection> {
    const T: &str = V1_THREADS;
    let mut filters = live_filters(schema, T);
    // The V2 row decides about its thread, so one archived or deleted there stays away.
    if schema.has(V2_THREADS, "thread_id") {
        filters.push(format!(
            "NOT EXISTS (SELECT 1 FROM {V2_THREADS} v WHERE v.thread_id = {V1_THREADS}.thread_id)"
        ));
    }
    let model = if schema.has(T, "model_selection_json") {
        schema.text(T, "model_selection_json")
    } else {
        schema.text(T, "model")
    };
    let ([id, project], too_long) = id_columns([
        column(schema, T, "thread_id"),
        column(schema, T, "project_id"),
    ]);
    let text = |name: &str| clip_sql(&schema.text(T, name), TEXT_CHARS);
    let sql = format!(
        "SELECT {too_long}, {id}, {project}, {title}, {model}, {created}, {updated}
             FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
        title = text("title"),
        created = text("created_at"),
        updated = text("updated_at"),
        where_clause = filters.join(" AND "),
        order = newest_first(schema, T),
        limit = room + 1,
    );
    let query = Query {
        name: "threads_v1",
        sql: &sql,
    };
    list(reader, query, room, |row| {
        let selection: Option<String> = row.get(4)?;
        let (fallback_provider, fallback_model) =
            extract_model_from_selection(selection.as_deref());
        Ok(Listed {
            thread_id: row.get(1)?,
            project_id: row.get(2)?,
            title: row.get(3)?,
            provider_thread: None,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
            fallback_provider,
            fallback_model,
            root: None,
            fork: false,
        })
    })
    .map_err(|_| invalid())
}
