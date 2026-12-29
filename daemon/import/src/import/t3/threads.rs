// SPDX-License-Identifier: AGPL-3.0-only
//! Thread projection reader.

mod list;
pub(super) mod sql;

use std::collections::{HashMap, HashSet};

use self::list::{Listed, list_v1, list_v2};
use self::sql::{V2_THREADS, warn_capped};
use super::provider::resolve_provider_info;
use super::reader::{MAX_ID_BYTES, Query, Reader, messages_unreadable, warn_ids_too_long};
use super::schema::Schema;
use crate::error::Rejection;
use crate::import::snapshots::{
    MAX_DETAIL_BYTES, MAX_IMPORT_THREADS, MAX_TITLE_BYTES, MigrationThread, clip_clean, scrub_title,
};
use crate::import::umcode::TreeOutline;
use crate::import::worktree_collapse::{
    CollapsedT3Project, append_workspace_provenance, resolve_t3_thread_project,
};

const V1_THREADS: &str = "projection_threads";
const MAX_CANDIDATES: usize = MAX_IMPORT_THREADS * 4;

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

/// A thread that may become a mission of its own; it may still hold nothing to import.
pub(super) struct Candidate {
    /// `outline.fork` is set; every other count is left to the caller.
    pub thread: MigrationThread,
    /// The thread whose group holds the agents of this one.
    #[allow(dead_code)]
    pub group_root: String,
}

/// Top-level threads and forks, workflow steps last, whether or not they have messages.
pub(super) fn read_candidates(
    reader: &Reader<'_>,
    schema: &Schema,
    project_remap: &HashMap<String, CollapsedT3Project>,
) -> Result<Vec<Candidate>, Rejection> {
    if !schema.has_table(V2_THREADS) && !schema.has_table(V1_THREADS) {
        return read_message_only_threads(reader, schema);
    }
    let mut listed = Vec::new();
    if schema.has(V2_THREADS, "thread_id") {
        listed = list_v2(reader, schema, MAX_CANDIDATES)?;
    }
    if schema.has(V1_THREADS, "thread_id") {
        listed.extend(list_v1(reader, schema, MAX_CANDIDATES - listed.len())?);
    }
    listed
        .into_iter()
        .map(|listed| {
            let count = count_thread_messages(reader, schema, &listed.thread_id)?;
            describe(reader, schema, project_remap, listed, count)
        })
        .collect()
}

/// The candidates imported without their trees: conversations with messages, no forks.
pub(super) fn read_threads(
    reader: &Reader<'_>,
    schema: &Schema,
    project_remap: &HashMap<String, CollapsedT3Project>,
) -> Result<Vec<MigrationThread>, Rejection> {
    let mut threads: Vec<MigrationThread> = read_candidates(reader, schema, project_remap)?
        .into_iter()
        .map(|candidate| candidate.thread)
        .filter(|thread| thread.message_count > 0 && !thread.outline.fork)
        .collect();
    let found = threads.len();
    if found > MAX_IMPORT_THREADS {
        threads.truncate(MAX_IMPORT_THREADS);
        warn_capped(
            "umcode_threads_capped",
            "threads",
            found,
            MAX_IMPORT_THREADS,
        );
    }
    Ok(threads)
}

fn describe(
    reader: &Reader<'_>,
    schema: &Schema,
    project_remap: &HashMap<String, CollapsedT3Project>,
    listed: Listed,
    message_count: u32,
) -> Result<Candidate, Rejection> {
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
    let group_root = listed.root.unwrap_or_else(|| thread_id.clone());
    let thread = MigrationThread {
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
        outline: TreeOutline {
            fork: listed.fork,
            ..TreeOutline::default()
        },
    };
    Ok(Candidate { thread, group_root })
}

/// Message-only schema: neither thread projection table exists.
fn read_message_only_threads(
    reader: &Reader<'_>,
    schema: &Schema,
) -> Result<Vec<Candidate>, Rejection> {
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
            if !seen.insert(thread_id.clone()) {
                continue;
            }
            let message_count = count_thread_messages(reader, schema, &thread_id)?;
            let group_root = thread_id.clone();
            let thread = MigrationThread {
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
            };
            out.push(Candidate { thread, group_root });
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
    for step in 0..=MAX_IMPORT_THREADS {
        let next: Option<String> = reader
            .content_one(Query { name, sql: &sql }, &[&after], |row| row.get(0))
            .map_err(messages_unreadable)?
            .flatten();
        let Some(id) = next else {
            break;
        };
        if step == MAX_IMPORT_THREADS {
            warn_capped("umcode_threads_capped", name, step + 1, ids.len());
            break;
        }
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
