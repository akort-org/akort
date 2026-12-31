//! Transactional `UpdateService` command handlers for check, stage, apply, cancel, and policy.

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, DESKTOP_HANDOFF_SCHEMA_VERSION, DesktopHandoffRecord,
    PendingDaemonActivation, PersistedProgress, PostCommitJob, auto_check_allowed,
    check_expected_revision, clear_error_overlay, clear_runtime_stage_state, is_auto_check_request,
    pending_update_receipt, read_persisted_state, refuse_download_during_install,
    refuse_if_daemon_activation_in_progress, refuse_install_during_download, runtime_for,
    settle_dropped_desktop_receipt, store_update_state, update_in_flight, update_ref,
};
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub fn check_for_update(
    tx: &mut Tx,
    request: &v1::CheckForUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    let state_dir = match &admitted.0 {
        AdmittedUpdateOpKind::CheckUpToDate { state_dir }
        | AdmittedUpdateOpKind::CheckAvailable { state_dir, .. } => Some(state_dir.clone()),
        _ => None,
    };
    if let Some(state_dir) = state_dir {
        // The owner may have disabled auto-check, or an update started, while the manifest fetch was in flight.
        if is_auto_check_request(&state_dir, request.meta.as_ref()) && !auto_check_allowed(&state) {
            return Err(issue(IssueCode::GateBlocked));
        }
        if update_in_flight(&state) {
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());
            state.revision += 1;
            store_update_state(tx, &state)?;
            return Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "current", state.revision)),
            ));
        }
    }

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::CheckUpToDate { state_dir } => {
            state.phase = v1::UpdatePhase::Idle as i32;
            state.available = None;
            state.last_error = None;
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());
            state.revision += 1;
            store_update_state(tx, &state)?;
            clear_error_overlay(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "current", state.revision)),
            ))
        }
        AdmittedUpdateOpKind::CheckAvailable {
            state_dir,
            verified,
            candidate,
            overrides,
            already_staged,
            post_commit,
        } => {
            let version = candidate.version.clone();
            let identity = candidate.identity();
            let cancel_epoch = state.cancel_epoch;

            // Preserve matching in-flight or already-completed background staging across repeated checks.
            let (same_stage_active, same_bg_completed) = {
                let rt = runtime_for(&state_dir);
                let guard = rt.inner.lock();
                let active = guard
                    .active_stage
                    .as_ref()
                    .is_some_and(|s| s.identity == identity && s.cancel_epoch == cancel_epoch);
                let completed = guard.completed_background.as_ref().is_some_and(|bg| {
                    bg.identity == identity && bg.cancel_epoch == cancel_epoch && bg.outcome.is_ok()
                });
                (active, completed)
            };

            state.available = Some(candidate.clone());
            state.last_error = None;
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());

            let should_arm_background = if already_staged || same_bg_completed {
                state.phase = v1::UpdatePhase::Staged as i32;
                state.staged = Some(candidate.clone());
                state.progress = Some(PersistedProgress {
                    downloaded_bytes: candidate.size_bytes,
                    total_bytes: candidate.size_bytes,
                });
                false
            } else if same_stage_active {
                state.phase = v1::UpdatePhase::Staging as i32;
                false
            } else if state.policy.auto_stage {
                state.phase = v1::UpdatePhase::Staging as i32;
                state.progress = Some(PersistedProgress {
                    downloaded_bytes: 0,
                    total_bytes: candidate.size_bytes,
                });
                true
            } else {
                state.phase = v1::UpdatePhase::Available as i32;
                state.progress = None;
                false
            };

            state.revision += 1;
            store_update_state(tx, &state)?;
            clear_error_overlay(&state_dir);

            if should_arm_background {
                post_commit.arm(PostCommitJob::StartBackgroundStage {
                    committed_rev: state.revision,
                    cancel_epoch,
                    verified,
                    candidate,
                    overrides,
                });
            }

            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, &version, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn stage_update(
    tx: &mut Tx,
    request: &v1::StageUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    // Before the revision check, which would hide the reason: an Install moves the revision too.
    if !matches!(admitted.0, AdmittedUpdateOpKind::Replay) {
        refuse_download_during_install(tx.sql, &state)?;
    }
    if let AdmittedUpdateOpKind::Rejected(rej) = admitted.0 {
        // The state may have moved on since the admission, and a retry needs its revision of now.
        let is_conflict = rej.code() == Some(IssueCode::RevisionConflict);
        return Err(if is_conflict {
            revision_conflict(state.revision)
        } else {
            rej
        });
    }
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::StageCompleted {
            state_dir,
            candidate,
            size_bytes,
            cancel_epoch,
        } => {
            let identity = candidate.identity();
            let still_live = state.cancel_epoch == cancel_epoch
                && (state
                    .available
                    .as_ref()
                    .is_some_and(|c| c.identity() == identity)
                    || state
                        .staged
                        .as_ref()
                        .is_some_and(|c| c.identity() == identity));
            if !still_live {
                return Err(not_found());
            }
            let version = candidate.version.clone();
            state.phase = v1::UpdatePhase::Staged as i32;
            state.staged = Some(candidate);
            state.progress = Some(PersistedProgress {
                downloaded_bytes: size_bytes,
                total_bytes: size_bytes,
            });
            state.last_error = None;
            state.revision += 1;
            store_update_state(tx, &state)?;
            clear_error_overlay(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, &version, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn apply_update(
    tx: &mut Tx,
    request: &v1::ApplyUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::ApplyDesktopReady {
            state_dir,
            candidate,
            artifact_path,
            stage_mark,
            post_commit,
        } => {
            let version_matches = state
                .staged
                .as_ref()
                .is_some_and(|c| c.identity() == candidate.identity())
                || state
                    .available
                    .as_ref()
                    .is_some_and(|c| c.identity() == candidate.identity());
            if !version_matches {
                return Err(not_found());
            }
            refuse_if_daemon_activation_in_progress(&state_dir, &state)?;
            refuse_install_during_download(&state_dir, &candidate.version, Some(stage_mark))?;
            let update_id = format!("upd-{}", uuid::Uuid::now_v7());
            let record = DesktopHandoffRecord {
                schema_version: DESKTOP_HANDOFF_SCHEMA_VERSION,
                update_id: update_id.clone(),
                version: candidate.version.clone(),
                source_sha: candidate.source_sha.clone(),
                min_schema_version: candidate.min_schema_version,
                target: candidate.target.clone(),
                sha256: candidate.sha256.clone(),
                size_bytes: candidate.size_bytes,
                artifact_path,
                requested_at_ms: tx.now.timestamp_millis(),
                daemon_disruption: false,
                signed_manifest_json: candidate.signed_manifest_json.clone(),
            };
            state.staged = Some(candidate);
            state.phase = v1::UpdatePhase::Applying as i32;
            state.active_update_id = Some(update_id.clone());
            state.pending_target = Some(v1::UpdateApplyTarget::DesktopOnly as i32);
            state.pending_desktop_handoff = None;
            state.pending_daemon_activation = None;
            state.last_error = None;
            state.revision += 1;
            settle_dropped_desktop_receipt(tx, &mut state);
            state.pending_desktop_handoff = Some(record.clone());
            state.pending_desktop_receipt = Some(pending_update_receipt(tx, request.meta.as_ref()));
            store_update_state(tx, &state)?;
            clear_error_overlay(&state_dir);

            post_commit.arm(PostCommitJob::PublishDesktopHandoff {
                committed_rev: state.revision,
                record,
            });
            Ok(Accepted::intent(
                state.revision,
                Some(update_ref(tx.env, &update_id, state.revision)),
            ))
        }
        AdmittedUpdateOpKind::ApplyDaemonReady {
            state_dir,
            candidate,
            drain_mode,
            grace_secs,
            stage_mark,
        } => {
            let version_matches = state
                .staged
                .as_ref()
                .is_some_and(|c| c.identity() == candidate.identity())
                || state
                    .available
                    .as_ref()
                    .is_some_and(|c| c.identity() == candidate.identity());
            if !version_matches {
                return Err(not_found());
            }
            refuse_if_daemon_activation_in_progress(&state_dir, &state)?;
            refuse_install_during_download(&state_dir, &candidate.version, Some(stage_mark))?;
            let update_id = format!("upd-{}", uuid::Uuid::now_v7());
            let pending = PendingDaemonActivation {
                update_id: update_id.clone(),
                version: candidate.version.clone(),
                source_sha: candidate.source_sha.clone(),
                min_schema_version: candidate.min_schema_version,
                target: candidate.target.clone(),
                sha256: candidate.sha256.clone(),
                size_bytes: candidate.size_bytes,
                drain_mode,
                grace_secs,
                requested_at_ms: tx.now.timestamp_millis(),
                signed_manifest_json: candidate.signed_manifest_json.clone(),
            };
            state.staged = Some(candidate);
            state.phase = v1::UpdatePhase::Draining as i32;
            state.active_update_id = Some(update_id.clone());
            state.pending_target = Some(v1::UpdateApplyTarget::Daemon as i32);
            state.pending_desktop_handoff = None;
            state.pending_daemon_activation = Some(pending);
            state.last_error = None;
            state.revision += 1;
            settle_dropped_desktop_receipt(tx, &mut state);
            store_update_state(tx, &state)?;
            clear_error_overlay(&state_dir);
            Ok(Accepted::intent(
                state.revision,
                Some(update_ref(tx.env, &update_id, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn cancel_update(
    tx: &mut Tx,
    request: &v1::CancelUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::CancelReady {
            state_dir,
            cancelled_version,
            post_commit,
        } => {
            let active_version = {
                let rt = runtime_for(&state_dir);
                let guard = rt.inner.lock();
                guard
                    .active_stage
                    .as_ref()
                    .map(|s| s.identity.version.clone())
            };

            if let Some(requested) = cancelled_version.as_deref() {
                let matches_state = active_version.as_deref() == Some(requested)
                    || state
                        .staged
                        .as_ref()
                        .is_some_and(|c| c.version == requested)
                    || state
                        .available
                        .as_ref()
                        .is_some_and(|c| c.version == requested)
                    || state
                        .pending_desktop_handoff
                        .as_ref()
                        .is_some_and(|h| h.version == requested);
                if !matches_state {
                    return Err(not_found());
                }
            }

            let activation_version = state
                .pending_daemon_activation
                .as_ref()
                .map(|a| a.version.clone());
            let activation_active =
                activation_version.is_some() || state.phase == v1::UpdatePhase::Draining as i32;
            let clears_activation = activation_active
                && cancelled_version
                    .as_deref()
                    .is_none_or(|requested| activation_version.as_deref() == Some(requested));
            if clears_activation {
                refuse_if_daemon_activation_in_progress(&state_dir, &state)?;
            }
            // Cancelling another version must leave the active daemon update, its phase and its epoch intact.
            let keeps_activation = activation_active && !clears_activation;

            let mut versions_to_clean = Vec::new();
            match cancelled_version.as_deref() {
                None => {
                    if let Some(v) = active_version {
                        versions_to_clean.push(v);
                    }
                    if let Some(c) = state.available.take() {
                        versions_to_clean.push(c.version);
                    }
                    if let Some(c) = state.staged.take() {
                        versions_to_clean.push(c.version);
                    }
                    state.pending_desktop_handoff = None;
                    state.pending_daemon_activation = None;
                }
                Some(ver) => {
                    versions_to_clean.push(ver.to_owned());
                    if state.available.as_ref().is_some_and(|c| c.version == ver) {
                        state.available = None;
                    }
                    if state.staged.as_ref().is_some_and(|c| c.version == ver) {
                        state.staged = None;
                    }
                    if state
                        .pending_desktop_handoff
                        .as_ref()
                        .is_some_and(|h| h.version == ver)
                    {
                        state.pending_desktop_handoff = None;
                    }
                    if state
                        .pending_daemon_activation
                        .as_ref()
                        .is_some_and(|a| a.version == ver)
                    {
                        state.pending_daemon_activation = None;
                    }
                }
            }
            versions_to_clean.sort();
            versions_to_clean.dedup();

            // A surviving desktop handoff, like a surviving activation, keeps its update's phase, id and target.
            let keeps_desktop_handoff = state.pending_desktop_handoff.is_some();
            if !keeps_activation && !keeps_desktop_handoff {
                state.phase = v1::UpdatePhase::Idle as i32;
                state.progress = None;
                state.active_update_id = None;
                state.pending_target = None;
                state.last_error = None;
            }
            if !keeps_activation {
                state.cancel_epoch += 1;
            }
            state.revision += 1;
            settle_dropped_desktop_receipt(tx, &mut state);
            store_update_state(tx, &state)?;
            clear_runtime_stage_state(
                &state_dir,
                state
                    .pending_desktop_handoff
                    .as_ref()
                    .map(|h| h.update_id.as_str()),
            );

            post_commit.arm(PostCommitJob::CleanupCancel {
                committed_rev: state.revision,
                target_version: cancelled_version.clone(),
                versions_to_clean,
            });

            let id = cancelled_version.as_deref().unwrap_or("active");
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, id, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn set_update_policy(
    tx: &mut Tx,
    request: &v1::SetUpdatePolicyRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::PolicyUpdated { state_dir, policy } => {
            state.policy = policy;
            state.revision += 1;
            store_update_state(tx, &state)?;
            clear_error_overlay(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "policy", state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}
