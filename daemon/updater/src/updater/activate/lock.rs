//! Update lock file, guard state, launch action checks, and preflight fencing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use akort_proto::v1;
use serde::{Deserialize, Serialize};

use super::faults::{ActivationFaultPoint, Faults, NO_FAULTS, StepError, checkpoint};
use super::install_fence::Backoff;
use super::void_marker::{forget_void_marker, is_void_marker, remember_void_marker};
use super::{fsync_dir, read_optional, remove_if_exists};
use crate::error::DaemonError;
use crate::file_lock::HeldFileLock;

/// Durable activation state; its presence without a live holder means an interrupted update.
pub const UPDATE_LOCK_FILE: &str = "akortd.update.lock";
/// OS-locked companion of [`UPDATE_LOCK_FILE`], held for the whole activation by the supervisor.
pub const UPDATE_LOCK_GUARD_FILE: &str = "akortd.update.flock";
pub const UPDATE_RESUME_HANDOFF_FILE: &str = "update-resume-handoff.json";
pub const PRE_UPDATE_DB_FILE: &str = "akortd.sqlite3.pre-update";
/// The argument that runs a candidate binary as a write-free preflight of the state database.
pub const CANDIDATE_PREFLIGHT_ARG: &str = "--update-preflight";
/// Names the update a preflight belongs to, checked by [`verify_preflight_fence`].
pub const PREFLIGHT_UPDATE_ID_ARG: &str = "--preflight-update-id";
pub const UPDATE_LOCK_SCHEMA_VERSION: u32 = 2;
pub const RESUME_HANDOFF_SCHEMA_VERSION: u32 = 2;
/// The daemon binary, which an update renames last.
#[cfg(windows)]
pub const DAEMON_BINARY_NAME: &str = "akortd.exe";
#[cfg(not(windows))]
pub const DAEMON_BINARY_NAME: &str = "akortd";

pub(super) const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const MAX_STATE_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub(super) const MAX_ARCHIVE_TEXT_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_ZIP_CENTRAL_DIRECTORY_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const DRAIN_SLACK: Duration = Duration::from_secs(30);
pub(super) const CANDIDATE_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(300);
pub(super) const RECOVERY_STATE_LOCK_WAIT: Duration = Duration::from_secs(30);

/// Everything the activation engine needs from a committed `pending_daemon_activation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationPlan {
    pub update_id: String,
    pub version: String,
    pub from_version: String,
    pub drain_mode: v1::UpdateDrainMode,
    pub drain_grace_secs: u32,
    pub staged_sha256: String,
    pub artifact_path: PathBuf,
    pub state_dir: PathBuf,
}

/// Where an activation stands; a preflight only runs while it reads `Preflight`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateLockPhase {
    Draining,
    Preflight,
    Committed,
    RecoveringRollback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateLockState {
    pub schema_version: u32,
    pub update_id: String,
    pub from_version: String,
    pub to_version: String,
    pub pid: u32,
    pub started_at_ms: i64,
    /// The single commit point: false rolls back, true recovers forward.
    pub activation_committed: bool,
    pub phase: UpdateLockPhase,
    #[serde(deserialize_with = "Option::deserialize")]
    pub preflight_pid: Option<u32>,
    pub pre_update_db_path: PathBuf,
    #[serde(deserialize_with = "Option::deserialize")]
    pub pre_update_db_sha256: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub pre_update_schema_version: Option<u32>,
    pub current_binary_path: PathBuf,
    pub db_restored: bool,
    pub handoff_path: PathBuf,
    #[serde(deserialize_with = "Option::deserialize")]
    pub handoff_sha256: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_error: Option<String>,
}

