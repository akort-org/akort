// SPDX-License-Identifier: AGPL-3.0-only
//! Import pipeline: PreviewImport -> StageImport -> CommitImport, with CancelImport and RemoveImport.
//! Source IO runs at admission (`admit_*`, off the writer); decisions only re-fence the scanned identity.

mod snapshots;
mod source;
mod store;

use akort_proto::v1::{self, IssueCode};

use crate::clock::ts;
use crate::daemon::{Actor, AkortDaemon};
use crate::docs::{REPO_BINDING_KIND, bind_repo, project_bound_to, unbind_repo};
use crate::error::{
    Rejection, gate_blocked, invalid, issue, not_found, revision_conflict, unsupported,
};
use crate::mission::expect_revision;
use crate::storage::{Accepted, Decision, Tx};
#[cfg(test)]
pub(crate) use source::hooks;
use source::{Scan, ScannedItem, SourceKind};
pub use source::{Uncontained, contained_path, contained_repo};
use store::{ImportRecord, ImportRow, State};
pub use store::{list_items, list_items_with_cut, list_manifests, list_manifests_with_cut};

/// Writes a quiesced rollback-mode SQLite database at `path` for cross-crate parity fixtures.
#[doc(hidden)]
pub fn seed_t3_snapshot_db(path: &std::path::Path, sql: &str) -> Result<(), String> {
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
const THREADS: &str = "threads";
const TRANSCRIPT: &str = "transcript";

/// A source scan taken at admission, handed to the decision.
pub struct Admitted(Result<Scan, Rejection>);

pub(crate) async fn admit_preview(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::PreviewImportRequest,
) -> Admitted {
    let source = request.source_ref.clone();
    let Some(kind) = source.as_ref().and_then(|s| SourceKind::parse(&s.kind)) else {
        return Admitted(Err(invalid()));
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
    rescan(daemon, actor, request.manifest_ref.as_ref()).await
}

async fn rescan(daemon: &AkortDaemon, actor: &Actor, manifest: Option<&v1::Ref>) -> Admitted {
    let Some(id) = manifest
        .filter(|r| r.kind == MANIFESTS)
        .map(|r| r.id.clone())
    else {
        return Admitted(Err(invalid()));
    };
    let principal = actor.principal.clone();
    let source = daemon
        .store
        .read_sql(move |sql| store::source_of(sql, &id, &principal))
        .await;
    match source {
        Ok(Some((kind, path))) => match SourceKind::parse(&kind) {
            Some(kind) => scan_off_writer(daemon, actor, kind, path).await,
            None => Admitted(Err(invalid())),
        },
        Ok(None) => Admitted(Err(not_found())),
        Err(_) => Admitted(Err(unsupported())),
    }
}

async fn scan_off_writer(
    daemon: &AkortDaemon,
    actor: &Actor,
    kind: SourceKind,
    raw: String,
) -> Admitted {
    if matches!(actor.kind, crate::authz::ActorKind::Agent { .. }) {
        return Admitted(Err(issue(IssueCode::PermissionDenied)));
    }
    let state_dir = daemon.state_dir().to_path_buf();
    let scanned = tokio::task::spawn_blocking(move || source::scan(kind, &raw, &state_dir)).await;
    Admitted(scanned.unwrap_or_else(|_| Err(unsupported())))
}

pub(crate) fn preview_import(
    tx: &mut Tx,
    request: &v1::PreviewImportRequest,
    Admitted(scan): Admitted,
) -> Decision {
    let kind = request
        .source_ref
        .as_ref()
        .and_then(|s| SourceKind::parse(&s.kind))
        .ok_or_else(invalid)?;
    let scan = scan?;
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
        }],
        duplicate_policy: None,
        fingerprint: Some(scan.fingerprint),
        created: Vec::new(),
        mission_id,
        snapshot_flavor: None,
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

/// One `ImportItem` per scanned item: `Skipped`, `Duplicate` (copied by this exact flavor) or `New`.
fn preview_snapshot(
    tx: &mut Tx,
    kind: SourceKind,
    id: String,
    scan: Scan,
    mission_id: Option<String>,
) -> Decision {
    let copied = store::copied_item_paths(tx.sql(), kind)?;
    let items: Vec<v1::ImportItem> = scan
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| v1::ImportItem {
            r#ref: Some(tx.make_ref(ITEMS, &format!("{id}:{index:06}"), 1)),
            manifest_id: id.clone(),
            source_path: item.source_path.clone(),
            disposition: Some(snapshot_disposition(item, &copied) as i32),
            copy_ref: None,
        })
        .collect();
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
        snapshot_flavor: kind.snapshot_flavor().map(str::to_owned),
    };
    insert_previewed(tx, id, kind, scan.path, record)
}

