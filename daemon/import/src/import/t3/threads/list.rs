// SPDX-License-Identifier: AGPL-3.0-only
//! The two thread list statements, the only ones that may scan a thread table.

use rusqlite::Row;

use super::super::assemble::Source;
use super::super::family::RowSource;
use super::super::provider::name;
use super::super::reader::{Query, ReadError};
use super::super::schema::Schema;
use super::bounds::{Losses, TITLE_BYTES, whole_sql, window_sql};
use super::sql::{
    V2_THREADS, column, id_columns, is_object_sql, json_text, payload_text, relation_sql,
    settled_sql, unset_sql, warn_capped,
};
use super::{MAX_CANDIDATES, MAX_WALKED, V1_THREADS, report_ambiguous, warn_walk_capped};
use crate::error::{Rejection, invalid};

const TIME_BYTES: usize = 64;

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
    pub fork: bool,
    pub workflow_step: bool,
}

/// The top-level threads of one table, read one past the candidate limit.
#[derive(Default)]
pub(super) struct Listing {
    query: &'static str,
    /// The table has more rows than one list reads.
    cut: bool,
    pub threads: Vec<Listed>,
}

/// Every conversation of both tables comes before any workflow step, with at least how many were left out.
pub(super) fn merge(listings: [Listing; 2]) -> (Vec<Listed>, usize) {
    let mut left = 0;
    let mut room = MAX_CANDIDATES;
    let mut conversations = Vec::new();
    let mut steps = Vec::new();
    let mut sizes = Vec::new();
    for listing in listings {
        left += usize::from(listing.cut);
        let (listed_steps, listed): (Vec<_>, Vec<_>) = listing
            .threads
            .into_iter()
            .partition(|thread| thread.workflow_step);
        let kept = listed.len().min(room);
        room -= kept;
        sizes.push((listing.query, listed.len(), kept));
        conversations.extend(listed.into_iter().take(kept));
        steps.push(listed_steps);
    }
    for ((query, listed, kept), steps) in sizes.into_iter().zip(steps) {
        let kept_steps = steps.len().min(room);
        room -= kept_steps;
        let (found, kept) = (listed + steps.len(), kept + kept_steps);
        if kept < found {
            warn_capped("umcode_threads_capped", query, found, kept);
            left += found - kept;
        }
        conversations.extend(steps.into_iter().take(kept_steps));
    }
    (conversations, left)
}

