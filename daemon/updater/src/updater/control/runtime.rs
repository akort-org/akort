//! In-memory updater runtime registry, stage leasing, error overlays, and post-commit dispatch.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};

use super::manual::ManualEntry;
use super::ownership::{Download, Party, Subject, may_touch};
use super::{
    CANCEL_WAIT_TIMEOUT, CandidateIdentity, DesktopHandoffRecord, HANDOFF_LOCK_LIMIT, LiveAttempt,
    ManualDownload, PersistedCandidate, PersistedPolicy, StageAttempt, UpdaterRuntimeOverrides,
    acquire_desktop_handoff_lock_within, desktop_handoff_path, read_committed_state_from_path,
    read_consumed_handoff_ids_locked,
};
use crate::error::Rejection;
use crate::storage::Tx;
use crate::updater::manifest::{MAX_ARTIFACT_SIZE_BYTES, VerifiedManifest};
use crate::updater::stage::{
    DEFAULT_CHUNK_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, StagePolicy, StageProgress,
    atomic_write_secure_file,
};

#[doc(hidden)]
pub struct ActiveStageHandle {
    pub(super) id: u64,
    #[doc(hidden)]
    pub by: DownloadBy,
    #[doc(hidden)]
    pub identity: CandidateIdentity,
    /// The last cancel meant for it, which may still roll back; ask the proof.
    pub(super) cancel: Option<CommitProof>,
    /// Set by its begin transaction, before which it may not touch a file.
    pub(super) has_begun: bool,
    #[doc(hidden)]
    pub progress_rx: watch::Receiver<StageProgress>,
    cancel_tx: watch::Sender<bool>,
    pub(super) done_rx: watch::Receiver<bool>,
}

/// Whose download has the slot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum DownloadBy {
    Attempt(String),
    Manual,
}

impl DownloadBy {
    #[doc(hidden)]
    pub fn attempt_id(&self) -> Option<&str> {
        match self {
            Self::Attempt(id) => Some(id),
            Self::Manual => None,
        }
    }
}

/// How far the work after a commit has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[doc(hidden)]
pub enum DispatchStage {
    /// The next command waits for it.
    HoldsUpCommands,
    HoldsUpNobody,
    Done,
}

#[derive(Default)]
#[doc(hidden)]
pub struct RuntimeInner {
    pub(super) next_manual_id: u64,
    pub(super) manual_downloads: HashMap<u64, ManualEntry>,
    next_stage_id: u64,
    next_dispatch_id: u64,
    #[doc(hidden)]
    pub active_stage: Option<ActiveStageHandle>,
    /// Attempts with a task, by id; a saved attempt that is not here can no longer end by itself.
    pub(super) live_attempts: HashMap<String, watch::Receiver<bool>>,
    pub(super) pending_dispatches: HashMap<u64, watch::Receiver<DispatchStage>>,
    pub(super) dispatched_activations: HashSet<String>,
    pub(super) auto_check_requests: HashSet<String>,
    #[doc(hidden)]
    pub last_error_overlay: Option<(u64, String)>,
    /// `(revision, update_id, message)` of a failed handoff publish, until reconciliation repairs it.
    #[doc(hidden)]
    pub handoff_publish_error: Option<(u64, String, String)>,
    pub(super) overrides: Option<UpdaterRuntimeOverrides>,
}

impl RuntimeInner {
    /// Whether a task still lives that will end `attempt`.
    #[doc(hidden)]
    pub fn is_live(&self, attempt: &StageAttempt) -> bool {
        self.live_attempts.contains_key(&attempt.attempt_id)
    }
}

impl ActiveStageHandle {
    /// Under the projection's lock no transaction is open, so every cancel it can meet has ended.
    #[doc(hidden)]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CommitProof::has_committed)
    }
}

#[doc(hidden)]
pub struct UpdaterRuntime {
    #[doc(hidden)]
    pub inner: Mutex<RuntimeInner>,
}

#[doc(hidden)]
pub struct ActiveStageGuard {
    runtime: Arc<UpdaterRuntime>,
    id: u64,
    done_tx: watch::Sender<bool>,
}

impl Drop for ActiveStageGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.runtime.inner.lock();
            if guard.active_stage.as_ref().is_some_and(|s| s.id == self.id) {
                guard.active_stage = None;
            }
        }
        let _ = self.done_tx.send(true);
    }
}

