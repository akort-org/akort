// SPDX-License-Identifier: AGPL-3.0-only
//! Import pipeline: PreviewImport -> StageImport -> CommitImport, with CancelImport and RemoveImport.
//! Source IO runs at admission (`admit_*`, off the writer); decisions only re-fence the scanned identity.

mod commit;
mod consistency;
mod envelope;
mod preview;
mod removal;
mod snapshots;
#[doc(hidden)]
pub mod source;
#[doc(hidden)]
pub mod store;
mod t3;
mod umcode;
mod worktree_collapse;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use akort_daemon_kernel::activity::{ActivityDraft, DraftAudience};
use akort_daemon_kernel::ledger::expect_revision;
use akort_daemon_workspace::harness::workspace::DIR_BINDING_KIND;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_workspace::harness::workspace::IMPORTED_WORKSPACE_KIND;
use akort_proto::v1::{self, ActivityKind, ActivitySeverity};

use crate::clock::ts;
use crate::docs::{REPO_BINDING_KIND, bind_repo, project_bound_to};
use crate::error::{Rejection, invalid, not_found, revision_conflict, unsupported};
pub use crate::import_scope::{
    IMPORT_THREAD_PREFIX, ImportedThreadScope, encode_imported_author, parse_imported_author,
};
use crate::import_scope::{ImportOrigin, encode_import_origin, import_origin_key};
use crate::storage::{Accepted, Decision, Tx};
pub use commit::batch::BatchedCommit;
use commit::{commit_snapshot, source_display_name};
use preview::{
    committed_thread_identities, duplicates, find_owned_items, preview_snapshot,
    snapshot_item_disposition,
};
#[doc(hidden)]
pub use removal::remove_import;
pub use snapshots::{
    Keeper, KeptScans, LoadedBatch, StreamRequest, Streamed, scan_keeping, stream_snapshot,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use source::hooks;
use source::{Scan, ScannedItem, SourceKind};
pub use source::{
    Uncontained, contained_dir, contained_path, contained_repo, strip_windows_verbatim,
};
use store::{ImportRecord, ImportRow, State};
pub use store::{list_items_with_cut, list_manifests_with_cut};

/// Writes a quiesced rollback-mode SQLite database at `path` for cross-crate parity fixtures.
#[doc(hidden)]
pub fn seed_t3_snapshot_db(path: &Path, sql: &str) -> Result<(), String> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(format!("{} already exists", path.display()));
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let conn = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode = DELETE;")
        .map_err(|e| e.to_string())?;
    conn.execute_batch(sql).map_err(|e| e.to_string())?;
    add_t3_lookup_indexes(&conn).map_err(|e| e.to_string())
}

/// Adds the thread lookup indexes every real database has; the T3 reader refuses to scan without them.
fn add_t3_lookup_indexes(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for (table, column) in [
        ("projection_thread_messages", "thread_id"),
        ("projection_thread_sessions", "thread_id"),
        ("provider_session_runtime", "thread_id"),
        ("orchestration_v2_projection_messages", "thread_id"),
        ("orchestration_v2_projection_provider_sessions", "thread_id"),
        ("orchestration_v2_projection_provider_threads", "thread_id"),
        ("orchestration_v2_projection_plans", "thread_id"),
        ("orchestration_v2_projection_subagents", "thread_id"),
        ("orchestration_v2_projection_subagents", "child_thread_id"),
    ] {
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
            [table, column],
            |row| row.get(0),
        )?;
        if present {
            tx.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS seed_{table}_{column} ON {table}({column});"
            ))?;
        }
    }
    tx.commit()
}

#[doc(hidden)]
pub const MAX_MIGRATED_THREAD_MESSAGES: usize = 500;
const UNSCRUBBED_MIGRATION_REDACTED: &str =
    "[Content redacted during migration due to unparsed sensitive text]";
const SOURCE_CHANGED: &str =
    "The import source changed after its preview. Preview the import again.";
const ITEM_DRIFTED: &str =
    "A selected item is gone or was moved to another project or folder. Preview the import again.";
