// SPDX-License-Identifier: AGPL-3.0-only
//! What a preview scan keeps for the commit, and how the commit reads the selected threads again.

use std::collections::{HashMap, HashSet};

use super::assemble::{Source, Surveyed};
use super::databases::Databases;
use super::family::{RowSource, is_named_child};
use super::fork_db::ForkShape;
use super::owned::with_sessions_of;
use super::provider::resolve_provider_info;
use super::reader::{Query, ReadError};
use super::threads::bounds::whole_sql;
use super::threads::sql::{V2_THREADS, column, id_columns, relation_sql};
use super::threads::{count_thread_messages, live_filters, root_detail};
use crate::error::Rejection;
use crate::import::commit::tree::tree_detail;
use crate::import::consistency::unread;
use crate::import::snapshots::MigrationThread;
use crate::import::umcode::SkippedMarker;
use crate::import::worktree_collapse::{CollapsedT3Project, resolve_t3_thread_project};

const V1_THREADS: &str = "projection_threads";
const TIME_BYTES: usize = 64;

/// The survey of one scan; an agent that starts after it is not added by a commit that uses it.
pub(in crate::import) struct Kept {
    pub(super) version: String,
    databases: Databases,
    fork_shape: Option<ForkShape>,
    pub(super) surveyed: Surveyed,
    /// The notices of the survey, without those of files that the commit reads again.
    pub(super) markers: Vec<SkippedMarker>,
    /// A read of the main database failed, which the preview has shown.
    pub(super) had_failures: bool,
    /// Every listed thread by id.
    rows: HashMap<String, ThreadRow>,
}

/// What may not change in the row of a thread between preview and commit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadRow {
    source: RowSource,
    relation: Option<String>,
    is_readable: bool,
}

struct Current {
    row: ThreadRow,
    /// Neither deleted, archived nor settled.
    is_live: bool,
    project_id: Option<String>,
    provider_thread: Option<String>,
    updated_at: Option<String>,
}

impl Kept {
    /// None when a thread row cannot be read, so that the commit scans again.
    pub(super) fn new(
        cx: &Source<'_>,
        surveyed: Surveyed,
        markers: Vec<SkippedMarker>,
        version: String,
        databases: Databases,
    ) -> Option<Self> {
        let had_failures = cx.main.failed_any();
        let not_kept = |cause: &'static str| {
            tracing::info!(reason = "umcode_scan_not_kept", cause);
        };
        // A lookup that has no index fails for every thread, and would only refuse the commit.
        if let Some(id) = surveyed.thread_ids().next()
            && (is_named_child(cx, id).is_err() || with_sessions_of(cx, &[id], Vec::new()).is_err())
        {
            not_kept("lookup_unread");
            return None;
        }
        let mut rows = HashMap::new();
        for id in surveyed.thread_ids() {
            let Ok(Some(now)) = read_row(cx, id) else {
                not_kept("thread_row_unread");
                return None;
            };
            rows.insert(id.to_owned(), now.row);
        }
        Some(Self {
            version,
            databases,
            fork_shape: cx.fork.as_ref().map(|fork| fork.shape),
            surveyed,
            markers,
            had_failures,
            rows,
        })
    }

    pub(in crate::import) fn databases(&self) -> Databases {
        self.databases
    }

    /// Why the survey cannot stand for what is open now.
    pub(super) fn mismatch(
        &self,
        cx: &Source<'_>,
        version: &str,
        databases: Databases,
    ) -> Option<&'static str> {
        if self.databases != databases {
            return Some("database_replaced");
        }
        let now = cx.fork.as_ref().map(|fork| fork.shape);
        // A fork database that cannot be opened any more is a notice, which the commit compares.
        let same_fork = now.is_none() || now == self.fork_shape;
        (version != self.version || !same_fork).then_some("schema_changed")
    }

    /// The listed threads with `selected` as they are now; one that is gone is left out, which refuses it as drifted.
    pub(super) fn threads(
        &self,
        cx: &Source<'_>,
        selected: &[&str],
        project_remap: &HashMap<String, CollapsedT3Project>,
    ) -> Result<Vec<MigrationThread>, Rejection> {
        let selected: HashSet<&str> = selected.iter().copied().collect();
        let mut threads = Vec::new();
        for mut thread in self.surveyed.listing().threads {
            let id = thread.thread_id.clone();
            if !selected.contains(id.as_str()) {
                threads.push(thread);
                continue;
            }
            let now = read_row(cx, &id).map_err(|_| unread())?;
            let now = now.filter(|now| now.is_live && self.rows.get(&id) == Some(&now.row));
            let Some(now) = now else {
                continue;
            };
            let is_fork = now.row.relation.as_deref() == Some("fork");
            if !is_fork && is_named_child(cx, &id).map_err(|_| unread())? {
                continue;
            }
            let messages = count_thread_messages(cx.main, cx.schema, &id)?;
            if messages == 0 && thread.outline.is_empty() {
                continue;
            }
            let provider_thread = now.provider_thread.as_deref();
            let info = resolve_provider_info(cx.main, cx.schema, &id, provider_thread)?;
            thread.provider = info.provider.or(thread.provider);
            thread.model = info.model.or(thread.model);
            thread.native_session_id = info.native_session_id.or(thread.native_session_id);
            thread.updated_at = now.updated_at.or(thread.updated_at);
            recount(&mut thread, messages);
            let project = now.project_id.as_ref();
            thread.folder = project.and_then(|id| project_remap.get(id)?.folder.clone());
            (thread.project_key, thread.workspace_root, ..) =
                resolve_t3_thread_project(now.project_id, project_remap);
            threads.push(thread);
        }
        Ok(threads)
    }
}

