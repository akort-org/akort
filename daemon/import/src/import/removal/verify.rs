// SPDX-License-Identifier: AGPL-3.0-only
//! Refuses a removal once anything the import created was changed, rebound or gained work.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use akort_proto::v1;
use prost::Message;
use rusqlite::{Connection, params};

use super::footprint::{Footprint, foreign_references};
use crate::docs::{REPO_BINDING_KIND, bound_root};
use crate::error::{DaemonError, Rejection, gate_blocked, unsupported};
use crate::harness::session_store::{MIGRATED_THREAD_META_PREFIX, MigratedThreadMeta};
use crate::harness::workspace::DIR_BINDING_KIND;
use crate::import::commit::tree::{initial_agent_meta, initial_mission_meta, initial_node_meta};
use crate::import::source::SourceKind;
use crate::import::store::{ImportRecord, ImportRow};
use crate::import::{
    AGENTS, IMPORT_THREAD_PREFIX, MCP_SERVERS, MISSIONS, PINS, PROJECTS, TRANSCRIPT,
};
use crate::state::Entity;
use crate::storage::{Tx, codec};

/// The stored revision of every created transcript row, `None` while it was not found.
pub(super) type StoredRows<'a> = HashMap<&'a str, Option<u64>>;

pub(super) fn verify_removable(tx: &Tx, row: &ImportRow, copy: &v1::Ref) -> Result<(), Rejection> {
    let created = &row.record.created;
    let mut transcripts: StoredRows<'_> =
        ids_of(created, TRANSCRIPT).map(|id| (id, None)).collect();
    let mut threads: Vec<String> = ids_of(created, AGENTS)
        .map(|agent| format!("thread-{agent}"))
        .collect();
    if row.kind == SourceKind::Session {
        threads.push(format!("{IMPORT_THREAD_PREFIX}{}", row.id));
    }
    let mut foreign = extra_transcripts(tx, &threads, &mut transcripts)?;

    for entity in created {
        if stored_revision(tx, entity, &transcripts) != Some(entity.revision) {
            return Err(gate_blocked(entity.clone(), 1));
        }
    }
    verify_metadata(tx, created)?;

    foreign += foreign_references(tx, &Footprint::new(created))?;
    foreign += scoped_sessions(tx, &ids_of(created, MISSIONS).collect())?;
    if foreign > 0 {
        let of = |kind: &str| created.iter().find(|entity| entity.kind == kind);
        let blocker = of(MISSIONS).or_else(|| of(PROJECTS)).unwrap_or(copy);
        return Err(gate_blocked(blocker.clone(), foreign));
    }
    for project in created.iter().filter(|entity| entity.kind == PROJECTS) {
        verify_binding(tx, project)?;
    }
    Ok(())
}

pub(super) fn ids_of<'a>(
    created: &'a [v1::Ref],
    kind: &str,
) -> impl DoubleEndedIterator<Item = &'a str> {
    created
        .iter()
        .filter(move |entity| entity.kind == kind)
        .map(|entity| entity.id.as_str())
}

/// The revision a created entity has now; `None` when it is gone or of a kind no import creates.
fn stored_revision(tx: &Tx, created: &v1::Ref, transcripts: &StoredRows<'_>) -> Option<u64> {
    let id = created.id.as_str();
    let current = match created.kind.as_str() {
        TRANSCRIPT => return transcripts.get(id).copied().flatten(),
        v1::PlanNode::KIND => return tx.get::<v1::PlanNode>(id).map(|node| node.revision),
        PROJECTS => &tx.get::<v1::Project>(id)?.r#ref,
        MISSIONS => &tx.get::<v1::Mission>(id)?.r#ref,
        AGENTS => &tx.get::<v1::Agent>(id)?.r#ref,
        PINS => &tx.get::<v1::Pin>(id)?.r#ref,
        MCP_SERVERS => &tx.get::<v1::McpServer>(id)?.r#ref,
        v1::Edge::KIND => &tx.get::<v1::Edge>(id)?.r#ref,
        v1::Finding::KIND => &tx.get::<v1::Finding>(id)?.r#ref,
        v1::Todo::KIND => &tx.get::<v1::Todo>(id)?.r#ref,
        v1::PullRequest::KIND => &tx.get::<v1::PullRequest>(id)?.r#ref,
        _ => return None,
    };
    current.as_ref().map(|current| current.revision)
}

/// Refuses when metadata differs from what commit wrote, which `SetPermissions` and others change without a new revision.
fn verify_metadata(tx: &Tx, created: &[v1::Ref]) -> Result<(), Rejection> {
    let missions: HashMap<&str, &v1::Ref> = created
        .iter()
        .filter(|entity| entity.kind == MISSIONS)
        .map(|entity| (entity.id.as_str(), entity))
        .collect();
    let turns = imported_turns(tx, created)?;
    let internal = tx.internal_ref();
    let mut changed = created.iter().filter_map(|entity| {
        let id = entity.id.as_str();
        let (mission, untouched) = match entity.kind.as_str() {
            MISSIONS => {
                let initial = initial_mission_meta(&entity.environment_id);
                (Some(id), internal.missions.get(id) == Some(&initial))
            }
            AGENTS => {
                let meta = internal.agents.get(id);
                let untouched = meta.zip(turns.get(id)).is_some_and(|(meta, turns)| {
                    *meta == initial_agent_meta(&meta.mission_id, id, *turns, meta.ordinal)
                });
                (meta.map(|meta| meta.mission_id.as_str()), untouched)
            }
            v1::PlanNode::KIND => {
                let meta = internal.nodes.get(id);
                let untouched = meta
                    .is_some_and(|meta| *meta == initial_node_meta(&meta.mission_id, meta.done));
                (meta.map(|meta| meta.mission_id.as_str()), untouched)
            }
            _ => return None,
        };
        let mission = mission.and_then(|mission| missions.get(mission).copied());
        (!untouched || mission.is_none()).then_some(mission.unwrap_or(entity))
    });
    let Some(blocker) = changed.next() else {
        return Ok(());
    };
    Err(gate_blocked(blocker.clone(), 1 + changed.count() as u64))
}