const IMPORT_PREFERENCES_META_KEY: &str = "import.preferences";

#[doc(hidden)]
pub const MANIFESTS: &str = "imports";
const ITEMS: &str = "import_items";
const PROJECTS: &str = "projects";
const MISSIONS: &str = "missions";
const AGENTS: &str = "agents";
const THREADS: &str = "threads";
const TRANSCRIPT: &str = "transcript";
const MCP_SERVERS: &str = "mcp_servers";

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum WorkspaceClassification {
    Repo(String),
    Dir(String),
    Imported,
}

/// Source scan and preloaded snapshot data taken at admission off the writer lock.
pub struct Admitted {
    #[doc(hidden)]
    pub scan: Result<Scan, Rejection>,
    #[doc(hidden)]
    pub thread_turns: BTreeMap<String, snapshots::LoadedThreadTurns>,
    #[doc(hidden)]
    pub workspace_kinds: BTreeMap<String, WorkspaceClassification>,
}

impl Admitted {
    #[doc(hidden)]
    pub fn err(rejection: Rejection) -> Self {
        Self {
            scan: Err(rejection),
            thread_turns: BTreeMap::new(),
            workspace_kinds: BTreeMap::new(),
        }
    }

    #[doc(hidden)]
    pub fn from_scan(scan: Result<Scan, Rejection>) -> Self {
        Self {
            scan,
            thread_turns: BTreeMap::new(),
            workspace_kinds: BTreeMap::new(),
        }
    }
}

#[doc(hidden)]
pub fn classify_workspace(root: &str, state_dir: &Path) -> WorkspaceClassification {
    let path = Path::new(root);
    if !akort_proto::is_repo_root_path(akort_proto::strip_windows_verbatim_drive(root)) {
        tracing::warn!(
            root,
            "workspace root cannot be bound; its project is imported unbound"
        );
        return WorkspaceClassification::Imported;
    }
    let target = match akort_host_fs::worktree::inspect_git_checkout(path) {
        Ok(akort_host_fs::worktree::GitCheckoutKind::LinkedWorktree {
            main_repo_root: Some(main),
        }) => {
            tracing::debug!(
                root,
                main_root = %main,
                "classifying live linked git worktree via main repository root"
            );
            main
        }
        Ok(
            akort_host_fs::worktree::GitCheckoutKind::LinkedWorktree {
                main_repo_root: None,
            }
            | akort_host_fs::worktree::GitCheckoutKind::DanglingLinkedWorktree,
        ) => {
            tracing::debug!(
                root,
                "unparented or dangling linked git worktree cannot be bound; importing unbound"
            );
            return WorkspaceClassification::Imported;
        }
        Ok(
            akort_host_fs::worktree::GitCheckoutKind::None
            | akort_host_fs::worktree::GitCheckoutKind::Standalone,
        ) => root.to_owned(),
        Err(err) => {
            tracing::warn!(
                root,
                ?err,
                "git checkout inspection failed during workspace classification; importing unbound"
            );
            return WorkspaceClassification::Imported;
        }
    };
    if !akort_proto::is_repo_root_path(akort_proto::strip_windows_verbatim_drive(&target)) {
        return WorkspaceClassification::Imported;
    }
    let target_path = Path::new(&target);
    if let Ok(canonical) = contained_repo(target_path, state_dir)
        && let Some(canonical_str) = canonical.to_str()
    {
        return WorkspaceClassification::Repo(canonical_str.to_owned());
    }
    if let Ok(canonical) = contained_path(target_path, state_dir)
        && canonical.is_dir()
        && let Some(canonical_str) = canonical.to_str()
    {
        return WorkspaceClassification::Dir(canonical_str.to_owned());
    }
    WorkspaceClassification::Imported
}

fn mtime_ns_to_timestamp(mtime_ns: i64) -> Option<prost_types::Timestamp> {
    if mtime_ns <= 0 {
        return None;
    }
    let dt = chrono::DateTime::from_timestamp(
        mtime_ns.div_euclid(1_000_000_000),
        mtime_ns.rem_euclid(1_000_000_000) as u32,
    )?;
    Some(akort_proto::utc_to_timestamp(dt))
}

