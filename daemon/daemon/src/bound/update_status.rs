use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};
use tokio::sync::oneshot;
use tonic::Status;

use crate::authz::ReadScope;
use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, issue};
use crate::updater::activate;
use crate::updater::activate::{ActivationPlan, hook_registry, registry_key, run_activation};
use crate::updater::control::{
    ActivationClaim, CompletedBackgroundStage, DESKTOP_HANDOFF_FILE, DaemonActivationOutcome,
    DesktopHandoffRecord, PendingDispatchGuard, PersistedCandidate, PersistedUpdateState,
    PostCommitArm, PostCommitJob, ReconciledHandoff, acquire_desktop_handoff_lock,
    activation_still_current, cancel_active_stage, clear_error_overlay, current_source_sha_for,
    current_target_for, current_version_for, effective_overrides, handoff_artifacts_present,
    ms_to_timestamp, publish_desktop_handoff, read_committed_state_from_path,
    read_current_schema_version, read_handoff_marker_locked, read_persisted_state,
    record_handoff_publish_error, record_runtime_error, recover_pending_desktop_handoff_locked,
    remove_handoff_file_locked, runtime_for, settle_pending_update_receipt, stage_policy_for,
    try_acquire_desktop_handoff_lock, try_begin_stage, update_ref, wait_for_post_commit,
    wait_for_shutdown, write_persisted_state,
};
use crate::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, RELEASE_SIGNING_PUBLIC_KEY_B64URL,
    verify_manifest_with,
};
use crate::updater::stage::{
    ARTIFACT_FILE_NAME, MAX_METADATA_BYTES, METADATA_FILE_NAME, PARTIAL_FILE_NAME, StageOutcome,
    StagedUpdate, UPDATES_DIR_NAME, read_file_bounded_nofollow, remove_staged_version,
    stage_background_if_enabled, verify_staged_update,
};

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
            state.active_update_id = None;
            state.pending_target = None;
            state.pending_desktop_handoff = None;
            state.last_error = failure.clone();
            state.revision += 1;
            if let Some(receipt) = state.pending_desktop_receipt.take() {
                let outcome = match failure {
                    None => Ok(update_ref(tx.env, &update_id, state.revision)),
                    Some(_) => Err(IssueCode::GateBlocked),
                };
                settle_pending_update_receipt(tx, receipt, state.revision, outcome);
            }
            write_persisted_state(tx.sql, &state)?;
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