/// What makes a listed thread neither deleted, archived nor settled; no filter is ever NULL.
pub(in super::super) fn live_filters(schema: &Schema, table: &str) -> Vec<String> {
    let mut filters = vec!["thread_id IS NOT NULL".to_owned()];
    for column in ["deleted_at", "archived_at"] {
        if schema.has(table, column) {
            filters.push(unset_sql(column));
        }
    }
    if table == V2_THREADS && schema.has(table, "payload_json") {
        filters.push(format!("NOT ({})", settled_sql()));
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

/// Lists what the family index calls no child; column 0 flags an over-long id, column 1 is the thread id.
fn list(
    cx: &Source<'_>,
    query: Query<'_>,
    mut map: impl FnMut(&Row<'_>, &Losses) -> rusqlite::Result<Listed>,
) -> Result<Listing, ReadError> {
    let name = query.name;
    let losses = Losses::default();
    let (mut read, mut too_long, mut ambiguous) = (0, 0, 0);
    let mut threads = Vec::new();
    // A limit in the statement also bounds the sort before the first row.
    let sql = format!("{} LIMIT {}", query.sql, MAX_WALKED + 1);
    cx.main
        .list_threads_until(Query { name, sql: &sql }, &[], |row| {
            read += 1;
            if read > MAX_WALKED {
                return Ok(false);
            }
            if row.get::<_, bool>(0)? {
                too_long += 1;
                return Ok(true);
            }
            let id: String = row.get(1)?;
            if cx.family.is_child(&id) {
                return Ok(true);
            }
            if cx.family.is_ambiguous(&id) {
                ambiguous += 1;
                return Ok(true);
            }
            threads.push(map(row, &losses)?);
            Ok(threads.len() <= MAX_CANDIDATES)
        })?;
    cx.main.ids_too_long(name, too_long);
    report_ambiguous(cx.main, name, ambiguous);
    losses.report(cx.main, name);
    let cut = read > MAX_WALKED;
    if cut {
        warn_walk_capped(name, MAX_WALKED);
    }
    Ok(Listing {
        query: name,
        cut,
        threads,
    })
}

/// The name and the unlimited statement of a list, with the flag and the id only, or None without its table.
pub(in super::super) fn ranked_ids_sql(
    schema: &Schema,
    source: RowSource,
) -> Option<(&'static str, String)> {
    let (table, name) = match source {
        RowSource::V2 => (V2_THREADS, "family_list_v2"),
        RowSource::V1 => (V1_THREADS, "family_list_v1"),
        RowSource::Messages => return None,
    };
    if !schema.has(table, "thread_id") {
        return None;
    }
    let (id, too_long, rows) = if source == RowSource::V2 {
        let ([id, ..], too_long) = v2_ids(schema);
        (id, too_long, v2_rows(schema))
    } else {
        let ([id, ..], too_long) = v1_ids(schema);
        (id, too_long, v1_rows(schema))
    };
    Some((name, format!("SELECT {too_long}, {id} {rows}")))
}

/// The thread, project, provider thread and provider instance, and the check for an over-long one.
fn v2_ids(schema: &Schema) -> ([String; 4], String) {
    const T: &str = V2_THREADS;
    let instance = if schema.has(T, "payload_json") {
        payload_text("$.modelSelection.instanceId")
    } else {
        "NULL".to_owned()
    };
    id_columns([
        column(schema, T, "thread_id"),
        column(schema, T, "project_id"),
        column(schema, T, "active_provider_thread_id"),
        instance,
    ])
}

/// The thread and project, and the check for an over-long one.
fn v1_ids(schema: &Schema) -> ([String; 2], String) {
    const T: &str = V1_THREADS;
    id_columns([
        column(schema, T, "thread_id"),
        column(schema, T, "project_id"),
    ])
}

fn v2_step(schema: &Schema) -> &'static str {
    if schema.has(V2_THREADS, "payload_json") {
        "COALESCE(CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.workflowStep') END, 0)"
    } else {
        "0"
    }
}

/// The rows of the V2 list in its order.
fn v2_rows(schema: &Schema) -> String {
    const T: &str = V2_THREADS;
    format!(
        "FROM \"{T}\" WHERE {} ORDER BY {} <> 0, {}",
        live_filters(schema, T).join(" AND "),
        v2_step(schema),
        newest_first(schema, T)
    )
}

/// The rows of the V1 list in its order.
fn v1_rows(schema: &Schema) -> String {
    const T: &str = V1_THREADS;
    let mut filters = live_filters(schema, T);
    // The V2 row decides about its thread, so one archived or deleted there stays away.
    if schema.has(V2_THREADS, "thread_id") {
        filters.push(format!(
            "NOT EXISTS (SELECT 1 FROM {V2_THREADS} v WHERE v.thread_id = {V1_THREADS}.thread_id)"
        ));
    }
    format!(
        "FROM \"{T}\" WHERE {} ORDER BY {}",
        filters.join(" AND "),
        newest_first(schema, T)
    )
}

pub(super) fn list_v2(cx: &Source<'_>) -> Result<Listing, Rejection> {
    const T: &str = V2_THREADS;
    let schema = cx.schema;
    let has_payload = schema.has(T, "payload_json");
    let payload = |path: &str| {
        if has_payload {
            payload_text(path)
        } else {
            "NULL".to_owned()
        }
    };
    let relation = if has_payload {
        relation_sql()
    } else {
        "NULL".to_owned()
    };
    let ([id, project, provider_thread, instance], too_long) = v2_ids(schema);
    let ([default_provider, provider, model, old_model], long_names) = id_columns([
        column(schema, T, "default_provider"),
        payload("$.modelSelection.provider"),
        payload("$.modelSelection.model"),
        payload("$.model"),
    ]);
    let sql = format!(
        "SELECT {too_long}, {id}, {project}, {title}, {default_provider}, {provider_thread}, {created}, {updated},
                {instance}, {provider}, {model}, {old_model}, {relation}, {step} <> 0, {long_names}
         {rows}",
        step = v2_step(schema),
        title = window_sql(&column(schema, T, "title"), TITLE_BYTES),
        created = whole_sql(&column(schema, T, "created_at"), TIME_BYTES),
        updated = whole_sql(&column(schema, T, "updated_at"), TIME_BYTES),
        rows = v2_rows(schema),
    );
    let query = Query {
        name: "threads_v2",
        sql: &sql,
    };
    let listing = list(cx, query, |row, losses| {
        losses.names(row, 14)?;
        let relation: Option<String> = row.get(12)?;
        Ok(Listed {
            thread_id: row.get(1)?,
            project_id: row.get(2)?,
            title: losses.title(row, 3)?,
            provider_thread: row.get(5)?,
            created_at: row.get(6)?,
            updated_at: row.get(7)?,
            fallback_provider: name(row.get(8)?)
                .or(name(row.get(9)?))
                .or(name(row.get(4)?)),
            fallback_model: name(row.get(10)?).or(name(row.get(11)?)),
            fork: relation.as_deref() == Some("fork"),
            workflow_step: row.get(13)?,
        })
    })
    .map_err(|_| invalid())?;
    let settled = cx.family.settled_tops();
    if settled > 0 {
        tracing::info!(
            reason = "umcode_settled_threads_skipped",
            count = settled,
            "Skipped settled top-level Umcode threads during import"
        );
    }
    Ok(listing)
}

pub(super) fn list_v1(cx: &Source<'_>) -> Result<Listing, Rejection> {
    const T: &str = V1_THREADS;
    let schema = cx.schema;
    let selection = if schema.has(T, "model_selection_json") {
        schema.text(T, "model_selection_json")
    } else {
        schema.text(T, "model")
    };
    let ([id, project], too_long) = v1_ids(schema);
    // A selection that is no JSON object is the bare model name of an old version.
    let ([instance, provider, model, bare], long_names) = id_columns([
        json_text(&selection, "$.instanceId"),
        json_text(&selection, "$.provider"),
        json_text(&selection, "$.model"),
        format!(
            "CASE WHEN NOT ({}) THEN {selection} END",
            is_object_sql(&selection)
        ),
    ]);
    // Umcode kept one link inline before migration 50 moved the links into their own table.
    let inline_link = if schema.has(T, "linked_pull_request_json")
        && !schema.has_table("projection_thread_pull_requests")
    {
        is_object_sql("linked_pull_request_json")
    } else {
        "0".to_owned()
    };
    let sql = format!(
        "SELECT {too_long}, {id}, {project}, {title}, {created}, {updated},
                {instance}, {provider}, {model}, {bare}, {long_names}, {inline_link}
         {rows}",
        title = window_sql(&column(schema, T, "title"), TITLE_BYTES),
        created = whole_sql(&column(schema, T, "created_at"), TIME_BYTES),
        updated = whole_sql(&column(schema, T, "updated_at"), TIME_BYTES),
        rows = v1_rows(schema),
    );
    let query = Query {
        name: "threads_v1",
        sql: &sql,
    };
    let mut inline_links = 0;
    let listing = list(cx, query, |row, losses| {
        losses.names(row, 10)?;
        inline_links += usize::from(row.get::<_, bool>(11)?);
        Ok(Listed {
            thread_id: row.get(1)?,
            project_id: row.get(2)?,
            title: losses.title(row, 3)?,
            provider_thread: None,
            created_at: row.get(4)?,
            updated_at: row.get(5)?,
            fallback_provider: name(row.get(6)?).or(name(row.get(7)?)),
            fallback_model: name(row.get(8)?).or(name(row.get(9)?)),
            fork: false,
            workflow_step: false,
        })
    })
    .map_err(|_| invalid())?;
    if inline_links > 0 {
        tracing::warn!(reason = "umcode_prs_unsupported", count = inline_links);
    }
    Ok(listing)
}
