// SPDX-License-Identifier: AGPL-3.0-only
//! Import pipeline: PreviewImport -> StageImport -> CommitImport, with CancelImport and RemoveImport.
//! Source IO runs at admission (`admit_*`, off the writer); decisions only re-fence the scanned identity.

mod snapshots;
mod source;
mod store;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use akort_proto::v1::{self, IssueCode};

use crate::clock::ts;
use crate::daemon::{Actor, AkortDaemon};
use crate::docs::{REPO_BINDING_KIND, bind_repo, bound_root, project_bound_to, unbind_repo};
use crate::error::{
    Rejection, gate_blocked, invalid, issue, not_found, revision_conflict, unsupported,
};
use crate::harness::session_store::{
    MigratedThreadMeta, delete_migrated_thread_meta, write_migrated_thread_meta,
};
use crate::harness::workspace::DIR_BINDING_KIND;
use crate::harness::{
    MCP_SERVER_GENERATION_META_PREFIX, McpServerDrainAction, McpServerDrainEvent,
    OUTBOX_KIND_MCP_SERVER_DRAIN,
};
use crate::mcp::pool::{
    ConfigValue, ExternalMcpServerConfig, ExternalMcpTransport, MCP_SERVER_CONFIG_META_PREFIX,
    validate_external_segment, validate_transport,
};
use crate::mcp::{EXTERNAL_TOOL_PREFIX, MCP_TOOL_PREFIX};
use crate::mission::expect_revision;
use crate::state::{AgentMeta, MissionMeta};
use crate::storage::{Accepted, Decision, Tx, read_meta, set_meta};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use source::hooks;
use source::{MigrationMcpTransport, MigrationPlan, Scan, ScannedItem, SourceKind};
pub use source::{
    Uncontained, contained_dir, contained_path, contained_repo, strip_windows_verbatim,
};
use store::{ImportRecord, ImportRow, State};
pub use store::{list_items, list_items_with_cut, list_manifests, list_manifests_with_cut};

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
    Ok(())
}

pub const IMPORT_THREAD_PREFIX: &str = "import-";
const IMPORT_AUTHOR_PREFIX: &str = "import:v1:";
const MAX_MIGRATED_THREAD_MESSAGES: usize = 500;
const UNSCRUBBED_MIGRATION_REDACTED: &str =
    "[Content redacted during migration due to unparsed sensitive text]";
const IMPORTED_WORKSPACE_KIND: &str = "imported_workspace";
const IMPORT_PREFERENCES_META_KEY: &str = "import.preferences";

/// Canonical scope metadata carried by every scrubbed imported session `TranscriptItem`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportedThreadScope {
    pub import_id: String,
    pub creator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<String>,
    pub scrubbed: bool,
}

pub fn encode_imported_author(scope: &ImportedThreadScope) -> String {
    let json = serde_json::to_string(scope).unwrap_or_default();
    format!("{IMPORT_AUTHOR_PREFIX}{json}")
}

pub fn parse_imported_author(author_id: &str) -> Option<ImportedThreadScope> {
    let raw = author_id.strip_prefix(IMPORT_AUTHOR_PREFIX)?;
    let scope: ImportedThreadScope = serde_json::from_str(raw).ok()?;
    if scope.import_id.is_empty()
        || scope.creator.is_empty()
        || scope.mission_id.as_deref().is_some_and(str::is_empty)
    {
        return None;
    }
    Some(scope)
}

const MANIFESTS: &str = "imports";
const ITEMS: &str = "import_items";
const PROJECTS: &str = "projects";
const MISSIONS: &str = "missions";
const AGENTS: &str = "agents";
const PINS: &str = "pins";
const THREADS: &str = "threads";
const TRANSCRIPT: &str = "transcript";
const MCP_SERVERS: &str = "mcp_servers";

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkspaceClassification {
    Repo(String),
    Dir(String),
    Imported,
}

/// Source scan and preloaded snapshot data taken at admission off the writer lock.
pub struct Admitted {
    scan: Result<Scan, Rejection>,
    thread_turns: BTreeMap<String, source::LoadedThreadTurns>,
    workspace_kinds: BTreeMap<String, WorkspaceClassification>,
}

impl Admitted {
    fn err(rejection: Rejection) -> Self {
        Self {
            scan: Err(rejection),
            thread_turns: BTreeMap::new(),
            workspace_kinds: BTreeMap::new(),
        }
    }

    fn from_scan(scan: Result<Scan, Rejection>) -> Self {
        Self {
            scan,
            thread_turns: BTreeMap::new(),
            workspace_kinds: BTreeMap::new(),
        }
    }
}

pub(crate) async fn admit_preview(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::PreviewImportRequest,
) -> Admitted {
    let source = request.source_ref.clone();
    let Some(kind) = source.as_ref().and_then(|s| SourceKind::parse(&s.kind)) else {
        return Admitted::err(invalid());
    };
    let raw = source.map(|s| s.id).unwrap_or_default();
    scan_off_writer(daemon, actor, kind, raw).await
}

pub(crate) async fn admit_stage(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::StageImportRequest,
) -> Admitted {
    rescan(daemon, actor, request.manifest_ref.as_ref()).await
}

pub(crate) async fn admit_commit(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CommitImportRequest,
) -> Admitted {
    let Some(id) = request
        .manifest_ref
        .as_ref()
        .filter(|r| r.kind == MANIFESTS && !r.id.is_empty())
        .map(|r| r.id.clone())
    else {
        return Admitted::err(invalid());
    };
    if matches!(actor.kind, crate::authz::ActorKind::Agent { .. }) {
        return Admitted::err(issue(IssueCode::PermissionDenied));
    }
    let principal = actor.principal.clone();
    let loaded = daemon
        .store
        .read_sql(move |sql| Ok(store::load(sql, &id, &principal).ok()))
        .await;
    let row = match loaded {
        Ok(Some(row)) => row,
        Ok(None) => return Admitted::err(not_found()),
        Err(_) => return Admitted::err(unsupported()),
    };
    if row.state != State::Staged {
        return Admitted::err(revision_conflict(row.record.revision()));
    }
    if !row.kind.is_snapshot() {
        return scan_off_writer(daemon, actor, row.kind, row.path).await;
    }
    let selected_thread_paths: Vec<String> = row
        .record
        .items
        .iter()
        .filter(|item| {
            item.item_kind.as_deref() == Some("thread")
                && item.selected != Some(false)
                && item.disposition != Some(v1::ImportItemDisposition::Skipped as i32)
        })
        .map(|item| item.source_path.clone())
        .collect();
    let kind = row.kind;
    let path = row.path;
    let state_dir = daemon.state_dir().to_path_buf();
    let admitted = tokio::task::spawn_blocking(move || {
        let scan = source::scan(kind, &path, &state_dir)?;
        let thread_turns = source::load_snapshot_threads_turns(
            kind,
            Path::new(&scan.path),
            &state_dir,
            &selected_thread_paths,
            MAX_MIGRATED_THREAD_MESSAGES,
        )?;
        let mut workspace_kinds = BTreeMap::new();
        if let Some(plan) = &scan.migration {
            for project in &plan.projects {
                if let Some(root) = &project.workspace_root {
                    workspace_kinds
                        .entry(root.clone())
                        .or_insert_with(|| classify_workspace(root, &state_dir));
                }
            }
            for thread in &plan.threads {
                if let Some(root) = &thread.workspace_root {
                    workspace_kinds
                        .entry(root.clone())
                        .or_insert_with(|| classify_workspace(root, &state_dir));
                }
            }
        }
        Ok((scan, thread_turns, workspace_kinds))
    })
    .await;
    match admitted {
        Ok(Ok((scan, thread_turns, workspace_kinds))) => Admitted {
            scan: Ok(scan),
            thread_turns,
            workspace_kinds,
        },
        Ok(Err(rejection)) => Admitted::err(rejection),
        Err(_) => Admitted::err(unsupported()),
    }
}

fn classify_workspace(root: &str, state_dir: &Path) -> WorkspaceClassification {
    let path = Path::new(root);
    if let Ok(canonical) = contained_repo(path, state_dir)
        && let Some(canonical_str) = canonical.to_str()
    {
        return WorkspaceClassification::Repo(canonical_str.to_owned());
    }
    if let Ok(canonical) = contained_path(path, state_dir)
        && canonical.is_dir()
        && let Some(canonical_str) = canonical.to_str()
    {
        return WorkspaceClassification::Dir(canonical_str.to_owned());
    }
    WorkspaceClassification::Imported
}

async fn rescan(daemon: &AkortDaemon, actor: &Actor, manifest: Option<&v1::Ref>) -> Admitted {
    let Some(id) = manifest
        .filter(|r| r.kind == MANIFESTS)
        .map(|r| r.id.clone())
    else {
        return Admitted::err(invalid());
    };
    let principal = actor.principal.clone();
    let source = daemon
        .store
        .read_sql(move |sql| store::source_of(sql, &id, &principal))
        .await;
    match source {
        Ok(Some((kind, path))) => match SourceKind::parse(&kind) {
            Some(kind) => scan_off_writer(daemon, actor, kind, path).await,
            None => Admitted::err(invalid()),
        },
        Ok(None) => Admitted::err(not_found()),
        Err(_) => Admitted::err(unsupported()),
    }
}

