use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use akort_daemon_import::import::source::{Scan, SourceKind};
use akort_daemon_import::import::store::{ImportRow, State};
use akort_daemon_import::import::{
    self, Admitted, BatchedCommit, Keeper, KeptScans, LoadedBatch, MANIFESTS,
    MAX_MIGRATED_THREAD_MESSAGES, StreamRequest, Streamed, WorkspaceClassification,
    classify_workspace, scan_keeping, store, stream_snapshot,
};
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use tokio::sync::mpsc;

use crate::daemon::{
    Actor, AkortDaemon, AuthorizeCheck, Command, DRAINING_FOR_UPDATE, PeerTransport, RequestKey,
    RequestTurn,
};
use crate::error::{
    DaemonError, Rejection, invalid, issue, not_found, revision_conflict, unsupported,
};
use crate::mesh;
use crate::storage::{Decision, Tx, lookup_receipt};

/// One thread, so that the newest shows as soon as it is read.
const FIRST_BATCH: usize = 1;
const LATER_BATCHES: usize = 5;
const BATCH_REFUSED: &str = "The import stopped before all of its threads were written.";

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
    scan_off_writer(daemon, actor, kind, raw, false).await
}

pub(crate) async fn admit_stage(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::StageImportRequest,
) -> Admitted {
    rescan(daemon, actor, request.manifest_ref.as_ref()).await
}

/// A commit that was read and partly written, with its turn among requests of the same id.
pub(crate) struct AdmittedCommit {
    admitted: Admitted,
    turn: Arc<RequestTurn>,
    scans: Arc<KeptScans>,
    source: Option<String>,
}

impl AdmittedCommit {
    /// The next request of this id may run once every clone is gone.
    pub(crate) fn turn(&self) -> Arc<dyn Send + Sync> {
        self.turn.clone()
    }
}

/// Waits for its turn, then writes the threads of a snapshot source in batches, newest first.
pub(crate) async fn admit_commit(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CommitImportRequest,
) -> AdmittedCommit {
    let request_id = request.meta.as_ref().map(|meta| &meta.client_request_id);
    let key = RequestKey {
        principal: actor.principal.clone(),
        device: actor.device.clone(),
        request_id: request_id.cloned().unwrap_or_default(),
    };
    let turn = Arc::new(daemon.import_turns.take(key).await);
    let mut source = None;
    AdmittedCommit {
        admitted: read_commit(daemon, actor, request, &mut source).await,
        turn,
        scans: Arc::clone(&daemon.import_scans),
        source,
    }
}

/// Frees the kept scan of `source` after the last open import of it; a newer preview still needs it.
fn free_scan(tx: &Tx, scans: &KeptScans, source: Option<&str>) {
    let Some(source) = source else {
        return;
    };
    match store::has_open_import(tx.sql(), tx.actor, source) {
        Ok(true) => {}
        Ok(false) => scans.forget(tx.actor, source),
        Err(error) => {
            tracing::warn!(reason = "import_open_unread", %error, "a kept scan is freed early");
            scans.forget(tx.actor, source);
        }
    }
}

/// The final decision; the kept scan of a committed import is freed.
pub(crate) fn commit_import(
    tx: &mut Tx,
    request: &v1::CommitImportRequest,
    commit: AdmittedCommit,
) -> Decision {
    let decision = import::commit_import(tx, request, commit.admitted);
    if decision.is_ok() {
        free_scan(tx, &commit.scans, commit.source.as_deref());
    }
    decision
}

pub(crate) struct AdmittedCancel {
    scans: Arc<KeptScans>,
    source: Option<String>,
}

pub(crate) async fn admit_cancel(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CancelImportRequest,
) -> AdmittedCancel {
    let id = request.manifest_ref.as_ref().map(|r| r.id.clone());
    let (id, principal) = (id.unwrap_or_default(), actor.principal.clone());
    let source = daemon
        .store
        .read_sql(move |sql| store::source_of(sql, &id, &principal))
        .await;
    let source = source.unwrap_or_else(|error| {
        tracing::warn!(reason = "import_source_unread", %error, "a kept scan may outlive its import");
        None
    });
    AdmittedCancel {
        scans: Arc::clone(&daemon.import_scans),
        source: source.map(|(_, path)| path),
    }
}

/// Cancels, and frees the kept scan of the import.
pub(crate) fn cancel_import(
    tx: &mut Tx,
    request: &v1::CancelImportRequest,
    cancel: AdmittedCancel,
) -> Decision {
    let decision = import::cancel_import(tx, request);
    if decision.is_ok() {
        free_scan(tx, &cancel.scans, cancel.source.as_deref());
    }
    decision
}

