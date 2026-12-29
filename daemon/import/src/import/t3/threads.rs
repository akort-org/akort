// SPDX-License-Identifier: AGPL-3.0-only
//! Thread projection reader.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use serde_json::Value;

use super::provider::{extract_model_from_selection, resolve_provider_info};
use super::schema::Schema;
use super::sqlite::sql_failed;
use crate::error::Rejection;
use crate::import::snapshots::{
    MAX_DETAIL_BYTES, MAX_IMPORT_THREADS, MAX_TITLE_BYTES, MigrationThread, clip_clean,
    non_empty_str, scrub_title,
};
use crate::import::umcode::TreeOutline;
use crate::import::worktree_collapse::{
    CollapsedT3Project, append_workspace_provenance, resolve_t3_thread_project,
};

fn count_thread_messages(
    sql: &Connection,
    schema: &Schema,
    thread_id: &str,
) -> Result<u32, Rejection> {
    // Query `WHERE thread_id = ?1` directly (no CAST) so SQLite uses the thread_id index.
    for (table, stream_col) in [
        ("orchestration_v2_projection_messages", "streaming"),
        ("projection_thread_messages", "is_streaming"),
    ] {
        if !schema.has(table, "thread_id") {
            continue;
        }
        let count: i64 = sql
            .query_row(
                &format!("SELECT COUNT(*) FROM \"{table}\" WHERE thread_id = ?1"),
                [thread_id],
                |row| row.get(0),
            )
            .map_err(sql_failed)?;
        if count <= 0 {
            continue;
        }
        if schema.has(table, "role") {
            let stream_filter = if schema.has(table, stream_col) {
                format!(" AND COALESCE(\"{stream_col}\", 0) = 0")
            } else {
                String::new()
            };
            let has_visible: bool = sql
                .query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM \"{table}\" WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){stream_filter} LIMIT 1)"
                    ),
                    [thread_id],
                    |row| row.get(0),
                )
                .map_err(sql_failed)?;
            if !has_visible {
                continue;
            }
        }
        return Ok(u32::try_from(count).unwrap_or(u32::MAX));
    }
    Ok(0)
}

