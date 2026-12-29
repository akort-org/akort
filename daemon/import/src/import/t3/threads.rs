// SPDX-License-Identifier: AGPL-3.0-only
//! Thread projection reader.

use std::collections::{HashMap, HashSet};

use rusqlite::Row;
use serde_json::Value;

use super::provider::{extract_model_from_selection, resolve_provider_info};
use super::reader::{
    MAX_ID_BYTES, Query, ReadError, Reader, id_sql, id_too_long_sql, messages_unreadable,
    warn_ids_too_long,
};
use super::schema::Schema;
use crate::error::{Rejection, invalid};
use crate::import::snapshots::{
    MAX_DETAIL_BYTES, MAX_IMPORT_THREADS, MAX_TITLE_BYTES, MigrationThread, clip_clean,
    non_empty_str, scrub_title,
};
use crate::import::umcode::TreeOutline;
use crate::import::worktree_collapse::{
    CollapsedT3Project, append_workspace_provenance, resolve_t3_thread_project,
};

const V2_THREADS: &str = "orchestration_v2_projection_threads";
const V1_THREADS: &str = "projection_threads";

pub(super) fn count_thread_messages(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
) -> Result<u32, Rejection> {
    // Query `WHERE thread_id = ?1` directly (no CAST) so SQLite uses the thread_id index.
    for (name, table, stream_col) in [
        (
            "message_count_v2",
            "orchestration_v2_projection_messages",
            "streaming",
        ),
        (
            "message_count_v1",
            "projection_thread_messages",
            "is_streaming",
        ),
    ] {
        if !schema.has(table, "thread_id") {
            continue;
        }
        let sql = format!("SELECT COUNT(*) FROM \"{table}\" WHERE thread_id = ?1");
        let count: i64 = reader
            .content_one(Query { name, sql: &sql }, &[&thread_id], |row| row.get(0))
            .map_err(messages_unreadable)?
            .unwrap_or(0);
        if count <= 0 {
            continue;
        }
        if schema.has(table, "role") {
            let stream_filter = if schema.has(table, stream_col) {
                format!(" AND COALESCE(\"{stream_col}\", 0) = 0")
            } else {
                String::new()
            };
            let sql = format!(
                "SELECT 1 FROM \"{table}\" WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){stream_filter} LIMIT 1"
            );
            let visible = reader
                .content_one(Query { name, sql: &sql }, &[&thread_id], |_| Ok(()))
                .map_err(messages_unreadable)?;
            if visible.is_none() {
                continue;
            }
        }
        return Ok(u32::try_from(count).unwrap_or(u32::MAX));
    }
    Ok(0)
}

/// One row of a thread table; the fallbacks apply where the provider tables name nothing.
struct Listed {
    thread_id: String,
    project_id: Option<String>,
    title: Option<String>,
    provider_thread: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    fallback_provider: Option<String>,
    fallback_model: Option<String>,
}

