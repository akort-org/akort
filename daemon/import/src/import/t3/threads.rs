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
pub(super) use self::list::{live_filters, ranked_ids_sql};
use self::sql::{V2_THREADS, warn_capped};
use super::assemble::Source;
use super::provider::resolve_provider_info;
use super::reader::{Query, Reader, id_sql, id_too_long_sql, messages_unreadable};
use super::schema::Schema;
use super::turns::choose_source;
use crate::error::Rejection;
use crate::import::envelope::thread_title;
use crate::import::snapshots::{MAX_DETAIL_BYTES, MAX_IMPORT_THREADS, MigrationThread, clip_clean};
use crate::import::umcode::TreeOutline;
use crate::import::worktree_collapse::{
    CollapsedT3Project, append_workspace_provenance, resolve_t3_thread_project,
};

const V1_THREADS: &str = "projection_threads";
pub(super) const MAX_CANDIDATES: usize = MAX_IMPORT_THREADS * 4;
/// Threads one list passes in one table, hidden ones included; the family index reads no more.
pub(super) const MAX_WALKED: usize = 100_000;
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
    let Some(chosen) = choose_source(reader, schema, thread_id, 0)? else {
        return Ok(0);
    };
    let name = chosen.source.count_name;
    let report = reader.report();
    report.lost(
        "umcode_hidden_messages_window",
        Some(name),
        usize::from(chosen.unsure),
    );
    let count = count_rows(reader, name, &chosen.source.from, &[&thread_id])
        .map_err(messages_unreadable)?;
    Ok(if count.more {
        UNCOUNTED
    } else {
        count.rows as u32
    })
}

/// A thread that may become a mission of its own; it may still hold nothing to import.
pub(super) struct Candidate {
    /// Of the outline only `fork` and `worktree` are set.
    pub thread: MigrationThread,
}

pub(super) struct Candidates {
    pub threads: Vec<Candidate>,
    /// At least this many more are over the candidate limit.
    pub left: usize,
}

/// Top-level threads and forks, workflow steps last, whether or not they have messages.
pub(super) fn read_candidates(
    cx: &Source<'_>,
    project_remap: &HashMap<String, CollapsedT3Project>,
) -> Result<Candidates, Rejection> {
    let schema = cx.schema;
    if !schema.has_table(V2_THREADS) && !schema.has_table(V1_THREADS) {
        return read_message_only_threads(cx);
    }
    let v2 = if schema.has(V2_THREADS, "thread_id") {
        list_v2(cx)?
    } else {
        Listing::default()
    };
    let v1 = if schema.has(V1_THREADS, "thread_id") {
        list_v1(cx)?
    } else {
        Listing::default()
    };
    let (listed, left) = merge([v2, v1]);
    let threads = listed.into_iter().map(|listed| {
        let count = count_thread_messages(cx.main, schema, &listed.thread_id)?;
        describe(cx.main, schema, project_remap, listed, count)
    });
    Ok(Candidates {
        threads: threads.collect::<Result<_, _>>()?,
        left,
    })
}

/// Threads left out because unread evidence could make them children.
fn report_ambiguous(reader: &Reader<'_>, query: &'static str, count: usize) {
    let report = reader.report();
    report.lost("umcode_thread_ambiguous", Some(query), count);
}

fn warn_walk_capped(query: &'static str, passed: usize) {
    warn_capped("umcode_thread_walk_capped", query, passed + 1, passed);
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
        .and_then(thread_title)
        .unwrap_or_else(|| UNTITLED.to_owned());
    let worktree = dropped_ws.map(|ws| shown(&ws, MAX_DETAIL_BYTES));
    let detail = root_detail(
        provider.as_deref(),
        model.as_deref(),
        message_count,
        worktree.as_deref(),
    );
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
    Ok(Candidate { thread })
}

/// Message-only schema: neither thread projection table exists.
fn read_message_only_threads(cx: &Source<'_>) -> Result<Candidates, Rejection> {
    let mut out = Vec::new();
    let mut left = 0;
    let mut seen = HashSet::new();
    for (name, table) in [
        ("message_threads_v2", "orchestration_v2_projection_messages"),
        ("message_threads_v1", "projection_thread_messages"),
    ] {
        if !cx.schema.has(table, "thread_id") {
            continue;
        }
        let (ids, more) = message_thread_ids(cx, name, table, MAX_WALKED)?;
        left += usize::from(more);
        for thread_id in ids {
            if !seen.insert(thread_id.clone()) {
                continue;
            }
            let message_count = count_thread_messages(cx.main, cx.schema, &thread_id)?;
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
            out.push(Candidate { thread });
        }
    }
    Ok(Candidates { threads: out, left })
}

/// The first readable thread id after `?1` in a message table.
pub(super) fn next_message_thread_sql(table: &str) -> String {
    format!(
        "SELECT {} FROM \"{table}\" WHERE thread_id > ?1 AND typeof(thread_id) = 'text' AND NOT {}
         ORDER BY thread_id LIMIT 1",
        id_sql("thread_id"),
        id_too_long_sql(&["thread_id".to_owned()])
    )
}

/// Seeks from one readable thread id to the next, past hidden ones, and says whether a limit left more.
fn message_thread_ids(
    cx: &Source<'_>,
    name: &'static str,
    table: &str,
    max_walked: usize,
) -> Result<(Vec<String>, bool), Rejection> {
    let reader = cx.main;
    let next_sql = next_message_thread_sql(table);
    // No readable id lies between two steps, so each group here is one skipped id.
    let skipped_sql = format!(
        "SELECT 1 FROM \"{table}\" WHERE thread_id > ?1 AND (?2 IS NULL OR thread_id < ?2)
         GROUP BY thread_id LIMIT {MAX_IMPORT_THREADS}"
    );
    let mut ids: Vec<String> = Vec::new();
    let mut after = String::new();
    let (mut walked, mut skipped, mut ambiguous) = (0, 0, 0);
    let mut more = false;
    loop {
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
        if walked == max_walked {
            warn_walk_capped(name, walked);
            more = true;
            break;
        }
        walked += 1;
        after.clone_from(&id);
        if cx.family.is_child(&id) {
            continue;
        }
        if cx.family.is_ambiguous(&id) {
            ambiguous += 1;
            continue;
        }
        if ids.len() == MAX_CANDIDATES {
            warn_capped("umcode_threads_capped", name, ids.len() + 1, ids.len());
            more = true;
            break;
        }
        ids.push(id);
    }
    report_ambiguous(reader, name, ambiguous);
    reader.ids_too_long(name, skipped);
    Ok((ids, more))
}

/// The item detail of a thread without a tree.
pub(super) fn root_detail(
    provider: Option<&str>,
    model: Option<&str>,
    message_count: u32,
    worktree: Option<&str>,
) -> String {
    let mut detail = thread_detail(provider, model, message_count);
    if let Some(worktree) = worktree {
        append_workspace_provenance(&mut detail, worktree);
    }
    detail
}

fn thread_detail(provider: Option<&str>, model: Option<&str>, message_count: u32) -> String {
    let names = [provider, model].into_iter().flatten();
    let mut parts: Vec<String> = names.map(|name| shown(name, MAX_DETAIL_BYTES)).collect();
    parts.push(messages_text(message_count));
    clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES)
}
