// SPDX-License-Identifier: AGPL-3.0-only
//! Thread projection reader.

pub(super) mod bounds;
mod list;
pub(super) mod sql;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use self::bounds::{MAX_COUNTED_ROWS, count_rows, shown};
use self::list::{Listed, Listing, list_v1, list_v2, merge};
use self::sql::{V2_THREADS, warn_capped};
use super::provider::resolve_provider_info;
use super::reader::{Query, Reader, id_sql, id_too_long_sql, messages_unreadable};
use super::schema::Schema;
use super::turns::{MAX_HIDDEN_ROWS, message_order, visible_sql};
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
const UNTITLED: &str = "Untitled thread";
/// What `count_thread_messages` returns when a thread has more messages than it counts.
const UNCOUNTED: u32 = MAX_COUNTED_ROWS as u32 + 1;

/// The count for an item text; past the counting limit it says so and is no exact number.
pub(in crate::import) fn messages_text(count: u32) -> String {
    if count == 1 {
        return "1 message".to_owned();
    }
    format!("{} messages", shown_count(count))
}

/// A count that is exact only up to the counting limit.
pub(in crate::import) fn shown_count(count: u32) -> String {
    if count >= UNCOUNTED {
        format!("more than {MAX_COUNTED_ROWS}")
    } else {
        count.to_string()
    }
}

/// Messages of a thread, or one over the counting limit; show it through `messages_text`.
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
        let from = format!("FROM \"{table}\" WHERE thread_id = ?1");
        let count = count_rows(reader, name, &from, &[&thread_id]).map_err(messages_unreadable)?;
        if count.rows == 0 {
            continue;
        }
        // The loader could not tell which messages are the newest, so the preview refuses too.
        if message_order(schema, table).is_none() {
            return Err(messages_unreadable(reader.refused(name)));
        }
        if schema.has(table, "role") {
            let sql = format!(
                "SELECT {} {from} LIMIT {}",
                visible_sql(schema, table, stream_col),
                MAX_HIDDEN_ROWS + 1
            );
            let (mut hidden, mut visible) = (0, false);
            reader
                .content_until(Query { name, sql: &sql }, &[&thread_id], |row| {
                    visible = row.get(0)?;
                    hidden += usize::from(!visible);
                    Ok(!visible)
                })
                .map_err(messages_unreadable)?;
            // With more hidden rows than that, the loader stops too and writes a note.
            if !visible && hidden <= MAX_HIDDEN_ROWS {
                continue;
            }
            let unsure = usize::from(!visible);
            let report = reader.report();
            report.lost("umcode_hidden_messages_window", Some(name), unsure);
        }
        return Ok(if count.more {
            UNCOUNTED
        } else {
            count.rows as u32
        });
    }
    Ok(0)
}

/// A thread that may become a mission of its own; it may still hold nothing to import.
pub(super) struct Candidate {
    /// Of the outline only `fork` and `worktree` are set.
    pub thread: MigrationThread,
    /// The thread whose group holds the agents of this one.
    pub group_root: String,
    /// Read from the V2 thread table, the only one with agents, plans and todos.
    pub v2: bool,
}

pub(super) struct Candidates {
    pub threads: Vec<Candidate>,
    /// At least this many more are over the candidate limit.
    pub left: usize,
}

/// Top-level threads and forks, workflow steps last, whether or not they have messages.
pub(super) fn read_candidates(
    reader: &Reader<'_>,
    schema: &Schema,
    project_remap: &HashMap<String, CollapsedT3Project>,
) -> Result<Candidates, Rejection> {
    if !schema.has_table(V2_THREADS) && !schema.has_table(V1_THREADS) {
        return read_message_only_threads(reader, schema);
    }
    let v2 = if schema.has(V2_THREADS, "thread_id") {
        list_v2(reader, schema)?
    } else {
        Listing::default()
    };
    let v1 = if schema.has(V1_THREADS, "thread_id") {
        list_v1(reader, schema)?
    } else {
        Listing::default()
    };
    let (listed, left) = merge([v2, v1]);
    let threads = listed.into_iter().map(|listed| {
        let count = count_thread_messages(reader, schema, &listed.thread_id)?;
        describe(reader, schema, project_remap, listed, count)
    });
    Ok(Candidates {
        threads: threads.collect::<Result<_, _>>()?,
        left,
    })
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
    let project = listed.project_id.as_ref();
    let folder = project.and_then(|id| project_remap.get(id)?.folder.clone());
    let (project_key, workspace_root, default_model, dropped_ws) =
        resolve_t3_thread_project(listed.project_id, project_remap);
    let provider = resolved.provider.or(listed.fallback_provider);
    let model = resolved.model.or(listed.fallback_model).or(default_model);
    let title = listed
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| *title != thread_id)
        .map(|title| clip_clean(&scrub_title(title), MAX_TITLE_BYTES))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| UNTITLED.to_owned());
    let mut detail = thread_detail(provider.as_deref(), model.as_deref(), message_count);
    let worktree = dropped_ws.map(|ws| shown(&ws, MAX_DETAIL_BYTES));
    if let Some(ws) = worktree.as_deref() {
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
        detail,
        outline: TreeOutline {
            fork: listed.fork,
            worktree,
            ..TreeOutline::default()
        },
        folder,
    };
    Ok(Candidate {
        thread,
        group_root,
        v2: listed.v2,
    })
}

