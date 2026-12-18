// SPDX-License-Identifier: AGPL-3.0-only
//! Rollback-safe daemon activation whose single commit point is `activation_committed` in `akortd.update.lock`.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_proto::v1;
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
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
pub const UPDATE_LOCK_SCHEMA_VERSION: u32 = 1;
pub const RESUME_HANDOFF_SCHEMA_VERSION: u32 = 1;

const MAX_STATE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DRAIN_SLACK: Duration = Duration::from_secs(30);
const CANDIDATE_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(300);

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
    pub pre_update_db_path: PathBuf,
    #[serde(default)]
    pub pre_update_db_sha256: Option<String>,
    #[serde(default)]
    pub pre_update_schema_version: Option<u32>,
    pub current_binary_path: PathBuf,
    pub prev_binary_path: PathBuf,
    pub candidate_binary_path: PathBuf,
    /// Set before the swap starts, so recovery restores `prev_binary_path` whenever it exists.
    #[serde(default)]
    pub binary_swapped: bool,
    pub handoff_path: PathBuf,
    #[serde(default)]
    pub handoff_sha256: Option<String>,
    #[serde(default)]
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
    _file: std::fs::File,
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

    /// Removes the state file durably, then releases the OS lock.
    pub fn clear(self) -> Result<(), DaemonError> {
        remove_if_exists(&self.state_dir.join(UPDATE_LOCK_FILE))?;
        fsync_dir(&self.state_dir)
    }
}

fn open_lock_guard_file(state_dir: &Path) -> Result<std::fs::File, DaemonError> {
    crate::ipc::open_private_lock_file(state_dir, UPDATE_LOCK_GUARD_FILE)
}

fn try_hold(file: &std::fs::File) -> Result<bool, DaemonError> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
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
    let file = open_lock_guard_file(state_dir)?;
    if !try_hold(&file)? {
        return Err(lock_held_elsewhere());
    }
    if read_update_lock_state(state_dir)?.is_some() {
        return Err(DaemonError::Invalid(
            "an interrupted update must be recovered before another activation starts".into(),
        ));
    }
    write_update_lock_state(state_dir, &initial)?;
    Ok(UpdateLockGuard {
        state_dir: state_dir.to_path_buf(),
        _file: file,
        state: initial,
    })
}

/// Holds the OS lock over an interrupted update's state file so recovery is exclusive.
fn reclaim_update_lock(state_dir: &Path) -> Result<Option<UpdateLockGuard>, DaemonError> {
    let file = open_lock_guard_file(state_dir)?;
    if !try_hold(&file)? {
        return Err(lock_held_elsewhere());
    }
    Ok(
        read_update_lock_state(state_dir)?.map(|state| UpdateLockGuard {
            state_dir: state_dir.to_path_buf(),
            _file: file,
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
    let file = open_lock_guard_file(state_dir)?;
    if !try_hold(&file)? {
        return Err(lock_held_elsewhere());
    }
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
        open_lock_guard_file(state_dir).and_then(|file| try_hold(&file)),
        Ok(true)
    )
}

/// The schema-independent list of agents an update must resume, bound to its update and DB snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResumeHandoff {
    pub schema_version: u32,
    pub update_id: String,
    #[serde(default)]
    pub pre_update_db_sha256: Option<String>,
    pub created_at_ms: i64,
    pub entries: Vec<ResumeHandoffEntry>,
    /// SHA-256 over the binding and entries without their resume times, so marking a resume keeps it.
    pub digest: String,
}

impl UpdateResumeHandoff {
    pub fn new(
        update_id: &str,
        entries: impl IntoIterator<Item = ResumeHandoffEntry>,
        created_at_ms: i64,
    ) -> Result<Self, DaemonError> {
        let mut handoff = Self {
            schema_version: RESUME_HANDOFF_SCHEMA_VERSION,
            update_id: update_id.to_owned(),
            pre_update_db_sha256: None,
            created_at_ms,
            entries: storage::dedup_update_resume_entries(update_id, entries)?,
            digest: String::new(),
        };
        handoff.digest = handoff.compute_digest()?;
        Ok(handoff)
    }

    fn compute_digest(&self) -> Result<String, DaemonError> {
        let entries: Vec<ResumeHandoffEntry> = self
            .entries
            .iter()
            .map(|entry| ResumeHandoffEntry {
                resumed_at_ms: None,
                ..entry.clone()
            })
            .collect();
        let bound = serde_json::to_vec(&(
            self.schema_version,
            &self.update_id,
            &self.pre_update_db_sha256,
            self.created_at_ms,
            entries,
        ))?;
        Ok(crate::clock::digest_hex(&[&bound]))
    }

    pub fn pending(&self) -> impl Iterator<Item = &ResumeHandoffEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.resumed_at_ms.is_none())
    }

    fn bind_snapshot(&mut self, pre_update_db_sha256: &str) -> Result<(), DaemonError> {
        self.pre_update_db_sha256 = Some(pre_update_db_sha256.to_owned());
        self.digest = self.compute_digest()?;
        Ok(())
    }
}