fn snapshot_disposition(
    item: &ScannedItem,
    copied: &std::collections::HashSet<String>,
) -> v1::ImportItemDisposition {
    if item.skipped {
        v1::ImportItemDisposition::Skipped
    } else {
        disposition(copied.contains(&item.source_path))
    }
}

fn duplicates(items: &[v1::ImportItem]) -> u64 {
    items
        .iter()
        .filter(|item| item.disposition == Some(v1::ImportItemDisposition::Duplicate as i32))
        .count() as u64
}

/// The scan behind a fenced snapshot row must list exactly the previewed items, in order.
fn paired<'a>(row: &ImportRow, scan: &'a Scan) -> Result<&'a [ScannedItem], Rejection> {
    let same = row.record.items.len() == scan.items.len()
        && row
            .record
            .items
            .iter()
            .zip(&scan.items)
            .all(|(item, scanned)| item.source_path == scanned.source_path);
    if !same {
        return Err(revision_conflict(row.record.revision().saturating_sub(1)));
    }
    Ok(&scan.items)
}

pub(crate) fn stage_import(
    tx: &mut Tx,
    request: &v1::StageImportRequest,
    Admitted(scan): Admitted,
) -> Decision {
    let policy = match request.duplicate_policy {
        None => v1::DuplicatePolicy::Skip,
        Some(raw) => v1::DuplicatePolicy::try_from(raw).map_err(|_| invalid())?,
    };
    if policy == v1::DuplicatePolicy::Replace {
        return Err(unsupported());
    }
    let mut row = load_manifest(tx, request.manifest_ref.as_ref())?;
    let from = advance(&mut row, &request.meta, State::Staged)?;
    let scan = fence(&row, scan)?;
    row.record.duplicate_policy = Some(policy as i32);
    if row.kind.is_snapshot() {
        let copied = store::copied_item_paths(tx.sql(), row.kind)?;
        let scanned = paired(&row, &scan)?;
        for (item, scanned) in row.record.items.iter_mut().zip(scanned) {
            item.disposition = Some(snapshot_disposition(scanned, &copied) as i32);
        }
        let duplicate_count = duplicates(&row.record.items);
        if let Some(manifest) = row.record.manifest.as_mut() {
            manifest.duplicate_count = duplicate_count;
        }
        return save(tx, &row, from);
    }
    let duplicate = has_copy(tx, row.kind, &row.path)?;
    for item in &mut row.record.items {
        item.disposition = Some(disposition(duplicate) as i32);
    }
    if let Some(manifest) = row.record.manifest.as_mut() {
        manifest.duplicate_count = u64::from(duplicate);
    }
    save(tx, &row, from)
}

