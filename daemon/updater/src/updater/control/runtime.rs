//! In-memory updater runtime registry, stage leasing, error overlays, and post-commit dispatch.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};

use super::{
    CANCEL_WAIT_TIMEOUT, CandidateIdentity, DesktopHandoffRecord, LiveAttempt, PersistedCandidate,
    PersistedPolicy, StageAttempt, UpdaterRuntimeOverrides, acquire_desktop_handoff_lock,
    desktop_handoff_path, read_committed_state_from_path, read_consumed_handoff_ids_locked,
};
use crate::error::Rejection;
use crate::updater::manifest::{MAX_ARTIFACT_SIZE_BYTES, VerifiedManifest};
use crate::updater::stage::{
    DEFAULT_CHUNK_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, StagePolicy, StageProgress,
    atomic_write_secure_file,
};

#[doc(hidden)]
pub struct ActiveStageHandle {
    pub(super) id: u64,
    /// The background attempt that has the slot; `None` for a manual download.
    #[doc(hidden)]
    pub attempt_id: Option<String>,
    #[doc(hidden)]
    pub identity: CandidateIdentity,
    #[doc(hidden)]
    pub cancel_epoch: u64,
    #[doc(hidden)]
    pub progress_rx: watch::Receiver<StageProgress>,
    cancel_tx: watch::Sender<bool>,
    pub(super) done_rx: watch::Receiver<bool>,
}

#[derive(Default)]
#[doc(hidden)]
pub struct RuntimeInner {
    next_stage_id: u64,
    next_dispatch_id: u64,
    #[doc(hidden)]
    pub active_stage: Option<ActiveStageHandle>,
    /// Attempts with a task, by id; a saved attempt that is not here can no longer end by itself.
    pub(super) live_attempts: HashMap<String, watch::Receiver<bool>>,
    pub(super) pending_dispatches: HashMap<u64, watch::Receiver<bool>>,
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
    done_tx: watch::Sender<bool>,
}

impl Drop for PendingDispatchGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.runtime.inner.lock();
            guard.pending_dispatches.remove(&self.id);
        }
        let _ = self.done_tx.send(true);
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

#[doc(hidden)]
pub fn clear_error_overlay(state_dir: &Path) {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    guard.last_error_overlay = None;
    guard.handoff_publish_error = None;
}

/// Keeps the publish error of a handoff that is still pending, so its retry stays visible.
pub(super) fn clear_runtime_stage_state(state_dir: &Path, pending_handoff_id: Option<&str>) {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    guard.last_error_overlay = None;
    if guard
        .handoff_publish_error
        .as_ref()
        .is_none_or(|(_, id, _)| Some(id.as_str()) != pending_handoff_id)
    {
        guard.handoff_publish_error = None;
    }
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
    let lock = match acquire_desktop_handoff_lock(state_dir) {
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
    #[doc(hidden)]
    pub done_rx: watch::Receiver<bool>,
}

/// Takes the one download slot, for the background attempt `attempt_id` or a manual download.
#[doc(hidden)]
pub fn try_begin_stage(
    state_dir: &Path,
    identity: CandidateIdentity,
    cancel_epoch: u64,
    attempt_id: Option<&str>,
) -> Result<StageLease, SlotTaken> {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    if let Some(existing) = guard.active_stage.as_ref() {
        return Err(SlotTaken {
            is_same_download: existing.identity == identity
                && existing.cancel_epoch == cancel_epoch,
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
        attempt_id: attempt_id.map(str::to_owned),
        identity,
        cancel_epoch,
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
            let is_ended = cancelled.holder_id == Some(holder.id)
                || cancelled.attempt_id.is_some() && cancelled.attempt_id == holder.attempt_id;
            is_ended.then(|| (holder.cancel_tx.clone(), holder.done_rx.clone()))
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

/// Post-commit job dispatched strictly after `writer.command_checked` releases `store.state`'s
/// write lock (after `sql.commit()`) AND a read-only SQLite probe confirms the committed state.
#[doc(hidden)]
pub enum PostCommitJob {
    PublishDesktopHandoff {
        committed_rev: u64,
        record: DesktopHandoffRecord,
    },
    CleanupCancel {
        committed_rev: u64,
        download: CancelledDownload,
        target_version: Option<String>,
        versions_to_clean: Vec<String>,
    },
    StartBackgroundStage {
        attempt: StageAttempt,
        live: LiveAttempt,
        verified: Box<VerifiedManifest>,
        overrides: UpdaterRuntimeOverrides,
    },
}

#[doc(hidden)]
pub struct PostCommitArm {
    #[doc(hidden)]
    pub state_dir: PathBuf,
    #[doc(hidden)]
    pub tx: oneshot::Sender<(PostCommitJob, PendingDispatchGuard)>,
}

impl PostCommitArm {
    pub(super) fn arm(self, job: PostCommitJob) {
        let rt = runtime_for(&self.state_dir);
        let (done_tx, done_rx) = watch::channel(false);
        let id = {
            let mut guard = rt.inner.lock();
            guard.next_dispatch_id += 1;
            let id = guard.next_dispatch_id;
            guard.pending_dispatches.insert(id, done_rx);
            id
        };
        let dispatch_guard = PendingDispatchGuard {
            runtime: rt,
            id,
            done_tx,
        };
        let _ = self.tx.send((job, dispatch_guard));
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
        overrides: UpdaterRuntimeOverrides,
        /// The files looked complete when the check was admitted, but their hash was wrong.
        is_corrupt: bool,
        post_commit: PostCommitArm,
    },
    StageCompleted {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        cancel_epoch: u64,
        /// The revision the command was admitted at, and the one its own download left behind.
        admitted_revision: u64,
        begun_revision: u64,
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