#[doc(hidden)]
pub fn preview_import(
    tx: &mut Tx,
    request: &v1::PreviewImportRequest,
    admitted: Admitted,
) -> Decision {
    let kind = request
        .source_ref
        .as_ref()
        .and_then(|s| SourceKind::parse(&s.kind))
        .ok_or_else(invalid)?;
    let scan = admitted.scan?;
    if !source::unchanged(kind, &scan.path, &scan.fingerprint) {
        return Err(revision_conflict(0));
    }
    if matches!(kind, SourceKind::Repo | SourceKind::Dir)
        && let (Some(dest), Some(dest_fp)) = (
            scan.resolved_workspace_root.as_deref(),
            scan.resolved_fingerprint.as_ref(),
        )
        && !source::unchanged(SourceKind::Repo, dest, dest_fp)
    {
        return Err(revision_conflict(0));
    }
    let mission_id = requested_mission(&request.meta);
    if let Some(ref mid) = mission_id
        && tx.get::<v1::Mission>(mid).is_none()
    {
        return Err(not_found());
    }
    let id = tx.next_id("import");
    if kind.is_snapshot() {
        return preview_snapshot(tx, kind, id, scan, mission_id);
    }
    let target_path = scan
        .resolved_workspace_root
        .as_deref()
        .unwrap_or(&scan.path);
    let duplicate = has_copy(tx, kind, target_path)?;
    let workspace_root =
        matches!(kind, SourceKind::Repo | SourceKind::Dir).then(|| target_path.to_owned());
    let updated_at = mtime_ns_to_timestamp(scan.fingerprint.mtime_ns);
    let (resolved_workspace_root, resolved_fingerprint) =
        if matches!(kind, SourceKind::Repo | SourceKind::Dir) {
            (
                Some(
                    scan.resolved_workspace_root
                        .unwrap_or_else(|| scan.path.clone()),
                ),
                Some(
                    scan.resolved_fingerprint
                        .unwrap_or_else(|| scan.fingerprint.clone()),
                ),
            )
        } else {
            (None, None)
        };
    let record = ImportRecord {
        manifest: Some(v1::ImportManifest {
            r#ref: Some(tx.make_ref(MANIFESTS, &id, 1)),
            source_ref: Some(tx.make_ref(kind.as_str(), &scan.path, 0)),
            status: Some(State::Previewed.status() as i32),
            item_count: 1,
            duplicate_count: u64::from(duplicate),
            created_at: Some(ts(tx.now)),
        }),
        items: vec![v1::ImportItem {
            r#ref: Some(tx.make_ref(ITEMS, &id, 1)),
            manifest_id: id.clone(),
            source_path: scan.path.clone(),
            disposition: Some(disposition(duplicate) as i32),
            copy_ref: None,
            workspace_root,
            updated_at,
            ..Default::default()
        }],
        duplicate_policy: None,
        fingerprint: Some(scan.fingerprint),
        created: Vec::new(),
        mission_id,
        selected_item_ids: Vec::new(),
        resolved_workspace_root,
        resolved_fingerprint,
    };
    insert_previewed(tx, id, kind, scan.path, record)
}

fn insert_previewed(
    tx: &mut Tx,
    id: String,
    kind: SourceKind,
    path: String,
    record: ImportRecord,
) -> Decision {
    let row = ImportRow {
        id,
        actor: tx.actor.to_owned(),
        kind,
        path,
        state: State::Previewed,
        record,
    };
    store::insert(tx.sql(), &row, tx.now.timestamp_millis())?;
    Ok(Accepted::completed(1, manifest_ref(&row)))
}