pub(super) fn read_threads(
    reader: &Reader<'_>,
    schema: &Schema,
    project_remap: &HashMap<String, CollapsedT3Project>,
) -> Result<Vec<MigrationThread>, Rejection> {
    if !schema.has_table(V2_THREADS) && !schema.has_table(V1_THREADS) {
        return read_message_only_threads(reader, schema);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (table, list) in [
        (
            V2_THREADS,
            list_v2 as fn(&Reader<'_>, &Schema) -> Result<Vec<Listed>, Rejection>,
        ),
        (V1_THREADS, list_v1),
    ] {
        if out.len() >= MAX_IMPORT_THREADS || !schema.has(table, "thread_id") {
            continue;
        }
        for listed in list(reader, schema)? {
            if out.len() >= MAX_IMPORT_THREADS {
                break;
            }
            if !seen.insert(listed.thread_id.clone()) {
                continue;
            }
            let message_count = count_thread_messages(reader, schema, &listed.thread_id)?;
            if message_count == 0 {
                continue;
            }
            out.push(describe(
                reader,
                schema,
                project_remap,
                listed,
                message_count,
            )?);
        }
    }
    Ok(out)
}

fn live_filters(schema: &Schema, table: &str) -> Vec<String> {
    let mut filters = vec!["thread_id IS NOT NULL".to_owned()];
    for column in ["deleted_at", "archived_at"] {
        if schema.has(table, column) {
            filters.push(format!(
                "({column} IS NULL OR trim(CAST({column} AS TEXT)) = '')"
            ));
        }
    }
    filters
}

/// Id columns of `table`: one select expression each, and the check over all that exist.
fn id_columns<const N: usize>(
    schema: &Schema,
    table: &str,
    columns: [&str; N],
) -> ([String; N], String) {
    let present: Vec<String> = columns
        .iter()
        .filter(|column| schema.has(table, column))
        .map(|column| format!("\"{column}\""))
        .collect();
    let select = columns.map(|column| {
        if schema.has(table, column) {
            id_sql(&format!("\"{column}\""))
        } else {
            "NULL".to_owned()
        }
    });
    (select, id_too_long_sql(&present))
}

fn order_by(schema: &Schema, table: &str) -> &'static str {
    if schema.has(table, "updated_at") {
        "updated_at DESC, thread_id ASC"
    } else {
        "thread_id ASC"
    }
}

/// Lists threads whose first column is the over-long id flag; flagged rows are counted and skipped.
fn list(
    reader: &Reader<'_>,
    query: Query<'_>,
    mut map: impl FnMut(&Row<'_>) -> rusqlite::Result<Listed>,
) -> Result<Vec<Listed>, ReadError> {
    let name = query.name;
    let rows = reader.list_threads(query, &[], |row| {
        if row.get::<_, bool>(0)? {
            return Ok(None);
        }
        map(row).map(Some)
    })?;
    let found = rows.len();
    let listed: Vec<Listed> = rows.into_iter().flatten().collect();
    warn_ids_too_long(name, found - listed.len());
    Ok(listed)
}

fn list_v2(reader: &Reader<'_>, schema: &Schema) -> Result<Vec<Listed>, Rejection> {
    const T: &str = V2_THREADS;
    let mut filters = live_filters(schema, T);
    if schema.has(T, "payload_json") {
        filters.push(
            "(payload_json IS NULL OR NOT json_valid(payload_json) OR json_extract(payload_json, '$.lineage.parentThreadId') IS NULL)".into(),
        );
    }
    let ([id, project, provider_thread], too_long) = id_columns(
        schema,
        T,
        ["thread_id", "project_id", "active_provider_thread_id"],
    );
    let sql_with = |filters: &[String]| {
        format!(
            "SELECT {too_long}, {id}, {project}, {title}, {provider}, {provider_thread}, {created}, {updated}, {payload}
                 FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
            title = schema.text(T, "title"),
            provider = schema.text(T, "default_provider"),
            created = schema.text(T, "created_at"),
            updated = schema.text(T, "updated_at"),
            payload = schema.text(T, "payload_json"),
            where_clause = filters.join(" AND "),
            order = order_by(schema, T),
            limit = MAX_IMPORT_THREADS * 4,
        )
    };
    let map = |row: &Row<'_>| {
        let default_provider: Option<String> = row.get(4)?;
        let payload: Option<String> = row.get(8)?;
        let (provider, model) = payload_selection(payload.as_deref());
        Ok(Listed {
            thread_id: row.get(1)?,
            project_id: row.get(2)?,
            title: row.get(3)?,
            provider_thread: row.get(5)?,
            created_at: row.get(6)?,
            updated_at: row.get(7)?,
            fallback_provider: provider
                .or_else(|| default_provider.filter(|s| !s.trim().is_empty())),
            fallback_model: model,
        })
    };
    let without_children = sql_with(&filters);
    if schema.has("orchestration_v2_projection_subagents", "child_thread_id") {
        filters.push(
            "NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_subagents s WHERE s.child_thread_id = orchestration_v2_projection_threads.thread_id)".into(),
        );
        let query = Query {
            name: "threads_v2",
            sql: &sql_with(&filters),
        };
        match list(reader, query, map) {
            // The lineage filter alone still excludes children that record their parent.
            Err(ReadError::NoIndex(_)) => {}
            other => return other.map_err(|_| invalid()),
        }
    }
    let query = Query {
        name: "threads_v2_by_lineage",
        sql: &without_children,
    };
    list(reader, query, map).map_err(|_| invalid())
}

fn list_v1(reader: &Reader<'_>, schema: &Schema) -> Result<Vec<Listed>, Rejection> {
    const T: &str = V1_THREADS;
    let model = if schema.has(T, "model_selection_json") {
        schema.text(T, "model_selection_json")
    } else {
        schema.text(T, "model")
    };
    let ([id, project], too_long) = id_columns(schema, T, ["thread_id", "project_id"]);
    let sql = format!(
        "SELECT {too_long}, {id}, {project}, {title}, {model}, {created}, {updated}
             FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
        title = schema.text(T, "title"),
        created = schema.text(T, "created_at"),
        updated = schema.text(T, "updated_at"),
        where_clause = live_filters(schema, T).join(" AND "),
        order = order_by(schema, T),
        limit = MAX_IMPORT_THREADS * 4,
    );
    let query = Query {
        name: "threads_v1",
        sql: &sql,
    };
    list(reader, query, |row| {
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
        })
    })
    .map_err(|_| invalid())
}