async fn scan_off_writer(
    daemon: &AkortDaemon,
    actor: &Actor,
    kind: SourceKind,
    raw: String,
) -> Admitted {
    if matches!(actor.kind, crate::authz::ActorKind::Agent { .. }) {
        return Admitted::err(issue(IssueCode::PermissionDenied));
    }
    let state_dir = daemon.state_dir().to_path_buf();
    let scanned = tokio::task::spawn_blocking(move || source::scan(kind, &raw, &state_dir)).await;
    Admitted::from_scan(scanned.unwrap_or_else(|_| Err(unsupported())))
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

pub(crate) fn preview_import(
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
    let duplicate = has_copy(tx, kind, &scan.path)?;
    let workspace_root =
        matches!(kind, SourceKind::Repo | SourceKind::Dir).then(|| scan.path.clone());
    let updated_at = mtime_ns_to_timestamp(scan.fingerprint.mtime_ns);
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
        snapshot_flavor: kind.stored_flavor().map(str::to_owned),
        selected_item_ids: Vec::new(),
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

/// One `ImportItem` per scanned item, enriched with migration metadata and live duplicate detection.
fn preview_snapshot(
    tx: &mut Tx,
    kind: SourceKind,
    id: String,
    scan: Scan,
    mission_id: Option<String>,
) -> Decision {
    let copied = store::copied_item_paths(tx.sql(), kind)?;
    let plan = scan.migration.as_ref().ok_or_else(invalid)?;
    let mut items = Vec::with_capacity(scan.items.len());
    for (index, item) in scan.items.iter().enumerate() {
        let disp = snapshot_item_disposition(tx, item, plan, &copied)?;
        let meta = plan.item_meta.get(&item.source_path);
        items.push(v1::ImportItem {
            r#ref: Some(tx.make_ref(ITEMS, &format!("{id}:{index:06}"), 1)),
            manifest_id: id.clone(),
            source_path: item.source_path.clone(),
            disposition: Some(disp as i32),
            copy_ref: None,
            item_kind: meta.map(|m| m.item_kind.clone()),
            title: meta.map(|m| m.title.clone()),
            detail: meta.map(|m| m.detail.clone()),
            project_key: meta.and_then(|m| m.project_key.clone()),
            message_count: meta.and_then(|m| m.message_count),
            selected: Some(disp != v1::ImportItemDisposition::Skipped),
            workspace_root: meta.and_then(|m| m.workspace_root.clone()),
            updated_at: meta
                .and_then(|m| m.updated_at_ms)
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(akort_proto::utc_to_timestamp),
            verified_existing_copy: None,
        });
    }
    let record = ImportRecord {
        manifest: Some(v1::ImportManifest {
            r#ref: Some(tx.make_ref(MANIFESTS, &id, 1)),
            source_ref: Some(tx.make_ref(kind.as_str(), &scan.path, 0)),
            status: Some(State::Previewed.status() as i32),
            item_count: items.len() as u64,
            duplicate_count: duplicates(&items),
            created_at: Some(ts(tx.now)),
        }),
        items,
        duplicate_policy: None,
        fingerprint: Some(scan.fingerprint),
        created: Vec::new(),
        mission_id,
        snapshot_flavor: kind.stored_flavor().map(str::to_owned),
        selected_item_ids: Vec::new(),
    };
    insert_previewed(tx, id, kind, scan.path, record)
}

fn find_existing_project_for_root(
    tx: &Tx,
    root: &str,
) -> Result<Option<(String, v1::Ref)>, Rejection> {
    if let Some(project_id) = project_bound_to(tx.sql(), root)?
        && let Some(project) = tx.get::<v1::Project>(&project_id)
    {
        let project_ref = project
            .r#ref
            .clone()
            .unwrap_or_else(|| tx.make_ref(PROJECTS, &project_id, 1));
        return Ok(Some((project_id, project_ref)));
    }
    for (project_id, project) in tx.rows::<v1::Project>() {
        if project.workspace_ref.as_ref().is_some_and(|w| w.id == root) {
            let project_ref = project
                .r#ref
                .clone()
                .unwrap_or_else(|| tx.make_ref(PROJECTS, project_id, 1));
            return Ok(Some((project_id.clone(), project_ref)));
        }
    }
    Ok(None)
}

fn committed_thread_identities(
    tx: &Tx,
    source_flavor: &str,
) -> Result<(HashSet<String>, HashSet<String>), Rejection> {
    let prefix = crate::harness::session_store::MIGRATED_THREAD_META_PREFIX;
    let pattern = format!("{prefix}%");
    let mut stmt = tx
        .sql()
        .prepare("SELECT key, value FROM meta WHERE key LIKE ?1")
        .map_err(|_| unsupported())?;
    let rows = stmt
        .query_map(rusqlite::params![pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| unsupported())?;
    let mut thread_ids = HashSet::new();
    let mut native_ids = HashSet::new();
    for row in rows {
        let (key, raw) = row.map_err(|_| unsupported())?;
        let Some(agent_id) = key.strip_prefix(prefix) else {
            continue;
        };
        if tx.get::<v1::Agent>(agent_id).is_none() {
            continue;
        }
        let Ok(meta) = serde_json::from_str::<MigratedThreadMeta>(&raw) else {
            continue;
        };
        if meta.source_flavor != source_flavor {
            continue;
        }
        if !meta.source_thread_id.is_empty() {
            thread_ids.insert(meta.source_thread_id);
        }
        if let Some(native) = meta.native_session_id.filter(|s| !s.is_empty()) {
            native_ids.insert(native);
        }
    }
    Ok((thread_ids, native_ids))
}

fn verify_snapshot_existing_copy(
    tx: &Tx,
    item: &v1::ImportItem,
    plan: &MigrationPlan,
    same_source_copied: &HashSet<String>,
    committed_threads: &(HashSet<String>, HashSet<String>),
) -> Result<bool, Rejection> {
    let kind = plan
        .item_meta
        .get(&item.source_path)
        .map(|m| m.item_kind.as_str())
        .or(item.item_kind.as_deref());
    match kind {
        Some("thread") => {
            let Some(thread) = plan
                .threads
                .iter()
                .find(|t| t.source_path == item.source_path)
            else {
                return Ok(false);
            };
            let native_match = thread
                .native_session_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .is_some_and(|id| committed_threads.1.contains(id));
            if native_match {
                return Ok(true);
            }
            let thread_match =
                !thread.thread_id.is_empty() && committed_threads.0.contains(&thread.thread_id);
            Ok(same_source_copied.contains(&item.source_path) && thread_match)
        }
        Some("project") => {
            if let Some(project) = plan
                .projects
                .iter()
                .find(|p| p.source_path == item.source_path)
                && let Some(root) = project.workspace_root.as_deref()
                && find_existing_project_for_root(tx, root)?.is_some()
            {
                return Ok(true);
            }
            Ok(same_source_copied.contains(&item.source_path))
        }
        Some("mcp_server") => {
            let exists = plan
                .mcp_servers
                .iter()
                .find(|s| s.source_path == item.source_path)
                .is_some_and(|server| {
                    let key = normalize_mcp_server_key(&server.server_key);
                    tx.get::<v1::McpServer>(&key).is_some()
                });
            Ok(exists)
        }
        Some("preferences") => Ok(read_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY)
            .map_err(|_| unsupported())?
            .is_some()),
        _ => Ok(same_source_copied.contains(&item.source_path)),
    }
}

fn snapshot_item_disposition(
    tx: &Tx,
    item: &ScannedItem,
    plan: &MigrationPlan,
    copied: &HashSet<String>,
) -> Result<v1::ImportItemDisposition, Rejection> {
    if item.skipped {
        return Ok(v1::ImportItemDisposition::Skipped);
    }
    let mut is_dup = copied.contains(&item.source_path);
    if !is_dup && let Some(meta) = plan.item_meta.get(&item.source_path) {
        match meta.item_kind.as_str() {
            "project" => {
                if let Some(project) = plan
                    .projects
                    .iter()
                    .find(|p| p.source_path == item.source_path)
                    && let Some(root) = project.workspace_root.as_deref()
                    && find_existing_project_for_root(tx, root)?.is_some()
                {
                    is_dup = true;
                }
            }
            "mcp_server" => {
                if let Some(server) = plan
                    .mcp_servers
                    .iter()
                    .find(|s| s.source_path == item.source_path)
                {
                    let key = normalize_mcp_server_key(&server.server_key);
                    if tx.get::<v1::McpServer>(&key).is_some() {
                        is_dup = true;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(disposition(is_dup))
}

fn duplicates(items: &[v1::ImportItem]) -> u64 {
    items
        .iter()
        .filter(|item| item.disposition == Some(v1::ImportItemDisposition::Duplicate as i32))
        .count() as u64
}

pub(crate) fn stage_import(
    tx: &mut Tx,
    request: &v1::StageImportRequest,
    admitted: Admitted,
) -> Decision {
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
        let plan = scan.migration.as_ref().ok_or_else(invalid)?;
        let scanned_by_path: HashMap<&str, &ScannedItem> = scan
            .items
            .iter()
            .map(|item| (item.source_path.as_str(), item))
            .collect();
        for item in &mut row.record.items {
            let disp = match scanned_by_path.get(item.source_path.as_str()) {
                Some(scanned) => snapshot_item_disposition(tx, scanned, plan, &copied)?,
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
        if let Some(manifest) = row.record.manifest.as_mut() {
            manifest.duplicate_count = duplicate_count;
        }
        return save(tx, &row, from);
    }
    let duplicate = has_copy(tx, row.kind, &row.path)?;
    for item in &mut row.record.items {
        item.disposition = Some(disposition(duplicate) as i32);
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

pub(crate) fn commit_import(
    tx: &mut Tx,
    request: &v1::CommitImportRequest,
    admitted: Admitted,
) -> Decision {
    let mut row = load_manifest(tx, request.manifest_ref.as_ref())?;
    let from = advance(&mut row, &request.meta, State::Committed)?;
    let scan = fence(&row, admitted.scan)?;
    if let Some(commit_mission) = requested_mission(&request.meta) {
        match row.record.mission_id.as_deref() {
            Some(preview_mission) if preview_mission != commit_mission => {
                return Err(invalid());
            }
            Some(_) => {}
            None => row.record.mission_id = Some(commit_mission),
        }
    }
    if let Some(ref mid) = row.record.mission_id
        && tx.get::<v1::Mission>(mid).is_none()
    {
        return Err(not_found());
    }
    let keep_both = row.record.duplicate_policy == Some(v1::DuplicatePolicy::KeepBoth as i32);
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
    if has_copy(tx, row.kind, &row.path)? && !keep_both {
        for item in &mut row.record.items {
            item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
            item.verified_existing_copy = Some(true);
        }
        return save(tx, &row, from);
    }
    let (copy, created) = match row.kind {
        SourceKind::Repo => create_project(tx, &row.path, REPO_BINDING_KIND)?,
        SourceKind::Dir => create_project(tx, &row.path, DIR_BINDING_KIND)?,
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
    }
    let accepted = save(tx, &row, from)?;
    Ok(Accepted::completed(accepted.revision, Some(copy)))
}

fn source_display_name(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::T3Code => "T3 Code",
        SourceKind::ClaudeCode => "Claude Code",
        SourceKind::Codex => "Codex",
        SourceKind::Session => "Session",
        SourceKind::Repo => "Repo",
        SourceKind::Dir => "Folder",
    }
}

fn normalize_mcp_server_key(raw: &str) -> String {
    let mut slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("__") {
        slug = slug.replace("__", "-");
    }
    slug = slug.trim_matches('_').to_owned();
    if slug.is_empty() {
        slug = "imported-server".to_owned();
    } else if slug.starts_with(MCP_TOOL_PREFIX)
        || slug.eq_ignore_ascii_case("akort")
        || slug.starts_with(EXTERNAL_TOOL_PREFIX)
    {
        slug = format!("imported-{slug}");
    }
    if slug.len() > 128 {
        slug.truncate(128);
        slug = slug.trim_end_matches('_').to_owned();
        if slug.is_empty() {
            slug = "imported-server".to_owned();
        }
    }
    slug
}

fn disambiguate_mcp_server_key(tx: &Tx, base: &str) -> String {
    let mut n = 2u64;
    loop {
        let suffix = format!("-{n}");
        let max_base = 128usize.saturating_sub(suffix.len());
        let mut prefix = base.to_owned();
        if prefix.len() > max_base {
            prefix.truncate(max_base);
            prefix = prefix.trim_end_matches('_').to_owned();
            if prefix.is_empty() {
                prefix = "imported".to_owned();
            }
        }
        let candidate = format!("{prefix}{suffix}");
        if tx.get::<v1::McpServer>(&candidate).is_none()
            && validate_external_segment("server_key", &candidate).is_ok()
        {
            return candidate;
        }
        n += 1;
    }
}

fn parse_turn_timestamp(
    raw: Option<&str>,
    fallback: chrono::DateTime<chrono::Utc>,
) -> prost_types::Timestamp {
    raw.and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|parsed| ts(parsed.with_timezone(&chrono::Utc)))
        .unwrap_or_else(|| ts(fallback))
}

fn ensure_fallback_project(
    tx: &mut Tx,
    kind: SourceKind,
    cached: &mut Option<String>,
    created: &mut Vec<v1::Ref>,
    created_projects: &mut Vec<v1::Ref>,
) -> String {
    if let Some(id) = cached.as_ref() {
        return id.clone();
    }
    let fallback_name = format!("Imported ({})", source_display_name(kind));
    let fallback_workspace_id = format!("imported:{}", kind.as_str());
    for (project_id, project) in tx.rows::<v1::Project>() {
        if project.name == fallback_name
            || project
                .workspace_ref
                .as_ref()
                .is_some_and(|w| w.kind == IMPORTED_WORKSPACE_KIND && w.id == fallback_workspace_id)
        {
            *cached = Some(project_id.clone());
            return project_id.clone();
        }
    }
    let id = crate::projects::next_project_id(tx);
    let project_ref = tx.make_ref(PROJECTS, &id, 1);
    tx.put(v1::Project {
        r#ref: Some(project_ref.clone()),
        name: fallback_name,
        workspace_ref: Some(tx.make_ref(IMPORTED_WORKSPACE_KIND, &fallback_workspace_id, 0)),
        created_at: Some(ts(tx.now)),
        settings: None,
    });
    created.push(project_ref.clone());
    created_projects.push(project_ref);
    *cached = Some(id.clone());
    id
}

/// Materializes real projects, continuable missions, external MCP servers, and preferences atomically.
fn commit_snapshot(
    tx: &mut Tx,
    mut row: ImportRow,
    from: State,
    scan: &Scan,
    admitted_turns: &BTreeMap<String, source::LoadedThreadTurns>,
    workspace_kinds: &BTreeMap<String, WorkspaceClassification>,
    keep_both: bool,
) -> Decision {
    let plan = scan.migration.as_ref().ok_or_else(invalid)?;
    let copied = store::copied_item_paths(tx.sql(), row.kind)?;
    let same_source_copied = store::copied_item_paths_for_source(tx.sql(), row.kind, &row.path)?;
    let committed_threads = committed_thread_identities(tx, row.kind.as_str())?;
    let item_index_by_path: HashMap<String, usize> = row
        .record
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.source_path.clone(), index))
        .collect();
    let scanned_by_path: HashMap<&str, &ScannedItem> = scan
        .items
        .iter()
        .map(|item| (item.source_path.as_str(), item))
        .collect();
    let already_copied_flags: Vec<bool> = row
        .record
        .items
        .iter()
        .map(|item| {
            let Some(scanned) = scanned_by_path.get(item.source_path.as_str()) else {
                return Ok(false);
            };
            if scanned.skipped {
                return Ok(false);
            }
            verify_snapshot_existing_copy(tx, item, plan, &same_source_copied, &committed_threads)
        })
        .collect::<Result<Vec<_>, Rejection>>()?;
    let eligible_flags: Vec<bool> = row
        .record
        .items
        .iter()
        .map(|item| {
            item.selected != Some(false)
                && item.disposition != Some(v1::ImportItemDisposition::Skipped as i32)
                && (keep_both || !copied.contains(&item.source_path))
        })
        .collect();
    for item in &mut row.record.items {
        item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
        item.copy_ref = None;
        item.verified_existing_copy = None;
    }

    let mut project_ids: HashMap<String, String> = HashMap::new();
    let mut created_projects: Vec<v1::Ref> = Vec::new();
    let mut created_missions: Vec<v1::Ref> = Vec::new();
    let mut created_mcp_servers: Vec<v1::Ref> = Vec::new();
    let mut fallback_project_id: Option<String> = None;

    for proj in &plan.projects {
        let Some(&idx) = item_index_by_path.get(&proj.source_path) else {
            continue;
        };
        if eligible_flags[idx] {
            if !keep_both
                && let Some(root) = proj.workspace_root.as_deref()
                && let Some((existing_id, existing_ref)) = find_existing_project_for_root(tx, root)?
            {
                project_ids.insert(proj.project_key.clone(), existing_id);
                row.record.items[idx].copy_ref = Some(existing_ref);
                row.record.items[idx].disposition =
                    Some(v1::ImportItemDisposition::Imported as i32);
                continue;
            }
            let id = crate::projects::next_project_id(tx);
            let name = if proj.title.trim().is_empty() {
                proj.project_key.clone()
            } else {
                proj.title.clone()
            };
            let (workspace_ref, bind_target) = match proj.workspace_root.as_deref() {
                Some(root) => match workspace_kinds.get(root) {
                    Some(WorkspaceClassification::Repo(canonical)) => (
                        tx.make_ref(REPO_BINDING_KIND, canonical, 0),
                        Some(canonical.clone()),
                    ),
                    Some(WorkspaceClassification::Dir(canonical)) => (
                        tx.make_ref(DIR_BINDING_KIND, canonical, 0),
                        Some(canonical.clone()),
                    ),
                    Some(WorkspaceClassification::Imported) | None => {
                        (tx.make_ref(IMPORTED_WORKSPACE_KIND, root, 0), None)
                    }
                },
                None => (tx.make_ref(IMPORTED_WORKSPACE_KIND, &name, 0), None),
            };
            let project_ref = tx.make_ref(PROJECTS, &id, 1);
            if let Some(canonical) = bind_target {
                bind_repo(tx, &id, &canonical)?;
            }
            tx.put(v1::Project {
                r#ref: Some(project_ref.clone()),
                name,
                workspace_ref: Some(workspace_ref),
                created_at: Some(ts(tx.now)),
                settings: None,
            });
            row.record.created.push(project_ref.clone());
            created_projects.push(project_ref.clone());
            project_ids.insert(proj.project_key.clone(), id);
            row.record.items[idx].copy_ref = Some(project_ref);
            row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
        } else if let Some(root) = proj.workspace_root.as_deref()
            && let Some((existing_id, _)) = find_existing_project_for_root(tx, root)?
        {
            project_ids.insert(proj.project_key.clone(), existing_id);
        } else if proj.workspace_root.is_none() {
            let name = if proj.title.trim().is_empty() {
                proj.project_key.as_str()
            } else {
                proj.title.as_str()
            };
            if let Some((existing_id, _)) = find_existing_project_for_root(tx, name)? {
                project_ids.insert(proj.project_key.clone(), existing_id);
            }
        }
    }

    for thread in &plan.threads {
        let Some(&idx) = item_index_by_path.get(&thread.source_path) else {
            continue;
        };
        if !eligible_flags[idx] {
            continue;
        }
        let Some(loaded) = admitted_turns.get(&thread.source_path) else {
            continue;
        };
        if loaded.turns.is_empty() {
            continue;
        }
        let project_id = if let Some(pid) = thread
            .project_key
            .as_deref()
            .and_then(|key| project_ids.get(key))
            .cloned()
        {
            pid
        } else if let Some(root) = thread.workspace_root.as_deref()
            && let Some((existing_id, _)) = find_existing_project_for_root(tx, root)?
        {
            existing_id
        } else {
            ensure_fallback_project(
                tx,
                row.kind,
                &mut fallback_project_id,
                &mut row.record.created,
                &mut created_projects,
            )
        };

        let mission_id = tx.next_id("mission");
        let root_id = tx.next_id("agent");
        let root_thread_id = format!("thread-{root_id}");
        let stages = tx.make_ref("stages", "guided", 1);
        let owner_env = tx.env.to_owned();
        tx.internal().missions.insert(
            mission_id.clone(),
            MissionMeta {
                owner_epoch: 1,
                owner_environment_id: owner_env,
                checkpoint: None,
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                target_folders: Vec::new(),
                ..Default::default()
            },
        );
        write_migrated_thread_meta(
            tx.sql(),
            &root_id,
            &MigratedThreadMeta {
                source_flavor: row.kind.as_str().to_owned(),
                source_thread_id: thread.thread_id.clone(),
                source_provider: thread.provider.clone(),
                source_model: thread.model.clone(),
                native_session_id: thread.native_session_id.clone(),
                imported_through_ordinal: loaded.turns.len() as u64,
            },
        )
        .map_err(|_| unsupported())?;

        let title_scrub = source::scrub_session_text(&thread.title);
        let scrubbed_title = if !title_scrub.fully_scrubbed {
            "[Redacted title]".to_owned()
        } else if title_scrub.text.trim().is_empty() {
            thread.thread_id.clone()
        } else {
            title_scrub.text
        };
        let counts = v1::AgentCounts {
            waiting: 1,
            ..Default::default()
        };
        let mission_ref = tx.make_ref(MISSIONS, &mission_id, 1);
        // Emit the mission before its child agent and transcript so event_scope resolves project_id on them.
        tx.put(v1::Mission {
            r#ref: Some(mission_ref.clone()),
            project_id,
            root_id: root_id.clone(),
            title: scrubbed_title,
            stage_ref: Some(stages.clone()),
            pause_phase: Some(v1::PausePhase::Live as i32),
            counts: Some(counts),
            request_count: 0,
            archived: thread.archived,
            ..Default::default()
        });

        tx.internal().agents.insert(
            root_id.clone(),
            AgentMeta {
                mission_id: mission_id.clone(),
                turn_id: format!("turn-{root_id}-{}", loaded.turns.len()),
                turn_settled: true,
                ..Default::default()
            },
        );
        let agent_ref = tx.make_ref(AGENTS, &root_id, 1);
        tx.put(v1::Agent {
            r#ref: Some(agent_ref.clone()),
            parent_id: None,
            thread_id: root_thread_id.clone(),
            title: "Coordinator".to_owned(),
            role_key: "coordinator".to_owned(),
            state: Some(v1::AgentState::Waiting as i32),
            stage_ref: Some(stages),
            execution_environment_id: tx.env.to_owned(),
            ..Default::default()
        });

        for (turn_idx, turn) in loaded.turns.iter().enumerate() {
            let ordinal = turn_idx as u64 + 1;
            let item_id = tx.next_id(TRANSCRIPT);
            let item_ref = tx.make_ref(TRANSCRIPT, &item_id, 1);
            let safe_text = if !turn.fully_scrubbed {
                UNSCRUBBED_MIGRATION_REDACTED.to_owned()
            } else {
                let rescrub = source::scrub_session_text(&turn.text);
                if rescrub.fully_scrubbed {
                    rescrub.text
                } else {
                    UNSCRUBBED_MIGRATION_REDACTED.to_owned()
                }
            };
            let (role, author_id, author_label) = if turn.role == "user" {
                (
                    v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                    "owner".to_owned(),
                    "Owner",
                )
            } else {
                (
                    v1::TranscriptSpeakerRole::TranscriptSpeakerAgent,
                    root_id.clone(),
                    "Assistant",
                )
            };
            tx.put(v1::TranscriptItem {
                r#ref: Some(item_ref.clone()),
                thread_id: root_thread_id.clone(),
                turn_id: format!("turn-{root_id}-{ordinal}"),
                ordinal,
                occurred_at: Some(parse_turn_timestamp(turn.created_at.as_deref(), tx.now)),
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id,
                    text: safe_text,
                    continuation_ref: None,
                    author_role: Some(role as i32),
                    author_label: Some(author_label.to_owned()),
                })),
                ..Default::default()
            });
            row.record.created.push(item_ref);
        }

        row.record.created.push(agent_ref);
        row.record.created.push(mission_ref.clone());
        created_missions.push(mission_ref.clone());
        row.record.items[idx].copy_ref = Some(mission_ref);
        row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
    }

    for server in &plan.mcp_servers {
        let Some(&idx) = item_index_by_path.get(&server.source_path) else {
            continue;
        };
        if !eligible_flags[idx] {
            continue;
        }
        let transport = match &server.transport {
            MigrationMcpTransport::Stdio {
                command,
                args,
                cwd: _,
                safe_env,
            } => ExternalMcpTransport::Stdio {
                command: command.clone(),
                args: args.iter().cloned().map(ConfigValue::Plain).collect(),
                env: safe_env
                    .iter()
                    .map(|(k, v)| (k.clone(), ConfigValue::Plain(v.clone())))
                    .collect(),
            },
            MigrationMcpTransport::Http { url } => ExternalMcpTransport::StreamableHttp {
                url: url.clone(),
                headers: BTreeMap::new(),
            },
        };
        let cfg = ExternalMcpServerConfig {
            transport,
            allowed_roles: None,
            require_tool_approval: true,
            allowed_tools: None,
            workspace_root_flag: None,
            max_tools: None,
            raw_tool_budget_tokens: None,
            tool_budget_tokens: None,
        };
        if validate_transport(&cfg.transport).is_err() {
            continue;
        }
        let mut key = normalize_mcp_server_key(&server.server_key);
        if let Some(existing) = tx.get::<v1::McpServer>(&key) {
            if !keep_both {
                let existing_ref = existing
                    .r#ref
                    .clone()
                    .unwrap_or_else(|| tx.make_ref(MCP_SERVERS, &key, 1));
                row.record.items[idx].copy_ref = Some(existing_ref);
                row.record.items[idx].disposition =
                    Some(v1::ImportItemDisposition::Imported as i32);
                continue;
            }
            key = disambiguate_mcp_server_key(tx, &key);
        }
        let Ok(encoded) = serde_json::to_string(&cfg) else {
            continue;
        };
        if ExternalMcpServerConfig::parse(&key, encoded.as_bytes()).is_err() {
            continue;
        }
        let config_meta_key = format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}");
        let generation_meta_key = format!("{MCP_SERVER_GENERATION_META_PREFIX}{key}");
        let generation_floor = read_meta(tx.sql(), &generation_meta_key)
            .map_err(|_| unsupported())?
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(0);
        let rev = generation_floor + 1;
        set_meta(tx.sql(), &config_meta_key, &encoded).map_err(|_| unsupported())?;
        set_meta(tx.sql(), &generation_meta_key, &rev.to_string()).map_err(|_| unsupported())?;
        let mcp_ref = tx.make_ref(MCP_SERVERS, &key, rev);
        tx.put(v1::McpServer {
            r#ref: Some(mcp_ref.clone()),
            server_key: key.clone(),
            label: server.server_key.clone(),
            transport_key: cfg.transport_key().to_owned(),
            state: Some(v1::McpServerState::Disabled as i32),
            tool_count: 0,
            config_ref: Some(tx.make_ref("mcp_server_config", &key, rev)),
        });
        row.record.created.push(mcp_ref.clone());
        created_mcp_servers.push(mcp_ref.clone());
        row.record.items[idx].copy_ref = Some(mcp_ref);
        row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
    }

    if let Some(prefs) = &plan.preferences
        && let Some(&idx) = item_index_by_path.get("preferences:default")
        && eligible_flags[idx]
        && read_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY)
            .map_err(|_| unsupported())?
            .is_none()
    {
        let payload = serde_json::json!({
            "import_id": row.id,
            "source_flavor": row.kind.as_str(),
            "default_provider": prefs.default_provider,
            "default_model": prefs.default_model,
            "default_effort": prefs.default_effort,
        });
        set_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY, &payload.to_string())
            .map_err(|_| unsupported())?;
        row.record.items[idx].copy_ref = manifest_ref(&row);
        row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
    }

    for (idx, item) in row.record.items.iter_mut().enumerate() {
        if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32)
            && already_copied_flags[idx]
        {
            item.verified_existing_copy = Some(true);
        }
    }

    let primary = created_missions
        .first()
        .or_else(|| created_projects.first())
        .or_else(|| created_mcp_servers.first())
        .cloned()
        .or_else(|| manifest_ref(&row));
    let accepted = save(tx, &row, from)?;
    Ok(Accepted::completed(accepted.revision, primary))
}