#[doc(hidden)]
pub fn stage_import(tx: &mut Tx, request: &v1::StageImportRequest, admitted: Admitted) -> Decision {
    akort_proto::validate_stage_import(request).map_err(|_| invalid())?;
    let policy = match request.duplicate_policy {
        None => v1::DuplicatePolicy::Skip,
        Some(raw) => v1::DuplicatePolicy::try_from(raw).map_err(|_| invalid())?,
    };
    if policy == v1::DuplicatePolicy::Replace {
        return Err(unsupported());
    }
    let mut row = load_manifest(tx, request.manifest_ref.as_ref())?;
    let from = advance(&mut row, &request.meta, State::Staged)?;
    let scan = fence(&row, admitted.scan)?;
    if !request.selected_item_ids.is_empty()
        && request
            .selected_item_ids
            .iter()
            .any(|id| !row.record.contains_item_id(id))
    {
        return Err(invalid());
    }
    row.record.duplicate_policy = Some(policy as i32);
    if row.kind.is_snapshot() {
        let copied = store::copied_item_paths(tx.sql(), row.kind)?;
        let committed_threads = committed_thread_identities(tx, row.kind)?;
        let plan = scan.migration.as_ref().ok_or_else(invalid)?;
        let owned = find_owned_items(tx, plan, &committed_threads, Some(&row.record.items))?;
        let scanned_by_path: HashMap<&str, &ScannedItem> = scan
            .items
            .iter()
            .map(|item| (item.source_path.as_str(), item))
            .collect();
        let requested_selected: HashSet<&str> = request
            .selected_item_ids
            .iter()
            .map(String::as_str)
            .collect();
        let is_wanted = |item: &v1::ImportItem| {
            requested_selected.is_empty()
                || requested_selected.contains(item.source_path.as_str())
                || item
                    .r#ref
                    .as_ref()
                    .is_some_and(|r| requested_selected.contains(r.id.as_str()))
        };
        let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
        // Before the dispositions below, which would hide an item whose new place is a duplicate.
        let previewed = row.record.items.iter();
        let selected = previewed.filter(|item| {
            is_wanted(item) && item.disposition != skipped && !owned.contains(&item.source_path)
        });
        let paths = selected.clone().map(|item| item.source_path.as_str());
        let has_drifted = consistency::has_drifted(selected.clone(), plan)
            || worktree_collapse::leads_elsewhere(&paths.collect(), plan, &BTreeMap::new());
        for item in &mut row.record.items {
            let disp = match scanned_by_path.get(item.source_path.as_str()) {
                Some(scanned) => snapshot_item_disposition(tx, scanned, plan, &copied, &owned)?,
                None => v1::ImportItemDisposition::Skipped,
            };
            item.disposition = Some(disp as i32);
        }
        let duplicate_count = duplicates(&row.record.items);
        if policy == v1::DuplicatePolicy::Skip {
            for item in &mut row.record.items {
                if item.disposition == Some(v1::ImportItemDisposition::Duplicate as i32) {
                    item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                }
            }
        }
        if !request.selected_item_ids.is_empty() {
            row.record.apply_selection(&request.selected_item_ids);
            row.record.selected_item_ids = request.selected_item_ids.clone();
        } else {
            row.record.selected_item_ids.clear();
            row.record.apply_selection(&[]);
        }
        if row.kind == SourceKind::T3Code {
            let selected = |_, item: &v1::ImportItem| {
                item.selected != Some(false) && item.disposition != skipped
            };
            consistency::check_preview(&row.record.items, selected, plan, &BTreeMap::new())?;
        }
        if has_drifted {
            return Err(drifted(&row));
        }
        if let Some(manifest) = row.record.manifest.as_mut() {
            manifest.duplicate_count = duplicate_count;
        }
        return save(tx, &row, from);
    }
    if matches!(row.kind, SourceKind::Repo | SourceKind::Dir) {
        row.record.resolved_workspace_root = Some(
            scan.resolved_workspace_root
                .clone()
                .unwrap_or_else(|| row.path.clone()),
        );
        row.record.resolved_fingerprint = Some(
            scan.resolved_fingerprint
                .clone()
                .unwrap_or_else(|| scan.fingerprint.clone()),
        );
    }
    let target_path = scan.resolved_workspace_root.as_deref().unwrap_or(&row.path);
    let duplicate = has_copy(tx, row.kind, target_path)?;
    for item in &mut row.record.items {
        item.disposition = Some(disposition(duplicate) as i32);
        if matches!(row.kind, SourceKind::Repo | SourceKind::Dir) {
            item.workspace_root = Some(target_path.to_owned());
        }
    }
    if !request.selected_item_ids.is_empty() {
        row.record.apply_selection(&request.selected_item_ids);
        row.record.selected_item_ids = request.selected_item_ids.clone();
    } else {
        row.record.selected_item_ids.clear();
    }
    if let Some(manifest) = row.record.manifest.as_mut() {
        manifest.duplicate_count = u64::from(duplicate);
    }
    save(tx, &row, from)
}

