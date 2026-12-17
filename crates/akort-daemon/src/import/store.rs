// SPDX-License-Identifier: AGPL-3.0-only
//! `import_sessions` rows; writes run inside the decide savepoint, so a rejection leaves no partial row.

use akort_proto::v1::{self, IssueCode};
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};

use super::source::{Fingerprint, SourceKind};
use crate::error::{DaemonError, Rejection, issue, not_found, revision_conflict};
use crate::paging::ReadCut;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Previewed,
    Staged,
    Committed,
    Cancelled,
    Removed,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Previewed => "previewed",
            Self::Staged => "staged",
            Self::Committed => "committed",
            Self::Cancelled => "cancelled",
            Self::Removed => "removed",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [
            Self::Previewed,
            Self::Staged,
            Self::Committed,
            Self::Cancelled,
            Self::Removed,
        ]
        .into_iter()
        .find(|state| state.as_str() == value)
    }

    /// Mirrors the `import_sessions_transition` trigger so a refusal is a receipt, not a SQL abort.
    pub(super) fn can_move_to(self, to: Self) -> bool {
        matches!(
            (self, to),
            (Self::Previewed, Self::Staged | Self::Cancelled)
                | (Self::Staged, Self::Committed | Self::Cancelled)
                | (Self::Committed, Self::Removed)
        )
    }

    pub(super) fn status(self) -> v1::ImportStatus {
        match self {
            Self::Previewed => v1::ImportStatus::Previewed,
            Self::Staged => v1::ImportStatus::Staged,
            Self::Committed => v1::ImportStatus::Committed,
            Self::Cancelled => v1::ImportStatus::Cancelled,
            Self::Removed => v1::ImportStatus::Removed,
        }
    }
}

/// The `preview` blob: manifest, items, staged duplicate policy, the previewed source identity, and every
/// entity commit created at the revision it created it.
#[derive(Clone, PartialEq, Message)]
pub(super) struct ImportRecord {
    #[prost(message, optional, tag = "1")]
    pub manifest: Option<v1::ImportManifest>,
    #[prost(message, repeated, tag = "2")]
    pub items: Vec<v1::ImportItem>,
    #[prost(enumeration = "v1::DuplicatePolicy", optional, tag = "3")]
    pub duplicate_policy: Option<i32>,
    #[prost(message, optional, tag = "4")]
    pub fingerprint: Option<Fingerprint>,
    #[prost(message, repeated, tag = "5")]
    pub created: Vec<v1::Ref>,
    #[prost(string, optional, tag = "6")]
    pub mission_id: Option<String>,
}

impl ImportRecord {
    pub(super) fn revision(&self) -> u64 {
        self.manifest
            .as_ref()
            .and_then(|m| m.r#ref.as_ref())
            .map_or(0, |r| r.revision)
    }
}

pub(super) struct ImportRow {
    pub id: String,
    pub actor: String,
    pub kind: SourceKind,
    pub path: String,
    pub state: State,
    pub record: ImportRecord,
}

fn storage_failed<E>(_: E) -> Rejection {
    issue(IssueCode::Unsupported)
}

pub(super) fn insert(sql: &Connection, row: &ImportRow, now_ms: i64) -> Result<(), Rejection> {
    sql.execute(
        "INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state, preview,
                                      created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            row.id,
            row.actor,
            row.kind.as_str(),
            row.path,
            row.state.as_str(),
            row.record.encode_to_vec(),
            now_ms
        ],
    )
    .map_err(storage_failed)?;
    Ok(())
}

const COLUMNS: &str = "import_id, actor, source_kind, source_path, state, preview";

type Raw = (String, String, String, String, String, Option<Vec<u8>>);

fn raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<Raw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn decode((id, actor, kind, path, state, preview): Raw) -> Option<ImportRow> {
    Some(ImportRow {
        id,
        actor,
        kind: SourceKind::parse(&kind)?,
        path,
        state: State::parse(&state)?,
        record: ImportRecord::decode(preview.unwrap_or_default().as_slice()).ok()?,
    })
}

fn query(
    sql: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> rusqlite::Result<Vec<ImportRow>> {
    let mut stmt = sql.prepare(&format!("SELECT {COLUMNS} FROM import_sessions {filter}"))?;
    let rows = stmt.query_map(args, raw)?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().filter_map(decode).collect())
}

/// Another actor's import is indistinguishable from a missing one.
pub(super) fn load(sql: &Connection, id: &str, actor: &str) -> Result<ImportRow, Rejection> {
    query(sql, "WHERE import_id = ?1 AND actor = ?2", [id, actor])
        .map_err(storage_failed)?
        .pop()
        .ok_or_else(not_found)
}