/// `source` is set to the path of the import once its row is known.
async fn read_commit(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CommitImportRequest,
    source: &mut Option<String>,
) -> Admitted {
    let Some(id) = request
        .manifest_ref
        .as_ref()
        .filter(|r| r.kind == MANIFESTS && !r.id.is_empty())
        .map(|r| r.id.clone())
    else {
        return Admitted::err(invalid());
    };
    if matches!(
        actor.kind,
        akort_daemon_authz::authz::ActorKind::Agent { .. }
    ) {
        return Admitted::err(issue(IssueCode::PermissionDenied));
    }
    let submitted = match Submitted::new(daemon, actor, request) {
        Ok(submitted) => submitted,
        Err(rejection) => return Admitted::err(rejection),
    };
    let known = submitted.clone();
    let loaded = daemon
        .store
        .read_sql(move |sql| {
            let row = store::load(sql, &id, &known.actor.principal).ok();
            Ok((row, known.is_settled(sql)?))
        })
        .await;
    let row = match loaded {
        // The writer answers with the stored receipt, so a repeated request must not write.
        Ok((Some(row), true)) => return Admitted::err(revision_conflict(row.record.revision())),
        Ok((Some(row), false)) => row,
        Ok((None, _)) => return Admitted::err(not_found()),
        Err(_) => return Admitted::err(unsupported()),
    };
    *source = Some(row.path.clone());
    if row.state != State::Staged {
        return Admitted::err(revision_conflict(row.record.revision()));
    }
    if !row.kind.is_snapshot() {
        return scan_off_writer(daemon, actor, row.kind, row.path, false).await;
    }
    commit_in_batches(daemon, submitted, row)
        .await
        .unwrap_or_else(Admitted::err)
}

/// The command a batch is written for.
#[derive(Clone)]
struct Submitted {
    request: v1::CommitImportRequest,
    actor: Actor,
    environment_id: String,
    draining: Arc<AtomicBool>,
    authorize: Arc<AuthorizeCheck>,
}

impl Submitted {
    fn new(
        daemon: &AkortDaemon,
        actor: &Actor,
        request: &v1::CommitImportRequest,
    ) -> Result<Self, Rejection> {
        let identity = request.identity(&daemon.store.env).map_err(|_| invalid())?;
        // A peer is never admitted to this command, so no connection has to prove one here.
        let local = mesh::ConnCtx::from_peer_transport(PeerTransport::InProcess);
        let peer = mesh::policy::PeerCommand::extract(actor, &local, request);
        Ok(Self {
            authorize: daemon.command_guard(actor, peer, request, &identity),
            request: request.clone(),
            actor: actor.clone(),
            environment_id: daemon.store.env.clone(),
            draining: daemon.draining_flag(),
        })
    }

    /// True when this very request already has a receipt.
    fn is_settled(&self, sql: &rusqlite::Connection) -> Result<bool, DaemonError> {
        let Some(meta) = &self.request.meta else {
            return Ok(false);
        };
        let Actor {
            principal, device, ..
        } = &self.actor;
        let id = &meta.client_request_id;
        Ok(lookup_receipt(sql, principal, device, &self.environment_id, id)?.is_some())
    }

    /// The checks the writer makes before any fresh command, for a batch that runs before its command does.
    fn check(&self, tx: &Tx) -> Result<(), Rejection> {
        if self.draining.load(Ordering::Acquire) {
            return Err(unsupported().with_reason(DRAINING_FOR_UPDATE));
        }
        (self.authorize)(tx.sql(), tx.state()).map_err(|status| {
            tracing::warn!(reason = "import_batch_unauthorized", %status);
            issue(IssueCode::PermissionDenied)
        })?;
        let settled = self.is_settled(tx.sql()).map_err(|error| {
            tracing::error!(%error, "the receipts cannot be read; an import batch is refused");
            unsupported()
        })?;
        if settled {
            return Err(issue(IssueCode::IdempotencyConflict));
        }
        Ok(())
    }
}

/// One part of a read, with the folders of its scan already classified.
enum Part {
    Scan(Box<Scan>, BTreeMap<String, WorkspaceClassification>),
    Threads(LoadedBatch),
}

async fn commit_in_batches(
    daemon: &AkortDaemon,
    submitted: Submitted,
    row: ImportRow,
) -> Result<Admitted, Rejection> {
    let import = row.id.clone();
    let (parts, mut received) = mpsc::channel(1);
    let state_dir = daemon.state_dir().to_path_buf();
    let scans = Arc::clone(&daemon.import_scans);
    let read = move || read_parts(&row, &state_dir, &scans, &parts);
    let reader = tokio::task::spawn_blocking(read);

    let mut commit: Option<BatchedCommit> = None;
    while let Some(part) = received.recv().await {
        let batch = match part {
            Part::Scan(scan, kinds) => {
                let (request, actor) = (&submitted.request, &submitted.actor);
                let principal = actor.principal.clone();
                commit = Some(BatchedCommit::new(request.clone(), principal, *scan, kinds));
                continue;
            }
            Part::Threads(batch) => batch,
        };
        let current = commit.take().ok_or_else(unsupported)?;
        let batches = current.batches();
        // Returning drops the channel, which stops the reader.
        let written = write_batch(daemon, submitted.clone(), current, batch).await;
        commit = Some(written.map_err(|refused| stopped(&import, batches, refused))?);
    }
    let batches = commit.as_ref().map_or(0, BatchedCommit::batches);
    let read = reader.await.unwrap_or_else(|error| {
        tracing::error!(%import, %error, "the reader of an import source failed");
        Err(unsupported())
    });
    if let Err(rejection) = read {
        warn_stopped(&import, batches, &rejection);
        return Err(rejection);
    }
    Ok(commit.ok_or_else(unsupported)?.into_admitted())
}

