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

use crate::error::DaemonError;
use crate::storage::{self, DATABASE_FILE};
use crate::updater::control::DaemonActivationOutcome;
use crate::updater::stage::{fsync_dir, read_file_bounded_nofollow_sync};

pub use crate::storage::UpdateResumeEntry as ResumeHandoffEntry;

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


mod archive;
mod lock;
mod rollback;
#[cfg(test)]
mod tests;

pub use archive::extract_daemon_binary;
#[cfg(test)]
use archive::{crc32_update, tar_padding};
pub use lock::{
    ActivationPlan, CANDIDATE_PREFLIGHT_ARG, DAEMON_BINARY_NAME, MAX_DAEMON_BINARY_BYTES,
    PRE_UPDATE_DB_FILE,
    PREFLIGHT_UPDATE_ID_ARG, RESUME_HANDOFF_SCHEMA_VERSION, UPDATE_LOCK_FILE,
    UPDATE_LOCK_GUARD_FILE, UPDATE_LOCK_SCHEMA_VERSION, UPDATE_RESUME_HANDOFF_FILE,
    UpdateLaunchAction, UpdateLockGuard, UpdateLockPhase, UpdateLockState, acquire_update_lock,
    check_update_lock_for_launch, is_activation_locked, read_update_lock_state,
    verify_preflight_fence,
};
use lock::{
    CANDIDATE_PREFLIGHT_TIMEOUT, DRAIN_SLACK, MAX_ARCHIVE_TEXT_BYTES,
    MAX_DECOMPRESSED_ARCHIVE_BYTES, MAX_STATE_FILE_BYTES, MAX_ZIP_CENTRAL_DIRECTORY_BYTES,
    RECOVERY_STATE_LOCK_WAIT, reclaim_update_lock, record_preflight_pid,
};
#[cfg(test)]
use lock::write_update_lock_state;
pub use rollback::{
    BootRecovery, acquire_daemon_state_lock, commit_activation_point, recover_forward_after_commit,
    recover_interrupted_update_on_boot, resume_pending_handoff_after_rollback,
    rollback_failed_activation,
};
#[cfg(test)]
use rollback::{record_rolled_back, restore_pre_update_files};