fn unreadable(table: &str, error: DaemonError) -> Rejection {
    tracing::error!(%table, %error, "an import's rows are unreadable; the removal is refused");
    unsupported()
}

/// Runs `read` on every row; ids are bound as JSON arrays, so one statement covers any number of them.
fn each_row(
    sql: &Connection,
    query: &str,
    params: impl rusqlite::Params,
    mut read: impl FnMut(&rusqlite::Row<'_>) -> Result<(), DaemonError>,
) -> Result<(), DaemonError> {
    let mut statement = sql.prepare(query)?;
    let mut rows = statement.query(params)?;
    while let Some(row) = rows.next()? {
        read(row)?;
    }
    Ok(())
}

pub(super) const TRANSCRIPT_ROWS: &str = "SELECT id, codec, body FROM transcript_items
     WHERE thread_id IN (SELECT value FROM json_each(?1))
        OR id IN (SELECT value FROM json_each(?2))";

/// Counts the rows on `threads` that are not in `created`, and fills in the revisions of those that are.
pub(super) fn extra_transcripts(
    tx: &Tx,
    threads: &[String],
    created: &mut StoredRows<'_>,
) -> Result<u64, Rejection> {
    if threads.is_empty() && created.is_empty() {
        return Ok(0);
    }
    let mut count = || {
        let ids = serde_json::to_string(&created.keys().collect::<Vec<_>>())?;
        let threads = serde_json::to_string(threads)?;
        let mut extra = 0;
        each_row(tx.sql(), TRANSCRIPT_ROWS, params![threads, ids], |row| {
            let id = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
            let Some(revision) = created.get_mut(id) else {
                extra += 1;
                return Ok(());
            };
            let stored = row.get_ref(2)?.as_blob().map_err(rusqlite::Error::from)?;
            let body = codec::decode(&format_args!("transcript {id}"), row.get(1)?, stored)?;
            let item = v1::TranscriptItem::decode(&*body)?;
            *revision = item.r#ref.map(|current| current.revision);
            Ok(())
        })?;
        Ok(extra)
    };
    count().map_err(crate::transcript::unreadable)
}

/// `imported_through_ordinal` of every created agent whose migration record is still there.
fn imported_turns(tx: &Tx, created: &[v1::Ref]) -> Result<HashMap<String, u64>, Rejection> {
    let keys: Vec<String> = ids_of(created, AGENTS)
        .map(|agent| format!("{MIGRATED_THREAD_META_PREFIX}{agent}"))
        .collect();
    let mut turns = HashMap::with_capacity(keys.len());
    if keys.is_empty() {
        return Ok(turns);
    }
    let query = "SELECT key, value FROM meta WHERE key IN (SELECT value FROM json_each(?1))";
    serde_json::to_string(&keys)
        .map_err(DaemonError::from)
        .and_then(|keys| {
            each_row(tx.sql(), query, [keys], |row| {
                let key: String = row.get(0)?;
                let origin: MigratedThreadMeta = serde_json::from_str(&row.get::<_, String>(1)?)?;
                let agent = &key[MIGRATED_THREAD_META_PREFIX.len()..];
                turns.insert(agent.to_owned(), origin.imported_through_ordinal);
                Ok(())
            })
        })
        .map_err(|error| unreadable("meta", error))?;
    Ok(turns)
}

/// Committed session imports whose transcript is scoped to one of `missions`, whoever made them.
fn scoped_sessions(tx: &Tx, missions: &HashSet<&str>) -> Result<u64, Rejection> {
    let mut scoped = 0;
    if missions.is_empty() {
        return Ok(scoped);
    }
    let query =
        "SELECT preview FROM import_sessions WHERE state = 'committed' AND source_kind = ?1";
    let stored = SourceKind::Session.sql_kind();
    each_row(tx.sql(), query, [stored], |row| {
        let record = ImportRecord::decode(
            row.get::<_, Option<Vec<u8>>>(0)?
                .unwrap_or_default()
                .as_slice(),
        )?;
        let kind = SourceKind::from_stored(stored, record.snapshot_flavor.as_deref());
        let scope = record.mission_id.as_deref();
        if kind == Some(SourceKind::Session)
            && !record.created.is_empty()
            && scope.is_some_and(|mission| missions.contains(mission))
        {
            scoped += 1;
        }
        Ok(())
    })
    .map_err(|error| unreadable("import_sessions", error))?;
    Ok(scoped)
}

/// Refuses when the project's workspace no longer is the folder it was bound to.
fn verify_binding(tx: &Tx, project_ref: &v1::Ref) -> Result<(), Rejection> {
    let project = tx
        .get::<v1::Project>(&project_ref.id)
        .ok_or_else(|| gate_blocked(project_ref.clone(), 1))?;
    let bound = bound_root(tx.sql(), &project_ref.id).map_err(|_| unsupported())?;
    let expected = project
        .workspace_ref
        .as_ref()
        .filter(|w| matches!(w.kind.as_str(), REPO_BINDING_KIND | DIR_BINDING_KIND));
    let unchanged = match expected {
        Some(expected) => bound.as_deref().and_then(Path::to_str) == Some(expected.id.as_str()),
        None => bound.is_none(),
    };
    if !unchanged {
        return Err(gate_blocked(project_ref.clone(), 1));
    }
    Ok(())
}