pub(crate) fn cancel_import(tx: &mut Tx, request: &v1::CancelImportRequest) -> Decision {
    let mut row = load_manifest(tx, request.manifest_ref.as_ref())?;
    let from = advance(&mut row, &request.meta, State::Cancelled)?;
    save(tx, &row, from)
}

/// Undoes exactly the entities a committed import created, refusing once any was changed, rebound or gained
/// work; it never touches the source on disk.
pub(crate) fn remove_import(tx: &mut Tx, request: &v1::RemoveImportRequest) -> Decision {
    let copy = request
        .copy_ref
        .as_ref()
        .filter(|copy| {
            matches!(
                copy.kind.as_str(),
                PROJECTS | MISSIONS | THREADS | MCP_SERVERS | MANIFESTS
            ) && !copy.id.is_empty()
        })
        .ok_or_else(invalid)?;
    let mut row = if copy.kind == MANIFESTS {
        store::load_committed(tx.sql(), &copy.id, tx.actor)?
    } else {
        store::find_by_copy(tx.sql(), copy, tx.actor)?
    };
    let from = advance(&mut row, &request.meta, State::Removed)?;
    verify_removable(tx, &row, copy)?;

    for created in &row.record.created {
        if created.kind == TRANSCRIPT {
            tx.remove::<v1::TranscriptItem>(&created.id);
            tx.sql()
                .execute(
                    "DELETE FROM transcript_attachments WHERE item_id = ?1",
                    rusqlite::params![&created.id],
                )
                .map_err(|_| unsupported())?;
        }
    }
    for created in &row.record.created {
        if created.kind == PINS {
            tx.remove::<v1::Pin>(&created.id);
        }
    }
    for created in &row.record.created {
        if created.kind == AGENTS {
            tx.remove::<v1::Agent>(&created.id);
            tx.internal().agents.remove(&created.id);
            delete_migrated_thread_meta(tx.sql(), &created.id).map_err(|_| unsupported())?;
        }
    }
    for created in &row.record.created {
        if created.kind == MISSIONS {
            tx.remove::<v1::Mission>(&created.id);
            tx.internal().missions.remove(&created.id);
        }
    }
    for created in &row.record.created {
        if created.kind == PROJECTS {
            if bound_root(tx.sql(), &created.id)
                .map_err(|_| unsupported())?
                .is_some()
            {
                unbind_repo(tx, &created.id)?;
            }
            crate::projects::delete_project_settings(tx.sql(), &created.id)
                .map_err(|_| unsupported())?;
            tx.remove::<v1::Project>(&created.id);
        }
    }
    for created in &row.record.created {
        if created.kind == MCP_SERVERS {
            let key = &created.id;
            let next_rev = created.revision + 1;
            tx.remove::<v1::McpServer>(key);
            tx.sql()
                .execute(
                    "DELETE FROM meta WHERE key = ?1",
                    rusqlite::params![format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}")],
                )
                .map_err(|_| unsupported())?;
            set_meta(
                tx.sql(),
                &format!("{MCP_SERVER_GENERATION_META_PREFIX}{key}"),
                &next_rev.to_string(),
            )
            .map_err(|_| unsupported())?;
            let event = McpServerDrainEvent {
                server_key: key.clone(),
                action: McpServerDrainAction::Remove,
                revision: next_rev,
            };
            tx.enqueue(
                format!("mcp_drain:{key}:{next_rev}"),
                OUTBOX_KIND_MCP_SERVER_DRAIN,
                (MCP_SERVERS, key),
                serde_json::to_vec(&event).unwrap_or_default(),
            );
        }
    }
    let imported_prefs = row.record.items.iter().any(|item| {
        item.item_kind.as_deref() == Some("preferences")
            && item.disposition == Some(v1::ImportItemDisposition::Imported as i32)
    });
    if imported_prefs
        && let Some(raw) =
            read_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY).map_err(|_| unsupported())?
        && serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| {
                v.get("import_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            == Some(row.id.as_str())
    {
        tx.sql()
            .execute(
                "DELETE FROM meta WHERE key = ?1",
                rusqlite::params![IMPORT_PREFERENCES_META_KEY],
            )
            .map_err(|_| unsupported())?;
    }
    save(tx, &row, from)
}

fn verify_removable(tx: &Tx, row: &ImportRow, copy: &v1::Ref) -> Result<(), Rejection> {
    let mut created_missions: HashSet<&str> = HashSet::new();
    let mut created_pins: HashSet<&str> = HashSet::new();
    let mut created_transcripts: HashSet<&str> = HashSet::new();

    for created in &row.record.created {
        let current = match created.kind.as_str() {
            PROJECTS => tx
                .get::<v1::Project>(&created.id)
                .and_then(|p| p.r#ref.clone()),
            MISSIONS => {
                created_missions.insert(created.id.as_str());
                tx.get::<v1::Mission>(&created.id)
                    .and_then(|m| m.r#ref.clone())
            }
            AGENTS => tx
                .get::<v1::Agent>(&created.id)
                .and_then(|a| a.r#ref.clone()),
            PINS => {
                created_pins.insert(created.id.as_str());
                tx.get::<v1::Pin>(&created.id).and_then(|p| p.r#ref.clone())
            }
            TRANSCRIPT => {
                created_transcripts.insert(created.id.as_str());
                let row = tx.transcripts().get(&created.id);
                row.map_err(crate::transcript::unreadable)?
                    .and_then(|t| t.r#ref)
            }
            MCP_SERVERS => tx
                .get::<v1::McpServer>(&created.id)
                .and_then(|s| s.r#ref.clone()),
            _ => None,
        };
        if current.map(|r| r.revision) != Some(created.revision) {
            return Err(gate_blocked(created.clone(), 1));
        }
    }

    for created in &row.record.created {
        if created.kind == AGENTS
            && tx.get::<v1::Pin>(&created.id).is_some()
            && !created_pins.contains(created.id.as_str())
        {
            return Err(gate_blocked(created.clone(), 1));
        }
    }

    for created in &row.record.created {
        if created.kind == MISSIONS {
            verify_mission_removable(tx, created, &created_transcripts)?;
        }
    }

    if row.kind == SourceKind::Session {
        let thread_id = format!("{IMPORT_THREAD_PREFIX}{}", row.id);
        let extra = extra_transcripts(tx, &thread_id, &created_transcripts)?;
        if extra > 0 {
            return Err(gate_blocked(copy.clone(), extra));
        }
    }

    for created in &row.record.created {
        if created.kind == PROJECTS {
            verify_project_removable(tx, created, &created_missions)?;
        }
    }
    Ok(())
}

/// How many of the thread's rows the import did not create.
fn extra_transcripts(tx: &Tx, thread_id: &str, created: &HashSet<&str>) -> Result<u64, Rejection> {
    let ids = tx.transcripts().thread_item_ids(thread_id);
    let ids = ids.map_err(crate::transcript::unreadable)?;
    Ok(ids
        .iter()
        .filter(|id| !created.contains(id.as_str()))
        .count() as u64)
}

fn verify_mission_removable(
    tx: &Tx,
    mission_ref: &v1::Ref,
    created_transcripts: &HashSet<&str>,
) -> Result<(), Rejection> {
    let mission_id = &mission_ref.id;
    let mission = tx
        .get::<v1::Mission>(mission_id)
        .ok_or_else(|| gate_blocked(mission_ref.clone(), 1))?;
    let root_id = &mission.root_id;
    let root_thread_id = format!("thread-{root_id}");

    let child_agents = tx
        .internal_ref()
        .agents
        .iter()
        .filter(|(agent_id, meta)| meta.mission_id == *mission_id && *agent_id != root_id)
        .count() as u64;
    if child_agents > 0
        || tx
            .rows::<v1::Agent>()
            .values()
            .any(|agent| agent.parent_id.as_deref() == Some(root_id.as_str()))
        || tx
            .get::<v1::Agent>(root_id)
            .is_some_and(|root| root.child_count > 0)
    {
        return Err(gate_blocked(mission_ref.clone(), child_agents.max(1)));
    }

    let mission_nodes = tx
        .internal_ref()
        .nodes
        .node_ids_for_mission(mission_id)
        .count() as u64;
    if mission_nodes > 0
        || tx
            .rows::<v1::PlanNode>()
            .values()
            .any(|node| node.owner == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), mission_nodes.max(1)));
    }

    if tx
        .rows::<v1::Wave>()
        .values()
        .any(|wave| wave.parent_id == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx.rows::<v1::OwnerRequest>().values().any(|req| {
        req.source_id == *root_id
            || req.source_id == *mission_id
            || req.source_mission_id.as_deref() == Some(mission_id.as_str())
    }) {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx.rows::<v1::PullRequest>().values().any(|pr| {
        pr.lane_id == *root_id
            || pr.lane_id == *mission_id
            || tx
                .internal_ref()
                .nodes
                .node_ids_for_mission(mission_id)
                .any(|node_id| node_id == pr.lane_id)
    }) {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx
        .rows::<v1::QueueItem>()
        .values()
        .any(|item| item.thread_id == root_thread_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx
        .rows::<v1::Todo>()
        .values()
        .any(|todo| todo.agent_id == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx
        .rows::<v1::Watcher>()
        .values()
        .any(|watcher| watcher.root_id == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    let extra = extra_transcripts(tx, &root_thread_id, created_transcripts)?;
    if extra > 0 {
        return Err(gate_blocked(mission_ref.clone(), extra));
    }

    if tx.internal_ref().agents.get(root_id).is_some_and(|meta| {
        meta.active_attempt.is_some() || !meta.system_inbox.is_empty() || meta.wake_send.is_some()
    }) {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    let pending_outbox: i64 = tx
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM outbox
             WHERE state != 'done'
               AND ((target_kind = 'agents' AND target_id = ?1)
                 OR (target_kind = 'missions' AND target_id = ?2))",
            rusqlite::params![root_id, mission_id],
            |row| row.get(0),
        )
        .map_err(|_| unsupported())?;
    if pending_outbox > 0 {
        return Err(gate_blocked(mission_ref.clone(), pending_outbox as u64));
    }

    let live_sessions: i64 = tx
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM session_handles WHERE agent_id = ?1 AND state != 'closed'",
            rusqlite::params![root_id],
            |row| row.get(0),
        )
        .map_err(|_| unsupported())?;
    if live_sessions > 0 {
        return Err(gate_blocked(mission_ref.clone(), live_sessions as u64));
    }

    Ok(())
}

fn verify_project_removable(
    tx: &Tx,
    project_ref: &v1::Ref,
    created_missions: &HashSet<&str>,
) -> Result<(), Rejection> {
    let project_id = &project_ref.id;
    let project = tx
        .get::<v1::Project>(project_id)
        .ok_or_else(|| gate_blocked(project_ref.clone(), 1))?;
    let extra_missions = tx
        .rows::<v1::Mission>()
        .iter()
        .filter(|(mid, mission)| {
            mission.project_id == *project_id && !created_missions.contains(mid.as_str())
        })
        .count() as u64;
    if extra_missions > 0 {
        return Err(gate_blocked(project_ref.clone(), extra_missions));
    }
    if tx
        .rows::<v1::PullRequest>()
        .values()
        .any(|pr| pr.repo_id == *project_id)
    {
        return Err(gate_blocked(project_ref.clone(), 1));
    }
    let bound = bound_root(tx.sql(), project_id).map_err(|_| unsupported())?;
    let expected_workspace = project.workspace_ref.as_ref();
    let expects_binding = expected_workspace
        .is_some_and(|w| matches!(w.kind.as_str(), REPO_BINDING_KIND | DIR_BINDING_KIND));
    if expects_binding {
        let expected_id = expected_workspace.map(|w| w.id.as_str());
        if bound.as_deref().and_then(Path::to_str) != expected_id {
            return Err(gate_blocked(project_ref.clone(), 1));
        }
    } else if bound.is_some() {
        return Err(gate_blocked(project_ref.clone(), 1));
    }
    Ok(())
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

/// Strict root+digest fence for repo/session imports; live-safe root containment fence for snapshots.
fn fence(row: &ImportRow, scan: Result<Scan, Rejection>) -> Result<Scan, Rejection> {
    let stale = || revision_conflict(row.record.revision().saturating_sub(1));
    let scan = scan.map_err(|_| stale())?;
    if row.kind.is_snapshot() {
        let Some(expected) = row.record.fingerprint.as_ref() else {
            return Err(stale());
        };
        if scan.path != row.path || !source::unchanged(row.kind, &scan.path, expected) {
            return Err(stale());
        }
        return Ok(scan);
    }
    if scan.path != row.path
        || row.record.fingerprint.as_ref() != Some(&scan.fingerprint)
        || !source::unchanged(row.kind, &scan.path, &scan.fingerprint)
    {
        return Err(stale());
    }
    Ok(scan)
}

fn save(tx: &Tx, row: &ImportRow, from: State) -> Decision {
    store::update(tx.sql(), row, from, tx.now.timestamp_millis())?;
    Ok(Accepted::completed(
        row.record.revision(),
        manifest_ref(row),
    ))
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
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_owned();
    let project_ref = tx.make_ref(PROJECTS, &id, 1);
    bind_repo(tx, &id, path)?;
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

#[cfg(test)]
mod removal_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Command;
    use crate::harness::session_store::test_support::TempDir;
    use crate::{AkortDaemon, DaemonConfig, v1};

    #[tokio::test]
    async fn the_writer_entry_never_scans_a_preview_source() {
        let state = TempDir::new("import-writer-state");
        let source = TempDir::new("import-writer-src");
        std::fs::create_dir_all(source.0.join(".git")).expect("git dir");
        let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open daemon");
        let request = v1::PreviewImportRequest {
            source_ref: Some(v1::Ref {
                kind: "repo".into(),
                id: std::fs::canonicalize(&source.0)
                    .expect("canonical")
                    .to_string_lossy()
                    .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let decided = daemon
            .host(move |tx| <v1::PreviewImportRequest as Command>::decide(tx, &request).map(|_| ()))
            .await
            .expect("host write");
        assert_eq!(
            decided.err().and_then(|rejection| rejection.code()),
            Some(v1::IssueCode::Unsupported),
            "a preview decided without its admission scan must be refused"
        );
        daemon.shutdown();
    }

    fn owner() -> Actor {
        Actor::owner()
    }

    fn cmd_meta(daemon: &AkortDaemon, expected_revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            device_id: "desktop-local".into(),
            expected_revision,
        })
    }

    fn assert_completed(receipt: &v1::Receipt) {
        assert_eq!(
            receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "expected completed receipt, got: {receipt:?}"
        );
    }

    fn ref_of(kind: &str, id: &str) -> Option<v1::Ref> {
        Some(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        })
    }

    fn seed_t3_dir(
        dir: &Path,
        repo_root: &str,
        plain_dir_root: &str,
        missing_root: &str,
    ) -> String {
        std::fs::create_dir_all(dir).expect("t3 dir");
        let db = dir.join("statev2.sqlite");
        let sql = format!(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                title TEXT,
                workspace_root TEXT,
                default_model_selection_json TEXT
             );
             CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT,
                title TEXT,
                model_selection_json TEXT,
                created_at TEXT,
                updated_at TEXT,
                archived_at TEXT
             );
             CREATE TABLE projection_thread_messages (
                message_id TEXT PRIMARY KEY,
                thread_id TEXT,
                role TEXT,
                text TEXT,
                created_at TEXT
             );
             INSERT INTO projection_projects VALUES
               ('p-repo', 'Repo Proj', '{repo_root}', '{{\"provider\":\"claude\",\"model\":\"claude-sonnet-4-6\"}}'),
               ('p-dir', 'Dir Proj', '{plain_dir_root}', NULL),
               ('p-gone', 'Old Proj', '{missing_root}', NULL);
             INSERT INTO projection_threads VALUES
               ('t-clean', 'p-repo', 'Fix auth', '{{\"provider\":\"claude\",\"model\":\"claude-sonnet-4-6\"}}', '2026-06-01T10:00:00Z', '2026-06-01T10:05:00Z', NULL),
               ('t-unparsed', 'p-dir', 'Leaked key thread', '{{\"provider\":\"codex\",\"model\":\"gpt-5\"}}', '2026-06-02T10:00:00Z', '2026-06-02T10:05:00Z', NULL);
             INSERT INTO projection_thread_messages VALUES
               ('m1', 't-clean', 'user', 'Please fix auth flow', '2026-06-01T10:00:01Z'),
               ('m2', 't-clean', 'assistant', 'Done fixing auth flow', '2026-06-01T10:00:02Z'),
               ('m3', 't-unparsed', 'user', '-----BEGIN RSA PRIVATE KEY-----\ntruncatedwithoutfooter', '2026-06-02T10:00:01Z'),
               ('m4', 't-unparsed', 'assistant', 'Acknowledged', '2026-06-02T10:00:02Z');"
        );
        seed_t3_snapshot_db(&db, &sql).expect("seed db");
        std::fs::write(
            dir.join("settings.json"),
            serde_json::json!({
                "defaultModelSelection": {
                    "provider": "claude",
                    "model": "claude-opus-4-6"
                },
                "defaultEffort": "high",
                "mcpServers": {
                    "my/github__tool": {
                        "command": "npx",
                        "args": ["-y", "@modelcontextprotocol/server-github"],
                        "env": {
                            "NODE_ENV": "production",
                            "GITHUB_TOKEN": "ghp_shouldnotbedumped12345"
                        }
                    },
                    "linear": {
                        "url": "https://mcp.linear.app/mcp"
                    },
                    "broken": {
                        "url": "https://bad.example.com/mcp#frag"
                    }
                }
            })
            .to_string(),
        )
        .expect("settings.json");
        std::fs::canonicalize(dir)
            .expect("canonical")
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn normalize_mcp_server_key_produces_valid_external_segments() {
        let cases = [
            "github",
            "my/server name",
            "a__b__c",
            "_leading_and_trailing_",
            "akort",
            "AKORT",
            "akort.tools",
            "ext__nested",
            "___",
            "",
            &"x".repeat(200),
        ];
        for raw in cases {
            let normalized = normalize_mcp_server_key(raw);
            assert!(
                validate_external_segment("server_key", &normalized).is_ok(),
                "{raw:?} -> {normalized:?} must be valid"
            );
        }
    }

    #[tokio::test]
    async fn t3_code_migration_creates_real_entities_and_removes_atomically() {
        let state = TempDir::new("import-w3a-state");
        let source = TempDir::new("import-w3a-src");
        let workspaces = TempDir::new("import-w3a-ws");
        let repo_dir = workspaces.0.join("repo-a");
        std::fs::create_dir_all(repo_dir.join(".git")).expect("git dir");
        let plain_dir = workspaces.0.join("plain-b");
        std::fs::create_dir_all(&plain_dir).expect("plain dir");
        let repo_root = std::fs::canonicalize(&repo_dir)
            .expect("canon repo")
            .to_string_lossy()
            .into_owned();
        let plain_root = std::fs::canonicalize(&plain_dir)
            .expect("canon plain")
            .to_string_lossy()
            .into_owned();
        let missing_root = workspaces
            .0
            .join("missing-c")
            .to_string_lossy()
            .into_owned();
        let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

        let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open daemon");
        daemon
            .host(move |tx| {
                tx.put(v1::Harness {
                    r#ref: Some(tx.make_ref("harnesses", "claude", 1)),
                    harness_key: "claude".into(),
                    label: "Claude".into(),
                    connection: Some(v1::HarnessConnection::Connected as i32),
                    ..Default::default()
                });
                tx.put(v1::Model {
                    r#ref: Some(tx.make_ref("models", "claude:claude-sonnet-4-6", 1)),
                    harness_key: "claude".into(),
                    model_key: "claude-sonnet-4-6".into(),
                    label: "Sonnet 4.6".into(),
                    ..Default::default()
                });
                tx.put(v1::Pool {
                    r#ref: Some(tx.make_ref("pools", "default", 1)),
                    pool_key: "default".into(),
                    harness_key: "claude".into(),
                    label: "Default".into(),
                    ..Default::default()
                });
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", "acct-claude", 1)),
                    harness_key: "claude".into(),
                    label: "Claude Main".into(),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    ..Default::default()
                });
                tx.internal().accounts.insert(
                    "acct-claude".into(),
                    crate::state::AccountMeta {
                        pool_key: "default".into(),
                        aimd_window: 4,
                        aimd_capacity: 4,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .await
            .expect("seed route")
            .expect("ok");

        let preview = daemon
            .submit(
                &owner(),
                v1::PreviewImportRequest {
                    meta: cmd_meta(&daemon, 0),
                    source_ref: ref_of("t3_code", &root),
                },
            )
            .await
            .expect("preview");
        assert_completed(&preview);
        let manifest_id = preview.result.expect("manifest ref").id;

        let items = daemon
            .store
            .read_sql({
                let manifest_id = manifest_id.clone();
                move |sql| list_items(sql, &manifest_id, Some("owner"))
            })
            .await
            .expect("list items");
        assert!(items.iter().any(|(_, i)| {
            i.item_kind.as_deref() == Some("project")
                && i.title.as_deref() == Some("Repo Proj")
                && i.selected == Some(true)
        }));
        assert!(items.iter().any(|(_, i)| {
            i.item_kind.as_deref() == Some("thread")
                && i.title.as_deref() == Some("Fix auth")
                && i.message_count == Some(2)
        }));
        assert!(items.iter().any(|(_, i)| {
            i.item_kind.as_deref() == Some("mcp_server")
                && i.title.as_deref() == Some("my/github__tool")
        }));
        assert!(
            items
                .iter()
                .any(|(_, i)| i.item_kind.as_deref() == Some("preferences"))
        );

        // Unknown selected_item_id and DuplicatePolicy::Replace must fail cleanly.
        let bad_sel = daemon
            .submit(
                &owner(),
                v1::StageImportRequest {
                    meta: cmd_meta(&daemon, 1),
                    manifest_ref: ref_of(MANIFESTS, &manifest_id),
                    duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                    selected_item_ids: vec!["nonexistent".into()],
                },
            )
            .await
            .expect("bad sel");
        assert_eq!(
            bad_sel.issue.and_then(|i| i.code),
            Some(IssueCode::InvalidArgument as i32)
        );

        let replace = daemon
            .submit(
                &owner(),
                v1::StageImportRequest {
                    meta: cmd_meta(&daemon, 1),
                    manifest_ref: ref_of(MANIFESTS, &manifest_id),
                    duplicate_policy: Some(v1::DuplicatePolicy::Replace as i32),
                    selected_item_ids: Vec::new(),
                },
            )
            .await
            .expect("replace");
        assert_eq!(
            replace.issue.and_then(|i| i.code),
            Some(IssueCode::Unsupported as i32)
        );

        // Live background write into snapshot dir must NOT break stage or commit.
        std::fs::write(source.0.join("live-bg.tmp"), "background write").expect("bg write");

        let staged = daemon
            .submit(
                &owner(),
                v1::StageImportRequest {
                    meta: cmd_meta(&daemon, 1),
                    manifest_ref: ref_of(MANIFESTS, &manifest_id),
                    duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                    selected_item_ids: Vec::new(),
                },
            )
            .await
            .expect("stage");
        assert_completed(&staged);

        let committed = daemon
            .submit(
                &owner(),
                v1::CommitImportRequest {
                    meta: cmd_meta(&daemon, 2),
                    manifest_ref: ref_of(MANIFESTS, &manifest_id),
                },
            )
            .await
            .expect("commit");
        assert_completed(&committed);
        let primary = committed.result.clone().expect("primary ref");
        assert_eq!(primary.kind, MISSIONS);

        // Verify projects & bindings.
        let (projects, missions, agents, pins, mcps) = daemon.read(|s| {
            (
                s.rows::<v1::Project>().clone(),
                s.rows::<v1::Mission>().clone(),
                s.rows::<v1::Agent>().clone(),
                s.rows::<v1::Pin>().clone(),
                s.rows::<v1::McpServer>().clone(),
            )
        });
        assert_eq!(projects.len(), 3);
        let repo_proj = projects
            .values()
            .find(|p| p.name == "Repo Proj")
            .expect("repo proj");
        assert_eq!(
            repo_proj.workspace_ref.as_ref().map(|w| w.kind.as_str()),
            Some(REPO_BINDING_KIND)
        );
        let dir_proj = projects
            .values()
            .find(|p| p.name == "Dir Proj")
            .expect("dir proj");
        assert_eq!(
            dir_proj.workspace_ref.as_ref().map(|w| w.kind.as_str()),
            Some(DIR_BINDING_KIND)
        );
        let gone_proj = projects
            .values()
            .find(|p| p.name == "Old Proj")
            .expect("gone proj");
        assert_eq!(
            gone_proj.workspace_ref.as_ref().map(|w| w.kind.as_str()),
            Some(IMPORTED_WORKSPACE_KIND)
        );

        // Verify missions, transcripts (including fail-closed redaction), lazy pinning, and MigratedThreadMeta.
        assert_eq!(missions.len(), 2);
        assert_eq!(agents.len(), 2);
        assert!(
            pins.is_empty(),
            "commit_snapshot must not eagerly pin migrated routes"
        );
        daemon.read(|s| {
            assert_eq!(
                s.internal.accounts["acct-claude"].launches_in_window, 0,
                "commit_snapshot must leave launches_in_window untouched"
            );
            assert!(
                s.rows::<v1::RouteEvent>().is_empty(),
                "commit_snapshot must emit zero RouteEvents"
            );
        });
        let clean_mission = missions
            .values()
            .find(|m| m.title == "Fix auth")
            .expect("clean mission");
        assert!(!clean_mission.archived);
        let unparsed_mission = missions
            .values()
            .find(|m| m.title == "Leaked key thread")
            .expect("unparsed mission");
        assert!(!unparsed_mission.archived);

        let unparsed_thread_id = format!("thread-{}", unparsed_mission.root_id);
        let unparsed_texts: Vec<String> = daemon
            .transcript_rows(&unparsed_thread_id)
            .expect("rows")
            .iter()
            .filter_map(|t| match &t.body {
                Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            unparsed_texts
                .iter()
                .any(|t| t == UNSCRUBBED_MIGRATION_REDACTED),
            "unparsed PEM turn must be replaced fail-closed: {unparsed_texts:?}"
        );
        assert!(
            unparsed_texts
                .iter()
                .all(|t| !t.contains("truncatedwithoutfooter")),
            "raw unparsed secret must never appear"
        );

        let clean_root = clean_mission.root_id.clone();
        let (mig_meta, prefs_meta, gh_cfg, repo_bound, gone_bound) = daemon
            .store
            .read_sql({
                let repo_id = repo_proj.r#ref.as_ref().unwrap().id.clone();
                let gone_id = gone_proj.r#ref.as_ref().unwrap().id.clone();
                move |sql| {
                    Ok((
                        crate::harness::session_store::read_migrated_thread_meta(sql, &clean_root),
                        read_meta(sql, IMPORT_PREFERENCES_META_KEY)?,
                        read_meta(
                            sql,
                            &format!("{MCP_SERVER_CONFIG_META_PREFIX}my-github-tool"),
                        )?,
                        bound_root(sql, &repo_id).unwrap(),
                        bound_root(sql, &gone_id).unwrap(),
                    ))
                }
            })
            .await
            .expect("sql checks");
        let mig = mig_meta.expect("migrated thread meta");
        assert_eq!(mig.source_flavor, "t3_code");
        assert_eq!(mig.source_thread_id, "t-clean");
        assert_eq!(mig.imported_through_ordinal, 2);
        assert!(prefs_meta.expect("prefs").contains("claude-opus-4-6"));
        assert!(repo_bound.is_some());
        assert!(gone_bound.is_none());

        // Valid MCP servers created disabled; broken URL server skipped gracefully.
        assert_eq!(mcps.len(), 2);
        assert_eq!(
            mcps["my-github-tool"].state,
            Some(v1::McpServerState::Disabled as i32)
        );
        assert_eq!(mcps["my-github-tool"].label, "my/github__tool");
        assert_eq!(mcps["linear"].transport_key, "streamable_http");
        let parsed_cfg =
            ExternalMcpServerConfig::parse("my-github-tool", gh_cfg.expect("gh cfg").as_bytes())
                .expect("parse persisted mcp cfg");
        assert!(parsed_cfg.require_tool_approval);

        // Atomic remove via primary mission ref undoes every created entity cleanly.
        let removed = daemon
            .submit(
                &owner(),
                v1::RemoveImportRequest {
                    meta: cmd_meta(&daemon, 3),
                    copy_ref: Some(primary),
                },
            )
            .await
            .expect("remove");
        assert_completed(&removed);
        daemon.read(|s| {
            assert!(s.rows::<v1::Project>().is_empty());
            assert!(s.rows::<v1::Mission>().is_empty());
            assert!(s.rows::<v1::Agent>().is_empty());
            assert!(s.rows::<v1::Pin>().is_empty());
            assert!(s.rows::<v1::McpServer>().is_empty());
            assert!(s.internal.agents.is_empty());
            assert!(s.internal.missions.is_empty());
        });
        for agent in agents.values() {
            let left = daemon.transcript_rows(&agent.thread_id).expect("rows");
            assert!(left.is_empty());
        }
        let (mig_after, prefs_after, cfg_after, gen_after) = daemon
            .store
            .read_sql({
                let clean_root = clean_mission.root_id.clone();
                move |sql| {
                    Ok((
                        crate::harness::session_store::read_migrated_thread_meta(sql, &clean_root),
                        read_meta(sql, IMPORT_PREFERENCES_META_KEY)?,
                        read_meta(
                            sql,
                            &format!("{MCP_SERVER_CONFIG_META_PREFIX}my-github-tool"),
                        )?,
                        read_meta(
                            sql,
                            &format!("{MCP_SERVER_GENERATION_META_PREFIX}my-github-tool"),
                        )?,
                    ))
                }
            })
            .await
            .expect("sql after remove");
        assert!(mig_after.is_none());
        assert!(
            prefs_after.is_none(),
            "remove_import clears import.preferences created by this import"
        );
        assert!(cfg_after.is_none());
        assert_eq!(gen_after.as_deref(), Some("2"));
        assert!(source.0.join("statev2.sqlite").is_file());
        daemon.shutdown();
    }

    #[tokio::test]
    async fn duplicate_projects_and_mcp_reuse_under_skip_and_disambiguate_under_keep_both() {
        let state = TempDir::new("import-w3a-dup-state");
        let source = TempDir::new("import-w3a-dup-src");
        let workspaces = TempDir::new("import-w3a-dup-ws");
        let repo_dir = workspaces.0.join("repo-a");
        std::fs::create_dir_all(repo_dir.join(".git")).expect("git");
        let plain_dir = workspaces.0.join("plain-b");
        std::fs::create_dir_all(&plain_dir).expect("plain");
        let repo_root = std::fs::canonicalize(&repo_dir)
            .expect("canon")
            .to_string_lossy()
            .into_owned();
        let plain_root = std::fs::canonicalize(&plain_dir)
            .expect("canon")
            .to_string_lossy()
            .into_owned();
        let missing_root = workspaces.0.join("missing").to_string_lossy().into_owned();
        let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

        let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open");
        // Pre-create an Akort project bound to repo_root and an existing MCP server `linear`.
        let existing_project_id = {
            let repo_root_c = repo_root.clone();
            daemon
                .host(move |tx| {
                    let id = crate::projects::next_project_id(tx);
                    tx.put(v1::Project {
                        r#ref: Some(tx.make_ref(PROJECTS, &id, 1)),
                        name: "Existing Repo".into(),
                        workspace_ref: Some(tx.make_ref(REPO_BINDING_KIND, &repo_root_c, 0)),
                        created_at: Some(ts(tx.now)),
                        settings: None,
                    });
                    bind_repo(tx, &id, &repo_root_c)?;
                    tx.put(v1::McpServer {
                        r#ref: Some(tx.make_ref(MCP_SERVERS, "linear", 1)),
                        server_key: "linear".into(),
                        label: "linear".into(),
                        transport_key: "streamable_http".into(),
                        state: Some(v1::McpServerState::Enabled as i32),
                        tool_count: 0,
                        config_ref: Some(tx.make_ref("mcp_server_config", "linear", 1)),
                    });
                    Ok(id)
                })
                .await
                .expect("host")
                .expect("ok")
        };

        let p1 = daemon
            .submit(
                &owner(),
                v1::PreviewImportRequest {
                    meta: cmd_meta(&daemon, 0),
                    source_ref: ref_of("t3_code", &root),
                },
            )
            .await
            .expect("preview")
            .result
            .expect("ref")
            .id;

        let items = daemon
            .store
            .read_sql({
                let p1 = p1.clone();
                move |sql| list_items(sql, &p1, Some("owner"))
            })
            .await
            .expect("items");
        let p_repo_item = items
            .iter()
            .find(|(_, i)| i.title.as_deref() == Some("Repo Proj"))
            .expect("p-repo item");
        assert_eq!(
            p_repo_item.1.disposition,
            Some(v1::ImportItemDisposition::Duplicate as i32)
        );
        let linear_item = items
            .iter()
            .find(|(_, i)| i.title.as_deref() == Some("linear"))
            .expect("linear item");
        assert_eq!(
            linear_item.1.disposition,
            Some(v1::ImportItemDisposition::Duplicate as i32)
        );

        // Stage with Skip and select only the thread under p-repo: it must attach to existing_project_id.
        let clean_thread_path = items
            .iter()
            .find(|(_, i)| i.title.as_deref() == Some("Fix auth"))
            .expect("thread item")
            .1
            .source_path
            .clone();
        let staged = daemon
            .submit(
                &owner(),
                v1::StageImportRequest {
                    meta: cmd_meta(&daemon, 1),
                    manifest_ref: ref_of(MANIFESTS, &p1),
                    duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                    selected_item_ids: vec![clean_thread_path.clone()],
                },
            )
            .await
            .expect("stage");
        assert_completed(&staged);
        let committed = daemon
            .submit(
                &owner(),
                v1::CommitImportRequest {
                    meta: cmd_meta(&daemon, 2),
                    manifest_ref: ref_of(MANIFESTS, &p1),
                },
            )
            .await
            .expect("commit");
        assert_completed(&committed);
        let mission_ref = committed.result.expect("mission ref");
        daemon.read(|s| {
            let m = s.get::<v1::Mission>(&mission_ref.id).expect("mission");
            assert_eq!(m.project_id, existing_project_id);
            assert_eq!(s.rows::<v1::Project>().len(), 1);
        });

        // Removing via imports/<id> deletes the mission but keeps existing_project_id and linear intact.
        let removed = daemon
            .submit(
                &owner(),
                v1::RemoveImportRequest {
                    meta: cmd_meta(&daemon, 3),
                    copy_ref: ref_of(MANIFESTS, &p1),
                },
            )
            .await
            .expect("remove by manifest");
        assert_completed(&removed);
        daemon.read(|s| {
            assert!(s.rows::<v1::Mission>().is_empty());
            assert!(s.get::<v1::Project>(&existing_project_id).is_some());
            assert!(s.get::<v1::McpServer>("linear").is_some());
        });

        // KeepBoth disambiguates linear -> linear-2 and allows removing only the new copy.
        let p2 = daemon
            .submit(
                &owner(),
                v1::PreviewImportRequest {
                    meta: cmd_meta(&daemon, 0),
                    source_ref: ref_of("t3_code", &root),
                },
            )
            .await
            .expect("preview 2")
            .result
            .expect("ref")
            .id;
        let linear_path = linear_item.1.source_path.clone();
        let st2 = daemon
            .submit(
                &owner(),
                v1::StageImportRequest {
                    meta: cmd_meta(&daemon, 1),
                    manifest_ref: ref_of(MANIFESTS, &p2),
                    duplicate_policy: Some(v1::DuplicatePolicy::KeepBoth as i32),
                    selected_item_ids: vec![linear_path],
                },
            )
            .await
            .expect("stage 2");
        assert_completed(&st2);
        let c2 = daemon
            .submit(
                &owner(),
                v1::CommitImportRequest {
                    meta: cmd_meta(&daemon, 2),
                    manifest_ref: ref_of(MANIFESTS, &p2),
                },
            )
            .await
            .expect("commit 2");
        assert_completed(&c2);
        let linear2_ref = c2.result.expect("mcp ref");
        assert_eq!(
            (linear2_ref.kind.as_str(), linear2_ref.id.as_str()),
            (MCP_SERVERS, "linear-2")
        );
        let rm2 = daemon
            .submit(
                &owner(),
                v1::RemoveImportRequest {
                    meta: cmd_meta(&daemon, 3),
                    copy_ref: Some(linear2_ref),
                },
            )
            .await
            .expect("remove linear-2");
        assert_completed(&rm2);
        daemon.read(|s| {
            assert!(s.get::<v1::McpServer>("linear").is_some());
            assert!(s.get::<v1::McpServer>("linear-2").is_none());
        });
        daemon.shutdown();
    }

    #[tokio::test]
    async fn remove_import_gate_blocks_on_local_work_without_mutating() {
        let state = TempDir::new("import-w3a-gate-state");
        let source = TempDir::new("import-w3a-gate-src");
        let workspaces = TempDir::new("import-w3a-gate-ws");
        let repo_dir = workspaces.0.join("repo-a");
        std::fs::create_dir_all(repo_dir.join(".git")).expect("git");
        let plain_dir = workspaces.0.join("plain-b");
        std::fs::create_dir_all(&plain_dir).expect("plain");
        let repo_root = std::fs::canonicalize(&repo_dir)
            .expect("canon")
            .to_string_lossy()
            .into_owned();
        let plain_root = std::fs::canonicalize(&plain_dir)
            .expect("canon")
            .to_string_lossy()
            .into_owned();
        let missing_root = workspaces.0.join("missing").to_string_lossy().into_owned();
        let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

        let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open");
        let id = daemon
            .submit(
                &owner(),
                v1::PreviewImportRequest {
                    meta: cmd_meta(&daemon, 0),
                    source_ref: ref_of("t3_code", &root),
                },
            )
            .await
            .expect("preview")
            .result
            .expect("ref")
            .id;
        daemon
            .submit(
                &owner(),
                v1::StageImportRequest {
                    meta: cmd_meta(&daemon, 1),
                    manifest_ref: ref_of(MANIFESTS, &id),
                    duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                    selected_item_ids: Vec::new(),
                },
            )
            .await
            .expect("stage");
        let mission_ref = daemon
            .submit(
                &owner(),
                v1::CommitImportRequest {
                    meta: cmd_meta(&daemon, 2),
                    manifest_ref: ref_of(MANIFESTS, &id),
                },
            )
            .await
            .expect("commit")
            .result
            .expect("mission");
        let root_id = daemon.read(|s| {
            s.get::<v1::Mission>(&mission_ref.id)
                .unwrap()
                .root_id
                .clone()
        });

        // Insert a live session handle row: remove_import must gate-block without deleting anything.
        daemon
            .host({
                let root_id = root_id.clone();
                move |tx| {
                    tx.sql()
                        .execute(
                            "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state)
                             VALUES (?1, 'claude', 'claude', 'acct-1', 'warm')",
                            rusqlite::params![root_id],
                        )
                        .expect("insert handle");
                    Ok(())
                }
            })
            .await
            .expect("host")
            .expect("ok");

        let blocked = daemon
            .submit(
                &owner(),
                v1::RemoveImportRequest {
                    meta: cmd_meta(&daemon, 3),
                    copy_ref: Some(mission_ref.clone()),
                },
            )
            .await
            .expect("remove blocked");
        assert_eq!(
            blocked.issue.and_then(|i| i.code),
            Some(IssueCode::GateBlocked as i32)
        );
        daemon.read(|s| {
            assert_eq!(s.rows::<v1::Mission>().len(), 2);
            assert_eq!(s.rows::<v1::Project>().len(), 3);
            assert_eq!(s.rows::<v1::McpServer>().len(), 2);
        });

        // Closing the session handle allows atomic removal to succeed.
        daemon
            .host(move |tx| {
                tx.sql()
                    .execute(
                        "UPDATE session_handles SET state = 'closed' WHERE agent_id = ?1",
                        rusqlite::params![root_id],
                    )
                    .expect("close handle");
                Ok(())
            })
            .await
            .expect("host")
            .expect("ok");
        let ok = daemon
            .submit(
                &owner(),
                v1::RemoveImportRequest {
                    meta: cmd_meta(&daemon, 3),
                    copy_ref: Some(mission_ref),
                },
            )
            .await
            .expect("remove ok");
        assert_completed(&ok);
        daemon.read(|s| {
            assert!(s.rows::<v1::Mission>().is_empty());
            assert!(s.rows::<v1::Project>().is_empty());
            assert!(s.rows::<v1::McpServer>().is_empty());
        });
        daemon.shutdown();
    }

    #[tokio::test]
    async fn remote_harness_commit_leaves_routes_unpinned_and_preserves_existing_preferences() {
        let state = TempDir::new("import-remote-state");
        let source = TempDir::new("import-remote-src");
        let workspaces = TempDir::new("import-remote-ws");
        let repo_dir = workspaces.0.join("repo-a");
        std::fs::create_dir_all(repo_dir.join(".git")).expect("git");
        let plain_dir = workspaces.0.join("plain-b");
        std::fs::create_dir_all(&plain_dir).expect("plain");
        let repo_root = std::fs::canonicalize(&repo_dir)
            .expect("canon")
            .to_string_lossy()
            .into_owned();
        let plain_root = std::fs::canonicalize(&plain_dir)
            .expect("canon")
            .to_string_lossy()
            .into_owned();
        let missing_root = workspaces.0.join("missing").to_string_lossy().into_owned();
        let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

        let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open");
        let existing_prefs = "{\"import_id\":\"import-earlier\",\"default_model\":\"keep-me\"}";
        daemon
            .host(move |tx| {
                set_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY, existing_prefs)
                    .expect("seed existing prefs");
                tx.put(v1::Harness {
                    r#ref: Some(tx.make_ref("harnesses", "claude", 1)),
                    harness_key: "claude".into(),
                    label: "Remote Claude".into(),
                    connection: Some(v1::HarnessConnection::Connected as i32),
                    ..Default::default()
                });
                tx.put(v1::Model {
                    r#ref: Some(v1::Ref {
                        kind: "models".into(),
                        id: "claude:claude-sonnet-4-6".into(),
                        environment_id: "env-remote-peer".into(),
                        revision: 1,
                    }),
                    harness_key: "claude".into(),
                    model_key: "claude-sonnet-4-6".into(),
                    label: "Remote Sonnet".into(),
                    ..Default::default()
                });
                tx.put(v1::Pool {
                    r#ref: Some(tx.make_ref("pools", "remote-pool", 1)),
                    pool_key: "remote-pool".into(),
                    harness_key: "claude".into(),
                    label: "Remote".into(),
                    ..Default::default()
                });
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", "acct-remote", 1)),
                    harness_key: "claude".into(),
                    label: "Remote Account".into(),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    ..Default::default()
                });
                tx.internal().accounts.insert(
                    "acct-remote".into(),
                    crate::state::AccountMeta {
                        pool_key: "remote-pool".into(),
                        aimd_window: 4,
                        aimd_capacity: 4,
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .await
            .expect("host")
            .expect("ok");

        let id = daemon
            .submit(
                &owner(),
                v1::PreviewImportRequest {
                    meta: cmd_meta(&daemon, 0),
                    source_ref: ref_of("t3_code", &root),
                },
            )
            .await
            .expect("preview")
            .result
            .expect("ref")
            .id;
        assert_completed(
            &daemon
                .submit(
                    &owner(),
                    v1::StageImportRequest {
                        meta: cmd_meta(&daemon, 1),
                        manifest_ref: ref_of(MANIFESTS, &id),
                        duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                        selected_item_ids: Vec::new(),
                    },
                )
                .await
                .expect("stage"),
        );
        let committed = daemon
            .submit(
                &owner(),
                v1::CommitImportRequest {
                    meta: cmd_meta(&daemon, 2),
                    manifest_ref: ref_of(MANIFESTS, &id),
                },
            )
            .await
            .expect("commit");
        assert_completed(&committed);
        let primary = committed.result.expect("primary ref");

        daemon.read(|s| {
            assert!(s.rows::<v1::Pin>().is_empty());
            assert!(s.rows::<v1::RouteEvent>().is_empty());
            assert_eq!(s.internal.accounts["acct-remote"].launches_in_window, 0);
        });
        let (slot_outbox, prefs_during) = daemon
            .store
            .read_sql(|sql| {
                let count: i64 = sql.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = 'inference_slot_reserve'",
                    [],
                    |row| row.get(0),
                )?;
                Ok((count, read_meta(sql, IMPORT_PREFERENCES_META_KEY)?))
            })
            .await
            .expect("sql check");
        assert_eq!(slot_outbox, 0);
        assert_eq!(prefs_during.as_deref(), Some(existing_prefs));

        let removed = daemon
            .submit(
                &owner(),
                v1::RemoveImportRequest {
                    meta: cmd_meta(&daemon, 3),
                    copy_ref: Some(primary),
                },
            )
            .await
            .expect("remove");
        assert_completed(&removed);
        let prefs_after = daemon
            .store
            .read_sql(|sql| read_meta(sql, IMPORT_PREFERENCES_META_KEY))
            .await
            .expect("prefs after");
        assert_eq!(prefs_after.as_deref(), Some(existing_prefs));
        daemon.shutdown();
    }
}
