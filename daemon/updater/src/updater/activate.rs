// SPDX-License-Identifier: AGPL-3.0-only
//! Rollback-safe daemon activation whose single commit point is `activation_committed` in `akortd.update.lock`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_proto::v1;
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;
use crate::file_lock::HeldFileLock;
use crate::storage::{self, DATABASE_FILE};
use crate::updater::control::{self, DaemonActivationOutcome};
use crate::updater::stage::{fsync_dir, read_file_bounded_nofollow_sync};

pub use crate::storage::UpdateResumeEntry as ResumeHandoffEntry;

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

const MAX_STATE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_TEXT_BYTES: u64 = 1024 * 1024;
const MAX_ZIP_CENTRAL_DIRECTORY_BYTES: u64 = 16 * 1024 * 1024;
const DRAIN_SLACK: Duration = Duration::from_secs(30);
const CANDIDATE_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(300);
const RECOVERY_STATE_LOCK_WAIT: Duration = Duration::from_secs(30);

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateLaunchAction {
    NormalBoot,
    RecoverRollback(UpdateLockState),
    RecoverForward(UpdateLockState),
}

/// The update lock held by this process; dropping it releases the OS lock but keeps the state file.
pub struct UpdateLockGuard {
    state_dir: PathBuf,
    _lock: HeldFileLock,
    state: UpdateLockState,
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
    fn refresh(&mut self) -> Result<(), DaemonError> {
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

fn write_update_lock_state(state_dir: &Path, state: &UpdateLockState) -> Result<(), DaemonError> {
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
fn reclaim_update_lock(state_dir: &Path) -> Result<Option<UpdateLockGuard>, DaemonError> {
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
fn record_preflight_pid(state_dir: &Path, update_id: &str, pid: u32) -> Result<(), DaemonError> {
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

/// The schema-independent list of agents an update must resume, bound to its update, environment and DB snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResumeHandoff {
    pub schema_version: u32,
    pub update_id: String,
    pub environment_id: String,
    #[serde(default)]
    pub pre_update_db_sha256: Option<String>,
    pub created_at_ms: i64,
    pub entries: Vec<ResumeHandoffEntry>,
    /// SHA-256 over every other field, resume times included, so any edit fails closed.
    pub integrity_sha256: String,
}

impl UpdateResumeHandoff {
    pub fn new(
        update_id: &str,
        environment_id: &str,
        entries: impl IntoIterator<Item = ResumeHandoffEntry>,
        created_at_ms: i64,
    ) -> Result<Self, DaemonError> {
        if environment_id.is_empty() {
            return Err(DaemonError::Invalid(
                "resume handoff needs an environment_id".into(),
            ));
        }
        let mut handoff = Self {
            schema_version: RESUME_HANDOFF_SCHEMA_VERSION,
            update_id: update_id.to_owned(),
            environment_id: environment_id.to_owned(),
            pre_update_db_sha256: None,
            created_at_ms,
            entries: storage::dedup_update_resume_entries(update_id, entries)?,
            integrity_sha256: String::new(),
        };
        handoff.seal()?;
        Ok(handoff)
    }

    fn compute_integrity(&self) -> Result<String, DaemonError> {
        use sha2::{Digest, Sha256};
        let unsealed = Self {
            integrity_sha256: String::new(),
            ..self.clone()
        };
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&unsealed)?)))
    }

    fn seal(&mut self) -> Result<(), DaemonError> {
        self.integrity_sha256 = self.compute_integrity()?;
        Ok(())
    }

    pub fn pending(&self) -> impl Iterator<Item = &ResumeHandoffEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.resumed_at_ms.is_none())
    }

    fn bind_snapshot(&mut self, pre_update_db_sha256: &str) -> Result<(), DaemonError> {
        self.pre_update_db_sha256 = Some(pre_update_db_sha256.to_owned());
        self.seal()
    }
}

static HANDOFF_FILE: Mutex<()> = Mutex::new(());

/// Writes the handoff atomically as an owner-only file and returns its integrity digest.
pub fn write_resume_handoff(
    state_dir: &Path,
    handoff: &UpdateResumeHandoff,
) -> Result<String, DaemonError> {
    if handoff.integrity_sha256 != handoff.compute_integrity()? {
        return Err(DaemonError::Invalid(
            "resume handoff integrity digest does not match its contents".into(),
        ));
    }
    let bytes = serde_json::to_vec_pretty(handoff)?;
    crate::ipc::write_private_file(state_dir, UPDATE_RESUME_HANDOFF_FILE, &bytes)?;
    Ok(handoff.integrity_sha256.clone())
}

/// Reads the handoff and verifies its digest; a tampered or foreign-schema file fails closed.
pub fn read_resume_handoff(state_dir: &Path) -> Result<Option<UpdateResumeHandoff>, DaemonError> {
    let Some(raw) = read_optional(&state_dir.join(UPDATE_RESUME_HANDOFF_FILE))? else {
        return Ok(None);
    };
    let handoff: UpdateResumeHandoff = serde_json::from_slice(&raw).map_err(|error| {
        DaemonError::QuarantineRejected(format!("corrupt {UPDATE_RESUME_HANDOFF_FILE}: {error}"))
    })?;
    if handoff.schema_version != RESUME_HANDOFF_SCHEMA_VERSION
        || handoff.integrity_sha256 != handoff.compute_integrity()?
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_RESUME_HANDOFF_FILE} failed its schema or integrity check"
        )));
    }
    Ok(Some(handoff))
}

/// Rejects a handoff that names another environment or another snapshot than the one being recovered.
fn verify_handoff_binding(
    state_dir: &Path,
    handoff: &UpdateResumeHandoff,
    expected_snapshot: Option<&str>,
) -> Result<(), DaemonError> {
    if database_environment_id(state_dir)?.as_deref() != Some(handoff.environment_id.as_str()) {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_RESUME_HANDOFF_FILE} belongs to another environment"
        )));
    }
    if let (Some(expected), Some(bound)) =
        (expected_snapshot, handoff.pre_update_db_sha256.as_deref())
        && expected != bound
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_RESUME_HANDOFF_FILE} is bound to another database snapshot"
        )));
    }
    Ok(())
}

/// Records one agent's resume in the handoff file; true only for its first resume.
pub fn mark_handoff_agent_resumed(
    state_dir: &Path,
    update_id: &str,
    agent_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let _serial = HANDOFF_FILE.lock();
    let Some(mut handoff) = read_resume_handoff(state_dir)? else {
        return Ok(false);
    };
    if handoff.update_id != update_id {
        return Err(DaemonError::Invalid(format!(
            "resume handoff belongs to update {}, not {update_id}",
            handoff.update_id
        )));
    }
    let Some(entry) = handoff
        .entries
        .iter_mut()
        .find(|entry| entry.agent_id == agent_id)
    else {
        return Err(DaemonError::Invalid(format!(
            "agent {agent_id} is not in the resume handoff of update {update_id}"
        )));
    };
    if entry.resumed_at_ms.is_some() {
        return Ok(false);
    }
    entry.resumed_at_ms = Some(now_ms);
    handoff.seal()?;
    write_resume_handoff(state_dir, &handoff)?;
    Ok(true)
}

/// Marks every handoff entry of `update_id` the store already resumed, so a crash between the two marks heals.
fn reconcile_handoff_with_store(
    state_dir: &Path,
    update_id: &str,
    resumed_in_store: impl Fn(&str) -> bool,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let _serial = HANDOFF_FILE.lock();
    let Some(mut handoff) = read_resume_handoff(state_dir)? else {
        return Ok(());
    };
    if handoff.update_id != update_id {
        return Ok(());
    }
    let mut changed = false;
    for entry in &mut handoff.entries {
        if entry.resumed_at_ms.is_none() && resumed_in_store(&entry.agent_id) {
            entry.resumed_at_ms = Some(now_ms);
            changed = true;
        }
    }
    if changed {
        handoff.seal()?;
        write_resume_handoff(state_dir, &handoff)?;
    }
    Ok(())
}

/// Deletes the handoff once every agent of `update_id` resumed; true when it is gone.
pub fn remove_resume_handoff_if_complete(
    state_dir: &Path,
    update_id: &str,
) -> Result<bool, DaemonError> {
    let _serial = HANDOFF_FILE.lock();
    let Some(handoff) = read_resume_handoff(state_dir)? else {
        return Ok(true);
    };
    if handoff.update_id != update_id || handoff.pending().next().is_some() {
        return Ok(false);
    }
    remove_if_exists(&state_dir.join(UPDATE_RESUME_HANDOFF_FILE))?;
    fsync_dir(state_dir)?;
    Ok(true)
}

pub type HookFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DaemonError>> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivationFaultPoint {
    BeforeDrain,
    AfterDrain,
    AfterRelease,
    AfterSnapshot,
    AfterSwap,
    AfterPreflight,
    AfterCommit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultAction {
    Continue,
    /// Fails the activation here, taking the normal rollback path.
    Fail(String),
    /// Stops as if the process died: no cleanup, the OS lock is released and the state file stays.
    Crash,
}

/// How the live predecessor plugs its runtime into an activation; tests inject faults and launchers.
pub trait ActivationRuntimeHooks: Send + Sync {
    /// Refuses new work with `DrainingForUpdate`.
    fn close_admission(&self) -> HookFuture<'_, ()>;
    /// Drains or hibernates per `mode` within `grace` and returns every agent to resume, with host channel details.
    fn drain(
        &self,
        mode: v1::UpdateDrainMode,
        grace: Duration,
    ) -> HookFuture<'_, Vec<ResumeHandoffEntry>>;
    /// Records the resume list and its intents (`storage::put_update_resume_entries`) while the Store is live.
    fn record_resume_list<'a>(
        &'a self,
        update_id: &'a str,
        entries: &'a [ResumeHandoffEntry],
    ) -> HookFuture<'a, ()>;
    /// Stops background writers and mesh workers and releases the Store and `akortd.lock`.
    fn release_runtime(&self) -> HookFuture<'_, ()>;
    /// After commit: hands the state directory to the candidate (spawn it, or exit for a supervisor restart).
    fn launch_committed_candidate<'a>(
        &'a self,
        binary: &'a Path,
        state_dir: &'a Path,
    ) -> HookFuture<'a, ()>;
    /// After a pre-commit rollback: restart or reopen the predecessor, which then resumes agents from the handoff.
    fn resume_after_rollback(&self, runtime_released: bool) -> HookFuture<'_, ()>;

    fn current_binary_path(&self) -> Result<PathBuf, DaemonError> {
        Ok(std::env::current_exe()?)
    }

    /// Runs the candidate's write-free preflight (migrate, load, health check) and fails unless it exits cleanly.
    fn run_candidate_preflight<'a>(
        &'a self,
        candidate: &'a Path,
        state_dir: &'a Path,
        update_id: &'a str,
    ) -> HookFuture<'a, ()> {
        Box::pin(spawn_candidate_preflight(candidate, state_dir, update_id))
    }

    fn terminate_candidate(&self) -> HookFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn fault(&self, _point: ActivationFaultPoint) -> FaultAction {
        FaultAction::Continue
    }

    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// How a booting daemon with an open Store finishes a forward recovery or a post-rollback resume.