#[doc(hidden)]
pub fn commit_import(
    tx: &mut Tx,
    request: &v1::CommitImportRequest,
    admitted: Admitted,
) -> Decision {
    let mut row = load_manifest(tx, request.manifest_ref.as_ref())?;
    let from = advance(&mut row, &request.meta, State::Committed)?;
    let scan = fence(&row, admitted.scan)?;
    row.record.mission_id = commit_mission(tx, &row, &request.meta)?;
    let keep_both = keeps_both(&row);
    if row.kind.is_snapshot() {
        return commit_snapshot(
            tx,
            row,
            from,
            &scan,
            &admitted.thread_turns,
            &admitted.workspace_kinds,
            keep_both,
        );
    }
    let target_path = scan.resolved_workspace_root.as_deref().unwrap_or(&row.path);
    if has_copy(tx, row.kind, target_path)? && !keep_both {
        for item in &mut row.record.items {
            item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
            item.verified_existing_copy = Some(true);
            if matches!(row.kind, SourceKind::Repo | SourceKind::Dir) {
                item.workspace_root = Some(target_path.to_owned());
            }
        }
        return save(tx, &row, from);
    }
    let (copy, created) = match row.kind {
        SourceKind::Repo => create_project(tx, target_path, REPO_BINDING_KIND)?,
        SourceKind::Dir => create_project(tx, target_path, DIR_BINDING_KIND)?,
        _ => create_transcript(
            tx,
            &row.id,
            &row.actor,
            row.record.mission_id.as_deref(),
            &scan.turns,
        ),
    };
    row.record.created = created;
    for item in &mut row.record.items {
        item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
        item.copy_ref = Some(copy.clone());
        if matches!(row.kind, SourceKind::Repo | SourceKind::Dir) {
            item.workspace_root = Some(target_path.to_owned());
        }
    }
    let accepted = save(tx, &row, from)?;
    Ok(Accepted::completed(accepted.revision, Some(copy)))
}

/// The mission that preview and commit scope the import to; it must exist, and both must name the same.
fn commit_mission(
    tx: &Tx,
    row: &ImportRow,
    meta: &Option<v1::CommandMeta>,
) -> Result<Option<String>, Rejection> {
    let previewed = row.record.mission_id.clone();
    let mission = match (previewed, requested_mission(meta)) {
        (Some(previewed), Some(requested)) if previewed != requested => return Err(invalid()),
        (previewed, requested) => previewed.or(requested),
    };
    if let Some(id) = &mission
        && tx.get::<v1::Mission>(id).is_none()
    {
        return Err(not_found());
    }
    Ok(mission)
}

fn keeps_both(row: &ImportRow) -> bool {
    row.record.duplicate_policy == Some(v1::DuplicatePolicy::KeepBoth as i32)
}

#[doc(hidden)]
pub fn cancel_import(tx: &mut Tx, request: &v1::CancelImportRequest) -> Decision {
    let mut row = load_manifest(tx, request.manifest_ref.as_ref())?;
    if row.state == State::Staged && !row.record.created.is_empty() {
        return commit::batch::settle_cancelled(tx, row, &request.meta);
    }
    let from = advance(&mut row, &request.meta, State::Cancelled)?;
    save(tx, &row, from)
}