impl UpdateLockState {
    /// The state a new activation of `plan` starts from: draining, nothing committed.
    pub fn draining(
        plan: &ActivationPlan,
        current_binary_path: PathBuf,
        started_at_ms: i64,
    ) -> Result<Self, DaemonError> {
        if current_binary_path.file_name().is_none() {
            return Err(DaemonError::Invalid(
                "daemon binary path has no file name".into(),
            ));
        }
        Ok(Self {
            schema_version: UPDATE_LOCK_SCHEMA_VERSION,
            update_id: plan.update_id.clone(),
            from_version: plan.from_version.clone(),
            to_version: plan.version.clone(),
            pid: std::process::id(),
            started_at_ms,
            activation_committed: false,
            phase: UpdateLockPhase::Draining,
            preflight_pid: None,
            pre_update_db_path: plan.state_dir.join(PRE_UPDATE_DB_FILE),
            pre_update_db_sha256: None,
            pre_update_schema_version: None,
            current_binary_path,
            db_restored: false,
            handoff_path: plan.state_dir.join(UPDATE_RESUME_HANDOFF_FILE),
            handoff_sha256: None,
            last_error: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateLaunchAction {
    NormalBoot,
    RecoverRollback(UpdateLockState),
    RecoverForward(UpdateLockState),
}

/// The update lock held by this process; dropping it releases the OS lock but keeps the state file.
pub struct UpdateLockGuard {
    pub(super) state_dir: PathBuf,
    _lock: HeldFileLock,
    pub(super) state: UpdateLockState,
}

impl UpdateLockGuard {
    pub fn state(&self) -> &UpdateLockState {
        &self.state
    }

    /// Applies `change` and persists the state atomically before returning.
    pub fn update(&mut self, change: impl FnOnce(&mut UpdateLockState)) -> Result<(), DaemonError> {
        self.update_probed(change, NO_FAULTS, None)
            .map_err(DaemonError::from)
    }

    /// Applies the change that commits the update, whose write a test may fail after its rename.
    pub(super) fn commit(
        &mut self,
        change: impl FnOnce(&mut UpdateLockState),
        faults: Faults<'_>,
    ) -> Result<(), StepError> {
        self.update_probed(change, faults, Some(ActivationFaultPoint::CommitMarkerSync))
    }

    fn update_probed(
        &mut self,
        change: impl FnOnce(&mut UpdateLockState),
        faults: Faults<'_>,
        renamed: Option<ActivationFaultPoint>,
    ) -> Result<(), StepError> {
        let mut next = self.state.clone();
        change(&mut next);
        write_update_lock_state(&self.state_dir, &next)?;
        if let Some(point) = renamed {
            checkpoint(faults, point)?;
        }
        self.state = next;
        Ok(())
    }

    /// Reloads the state file, which a helper of this holder or a half-failed write may have changed.
    pub(super) fn refresh(&mut self) -> Result<(), DaemonError> {
        match read_update_lock_state(&self.state_dir)? {
            Some(state) if state.update_id == self.state.update_id => {
                self.state = state;
                Ok(())
            }
            _ => Err(DaemonError::Invalid(format!(
                "{UPDATE_LOCK_FILE} changed under its holder"
            ))),
        }
    }

    /// Removes the state file durably, then releases the OS lock.
    pub fn clear(self) -> Result<(), DaemonError> {
        remove_if_exists(&self.state_dir.join(UPDATE_LOCK_FILE))?;
        fsync_dir(&self.state_dir)
    }
}

fn open_lock_guard_file(state_dir: &Path) -> Result<std::fs::File, DaemonError> {
    crate::ipc::open_private_lock_file(state_dir, UPDATE_LOCK_GUARD_FILE)
}

/// The update lock if nobody holds it right now.
fn try_hold_update_lock(state_dir: &Path) -> Result<Option<HeldFileLock>, DaemonError> {
    Ok(HeldFileLock::try_exclusive(open_lock_guard_file(state_dir)?)?.ok())
}

fn lock_held_elsewhere() -> DaemonError {
    DaemonError::Invalid(
        "an update activation is in progress: akortd.update.lock is held by a live process".into(),
    )
}

pub(super) fn write_update_lock_state(
    state_dir: &Path,
    state: &UpdateLockState,
) -> Result<(), DaemonError> {
    crate::ipc::write_private_file(
        state_dir,
        UPDATE_LOCK_FILE,
        &serde_json::to_vec_pretty(state)?,
    )
    .map(drop)
}

/// Reads the marker; one this process could not delete after a failed start is void and reads as none.
pub fn read_update_lock_state(state_dir: &Path) -> Result<Option<UpdateLockState>, DaemonError> {
    Ok(read_marker_file(state_dir)?.filter(|state| !is_void_marker(state_dir, &state.update_id)))
}

fn read_marker_file(state_dir: &Path) -> Result<Option<UpdateLockState>, DaemonError> {
    let Some(raw) = read_optional(&state_dir.join(UPDATE_LOCK_FILE))? else {
        return Ok(None);
    };
    let state: UpdateLockState = serde_json::from_slice(&raw).map_err(|error| {
        DaemonError::QuarantineRejected(format!("corrupt {UPDATE_LOCK_FILE}: {error}"))
    })?;
    if state.schema_version != UPDATE_LOCK_SCHEMA_VERSION {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_LOCK_FILE} schema {} is not {UPDATE_LOCK_SCHEMA_VERSION}",
            state.schema_version
        )));
    }
    Ok(Some(state))
}