/// Message-only schema: neither thread projection table exists.
fn read_message_only_threads(
    reader: &Reader<'_>,
    schema: &Schema,
) -> Result<Candidates, Rejection> {
    let mut out = Vec::new();
    let mut left = 0;
    let mut seen = HashSet::new();
    for (name, table) in [
        ("message_threads_v2", "orchestration_v2_projection_messages"),
        ("message_threads_v1", "projection_thread_messages"),
    ] {
        if !schema.has(table, "thread_id") {
            continue;
        }
        let (ids, more) = message_thread_ids(reader, name, table)?;
        left += usize::from(more);
        for thread_id in ids {
            if !seen.insert(thread_id.clone()) {
                continue;
            }
            let message_count = count_thread_messages(reader, schema, &thread_id)?;
            let group_root = thread_id.clone();
            let thread = MigrationThread {
                source_path: format!("thread:{thread_id}"),
                title: UNTITLED.to_owned(),
                thread_id,
                project_key: None,
                workspace_root: None,
                provider: None,
                model: None,
                native_session_id: None,
                message_count,
                created_at: None,
                updated_at: None,
                detail: thread_detail(None, None, message_count),
                outline: TreeOutline::default(),
                folder: None,
            };
            out.push(Candidate {
                thread,
                group_root,
                v2: false,
            });
        }
    }
    Ok(Candidates { threads: out, left })
}

/// Steps from one readable thread id to the next, one index seek each, and whether more follow.
fn message_thread_ids(
    reader: &Reader<'_>,
    name: &'static str,
    table: &str,
) -> Result<(Vec<String>, bool), Rejection> {
    let long = id_too_long_sql(&["thread_id".to_owned()]);
    let next_sql = format!(
        "SELECT {} FROM \"{table}\" WHERE thread_id > ?1 AND typeof(thread_id) = 'text' AND NOT {long}
         ORDER BY thread_id LIMIT 1",
        id_sql("thread_id")
    );
    // No readable id lies between two steps, so each group here is one skipped id.
    let skipped_sql = format!(
        "SELECT 1 FROM \"{table}\" WHERE thread_id > ?1 AND (?2 IS NULL OR thread_id < ?2)
         GROUP BY thread_id LIMIT {MAX_IMPORT_THREADS}"
    );
    let mut ids: Vec<String> = Vec::new();
    let mut skipped = 0;
    let mut more = false;
    loop {
        let after = ids.last().map_or("", String::as_str);
        let next: Option<String> = reader
            .content_one(
                Query {
                    name,
                    sql: &next_sql,
                },
                &[&after],
                |row| row.get(0),
            )
            .map_err(messages_unreadable)?;
        let query = Query {
            name,
            sql: &skipped_sql,
        };
        skipped += reader
            .content_rows(query, &[&after, &next], |_| Ok(()))
            .map_err(messages_unreadable)?
            .len();
        let Some(id) = next else {
            break;
        };
        if ids.len() == MAX_CANDIDATES {
            warn_capped("umcode_threads_capped", name, ids.len() + 1, ids.len());
            more = true;
            break;
        }
        ids.push(id);
    }
    reader.ids_too_long(name, skipped);
    Ok((ids, more))
}

fn thread_detail(provider: Option<&str>, model: Option<&str>, message_count: u32) -> String {
    let names = [provider, model].into_iter().flatten();
    let mut parts: Vec<String> = names.map(|name| shown(name, MAX_DETAIL_BYTES)).collect();
    parts.push(messages_text(message_count));
    clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES)
}