fn load_manifest(tx: &Tx, manifest: Option<&v1::Ref>) -> Result<ImportRow, Rejection> {
    let manifest = manifest
        .filter(|r| r.kind == MANIFESTS && !r.id.is_empty())
        .ok_or_else(invalid)?;
    store::load(tx.sql(), &manifest.id, tx.actor)
}

/// Revision-fenced state move of a row already loaded for its actor; returns the state the row left.
fn advance(
    row: &mut ImportRow,
    meta: &Option<v1::CommandMeta>,
    to: State,
) -> Result<State, Rejection> {
    expect_revision(meta, row.record.revision())?;
    if !row.state.can_move_to(to) {
        return Err(revision_conflict(row.record.revision()));
    }
    let from = row.state;
    row.state = to;
    if let Some(manifest) = row.record.manifest.as_mut() {
        manifest.status = Some(to.status() as i32);
        if let Some(r) = manifest.r#ref.as_mut() {
            r.revision += 1;
        }
    }
    Ok(from)
}

/// The source is no longer the one that `row`, already advanced, was previewed from.
fn stale(row: &ImportRow) -> Rejection {
    revision_conflict(row.record.revision().saturating_sub(1)).with_reason(SOURCE_CHANGED)
}

/// Like `stale`, for a selected item that is not there any more or has another project or folder.
fn drifted(row: &ImportRow) -> Rejection {
    stale(row).with_reason(ITEM_DRIFTED)
}

/// Root-identity fence for repos and dirs, content fence for sessions; live-safe root containment fence for snapshots.
fn fence(row: &ImportRow, scan: Result<Scan, Rejection>) -> Result<Scan, Rejection> {
    let scan = scan.map_err(|rejection| {
        if rejection.issue().provider.is_some() {
            rejection
        } else {
            stale(row)
        }
    })?;
    if row.kind.is_snapshot() {
        fence_snapshot(row, &scan)?;
        return Ok(scan);
    }
    let Some(expected) = row.record.fingerprint.as_ref() else {
        return Err(stale(row));
    };
    if scan.path != row.path
        || !expected.same_source(row.kind, &scan.fingerprint)
        || !source::unchanged(row.kind, &scan.path, &scan.fingerprint)
    {
        return Err(stale(row));
    }
    if matches!(row.kind, SourceKind::Repo | SourceKind::Dir) {
        let actual_dest = scan
            .resolved_workspace_root
            .as_deref()
            .unwrap_or(&scan.path);
        let actual_fp = scan
            .resolved_fingerprint
            .as_ref()
            .unwrap_or(&scan.fingerprint);
        let dest_kind = if scan.resolved_workspace_root.is_some() {
            SourceKind::Repo
        } else {
            row.kind
        };
        let (Some(exp_dest), Some(exp_fp)) = (
            row.record.resolved_workspace_root.as_deref(),
            row.record.resolved_fingerprint.as_ref(),
        ) else {
            return Err(stale(row));
        };
        if actual_dest != exp_dest || !source::resolves_to(&row.path, exp_dest) {
            return Err(drifted(row));
        }
        if !exp_fp.same_source(dest_kind, actual_fp)
            || !source::unchanged(dest_kind, exp_dest, actual_fp)
        {
            return Err(stale(row));
        }
    }
    Ok(scan)
}

/// Live-safe root containment fence, for the final decision and every batch before it.
fn fence_snapshot(row: &ImportRow, scan: &Scan) -> Result<(), Rejection> {
    let expected = row.record.fingerprint.as_ref();
    let is_same = scan.path == row.path
        && expected.is_some_and(|expected| source::unchanged(row.kind, &scan.path, expected));
    if is_same { Ok(()) } else { Err(stale(row)) }
}

/// Moves the row; the origins of what a batch wrote before are written again with the same value.
fn save(tx: &mut Tx, row: &ImportRow, from: State) -> Decision {
    store::update(tx.sql(), row, from, tx.now.timestamp_millis())?;
    match row.state {
        State::Committed => {
            let origin = origin_of(row);
            write_origins(tx, row, &row.record.created, &origin)?;
            record_committed(tx, row, origin);
        }
        State::Removed => delete_origins(tx, row)?,
        State::Previewed | State::Staged | State::Cancelled => {}
    }
    Ok(Accepted::completed(
        row.record.revision(),
        manifest_ref(row),
    ))
}