/// Kind and canonical path of `actor`'s import, read at admission before the source is rescanned.
pub(super) fn source_of(
    sql: &Connection,
    id: &str,
    actor: &str,
) -> Result<Option<(String, String)>, DaemonError> {
    Ok(sql
        .query_row(
            "SELECT source_kind, source_path FROM import_sessions WHERE import_id = ?1 AND actor = ?2",
            [id, actor],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// `actor`'s committed import whose items copied into `copy`.
pub(super) fn find_by_copy(
    sql: &Connection,
    copy: &v1::Ref,
    actor: &str,
) -> Result<ImportRow, Rejection> {
    query(sql, "WHERE state = 'committed' AND actor = ?1", [actor])
        .map_err(storage_failed)?
        .into_iter()
        .find(|row| {
            row.record.items.iter().any(|item| {
                item.copy_ref
                    .as_ref()
                    .is_some_and(|c| c.kind == copy.kind && c.id == copy.id)
            })
        })
        .ok_or_else(not_found)
}

/// True when another committed import of this session file still holds a copy.
pub(super) fn session_copied(sql: &Connection, path: &str) -> Result<bool, Rejection> {
    Ok(query(
        sql,
        "WHERE state = 'committed' AND source_kind = 'session' AND source_path = ?1",
        [path],
    )
    .map_err(storage_failed)?
    .iter()
    .any(|row| row.record.items.iter().any(|item| item.copy_ref.is_some())))
}

/// Reads the SQLite `ReadCut` (`environment_id`, `stream_epoch`, `MAX(cursor)`) inside the active snapshot.
fn read_cut_in_snapshot(sql: &Connection) -> Result<ReadCut, DaemonError> {
    let (env, epoch): (String, String) = sql.query_row(
        "SELECT environment_id, stream_epoch FROM environment WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let head: i64 = sql.query_row(
        "SELECT COALESCE(MAX(cursor), 0) FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2",
        params![env, epoch],
        |row| row.get(0),
    )?;
    Ok(ReadCut {
        env,
        epoch,
        head: u64::try_from(head).unwrap_or(0),
    })
}

/// Runs `read` inside a single SQLite read transaction when `sql` is in autocommit mode, or
/// directly on `sql` when the caller already holds an open read transaction.
fn with_coherent_snapshot<R>(
    sql: &Connection,
    read: impl FnOnce(&Connection) -> Result<R, DaemonError>,
) -> Result<R, DaemonError> {
    if sql.is_autocommit() {
        let tx = sql.unchecked_transaction()?;
        let out = read(&tx);
        let _ = tx.rollback();
        out
    } else {
        read(sql)
    }
}

fn manifests_in_tx(
    sql: &Connection,
    actor: Option<&str>,
) -> Result<Vec<(String, v1::ImportManifest)>, DaemonError> {
    let rows = match actor {
        Some(actor) => query(sql, "WHERE actor = ?1 ORDER BY import_id ASC", [actor])?,
        None => query(sql, "ORDER BY import_id ASC", [])?,
    };
    Ok(rows
        .into_iter()
        .filter_map(|row| Some((row.id, row.record.manifest?)))
        .collect())
}

fn items_in_tx(
    sql: &Connection,
    manifest_id: &str,
    actor: Option<&str>,
) -> Result<Vec<(String, v1::ImportItem)>, DaemonError> {
    let Some(row) = query(sql, "WHERE import_id = ?1", [manifest_id])?.pop() else {
        return Ok(Vec::new());
    };
    if actor.is_some_and(|actor| actor != row.actor) {
        return Ok(Vec::new());
    }
    Ok(row
        .record
        .items
        .into_iter()
        .enumerate()
        .map(|(index, item)| (format!("{manifest_id}:{index:06}"), item))
        .collect())
}

/// Every import `actor` created, or every import when `actor` is `None` (the owner).
pub fn list_manifests(
    sql: &Connection,
    actor: Option<&str>,
) -> Result<Vec<(String, v1::ImportManifest)>, DaemonError> {
    manifests_in_tx(sql, actor)
}

/// Every import `actor` created (or all for owner) paired with the SQLite `ReadCut` from the same snapshot.
pub fn list_manifests_with_cut(
    sql: &Connection,
    actor: Option<&str>,
) -> Result<(Vec<(String, v1::ImportManifest)>, ReadCut), DaemonError> {
    with_coherent_snapshot(sql, |conn| {
        let cut = read_cut_in_snapshot(conn)?;
        let rows = manifests_in_tx(conn, actor)?;
        Ok((rows, cut))
    })
}

/// The items of `manifest_id` when `actor` may see it; empty otherwise, so existence never leaks.
pub fn list_items(
    sql: &Connection,
    manifest_id: &str,
    actor: Option<&str>,
) -> Result<Vec<(String, v1::ImportItem)>, DaemonError> {
    items_in_tx(sql, manifest_id, actor)
}

/// The items of `manifest_id` paired with the SQLite `ReadCut` from the same snapshot.
pub fn list_items_with_cut(
    sql: &Connection,
    manifest_id: &str,
    actor: Option<&str>,
) -> Result<(Vec<(String, v1::ImportItem)>, ReadCut), DaemonError> {
    with_coherent_snapshot(sql, |conn| {
        let cut = read_cut_in_snapshot(conn)?;
        let rows = items_in_tx(conn, manifest_id, actor)?;
        Ok((rows, cut))
    })
}

/// Moves `row` from its loaded state; a concurrent move or trigger refusal rejects the decision.
pub(super) fn update(
    sql: &Connection,
    row: &ImportRow,
    from: State,
    now_ms: i64,
) -> Result<(), Rejection> {
    let written = sql
        .execute(
            "UPDATE import_sessions SET state = ?2, preview = ?3, updated_at_ms = ?4
             WHERE import_id = ?1 AND state = ?5",
            params![
                row.id,
                row.state.as_str(),
                row.record.encode_to_vec(),
                now_ms,
                from.as_str()
            ],
        )
        .map_err(storage_failed)?;
    if written != 1 {
        return Err(revision_conflict(row.record.revision()));
    }
    Ok(())
}
