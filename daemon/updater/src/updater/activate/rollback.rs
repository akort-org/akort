//! Activation commit point, pre-commit rollback, boot recovery, and forward resume.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use super::{
    ActivationPlan, ActivationRuntimeHooks, BootRecoveryHooks, RECOVERY_STATE_LOCK_WAIT,
    ResumeHandoffEntry, UpdateLaunchAction, UpdateLockGuard, UpdateLockPhase, UpdateLockState,
    check_update_lock_for_launch, copy_file_durably, mark_handoff_agent_resumed, open_raw,
    open_read_only, read_resume_handoff, read_update_lock_state, reclaim_update_lock,
    reconcile_handoff_with_store, remove_if_exists, remove_resume_handoff_if_complete,
    verify_handoff_binding,
};
use crate::error::DaemonError;
use crate::file_lock::HeldFileLock;
use crate::storage::{self, DATABASE_FILE};
use crate::updater::control::{self, DaemonActivationOutcome};
use crate::updater::outcome::{OutcomeKind, UpdateOutcome};
use crate::updater::stage::fsync_dir;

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
pub(super) fn restore_pre_update_files(guard: &mut UpdateLockGuard) -> Result<(), DaemonError> {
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
pub(super) fn record_rolled_back(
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
    let sql = conn.unchecked_transaction()?;
    storage::abandon_update_resume_intents(&sql, update_id)?;
    // The files are already restored, so a state its own version cannot decode must not keep the lock.
    if let Some(defect) = defect {
        tracing::error!(
            update_id,
            reason,
            defect,
            "rolled back, but the saved updater state does not decode and was left unchanged"
        );
        let lock = read_update_lock_state(state_dir)?.filter(|lock| lock.update_id == update_id);
        let version = lock.map(|lock| lock.to_version).unwrap_or_default();
        let now_ms = chrono::Utc::now().timestamp_millis();
        UpdateOutcome::of_update(update_id, OutcomeKind::RolledBack, &version, now_ms)
            .save(&sql)?;
    } else {
        control::record_daemon_activation_outcome(
            &sql,
            update_id,
            DaemonActivationOutcome::RolledBack,
            Some(reason),
        )?;
    }
    sql.commit()?;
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