pub trait BootRecoveryHooks: Send + Sync {
    /// `storage::import_update_resume_handoff` in one host tx; returns the agents still pending.
    fn import_handoff<'a>(
        &'a self,
        handoff: &'a UpdateResumeHandoff,
        activation_committed_at_ms: i64,
    ) -> HookFuture<'a, usize>;
    /// `storage::list_pending_update_resume_agents`.
    fn pending_resumes<'a>(&'a self, update_id: &'a str)
    -> HookFuture<'a, Vec<ResumeHandoffEntry>>;
    /// Resumes one agent's runtime.
    fn resume_agent<'a>(&'a self, entry: &'a ResumeHandoffEntry) -> HookFuture<'a, ()>;
    /// `storage::complete_update_agent_resume` in one host tx.
    fn mark_resumed_in_store<'a>(
        &'a self,
        update_id: &'a str,
        agent_id: &'a str,
    ) -> HookFuture<'a, ()>;
    /// `control::record_daemon_activation_outcome` in one host tx.
    fn record_outcome<'a>(
        &'a self,
        update_id: &'a str,
        outcome: DaemonActivationOutcome,
        error: Option<&'a str>,
    ) -> HookFuture<'a, ()>;

    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// Spawns `candidate --update-preflight --state-dir <dir> --preflight-update-id <id>` and requires a zero exit in time.
pub async fn spawn_candidate_preflight(
    candidate: &Path,
    state_dir: &Path,
    update_id: &str,
) -> Result<(), DaemonError> {
    let mut child = tokio::process::Command::new(candidate)
        .arg(CANDIDATE_PREFLIGHT_ARG)
        .arg("--state-dir")
        .arg(state_dir)
        .arg(PREFLIGHT_UPDATE_ID_ARG)
        .arg(update_id)
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    // Held until the preflight exits: if this supervisor dies the kernel closes it and the orphan sees EOF.
    let _supervisor_pipe = child.stdin.take();
    if let Some(pid) = child.id() {
        record_preflight_pid(state_dir, update_id, pid)?;
    }
    let status = match tokio::time::timeout(CANDIDATE_PREFLIGHT_TIMEOUT, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            let _ = child.kill().await;
            return Err(DaemonError::Invalid("candidate preflight timed out".into()));
        }
    };
    if !status.success() {
        return Err(DaemonError::Invalid(format!(
            "candidate preflight exited with {status}"
        )));
    }
    Ok(())
}

type HookRegistry = Mutex<HashMap<PathBuf, Arc<dyn ActivationRuntimeHooks>>>;

#[doc(hidden)]
pub fn hook_registry() -> &'static HookRegistry {
    static REGISTRY: OnceLock<HookRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

#[doc(hidden)]
pub fn registry_key(state_dir: &Path) -> PathBuf {
    std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf())
}

/// Removes the activation runtime installed for one state directory on drop.
pub struct ActivationRuntimeGuard {
    key: PathBuf,
}

impl Drop for ActivationRuntimeGuard {
    fn drop(&mut self) {
        hook_registry().lock().remove(&self.key);
    }
}

/// Installs the runtime hooks `begin_daemon_activation` uses for `state_dir` until the guard drops.
pub fn install_activation_runtime(
    state_dir: &Path,
    hooks: Arc<dyn ActivationRuntimeHooks>,
) -> ActivationRuntimeGuard {
    let key = registry_key(state_dir);
    hook_registry().lock().insert(key.clone(), hooks);
    ActivationRuntimeGuard { key }
}

enum StepError {
    Failed(DaemonError),
    Crashed(ActivationFaultPoint),
}

impl From<DaemonError> for StepError {
    fn from(error: DaemonError) -> Self {
        Self::Failed(error)
    }
}

fn checkpoint(
    hooks: &dyn ActivationRuntimeHooks,
    point: ActivationFaultPoint,
) -> Result<(), StepError> {
    match hooks.fault(point) {
        FaultAction::Continue => Ok(()),
        FaultAction::Fail(reason) => Err(StepError::Failed(DaemonError::Invalid(format!(
            "injected activation fault at {point:?}: {reason}"
        )))),
        FaultAction::Crash => Err(StepError::Crashed(point)),
    }
}

fn prev_binary_path(current: &Path) -> Result<PathBuf, DaemonError> {
    let name = current
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| DaemonError::Invalid("daemon binary path has no file name".into()))?;
    Ok(current.with_file_name(format!("{name}.prev")))
}

/// Drives a whole activation; any pre-commit failure rolls back before returning its error.
pub async fn run_activation(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
) -> Result<(), DaemonError> {
    if plan.update_id.is_empty() {
        return Err(DaemonError::Invalid(
            "activation plan has no update_id".into(),
        ));
    }
    let current = hooks.current_binary_path()?;
    let initial = UpdateLockState {
        schema_version: UPDATE_LOCK_SCHEMA_VERSION,
        update_id: plan.update_id.clone(),
        from_version: plan.from_version.clone(),
        to_version: plan.version.clone(),
        pid: std::process::id(),
        started_at_ms: hooks.now_ms(),
        activation_committed: false,
        phase: UpdateLockPhase::Draining,
        preflight_pid: None,
        pre_update_db_path: plan.state_dir.join(PRE_UPDATE_DB_FILE),
        pre_update_db_sha256: None,
        pre_update_schema_version: None,
        prev_binary_path: prev_binary_path(&current)?,
        current_binary_path: current,
        candidate_binary_path: plan.artifact_path.clone(),
        binary_swapped: false,
        prev_binary_sha256: None,
        db_restored: false,
        binary_restored: false,
        handoff_path: plan.state_dir.join(UPDATE_RESUME_HANDOFF_FILE),
        handoff_sha256: None,
        last_error: None,
    };
    let mut guard = acquire_update_lock(&plan.state_dir, initial)?;
    let mut released = false;
    match activation_steps(plan, hooks, &mut guard, &mut released).await {
        Ok(()) => {
            let binary = guard.state.current_binary_path.clone();
            drop(guard);
            hooks
                .launch_committed_candidate(&binary, &plan.state_dir)
                .await
        }
        Err(StepError::Crashed(point)) => {
            drop(guard);
            Err(DaemonError::Invalid(format!(
                "activation stopped as if crashed at {point:?}"
            )))
        }
        Err(StepError::Failed(error)) if guard.state.activation_committed => {
            let _ = guard.update(|state| state.last_error = Some(error.to_string()));
            Err(error)
        }
        Err(StepError::Failed(error)) => {
            if let Err(rollback) =
                rollback_failed_activation(guard, hooks, &error.to_string()).await
            {
                return Err(DaemonError::Invalid(format!(
                    "activation failed ({error}) and its rollback failed: {rollback}"
                )));
            }
            hooks.resume_after_rollback(released).await?;
            Err(error)
        }
    }
}

async fn activation_steps(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
    guard: &mut UpdateLockGuard,
    released: &mut bool,
) -> Result<(), StepError> {
    checkpoint(hooks, ActivationFaultPoint::BeforeDrain)?;
    let entries = prepare_drain(plan, hooks, guard).await?;
    checkpoint(hooks, ActivationFaultPoint::AfterDrain)?;
    hooks.record_resume_list(&plan.update_id, &entries).await?;
    hooks.release_runtime().await?;
    *released = true;
    checkpoint(hooks, ActivationFaultPoint::AfterRelease)?;
    snapshot_database(plan, guard).await?;
    checkpoint(hooks, ActivationFaultPoint::AfterSnapshot)?;
    swap_candidate_binary(plan, guard)?;
    checkpoint(hooks, ActivationFaultPoint::AfterSwap)?;
    run_candidate_preflight_barrier(plan, hooks, guard).await?;
    checkpoint(hooks, ActivationFaultPoint::AfterPreflight)?;
    commit_activation_point(plan, hooks, guard)?;
    checkpoint(hooks, ActivationFaultPoint::AfterCommit)?;
    Ok(())
}

/// Closes admission, drains within the grace period and writes the handoff before anything is fenced.
pub async fn prepare_drain(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
    guard: &mut UpdateLockGuard,
) -> Result<Vec<ResumeHandoffEntry>, DaemonError> {
    let environment_id = database_environment_id(&plan.state_dir)?.ok_or_else(|| {
        DaemonError::Invalid("the state database has no environment identity".into())
    })?;
    hooks.close_admission().await?;
    let grace = Duration::from_secs(u64::from(plan.drain_grace_secs));
    let entries = tokio::time::timeout(grace + DRAIN_SLACK, hooks.drain(plan.drain_mode, grace))
        .await
        .map_err(|_| DaemonError::Invalid("drain overran its grace period".into()))??;
    let handoff =
        UpdateResumeHandoff::new(&plan.update_id, &environment_id, entries, hooks.now_ms())?;
    let digest = write_resume_handoff(&plan.state_dir, &handoff)?;
    guard.update(|state| state.handoff_sha256 = Some(digest))?;
    Ok(handoff.entries)
}

/// Checkpoints the released database into `akortd.sqlite3.pre-update` and binds the handoff to its digest.
pub async fn snapshot_database(
    plan: &ActivationPlan,
    guard: &mut UpdateLockGuard,
) -> Result<(), DaemonError> {
    let db = plan.state_dir.join(DATABASE_FILE);
    let dest = guard.state.pre_update_db_path.clone();
    let schema = storage::schema_version(&db)?;
    let digest =
        tokio::task::spawn_blocking(move || storage::checkpoint_and_snapshot_db(&db, &dest))
            .await
            .map_err(|error| DaemonError::Invalid(format!("snapshot task failed: {error}")))??;
    let mut handoff = read_resume_handoff(&plan.state_dir)?.ok_or_else(|| {
        DaemonError::Invalid("resume handoff vanished before the snapshot".into())
    })?;
    handoff.bind_snapshot(&digest)?;
    let handoff_digest = write_resume_handoff(&plan.state_dir, &handoff)?;
    guard.update(|state| {
        state.pre_update_db_sha256 = Some(digest);
        state.pre_update_schema_version = Some(schema);
        state.handoff_sha256 = Some(handoff_digest);
    })
}

