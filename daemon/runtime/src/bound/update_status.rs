use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_authz::authz::{ReadScope, UnknownBridge};
use akort_daemon_updater::updater::activate::{
    self, ActivationPlan, hook_registry, registry_key, run_activation,
};
use akort_daemon_updater::updater::control::{
    ActivationClaim, DaemonActivationOutcome, PendingDispatchGuard, PersistedCandidate,
    PersistedUpdateState, PostCommitArm, PostCommitJob, ReconciledHandoff,
    acquire_desktop_handoff_lock, activation_still_current, clear_error_overlay,
    current_source_sha_for, current_target_for, current_version_for, effective_overrides,
    handoff_artifacts_present, ms_to_timestamp, publish_desktop_handoff,
    read_committed_state_from_path, read_current_schema_version, read_persisted_state,
    read_stage_attempt, record_handoff_publish_error, record_runtime_error,
    recover_pending_desktop_handoff_locked, runtime_for, settle_pending_update_receipt,
    try_acquire_desktop_handoff_lock, update_ref, wait_for_post_commit,
};
use akort_daemon_updater::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, RELEASE_SIGNING_PUBLIC_KEY_B64URL,
    verify_manifest_with,
};
use akort_daemon_updater::updater::outcome::{
    OutcomeKind, UpdateOutcome, refuse_unsaved, store_update_state,
};
use akort_daemon_updater::updater::stage::{
    StageProgress, StagedUpdate, UPDATES_DIR_NAME, verify_staged_update,
};
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use tokio::sync::oneshot;
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, issue};
use crate::storage::Projection;

mod background;
mod cleanup;

use background::BackgroundStage;
use cleanup::CancelCleanup;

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

/// Settles `UpdatePhase::Applying` back to `Idle` once the desktop supervisor finishes swapping
/// the UI binary for `update_id`, completing its `ApplyUpdate` receipt.
pub async fn settle_desktop_handoff(
    daemon: &AkortDaemon,
    update_id: &str,
) -> Result<bool, DaemonError> {
    settle_desktop_apply(daemon, update_id, None).await
}

/// Settles a desktop apply the supervisor could not swap to `UpdatePhase::Failed`, failing its receipt.
pub async fn settle_desktop_handoff_failed(
    daemon: &AkortDaemon,
    update_id: &str,
    reason: &str,
) -> Result<bool, DaemonError> {
    settle_desktop_apply(daemon, update_id, Some(reason.to_owned())).await
}