/// Device-scoped replay pre-check matching `storage.rs::replay_receipt` so replayed calls
/// skip redundant network I/O before entering the writer transaction.
pub(crate) async fn is_replayed_request(
    daemon: &AkortDaemon,
    actor: &Actor,
    meta: Option<&v1::CommandMeta>,
) -> bool {
    let Some(request_id) = meta.map(|m| m.client_request_id.clone()) else {
        return false;
    };
    if request_id.is_empty() {
        return false;
    }
    let principal = actor.principal.clone();
    let device = actor.device.clone();
    let env = daemon.environment_id().to_owned();
    daemon
        .store
        .read_sql(move |sql| {
            let unknown_prov: Option<i64> = sql
                .query_row(
                    "SELECT 1 FROM receipts
                     WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3
                       AND provenance_unknown = 1
                     LIMIT 1",
                    params![principal, env, request_id],
                    |row| row.get(0),
                )
                .optional()?;
            if unknown_prov.is_some() {
                return Ok(true);
            }
            let exists: Option<i64> = sql
                .query_row(
                    "SELECT 1 FROM receipts
                     WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4",
                    params![principal, device, env, request_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
        .await
        .unwrap_or(false)
}

pub(crate) fn prepare_post_commit_dispatcher(daemon: &AkortDaemon) -> PostCommitArm {
    let (tx, rx) = oneshot::channel::<(PostCommitJob, PendingDispatchGuard)>();
    let state_dir = daemon.state_dir().to_path_buf();
    let db_path = daemon.store.path.clone();
    let state_lock = daemon.store.state.clone();
    let clock = daemon.clock.clone();
    let mut shutdown_rx = daemon.shutdown_tx.subscribe();

    tokio::spawn(async move {
        // If replay short-circuits or `decide` returns Err, `tx` drops without sending.
        let Ok((job, dispatch_guard)) = rx.await else {
            return;
        };
        let _dispatch_guard = dispatch_guard;
        if *shutdown_rx.borrow() {
            return;
        }

        // Acquiring `state_lock.read()` waits until `writer.command_checked` drops its write lock
        // strictly after `sql.commit()` (or rollback), then reads committed state from SQLite.
        let db_path_for_read = db_path.clone();
        let committed_res = tokio::task::spawn_blocking(move || {
            let _barrier = state_lock.read();
            drop(_barrier);
            read_committed_state_from_path(&db_path_for_read)
        })
        .await;

        let committed = match committed_res {
            Ok(Ok(committed)) => committed,
            Ok(Err(err)) => {
                if let PostCommitJob::PublishDesktopHandoff {
                    committed_rev,
                    record,
                } = job
                {
                    let dir = state_dir.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _lock = acquire_desktop_handoff_lock(&dir);
                        record_handoff_publish_error(
                            &dir,
                            committed_rev,
                            &record.update_id,
                            format!(
                                "post-commit desktop handoff read failed (will recover on read/claim): {err}"
                            ),
                        );
                    })
                    .await;
                }
                return;
            }
            Err(_) => return,
        };

        match job {
            PostCommitJob::PublishDesktopHandoff {
                committed_rev,
                record,
            } => {
                if committed.revision < committed_rev {
                    return;
                }
                let publish_dir = state_dir.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    publish_desktop_handoff(&publish_dir, &db_path, committed_rev, &record);
                })
                .await;
            }
            PostCommitJob::CleanupCancel {
                committed_rev,
                target_version,
                versions_to_clean,
            } => {
                if committed.revision < committed_rev {
                    return;
                }
                let active_cancelled =
                    cancel_active_stage(&state_dir, target_version.as_deref()).await;
                let mut all_versions = versions_to_clean;
                if let Some(v) = active_cancelled {
                    all_versions.push(v);
                }
                all_versions.sort();
                all_versions.dedup();
                for version in &all_versions {
                    let still_active = committed
                        .available
                        .as_ref()
                        .is_some_and(|c| c.version == *version)
                        || committed
                            .staged
                            .as_ref()
                            .is_some_and(|c| c.version == *version);
                    if !still_active {
                        let _ = remove_staged_version(&state_dir, version);
                    }
                }

                let cleanup_dir = state_dir.clone();
                let committed_handoff_id = committed.pending_desktop_handoff.map(|h| h.update_id);
                let _ = tokio::task::spawn_blocking(move || -> Result<(), DaemonError> {
                    let _lock = acquire_desktop_handoff_lock(&cleanup_dir)?;
                    let updates_dir = cleanup_dir.join(UPDATES_DIR_NAME);
                    // Cancelling everything owes no file a parse, so a corrupt one cannot survive.
                    if target_version.is_none() && committed_handoff_id.is_none() {
                        return remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE);
                    }
                    let Some(rec) = read_handoff_marker_locked::<DesktopHandoffRecord>(
                        &updates_dir,
                        DESKTOP_HANDOFF_FILE,
                    )?
                    else {
                        return Ok(());
                    };
                    let matches_committed_handoff =
                        committed_handoff_id.as_deref() == Some(rec.update_id.as_str());
                    let matches_cancel_target = target_version
                        .as_deref()
                        .is_none_or(|ver| rec.version == ver);
                    if !matches_committed_handoff && matches_cancel_target {
                        remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE)?;
                    }
                    Ok(())
                })
                .await;
            }
            PostCommitJob::StartBackgroundStage {
                committed_rev,
                cancel_epoch,
                verified,
                candidate,
                overrides,
            } => {
                if committed.revision < committed_rev || committed.cancel_epoch != cancel_epoch {
                    return;
                }
                let identity = candidate.identity();
                let still_wanted = committed.policy.auto_stage
                    && committed.phase == v1::UpdatePhase::Staging as i32
                    && committed
                        .available
                        .as_ref()
                        .is_some_and(|a| a.identity() == identity);
                if !still_wanted {
                    return;
                }
                let Ok((stage_guard, progress_tx, mut cancel_rx)) =
                    try_begin_stage(&state_dir, identity.clone(), cancel_epoch)
                else {
                    return;
                };
                // Release the post-commit dispatch guard once staging is registered so callers
                // waiting only on post-commit dispatch don't block on the full download, while
                // `wait_for_active_stage` observes `stage_guard`.
                drop(_dispatch_guard);

                let stage_policy = stage_policy_for(&overrides, true);
                let _stage_guard = stage_guard;
                if *shutdown_rx.borrow() || *cancel_rx.borrow() {
                    return;
                }
                let now_ms = clock.now().timestamp_millis();
                let outcome = tokio::select! {
                    res = stage_background_if_enabled(
                        &state_dir,
                        &verified,
                        &stage_policy,
                        now_ms,
                        Some(&progress_tx),
                        Some(&mut cancel_rx),
                    ) => res,
                    _ = wait_for_shutdown(&mut shutdown_rx) => return,
                };
                if *cancel_rx.borrow() || *shutdown_rx.borrow() {
                    return;
                }
                let recorded = match outcome {
                    Ok(StageOutcome::Staged(_)) => Some(Ok(candidate)),
                    Ok(StageOutcome::OptedOut) => None,
                    Err(err) => Some(Err(err.to_string())),
                };
                if let Some(outcome) = recorded {
                    runtime_for(&state_dir).inner.lock().completed_background =
                        Some(CompletedBackgroundStage {
                            identity,
                            cancel_epoch,
                            outcome,
                        });
                }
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

pub async fn get_update_status(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::GetUpdateStatusRequest,
) -> Result<v1::UpdateStatus, Status> {
    let mut persisted = daemon
        .read_sql_authorized(actor, ReadScope::OwnerOnly, read_persisted_state)
        .await?;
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
    let state_dir = daemon.state_dir().to_path_buf();
    // Best effort: a transient reconciliation error never fails status.
    let settled = match reconcile_handoff_for_status(daemon, &persisted).await {
        Some(ReconciledHandoff::AlreadyConsumed(update_id)) => {
            settle_desktop_handoff(daemon, &update_id).await.is_ok()
        }
        Some(ReconciledHandoff::Failed { update_id, error }) => {
            settle_desktop_handoff_failed(daemon, &update_id, &error)
                .await
                .is_ok()
        }
        _ => false,
    };
    if settled {
        persisted = daemon
            .read_sql_authorized(actor, ReadScope::OwnerOnly, read_persisted_state)
            .await?;
    }
    let overrides = effective_overrides(&state_dir);

    let avail_identity = persisted
        .available
        .as_ref()
        .map(PersistedCandidate::identity);

    let (active_progress, completed_bg, error_overlay) = {
        let rt = runtime_for(&state_dir);
        let guard = rt.inner.lock();
        let progress = guard.active_stage.as_ref().and_then(|s| {
            let matches = avail_identity.as_ref().is_none_or(|id| *id == s.identity)
                && s.cancel_epoch == persisted.cancel_epoch;
            matches.then(|| *s.progress_rx.borrow())
        });
        let completed = guard
            .completed_background
            .as_ref()
            .filter(|bg| {
                bg.cancel_epoch == persisted.cancel_epoch
                    && avail_identity.as_ref().is_some_and(|id| *id == bg.identity)
            })
            .cloned();
        let overlay = guard
            .last_error_overlay
            .as_ref()
            .filter(|(rev, _)| *rev == persisted.revision)
            .map(|(_, msg)| msg.clone())
            .or_else(|| {
                guard
                    .handoff_publish_error
                    .as_ref()
                    .filter(|(rev, uid, _)| {
                        *rev == persisted.revision
                            && persisted.active_update_id.as_deref() == Some(uid.as_str())
                    })
                    .map(|(_, _, msg)| msg.clone())
            });
        (progress, completed, overlay)
    };

    let mut staged = persisted.staged.clone();
    let mut last_error = persisted.last_error.or(error_overlay);
    let (phase, progress) = if let Some(live) = active_progress {
        (
            v1::UpdatePhase::Staging as i32,
            Some(v1::UpdateProgress {
                downloaded_bytes: live.downloaded_bytes,
                total_bytes: live.total_bytes,
            }),
        )
    } else if persisted.phase == v1::UpdatePhase::Staging as i32
        && let Some(bg) = completed_bg
    {
        match bg.outcome {
            Ok(candidate) => {
                let total = candidate.size_bytes;
                staged = Some(candidate);
                last_error = None;
                (
                    v1::UpdatePhase::Staged as i32,
                    Some(v1::UpdateProgress {
                        downloaded_bytes: total,
                        total_bytes: total,
                    }),
                )
            }
            Err(err) => {
                last_error = Some(err);
                (v1::UpdatePhase::Failed as i32, None)
            }
        }
    } else if persisted.phase == v1::UpdatePhase::Staging as i32
        && let Some(avail) = persisted.available.as_ref()
    {
        // Restart reconciliation: inspect staged metadata or resumable partial progress on disk.
        let version_dir = state_dir.join(UPDATES_DIR_NAME).join(&avail.version);
        let meta_path = version_dir.join(METADATA_FILE_NAME);
        let bin_path = version_dir.join(ARTIFACT_FILE_NAME);
        let part_path = version_dir.join(PARTIAL_FILE_NAME);
        let meta_matches = read_file_bounded_nofollow(&meta_path, MAX_METADATA_BYTES)
            .await
            .ok()
            .and_then(|raw| serde_json::from_slice::<StagedUpdate>(&raw).ok())
            .is_some_and(|m| {
                m.version == avail.version
                    && m.sha256 == avail.sha256
                    && m.size_bytes == avail.size_bytes
                    && m.source_sha == avail.source_sha
                    && m.target == avail.target
            })
            && std::fs::symlink_metadata(&bin_path)
                .ok()
                .is_some_and(|m| m.file_type().is_file() && m.len() == avail.size_bytes);
        if meta_matches {
            staged = Some(avail.clone());
            (
                v1::UpdatePhase::Staged as i32,
                Some(v1::UpdateProgress {
                    downloaded_bytes: avail.size_bytes,
                    total_bytes: avail.size_bytes,
                }),
            )
        } else if let Ok(part_meta) = std::fs::symlink_metadata(&part_path)
            && part_meta.file_type().is_file()
            && part_meta.len() > 0
            && part_meta.len() <= avail.size_bytes
        {
            (
                v1::UpdatePhase::Available as i32,
                Some(v1::UpdateProgress {
                    downloaded_bytes: part_meta.len(),
                    total_bytes: avail.size_bytes,
                }),
            )
        } else {
            (v1::UpdatePhase::Available as i32, None)
        }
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
        staged: staged.as_ref().map(PersistedCandidate::to_proto),
        progress,
        last_error,
        last_checked_at: persisted.last_checked_at_ms.map(ms_to_timestamp),
        active_update_id: persisted.active_update_id,
        pending_target: persisted.pending_target,
    })
}