/// Extracts the verified release binary, keeps a digest-checked `<name>.prev`, then installs the candidate.
pub fn swap_candidate_binary(
    plan: &ActivationPlan,
    guard: &mut UpdateLockGuard,
) -> Result<(), DaemonError> {
    let current = guard.state.current_binary_path.clone();
    let prev = guard.state.prev_binary_path.clone();
    let dir = current
        .parent()
        .ok_or_else(|| DaemonError::Invalid("daemon binary has no parent directory".into()))?
        .to_path_buf();
    let nonce = uuid::Uuid::now_v7();
    let verified = dir.join(format!(".akortd.artifact.{nonce}"));
    let incoming = dir.join(format!(".akortd.candidate.{nonce}"));
    // Extracting from a private, digest-checked copy closes the window to swap the staged artifact.
    let extracted = (|| -> Result<(), DaemonError> {
        std::fs::copy(&plan.artifact_path, &verified)?;
        if storage::sha256_file_hex(&verified)? != plan.staged_sha256 {
            return Err(DaemonError::QuarantineRejected(
                "staged artifact no longer matches its signed digest".into(),
            ));
        }
        extract_daemon_binary(&verified, &incoming)
    })();
    let _ = std::fs::remove_file(&verified);
    if let Err(error) = extracted {
        let _ = std::fs::remove_file(&incoming);
        return Err(error);
    }
    let installed = (|| -> Result<(), DaemonError> {
        let prev_sha = storage::sha256_file_hex(&current)?;
        copy_file_durably(&current, &prev)?;
        if storage::sha256_file_hex(&prev)? != prev_sha {
            return Err(DaemonError::Invalid(format!(
                "{} does not match the running binary it preserves",
                prev.display()
            )));
        }
        guard.update(|state| {
            state.prev_binary_sha256 = Some(prev_sha);
            state.binary_swapped = true;
        })?;
        replace_file_durably(&incoming, &current)
    })();
    if installed.is_err() {
        let _ = std::fs::remove_file(&incoming);
    }
    installed
}

/// Runs the candidate's write-free preflight under the lock's `Preflight` phase and requires a schema no older than before.
pub async fn run_candidate_preflight_barrier(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
    guard: &mut UpdateLockGuard,
) -> Result<(), DaemonError> {
    guard.update(|state| {
        state.phase = UpdateLockPhase::Preflight;
        state.preflight_pid = None;
    })?;
    let candidate = guard.state.current_binary_path.clone();
    let ran = hooks
        .run_candidate_preflight(&candidate, &plan.state_dir, &plan.update_id)
        .await;
    guard.refresh()?;
    guard.update(|state| {
        state.phase = UpdateLockPhase::Draining;
        state.preflight_pid = None;
    })?;
    ran?;
    let after = storage::schema_version(&plan.state_dir.join(DATABASE_FILE))?;
    if guard
        .state
        .pre_update_schema_version
        .is_some_and(|before| after < before)
    {
        return Err(DaemonError::Invalid(format!(
            "candidate preflight left schema {after}, older than the predecessor's"
        )));
    }
    Ok(())
}

/// The one commit point: the database records the activation, then the lock flips to forward-only.
pub fn commit_activation_point(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
    guard: &mut UpdateLockGuard,
) -> Result<(), DaemonError> {
    let conn = open_raw(&plan.state_dir.join(DATABASE_FILE))?;
    storage::ensure_update_activation_committed(&conn, &plan.update_id, hooks.now_ms())?;
    drop(conn);
    guard.update(|state| {
        state.activation_committed = true;
        state.phase = UpdateLockPhase::Committed;
    })
}

/// Pre-commit rollback: stops the candidate, restores the database and binary, keeps the handoff and clears the lock.
pub async fn rollback_failed_activation(
    mut guard: UpdateLockGuard,
    hooks: &dyn ActivationRuntimeHooks,
    reason: &str,
) -> Result<(), DaemonError> {
    if guard.state.activation_committed {
        return Err(DaemonError::Invalid(
            "a committed activation only recovers forward".into(),
        ));
    }
    guard.update(|state| state.last_error = Some(reason.to_owned()))?;
    hooks.terminate_candidate().await?;
    restore_pre_update_files(&mut guard)?;
    let state_dir = guard.state_dir.clone();
    record_rolled_back(&state_dir, &guard.state.update_id, reason, true)?;
    guard.clear()
}

/// Restores the database and then the binary, persisting each step so a crash at any point resumes where it stopped.
fn restore_pre_update_files(guard: &mut UpdateLockGuard) -> Result<(), DaemonError> {
    let state_dir = guard.state_dir.clone();
    if !guard.state.db_restored {
        restore_database(&state_dir, &guard.state)?;
        guard.update(|state| state.db_restored = true)?;
    }
    remove_if_exists(&guard.state.pre_update_db_path)?;
    fsync_dir(&state_dir)?;
    if !guard.state.binary_swapped {
        return Ok(());
    }
    if !guard.state.binary_restored {
        restore_binary(&guard.state)?;
        guard.update(|state| state.binary_restored = true)?;
    }
    let prev = guard.state.prev_binary_path.clone();
    remove_if_exists(&prev)?;
    if let Some(dir) = prev.parent() {
        fsync_dir(dir)?;
    }
    Ok(())
}

/// Copies the verified snapshot over the candidate's database, keeping the snapshot until the lock records it.
fn restore_database(state_dir: &Path, state: &UpdateLockState) -> Result<(), DaemonError> {
    let Some(expected) = state.pre_update_db_sha256.as_deref() else {
        return Ok(());
    };
    let pre = &state.pre_update_db_path;
    if !pre.exists() {
        return Err(DaemonError::QuarantineRejected(
            "akortd.sqlite3.pre-update is missing before the database was restored".into(),
        ));
    }
    if storage::sha256_file_hex(pre)? != expected {
        return Err(DaemonError::QuarantineRejected(
            "akortd.sqlite3.pre-update does not match its recorded digest".into(),
        ));
    }
    for sidecar in ["-wal", "-shm"] {
        remove_if_exists(&state_dir.join(format!("{DATABASE_FILE}{sidecar}")))?;
    }
    copy_file_durably(pre, &state_dir.join(DATABASE_FILE))
}

/// Puts back the predecessor binary, but only the exact one the swap recorded.
fn restore_binary(state: &UpdateLockState) -> Result<(), DaemonError> {
    let expected = state.prev_binary_sha256.as_deref().ok_or_else(|| {
        DaemonError::QuarantineRejected(
            "the swapped binary has no recorded predecessor digest".into(),
        )
    })?;
    let prev = &state.prev_binary_path;
    let actual = match storage::sha256_file_hex(prev) {
        Ok(actual) => actual,
        Err(DaemonError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(DaemonError::QuarantineRejected(format!(
                "{} is missing before the binary was restored",
                prev.display()
            )));
        }
        Err(error) => return Err(error),
    };
    if actual != expected {
        return Err(DaemonError::QuarantineRejected(format!(
            "{} is not the predecessor this update preserved",
            prev.display()
        )));
    }
    copy_file_durably(prev, &state.current_binary_path)
}

/// Marks the update rolled back in the restored database and retires its resume intents there; replays are no-ops.
/// False when the state does not decode for a binary other than the restored one, which must then settle it itself.
fn record_rolled_back(
    state_dir: &Path,
    update_id: &str,
    reason: &str,
    is_restored_version: bool,
) -> Result<bool, DaemonError> {
    let db = state_dir.join(DATABASE_FILE);
    if !db.exists() {
        return Ok(true);
    }
    let conn = open_raw(&db)?;
    let defect = control::saved_state_defect(&conn)?;
    if let Some(defect) = &defect
        && !is_restored_version
    {
        tracing::warn!(
            update_id,
            reason,
            defect,
            "the saved updater state does not decode here; the restored binary records the rollback"
        );
        return Ok(false);
    }
    storage::abandon_update_resume_intents(&conn, update_id)?;
    // The files are already restored, so a state its own version cannot decode must not keep the lock.
    if let Some(defect) = defect {
        tracing::error!(
            update_id,
            reason,
            defect,
            "rolled back, but the saved updater state does not decode and was left unchanged"
        );
        return Ok(true);
    }
    control::record_daemon_activation_outcome(
        &conn,
        update_id,
        DaemonActivationOutcome::RolledBack,
        Some(reason),
    )?;
    Ok(true)
}

/// What a booting daemon must do next after [`recover_interrupted_update_on_boot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootRecovery {
    NormalBoot,
    /// Files are restored; relaunch `state.current_binary_path` when this process is not the restored version.
    /// The lock is cleared unless that version still has to record the rollback on its own boot.
    RolledBack {
        state: UpdateLockState,
        relaunch_required: bool,
    },
    /// The candidate database is kept; call [`recover_forward_after_commit`] once the Store is open.
    ForwardPending(UpdateLockState),
}

/// Settles an interrupted activation before the Store opens: rolls back pre-commit, or prepares forward recovery.
pub fn recover_interrupted_update_on_boot(
    state_dir: &Path,
    running_version: &str,
) -> Result<BootRecovery, DaemonError> {
    match check_update_lock_for_launch(state_dir)? {
        UpdateLaunchAction::NormalBoot => Ok(BootRecovery::NormalBoot),
        UpdateLaunchAction::RecoverRollback(_) => {
            let Some(mut guard) = reclaim_update_lock(state_dir)? else {
                return Ok(BootRecovery::NormalBoot);
            };
            if guard.state.activation_committed {
                return Ok(BootRecovery::ForwardPending(guard.state.clone()));
            }
            // Fences any orphaned preflight before waiting for it to release `akortd.lock`.
            guard.update(|state| {
                state.phase = UpdateLockPhase::RecoveringRollback;
                state.preflight_pid = None;
            })?;
            let state_lock = acquire_daemon_state_lock(state_dir)?;
            let already_restored = guard.state.db_restored
                && (guard.state.binary_restored || !guard.state.binary_swapped);
            restore_pre_update_files(&mut guard)?;
            let relaunch_required = running_version != guard.state.from_version;
            let reason = guard
                .state
                .last_error
                .clone()
                .unwrap_or_else(|| "activation interrupted before commit".into());
            let settled = record_rolled_back(
                state_dir,
                &guard.state.update_id,
                &reason,
                !relaunch_required,
            )?;
            let state = guard.state.clone();
            if settled {
                guard.clear()?;
            } else if already_restored {
                // A second handover means the restored binary is not that version: relaunching would loop.
                return Err(DaemonError::Invalid(format!(
                    "update {} was rolled back, but its saved state does not decode for akortd {running_version}; start akortd {} to record the rollback",
                    state.update_id, state.from_version
                )));
            }
            drop(state_lock);
            Ok(BootRecovery::RolledBack {
                relaunch_required,
                state,
            })
        }
        UpdateLaunchAction::RecoverForward(state) => {
            remove_if_exists(&state.pre_update_db_path)?;
            fsync_dir(state_dir)?;
            Ok(BootRecovery::ForwardPending(state))
        }
    }
}

