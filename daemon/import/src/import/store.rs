// SPDX-License-Identifier: AGPL-3.0-only
//! `import_sessions` rows; writes run inside the decide savepoint, so a rejection leaves no partial row.

use akort_proto::v1::{self, IssueCode};
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};

use super::source::{Fingerprint, SourceKind};
use crate::error::{DaemonError, Rejection, issue, not_found, revision_conflict};
use crate::paging::ReadCut;
use crate::storage::{log_bounds, with_coherent_snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum State {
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
#[doc(hidden)]
pub struct ImportRecord {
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
    /// The snapshot migrator flavor behind a `session` row; absent for plain `repo` and `session` imports.
    #[prost(string, optional, tag = "7")]
    pub snapshot_flavor: Option<String>,
    #[prost(string, repeated, tag = "8")]
    pub selected_item_ids: Vec<String>,
    #[prost(string, optional, tag = "9")]
    pub resolved_workspace_root: Option<String>,
    #[prost(message, optional, tag = "10")]
    pub resolved_fingerprint: Option<Fingerprint>,
}

impl ImportRecord {
    #[doc(hidden)]
    pub fn revision(&self) -> u64 {
        self.manifest
            .as_ref()
            .and_then(|m| m.r#ref.as_ref())
            .map_or(0, |r| r.revision)
    }

    pub(super) fn contains_item_id(&self, id: &str) -> bool {
        self.items
            .iter()
            .any(|item| item.source_path == id || item.r#ref.as_ref().is_some_and(|r| r.id == id))
    }

    pub(super) fn apply_selection(&mut self, selected_item_ids: &[String]) {
        if selected_item_ids.is_empty() {
            for item in &mut self.items {
                let is_skipped =
                    item.disposition == Some(v1::ImportItemDisposition::Skipped as i32);
                item.selected = Some(!is_skipped);
            }
            return;
        }
        let chosen: std::collections::HashSet<&str> =
            selected_item_ids.iter().map(String::as_str).collect();
        for item in &mut self.items {
            let ref_id = item.r#ref.as_ref().map(|r| r.id.as_str());
            let matched = chosen.contains(item.source_path.as_str())
                || ref_id.is_some_and(|id| chosen.contains(id));
            item.selected = Some(matched);
        }
    }

    #[allow(dead_code)]
    pub(super) fn selected_items(&self) -> impl Iterator<Item = &v1::ImportItem> {
        self.items
            .iter()
            .filter(|item| item.selected != Some(false))
    }
}

#[doc(hidden)]
pub struct ImportRow {
    pub id: String,
    pub actor: String,
    pub kind: SourceKind,
    pub path: String,
    pub state: State,
    pub record: ImportRecord,
}

#[doc(hidden)]
pub fn storage_failed<E>(_: E) -> Rejection {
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
            row.kind.sql_kind(),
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
    let record = ImportRecord::decode(preview.unwrap_or_default().as_slice()).ok()?;
    Some(ImportRow {
        id,
        actor,
        kind: SourceKind::from_stored(&kind, record.snapshot_flavor.as_deref())?,
        path,
        state: State::parse(&state)?,
        record,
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
#[doc(hidden)]
pub fn load(sql: &Connection, id: &str, actor: &str) -> Result<ImportRow, Rejection> {
    query(sql, "WHERE import_id = ?1 AND actor = ?2", [id, actor])
        .map_err(storage_failed)?
        .pop()
        .ok_or_else(not_found)
}

/// Exact kind (flavor included) and path of `actor`'s import; an undecodable row yields "" and fails closed.
#[doc(hidden)]
pub fn source_of(
    sql: &Connection,
    id: &str,
    actor: &str,
) -> Result<Option<(String, String)>, DaemonError> {
    let row: Option<(String, String, Option<Vec<u8>>)> = sql
        .query_row(
            "SELECT source_kind, source_path, preview FROM import_sessions
             WHERE import_id = ?1 AND actor = ?2",
            [id, actor],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(row.map(|(kind, path, preview)| {
        let kind = ImportRecord::decode(preview.unwrap_or_default().as_slice())
            .ok()
            .and_then(|record| SourceKind::from_stored(&kind, record.snapshot_flavor.as_deref()))
            .map_or("", SourceKind::as_str);
        (kind.to_owned(), path)
    }))
}

/// Another actor's committed import is indistinguishable from a missing one.
pub(super) fn load_committed(
    sql: &Connection,
    id: &str,
    actor: &str,
) -> Result<ImportRow, Rejection> {
    query(
        sql,
        "WHERE import_id = ?1 AND actor = ?2 AND state = 'committed'",
        [id, actor],
    )
    .map_err(storage_failed)?
    .pop()
    .ok_or_else(not_found)
}

/// `actor`'s committed import owning `copy` (`imports`, `threads`, or any created entity ref).
pub(super) fn find_by_copy(
    sql: &Connection,
    copy: &v1::Ref,
    actor: &str,
) -> Result<ImportRow, Rejection> {
    if copy.kind == "imports" {
        return load_committed(sql, &copy.id, actor);
    }
    query(sql, "WHERE state = 'committed' AND actor = ?1", [actor])
        .map_err(storage_failed)?
        .into_iter()
        .find(|row| {
            if copy.kind == "threads" {
                row.record.items.iter().any(|item| {
                    item.copy_ref
                        .as_ref()
                        .is_some_and(|c| c.kind == copy.kind && c.id == copy.id)
                })
            } else {
                row.record
                    .created
                    .iter()
                    .any(|c| c.kind == copy.kind && c.id == copy.id)
            }
        })
        .ok_or_else(not_found)
}

/// Item source paths that committed imports of exactly `kind` still hold a copy of; flavors never collide.
pub(super) fn copied_item_paths(
    sql: &Connection,
    kind: SourceKind,
) -> Result<std::collections::HashSet<String>, Rejection> {
    Ok(query(
        sql,
        "WHERE state = 'committed' AND source_kind = ?1",
        [kind.sql_kind()],
    )
    .map_err(storage_failed)?
    .into_iter()
    .filter(|row| row.kind == kind)
    .flat_map(|row| row.record.items)
    .filter(|item| item.copy_ref.is_some())
    .map(|item| item.source_path)
    .collect())
}

/// Item source paths previously copied from the exact same canonical `source_root` and `kind`.
pub(super) fn copied_item_paths_for_source(
    sql: &Connection,
    kind: SourceKind,
    source_root: &str,
) -> Result<std::collections::HashSet<String>, Rejection> {
    Ok(query(
        sql,
        "WHERE state = 'committed' AND source_kind = ?1",
        [kind.sql_kind()],
    )
    .map_err(storage_failed)?
    .into_iter()
    .filter(|row| row.kind == kind && row.path == source_root)
    .flat_map(|row| row.record.items)
    .filter(|item| item.copy_ref.is_some())
    .map(|item| item.source_path)
    .collect())
}

/// Most recent committed `copy_ref` for `item_source_path` from the exact same `kind` and `source_root`.
pub(super) fn copied_item_copy_ref_for_source(
    sql: &Connection,
    kind: SourceKind,
    source_root: &str,
    item_source_path: &str,
) -> Result<Option<v1::Ref>, Rejection> {
    Ok(query(
        sql,
        "WHERE state = 'committed' AND source_kind = ?1 AND source_path = ?2 ORDER BY updated_at_ms DESC, rowid DESC",
        [kind.sql_kind(), source_root],
    )
    .map_err(storage_failed)?
    .into_iter()
    .filter(|row| row.kind == kind && row.path == source_root)
    .flat_map(|row| row.record.items)
    .find_map(|item| {
        (item.source_path == item_source_path)
            .then_some(item.copy_ref)
            .flatten()
    }))
}

/// Reads the SQLite `ReadCut` (`environment_id`, `stream_epoch`, head) inside the active snapshot.
fn read_cut_in_snapshot(sql: &Connection) -> Result<ReadCut, DaemonError> {
    let (env, epoch): (String, String) = sql.query_row(
        "SELECT environment_id, stream_epoch FROM environment WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let head = log_bounds(sql, &env, &epoch)?.head;
    Ok(ReadCut { env, epoch, head })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_records_without_a_flavor_decode_as_repo_or_session() {
        let legacy = ImportRecord {
            mission_id: Some("m".into()),
            ..Default::default()
        };
        let bytes = legacy.encode_to_vec();
        let decoded = ImportRecord::decode(bytes.as_slice()).expect("decode legacy");
        assert_eq!(decoded.snapshot_flavor, None);
        let raw = |kind: &str, preview: &[u8]| {
            decode((
                "i".into(),
                "a".into(),
                kind.into(),
                "/p".into(),
                "previewed".into(),
                Some(preview.to_vec()),
            ))
            .map(|row| row.kind)
        };
        assert_eq!(raw("repo", &bytes), Some(SourceKind::Repo));
        assert_eq!(raw("session", &bytes), Some(SourceKind::Session));
        let dir_record = ImportRecord {
            snapshot_flavor: Some("dir".into()),
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(raw("repo", &dir_record), Some(SourceKind::Dir));
        assert_eq!(
            raw("session", &dir_record),
            None,
            "dir only rides a repo row"
        );
        for flavor in ["t3_code", "claude_code", "codex"] {
            let record = ImportRecord {
                snapshot_flavor: Some(flavor.into()),
                ..Default::default()
            }
            .encode_to_vec();
            assert_eq!(
                raw("session", &record).map(SourceKind::as_str),
                Some(flavor)
            );
            assert_eq!(
                raw("repo", &record),
                None,
                "a flavor only rides a session row"
            );
        }
        for bogus in ["session", "repo", "claude", "nope"] {
            let record = ImportRecord {
                snapshot_flavor: Some(bogus.into()),
                ..Default::default()
            }
            .encode_to_vec();
            assert_eq!(raw("session", &record), None, "{bogus} fails closed");
        }
    }

    #[test]
    fn apply_selection_filters_by_item_ref_or_source_path() {
        let mut record = ImportRecord {
            items: vec![
                v1::ImportItem {
                    r#ref: Some(v1::Ref {
                        kind: "import_items".into(),
                        id: "imp-1:000000".into(),
                        revision: 1,
                        ..Default::default()
                    }),
                    source_path: "project:p1".into(),
                    disposition: Some(v1::ImportItemDisposition::New as i32),
                    ..Default::default()
                },
                v1::ImportItem {
                    r#ref: Some(v1::Ref {
                        kind: "import_items".into(),
                        id: "imp-1:000001".into(),
                        revision: 1,
                        ..Default::default()
                    }),
                    source_path: "thread:t1".into(),
                    disposition: Some(v1::ImportItemDisposition::New as i32),
                    ..Default::default()
                },
                v1::ImportItem {
                    r#ref: Some(v1::Ref {
                        kind: "import_items".into(),
                        id: "imp-1:000002".into(),
                        revision: 1,
                        ..Default::default()
                    }),
                    source_path: "mcp:figma".into(),
                    disposition: Some(v1::ImportItemDisposition::Skipped as i32),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        record.apply_selection(&[]);
        let selected: Vec<&str> = record
            .selected_items()
            .map(|item| item.source_path.as_str())
            .collect();
        assert_eq!(selected, vec!["project:p1", "thread:t1"]);

        record.apply_selection(&["imp-1:000001".into(), "project:p1".into()]);
        let selected: Vec<&str> = record
            .selected_items()
            .map(|item| item.source_path.as_str())
            .collect();
        assert_eq!(selected, vec!["project:p1", "thread:t1"]);

        record.apply_selection(&["thread:t1".into()]);
        let selected: Vec<&str> = record
            .selected_items()
            .map(|item| item.source_path.as_str())
            .collect();
        assert_eq!(selected, vec!["thread:t1"]);
        assert!(record.contains_item_id("thread:t1"));
        assert!(record.contains_item_id("imp-1:000001"));
        assert!(!record.contains_item_id("missing"));
    }

    #[test]
    fn selected_item_ids_tag_8_is_additive_and_backward_compatible() {
        let legacy = ImportRecord {
            mission_id: Some("m1".into()),
            ..Default::default()
        };
        let decoded = ImportRecord::decode(legacy.encode_to_vec().as_slice()).expect("decode");
        assert!(decoded.selected_item_ids.is_empty());

        let with_sel = ImportRecord {
            selected_item_ids: vec!["project:p1".into(), "thread:t1".into()],
            ..legacy
        };
        let decoded = ImportRecord::decode(with_sel.encode_to_vec().as_slice()).expect("decode");
        assert_eq!(decoded.selected_item_ids, vec!["project:p1", "thread:t1"]);
    }

    #[test]
    fn workspace_root_and_updated_at_roundtrip_and_legacy_decode_cleanly() {
        let legacy = ImportRecord {
            items: vec![v1::ImportItem {
                source_path: "project:p1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let decoded = ImportRecord::decode(legacy.encode_to_vec().as_slice()).expect("decode");
        assert_eq!(decoded.items[0].workspace_root, None);
        assert_eq!(decoded.items[0].updated_at, None);

        let updated = prost_types::Timestamp {
            seconds: 1_777_636_800,
            nanos: 0,
        };
        let enriched = ImportRecord {
            items: vec![v1::ImportItem {
                source_path: "project:p1".into(),
                workspace_root: Some("/workspaces/akort".into()),
                updated_at: Some(updated),
                ..Default::default()
            }],
            ..Default::default()
        };
        let decoded = ImportRecord::decode(enriched.encode_to_vec().as_slice()).expect("decode");
        assert_eq!(
            decoded.items[0].workspace_root.as_deref(),
            Some("/workspaces/akort")
        );
        assert_eq!(decoded.items[0].updated_at, Some(updated));
    }

    #[test]
    fn find_by_copy_and_load_committed_handle_all_kinds_and_ignore_reused_refs() {
        let sql = Connection::open_in_memory().expect("mem db");
        sql.execute_batch(
            "CREATE TABLE import_sessions (
                import_id TEXT PRIMARY KEY,
                actor TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                source_path TEXT NOT NULL,
                state TEXT NOT NULL,
                preview BLOB,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );",
        )
        .expect("schema");

        let mk_ref = |kind: &str, id: &str| v1::Ref {
            kind: kind.into(),
            id: id.into(),
            revision: 1,
            ..Default::default()
        };

        let row = ImportRow {
            id: "import-000001".into(),
            actor: "owner".into(),
            kind: SourceKind::T3Code,
            path: "/src".into(),
            state: State::Committed,
            record: ImportRecord {
                manifest: Some(v1::ImportManifest {
                    r#ref: Some(mk_ref("imports", "import-000001")),
                    ..Default::default()
                }),
                items: vec![
                    v1::ImportItem {
                        source_path: "project:reused".into(),
                        copy_ref: Some(mk_ref("projects", "project-reused")),
                        ..Default::default()
                    },
                    v1::ImportItem {
                        source_path: "thread:t1".into(),
                        copy_ref: Some(mk_ref("missions", "mission-000001")),
                        ..Default::default()
                    },
                ],
                created: vec![
                    mk_ref("projects", "project-created"),
                    mk_ref("missions", "mission-000001"),
                    mk_ref("mcp_servers", "github"),
                ],
                snapshot_flavor: Some("t3_code".into()),
                ..Default::default()
            },
        };
        insert(&sql, &row, 1).expect("insert committed");

        let thread_row = ImportRow {
            id: "import-000002".into(),
            actor: "owner".into(),
            kind: SourceKind::Session,
            path: "/src/session.jsonl".into(),
            state: State::Committed,
            record: ImportRecord {
                manifest: Some(v1::ImportManifest {
                    r#ref: Some(mk_ref("imports", "import-000002")),
                    ..Default::default()
                }),
                items: vec![v1::ImportItem {
                    source_path: "/src/session.jsonl".into(),
                    copy_ref: Some(mk_ref("threads", "import-import-000002")),
                    ..Default::default()
                }],
                created: vec![mk_ref("transcript", "transcript-000001")],
                ..Default::default()
            },
        };
        insert(&sql, &thread_row, 2).expect("insert session");

        assert_eq!(
            load_committed(&sql, "import-000001", "owner")
                .expect("owner")
                .id,
            "import-000001"
        );
        assert!(load_committed(&sql, "import-000001", "other").is_err());
        assert_eq!(
            find_by_copy(&sql, &mk_ref("imports", "import-000001"), "owner")
                .expect("imports")
                .id,
            "import-000001"
        );
        assert_eq!(
            find_by_copy(&sql, &mk_ref("projects", "project-created"), "owner")
                .expect("projects")
                .id,
            "import-000001"
        );
        assert_eq!(
            find_by_copy(&sql, &mk_ref("missions", "mission-000001"), "owner")
                .expect("missions")
                .id,
            "import-000001"
        );
        assert_eq!(
            find_by_copy(&sql, &mk_ref("mcp_servers", "github"), "owner")
                .expect("mcp_servers")
                .id,
            "import-000001"
        );
        assert_eq!(
            find_by_copy(&sql, &mk_ref("threads", "import-import-000002"), "owner")
                .expect("threads")
                .id,
            "import-000002"
        );
        assert!(
            find_by_copy(&sql, &mk_ref("projects", "project-reused"), "owner").is_err(),
            "reused copy_ref not in record.created must not match"
        );
    }

    #[test]
    fn copied_item_copy_ref_for_source_returns_latest_matching_copy_ref() {
        let sql = Connection::open_in_memory().expect("mem db");
        sql.execute_batch(
            "CREATE TABLE import_sessions (
                import_id TEXT PRIMARY KEY,
                actor TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                source_path TEXT NOT NULL,
                state TEXT NOT NULL,
                preview BLOB,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );",
        )
        .expect("schema");
        let mk_ref = |kind: &str, id: &str| v1::Ref {
            kind: kind.into(),
            id: id.into(),
            revision: 1,
            ..Default::default()
        };
        let insert_committed =
            |id: &str, kind: SourceKind, path: &str, copy: Option<v1::Ref>, ts: i64| {
                let row = ImportRow {
                    id: id.into(),
                    actor: "owner".into(),
                    kind,
                    path: path.into(),
                    state: State::Committed,
                    record: ImportRecord {
                        items: vec![v1::ImportItem {
                            source_path: "project:u1".into(),
                            copy_ref: copy,
                            ..Default::default()
                        }],
                        snapshot_flavor: kind.stored_flavor().map(str::to_owned),
                        ..Default::default()
                    },
                };
                insert(&sql, &row, ts).expect("insert");
            };
        insert_committed(
            "imp-1",
            SourceKind::T3Code,
            "/t3",
            Some(mk_ref("projects", "p-old")),
            10,
        );
        insert_committed(
            "imp-2",
            SourceKind::T3Code,
            "/t3",
            Some(mk_ref("projects", "p-new")),
            20,
        );
        insert_committed("imp-3", SourceKind::T3Code, "/t3", None, 30);
        insert_committed(
            "imp-other-src",
            SourceKind::T3Code,
            "/other",
            Some(mk_ref("projects", "p-other")),
            40,
        );
        insert_committed(
            "imp-other-kind",
            SourceKind::ClaudeCode,
            "/t3",
            Some(mk_ref("projects", "p-claude")),
            50,
        );

        let found = copied_item_copy_ref_for_source(&sql, SourceKind::T3Code, "/t3", "project:u1")
            .expect("query")
            .expect("some");
        assert_eq!(found.id, "p-new");
        assert!(
            copied_item_copy_ref_for_source(&sql, SourceKind::T3Code, "/missing", "project:u1")
                .expect("query")
                .is_none()
        );
    }
}