/// The `meta` key of the origin of a created entity; only threads and projects have one.
fn origin_key(created: &v1::Ref) -> Option<String> {
    matches!(created.kind.as_str(), MISSIONS | PROJECTS)
        .then(|| import_origin_key(&created.kind, &created.id))
}

fn origin_of(row: &ImportRow) -> ImportOrigin {
    ImportOrigin {
        import_id: row.id.clone(),
        creator: row.actor.clone(),
    }
}

fn origin_keys(row: &ImportRow, created: &[v1::Ref]) -> Result<String, Rejection> {
    let keys: Vec<String> = created.iter().filter_map(origin_key).collect();
    serde_json::to_string(&keys).map_err(|error| origins_failed(row, error))
}

fn origins_failed(row: &ImportRow, error: impl std::fmt::Display) -> Rejection {
    tracing::error!(import = %row.id, %error, "the origins of an import cannot be stored; it is refused");
    unsupported()
}

/// One statement for any number of threads, which all share one value.
fn write_origins(
    tx: &Tx,
    row: &ImportRow,
    created: &[v1::Ref],
    origin: &ImportOrigin,
) -> Result<(), Rejection> {
    let value = encode_import_origin(origin).map_err(|error| origins_failed(row, error))?;
    tx.sql()
        .execute(
            "INSERT INTO meta (key, value) SELECT value, ?2 FROM json_each(?1) WHERE TRUE
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [origin_keys(row, created)?, value],
        )
        .map_err(|error| origins_failed(row, error))?;
    Ok(())
}

fn delete_origins(tx: &Tx, row: &ImportRow) -> Result<(), Rejection> {
    tx.sql()
        .execute(
            "DELETE FROM meta WHERE key IN (SELECT value FROM json_each(?1))",
            [origin_keys(row, &row.record.created)?],
        )
        .map_err(|error| origins_failed(row, error))?;
    Ok(())
}

fn record_committed(tx: &mut Tx, row: &ImportRow, origin: ImportOrigin) {
    let mut draft = ActivityDraft::new(ActivityKind::ImportCommitted, ActivitySeverity::Success);
    draft.audience = DraftAudience::Import(origin);
    draft.subject = Some(tx.make_ref(MANIFESTS, &row.id, 0));
    draft.subject_title = source_title(row).to_owned();
    tx.record_activity(draft);
}

/// The folder's own name for a repo or folder, never its path; else the name of the source.
fn source_title(row: &ImportRow) -> &str {
    let source = source_display_name(row.kind);
    if !matches!(row.kind, SourceKind::Repo | SourceKind::Dir) {
        return source;
    }
    let resolved = row.record.resolved_workspace_root.as_deref();
    let folder = Path::new(resolved.unwrap_or(&row.path)).file_name();
    let name = folder.and_then(|name| name.to_str()).map(str::trim);
    name.filter(|name| name.chars().any(is_visible_char))
        .unwrap_or_else(|| {
            tracing::warn!(import = %row.id, source, "the imported folder has no readable name; its event names the source");
            source
        })
}

