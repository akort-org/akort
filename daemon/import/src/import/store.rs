// SPDX-License-Identifier: AGPL-3.0-only
//! `import_sessions` rows; writes run inside the decide savepoint, so a rejection leaves no partial row.

use akort_proto::v1::{self, IssueCode};
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::snapshots::{OwnedSession, ProviderFamily};
use super::source::{Fingerprint, SourceKind};
use crate::error::{DaemonError, Rejection, issue, not_found, revision_conflict};
use crate::paging::ReadCut;
use crate::storage::{log_bounds, read_meta, set_meta, with_coherent_snapshot};

/// The native session id follows as it is; the removal footprint leaves these keys out by the same prefix.
pub(super) const UMCODE_SESSION_META_PREFIX: &str = "import.umcode_session:";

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
    let record = ImportRecord::decode(preview.unwrap_or_default().as_slice()).ok()?;
    Some(ImportRow {
        id,
        actor,
        kind: SourceKind::parse(&kind)?,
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

/// The stored kind and path of `actor`'s import.
#[doc(hidden)]
pub fn source_of(
    sql: &Connection,
    id: &str,
    actor: &str,
) -> Result<Option<(String, String)>, DaemonError> {
    let row = sql
        .query_row(
            "SELECT source_kind, source_path FROM import_sessions
             WHERE import_id = ?1 AND actor = ?2",
            [id, actor],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

/// True while an import of `actor` from the source at `path` is neither settled nor cancelled.
#[doc(hidden)]
pub fn has_open_import(sql: &Connection, actor: &str, path: &str) -> Result<bool, DaemonError> {
    let open = sql.query_row(
        "SELECT EXISTS (SELECT 1 FROM import_sessions
         WHERE actor = ?1 AND source_path = ?2 AND state IN ('previewed', 'staged'))",
        [actor, path],
        |row| row.get(0),
    )?;
    Ok(open)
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

/// Item source paths that imports of exactly `kind` still hold a copy of, those of an unfinished commit included.
pub(super) fn copied_item_paths(
    sql: &Connection,
    kind: SourceKind,
) -> Result<std::collections::HashSet<String>, Rejection> {
    Ok(query(
        sql,
        "WHERE state IN ('staged', 'committed') AND source_kind = ?1",
        [kind.as_str()],
    )
    .map_err(storage_failed)?
    .into_iter()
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
        "WHERE state IN ('staged', 'committed') AND source_kind = ?1 AND source_path = ?2",
        [kind.as_str(), source_root],
    )
    .map_err(storage_failed)?
    .into_iter()
    .flat_map(|row| row.record.items)
    .filter(|item| item.copy_ref.is_some())
    .map(|item| item.source_path)
    .collect())
}

/// The stored evidence that Umcode ran a native session.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredOwner {
    claude: bool,
    codex: bool,
    other: bool,
    unknown: bool,
}

impl StoredOwner {
    fn of(session: &OwnedSession) -> Self {
        let has = |family| session.families.contains(&family);
        Self {
            claude: has(ProviderFamily::Claude),
            codex: has(ProviderFamily::Codex),
            other: has(ProviderFamily::Other),
            unknown: session.is_unknown,
        }
    }

    fn into_session(self, native_id: &str) -> OwnedSession {
        let families = [
            (self.claude, ProviderFamily::Claude),
            (self.codex, ProviderFamily::Codex),
            (self.other, ProviderFamily::Other),
        ];
        OwnedSession {
            native_id: native_id.to_owned(),
            families: families
                .into_iter()
                .filter_map(|(is_set, family)| is_set.then_some(family))
                .collect(),
            is_unknown: self.unknown,
        }
    }
}

fn session_index_failed(error: impl std::fmt::Display) -> Rejection {
    tracing::error!(
        reason = "import_umcode_index_failed",
        %error,
        "the index of Umcode's sessions cannot be used; the import is refused"
    );
    issue(IssueCode::Unsupported)
}

/// What earlier Umcode scans stored about the native session `native_id`.
pub(super) fn owned_session(
    sql: &Connection,
    native_id: &str,
) -> Result<Option<OwnedSession>, Rejection> {
    let key = format!("{UMCODE_SESSION_META_PREFIX}{native_id}");
    let Some(raw) = read_meta(sql, &key).map_err(session_index_failed)? else {
        return Ok(None);
    };
    let stored: StoredOwner = serde_json::from_str(&raw).map_err(session_index_failed)?;
    Ok(Some(stored.into_session(native_id)))
}

/// Adds the evidence of one Umcode scan to what is stored; nothing stored is ever taken back.
pub(super) fn record_owned_sessions(
    sql: &Connection,
    sessions: &[OwnedSession],
) -> Result<(), Rejection> {
    for session in sessions {
        let stored = owned_session(sql, &session.native_id)?;
        let mut merged = session.clone();
        if let Some(stored) = stored.clone() {
            merged.merge(stored);
        }
        if stored.as_ref() == Some(&merged) {
            continue;
        }
        let key = format!("{UMCODE_SESSION_META_PREFIX}{}", session.native_id);
        let value =
            serde_json::to_string(&StoredOwner::of(&merged)).map_err(session_index_failed)?;
        set_meta(sql, &key, &value).map_err(session_index_failed)?;
    }
    Ok(())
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
    use crate::state::DaemonState;
    use crate::storage::run_detached;

    const KINDS: [(SourceKind, &str); 6] = [
        (SourceKind::Repo, "repo"),
        (SourceKind::Dir, "dir"),
        (SourceKind::Session, "session"),
        (SourceKind::T3Code, "t3_code"),
        (SourceKind::ClaudeCode, "claude_code"),
        (SourceKind::Codex, "codex"),
    ];

    #[test]
    fn every_source_kind_is_stored_as_itself_and_found_only_by_itself() {
        let mut state = DaemonState::default();
        let stored = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let sql = tx.sql();
            for (kind, name) in KINDS {
                let mut row = ImportRow {
                    id: format!("import-{name}"),
                    actor: "owner".into(),
                    kind,
                    path: "/src".into(),
                    state: State::Previewed,
                    record: ImportRecord {
                        items: vec![v1::ImportItem {
                            source_path: format!("item-{name}"),
                            copy_ref: Some(v1::Ref::default()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                };
                insert(sql, &row, 1)?;
                assert!(copied_item_paths(sql, kind)?.is_empty(), "previewed only");
                let own = std::collections::HashSet::from([format!("item-{name}")]);
                for state in [State::Staged, State::Committed] {
                    let from = std::mem::replace(&mut row.state, state);
                    update(sql, &row, from, 1)?;
                    assert_eq!(copied_item_paths(sql, kind)?, own, "{state:?}");
                    assert_eq!(copied_item_paths_for_source(sql, kind, "/src")?, own);
                }
            }
            for (kind, name) in KINDS {
                let id = format!("import-{name}");
                assert_eq!(load(sql, &id, "owner")?.kind, kind);
                assert_eq!(
                    source_of(sql, &id, "owner").expect("source"),
                    Some((name.to_owned(), "/src".to_owned()))
                );
                let own = std::collections::HashSet::from([format!("item-{name}")]);
                assert_eq!(copied_item_paths(sql, kind)?, own);
                assert_eq!(copied_item_paths_for_source(sql, kind, "/src")?, own);
                assert!(copied_item_paths_for_source(sql, kind, "/other")?.is_empty());
            }
            Ok(())
        });
        stored.expect("run").expect("accepted");
    }

    fn owned(id: &str, families: &[ProviderFamily], is_unknown: bool) -> OwnedSession {
        OwnedSession {
            native_id: id.into(),
            families: families.iter().copied().collect(),
            is_unknown,
        }
    }

    #[test]
    fn the_session_index_only_grows_and_ignores_the_scan_order() {
        use ProviderFamily::{Claude, Codex, Other};
        let scans = [
            owned("s:1%_", &[Claude], false),
            owned("s:1%_", &[Codex, Other], false),
            owned("s:1%_", &[], true),
        ];
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
            let mut state = DaemonState::default();
            let done = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
                let sql = tx.sql();
                for scan in order {
                    record_owned_sessions(sql, &scans[scan..=scan])?;
                    record_owned_sessions(sql, &scans[scan..=scan])?;
                }
                let all = owned("s:1%_", &[Claude, Codex, Other], true);
                assert_eq!(owned_session(sql, "s:1%_")?, Some(all), "{order:?}");
                for other in ["s:1", "s:1%", "S:1%_", "s:1%_ "] {
                    assert_eq!(owned_session(sql, other)?, None, "{other:?}");
                }
                Ok(())
            });
            done.expect("run").expect("accepted");
        }
    }

    #[test]
    fn an_unreadable_index_row_refuses_instead_of_owning_nothing() {
        let mut state = DaemonState::default();
        let done = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let key = format!("{UMCODE_SESSION_META_PREFIX}s");
            set_meta(tx.sql(), &key, "{\"claude\":1}").expect("meta");
            assert!(owned_session(tx.sql(), "s").is_err());
            let scan = [owned("s", &[ProviderFamily::Claude], false)];
            assert!(record_owned_sessions(tx.sql(), &scan).is_err());
            Ok(())
        });
        done.expect("run").expect("accepted");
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
        let selected = |record: &ImportRecord| -> Vec<String> {
            let items = record.items.iter();
            let items = items.filter(|item| item.selected != Some(false));
            items.map(|item| item.source_path.clone()).collect()
        };
        record.apply_selection(&[]);
        assert_eq!(selected(&record), vec!["project:p1", "thread:t1"]);

        record.apply_selection(&["imp-1:000001".into(), "project:p1".into()]);
        assert_eq!(selected(&record), vec!["project:p1", "thread:t1"]);

        record.apply_selection(&["thread:t1".into()]);
        assert_eq!(selected(&record), vec!["thread:t1"]);
        assert!(record.contains_item_id("thread:t1"));
        assert!(record.contains_item_id("imp-1:000001"));
        assert!(!record.contains_item_id("missing"));
    }

    #[test]
    fn a_record_keeps_its_selection_and_item_place_and_time() {
        let record = ImportRecord {
            items: vec![v1::ImportItem {
                source_path: "project:p1".into(),
                workspace_root: Some("/workspaces/akort".into()),
                updated_at: Some(prost_types::Timestamp {
                    seconds: 1_777_636_800,
                    nanos: 5,
                }),
                ..Default::default()
            }],
            selected_item_ids: vec!["project:p1".into(), "thread:t1".into()],
            ..Default::default()
        };
        let decoded = ImportRecord::decode(record.encode_to_vec().as_slice()).expect("decode");
        assert_eq!(decoded.selected_item_ids, ["project:p1", "thread:t1"]);
        let item = &decoded.items[0];
        assert_eq!(item.workspace_root(), "/workspaces/akort");
        let updated = item.updated_at.as_ref().expect("updated_at");
        assert_eq!((updated.seconds, updated.nanos), (1_777_636_800, 5));
        assert_eq!(decoded, record);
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
}
