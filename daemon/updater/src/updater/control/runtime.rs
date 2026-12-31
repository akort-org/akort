//! In-memory updater runtime registry, stage leasing, error overlays, and post-commit dispatch.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};

use super::{
    CANCEL_WAIT_TIMEOUT, CandidateIdentity, DesktopHandoffRecord, PersistedCandidate,
    PersistedPolicy, UpdaterRuntimeOverrides, acquire_desktop_handoff_lock, desktop_handoff_path,
    read_committed_state_from_path, read_consumed_handoff_ids_locked,
};
use crate::error::Rejection;
use crate::updater::manifest::{MAX_ARTIFACT_SIZE_BYTES, VerifiedManifest};
use crate::updater::stage::{
    DEFAULT_CHUNK_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, StagePolicy, StageProgress,
    atomic_write_secure_file,
};

#[doc(hidden)]
pub struct ActiveStageHandle {
    id: u64,
    #[doc(hidden)]
    pub identity: CandidateIdentity,
    #[doc(hidden)]
    pub cancel_epoch: u64,
    #[doc(hidden)]
    pub progress_rx: watch::Receiver<StageProgress>,
    cancel_tx: watch::Sender<bool>,
    pub(super) done_rx: watch::Receiver<bool>,
}

#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct CompletedBackgroundStage {
    #[doc(hidden)]
    pub identity: CandidateIdentity,
    #[doc(hidden)]
    pub cancel_epoch: u64,
    #[doc(hidden)]
    pub outcome: Result<PersistedCandidate, String>,
}

#[derive(Default)]
#[doc(hidden)]
pub struct RuntimeInner {
    next_stage_id: u64,
    /// How many downloads into each folder have begun, by [`folder_key`].
    stages_begun: HashMap<String, u64>,
    next_dispatch_id: u64,
    #[doc(hidden)]
    pub active_stage: Option<ActiveStageHandle>,
    #[doc(hidden)]
    pub completed_background: Option<CompletedBackgroundStage>,
    /// Each with the candidate it is about to download, if it is a download.
    #[doc(hidden)]
    pub pending_dispatches: HashMap<u64, (Option<CandidateIdentity>, watch::Receiver<bool>)>,
    pub(super) dispatched_activations: HashSet<String>,
    pub(super) auto_check_requests: HashSet<String>,
    #[doc(hidden)]
    pub last_error_overlay: Option<(u64, String)>,
    /// `(revision, update_id, message)` of a failed handoff publish, until reconciliation repairs it.
    #[doc(hidden)]
    pub handoff_publish_error: Option<(u64, String, String)>,
    pub(super) overrides: Option<UpdaterRuntimeOverrides>,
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
    guard.completed_background = None;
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

#[doc(hidden)]
pub fn try_begin_stage(
    state_dir: &Path,
    identity: CandidateIdentity,
    cancel_epoch: u64,
) -> Result<StageLease, Option<watch::Receiver<bool>>> {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    if let Some(existing) = guard.active_stage.as_ref() {
        if existing.identity == identity && existing.cancel_epoch == cancel_epoch {
            return Err(Some(existing.done_rx.clone()));
        }
        return Err(None);
    }
    guard.next_stage_id += 1;
    let id = guard.next_stage_id;
    let begun = guard.stages_begun.entry(folder_key(&identity.version));
    *begun.or_default() += 1;
    let (progress_tx, progress_rx) = watch::channel(StageProgress {
        downloaded_bytes: 0,
        total_bytes: identity.size_bytes,
    });
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (done_tx, done_rx) = watch::channel(false);
    guard.active_stage = Some(ActiveStageHandle {
        id,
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

/// Names the folder of `version`; spellings that differ only in case share one on some file systems.
fn folder_key(version: &str) -> String {
    version.to_ascii_lowercase()
}

/// How many downloads into the folder of `version` have begun, or `None` while one runs or is about to.
pub(super) fn idle_stage_mark(state_dir: &Path, version: &str) -> Option<u64> {
    let folder = folder_key(version);
    let rt = runtime_for(state_dir);
    let guard = rt.inner.lock();
    let active = guard.active_stage.as_ref().map(|stage| &stage.identity);
    let starting = guard.pending_dispatches.values();
    let is_idle = starting
        .filter_map(|(stage, _)| stage.as_ref())
        .chain(active)
        .all(|identity| folder_key(&identity.version) != folder);
    is_idle.then(|| guard.stages_begun.get(&folder).copied().unwrap_or_default())
}

#[doc(hidden)]
pub async fn cancel_active_stage(state_dir: &Path, target_version: Option<&str>) -> Option<String> {
    let active = {
        let rt = runtime_for(state_dir);
        let guard = rt.inner.lock();
        guard.active_stage.as_ref().and_then(|s| {
            if target_version.is_none_or(|v| v == s.identity.version) {
                Some((
                    s.identity.version.clone(),
                    s.cancel_tx.clone(),
                    s.done_rx.clone(),
                ))
            } else {
                None
            }
        })
    };
    let (version, cancel_tx, mut done_rx) = active?;
    let _ = cancel_tx.send(true);
    let _ = tokio::time::timeout(CANCEL_WAIT_TIMEOUT, async {
        while !*done_rx.borrow() {
            if done_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;
    Some(version)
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
        target_version: Option<String>,
        versions_to_clean: Vec<String>,
    },
    StartBackgroundStage {
        committed_rev: u64,
        cancel_epoch: u64,
        verified: Box<VerifiedManifest>,
        candidate: PersistedCandidate,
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
        let stage = match &job {
            PostCommitJob::StartBackgroundStage { candidate, .. } => Some(candidate.identity()),
            _ => None,
        };
        let id = {
            let mut guard = rt.inner.lock();
            guard.next_dispatch_id += 1;
            let id = guard.next_dispatch_id;
            guard.pending_dispatches.insert(id, (stage, done_rx));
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
        already_staged: bool,
        post_commit: PostCommitArm,
    },
    StageCompleted {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        size_bytes: u64,
        cancel_epoch: u64,
    },
    ApplyDesktopReady {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        artifact_path: PathBuf,
        /// How many downloads into this folder had begun before the files were verified.
        stage_mark: u64,
        post_commit: PostCommitArm,
    },
    ApplyDaemonReady {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        drain_mode: i32,
        grace_secs: u32,
        /// How many downloads into this folder had begun before the files were verified.
        stage_mark: u64,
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