/// Takes `akortd.lock`, waiting a bounded time for an orphaned preflight that still holds it to exit.
#[doc(hidden)]
pub fn acquire_daemon_state_lock(state_dir: &Path) -> Result<HeldFileLock, DaemonError> {
    let mut file =
        crate::ipc::open_private_lock_file(state_dir, akort_daemon_kernel::ipc::LOCK_FILE)?;
    let deadline = std::time::Instant::now() + RECOVERY_STATE_LOCK_WAIT;
    let mut backoff = Duration::from_millis(5);
    loop {
        file = match HeldFileLock::try_exclusive(file)? {
            Ok(lock) => return Ok(lock),
            Err(busy) => busy,
        };
        if std::time::Instant::now() >= deadline {
            return Err(DaemonError::Invalid(format!(
                "{} is still held; an update preflight or daemon is using the state directory",
                akort_daemon_kernel::ipc::LOCK_FILE
            )));
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_millis(250));
    }
}

/// Post-commit recovery with the Store open: import the handoff, resume each pending agent once, clear lock and handoff.
pub async fn recover_forward_after_commit(
    state_dir: &Path,
    state: &UpdateLockState,
    hooks: &dyn BootRecoveryHooks,
) -> Result<usize, DaemonError> {
    if !state.activation_committed {
        return Err(DaemonError::Invalid(
            "forward recovery needs a committed activation".into(),
        ));
    }
    let update_id = state.update_id.as_str();
    remove_if_exists(&state.pre_update_db_path)?;
    if let Some(handoff) = read_resume_handoff(state_dir)?
        && handoff.update_id == update_id
    {
        verify_handoff_binding(state_dir, &handoff, state.pre_update_db_sha256.as_deref())?;
        let committed_at_ms =
            committed_at_ms(state_dir, update_id)?.unwrap_or_else(|| hooks.now_ms());
        hooks.import_handoff(&handoff, committed_at_ms).await?;
    }
    let pending = hooks.pending_resumes(update_id).await?;
    let pending_ids: HashSet<&str> = pending
        .iter()
        .map(|entry| entry.agent_id.as_str())
        .collect();
    reconcile_handoff_with_store(
        state_dir,
        update_id,
        |agent_id| !pending_ids.contains(agent_id),
        hooks.now_ms(),
    )?;
    let mut resumed = 0;
    for entry in &pending {
        hooks.resume_agent(entry).await?;
        hooks
            .mark_resumed_in_store(update_id, &entry.agent_id)
            .await?;
        mark_handoff_agent_resumed(state_dir, update_id, &entry.agent_id, hooks.now_ms())?;
        resumed += 1;
    }
    hooks
        .record_outcome(update_id, DaemonActivationOutcome::Completed, None)
        .await?;
    if !remove_resume_handoff_if_complete(state_dir, update_id)? {
        return Err(DaemonError::Invalid(format!(
            "update {update_id} still has unresumed agents in its handoff"
        )));
    }
    match reclaim_update_lock(state_dir)? {
        Some(guard) if guard.state.update_id == update_id => guard.clear()?,
        _ => {}
    }
    Ok(resumed)
}

fn committed_at_ms(state_dir: &Path, update_id: &str) -> Result<Option<i64>, DaemonError> {
    let conn = open_read_only(&state_dir.join(DATABASE_FILE))?;
    Ok(storage::get_update_activation(&conn, update_id)?
        .and_then(|activation| activation.activation_committed_at_ms))
}

/// After a rollback, resumes every agent the handoff still lists once and removes it.
///
/// The store imports the handoff first and supplies the resumes it already recorded.
pub async fn resume_pending_handoff_after_rollback(
    state_dir: &Path,
    hooks: &dyn BootRecoveryHooks,
) -> Result<usize, DaemonError> {
    if read_update_lock_state(state_dir)?.is_some() {
        return Err(DaemonError::Invalid(
            "an interrupted update must be recovered before resuming its handoff".into(),
        ));
    }
    let Some(handoff) = read_resume_handoff(state_dir)? else {
        return Ok(0);
    };
    verify_handoff_binding(state_dir, &handoff, None)?;
    let update_id = handoff.update_id.clone();
    hooks.import_handoff(&handoff, hooks.now_ms()).await?;
    let in_store = {
        let conn = open_read_only(&state_dir.join(DATABASE_FILE))?;
        storage::resumed_update_agents(&conn, &update_id)?
    };
    reconcile_handoff_with_store(
        state_dir,
        &update_id,
        |agent_id| in_store.contains(agent_id),
        hooks.now_ms(),
    )?;
    let pending: Vec<ResumeHandoffEntry> = read_resume_handoff(state_dir)?
        .filter(|current| current.update_id == update_id)
        .map(|current| current.pending().cloned().collect())
        .unwrap_or_default();
    let mut resumed = 0;
    for entry in &pending {
        hooks.resume_agent(entry).await?;
        hooks
            .mark_resumed_in_store(&update_id, &entry.agent_id)
            .await?;
        mark_handoff_agent_resumed(state_dir, &update_id, &entry.agent_id, hooks.now_ms())?;
        resumed += 1;
    }
    remove_resume_handoff_if_complete(state_dir, &update_id)?;
    Ok(resumed)
}

fn open_raw(db: &Path) -> Result<Connection, DaemonError> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

fn open_read_only(db: &Path) -> Result<Connection, DaemonError> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

