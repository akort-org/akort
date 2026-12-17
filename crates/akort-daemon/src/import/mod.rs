// SPDX-License-Identifier: AGPL-3.0-only
//! Import pipeline: PreviewImport -> StageImport -> CommitImport, with CancelImport and RemoveImport.
//! Source IO runs at admission (`admit_*`, off the writer); decisions only re-fence the scanned identity.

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
use source::{Scan, SourceKind};
pub use source::{Uncontained, contained_path, contained_repo};
use store::{ImportRecord, ImportRow, State};
pub use store::{list_items, list_manifests};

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
    let id = tx.next_id("import");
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
    };
    let row = ImportRow {
        id,
        actor: tx.actor.to_owned(),
        kind,
        path: scan.path,
        state: State::Previewed,
        record,
    };
    store::insert(tx.sql(), &row, tx.now.timestamp_millis())?;
    Ok(Accepted::completed(1, manifest_ref(&row)))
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
    fence(&row, scan)?;
    row.record.duplicate_policy = Some(policy as i32);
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
    let keep_both = row.record.duplicate_policy == Some(v1::DuplicatePolicy::KeepBoth as i32);
    if has_copy(tx, row.kind, &row.path)? && !keep_both {
        for item in &mut row.record.items {
            item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
        }
        return save(tx, &row, from);
    }
    let (copy, created) = match row.kind {
        SourceKind::Repo => create_project(tx, &row.path)?,
        SourceKind::Session => create_transcript(tx, &row.id, &scan.turns),
    };
    row.record.created = created;
    for item in &mut row.record.items {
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
        SourceKind::Session => remove_transcript(tx, &row, copy)?,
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
        SourceKind::Session => store::session_copied(tx.sql(), path),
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

/// Inert, read-only transcript on a thread no agent owns, so nothing can send to, resume or run it.
fn create_transcript(
    tx: &mut Tx,
    import_id: &str,
    turns: &[source::SessionTurn],
) -> (v1::Ref, Vec<v1::Ref>) {
    let thread_id = format!("import-{import_id}");
    let turn_id = format!("turn-{thread_id}");
    let mut created = Vec::with_capacity(turns.len());
    for (index, turn) in turns.iter().enumerate() {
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
                author_id: format!("import:{import_id}"),
                text: turn.text.clone(),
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