#[doc(hidden)]
pub struct PendingDispatchGuard {
    runtime: Arc<UpdaterRuntime>,
    id: u64,
    stage: watch::Sender<DispatchStage>,
}

impl PendingDispatchGuard {
    /// Lets every command go on; call it before waiting for anything that a command must not wait for.
    #[doc(hidden)]
    pub fn hold_up_nobody(&self) {
        self.stage.send_replace(DispatchStage::HoldsUpNobody);
    }
}

impl Drop for PendingDispatchGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.runtime.inner.lock();
            guard.pending_dispatches.remove(&self.id);
        }
        self.stage.send_replace(DispatchStage::Done);
    }
}

pub(super) fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<UpdaterRuntime>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<UpdaterRuntime>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn runtime_key(state_dir: &Path) -> PathBuf {
    std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf())
}

pub(super) fn runtime_for_key(key: &Path) -> Arc<UpdaterRuntime> {
    let mut map = registry().lock();
    map.entry(key.to_path_buf())
        .or_insert_with(|| {
            Arc::new(UpdaterRuntime {
                inner: Mutex::new(RuntimeInner::default()),
            })
        })
        .clone()
}

#[doc(hidden)]
pub fn runtime_for(state_dir: &Path) -> Arc<UpdaterRuntime> {
    runtime_for_key(&runtime_key(state_dir))
}

#[doc(hidden)]
pub fn effective_overrides(state_dir: &Path) -> UpdaterRuntimeOverrides {
    runtime_for(state_dir)
        .inner
        .lock()
        .overrides
        .clone()
        .unwrap_or_default()
}

#[doc(hidden)]
pub fn record_runtime_error(state_dir: &Path, base_revision: u64, message: impl Into<String>) {
    runtime_for(state_dir).inner.lock().last_error_overlay = Some((base_revision, message.into()));
}

/// Clears the errors that the state saved by `tx` settles, and puts them back if `tx` rolls back.
/// The publish error of the handoff `pending_handoff_id` stays, so its retry stays visible.
#[doc(hidden)]
pub fn clear_error_overlay(tx: &mut Tx, state_dir: &Path, pending_handoff_id: Option<&str>) {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    let last_error = guard.last_error_overlay.take();
    let publish = &mut guard.handoff_publish_error;
    let publish_error = publish.take_if(|(_, id, _)| Some(id.as_str()) != pending_handoff_id);
    drop(guard);
    tx.on_rollback(move || {
        let mut guard = rt.inner.lock();
        if guard.last_error_overlay.is_none() {
            guard.last_error_overlay = last_error;
        }
        if guard.handoff_publish_error.is_none() {
            guard.handoff_publish_error = publish_error;
        }
    });
}

/// Recorded while holding the handoff lock, so a reconciliation that repairs the handoff always clears it.
#[doc(hidden)]
pub fn record_handoff_publish_error(
    state_dir: &Path,
    committed_rev: u64,
    update_id: &str,
    message: String,
) {
    runtime_for(state_dir).inner.lock().handoff_publish_error =
        Some((committed_rev, update_id.to_owned(), message));
}

/// Publishes a committed desktop handoff unless it was already consumed or superseded, recording any failure under the lock.
#[doc(hidden)]
pub fn publish_desktop_handoff(
    state_dir: &Path,
    db_path: &Path,
    committed_rev: u64,
    record: &DesktopHandoffRecord,
) {
    let lock = match acquire_desktop_handoff_lock_within(state_dir, HANDOFF_LOCK_LIMIT) {
        Ok(lock) => lock,
        Err(err) => {
            record_handoff_publish_error(
                state_dir,
                committed_rev,
                &record.update_id,
                format!("desktop handoff publish failed (recoverable): {err}"),
            );
            return;
        }
    };
    // Re-checked under the lock so a slower publish can never overwrite a superseding handoff.
    let published = read_committed_state_from_path(db_path).and_then(|committed| {
        let still_pending = committed
            .pending_desktop_handoff
            .is_some_and(|h| h.update_id == record.update_id);
        if !still_pending
            || read_consumed_handoff_ids_locked(state_dir)?.contains(&record.update_id)
        {
            return Ok(());
        }
        atomic_write_secure_file(
            &desktop_handoff_path(state_dir),
            &serde_json::to_vec_pretty(record)?,
        )
    });
    if let Err(err) = published {
        record_handoff_publish_error(
            state_dir,
            committed_rev,
            &record.update_id,
            format!("desktop handoff publish failed (recoverable): {err}"),
        );
    }
    drop(lock);
}