pub(super) fn read_threads(
    sql: &Connection,
    schema: &Schema,
    project_remap: &HashMap<String, CollapsedT3Project>,
) -> Result<Vec<MigrationThread>, Rejection> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if schema.has("orchestration_v2_projection_threads", "thread_id") {
        const T: &str = "orchestration_v2_projection_threads";
        let mut filters = vec!["thread_id IS NOT NULL".to_owned()];
        if schema.has(T, "deleted_at") {
            filters.push("(deleted_at IS NULL OR trim(CAST(deleted_at AS TEXT)) = '')".into());
        }
        if schema.has(T, "archived_at") {
            filters.push("(archived_at IS NULL OR trim(CAST(archived_at AS TEXT)) = '')".into());
        }
        if schema.has(T, "payload_json") {
            filters.push(
                "(payload_json IS NULL OR NOT json_valid(payload_json) OR json_extract(payload_json, '$.lineage.parentThreadId') IS NULL)".into(),
            );
        }
        if schema.has("orchestration_v2_projection_subagents", "child_thread_id") {
            filters.push(
                "NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_subagents s WHERE s.child_thread_id = orchestration_v2_projection_threads.thread_id)".into(),
            );
        }
        let order = if schema.has(T, "updated_at") {
            "updated_at DESC, thread_id ASC"
        } else {
            "thread_id ASC"
        };
        let query = format!(
            "SELECT CAST(thread_id AS TEXT), {proj}, {title}, {prov}, {apt}, {created}, {updated}, {payload}
                 FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
            proj = schema.text(T, "project_id"),
            title = schema.text(T, "title"),
            prov = schema.text(T, "default_provider"),
            apt = schema.text(T, "active_provider_thread_id"),
            created = schema.text(T, "created_at"),
            updated = schema.text(T, "updated_at"),
            payload = schema.text(T, "payload_json"),
            where_clause = filters.join(" AND "),
            limit = MAX_IMPORT_THREADS * 4,
        );
        let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
        let mut rows = stmt.query([]).map_err(sql_failed)?;
        while let Some(row) = rows.next().map_err(sql_failed)? {
            if out.len() >= MAX_IMPORT_THREADS {
                break;
            }
            let thread_id: String = row.get(0).map_err(sql_failed)?;
            if !seen.insert(thread_id.clone()) {
                continue;
            }
            let message_count = count_thread_messages(sql, schema, &thread_id)?;
            if message_count == 0 {
                continue;
            }
            let project_id: Option<String> = row.get(1).map_err(sql_failed)?;
            let title: Option<String> = row.get(2).map_err(sql_failed)?;
            let default_provider: Option<String> = row.get(3).map_err(sql_failed)?;
            let active_pt_id: Option<String> = row.get(4).map_err(sql_failed)?;
            let created_at: Option<String> = row.get(5).map_err(sql_failed)?;
            let updated_at: Option<String> = row.get(6).map_err(sql_failed)?;
            let payload_json: Option<String> = row.get(7).map_err(sql_failed)?;

            let mut resolved =
                resolve_provider_info(sql, schema, &thread_id, active_pt_id.as_deref())?;
            if let Some(payload) = payload_json.as_deref()
                && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(payload)
            {
                if resolved.model.is_none() {
                    resolved.model = obj
                        .get("modelSelection")
                        .and_then(|s| non_empty_str(s.get("model")))
                        .or_else(|| non_empty_str(obj.get("model")))
                        .map(str::to_owned);
                }
                if resolved.provider.is_none() {
                    resolved.provider = obj
                        .get("modelSelection")
                        .and_then(|s| {
                            non_empty_str(s.get("instanceId"))
                                .or_else(|| non_empty_str(s.get("provider")))
                        })
                        .map(str::to_owned);
                }
            }
            if resolved.provider.is_none() {
                resolved.provider = default_provider.filter(|s| !s.trim().is_empty());
            }
            let (project_key, workspace_root, default_model, dropped_ws) =
                resolve_t3_thread_project(project_id, project_remap);
            if resolved.model.is_none() {
                resolved.model = default_model;
            }
            let title = title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| clip_clean(&scrub_title(s), MAX_TITLE_BYTES))
                .unwrap_or_else(|| thread_id.clone());
            let mut detail = thread_detail(
                resolved.provider.as_deref(),
                resolved.model.as_deref(),
                message_count,
            );
            if let Some(ws) = dropped_ws.as_deref() {
                append_workspace_provenance(&mut detail, ws);
            }
            out.push(MigrationThread {
                source_path: format!("thread:{thread_id}"),
                thread_id,
                title,
                project_key,
                workspace_root,
                provider: resolved.provider,
                model: resolved.model,
                native_session_id: resolved.native_session_id,
                message_count,
                created_at,
                updated_at,
                archived: false,
                detail,
                outline: TreeOutline::default(),
            });
        }
    }

    if out.len() < MAX_IMPORT_THREADS && schema.has("projection_threads", "thread_id") {
        const T: &str = "projection_threads";
        let mut filters = vec!["thread_id IS NOT NULL".to_owned()];
        if schema.has(T, "deleted_at") {
            filters.push("(deleted_at IS NULL OR trim(CAST(deleted_at AS TEXT)) = '')".into());
        }
        if schema.has(T, "archived_at") {
            filters.push("(archived_at IS NULL OR trim(CAST(archived_at AS TEXT)) = '')".into());
        }
        let model_col = if schema.has(T, "model_selection_json") {
            schema.text(T, "model_selection_json")
        } else {
            schema.text(T, "model")
        };
        let order = if schema.has(T, "updated_at") {
            "updated_at DESC, thread_id ASC"
        } else {
            "thread_id ASC"
        };
        let query = format!(
            "SELECT CAST(thread_id AS TEXT), {proj}, {title}, {model_col}, {created}, {updated}
                 FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
            proj = schema.text(T, "project_id"),
            title = schema.text(T, "title"),
            created = schema.text(T, "created_at"),
            updated = schema.text(T, "updated_at"),
            where_clause = filters.join(" AND "),
            limit = MAX_IMPORT_THREADS * 4,
        );
        let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
        let mut rows = stmt.query([]).map_err(sql_failed)?;
        while let Some(row) = rows.next().map_err(sql_failed)? {
            if out.len() >= MAX_IMPORT_THREADS {
                break;
            }
            let thread_id: String = row.get(0).map_err(sql_failed)?;
            if !seen.insert(thread_id.clone()) {
                continue;
            }
            let message_count = count_thread_messages(sql, schema, &thread_id)?;
            if message_count == 0 {
                continue;
            }
            let project_id: Option<String> = row.get(1).map_err(sql_failed)?;
            let title: Option<String> = row.get(2).map_err(sql_failed)?;
            let model_raw: Option<String> = row.get(3).map_err(sql_failed)?;
            let created_at: Option<String> = row.get(4).map_err(sql_failed)?;
            let updated_at: Option<String> = row.get(5).map_err(sql_failed)?;

            let mut resolved = resolve_provider_info(sql, schema, &thread_id, None)?;
            let (sel_prov, sel_model) = extract_model_from_selection(model_raw.as_deref());
            if resolved.provider.is_none() {
                resolved.provider = sel_prov;
            }
            if resolved.model.is_none() {
                resolved.model = sel_model;
            }
            let (project_key, workspace_root, default_model, dropped_ws) =
                resolve_t3_thread_project(project_id, project_remap);
            if resolved.model.is_none() {
                resolved.model = default_model;
            }
            let title = title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| clip_clean(&scrub_title(s), MAX_TITLE_BYTES))
                .unwrap_or_else(|| thread_id.clone());
            let mut detail = thread_detail(
                resolved.provider.as_deref(),
                resolved.model.as_deref(),
                message_count,
            );
            if let Some(ws) = dropped_ws.as_deref() {
                append_workspace_provenance(&mut detail, ws);
            }
            out.push(MigrationThread {
                source_path: format!("thread:{thread_id}"),
                thread_id,
                title,
                project_key,
                workspace_root,
                provider: resolved.provider,
                model: resolved.model,
                native_session_id: resolved.native_session_id,
                message_count,
                created_at,
                updated_at,
                archived: false,
                detail,
                outline: TreeOutline::default(),
            });
        }
    }

    // Message-only schema fallback when neither threads projection table exists.
    if !schema.has_table("orchestration_v2_projection_threads")
        && !schema.has_table("projection_threads")
    {
        for table in [
            "orchestration_v2_projection_messages",
            "projection_thread_messages",
        ] {
            if !schema.has(table, "thread_id") || out.len() >= MAX_IMPORT_THREADS {
                continue;
            }
            let query = format!(
                "SELECT DISTINCT CAST(thread_id AS TEXT) FROM \"{table}\"
                     WHERE thread_id IS NOT NULL ORDER BY thread_id ASC LIMIT {MAX_IMPORT_THREADS}"
            );
            let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
            let mut rows = stmt.query([]).map_err(sql_failed)?;
            while let Some(row) = rows.next().map_err(sql_failed)? {
                if out.len() >= MAX_IMPORT_THREADS {
                    break;
                }
                let thread_id: String = row.get(0).map_err(sql_failed)?;
                if !seen.insert(thread_id.clone()) {
                    continue;
                }
                let message_count = count_thread_messages(sql, schema, &thread_id)?;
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
    }

    Ok(out)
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