static HANDOFF_FILE: Mutex<()> = Mutex::new(());

/// Writes the handoff atomically as an owner-only file and returns its digest.
pub fn write_resume_handoff(
    state_dir: &Path,
    handoff: &UpdateResumeHandoff,
) -> Result<String, DaemonError> {
    if handoff.digest != handoff.compute_digest()? {
        return Err(DaemonError::Invalid(
            "resume handoff digest does not match its contents".into(),
        ));
    }
    let bytes = serde_json::to_vec_pretty(handoff)?;
    crate::ipc::write_private_file(state_dir, UPDATE_RESUME_HANDOFF_FILE, &bytes)?;
    Ok(handoff.digest.clone())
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
        || handoff.digest != handoff.compute_digest()?
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_RESUME_HANDOFF_FILE} failed its schema or digest check"
        )));
    }
    Ok(Some(handoff))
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
    write_resume_handoff(state_dir, &handoff)?;
    Ok(true)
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
    /// Records the resume list and its intents (`storage::put_update_resume_entries`) while the Store is live; a no-op before 0012.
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
    ) -> HookFuture<'a, ()> {
        Box::pin(spawn_candidate_preflight(candidate, state_dir))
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

/// Spawns `candidate --update-preflight --state-dir <dir>` and requires a zero exit within the preflight timeout.
pub async fn spawn_candidate_preflight(
    candidate: &Path,
    state_dir: &Path,
) -> Result<(), DaemonError> {
    let mut child = tokio::process::Command::new(candidate)
        .arg(CANDIDATE_PREFLIGHT_ARG)
        .arg("--state-dir")
        .arg(state_dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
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

fn hook_registry() -> &'static HookRegistry {
    static REGISTRY: OnceLock<HookRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn registry_key(state_dir: &Path) -> PathBuf {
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

/// Runs a committed activation with the hooks installed for the daemon's state directory.
pub async fn begin_daemon_activation(
    daemon: &AkortDaemon,
    plan: ActivationPlan,
) -> Result<(), DaemonError> {
    if registry_key(daemon.state_dir()) != registry_key(&plan.state_dir) {
        return Err(DaemonError::Invalid(
            "activation plan names another state directory".into(),
        ));
    }
    let hooks = hook_registry()
        .lock()
        .get(&registry_key(&plan.state_dir))
        .cloned()
        .ok_or_else(|| {
            DaemonError::Unsupported("no daemon activation runtime is installed".into())
        })?;
    run_activation(&plan, hooks.as_ref()).await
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
        pre_update_db_path: plan.state_dir.join(PRE_UPDATE_DB_FILE),
        pre_update_db_sha256: None,
        pre_update_schema_version: None,
        prev_binary_path: prev_binary_path(&current)?,
        current_binary_path: current,
        candidate_binary_path: plan.artifact_path.clone(),
        binary_swapped: false,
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
    hooks.close_admission().await?;
    let grace = Duration::from_secs(u64::from(plan.drain_grace_secs));
    let entries = tokio::time::timeout(grace + DRAIN_SLACK, hooks.drain(plan.drain_mode, grace))
        .await
        .map_err(|_| DaemonError::Invalid("drain overran its grace period".into()))??;
    let handoff = UpdateResumeHandoff::new(&plan.update_id, entries, hooks.now_ms())?;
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

/// Verifies the staged artifact, keeps the running binary as `<name>.prev` and installs the candidate.
pub fn swap_candidate_binary(
    plan: &ActivationPlan,
    guard: &mut UpdateLockGuard,
) -> Result<(), DaemonError> {
    let staged = storage::sha256_file_hex(&plan.artifact_path)?;
    if staged != plan.staged_sha256 {
        return Err(DaemonError::QuarantineRejected(
            "staged artifact no longer matches its signed digest".into(),
        ));
    }
    let current = guard.state.current_binary_path.clone();
    let prev = guard.state.prev_binary_path.clone();
    let dir = current
        .parent()
        .ok_or_else(|| DaemonError::Invalid("daemon binary has no parent directory".into()))?
        .to_path_buf();
    let incoming = dir.join(format!(".akortd.candidate.{}", uuid::Uuid::now_v7()));
    let installed = (|| -> Result<(), DaemonError> {
        std::fs::copy(&plan.artifact_path, &incoming)?;
        let file = std::fs::OpenOptions::new().write(true).open(&incoming)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        }
        file.sync_all()?;
        drop(file);
        if storage::sha256_file_hex(&incoming)? != plan.staged_sha256 {
            return Err(DaemonError::QuarantineRejected(
                "candidate copy does not match the staged digest".into(),
            ));
        }
        Ok(())
    })();
    if let Err(error) = installed {
        let _ = std::fs::remove_file(&incoming);
        return Err(error);
    }
    guard.update(|state| state.binary_swapped = true)?;
    let swapped = keep_previous_binary(&current, &prev)
        .and_then(|()| std::fs::rename(&incoming, &current).map_err(DaemonError::from));
    if let Err(error) = swapped {
        let _ = std::fs::remove_file(&incoming);
        return Err(error);
    }
    fsync_dir(&dir)
}

/// Unix copies the running binary aside; Windows renames it, since a running image cannot be replaced in place.
fn keep_previous_binary(current: &Path, prev: &Path) -> Result<(), DaemonError> {
    #[cfg(windows)]
    {
        remove_if_exists(prev)?;
        std::fs::rename(current, prev)?;
    }
    #[cfg(not(windows))]
    {
        let name = prev
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("akortd.prev");
        let tmp = prev.with_file_name(format!(".{name}.tmp.{}", uuid::Uuid::now_v7()));
        let copied = (|| -> Result<(), DaemonError> {
            std::fs::copy(current, &tmp)?;
            std::fs::File::open(&tmp)?.sync_all()?;
            std::fs::rename(&tmp, prev)?;
            Ok(())
        })();
        if copied.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        copied?;
    }
    Ok(())
}

/// Runs the candidate's write-free preflight and requires it to have left the schema no older than before.
pub async fn run_candidate_preflight_barrier(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
    guard: &UpdateLockGuard,
) -> Result<(), DaemonError> {
    hooks
        .run_candidate_preflight(&guard.state.current_binary_path, &plan.state_dir)
        .await?;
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
    if storage::has_update_activation_tables(&conn)? {
        storage::ensure_update_activation_committed(&conn, &plan.update_id, hooks.now_ms())?;
    }
    drop(conn);
    guard.update(|state| state.activation_committed = true)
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
    let state_dir = guard.state_dir.clone();
    restore_pre_update_files(&state_dir, &guard.state)?;
    record_rolled_back(&state_dir, &guard.state.update_id, reason)?;
    guard.clear()
}

fn restore_pre_update_files(state_dir: &Path, state: &UpdateLockState) -> Result<(), DaemonError> {
    let db = state_dir.join(DATABASE_FILE);
    if let Some(expected) = state.pre_update_db_sha256.as_deref() {
        let pre = &state.pre_update_db_path;
        if pre.exists() {
            if storage::sha256_file_hex(pre)? != expected {
                return Err(DaemonError::QuarantineRejected(
                    "akortd.sqlite3.pre-update does not match its recorded digest".into(),
                ));
            }
            for sidecar in ["-wal", "-shm"] {
                remove_if_exists(&state_dir.join(format!("{DATABASE_FILE}{sidecar}")))?;
            }
            std::fs::rename(pre, &db)?;
            std::fs::File::open(&db)?.sync_all()?;
            fsync_dir(state_dir)?;
        } else if storage::sha256_file_hex(&db)? != expected {
            return Err(DaemonError::QuarantineRejected(
                "pre-update snapshot is gone and the database is not the restored copy".into(),
            ));
        }
    }
    let prev = &state.prev_binary_path;
    if state.binary_swapped && prev.exists() {
        std::fs::rename(prev, &state.current_binary_path)?;
        if let Some(dir) = state.current_binary_path.parent() {
            fsync_dir(dir)?;
        }
    }
    Ok(())
}

/// Marks the update rolled back in the restored database and retires its resume intents there.
fn record_rolled_back(state_dir: &Path, update_id: &str, reason: &str) -> Result<(), DaemonError> {
    let db = state_dir.join(DATABASE_FILE);
    if !db.exists() {
        return Ok(());
    }
    let conn = open_raw(&db)?;
    if storage::has_update_activation_tables(&conn)? {
        storage::abandon_update_resume_intents(&conn, update_id)?;
    }
    control::record_daemon_activation_outcome(
        &conn,
        update_id,
        DaemonActivationOutcome::RolledBack,
        Some(reason),
    )?;
    Ok(())
}

/// What a booting daemon must do next after [`recover_interrupted_update_on_boot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootRecovery {
    NormalBoot,
    /// Files are restored and the lock cleared; relaunch when this process is not the restored version.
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
            let Some(guard) = reclaim_update_lock(state_dir)? else {
                return Ok(BootRecovery::NormalBoot);
            };
            if guard.state.activation_committed {
                return Ok(BootRecovery::ForwardPending(guard.state.clone()));
            }
            let state = guard.state.clone();
            restore_pre_update_files(state_dir, &state)?;
            let reason = state
                .last_error
                .clone()
                .unwrap_or_else(|| "activation interrupted before commit".into());
            record_rolled_back(state_dir, &state.update_id, &reason)?;
            guard.clear()?;
            Ok(BootRecovery::RolledBack {
                relaunch_required: running_version != state.from_version,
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
        let committed_at_ms =
            committed_at_ms(state_dir, update_id)?.unwrap_or_else(|| hooks.now_ms());
        hooks.import_handoff(&handoff, committed_at_ms).await?;
    }
    let mut resumed = 0;
    for entry in hooks.pending_resumes(update_id).await? {
        hooks.resume_agent(&entry).await?;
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
    let conn = Connection::open_with_flags(
        state_dir.join(DATABASE_FILE),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    if !storage::has_update_activation_tables(&conn)? {
        return Ok(None);
    }
    Ok(storage::get_update_activation(&conn, update_id)?
        .and_then(|activation| activation.activation_committed_at_ms))
}

/// After a rollback, resumes every agent the handoff still lists directly (no 0012 tables needed) and removes it.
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
    let mut resumed = 0;
    for entry in handoff.pending() {
        hooks.resume_agent(entry).await?;
        mark_handoff_agent_resumed(
            state_dir,
            &handoff.update_id,
            &entry.agent_id,
            hooks.now_ms(),
        )?;
        resumed += 1;
    }
    remove_resume_handoff_if_complete(state_dir, &handoff.update_id)?;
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

    const ACTIVE_STATE: &str = r#"{"revision":4,"policy":{"auto_check":true,"auto_stage":true,"channel":0,"drain_grace_secs":60,"manifest_url":null},"phase":5,"active_update_id":"upd-1","pending_target":1}"#;

    struct Fixture {
        _root: TempDir,
        state_dir: PathBuf,
        binary: PathBuf,
        plan: ActivationPlan,
    }

    fn fixture(label: &str) -> Fixture {
        let root = TempDir::new(label);
        let state_dir = root.0.join("state");
        crate::ipc::ensure_private_dir(&state_dir).expect("state dir");
        let bin_dir = root.0.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let binary = bin_dir.join("akortd");
        std::fs::write(&binary, b"old-binary").expect("old binary");
        let artifact = root.0.join("artifact.bin");
        std::fs::write(&artifact, b"new-binary").expect("artifact");
        let mut conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("db");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("wal");
        storage::migrate_through(&mut conn, i64::MAX).expect("migrate");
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
        ) -> HookFuture<'a, ()> {
            Box::pin(async move {
                assert_eq!(std::fs::read(candidate)?, b"new-binary");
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
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), b"old-binary");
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
        assert_eq!(handoff.entries.len(), 2, "duplicate agents collapse");
        assert!(handoff.pre_update_db_sha256.is_some());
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
        let mut runtime = FakeRuntime::new(&fx.binary);
        runtime
            .faults
            .insert(ActivationFaultPoint::AfterPreflight, FaultAction::Crash);
        run_activation(&fx.plan, &runtime)
            .await
            .expect_err("crashed");
        assert!(candidate_ran(&fx.state_dir));
        assert!(matches!(
            check_update_lock_for_launch(&fx.state_dir).expect("launch"),
            UpdateLaunchAction::RecoverRollback(state) if !state.activation_committed
        ));
        match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
            BootRecovery::RolledBack {
                relaunch_required, ..
            } => assert!(
                relaunch_required,
                "the candidate image must relaunch the predecessor"
            ),
            other => panic!("expected a rollback, got {other:?}"),
        }
        assert_rolled_back(&fx);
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
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), b"old-binary");
        assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
        assert!(read_resume_handoff(&fx.state_dir).expect("read").is_some());
        assert_eq!(
            runtime.calls.lock().last().map(String::as_str),
            Some("resume_after_rollback:false")
        );
    }

    struct FakeBoot {
        state_dir: PathBuf,
        resumed: Mutex<Vec<String>>,
        outcomes: Mutex<Vec<DaemonActivationOutcome>>,
    }

    impl BootRecoveryHooks for FakeBoot {
        fn import_handoff<'a>(
            &'a self,
            handoff: &'a UpdateResumeHandoff,
            _activation_committed_at_ms: i64,
        ) -> HookFuture<'a, usize> {
            Box::pin(async move { Ok(handoff.pending().count()) })
        }

        fn pending_resumes<'a>(
            &'a self,
            _update_id: &'a str,
        ) -> HookFuture<'a, Vec<ResumeHandoffEntry>> {
            Box::pin(async move {
                Ok(read_resume_handoff(&self.state_dir)?
                    .map(|handoff| handoff.pending().cloned().collect())
                    .unwrap_or_default())
            })
        }

        fn resume_agent<'a>(&'a self, entry: &'a ResumeHandoffEntry) -> HookFuture<'a, ()> {
            self.resumed.lock().push(entry.agent_id.clone());
            Box::pin(async { Ok(()) })
        }

        fn mark_resumed_in_store<'a>(
            &'a self,
            _update_id: &'a str,
            _agent_id: &'a str,
        ) -> HookFuture<'a, ()> {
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

    #[tokio::test]
    async fn a_crash_after_commit_recovers_forward_and_resumes_each_agent_once() {
        let fx = fixture("crash-postcommit");
        let mut runtime = FakeRuntime::new(&fx.binary);
        runtime
            .faults
            .insert(ActivationFaultPoint::AfterCommit, FaultAction::Crash);
        run_activation(&fx.plan, &runtime)
            .await
            .expect_err("crashed");
        let state =
            match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
                BootRecovery::ForwardPending(state) => state,
                other => panic!("expected forward recovery, got {other:?}"),
            };
        assert!(state.activation_committed);
        assert!(
            candidate_ran(&fx.state_dir),
            "the migrated candidate database is kept"
        );
        assert_eq!(std::fs::read(&fx.binary).expect("binary"), b"new-binary");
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
        let boot = FakeBoot {
            state_dir: fx.state_dir.clone(),
            resumed: Mutex::new(Vec::new()),
            outcomes: Mutex::new(Vec::new()),
        };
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
    async fn a_live_update_lock_excludes_launches_and_new_activations() {
        let fx = fixture("live-lock");
        let runtime = FakeRuntime::new(&fx.binary);
        let guard = acquire_update_lock(
            &fx.state_dir,
            UpdateLockState {
                schema_version: UPDATE_LOCK_SCHEMA_VERSION,
                update_id: "upd-0".into(),
                from_version: "1.0.0".into(),
                to_version: "2.0.0".into(),
                pid: std::process::id(),
                started_at_ms: 1,
                activation_committed: false,
                pre_update_db_path: fx.state_dir.join(PRE_UPDATE_DB_FILE),
                pre_update_db_sha256: None,
                pre_update_schema_version: None,
                current_binary_path: fx.binary.clone(),
                prev_binary_path: prev_binary_path(&fx.binary).expect("prev"),
                candidate_binary_path: fx.plan.artifact_path.clone(),
                binary_swapped: false,
                handoff_path: fx.state_dir.join(UPDATE_RESUME_HANDOFF_FILE),
                handoff_sha256: None,
                last_error: None,
            },
        )
        .expect("lock");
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
        let handoff = UpdateResumeHandoff::new("upd-1", entries(), 3).expect("handoff");
        write_resume_handoff(&fx.state_dir, &handoff).expect("write");
        assert!(mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 9).expect("mark"));
        assert!(!mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 10).expect("again"));
        assert!(mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-9", 9).is_err());

        let boot = FakeBoot {
            state_dir: fx.state_dir.clone(),
            resumed: Mutex::new(Vec::new()),
            outcomes: Mutex::new(Vec::new()),
        };
        assert_eq!(
            resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
                .await
                .expect("resume"),
            1
        );
        assert_eq!(boot.resumed.lock().as_slice(), ["agent-1"]);
        assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());

        write_resume_handoff(&fx.state_dir, &handoff).expect("rewrite");
        let path = fx.state_dir.join(UPDATE_RESUME_HANDOFF_FILE);
        let forged = String::from_utf8(std::fs::read(&path).expect("read"))
            .expect("utf8")
            .replace("agent-2", "agent-x");
        std::fs::write(&path, forged).expect("forge");
        assert!(matches!(
            read_resume_handoff(&fx.state_dir),
            Err(DaemonError::QuarantineRejected(_))
        ));
    }
}