/// Not whitespace, a control or one of Unicode's `Default_Ignorable_Code_Point`s, which draw nothing on their own.
fn is_visible_char(c: char) -> bool {
    !c.is_whitespace()
        && !c.is_control()
        && !matches!(
            c,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{061c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fff8}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

fn manifest_ref(row: &ImportRow) -> Option<v1::Ref> {
    row.record.manifest.as_ref().and_then(|m| m.r#ref.clone())
}

fn disposition(duplicate: bool) -> v1::ImportItemDisposition {
    if duplicate {
        v1::ImportItemDisposition::Duplicate
    } else {
        v1::ImportItemDisposition::New
    }
}

fn has_copy(tx: &Tx, kind: SourceKind, path: &str) -> Result<bool, Rejection> {
    match kind {
        SourceKind::Repo | SourceKind::Dir => Ok(project_bound_to(tx.sql(), path)?.is_some()),
        _ => Ok(store::copied_item_paths(tx.sql(), kind)?.contains(path)),
    }
}

/// A project whose workspace is its repo or dir binding, so docs, verify and launches all resolve the same root.
fn create_project(
    tx: &mut Tx,
    path: &str,
    binding_kind: &str,
) -> Result<(v1::Ref, Vec<v1::Ref>), Rejection> {
    let id = crate::projects::next_project_id(tx);
    let name = akort_host_fs::worktree::workspace_basename(path)
        .unwrap_or(path)
        .to_owned();
    let project_ref = tx.make_ref(PROJECTS, &id, 1);
    bind_repo(tx, &id, binding_kind, path, None)?;
    tx.put(v1::Project {
        r#ref: Some(project_ref.clone()),
        name,
        workspace_ref: Some(tx.make_ref(binding_kind, path, 0)),
        created_at: Some(ts(tx.now)),
        settings: None,
    });
    Ok((project_ref.clone(), vec![project_ref]))
}

fn requested_mission(meta: &Option<v1::CommandMeta>) -> Option<String> {
    meta.as_ref()
        .and_then(|meta| meta.target.as_ref())
        .and_then(|target| target.mission_id.as_deref())
        .filter(|mission_id| !mission_id.is_empty())
        .map(str::to_owned)
}

/// Inert, read-only, scrubbed transcript scoped to its import's creator and optional mission.
fn create_transcript(
    tx: &mut Tx,
    import_id: &str,
    creator: &str,
    mission_id: Option<&str>,
    turns: &[source::SessionTurn],
) -> (v1::Ref, Vec<v1::Ref>) {
    let thread_id = format!("{IMPORT_THREAD_PREFIX}{import_id}");
    let turn_id = format!("turn-{thread_id}");
    let scrubbed_turns: Vec<source::ScrubOutcome> = turns
        .iter()
        .map(|turn| source::scrub_session_text(&turn.text))
        .collect();
    let all_scrubbed = !turns.is_empty()
        && turns.iter().all(|turn| turn.scrubbed)
        && scrubbed_turns.iter().all(|outcome| outcome.fully_scrubbed);
    let author_id = encode_imported_author(&ImportedThreadScope {
        import_id: import_id.to_owned(),
        creator: creator.to_owned(),
        mission_id: mission_id.map(str::to_owned),
        scrubbed: all_scrubbed,
    });
    let mut created = Vec::with_capacity(turns.len());
    for (index, (turn, scrubbed)) in turns.iter().zip(scrubbed_turns).enumerate() {
        let id = tx.next_id(TRANSCRIPT);
        let item_ref = tx.make_ref(TRANSCRIPT, &id, 1);
        let (role, label) = if turn.assistant {
            (
                v1::TranscriptSpeakerRole::TranscriptSpeakerAgent,
                "Imported assistant",
            )
        } else {
            (
                v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                "Imported user",
            )
        };
        tx.put(v1::TranscriptItem {
            r#ref: Some(item_ref.clone()),
            thread_id: thread_id.clone(),
            turn_id: turn_id.clone(),
            ordinal: index as u64 + 1,
            occurred_at: Some(ts(tx.now)),
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: author_id.clone(),
                text: scrubbed.text,
                continuation_ref: None,
                author_role: Some(role as i32),
                author_label: Some(label.to_owned()),
            })),
            ..Default::default()
        });
        created.push(item_ref);
    }
    (tx.make_ref(THREADS, &thread_id, 0), created)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;

#[cfg(test)]
mod activity_tests;
#[cfg(test)]
mod open_then_history_tests;
#[cfg(test)]
mod scratch_tests;
#[cfg(test)]
mod worktree_change_tests;
#[cfg(test)]
mod worktree_direct_tests;
#[cfg(test)]
mod worktree_tests;
