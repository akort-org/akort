// SPDX-License-Identifier: AGPL-3.0-only
//! Rollback-safe daemon activation whose single commit point is `activation_committed` in `akortd.update.lock`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_proto::v1;
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};

use crate::error::DaemonError;
use crate::storage::{self, DATABASE_FILE};
use crate::updater::control::DaemonActivationOutcome;
use crate::updater::stage::{fsync_dir, read_file_bounded_nofollow_sync};

pub use crate::storage::UpdateResumeEntry as ResumeHandoffEntry;

pub type HookFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DaemonError>> + Send + 'a>>;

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
    /// After a rollback, or one that failed or stayed undecided: restart the installed binary, whose boot finishes it.
    fn resume_after_rollback(&self, runtime_released: bool) -> HookFuture<'_, ()>;

    fn current_binary_path(&self) -> Result<PathBuf, DaemonError> {
        Ok(std::env::current_exe()?)
    }

    /// The locks this daemon holds on its install folder, which the update makes exclusive and gives back.
    ///
    /// The default holds none yet and frees them when the activation returns; a live akortd returns its boot fence.
    fn install_fence(&self) -> Result<Arc<InstallFence>, DaemonError> {
        InstallFence::for_binary(&self.current_binary_path()?)
    }

    /// What the committed candidate will be started with. They may hold paths and names of secrets: never log or store them.
    fn start_args(&self) -> Vec<OsString>;

    /// Runs the candidate's write-free preflight (arguments, migrate, load, health check) and fails unless it exits cleanly.
    fn run_candidate_preflight<'a>(
        &'a self,
        candidate: &'a Path,
        state_dir: &'a Path,
        update_id: &'a str,
    ) -> HookFuture<'a, ()> {
        Box::pin(async move {
            spawn_candidate_preflight(candidate, state_dir, update_id, &self.start_args()).await
        })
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

/// Spawns `candidate --update-preflight <start_args> --state-dir <dir> --preflight-update-id <id>` and requires a zero exit in time.
pub async fn spawn_candidate_preflight(
    candidate: &Path,
    state_dir: &Path,
    update_id: &str,
    start_args: &[OsString],
) -> Result<(), DaemonError> {
    let mut child = tokio::process::Command::new(candidate)
        .arg(CANDIDATE_PREFLIGHT_ARG)
        .args(start_args)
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

async fn on_blocking_thread<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, DaemonError> + Send + 'static,
) -> Result<T, DaemonError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| DaemonError::Invalid(format!("update file task failed: {error}")))?
}

/// Drives a whole activation.
///
/// A failure before the drain leaves the daemon serving and its locks as they were; a later one ends on one side.
pub async fn run_activation(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
) -> Result<(), DaemonError> {
    if plan.update_id.is_empty() {
        return Err(DaemonError::Invalid(
            "activation plan has no update_id".into(),
        ));
    }
    let binary = hooks.current_binary_path()?;
    let initial = UpdateLockState::draining(plan, binary.clone(), hooks.now_ms())?;
    let fence = hooks.install_fence()?;
    if !binary.ends_with(DAEMON_BINARY_NAME) || install_dir(&binary)? != fence.dir() {
        return Err(DaemonError::Invalid(format!(
            "Akort can't update itself because {} is not an installed {DAEMON_BINARY_NAME}",
            binary.display()
        )));
    }
    let faults = |point| hooks.fault(point);
    fence.begin_update()?;
    let mut guard = match prepare_update(plan, &fence, initial, &faults).await {
        Ok(guard) => guard,
        Err(crashed @ StepError::Crashed(_)) => {
            fence.release();
            return Err(crashed.into());
        }
        Err(StepError::Failed(error)) => {
            abandon_staged_update(&fence, &plan.update_id);
            return Err(error);
        }
    };
    let mut released = false;
    match activation_steps(plan, hooks, &fence, &mut guard, &mut released, &faults).await {
        Ok(()) => {
            drop(guard);
            hooks
                .launch_committed_candidate(&binary, &plan.state_dir)
                .await
        }
        Err(crashed @ StepError::Crashed(_)) => {
            drop(guard);
            fence.release();
            Err(crashed.into())
        }
        Err(StepError::Failed(error)) => {
            let ended = end_failed_activation(plan, hooks, &fence, guard, released, error, &faults);
            match ended.await {
                Err(crashed @ StepError::Crashed(_)) => {
                    fence.release();
                    Err(crashed.into())
                }
                ended => ended.map_err(DaemonError::from),
            }
        }
    }
}

