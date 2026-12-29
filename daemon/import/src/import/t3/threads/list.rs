// SPDX-License-Identifier: AGPL-3.0-only
//! The two thread list statements, the only ones that may scan a thread table.

use rusqlite::Row;

use super::super::provider::name;
use super::super::reader::{Query, ReadError, Reader};
use super::super::schema::Schema;
use super::bounds::{Losses, TITLE_BYTES, whole_sql, window_sql};
use super::sql::{
    V2_THREADS, column, id_columns, is_object_sql, json_text, payload_text, relation_sql,
    unset_sql, warn_capped,
};
use super::{MAX_CANDIDATES, V1_THREADS};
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
    pub root: Option<String>,
    pub fork: bool,
    pub workflow_step: bool,
    pub v2: bool,
}

/// The rows of one thread table, read one past the candidate limit.
#[derive(Default)]
pub(super) struct Listing {
    query: &'static str,
    /// Rows read, the ones with an over-long id included.
    found: usize,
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
        let (listed_steps, listed): (Vec<_>, Vec<_>) = listing
            .threads
            .into_iter()
            .partition(|thread| thread.workflow_step);
        let kept = listed.len().min(room);
        room -= kept;
        sizes.push((listing.query, listing.found, listed.len(), kept));
        conversations.extend(listed.into_iter().take(kept));
        steps.push(listed_steps);
    }
    for ((query, found, listed, kept), steps) in sizes.into_iter().zip(steps) {
        let kept_steps = steps.len().min(room);
        room -= kept_steps;
        if found > MAX_CANDIDATES || kept + kept_steps < listed + steps.len() {
            warn_capped("umcode_threads_capped", query, found, kept + kept_steps);
            left += (listed + steps.len() - kept - kept_steps).max(1);
        }
        conversations.extend(steps.into_iter().take(kept_steps));
    }
    (conversations, left)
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

/// The first column flags a row with an over-long id, which is skipped.
fn list(
    reader: &Reader<'_>,
    query: Query<'_>,
    mut map: impl FnMut(&Row<'_>, &Losses) -> rusqlite::Result<Listed>,
) -> Result<Listing, ReadError> {
    let name = query.name;
    let losses = Losses::default();
    let rows = reader.list_threads(query, &[], |row| {
        if row.get::<_, bool>(0)? {
            return Ok(None);
        }
        map(row, &losses).map(Some)
    })?;
    let found = rows.len();
    let threads: Vec<Listed> = rows.into_iter().flatten().collect();
    reader.ids_too_long(name, found - threads.len());
    losses.report(reader, name);
    Ok(Listing {
        query: name,
        found,
        threads,
    })
}

pub(super) fn list_v2(reader: &Reader<'_>, schema: &Schema) -> Result<Listing, Rejection> {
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
            "COALESCE(CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.workflowStep') END, 0)",
        )
    } else {
        ("NULL".to_owned(), "0")
    };
    let ([id, project, provider_thread, instance, root], too_long) = id_columns([
        column(schema, T, "thread_id"),
        column(schema, T, "project_id"),
        column(schema, T, "active_provider_thread_id"),
        payload("$.modelSelection.instanceId"),
        payload("$.lineage.rootThreadId"),
    ]);
    let ([default_provider, provider, model, old_model], long_names) = id_columns([
        column(schema, T, "default_provider"),
        payload("$.modelSelection.provider"),
        payload("$.modelSelection.model"),
        payload("$.model"),
    ]);
    // Lineage wins: a subagent row only speaks for a thread whose own lineage says nothing.
    let sql_with = |unclaimed: &str| {
        format!(
            "SELECT {too_long}, {id}, {project}, {title}, {default_provider}, {provider_thread}, {created}, {updated},
                    {instance}, {provider}, {model}, {old_model}, {root}, {relation}, {step} <> 0, {long_names}
             FROM \"{T}\"
             WHERE {live} AND CASE COALESCE({relation}, '')
               WHEN 'top' THEN 1 WHEN 'fork' THEN 1 WHEN '' THEN {unclaimed} ELSE 0 END
             ORDER BY {step} <> 0, {order} LIMIT {limit}",
            title = window_sql(&column(schema, T, "title"), TITLE_BYTES),
            created = whole_sql(&column(schema, T, "created_at"), TIME_BYTES),
            updated = whole_sql(&column(schema, T, "updated_at"), TIME_BYTES),
            live = live_filters(schema, T).join(" AND "),
            order = newest_first(schema, T),
            limit = MAX_CANDIDATES + 1,
        )
    };
    let map = |row: &Row<'_>, losses: &Losses| {
        losses.names(row, 15)?;
        let relation: Option<String> = row.get(13)?;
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
            root: row
                .get::<_, Option<String>>(12)?
                .filter(|root| !root.trim().is_empty()),
            fork: relation.as_deref() == Some("fork"),
            workflow_step: row.get(14)?,
            v2: true,
        })
    };
    if schema.has("orchestration_v2_projection_subagents", "child_thread_id") {
        let query = Query {
            name: "threads_v2",
            sql: &sql_with(
                "NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_subagents s WHERE s.child_thread_id = orchestration_v2_projection_threads.thread_id)",
            ),
        };
        match list(reader, query, map) {
            // The lineage filter alone still excludes children that record their parent.
            Err(ReadError::NoIndex(_)) => {}
            other => return other.map_err(|_| invalid()),
        }
    }
    let query = Query {
        name: "threads_v2_by_lineage",
        sql: &sql_with("1"),
    };
    list(reader, query, map).map_err(|_| invalid())
}

pub(super) fn list_v1(reader: &Reader<'_>, schema: &Schema) -> Result<Listing, Rejection> {
    const T: &str = V1_THREADS;
    let mut filters = live_filters(schema, T);
    // The V2 row decides about its thread, so one archived or deleted there stays away.
    if schema.has(V2_THREADS, "thread_id") {
        filters.push(format!(
            "NOT EXISTS (SELECT 1 FROM {V2_THREADS} v WHERE v.thread_id = {V1_THREADS}.thread_id)"
        ));
    }
    let selection = if schema.has(T, "model_selection_json") {
        schema.text(T, "model_selection_json")
    } else {
        schema.text(T, "model")
    };
    let ([id, project], too_long) = id_columns([
        column(schema, T, "thread_id"),
        column(schema, T, "project_id"),
    ]);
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
             FROM \"{T}\" WHERE {where_clause} ORDER BY {order} LIMIT {limit}",
        title = window_sql(&column(schema, T, "title"), TITLE_BYTES),
        created = whole_sql(&column(schema, T, "created_at"), TIME_BYTES),
        updated = whole_sql(&column(schema, T, "updated_at"), TIME_BYTES),
        where_clause = filters.join(" AND "),
        order = newest_first(schema, T),
        limit = MAX_CANDIDATES + 1,
    );
    let query = Query {
        name: "threads_v1",
        sql: &sql,
    };
    let mut inline_links = 0;
    let listing = list(reader, query, |row, losses| {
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
            root: None,
            fork: false,
            workflow_step: false,
            v2: false,
        })
    })
    .map_err(|_| invalid())?;
    if inline_links > 0 {
        tracing::warn!(reason = "umcode_prs_unsupported", count = inline_links);
    }
    Ok(listing)
}