#[doc(hidden)]
pub fn stage_policy_for(
    overrides: &UpdaterRuntimeOverrides,
    background_auto_stage: bool,
) -> StagePolicy {
    StagePolicy {
        max_bytes: overrides
            .max_stage_bytes
            .unwrap_or(MAX_ARTIFACT_SIZE_BYTES)
            .min(MAX_ARTIFACT_SIZE_BYTES),
        allow_http_loopback: overrides.allow_http_loopback,
        extra_root_certs_der: overrides.extra_root_certs_der.clone(),
        request_timeout: DEFAULT_REQUEST_TIMEOUT,
        chunk_timeout: DEFAULT_CHUNK_TIMEOUT,
        background_auto_stage,
    }
}

/// Lets the holder of the slot touch its files; only its begin transaction calls it.
pub(super) fn mark_begun(state_dir: &Path, identity: &CandidateIdentity) {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    let holder = guard.active_stage.as_mut();
    if let Some(holder) = holder.filter(|holder| holder.identity == *identity) {
        holder.has_begun = true;
    }
}

type StageLease = (
    ActiveStageGuard,
    watch::Sender<StageProgress>,
    watch::Receiver<bool>,
);

/// Another download has the slot; `done_rx` turns true once it is free again.
#[doc(hidden)]
pub struct SlotTaken {
    #[doc(hidden)]
    pub is_same_download: bool,
    /// The last cancel meant for it; if that committed, it is about to stop.
    #[doc(hidden)]
    pub cancel: Option<CommitProof>,
    #[doc(hidden)]
    pub done_rx: watch::Receiver<bool>,
}

/// Takes the one download slot; its holder still needs a begin transaction before it may touch a file.
#[doc(hidden)]
pub fn try_begin_stage(
    state_dir: &Path,
    identity: CandidateIdentity,
    by: DownloadBy,
) -> Result<StageLease, SlotTaken> {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    if let Some(existing) = guard.active_stage.as_ref() {
        return Err(SlotTaken {
            is_same_download: existing.identity == identity,
            cancel: existing.cancel.clone(),
            done_rx: existing.done_rx.clone(),
        });
    }
    guard.next_stage_id += 1;
    let id = guard.next_stage_id;
    let (progress_tx, progress_rx) = watch::channel(StageProgress {
        downloaded_bytes: 0,
        total_bytes: identity.size_bytes,
    });
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (done_tx, done_rx) = watch::channel(false);
    guard.active_stage = Some(ActiveStageHandle {
        id,
        by,
        identity,
        cancel: None,
        has_begun: false,
        progress_rx,
        cancel_tx,
        done_rx,
    });
    drop(guard);
    Ok((
        ActiveStageGuard {
            runtime: rt,
            id,
            done_tx,
        },
        progress_tx,
        cancel_rx,
    ))
}

/// The downloads one cancel ended. Only these may be stopped for it, whatever else has the slot by then.
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct CancelledDownload {
    /// The saved attempt the cancel deleted.
    pub(super) attempt_id: Option<String>,
    /// The holder of the slot when the cancel was saved, if the cancel was meant for it.
    pub(super) holder_id: Option<u64>,
}

/// Stops the holder of the slot if `cancelled` names it; false when it still had not stopped after the limit.
#[doc(hidden)]
pub async fn cancel_active_stage(state_dir: &Path, cancelled: &CancelledDownload) -> bool {
    let holder = {
        let rt = runtime_for(state_dir);
        let guard = rt.inner.lock();
        guard.active_stage.as_ref().and_then(|holder| {
            let download = Download::of_holder(holder.id, &holder.by, &holder.identity);
            let owned = may_touch(&Party::Cleanup(cancelled), &Subject::Download(download));
            owned
                .is_ok()
                .then(|| (holder.cancel_tx.clone(), holder.done_rx.clone()))
        })
    };
    let Some((cancel_tx, mut done_rx)) = holder else {
        return true;
    };
    let _ = cancel_tx.send(true);
    let stopped = done_rx.wait_for(|done| *done);
    tokio::time::timeout(CANCEL_WAIT_TIMEOUT, stopped)
        .await
        .is_ok()
}