/// Steps 2 to 4, while the daemon still serves: stages all binaries, writes the journal, then the first marker.
async fn prepare_update(
    plan: &ActivationPlan,
    fence: &Arc<InstallFence>,
    initial: UpdateLockState,
    faults: Faults<'_>,
) -> Result<UpdateLockGuard, StepError> {
    checkpoint(faults, ActivationFaultPoint::AfterFence)?;
    let members = {
        let (fence, artifact) = (fence.clone(), plan.artifact_path.clone());
        let sha256 = plan.staged_sha256.clone();
        on_blocking_thread(move || {
            settle_interrupted(&fence)?;
            stage_bundle(fence.dir(), &artifact, &sha256)
        })
        .await?
    };
    checkpoint(faults, ActivationFaultPoint::AfterStage)?;
    write_install_journal(fence.dir(), &BundleJournal::staged(plan, members)?)
        .map_err(|error| name_full_disk(fence.dir(), error))?;
    checkpoint(faults, ActivationFaultPoint::AfterJournal)?;
    acquire_update_lock_probed(&plan.state_dir, initial, faults)
}

/// Deletes what a failed preparation staged and hands the install locks back; the caller reports its own error.
fn abandon_staged_update(fence: &InstallFence, update_id: &str) {
    let cleaned = read_install_journal(fence.dir()).and_then(|journal| match journal {
        None => sweep_leftovers(fence.dir()),
        Some(own) if own.update_id == update_id && own.phase == BundlePhase::Staged => {
            settle_bundle(fence, CommitDecision::NotCommitted)
        }
        Some(_) => Ok(()),
    });
    if let Err(error) = cleaned {
        tracing::warn!(
            code = "install_cleanup_failed",
            dir = %fence.dir().display(),
            update_id,
            %error,
            "could not delete the files of a failed update; the next update or start deletes them"
        );
    }
    fence.hand_back();
}

/// Ends an update that failed after its drain began, on the side [`commit_decision`] names.
async fn end_failed_activation(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
    fence: &InstallFence,
    mut guard: UpdateLockGuard,
    released: bool,
    error: DaemonError,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    match commit_decision_probed(&plan.state_dir, &plan.update_id, faults) {
        Err(crashed @ StepError::Crashed(_)) => Err(crashed),
        Err(StepError::Failed(undecided)) => {
            tracing::error!(
                code = "update_undecided",
                update_id = %plan.update_id,
                %error,
                %undecided,
                "the update failed and its outcome is unknown; both journals stay for the next start"
            );
            drop(guard);
            hooks.resume_after_rollback(released).await?;
            Err(DaemonError::Invalid(format!("{error}; {undecided}")).into())
        }
        Ok(CommitDecision::Committed) => {
            tracing::warn!(
                code = "update_forward_after_error",
                update_id = %plan.update_id,
                %error,
                "the update is committed despite an error; starting the new akortd"
            );
            let noted = guard
                .refresh()
                .and_then(|()| guard.update(|state| state.last_error = Some(error.to_string())));
            if let Err(error) = noted {
                tracing::warn!(update_id = %plan.update_id, %error, "could not note the error in the update marker");
            }
            let binary = guard.state.current_binary_path.clone();
            drop(guard);
            hooks
                .launch_committed_candidate(&binary, &plan.state_dir)
                .await?;
            Ok(())
        }
        Ok(CommitDecision::NotCommitted) => {
            match rollback_failed_activation(guard, hooks, fence, &error.to_string(), faults).await
            {
                Ok(()) => {
                    hooks.resume_after_rollback(released).await?;
                    Err(error.into())
                }
                Err(StepError::Failed(rollback)) => {
                    tracing::error!(
                        code = "update_rollback_failed",
                        update_id = %plan.update_id,
                        %error,
                        %rollback,
                        "the update failed and so did its rollback; both journals stay for the next start"
                    );
                    hooks.resume_after_rollback(released).await?;
                    Err(DaemonError::Invalid(format!(
                        "activation failed ({error}) and its rollback failed: {rollback}"
                    ))
                    .into())
                }
                Err(crashed) => Err(crashed),
            }
        }
    }
}

async fn activation_steps(
    plan: &ActivationPlan,
    hooks: &dyn ActivationRuntimeHooks,
    fence: &InstallFence,
    guard: &mut UpdateLockGuard,
    released: &mut bool,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    checkpoint(faults, ActivationFaultPoint::BeforeDrain)?;
    let entries = prepare_drain(plan, hooks, guard).await?;
    checkpoint(faults, ActivationFaultPoint::AfterDrain)?;
    hooks.record_resume_list(&plan.update_id, &entries).await?;
    hooks.release_runtime().await?;
    *released = true;
    checkpoint(faults, ActivationFaultPoint::AfterRelease)?;
    snapshot_database(plan, guard).await?;
    checkpoint(faults, ActivationFaultPoint::AfterSnapshot)?;
    swap_bundle(plan, fence, faults).await?;
    checkpoint(faults, ActivationFaultPoint::AfterSwap)?;
    run_candidate_preflight_barrier(plan, hooks, guard).await?;
    checkpoint(faults, ActivationFaultPoint::AfterPreflight)?;
    commit_activation_point(plan, hooks, guard, faults)?;
    checkpoint(faults, ActivationFaultPoint::AfterCommit)?;
    Ok(())
}