/// Takes the update lock for a new activation; refuses while another process holds it or an interrupted update awaits recovery.
///
/// A failure leaves no marker behind, or one that this process treats as void.
pub fn acquire_update_lock(
    state_dir: &Path,
    initial: UpdateLockState,
) -> Result<UpdateLockGuard, DaemonError> {
    acquire_update_lock_probed(state_dir, initial, NO_FAULTS).map_err(DaemonError::from)
}

pub(super) fn acquire_update_lock_probed(
    state_dir: &Path,
    initial: UpdateLockState,
    faults: Faults<'_>,
) -> Result<UpdateLockGuard, StepError> {
    // Retries only while no marker exists, so a shared probe of `is_activation_locked` cannot fail a starting activation.
    let mut held = try_hold_update_lock(state_dir)?;
    if held.is_none() && read_update_lock_state(state_dir)?.is_none() {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(5));
            held = try_hold_update_lock(state_dir)?;
            if held.is_some() || read_update_lock_state(state_dir)?.is_some() {
                break;
            }
        }
    }
    let lock = held.ok_or_else(lock_held_elsewhere)?;
    if read_update_lock_state(state_dir)?.is_some() {
        return Err(StepError::Failed(DaemonError::Invalid(
            "an interrupted update must be recovered before another activation starts".into(),
        )));
    }
    delete_void_marker(state_dir, faults)?;
    let written = write_update_lock_state(state_dir, &initial)
        .map_err(StepError::from)
        .and_then(|()| checkpoint(faults, ActivationFaultPoint::FirstMarkerSync));
    match written {
        Ok(()) => Ok(UpdateLockGuard {
            state_dir: state_dir.to_path_buf(),
            _lock: lock,
            state: initial,
        }),
        Err(StepError::Failed(error)) => {
            clean_up_first_marker(state_dir, &initial.update_id, faults)?;
            Err(StepError::Failed(error))
        }
        Err(crashed) => Err(crashed),
    }
}

/// Deletes the marker and syncs the folder; a failed sync is only logged, because the marker is gone for this boot.
fn delete_marker(state_dir: &Path, faults: Faults<'_>) -> Result<(), StepError> {
    checkpoint(faults, ActivationFaultPoint::MarkerDelete)?;
    remove_if_exists(&state_dir.join(UPDATE_LOCK_FILE))?;
    let synced = checkpoint(faults, ActivationFaultPoint::MarkerDeleteSync)
        .and_then(|()| Ok(fsync_dir(state_dir)?));
    if let Err(StepError::Failed(error)) = &synced {
        tracing::warn!(
            code = "update_marker_delete_unsynced",
            state_dir = %state_dir.display(),
            %error,
            "deleted the marker of a failed update start, but a machine crash may bring it back"
        );
        return Ok(());
    }
    synced
}