/// Reads the source on a blocking thread until it ends or nobody receives its parts.
fn read_parts(
    row: &ImportRow,
    state_dir: &Path,
    scans: &KeptScans,
    parts: &mpsc::Sender<Part>,
) -> Result<(), Rejection> {
    let pending = row.record.items.iter().filter(|item| {
        item.item_kind.as_deref() == Some("thread")
            && item.copy_ref.is_none()
            && item.selected != Some(false)
            && item.disposition != Some(v1::ImportItemDisposition::Skipped as i32)
    });
    let pending: Vec<String> = pending.map(|item| item.source_path.clone()).collect();
    let request = StreamRequest {
        thread_source_paths: &pending,
        max_messages_per_thread: MAX_MIGRATED_THREAD_MESSAGES,
        first_batch: FIRST_BATCH,
        later_batches: LATER_BATCHES,
    };
    let keeper = Some(Keeper {
        scans,
        principal: &row.actor,
    });
    stream_snapshot(
        row.kind,
        &row.path,
        state_dir,
        &request,
        keeper,
        &mut |part| {
            let part = match part {
                Streamed::Scan(scan) => {
                    let kinds = classify_all(&scan, state_dir);
                    Part::Scan(scan, kinds)
                }
                Streamed::Threads(batch) => Part::Threads(batch),
            };
            match parts.blocking_send(part) {
                Ok(()) => ControlFlow::Continue(()),
                Err(_) => ControlFlow::Break(()),
            }
        },
    )
}

fn classify_all(scan: &Scan, state_dir: &Path) -> BTreeMap<String, WorkspaceClassification> {
    let plan = scan.migration.iter();
    let roots = plan.flat_map(|plan| {
        let projects = plan.projects.iter().map(|project| &project.workspace_root);
        projects.chain(plan.threads.iter().map(|thread| &thread.workspace_root))
    });
    let mut kinds = BTreeMap::new();
    for root in roots.flatten() {
        kinds
            .entry(root.clone())
            .or_insert_with(|| classify_workspace(root, state_dir));
    }
    kinds
}

/// One short writer transaction; what it wrote is visible at once and stays when a later batch fails.
async fn write_batch(
    daemon: &AkortDaemon,
    submitted: Submitted,
    mut commit: BatchedCommit,
    batch: LoadedBatch,
) -> Result<BatchedCommit, Rejection> {
    let written = daemon.store.run(move |writer| {
        let written = writer.internal(|tx| {
            submitted.check(tx)?;
            commit.write(tx, batch)
        });
        written.map(|written| written.map(|()| commit))
    });
    let written = written.await.and_then(|written| written);
    written.unwrap_or_else(|error| {
        tracing::error!(%error, "an import batch could not be stored");
        Err(unsupported())
    })
}

/// Keeps the refusal of a batch as it is; without a reason it would be told as a changed source.
fn stopped(import: &str, batches: usize, refused: Rejection) -> Rejection {
    warn_stopped(import, batches, &refused);
    if refused.issue().provider.is_some() {
        refused
    } else {
        refused.with_reason(BATCH_REFUSED)
    }
}

fn warn_stopped(import: &str, batches: usize, refused: &Rejection) {
    tracing::warn!(
        reason = "import_commit_stopped",
        import,
        batches,
        code = ?refused.code(),
        "an import commit stopped; what its batches wrote stays and the import stays staged"
    );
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
            Some(kind) => scan_off_writer(daemon, actor, kind, path, true).await,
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
    reuse: bool,
) -> Admitted {
    if matches!(
        actor.kind,
        akort_daemon_authz::authz::ActorKind::Agent { .. }
    ) {
        return Admitted::err(issue(IssueCode::PermissionDenied));
    }
    let state_dir = daemon.state_dir().to_path_buf();
    let scans = Arc::clone(&daemon.import_scans);
    let principal = actor.principal.clone();
    let scan = move || {
        let keeper = Keeper {
            scans: &scans,
            principal: &principal,
        };
        let scanned = scan_keeping(keeper, reuse, kind, &raw, &state_dir);
        // Here, so that a caller who is gone by now leaves no scan without its timer.
        if scans.arm() {
            tokio::spawn(free_when_expired(Arc::downgrade(&scans)));
        }
        scanned
    };
    let scanned = tokio::task::spawn_blocking(scan).await;
    Admitted::from_scan(scanned.unwrap_or_else(|_| Err(unsupported())))
}

/// The one timer of all kept scans; it ends when none is left.
async fn free_when_expired(scans: Weak<KeptScans>) {
    while let Some(next) = scans.upgrade().and_then(|scans| scans.evict()) {
        tokio::time::sleep(next).await;
    }
}