/// Step 6: the journal reads `Swapping` before the first rename, and every candidate is checked again.
async fn swap_bundle(
    plan: &ActivationPlan,
    fence: &InstallFence,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    let dir = fence.dir();
    let mut journal = read_install_journal(dir)?
        .filter(|own| own.update_id == plan.update_id && own.phase == BundlePhase::Staged)
        .ok_or_else(|| {
            DaemonError::Invalid(format!(
                "{} does not hold the staged update {}",
                dir.display(),
                plan.update_id
            ))
        })?;
    journal.phase = BundlePhase::Swapping;
    write_install_journal(dir, &journal)?;
    checkpoint(faults, ActivationFaultPoint::AfterSwapping)?;
    let journal = {
        let dir = dir.to_path_buf();
        on_blocking_thread(move || verify_candidates(&dir, &journal).map(|()| journal)).await?
    };
    rename_candidates(dir, &journal, faults)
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
        on_blocking_thread(move || storage::checkpoint_and_snapshot_db(&db, &dest)).await?;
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
mod bundle;
mod faults;
mod handoff;
mod image;
mod install_fence;
mod lock;
mod rollback;
mod staging;
#[cfg(test)]
mod tests;
mod void_marker;

#[cfg(test)]
use archive::crc32_update;
#[cfg(test)]
use archive::extract_bundle;
#[cfg(all(test, unix))]
use archive::tar_padding;
pub use bundle::{
    BUNDLE_BINARIES, BundleJournal, BundleMember, BundlePhase, INSTALL_JOURNAL_FILE,
    read_install_journal, settle_bundle, settle_bundle_with_faults,
};
use bundle::{rename_candidates, settle_interrupted, verify_candidates, write_install_journal};
pub use faults::{ActivationFaultPoint, FaultAction};
use faults::{Faults, StepError, checkpoint};
pub use handoff::{
    UpdateResumeHandoff, mark_handoff_agent_resumed, read_resume_handoff,
    remove_resume_handoff_if_complete, write_resume_handoff,
};
use handoff::{reconcile_handoff_with_store, verify_handoff_binding};
pub use image::{
    IMAGE_ID_ARG, IMAGE_REEXEC_ENV, ImageCheck, check_installed_image, installed_path, own_image_id,
};
use install_fence::install_dir;
pub use install_fence::{INSTALL_IN_USE_LOCK_FILE, INSTALL_UPDATE_LOCK_FILE, InstallFence};
#[cfg(test)]
use lock::write_update_lock_state;
pub use lock::{
    ActivationPlan, CANDIDATE_PREFLIGHT_ARG, CommitDecision, DAEMON_BINARY_NAME,
    PRE_UPDATE_DB_FILE, PREFLIGHT_UPDATE_ID_ARG, RESUME_HANDOFF_SCHEMA_VERSION, UPDATE_LOCK_FILE,
    UPDATE_LOCK_GUARD_FILE, UPDATE_LOCK_SCHEMA_VERSION, UPDATE_RESUME_HANDOFF_FILE,
    UpdateLaunchAction, UpdateLockGuard, UpdateLockPhase, UpdateLockState, acquire_update_lock,
    check_update_lock_for_launch, commit_decision, is_activation_locked, read_update_lock_state,
    verify_preflight_fence,
};
use lock::{
    CANDIDATE_PREFLIGHT_TIMEOUT, DRAIN_SLACK, MAX_ARCHIVE_TEXT_BYTES, MAX_BINARY_BYTES,
    MAX_DECOMPRESSED_ARCHIVE_BYTES, MAX_STATE_FILE_BYTES, MAX_ZIP_CENTRAL_DIRECTORY_BYTES,
    RECOVERY_STATE_LOCK_WAIT, acquire_update_lock_probed, commit_decision_probed,
    peek_interrupted_update, reclaim_update_lock, record_preflight_pid,
};
pub use rollback::{
    BootRecovery, acquire_daemon_state_lock, recover_forward_after_commit,
    recover_interrupted_update_on_boot, resume_pending_handoff_after_rollback,
};
use rollback::{commit_activation_point, rollback_failed_activation};
#[cfg(test)]
use rollback::{record_rolled_back, restore_pre_update_database};
use staging::{name_full_disk, stage_bundle, sweep_leftovers};