/// Removes what a failed first write left; the caller still holds the OS lock.
fn clean_up_first_marker(
    state_dir: &Path,
    update_id: &str,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    // The file may still be the void marker of an earlier update, whose id then stays void.
    let left = match read_marker_file(state_dir) {
        Ok(None) => return Ok(()),
        Ok(Some(state)) => state.update_id,
        Err(_) => update_id.to_owned(),
    };
    match delete_marker(state_dir, faults) {
        Ok(()) => Ok(()),
        Err(StepError::Failed(error)) => {
            tracing::error!(
                code = "update_marker_void",
                state_dir = %state_dir.display(),
                update_id = %left,
                %error,
                "could not delete the marker of a failed update start; this process ignores it"
            );
            remember_void_marker(state_dir, &left);
            Ok(())
        }
        Err(crashed) => Err(crashed),
    }
}

/// Deletes the marker an earlier start of this process left void; the caller holds the OS lock and writes its own next.
fn delete_void_marker(state_dir: &Path, faults: Faults<'_>) -> Result<(), StepError> {
    let is_void = read_marker_file(state_dir)?
        .is_some_and(|state| is_void_marker(state_dir, &state.update_id));
    if is_void {
        match delete_marker(state_dir, faults) {
            Ok(()) => {}
            Err(StepError::Failed(error)) => tracing::warn!(
                code = "update_marker_void",
                state_dir = %state_dir.display(),
                %error,
                "could not delete a void update marker; the new marker replaces it"
            ),
            Err(crashed) => return Err(crashed),
        }
    }
    forget_void_marker(state_dir);
    Ok(())
}

/// Which side an update ends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitDecision {
    NotCommitted,
    Committed,
}

/// The only place that decides an update: reads the marker and writes it back unchanged, which makes what was read durable.
///
/// The caller holds the state folder's update lock. No marker, or one of another update, is `NotCommitted`.
/// `Err`: undecided. The caller touches neither the bundle nor the database.
pub fn commit_decision(state_dir: &Path, update_id: &str) -> Result<CommitDecision, DaemonError> {
    commit_decision_probed(state_dir, update_id, NO_FAULTS).map_err(DaemonError::from)
}

pub(super) fn commit_decision_probed(
    state_dir: &Path,
    update_id: &str,
    faults: Faults<'_>,
) -> Result<CommitDecision, StepError> {
    let undecided = |error: DaemonError| {
        DaemonError::Invalid(format!(
            "cannot decide whether update {update_id} was committed, because {} is unusable: {error}",
            state_dir.join(UPDATE_LOCK_FILE).display()
        ))
    };
    let marker = read_update_lock_state(state_dir)
        .map_err(undecided)?
        .filter(|state| state.update_id == update_id);
    let Some(state) = marker else {
        return Ok(CommitDecision::NotCommitted);
    };
    checkpoint(faults, ActivationFaultPoint::CommitDecisionWrite)?;
    write_update_lock_state(state_dir, &state).map_err(undecided)?;
    Ok(match state.activation_committed {
        true => CommitDecision::Committed,
        false => CommitDecision::NotCommitted,
    })
}

/// A decision about another daemon's update, with that daemon's update lock held until it is acted on.
pub(super) struct OwnerDecision {
    pub(super) decision: CommitDecision,
    _lock: Option<HeldFileLock>,
}

/// Decides for the state folder that owns an update; a folder that no longer exists committed nothing.
pub(super) fn owner_commit_decision(
    state_dir: &Path,
    update_id: &str,
) -> Result<OwnerDecision, DaemonError> {
    if !state_dir.try_exists()? {
        return Ok(OwnerDecision {
            decision: CommitDecision::NotCommitted,
            _lock: None,
        });
    }
    let mut wait = Backoff::new(RECOVERY_STATE_LOCK_WAIT);
    let lock = loop {
        if let Some(lock) = try_hold_update_lock(state_dir)? {
            break lock;
        }
        if !wait.pause() {
            return Err(lock_held_elsewhere());
        }
    };
    Ok(OwnerDecision {
        decision: commit_decision(state_dir, update_id)?,
        _lock: Some(lock),
    })
}

