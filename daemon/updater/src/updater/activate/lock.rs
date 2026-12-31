//! Update lock file, guard state, launch action checks, and preflight fencing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use akort_proto::v1;
use serde::{Deserialize, Serialize};

use super::{fsync_dir, prev_binary_path, read_optional, remove_if_exists};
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
pub const UPDATE_LOCK_SCHEMA_VERSION: u32 = 1;
pub const RESUME_HANDOFF_SCHEMA_VERSION: u32 = 2;
/// The daemon binary every release archive carries once.
#[cfg(windows)]
pub const DAEMON_BINARY_NAME: &str = "akortd.exe";
#[cfg(not(windows))]
pub const DAEMON_BINARY_NAME: &str = "akortd";
pub const MAX_DAEMON_BINARY_BYTES: u64 = 512 * 1024 * 1024;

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
    pub prev_binary_path: PathBuf,
    pub candidate_binary_path: PathBuf,
    /// Set once `prev_binary_path` is durably verified and right before the candidate replaces the binary.
    pub binary_swapped: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub prev_binary_sha256: Option<String>,
    pub db_restored: bool,
    pub binary_restored: bool,
    pub handoff_path: PathBuf,
    #[serde(deserialize_with = "Option::deserialize")]
    pub handoff_sha256: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_error: Option<String>,
}

impl UpdateLockState {
    /// The state a new activation of `plan` starts from: draining, nothing swapped or committed.
    pub fn draining(
        plan: &ActivationPlan,
        current_binary_path: PathBuf,
        started_at_ms: i64,
    ) -> Result<Self, DaemonError> {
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
            prev_binary_path: prev_binary_path(&current_binary_path)?,
            current_binary_path,
            candidate_binary_path: plan.artifact_path.clone(),
            binary_swapped: false,
            prev_binary_sha256: None,
            db_restored: false,
            binary_restored: false,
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
        let mut next = self.state.clone();
        change(&mut next);
        write_update_lock_state(&self.state_dir, &next)?;
        self.state = next;
        Ok(())
    }

    /// Reloads the state file after a helper of this holder (the preflight spawner) wrote it.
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

pub fn read_update_lock_state(state_dir: &Path) -> Result<Option<UpdateLockState>, DaemonError> {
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
pub fn acquire_update_lock(
    state_dir: &Path,
    initial: UpdateLockState,
) -> Result<UpdateLockGuard, DaemonError> {
    // Brief bounded retry only while no lock state file exists yet, so a concurrent shared read
    // probe in `is_activation_locked` cannot spuriously fail a starting activation.
    let mut held = try_hold_update_lock(state_dir)?;
    if held.is_none() && !state_dir.join(UPDATE_LOCK_FILE).exists() {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(5));
            held = try_hold_update_lock(state_dir)?;
            if held.is_some() || state_dir.join(UPDATE_LOCK_FILE).exists() {
                break;
            }
        }
    }
    let lock = held.ok_or_else(lock_held_elsewhere)?;
    if read_update_lock_state(state_dir)?.is_some() {
        return Err(DaemonError::Invalid(
            "an interrupted update must be recovered before another activation starts".into(),
        ));
    }
    write_update_lock_state(state_dir, &initial)?;
    Ok(UpdateLockGuard {
        state_dir: state_dir.to_path_buf(),
        _lock: lock,
        state: initial,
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

/// What a launching daemon or attaching desktop must do about a prior activation; `Err` means one is live.
pub fn check_update_lock_for_launch(state_dir: &Path) -> Result<UpdateLaunchAction, DaemonError> {
    if !state_dir.join(UPDATE_LOCK_GUARD_FILE).exists()
        && !state_dir.join(UPDATE_LOCK_FILE).exists()
    {
        return Ok(UpdateLaunchAction::NormalBoot);
    }
    let _lock = try_hold_update_lock(state_dir)?.ok_or_else(lock_held_elsewhere)?;
    Ok(match read_update_lock_state(state_dir)? {
        None => UpdateLaunchAction::NormalBoot,
        Some(state) if state.activation_committed => UpdateLaunchAction::RecoverForward(state),
        Some(state) => UpdateLaunchAction::RecoverRollback(state),
    })
}

/// True while an activation holds the lock or an interrupted one awaits recovery; unreadable state counts as locked.
pub fn is_activation_locked(state_dir: &Path) -> bool {
    if state_dir.join(UPDATE_LOCK_FILE).exists() {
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