async fn settle_desktop_apply(
    daemon: &AkortDaemon,
    update_id: &str,
    failure: Option<String>,
) -> Result<bool, DaemonError> {
    let update_id = update_id.to_owned();
    let state_dir = daemon.state_dir().to_path_buf();
    let settled = daemon
        .host(move |tx| {
            let mut state =
                read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
            if state.active_update_id.as_deref() != Some(update_id.as_str())
                || state.pending_target != Some(v1::UpdateApplyTarget::DesktopOnly as i32)
            {
                return Ok(false);
            }
            state.phase = if failure.is_some() {
                v1::UpdatePhase::Failed as i32
            } else {
                v1::UpdatePhase::Idle as i32
            };
            let kind = match failure {
                Some(_) => OutcomeKind::Failed,
                None => OutcomeKind::Installed,
            };
            let handoff = state.pending_desktop_handoff.take();
            let version = handoff.as_ref().map(|handoff| handoff.version.as_str());
            UpdateOutcome::of_update(&update_id, kind, version, tx.now.timestamp_millis())
                .save(tx.sql)
                .map_err(|error| refuse_unsaved("save the outcome of a desktop update", error))?;
            state.active_update_id = None;
            state.pending_target = None;
            state.last_error = failure.clone();
            state.revision += 1;
            if let Some(receipt) = state.pending_desktop_receipt.take() {
                let outcome = match failure {
                    None => Ok(update_ref(tx.env, &update_id, state.revision)),
                    Some(_) => Err(IssueCode::GateBlocked),
                };
                settle_pending_update_receipt(tx, receipt, state.revision, outcome);
            }
            store_update_state(tx, &state)?;
            clear_error_overlay(&state_dir);
            Ok(true)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .map_err(DaemonError::from)?;
    Ok(settled)
}

/// Idempotently dispatches a committed daemon activation intent to `updater::activate::begin_daemon_activation`
/// after re-verifying both the signed manifest and the on-disk artifact digest.
pub async fn dispatch_pending_activation(
    daemon: &AkortDaemon,
) -> Result<Option<String>, DaemonError> {
    let state_dir = daemon.state_dir().to_path_buf();
    wait_for_post_commit(&state_dir).await;

    let (persisted, schema_version) = daemon
        .store
        .read_sql(|sql| {
            Ok((
                read_persisted_state(sql)?,
                read_current_schema_version(sql)?,
            ))
        })
        .await?;

    let Some(pending) = persisted.pending_daemon_activation else {
        return Ok(None);
    };
    if persisted.pending_target != Some(v1::UpdateApplyTarget::Daemon as i32) {
        return Ok(None);
    }
    let Some(claim) = ActivationClaim::reserve(&state_dir, &pending.update_id) else {
        return Ok(None);
    };

    let overrides = effective_overrides(&state_dir);
    let verify_result: Result<(v1::UpdateDrainMode, StagedUpdate), DaemonError> = async {
        let drain_mode = v1::UpdateDrainMode::try_from(pending.drain_mode).map_err(|_| {
            DaemonError::Invalid(format!(
                "pending daemon activation has unknown drain mode {}",
                pending.drain_mode
            ))
        })?;
        let target = current_target_for(&overrides)?;
        let pubkey = overrides
            .public_key_b64url
            .as_deref()
            .unwrap_or(RELEASE_SIGNING_PUBLIC_KEY_B64URL);
        let verify_opts = ManifestVerifyOptions {
            public_key_b64url: pubkey,
            current_version: current_version_for(&overrides),
            current_schema_version: schema_version,
            target: &target,
            allow_http_loopback: overrides.allow_http_loopback,
            allow_same_version: false,
            max_artifact_bytes: overrides.max_stage_bytes.unwrap_or(MAX_ARTIFACT_SIZE_BYTES),
        };
        let verified = verify_manifest_with(pending.signed_manifest_json.as_bytes(), &verify_opts)?;
        if verified.manifest.version != pending.version
            || verified.manifest.source_sha != pending.source_sha
            || verified.manifest.min_schema_version != pending.min_schema_version
            || verified.target != pending.target
            || verified.artifact.sha256 != pending.sha256
            || verified.artifact.size_bytes != pending.size_bytes
        {
            return Err(DaemonError::QuarantineRejected(
                "pending daemon activation does not match signed manifest".into(),
            ));
        }
        let staged = verify_staged_update(
            &state_dir,
            &verified.manifest.version,
            &verified.artifact.sha256,
            verified.artifact.size_bytes,
        )
        .await?;
        Ok((drain_mode, staged))
    }
    .await;

    let (drain_mode, staged) = match verify_result {
        Ok(verified) => verified,
        Err(err) => {
            fail_daemon_activation(daemon, &pending.update_id, persisted.revision, &err).await;
            return Err(err);
        }
    };

    // Re-checked in a writer transaction so a CancelUpdate either committed first or sees this claim.
    let update_id = pending.update_id.clone();
    let cancel_epoch = persisted.cancel_epoch;
    let still_current = daemon
        .host(move |tx| {
            let state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
            Ok(activation_still_current(&state, &update_id, cancel_epoch))
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .map_err(DaemonError::from)?;
    if !still_current {
        return Ok(None);
    }

    let plan = ActivationPlan {
        update_id: pending.update_id.clone(),
        version: staged.version,
        from_version: current_version_for(&overrides).to_owned(),
        drain_mode,
        drain_grace_secs: pending.grace_secs,
        staged_sha256: staged.sha256,
        artifact_path: staged.artifact_path,
        state_dir: state_dir.clone(),
    };
    let dispatch_res = match overrides.activation_hook {
        Some(hook) => hook(plan),
        None => begin_daemon_activation(daemon, plan).await,
    };
    match dispatch_res {
        Ok(()) => {
            claim.keep();
            Ok(Some(pending.update_id))
        }
        Err(err) => {
            fail_daemon_activation(daemon, &pending.update_id, persisted.revision, &err).await;
            drop(claim);
            Err(err)
        }
    }
}

/// Durably fails an activation that never reached the update lock, so `phase` never sticks in `Draining`.
async fn fail_daemon_activation(
    daemon: &AkortDaemon,
    update_id: &str,
    base_revision: u64,
    err: &DaemonError,
) {
    let state_dir = daemon.state_dir();
    record_runtime_error(state_dir, base_revision, err.to_string());
    // A lock naming this update owns its outcome: boot recovery rolls it back or forward.
    match activate::read_update_lock_state(state_dir) {
        Ok(None) => {}
        Ok(Some(lock)) if lock.update_id != update_id => {}
        _ => return,
    }
    if let Err(record) = daemon
        .record_daemon_activation_outcome(
            update_id,
            DaemonActivationOutcome::Failed,
            Some(err.to_string()),
        )
        .await
    {
        tracing::warn!(%update_id, error = %record, "could not record the failed daemon activation");
    }
}

/// Lets a replayed call skip network I/O; on a failed check the writer transaction still finds the replay.
pub(crate) async fn is_replayed_request(
    daemon: &AkortDaemon,
    actor: &Actor,
    meta: Option<&v1::CommandMeta>,
) -> bool {
    let Some(request_id) = meta
        .map(|m| m.client_request_id.as_str())
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    match daemon.has_receipt_for_request(actor, request_id).await {
        Ok(replayed) => replayed,
        Err(error) => {
            tracing::warn!(%request_id, %error, "could not check for a replayed update request");
            false
        }
    }
}

/// The saved state once the transaction that armed a job has committed or rolled back.
async fn committed_state(
    state_lock: Arc<Projection>,
    db_path: PathBuf,
) -> Result<PersistedUpdateState, DaemonError> {
    let read = move || {
        // The writer holds this lock until its transaction has ended.
        drop(state_lock.read());
        read_committed_state_from_path(&db_path)
    };
    let joined = tokio::task::spawn_blocking(read).await;
    joined.map_err(|error| DaemonError::Invalid(format!("state read task failed: {error}")))?
}

pub(crate) fn prepare_post_commit_dispatcher(daemon: &AkortDaemon) -> PostCommitArm {
    let (tx, rx) = oneshot::channel::<(PostCommitJob, PendingDispatchGuard)>();
    let state_dir = daemon.state_dir().to_path_buf();
    let db_path = daemon.store.path.clone();
    let state_lock = daemon.store.state.clone();
    let clock = daemon.clock.clone();
    let shutdown_rx = daemon.shutdown_receiver();
    let weak = daemon.self_weak().unwrap_or_default();

    tokio::spawn(async move {
        // If replay short-circuits or `decide` returns Err, `tx` drops without sending.
        let Ok((job, dispatch)) = rx.await else {
            return;
        };
        if *shutdown_rx.borrow() {
            return;
        }
        match job {
            PostCommitJob::PublishDesktopHandoff {
                committed_rev,
                record,
            } => {
                let _dispatch = dispatch;
                let committed = committed_state(state_lock, db_path.clone()).await;
                let _ = tokio::task::spawn_blocking(move || match committed {
                    Ok(committed) if committed.revision < committed_rev => {}
                    Ok(_) => publish_desktop_handoff(&state_dir, &db_path, committed_rev, &record),
                    Err(err) => {
                        let _lock = acquire_desktop_handoff_lock(&state_dir);
                        record_handoff_publish_error(
                            &state_dir,
                            committed_rev,
                            &record.update_id,
                            format!(
                                "post-commit desktop handoff read failed (will recover on read/claim): {err}"
                            ),
                        );
                    }
                })
                .await;
            }
            PostCommitJob::CleanupCancel {
                committed_rev,
                download,
                target_version,
                versions_to_clean,
            } => {
                let committed = committed_state(state_lock, db_path.clone()).await;
                let cleanup = CancelCleanup {
                    daemon: weak,
                    state_dir,
                    db_path,
                    download,
                    target_version,
                    versions: versions_to_clean,
                };
                let is_committed = |state: &PersistedUpdateState| state.revision >= committed_rev;
                let committed = committed.map(|state| Some(state).filter(is_committed));
                cleanup.run(committed, dispatch).await;
            }
            PostCommitJob::StartBackgroundStage {
                attempt,
                live,
                verified,
                overrides,
            } => {
                let stage = BackgroundStage {
                    daemon: weak,
                    state_dir,
                    clock,
                    shutdown_rx,
                    attempt,
                    verified,
                    overrides,
                };
                stage.run(live, dispatch).await;
            }
        }
    });

    PostCommitArm {
        state_dir: daemon.state_dir().to_path_buf(),
        tx,
    }
}

/// Reconciles the handoff only if its lock is free right now, so status never waits on a claimer.
async fn reconcile_handoff_for_status(
    daemon: &AkortDaemon,
    persisted: &PersistedUpdateState,
) -> Option<ReconciledHandoff> {
    let state_dir = daemon.state_dir().to_path_buf();
    let db_path = daemon.store.path.clone();
    let pending = persisted.pending_desktop_handoff.is_some();
    tokio::task::spawn_blocking(move || {
        if !pending && !handoff_artifacts_present(&state_dir.join(UPDATES_DIR_NAME)) {
            return None;
        }
        let _lock = try_acquire_desktop_handoff_lock(&state_dir).ok()??;
        recover_pending_desktop_handoff_locked(&state_dir, &db_path).ok()
    })
    .await
    .ok()
    .flatten()
}

/// The saved state and what the updater's runtime shows of it at the same moment.
struct Observed {
    persisted: PersistedUpdateState,
    /// The download that has the slot, if it is the one this state is about.
    live: Option<StageProgress>,
    /// An error only the runtime knows, if it belongs to this revision.
    error: Option<String>,
}

/// Reads both under the projection's lock, so no commit can fall between them and pair an old state with a newer slot.
async fn observe(daemon: &AkortDaemon, actor: &Actor) -> Result<Observed, Status> {
    let runtime = runtime_for(daemon.state_dir());
    let read = move |sql: &rusqlite::Connection| {
        let persisted = read_persisted_state(sql)?;
        let attempt = read_stage_attempt(sql)?;
        let inner = runtime.inner.lock();
        let available = persisted
            .available
            .as_ref()
            .map(PersistedCandidate::identity);
        let holder = inner.active_stage.as_ref();
        let live = holder.filter(|holder| match holder.attempt_id.as_deref() {
            Some(id) => attempt.as_ref().is_some_and(|a| a.attempt_id == id),
            None => {
                available.as_ref().is_none_or(|id| *id == holder.identity)
                    && holder.cancel_epoch == persisted.cancel_epoch
            }
        });
        let live = live.map(|holder| *holder.progress_rx.borrow());
        let command = inner.last_error_overlay.as_ref();
        let command = command.filter(|(revision, _)| *revision == persisted.revision);
        let publish = inner.handoff_publish_error.as_ref();
        let publish = publish.filter(|(revision, update_id, _)| {
            *revision == persisted.revision
                && persisted.active_update_id.as_deref() == Some(update_id.as_str())
        });
        let error = command
            .map(|(_, message)| message.clone())
            .or_else(|| publish.map(|(_, _, message)| message.clone()));
        drop(inner);
        Ok::<_, DaemonError>(Observed {
            persisted,
            live,
            error,
        })
    };
    daemon
        .read_pinned(
            actor,
            ReadScope::OwnerOnly,
            UnknownBridge::Unauthenticated,
            move |_, _, sql| read(sql).map_err(Status::from),
            |observed, _| Ok(observed),
        )
        .await
}

pub async fn get_update_status(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::GetUpdateStatusRequest,
) -> Result<v1::UpdateStatus, Status> {
    let mut observed = observe(daemon, actor).await?;
    if let Some(target) = request.target.as_ref()
        && !target.environment_id.is_empty()
        && target.environment_id != daemon.environment_id()
    {
        return Err(DaemonError::Invalid(format!(
            "target environment_id {:?} does not match daemon environment {:?}",
            target.environment_id,
            daemon.environment_id()
        ))
        .into());
    }

    // Status never queues behind post-commit work or a held handoff lock; the overlay and cancel_epoch reconcile it.
    let reconciled = reconcile_handoff_for_status(daemon, &observed.persisted).await;
    let is_reconciled = reconciled.is_some();
    match reconciled {
        Some(ReconciledHandoff::AlreadyConsumed(update_id)) => {
            if let Err(error) = settle_desktop_handoff(daemon, &update_id).await {
                tracing::warn!(%update_id, %error, "a finished desktop update is not settled yet");
            }
        }
        Some(ReconciledHandoff::Failed { update_id, error }) => {
            if let Err(error) = settle_desktop_handoff_failed(daemon, &update_id, &error).await {
                tracing::warn!(%update_id, %error, "a failed desktop update is not settled yet");
            }
        }
        _ => {}
    }
    // The reconciliation may have repaired an error of the runtime or settled the state.
    if is_reconciled {
        observed = observe(daemon, actor).await?;
    }
    let Observed {
        persisted,
        live,
        error,
    } = observed;
    let overrides = effective_overrides(daemon.state_dir());
    let last_error = persisted.last_error.or(error);
    let (phase, progress) = if let Some(live) = live {
        (
            v1::UpdatePhase::Staging as i32,
            Some(v1::UpdateProgress {
                downloaded_bytes: live.downloaded_bytes,
                total_bytes: live.total_bytes,
            }),
        )
    } else {
        (
            persisted.phase,
            persisted.progress.map(|p| v1::UpdateProgress {
                downloaded_bytes: p.downloaded_bytes,
                total_bytes: p.total_bytes,
            }),
        )
    };

    Ok(v1::UpdateStatus {
        current_version: current_version_for(&overrides).to_owned(),
        current_source_sha: current_source_sha_for(&overrides).to_owned(),
        phase: Some(phase),
        policy: Some(persisted.policy.to_proto()),
        available: persisted
            .available
            .as_ref()
            .map(PersistedCandidate::to_proto),
        staged: persisted.staged.as_ref().map(PersistedCandidate::to_proto),
        progress,
        last_error,
        last_checked_at: persisted.last_checked_at_ms.map(ms_to_timestamp),
        active_update_id: persisted.active_update_id,
        pending_target: persisted.pending_target,
    })
}