fn database_environment_id(state_dir: &Path) -> Result<Option<String>, DaemonError> {
    storage::environment_id_of(&open_read_only(&state_dir.join(DATABASE_FILE))?)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, DaemonError> {
    match read_file_bounded_nofollow_sync(path, MAX_STATE_FILE_BYTES) {
        Ok(raw) => Ok(Some(raw)),
        Err(DaemonError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn remove_if_exists(path: &Path) -> Result<(), DaemonError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Copies `src` to a synced temp beside `dest` and renames it into place durably.
fn copy_file_durably(src: &Path, dest: &Path) -> Result<(), DaemonError> {
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| DaemonError::Invalid(format!("{} has no file name", dest.display())))?;
    let tmp = dest.with_file_name(format!(".{name}.tmp.{}", uuid::Uuid::now_v7()));
    let copied = (|| -> Result<(), DaemonError> {
        std::fs::copy(src, &tmp)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)?
            .sync_all()?;
        replace_file_durably(&tmp, dest)
    })();
    if copied.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    copied
}

/// Renames `tmp` onto `dest` and syncs the directory; Windows first moves a (possibly running) `dest` aside.
fn replace_file_durably(tmp: &Path, dest: &Path) -> Result<(), DaemonError> {
    #[cfg(windows)]
    if dest.exists() {
        let name = dest
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("akortd");
        let aside = dest.with_file_name(format!(".{name}.old.{}", uuid::Uuid::now_v7()));
        std::fs::rename(dest, &aside)?;
        let _ = std::fs::remove_file(&aside);
    }
    std::fs::rename(tmp, dest)?;
    match dest.parent() {
        Some(dir) => fsync_dir(dir),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactKind {
    TarGz,
    Zip,
    Executable,
}

fn classify_artifact(magic: &[u8]) -> Option<ArtifactKind> {
    if magic.starts_with(&[0x1f, 0x8b]) {
        return Some(ArtifactKind::TarGz);
    }
    if magic.starts_with(&[0x50, 0x4b, 0x03, 0x04]) {
        return Some(ArtifactKind::Zip);
    }
    const NATIVE: [&[u8]; 9] = [
        b"\x7fELF",
        &[0xfe, 0xed, 0xfa, 0xce],
        &[0xfe, 0xed, 0xfa, 0xcf],
        &[0xce, 0xfa, 0xed, 0xfe],
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xca, 0xfe, 0xba, 0xbe],
        &[0xbe, 0xba, 0xfe, 0xca],
        b"MZ",
        b"#!",
    ];
    NATIVE
        .iter()
        .any(|native| magic.starts_with(native))
        .then_some(ArtifactKind::Executable)
}

fn read_magic(path: &Path) -> Result<Vec<u8>, DaemonError> {
    let mut magic = Vec::with_capacity(4);
    std::fs::File::open(path)?.take(4).read_to_end(&mut magic)?;
    Ok(magic)
}

fn reject(reason: impl Into<String>) -> DaemonError {
    DaemonError::QuarantineRejected(reason.into())
}

/// Writes the one daemon binary of a release archive (or a bare native executable) to a fresh private `dest`.
///
/// Fails closed on anything else: no archive is ever installed as the binary, and only one safe regular member is read.
pub fn extract_daemon_binary(artifact: &Path, dest: &Path) -> Result<(), DaemonError> {
    let written = (|| -> Result<(), DaemonError> {
        let mut out = create_private_new(dest)?;
        match classify_artifact(&read_magic(artifact)?) {
            Some(ArtifactKind::TarGz) => extract_from_tar_gz(artifact, &mut out)?,
            Some(ArtifactKind::Zip) => extract_from_zip(artifact, &mut out)?,
            Some(ArtifactKind::Executable) => {
                let mut sink = BoundedSink::new(&mut out, MAX_DAEMON_BINARY_BYTES);
                std::io::copy(&mut std::fs::File::open(artifact)?, &mut sink)?;
            }
            None => {
                return Err(reject(
                    "staged artifact is neither a release archive nor a native executable",
                ));
            }
        }
        drop(out);
        finish_extracted_binary(dest)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    written
}

fn create_private_new(path: &Path) -> Result<std::fs::File, DaemonError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    Ok(opts.open(path)?)
}

fn finish_extracted_binary(path: &Path) -> Result<(), DaemonError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    if file.metadata()?.len() == 0 {
        return Err(reject("the extracted daemon binary is empty"));
    }
    if classify_artifact(&read_magic(path)?) != Some(ArtifactKind::Executable) {
        return Err(reject(
            "the extracted daemon binary is not a native executable",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    file.sync_all()?;
    Ok(())
}

/// A writer that fails once more than `limit` bytes arrive and tracks their CRC-32.
struct BoundedSink<'a> {
    out: &'a mut std::fs::File,
    limit: u64,
    written: u64,
    crc: u32,
}

impl<'a> BoundedSink<'a> {
    fn new(out: &'a mut std::fs::File, limit: u64) -> Self {
        Self {
            out,
            limit,
            written: 0,
            crc: 0,
        }
    }
}

impl Write for BoundedSink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written + buf.len() as u64 > self.limit {
            return Err(std::io::Error::other(
                "the daemon binary exceeds its size bound",
            ));
        }
        let n = self.out.write(buf)?;
        self.crc = crc32_update(self.crc, &buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = crc32_table();

fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut c = !crc;
    for byte in bytes {
        c = CRC32_TABLE[((c ^ u32::from(*byte)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Validates an archive member path and returns its basename; absolute, drive, `..`, empty or odd components fail closed.
fn safe_member_basename(name: &str) -> Result<&str, DaemonError> {
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    let unsafe_path = trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains('\0')
        || trimmed
            .split('/')
            .any(|part| part.is_empty() || part == "..");
    if unsafe_path {
        return Err(reject(format!("archive member path {name:?} is unsafe")));
    }
    Ok(trimmed.rsplit('/').next().unwrap_or(trimmed))
}

/// Streams `gzip -dc` into an in-process tar reader that copies only the daemon member.
fn extract_from_tar_gz(artifact: &Path, out: &mut std::fs::File) -> Result<(), DaemonError> {
    let mut child = std::process::Command::new("gzip")
        .arg("-dc")
        .arg("--")
        .arg(artifact)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| {
            reject(format!(
                "cannot run gzip to read the release archive: {error}"
            ))
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| reject("gzip produced no output stream"))?;
    let parsed = copy_tar_member(
        std::io::BufReader::new(stdout).take(MAX_DECOMPRESSED_ARCHIVE_BYTES),
        out,
    );
    if parsed.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    parsed?;
    if !status.success() {
        return Err(reject(format!(
            "gzip could not decompress the release archive ({status})"
        )));
    }
    Ok(())
}

fn read_tar_block(tar: &mut impl Read, block: &mut [u8; 512]) -> Result<bool, DaemonError> {
    let mut filled = 0;
    while filled < block.len() {
        let n = tar.read(&mut block[filled..])?;
        if n == 0 {
            return if filled == 0 {
                Ok(false)
            } else {
                Err(reject("the release archive ends inside a tar header"))
            };
        }
        filled += n;
    }
    Ok(true)
}

fn tar_padding(size: u64) -> u64 {
    (512 - size % 512) % 512
}

fn skip_tar_bytes(tar: &mut impl Read, count: u64) -> Result<(), DaemonError> {
    let skipped = std::io::copy(&mut tar.take(count), &mut std::io::sink())?;
    if skipped != count {
        return Err(reject("the release archive is truncated"));
    }
    Ok(())
}

fn read_tar_text(tar: &mut impl Read, size: u64) -> Result<Vec<u8>, DaemonError> {
    if size > MAX_ARCHIVE_TEXT_BYTES {
        return Err(reject("a tar metadata record exceeds its size bound"));
    }
    let mut text = Vec::new();
    tar.take(size).read_to_end(&mut text)?;
    if text.len() as u64 != size {
        return Err(reject("the release archive is truncated"));
    }
    skip_tar_bytes(tar, tar_padding(size))?;
    Ok(text)
}

fn parse_tar_number(field: &[u8]) -> Result<u64, DaemonError> {
    if field.first().is_some_and(|byte| byte & 0x80 != 0) {
        let mut value: u64 = u64::from(field[0] & 0x7f);
        for byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|value| value.checked_add(u64::from(*byte)))
                .ok_or_else(|| reject("a tar size field overflows"))?;
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field)
        .map_err(|_| reject("a tar numeric field is not ASCII"))?
        .trim_matches(|c: char| c == '\0' || c == ' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| reject("a tar numeric field is not octal"))
}

fn verify_tar_checksum(block: &[u8; 512]) -> Result<(), DaemonError> {
    let recorded = parse_tar_number(&block[148..156])?;
    let unsigned: u64 = block
        .iter()
        .enumerate()
        .map(|(i, byte)| u64::from(if (148..156).contains(&i) { b' ' } else { *byte }))
        .sum();
    let signed: i64 = block
        .iter()
        .enumerate()
        .map(|(i, byte)| {
            i64::from(if (148..156).contains(&i) {
                b' ' as i8
            } else {
                *byte as i8
            })
        })
        .sum();
    if recorded != unsigned && i64::try_from(recorded).ok() != Some(signed) {
        return Err(reject("a tar header fails its checksum"));
    }
    Ok(())
}

fn tar_field_text(field: &[u8]) -> Result<String, DaemonError> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| reject("a tar member name is not UTF-8"))
}

fn ustar_name(block: &[u8; 512]) -> Result<String, DaemonError> {
    let name = tar_field_text(&block[0..100])?;
    if &block[257..262] == b"ustar" {
        let prefix = tar_field_text(&block[345..500])?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name)
}

fn pax_path(records: &[u8]) -> Result<Option<String>, DaemonError> {
    let mut rest = records;
    let mut path = None;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or_else(|| reject("a pax record has no length"))?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|text| text.parse().ok())
            .filter(|len| *len > space + 1 && *len <= rest.len())
            .ok_or_else(|| reject("a pax record length is invalid"))?;
        let record = &rest[space + 1..len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(value) = record.strip_prefix(b"path=") {
            path = Some(
                String::from_utf8(value.to_vec()).map_err(|_| reject("a pax path is not UTF-8"))?,
            );
        }
        rest = &rest[len..];
    }
    Ok(path)
}

/// Walks every tar header, rejecting unsafe paths, and copies the single regular daemon member into `out`.
fn copy_tar_member(mut tar: impl Read, out: &mut std::fs::File) -> Result<(), DaemonError> {
    let mut block = [0u8; 512];
    let mut long_name: Option<String> = None;
    let mut found = false;
    loop {
        if !read_tar_block(&mut tar, &mut block)? {
            return Err(reject("the release archive has no end-of-archive marker"));
        }
        if block.iter().all(|byte| *byte == 0) {
            std::io::copy(&mut tar, &mut std::io::sink())?;
            break;
        }
        verify_tar_checksum(&block)?;
        let size = parse_tar_number(&block[124..136])?;
        let typeflag = block[156];
        match typeflag {
            b'L' => {
                long_name = Some(tar_field_text(&read_tar_text(&mut tar, size)?)?);
                continue;
            }
            b'x' => {
                if let Some(path) = pax_path(&read_tar_text(&mut tar, size)?)? {
                    long_name = Some(path);
                }
                continue;
            }
            b'g' | b'K' => {
                skip_tar_bytes(&mut tar, size + tar_padding(size))?;
                continue;
            }
            _ => {}
        }
        let name = match long_name.take() {
            Some(name) => name,
            None => ustar_name(&block)?,
        };
        if safe_member_basename(&name)? != DAEMON_BINARY_NAME {
            skip_tar_bytes(&mut tar, size + tar_padding(size))?;
            continue;
        }
        if typeflag != b'0' && typeflag != 0 {
            return Err(reject(format!(
                "release archive member {name:?} is not a regular file"
            )));
        }
        if found {
            return Err(reject(format!(
                "the release archive carries more than one {DAEMON_BINARY_NAME}"
            )));
        }
        if size > MAX_DAEMON_BINARY_BYTES {
            return Err(reject("the daemon binary exceeds its size bound"));
        }
        let mut sink = BoundedSink::new(out, MAX_DAEMON_BINARY_BYTES);
        if std::io::copy(&mut (&mut tar).take(size), &mut sink)? != size {
            return Err(reject("the release archive is truncated"));
        }
        skip_tar_bytes(&mut tar, tar_padding(size))?;
        found = true;
    }
    if !found {
        return Err(reject(format!(
            "the release archive has no {DAEMON_BINARY_NAME}"
        )));
    }
    Ok(())
}

fn le16(bytes: &[u8], at: usize) -> u64 {
    u64::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

fn le32(bytes: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
    ]))
}

struct ZipMember {
    name: String,
    method: u64,
    crc32: u32,
    compressed: u64,
    uncompressed: u64,
    local_offset: u64,
}

fn read_exact_at(file: &mut std::fs::File, offset: u64, len: u64) -> Result<Vec<u8>, DaemonError> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(len).read_to_end(&mut buf)?;
    if buf.len() as u64 != len {
        return Err(reject("the release archive is truncated"));
    }
    Ok(buf)
}

/// Reads the central directory and returns the single safe regular daemon member.
fn find_zip_member(file: &mut std::fs::File) -> Result<ZipMember, DaemonError> {
    let len = file.metadata()?.len();
    let tail_len = len.min(22 + 65_535);
    let tail = read_exact_at(file, len - tail_len, tail_len)?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|at| tail[*at..].starts_with(b"PK\x05\x06"))
        .ok_or_else(|| reject("the release zip has no end of central directory"))?;
    let record = &tail[eocd..];
    if eocd + 22 + le16(record, 20) as usize != tail.len() {
        return Err(reject("the release zip has trailing data"));
    }
    let (disk, cd_disk, disk_entries, entries) = (
        le16(record, 4),
        le16(record, 6),
        le16(record, 8),
        le16(record, 10),
    );
    let (cd_size, cd_offset) = (le32(record, 12), le32(record, 16));
    if disk != 0 || cd_disk != 0 || disk_entries != entries {
        return Err(reject("multi-disk release zips are not supported"));
    }
    if entries == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        return Err(reject("zip64 release archives are not supported"));
    }
    if cd_size > MAX_ZIP_CENTRAL_DIRECTORY_BYTES || cd_offset + cd_size > len {
        return Err(reject("the release zip central directory is out of bounds"));
    }
    let cd = read_exact_at(file, cd_offset, cd_size)?;
    let mut at = 0usize;
    let mut found: Option<ZipMember> = None;
    for _ in 0..entries {
        if at + 46 > cd.len() || !cd[at..].starts_with(b"PK\x01\x02") {
            return Err(reject("the release zip central directory is corrupt"));
        }
        let entry = &cd[at..];
        let made_by_host = le16(entry, 4) >> 8;
        let flags = le16(entry, 8);
        let method = le16(entry, 10);
        let name_len = le16(entry, 28) as usize;
        let extra_len = le16(entry, 30) as usize;
        let comment_len = le16(entry, 32) as usize;
        let external = le32(entry, 38);
        let end = 46 + name_len + extra_len + comment_len;
        if at + end > cd.len() {
            return Err(reject("the release zip central directory is corrupt"));
        }
        let name = std::str::from_utf8(&entry[46..46 + name_len])
            .map_err(|_| reject("a release zip member name is not UTF-8"))?
            .to_owned();
        at += end;
        if safe_member_basename(&name)? != DAEMON_BINARY_NAME {
            continue;
        }
        let unix_mode = (made_by_host == 3).then_some((external >> 16) & 0o170_000);
        let is_regular = !name.ends_with('/')
            && unix_mode.is_none_or(|mode| mode == 0 || mode == 0o100_000)
            && external & 0x10 == 0
            && external & 0x400 == 0;
        if !is_regular {
            return Err(reject(format!(
                "release zip member {name:?} is not a regular file"
            )));
        }
        if flags & 1 != 0 || (method != 0 && method != 8) {
            return Err(reject(format!(
                "release zip member {name:?} is encrypted or uses an unsupported method"
            )));
        }
        if found.is_some() {
            return Err(reject(format!(
                "the release zip carries more than one {DAEMON_BINARY_NAME}"
            )));
        }
        let uncompressed = le32(entry, 24);
        if uncompressed > MAX_DAEMON_BINARY_BYTES {
            return Err(reject("the daemon binary exceeds its size bound"));
        }
        found = Some(ZipMember {
            name,
            method,
            crc32: le32(entry, 16) as u32,
            compressed: le32(entry, 20),
            uncompressed,
            local_offset: le32(entry, 42),
        });
    }
    found.ok_or_else(|| reject(format!("the release zip has no {DAEMON_BINARY_NAME}")))
}

/// Copies a stored daemon member directly; inflates a deflated one with the platform unzipper and checks its CRC.
fn extract_from_zip(artifact: &Path, out: &mut std::fs::File) -> Result<(), DaemonError> {
    let mut file = std::fs::File::open(artifact)?;
    let member = find_zip_member(&mut file)?;
    let mut sink = BoundedSink::new(out, member.uncompressed);
    if member.method == 0 {
        let local = read_exact_at(&mut file, member.local_offset, 30)?;
        if !local.starts_with(b"PK\x03\x04") || member.compressed != member.uncompressed {
            return Err(reject("the release zip local header is corrupt"));
        }
        let data = member.local_offset + 30 + le16(&local, 26) + le16(&local, 28);
        let mut source = std::fs::File::open(artifact)?;
        std::io::Seek::seek(&mut source, std::io::SeekFrom::Start(data))?;
        std::io::copy(&mut source.take(member.uncompressed), &mut sink)?;
    } else {
        inflate_zip_member(artifact, &member.name, &mut sink)?;
    }
    if sink.written != member.uncompressed || sink.crc != member.crc32 {
        return Err(reject(
            "the extracted daemon binary does not match its zip size and CRC-32",
        ));
    }
    Ok(())
}

fn inflate_zip_member(
    artifact: &Path,
    member: &str,
    sink: &mut BoundedSink<'_>,
) -> Result<(), DaemonError> {
    // Tools read the member as a pattern, so only plain path characters may reach them.
    let plain = member
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        && !member.split('/').any(|part| part.starts_with('-'));
    if !plain {
        return Err(reject(format!(
            "release zip member {member:?} has characters the unzipper cannot match literally"
        )));
    }
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("tar");
        command.arg("-xOf").arg(artifact).arg(member);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = std::process::Command::new("unzip");
        command.arg("-p").arg(artifact).arg(member);
        command
    };
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| reject(format!("cannot run the unzipper: {error}")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| reject("the unzipper produced no output stream"))?;
    let copied = std::io::copy(&mut stdout, sink);
    if copied.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    copied?;
    if !status.success() {
        return Err(reject(format!(
            "the unzipper could not extract {member:?} ({status})"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("akort-activate-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const ACTIVE_STATE: &str = r#"{"revision":4,"cancel_epoch":0,"policy":{"auto_check":true,"auto_stage":true,"channel":0,"drain_grace_secs":60,"manifest_url":null},"phase":5,"available":null,"staged":null,"progress":null,"last_error":null,"last_checked_at_ms":null,"active_update_id":"upd-1","pending_target":1,"pending_desktop_handoff":null,"pending_daemon_activation":null,"pending_desktop_receipt":null}"#;
    const ENV: &str = "env-activate";
    const OLD_BINARY: &[u8] = b"#!/bin/sh\necho old\n";
    const NEW_BINARY: &[u8] = b"#!/bin/sh\necho new\n";

    struct Fixture {
        _root: TempDir,
        state_dir: PathBuf,
        binary: PathBuf,
        plan: ActivationPlan,
    }

    fn fixture_with_artifact(label: &str, artifact_bytes: &[u8]) -> Fixture {
        let root = TempDir::new(label);
        let state_dir = root.0.join("state");
        crate::ipc::ensure_private_dir(&state_dir).expect("state dir");
        let bin_dir = root.0.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let binary = bin_dir.join(DAEMON_BINARY_NAME);
        std::fs::write(&binary, OLD_BINARY).expect("old binary");
        let artifact = root.0.join("artifact.bin");
        std::fs::write(&artifact, artifact_bytes).expect("artifact");
        let mut conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("db");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("wal");
        storage::migrate_schema(&mut conn).expect("migrate");
        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, 'epoch', '2026-01-01T00:00:00Z')",
            [ENV],
        )
        .expect("environment");
        storage::set_meta(&conn, "updater.state.v1", ACTIVE_STATE).expect("seed state");
        let plan = ActivationPlan {
            update_id: "upd-1".into(),
            version: "2.0.0".into(),
            from_version: "1.0.0".into(),
            drain_mode: v1::UpdateDrainMode::HibernateNow,
            drain_grace_secs: 1,
            staged_sha256: storage::sha256_file_hex(&artifact).expect("sha"),
            artifact_path: artifact,
            state_dir: state_dir.clone(),
        };
        Fixture {
            _root: root,
            state_dir,
            binary,
            plan,
        }
    }

    fn fixture(label: &str) -> Fixture {
        fixture_with_artifact(label, NEW_BINARY)
    }

    fn entries() -> Vec<ResumeHandoffEntry> {
        vec![
            ResumeHandoffEntry {
                hibernated: true,
                ..ResumeHandoffEntry::for_agent("agent-1")
            },
            ResumeHandoffEntry {
                control_channel_uri: Some("unix:///run/akort/host.sock".into()),
                session_bind_token: Some("bind-2".into()),
                ..ResumeHandoffEntry::for_agent("agent-2")
            },
            ResumeHandoffEntry::for_agent("agent-1"),
        ]
    }

    struct FakeRuntime {
        binary: PathBuf,
        preflight_fails: bool,
        faults: HashMap<ActivationFaultPoint, FaultAction>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeRuntime {
        fn new(binary: &Path) -> Self {
            Self {
                binary: binary.to_path_buf(),
                preflight_fails: false,
                faults: HashMap::new(),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn call(&self, name: impl Into<String>) {
            self.calls.lock().push(name.into());
        }
    }

    impl ActivationRuntimeHooks for FakeRuntime {
        fn close_admission(&self) -> HookFuture<'_, ()> {
            self.call("close_admission");
            Box::pin(async { Ok(()) })
        }

        fn drain(
            &self,
            mode: v1::UpdateDrainMode,
            _grace: Duration,
        ) -> HookFuture<'_, Vec<ResumeHandoffEntry>> {
            self.call(format!("drain:{mode:?}"));
            Box::pin(async { Ok(entries()) })
        }

        fn record_resume_list<'a>(
            &'a self,
            update_id: &'a str,
            entries: &'a [ResumeHandoffEntry],
        ) -> HookFuture<'a, ()> {
            self.call(format!("record:{update_id}:{}", entries.len()));
            Box::pin(async { Ok(()) })
        }

        fn release_runtime(&self) -> HookFuture<'_, ()> {
            self.call("release");
            Box::pin(async { Ok(()) })
        }

        fn launch_committed_candidate<'a>(
            &'a self,
            _binary: &'a Path,
            _state_dir: &'a Path,
        ) -> HookFuture<'a, ()> {
            self.call("launch");
            Box::pin(async { Ok(()) })
        }

        fn resume_after_rollback(&self, runtime_released: bool) -> HookFuture<'_, ()> {
            self.call(format!("resume_after_rollback:{runtime_released}"));
            Box::pin(async { Ok(()) })
        }

        fn current_binary_path(&self) -> Result<PathBuf, DaemonError> {
            Ok(self.binary.clone())
        }

        fn run_candidate_preflight<'a>(
            &'a self,
            candidate: &'a Path,
            state_dir: &'a Path,
            update_id: &'a str,
        ) -> HookFuture<'a, ()> {
            Box::pin(async move {
                assert_eq!(std::fs::read(candidate)?, NEW_BINARY);
                verify_preflight_fence(state_dir, update_id)?;
                let conn = open_raw(&state_dir.join(DATABASE_FILE))?;
                storage::set_meta(&conn, "candidate.ran", "1")?;
                if self.preflight_fails {
                    return Err(DaemonError::Invalid("candidate preflight failed".into()));
                }
                Ok(())
            })
        }

        fn fault(&self, point: ActivationFaultPoint) -> FaultAction {
            self.faults
                .get(&point)
                .cloned()
                .unwrap_or(FaultAction::Continue)
        }
    }

    fn candidate_ran(state_dir: &Path) -> bool {
        let conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("open db");
        storage::read_meta(&conn, "candidate.ran")
            .expect("meta")
            .is_some()
    }

    fn updater_state(state_dir: &Path) -> serde_json::Value {
        let conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("open db");
        let raw = storage::read_meta(&conn, "updater.state.v1")
            .expect("meta")
            .expect("state");
        serde_json::from_str(&raw).expect("json")
    }

    fn assert_rolled_back(fx: &Fixture) {
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), OLD_BINARY);
        assert!(!prev_binary_path(&fx.binary).expect("prev").exists());
        assert!(
            !candidate_ran(&fx.state_dir),
            "the candidate's writes are gone"
        );
        assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
        assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
        let state = updater_state(&fx.state_dir);
        assert_eq!(state["phase"], v1::UpdatePhase::RolledBack as i32);
        assert!(state["active_update_id"].is_null());
        assert!(state["pending_daemon_activation"].is_null());
        let handoff = read_resume_handoff(&fx.state_dir)
            .expect("handoff")
            .expect("the handoff survives a rollback");
        assert_eq!(handoff.update_id, "upd-1");
        assert_eq!(handoff.environment_id, ENV);
        assert_eq!(handoff.entries.len(), 2, "duplicate agents collapse");
        assert!(handoff.pre_update_db_sha256.is_some());
    }

    async fn crash_at(fx: &Fixture, point: ActivationFaultPoint) {
        let mut runtime = FakeRuntime::new(&fx.binary);
        runtime.faults.insert(point, FaultAction::Crash);
        run_activation(&fx.plan, &runtime)
            .await
            .expect_err("crashed");
    }

    #[tokio::test]
    async fn a_precommit_failure_restores_database_and_binary_and_keeps_the_handoff() {
        let fx = fixture("precommit-fail");
        let mut runtime = FakeRuntime::new(&fx.binary);
        runtime.preflight_fails = true;
        let error = run_activation(&fx.plan, &runtime)
            .await
            .expect_err("preflight fails");
        assert!(
            error.to_string().contains("candidate preflight failed"),
            "{error}"
        );
        assert_rolled_back(&fx);
        let calls = runtime.calls.lock().clone();
        assert_eq!(
            calls,
            [
                "close_admission",
                "drain:HibernateNow",
                "record:upd-1:2",
                "release",
                "resume_after_rollback:true",
            ]
        );
        assert_eq!(
            check_update_lock_for_launch(&fx.state_dir).expect("launch"),
            UpdateLaunchAction::NormalBoot
        );
    }

    #[tokio::test]
    async fn a_crash_before_commit_rolls_back_on_the_next_boot() {
        let fx = fixture("crash-precommit");
        crash_at(&fx, ActivationFaultPoint::AfterPreflight).await;
        assert!(candidate_ran(&fx.state_dir));
        let lock = read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .expect("state");
        assert!(!lock.activation_committed);
        assert_eq!(
            lock.prev_binary_sha256.as_deref(),
            Some(
                storage::sha256_file_hex(&prev_binary_path(&fx.binary).expect("prev"))
                    .expect("sha")
                    .as_str()
            )
        );
        match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
            BootRecovery::RolledBack {
                relaunch_required,
                state,
            } => {
                assert!(
                    relaunch_required,
                    "the candidate image must relaunch the predecessor"
                );
                assert_eq!(state.current_binary_path, fx.binary);
            }
            other => panic!("expected a rollback, got {other:?}"),
        }
        assert_rolled_back(&fx);
    }

    #[tokio::test]
    async fn a_second_crash_mid_rollback_finishes_on_the_next_boot() {
        let fx = fixture("crash-in-rollback");
        crash_at(&fx, ActivationFaultPoint::AfterPreflight).await;
        {
            let mut guard = reclaim_update_lock(&fx.state_dir)
                .expect("reclaim")
                .expect("lock");
            restore_pre_update_files(&mut guard).expect("restore");
            record_rolled_back(&fx.state_dir, "upd-1", "first attempt", true).expect("record");
            assert!(guard.state.db_restored && guard.state.binary_restored);
        }
        assert!(
            read_update_lock_state(&fx.state_dir)
                .expect("lock")
                .is_some()
        );
        assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
        assert!(matches!(
            recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("second boot"),
            BootRecovery::RolledBack {
                relaunch_required: false,
                ..
            }
        ));
        assert_rolled_back(&fx);
    }

    #[tokio::test]
    async fn rollback_refuses_a_predecessor_binary_that_is_not_the_recorded_one() {
        let fx = fixture("prev-tamper");
        crash_at(&fx, ActivationFaultPoint::AfterSwap).await;
        let prev = prev_binary_path(&fx.binary).expect("prev");
        std::fs::write(&prev, b"#!/bin/sh\necho older\n").expect("stale prev");
        assert!(matches!(
            recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0"),
            Err(DaemonError::QuarantineRejected(_))
        ));
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), NEW_BINARY);
        let lock = read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .expect("kept for the next attempt");
        assert!(lock.db_restored && !lock.binary_restored);
    }

    #[tokio::test]
    async fn a_crash_before_the_swap_never_touches_an_older_prev() {
        let fx = fixture("no-swap");
        let prev = prev_binary_path(&fx.binary).expect("prev");
        std::fs::write(&prev, b"#!/bin/sh\necho ancient\n").expect("older prev");
        crash_at(&fx, ActivationFaultPoint::AfterSnapshot).await;
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("recover");
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), OLD_BINARY);
        assert_eq!(
            std::fs::read(&prev).expect("prev"),
            b"#!/bin/sh\necho ancient\n"
        );
    }

    #[tokio::test]
    async fn an_injected_failure_before_release_rolls_back_without_a_snapshot() {
        let fx = fixture("fail-after-drain");
        let mut runtime = FakeRuntime::new(&fx.binary);
        runtime.faults.insert(
            ActivationFaultPoint::AfterDrain,
            FaultAction::Fail("drain check".into()),
        );
        run_activation(&fx.plan, &runtime)
            .await
            .expect_err("failed");
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), OLD_BINARY);
        assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
        assert!(read_resume_handoff(&fx.state_dir).expect("read").is_some());
        assert_eq!(
            runtime.calls.lock().last().map(String::as_str),
            Some("resume_after_rollback:false")
        );
    }

    #[test]
    fn the_preflight_fence_admits_only_the_live_supervisors_current_preflight() {
        let fx = fixture("fence");
        let mut guard = acquire_update_lock(&fx.state_dir, lock_state(&fx)).expect("lock");
        assert!(
            verify_preflight_fence(&fx.state_dir, "upd-0").is_err(),
            "not in preflight yet"
        );
        guard
            .update(|state| state.phase = UpdateLockPhase::Preflight)
            .expect("preflight");
        verify_preflight_fence(&fx.state_dir, "upd-0").expect("live preflight");
        assert!(verify_preflight_fence(&fx.state_dir, "upd-other").is_err());
        guard
            .update(|state| state.phase = UpdateLockPhase::RecoveringRollback)
            .expect("recovering");
        assert!(verify_preflight_fence(&fx.state_dir, "upd-0").is_err());
        guard
            .update(|state| state.phase = UpdateLockPhase::Preflight)
            .expect("preflight again");
        drop(guard);
        assert!(
            verify_preflight_fence(&fx.state_dir, "upd-0").is_err(),
            "a dead supervisor fails the fence closed"
        );
    }

    #[derive(Default)]
    struct FakeBoot {
        resumed: Mutex<Vec<String>>,
        outcomes: Mutex<Vec<DaemonActivationOutcome>>,
        store_pending: Mutex<Option<Vec<ResumeHandoffEntry>>>,
        imported: Mutex<usize>,
    }

    impl BootRecoveryHooks for FakeBoot {
        fn import_handoff<'a>(
            &'a self,
            handoff: &'a UpdateResumeHandoff,
            _activation_committed_at_ms: i64,
        ) -> HookFuture<'a, usize> {
            *self.imported.lock() += 1;
            let mut store = self.store_pending.lock();
            if store.is_none() {
                *store = Some(handoff.pending().cloned().collect());
            }
            Box::pin(async move { Ok(handoff.pending().count()) })
        }

        fn pending_resumes<'a>(
            &'a self,
            _update_id: &'a str,
        ) -> HookFuture<'a, Vec<ResumeHandoffEntry>> {
            let pending = self.store_pending.lock().clone().unwrap_or_default();
            Box::pin(async move { Ok(pending) })
        }

        fn resume_agent<'a>(&'a self, entry: &'a ResumeHandoffEntry) -> HookFuture<'a, ()> {
            self.resumed.lock().push(entry.agent_id.clone());
            Box::pin(async { Ok(()) })
        }

        fn mark_resumed_in_store<'a>(
            &'a self,
            _update_id: &'a str,
            agent_id: &'a str,
        ) -> HookFuture<'a, ()> {
            if let Some(store) = self.store_pending.lock().as_mut() {
                store.retain(|entry| entry.agent_id != agent_id);
            }
            Box::pin(async { Ok(()) })
        }

        fn record_outcome<'a>(
            &'a self,
            _update_id: &'a str,
            outcome: DaemonActivationOutcome,
            _error: Option<&'a str>,
        ) -> HookFuture<'a, ()> {
            self.outcomes.lock().push(outcome);
            Box::pin(async { Ok(()) })
        }
    }

    async fn committed_crash(fx: &Fixture) -> UpdateLockState {
        crash_at(fx, ActivationFaultPoint::AfterCommit).await;
        match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
            BootRecovery::ForwardPending(state) => state,
            other => panic!("expected forward recovery, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_crash_after_commit_recovers_forward_and_resumes_each_agent_once() {
        let fx = fixture("crash-postcommit");
        let state = committed_crash(&fx).await;
        assert!(state.activation_committed);
        assert_eq!(state.phase, UpdateLockPhase::Committed);
        assert!(
            candidate_ran(&fx.state_dir),
            "the migrated candidate database is kept"
        );
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), NEW_BINARY);
        assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
        let conn = Connection::open(fx.state_dir.join(DATABASE_FILE)).expect("db");
        assert!(
            storage::get_update_activation(&conn, "upd-1")
                .expect("activation")
                .is_some_and(|activation| activation.activation_committed_at_ms.is_some()),
            "the database recorded the commit"
        );
        drop(conn);

        mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-1", 7).expect("one resumed");
        let boot = FakeBoot::default();
        let resumed = recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("forward");
        assert_eq!(resumed, 1);
        assert_eq!(boot.resumed.lock().as_slice(), ["agent-2"]);
        assert_eq!(
            boot.outcomes.lock().as_slice(),
            [DaemonActivationOutcome::Completed]
        );
        assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
        assert_eq!(
            check_update_lock_for_launch(&fx.state_dir).expect("launch"),
            UpdateLaunchAction::NormalBoot
        );
        assert!(!is_activation_locked(&fx.state_dir));
    }

    #[tokio::test]
    async fn forward_recovery_heals_a_crash_between_the_store_mark_and_the_handoff_mark() {
        let fx = fixture("forward-heal");
        let state = committed_crash(&fx).await;
        let boot = FakeBoot::default();
        *boot.store_pending.lock() = Some(Vec::new());
        let resumed = recover_forward_after_commit(&fx.state_dir, &state, &boot)
            .await
            .expect("forward");
        assert_eq!(resumed, 0, "the store already resumed both agents");
        assert!(boot.resumed.lock().is_empty());
        assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
        assert!(
            read_update_lock_state(&fx.state_dir)
                .expect("lock")
                .is_none()
        );
    }

    fn lock_state(fx: &Fixture) -> UpdateLockState {
        UpdateLockState {
            schema_version: UPDATE_LOCK_SCHEMA_VERSION,
            update_id: "upd-0".into(),
            from_version: "1.0.0".into(),
            to_version: "2.0.0".into(),
            pid: std::process::id(),
            started_at_ms: 1,
            activation_committed: false,
            phase: UpdateLockPhase::Draining,
            preflight_pid: None,
            pre_update_db_path: fx.state_dir.join(PRE_UPDATE_DB_FILE),
            pre_update_db_sha256: None,
            pre_update_schema_version: None,
            current_binary_path: fx.binary.clone(),
            prev_binary_path: prev_binary_path(&fx.binary).expect("prev"),
            candidate_binary_path: fx.plan.artifact_path.clone(),
            binary_swapped: false,
            prev_binary_sha256: None,
            db_restored: false,
            binary_restored: false,
            handoff_path: fx.state_dir.join(UPDATE_RESUME_HANDOFF_FILE),
            handoff_sha256: None,
            last_error: None,
        }
    }

    #[test]
    fn a_lock_state_missing_any_field_is_refused() {
        let fx = fixture("lock-fields");
        write_update_lock_state(&fx.state_dir, &lock_state(&fx)).expect("write");
        assert_eq!(
            read_update_lock_state(&fx.state_dir).expect("read"),
            Some(lock_state(&fx))
        );
        let written = serde_json::to_value(lock_state(&fx)).expect("json");
        for key in written.as_object().expect("object").keys() {
            let mut body = written.clone();
            body.as_object_mut().expect("object").remove(key);
            std::fs::write(fx.state_dir.join(UPDATE_LOCK_FILE), body.to_string()).expect("write");
            assert!(
                matches!(
                    check_update_lock_for_launch(&fx.state_dir),
                    Err(DaemonError::QuarantineRejected(_))
                ),
                "without {key}"
            );
            assert!(is_activation_locked(&fx.state_dir), "without {key}");
        }
    }

    #[tokio::test]
    async fn a_live_update_lock_excludes_launches_and_new_activations() {
        let fx = fixture("live-lock");
        let runtime = FakeRuntime::new(&fx.binary);
        let guard = acquire_update_lock(&fx.state_dir, lock_state(&fx)).expect("lock");
        assert!(check_update_lock_for_launch(&fx.state_dir).is_err());
        assert!(is_activation_locked(&fx.state_dir));
        assert!(run_activation(&fx.plan, &runtime).await.is_err());
        assert!(
            runtime.calls.lock().is_empty(),
            "nothing ran under a held lock"
        );
        guard.clear().expect("clear");
        assert!(!is_activation_locked(&fx.state_dir));
        assert_eq!(
            check_update_lock_for_launch(&fx.state_dir).expect("launch"),
            UpdateLaunchAction::NormalBoot
        );
    }

    #[tokio::test]
    async fn the_handoff_detects_tampering_and_resumes_after_rollback_once() {
        let fx = fixture("handoff");
        let handoff = UpdateResumeHandoff::new("upd-1", ENV, entries(), 3).expect("handoff");
        write_resume_handoff(&fx.state_dir, &handoff).expect("write");
        assert!(mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 9).expect("mark"));
        assert!(!mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 10).expect("again"));
        assert!(mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-9", 9).is_err());

        let boot = FakeBoot::default();
        assert_eq!(
            resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
                .await
                .expect("resume"),
            1
        );
        assert_eq!(*boot.imported.lock(), 1, "the store imports first");
        assert_eq!(boot.resumed.lock().as_slice(), ["agent-1"]);
        assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());

        let path = fx.state_dir.join(UPDATE_RESUME_HANDOFF_FILE);
        for (from, to) in [
            ("agent-2", "agent-x"),
            ("\"resumed_at_ms\": 9", "\"resumed_at_ms\": null"),
        ] {
            write_resume_handoff(&fx.state_dir, &handoff).expect("rewrite");
            mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 9).expect("mark");
            let genuine = std::fs::read_to_string(&path).expect("read");
            assert!(genuine.contains(from), "{from} not in {genuine}");
            std::fs::write(&path, genuine.replace(from, to)).expect("forge");
            assert!(matches!(
                read_resume_handoff(&fx.state_dir),
                Err(DaemonError::QuarantineRejected(_))
            ));
        }
    }

    #[tokio::test]
    async fn a_foreign_environment_handoff_is_never_resumed() {
        let fx = fixture("foreign");
        let handoff =
            UpdateResumeHandoff::new("upd-1", "env-other", entries(), 3).expect("handoff");
        write_resume_handoff(&fx.state_dir, &handoff).expect("write");
        let boot = FakeBoot::default();
        assert!(matches!(
            resume_pending_handoff_after_rollback(&fx.state_dir, &boot).await,
            Err(DaemonError::QuarantineRejected(_))
        ));
        assert!(boot.resumed.lock().is_empty());
    }

    struct TarEntry<'a> {
        name: &'a str,
        typeflag: u8,
        data: &'a [u8],
    }

    fn tar_archive(entries: &[TarEntry<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in entries {
            let mut header = [0u8; 512];
            header[..entry.name.len()].copy_from_slice(entry.name.as_bytes());
            header[100..108].copy_from_slice(b"0000755\0");
            header[124..136].copy_from_slice(format!("{:011o}\0", entry.data.len()).as_bytes());
            header[156] = entry.typeflag;
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            header[148..156].copy_from_slice(b"        ");
            let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(entry.data);
            out.resize(out.len() + tar_padding(entry.data.len() as u64) as usize, 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    #[cfg(unix)]
    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut child = std::process::Command::new("gzip")
            .arg("-c")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("gzip");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(bytes)
            .expect("feed gzip");
        child.wait_with_output().expect("gzip output").stdout
    }

    fn stored_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data, mode) in entries {
            let offset = out.len() as u32;
            let crc = crc32_update(0, data);
            let size = data.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&[20, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&(mode << 16).to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        let count = (entries.len() as u16).to_le_bytes();
        out.extend_from_slice(&count);
        out.extend_from_slice(&count);
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn extract(label: &str, artifact: &[u8]) -> Result<Vec<u8>, DaemonError> {
        let dir = TempDir::new(label);
        let source = dir.0.join("artifact.bin");
        std::fs::write(&source, artifact).expect("artifact");
        let dest = dir.0.join("akortd.candidate");
        let extracted =
            extract_daemon_binary(&source, &dest).map(|()| std::fs::read(&dest).expect("read"));
        if extracted.is_err() {
            assert!(!dest.exists(), "a failed extraction leaves nothing behind");
        }
        extracted
    }

    fn member(name: &str) -> String {
        format!("akort-2.0.0-x86_64/{name}")
    }

    #[cfg(unix)]
    #[test]
    fn a_release_tarball_yields_only_its_daemon_binary() {
        let daemon = member(DAEMON_BINARY_NAME);
        let tar = tar_archive(&[
            TarEntry {
                name: "akort-2.0.0-x86_64/",
                typeflag: b'5',
                data: b"",
            },
            TarEntry {
                name: &member("akort-mcp-bridge"),
                typeflag: b'0',
                data: b"#!/bin/sh\necho bridge\n",
            },
            TarEntry {
                name: &daemon,
                typeflag: b'0',
                data: NEW_BINARY,
            },
        ]);
        assert_eq!(extract("tar-ok", &gzip(&tar)).expect("extract"), NEW_BINARY);
    }

    #[cfg(unix)]
    #[test]
    fn a_real_tar_czf_release_archive_extracts() {
        let dir = TempDir::new("tar-real");
        let stage = dir.0.join("akort-2.0.0-x86_64");
        std::fs::create_dir_all(&stage).expect("stage");
        std::fs::write(stage.join(DAEMON_BINARY_NAME), NEW_BINARY).expect("daemon");
        std::fs::write(stage.join("akort-desktop"), b"#!/bin/sh\n").expect("desktop");
        let archive = dir.0.join("release.tar.gz");
        let status = std::process::Command::new("tar")
            .arg("-C")
            .arg(&dir.0)
            .arg("-czf")
            .arg(&archive)
            .arg("akort-2.0.0-x86_64")
            .status()
            .expect("tar");
        assert!(status.success());
        let bytes = std::fs::read(&archive).expect("archive");
        assert_eq!(
            extract("tar-real-out", &bytes).expect("extract"),
            NEW_BINARY
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_release_tarballs_fail_closed() {
        let daemon = member(DAEMON_BINARY_NAME);
        let traversal = format!("../{DAEMON_BINARY_NAME}");
        let absolute = format!("/{DAEMON_BINARY_NAME}");
        let desktop = member("akort-desktop");
        let cases: [Vec<TarEntry<'_>>; 5] = [
            vec![TarEntry {
                name: &daemon,
                typeflag: b'2',
                data: b"",
            }],
            vec![TarEntry {
                name: &traversal,
                typeflag: b'0',
                data: NEW_BINARY,
            }],
            vec![TarEntry {
                name: &absolute,
                typeflag: b'0',
                data: NEW_BINARY,
            }],
            vec![
                TarEntry {
                    name: &daemon,
                    typeflag: b'0',
                    data: NEW_BINARY,
                },
                TarEntry {
                    name: &daemon,
                    typeflag: b'0',
                    data: NEW_BINARY,
                },
            ],
            vec![TarEntry {
                name: &desktop,
                typeflag: b'0',
                data: NEW_BINARY,
            }],
        ];
        for (i, entries) in cases.iter().enumerate() {
            let result = extract(&format!("tar-bad-{i}"), &gzip(&tar_archive(entries)));
            assert!(
                matches!(result, Err(DaemonError::QuarantineRejected(_))),
                "case {i}: {result:?}"
            );
        }
        let nested = tar_archive(&[TarEntry {
            name: &daemon,
            typeflag: b'0',
            data: &gzip(b"inner"),
        }]);
        assert!(extract("tar-archive-member", &gzip(&nested)).is_err());
    }

    #[test]
    fn a_release_zip_yields_its_daemon_binary_and_rejects_symlinks_and_garbage() {
        let daemon = member(DAEMON_BINARY_NAME);
        let zip = stored_zip(&[
            (&member("akort-desktop"), b"MZ desktop", 0o100_755),
            (&daemon, NEW_BINARY, 0o100_755),
        ]);
        assert_eq!(extract("zip-ok", &zip).expect("extract"), NEW_BINARY);
        let symlink = stored_zip(&[(&daemon, b"/usr/bin/evil", 0o120_777)]);
        assert!(matches!(
            extract("zip-link", &symlink),
            Err(DaemonError::QuarantineRejected(_))
        ));
        let traversal = stored_zip(&[(&format!("../{DAEMON_BINARY_NAME}"), NEW_BINARY, 0o100_755)]);
        assert!(extract("zip-traversal", &traversal).is_err());
        let mut corrupt = zip.clone();
        let at = corrupt
            .windows(NEW_BINARY.len())
            .position(|window| window == NEW_BINARY)
            .expect("member data");
        corrupt[at + 12] ^= 0xff;
        assert!(
            extract("zip-crc", &corrupt).is_err(),
            "a CRC mismatch fails closed"
        );
        assert!(extract("garbage", b"not a binary at all").is_err());
        assert_eq!(extract("native", NEW_BINARY).expect("native"), NEW_BINARY);
    }

    #[cfg(unix)]
    #[test]
    fn a_deflated_release_zip_extracts_through_the_unzipper() {
        let dir = TempDir::new("zip-deflate");
        let stage = dir.0.join("akort-2.0.0-x86_64");
        std::fs::create_dir_all(&stage).expect("stage");
        let big: Vec<u8> = NEW_BINARY.iter().chain(&[b'#'; 4096]).copied().collect();
        std::fs::write(stage.join(DAEMON_BINARY_NAME), &big).expect("daemon");
        let archive = dir.0.join("release.zip");
        let Ok(status) = std::process::Command::new("zip")
            .current_dir(&dir.0)
            .arg("-qr")
            .arg(&archive)
            .arg("akort-2.0.0-x86_64")
            .status()
        else {
            eprintln!("zip is not installed; covered by the stored-zip test");
            return;
        };
        assert!(status.success());
        let bytes = std::fs::read(&archive).expect("archive");
        assert_eq!(extract("zip-deflate-out", &bytes).expect("extract"), big);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_activation_installs_the_binary_from_a_release_tarball() {
        let tar = tar_archive(&[TarEntry {
            name: &member(DAEMON_BINARY_NAME),
            typeflag: b'0',
            data: NEW_BINARY,
        }]);
        let fx = fixture_with_artifact("tarball-activation", &gzip(&tar));
        let runtime = FakeRuntime::new(&fx.binary);
        run_activation(&fx.plan, &runtime)
            .await
            .expect("activation");
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), NEW_BINARY);
        assert_eq!(
            std::fs::read(prev_binary_path(&fx.binary).expect("prev")).expect("prev"),
            OLD_BINARY
        );
    }
}