fn payload_selection(payload: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(Ok(Value::Object(obj))) = payload.map(serde_json::from_str::<Value>) else {
        return (None, None);
    };
    let selection = obj.get("modelSelection");
    let provider = selection.and_then(|s| {
        non_empty_str(s.get("instanceId")).or_else(|| non_empty_str(s.get("provider")))
    });
    let model = selection
        .and_then(|s| non_empty_str(s.get("model")))
        .or_else(|| non_empty_str(obj.get("model")));
    (provider.map(str::to_owned), model.map(str::to_owned))
}

fn describe(
    reader: &Reader<'_>,
    schema: &Schema,
    project_remap: &HashMap<String, CollapsedT3Project>,
    listed: Listed,
    message_count: u32,
) -> Result<MigrationThread, Rejection> {
    let thread_id = listed.thread_id;
    let resolved = resolve_provider_info(
        reader,
        schema,
        &thread_id,
        listed.provider_thread.as_deref(),
    )?;
    let (project_key, workspace_root, default_model, dropped_ws) =
        resolve_t3_thread_project(listed.project_id, project_remap);
    let provider = resolved.provider.or(listed.fallback_provider);
    let model = resolved.model.or(listed.fallback_model).or(default_model);
    let title = listed
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| clip_clean(&scrub_title(s), MAX_TITLE_BYTES))
        .unwrap_or_else(|| thread_id.clone());
    let mut detail = thread_detail(provider.as_deref(), model.as_deref(), message_count);
    if let Some(ws) = dropped_ws.as_deref() {
        append_workspace_provenance(&mut detail, ws);
    }
    Ok(MigrationThread {
        source_path: format!("thread:{thread_id}"),
        thread_id,
        title,
        project_key,
        workspace_root,
        provider,
        model,
        native_session_id: resolved.native_session_id,
        message_count,
        created_at: listed.created_at,
        updated_at: listed.updated_at,
        archived: false,
        detail,
        outline: TreeOutline::default(),
    })
}

/// Message-only schema: neither thread projection table exists.
fn read_message_only_threads(
    reader: &Reader<'_>,
    schema: &Schema,
) -> Result<Vec<MigrationThread>, Rejection> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (name, table) in [
        ("message_threads_v2", "orchestration_v2_projection_messages"),
        ("message_threads_v1", "projection_thread_messages"),
    ] {
        if !schema.has(table, "thread_id") {
            continue;
        }
        for thread_id in message_thread_ids(reader, name, table)? {
            if out.len() >= MAX_IMPORT_THREADS {
                break;
            }
            if !seen.insert(thread_id.clone()) {
                continue;
            }
            let message_count = count_thread_messages(reader, schema, &thread_id)?;
            if message_count == 0 {
                continue;
            }
            out.push(MigrationThread {
                source_path: format!("thread:{thread_id}"),
                title: thread_id.clone(),
                thread_id,
                project_key: None,
                workspace_root: None,
                provider: None,
                model: None,
                native_session_id: None,
                message_count,
                created_at: None,
                updated_at: None,
                archived: false,
                detail: thread_detail(None, None, message_count),
                outline: TreeOutline::default(),
            });
        }
    }
    Ok(out)
}

/// Steps from one distinct thread id to the next, one index seek each.
fn message_thread_ids(
    reader: &Reader<'_>,
    name: &'static str,
    table: &str,
) -> Result<Vec<String>, Rejection> {
    let fetched_chars = MAX_ID_BYTES + 1;
    let sql = format!(
        "SELECT CAST(substr(min(thread_id), 1, {fetched_chars}) AS TEXT) FROM \"{table}\" WHERE thread_id > ?1"
    );
    let mut ids = Vec::new();
    let mut too_long = 0;
    let mut after = String::new();
    for _ in 0..MAX_IMPORT_THREADS {
        let next: Option<String> = reader
            .content_one(Query { name, sql: &sql }, &[&after], |row| row.get(0))
            .map_err(messages_unreadable)?
            .flatten();
        let Some(id) = next else {
            break;
        };
        after.clone_from(&id);
        if id.len() <= MAX_ID_BYTES {
            ids.push(id);
            continue;
        }
        too_long += 1;
        // Every id sharing a cut prefix is over the limit too, so the walk steps past them all.
        if id.chars().count() == fetched_chars {
            after.push(char::MAX);
        }
    }
    warn_ids_too_long(name, too_long);
    Ok(ids)
}

fn thread_detail(provider: Option<&str>, model: Option<&str>, message_count: u32) -> String {
    let mut parts = Vec::new();
    if let Some(p) = provider {
        parts.push(p.to_owned());
    }
    if let Some(m) = model {
        parts.push(m.to_owned());
    }
    parts.push(format!("{message_count} messages"));
    clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES)
}