/// Tells whether the transaction it was made in was committed, whatever is written later.
#[derive(Clone)]
#[doc(hidden)]
pub struct CommitProof(watch::Receiver<bool>);

impl CommitProof {
    /// A rollback runs the hook, which says so; only a commit drops it unrun.
    pub(super) fn of(tx: &mut Tx) -> Self {
        let (is_rolled_back, proof) = watch::channel(false);
        tx.on_rollback(move || {
            is_rolled_back.send_replace(true);
        });
        Self(proof)
    }

    /// False while the transaction is open. The end of the channel is read first, because the verdict comes before it.
    pub(super) fn has_committed(&self) -> bool {
        self.0.has_changed().is_err() && !*self.0.borrow()
    }

    /// Resolves once that transaction has ended; never wait for it with a lock or in a transaction.
    #[doc(hidden)]
    pub async fn is_committed(mut self) -> bool {
        self.0
            .wait_for(|is_rolled_back| *is_rolled_back)
            .await
            .is_err()
    }
}

/// What a command leaves to do after its commit; whoever does it asks the [`CommitProof`] first.
#[doc(hidden)]
pub enum PostCommitJob {
    PublishDesktopHandoff {
        committed_rev: u64,
        record: DesktopHandoffRecord,
    },
    CleanupCancel {
        download: CancelledDownload,
        target_version: Option<String>,
        versions_to_clean: Vec<String>,
    },
    StartBackgroundStage {
        attempt: StageAttempt,
        live: LiveAttempt,
        verified: Box<VerifiedManifest>,
        overrides: Box<UpdaterRuntimeOverrides>,
    },
}

#[doc(hidden)]
pub struct PostCommitArm {
    #[doc(hidden)]
    pub state_dir: PathBuf,
    #[doc(hidden)]
    pub tx: oneshot::Sender<(PostCommitJob, CommitProof, PendingDispatchGuard)>,
}

impl PostCommitArm {
    pub(super) fn arm(self, tx: &mut Tx, job: PostCommitJob) {
        let proof = CommitProof::of(tx);
        let rt = runtime_for(&self.state_dir);
        let (stage, reached) = watch::channel(DispatchStage::HoldsUpCommands);
        let id = {
            let mut guard = rt.inner.lock();
            guard.next_dispatch_id += 1;
            let id = guard.next_dispatch_id;
            guard.pending_dispatches.insert(id, reached);
            id
        };
        let dispatch_guard = PendingDispatchGuard {
            runtime: rt,
            id,
            stage,
        };
        let _ = self.tx.send((job, proof, dispatch_guard));
    }
}

#[doc(hidden)]
pub async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[doc(hidden)]
pub struct AdmittedUpdateOp(#[doc(hidden)] pub AdmittedUpdateOpKind);

#[doc(hidden)]
pub enum AdmittedUpdateOpKind {
    Replay,
    Rejected(Rejection),
    CheckUpToDate {
        state_dir: PathBuf,
    },
    CheckAvailable {
        state_dir: PathBuf,
        verified: Box<VerifiedManifest>,
        candidate: PersistedCandidate,
        overrides: Box<UpdaterRuntimeOverrides>,
        /// The files looked complete when the check was admitted, but their hash was wrong.
        is_corrupt: bool,
        post_commit: PostCommitArm,
    },
    StageCompleted {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        download: Arc<ManualDownload>,
        /// The revision its own begin transaction wrote, if it wrote one.
        own_revision: Option<u64>,
    },
    ApplyDesktopReady {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        artifact_path: PathBuf,
        post_commit: PostCommitArm,
    },
    ApplyDaemonReady {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        drain_mode: i32,
        grace_secs: u32,
    },
    CancelReady {
        state_dir: PathBuf,
        cancelled_version: Option<String>,
        post_commit: PostCommitArm,
    },
    PolicyUpdated {
        state_dir: PathBuf,
        policy: PersistedPolicy,
    },
}