pub(crate) fn commit_import(
    tx: &mut Tx,
    request: &v1::CommitImportRequest,
    Admitted(scan): Admitted,
) -> Decision {
    let mut row = load_manifest(tx, request.manifest_ref.as_ref())?;
    let from = advance(&mut row, &request.meta, State::Committed)?;
    let scan = fence(&row, scan)?;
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
        return commit_snapshot(tx, row, from, &scan, keep_both);
    }
    if has_copy(tx, row.kind, &row.path)? && !keep_both {
        for item in &mut row.record.items {
            item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
        }
        return save(tx, &row, from);
    }
    let (copy, created) = match row.kind {
        SourceKind::Repo => create_project(tx, &row.path)?,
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

/// Copies every eligible item into one inert thread; nothing eligible means no thread at all.
fn commit_snapshot(
    tx: &mut Tx,
    mut row: ImportRow,
    from: State,
    scan: &Scan,
    keep_both: bool,
) -> Decision {
    let copied = store::copied_item_paths(tx.sql(), row.kind)?;
    let scanned = paired(&row, scan)?;
    let mut imported = Vec::with_capacity(scanned.len());
    let mut turns = Vec::new();
    for (index, scanned) in scanned.iter().enumerate() {
        let eligible = !scanned.skipped && (keep_both || !copied.contains(&scanned.source_path));
        if eligible {
            imported.push(index);
            turns.extend(scanned.turns.iter().cloned());
        }
    }
    for item in &mut row.record.items {
        item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
        item.copy_ref = None;
    }
    if turns.is_empty() {
        return save(tx, &row, from);
    }
    let (copy, created) = create_transcript(
        tx,
        &row.id,
        &row.actor,
        row.record.mission_id.as_deref(),
        &turns,
    );
    row.record.created = created;
    for index in imported {
        let item = &mut row.record.items[index];
        item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
        item.copy_ref = Some(copy.clone());
    }
    let accepted = save(tx, &row, from)?;
    Ok(Accepted::completed(accepted.revision, Some(copy)))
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
        .filter(|copy| matches!(copy.kind.as_str(), PROJECTS | THREADS) && !copy.id.is_empty())
        .ok_or_else(invalid)?;
    let mut row = store::find_by_copy(tx.sql(), copy, tx.actor)?;
    let from = advance(&mut row, &request.meta, State::Removed)?;
    for created in &row.record.created {
        let current = match created.kind.as_str() {
            PROJECTS => tx
                .get::<v1::Project>(&created.id)
                .and_then(|p| p.r#ref.clone()),
            TRANSCRIPT => tx
                .get::<v1::TranscriptItem>(&created.id)
                .and_then(|t| t.r#ref.clone()),
            _ => None,
        };
        if current.map(|r| r.revision) != Some(created.revision) {
            return Err(gate_blocked(created.clone(), 1));
        }
    }
    match row.kind {
        SourceKind::Repo => remove_project(tx, &row, copy)?,
        _ => remove_transcript(tx, &row, copy)?,
    }
    save(tx, &row, from)
}

fn remove_project(tx: &mut Tx, row: &ImportRow, copy: &v1::Ref) -> Result<(), Rejection> {
    let missions = tx
        .rows::<v1::Mission>()
        .values()
        .filter(|mission| mission.project_id == copy.id)
        .count() as u64;
    if missions > 0 {
        return Err(gate_blocked(copy.clone(), missions));
    }
    let bound = crate::docs::bound_root(tx.sql(), &copy.id).map_err(|_| unsupported())?;
    if bound.as_deref().and_then(|root| root.to_str()) != Some(row.path.as_str()) {
        return Err(gate_blocked(copy.clone(), 1));
    }
    unbind_repo(tx, &copy.id)?;
    tx.remove::<v1::Project>(&copy.id);
    Ok(())
}

fn remove_transcript(tx: &mut Tx, row: &ImportRow, copy: &v1::Ref) -> Result<(), Rejection> {
    let present = tx
        .rows::<v1::TranscriptItem>()
        .values()
        .filter(|item| item.thread_id == copy.id)
        .count();
    if present != row.record.created.len() {
        return Err(gate_blocked(copy.clone(), 1));
    }
    for created in &row.record.created {
        tx.remove::<v1::TranscriptItem>(&created.id);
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

/// The admission rescan must still be the previewed source, and its root the same inode now.
fn fence(row: &ImportRow, scan: Result<Scan, Rejection>) -> Result<Scan, Rejection> {
    let stale = || revision_conflict(row.record.revision().saturating_sub(1));
    let scan = scan.map_err(|_| stale())?;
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
        SourceKind::Repo => Ok(project_bound_to(tx.sql(), path)?.is_some()),
        _ => Ok(store::copied_item_paths(tx.sql(), kind)?.contains(path)),
    }
}

/// A project whose workspace is its repo binding, so docs, verify and launches all resolve the same root.
fn create_project(tx: &mut Tx, path: &str) -> Result<(v1::Ref, Vec<v1::Ref>), Rejection> {
    let id = tx.next_id("project");
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_owned();
    let project_ref = tx.make_ref(PROJECTS, &id, 1);
    tx.put(v1::Project {
        r#ref: Some(project_ref.clone()),
        name,
        workspace_ref: Some(tx.make_ref(REPO_BINDING_KIND, path, 0)),
        created_at: Some(ts(tx.now)),
    });
    bind_repo(tx, &id, path)?;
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
    // Only mark the thread scrubbed when every parsed turn passed through both source and commit
    // scrubbing without unresolved/truncated sensitive structures.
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
mod tests {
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
}