fn recount(thread: &mut MigrationThread, messages: u32) {
    thread.message_count = messages;
    thread.detail = if thread.outline.is_empty() {
        let (provider, model) = (thread.provider.as_deref(), thread.model.as_deref());
        root_detail(
            provider,
            model,
            messages,
            thread.outline.worktree.as_deref(),
        )
    } else {
        tree_detail(&thread.outline, messages, thread)
    };
}

/// The row that decides about a thread, V2 before V1, by primary key; None when there is none.
fn read_row(cx: &Source<'_>, id: &str) -> Result<Option<Current>, ReadError> {
    let tables = [
        (RowSource::V2, V2_THREADS, "kept_thread_v2"),
        (RowSource::V1, V1_THREADS, "kept_thread_v1"),
    ];
    let schema = cx.schema;
    if !tables.iter().any(|(_, table, _)| schema.has_table(table)) {
        // Its messages are all there is, and the caller counts them.
        return Ok(Some(Current {
            row: ThreadRow {
                source: RowSource::Messages,
                relation: None,
                is_readable: true,
            },
            is_live: true,
            project_id: None,
            provider_thread: None,
            updated_at: None,
        }));
    }
    for (source, table, name) in tables {
        if !schema.has(table, "thread_id") {
            continue;
        }
        let has_payload = source == RowSource::V2 && schema.has(table, "payload_json");
        let (relation, readable) = if has_payload {
            (relation_sql(), "COALESCE(json_valid(payload_json), 0)")
        } else {
            ("NULL".to_owned(), "1")
        };
        let ([project, provider_thread], too_long) = id_columns([
            column(schema, table, "project_id"),
            column(schema, table, "active_provider_thread_id"),
        ]);
        let sql = format!(
            "SELECT {live} AND NOT {too_long}, {project}, {relation}, {readable}, {provider_thread}, {updated}
             FROM \"{table}\" WHERE thread_id = ?1",
            live = live_filters(schema, table).join(" AND "),
            updated = whole_sql(&column(schema, table, "updated_at"), TIME_BYTES),
        );
        let found = cx.main.one(Query { name, sql: &sql }, &[&id], |row| {
            Ok(Current {
                row: ThreadRow {
                    source,
                    relation: row.get(2)?,
                    is_readable: row.get(3)?,
                },
                is_live: row.get(0)?,
                project_id: row.get(1)?,
                provider_thread: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}