/// Holds the OS lock over an interrupted update's state file so recovery is exclusive.
pub(super) fn reclaim_update_lock(
    state_dir: &Path,
) -> Result<Option<UpdateLockGuard>, DaemonError> {
    let lock = try_hold_update_lock(state_dir)?.ok_or_else(lock_held_elsewhere)?;
    Ok(
        read_update_lock_state(state_dir)?.map(|state| UpdateLockGuard {
            state_dir: state_dir.to_path_buf(),
            _lock: lock,
            state,
        }),
    )
}

/// The marker of an interrupted update; `Err` means its activation is live. Decides nothing.
pub(super) fn peek_interrupted_update(
    state_dir: &Path,
) -> Result<Option<UpdateLockState>, DaemonError> {
    if !state_dir.join(UPDATE_LOCK_GUARD_FILE).exists()
        && !state_dir.join(UPDATE_LOCK_FILE).exists()
    {
        return Ok(None);
    }
    Ok(reclaim_update_lock(state_dir)?.map(|guard| guard.state))
}

/// What a launching daemon or attaching desktop must do about a prior activation; `Err` means one is live.
pub fn check_update_lock_for_launch(state_dir: &Path) -> Result<UpdateLaunchAction, DaemonError> {
    if !state_dir.join(UPDATE_LOCK_GUARD_FILE).exists()
        && !state_dir.join(UPDATE_LOCK_FILE).exists()
    {
        return Ok(UpdateLaunchAction::NormalBoot);
    }
    let Some(guard) = reclaim_update_lock(state_dir)? else {
        return Ok(UpdateLaunchAction::NormalBoot);
    };
    Ok(match commit_decision(state_dir, &guard.state.update_id)? {
        CommitDecision::Committed => UpdateLaunchAction::RecoverForward(guard.state),
        CommitDecision::NotCommitted => UpdateLaunchAction::RecoverRollback(guard.state),
    })
}

/// True while an activation holds the lock or an interrupted one awaits recovery; unreadable state counts as locked.
///
/// Never writes: a void marker is skipped here and deleted only by [`acquire_update_lock`].
pub fn is_activation_locked(state_dir: &Path) -> bool {
    if !matches!(read_update_lock_state(state_dir), Ok(None)) {
        return true;
    }
    if !state_dir.join(UPDATE_LOCK_GUARD_FILE).exists() {
        return false;
    }
    !matches!(
        open_lock_guard_file(state_dir).and_then(|file| Ok(HeldFileLock::try_shared(file)?)),
        Ok(Ok(_))
    )
}

/// Lets `akortd --update-preflight` run only for the live supervisor's current, uncommitted preflight.
///
/// Call it after taking `akortd.lock`: a dead supervisor or a recovery that started first fails it closed.
pub fn verify_preflight_fence(
    state_dir: &Path,
    expected_update_id: &str,
) -> Result<(), DaemonError> {
    if try_hold_update_lock(state_dir)?.is_some() {
        return Err(DaemonError::Invalid(format!(
            "no live update supervisor holds {UPDATE_LOCK_GUARD_FILE}; refusing an orphaned preflight"
        )));
    }
    let state = read_update_lock_state(state_dir)?.ok_or_else(|| {
        DaemonError::Invalid(format!("no {UPDATE_LOCK_FILE} names this preflight"))
    })?;
    if state.update_id != expected_update_id
        || state.activation_committed
        || state.phase != UpdateLockPhase::Preflight
    {
        return Err(DaemonError::Invalid(format!(
            "{UPDATE_LOCK_FILE} is not awaiting a preflight of update {expected_update_id}"
        )));
    }
    Ok(())
}

/// Records the spawned preflight's pid; only the supervisor holding the update lock calls it.
pub(super) fn record_preflight_pid(
    state_dir: &Path,
    update_id: &str,
    pid: u32,
) -> Result<(), DaemonError> {
    let mut state = read_update_lock_state(state_dir)?
        .filter(|state| state.update_id == update_id && state.phase == UpdateLockPhase::Preflight)
        .ok_or_else(|| {
            DaemonError::Invalid(format!(
                "{UPDATE_LOCK_FILE} is not in preflight of {update_id}"
            ))
        })?;
    state.preflight_pid = Some(pid);
    write_update_lock_state(state_dir, &state)
}
