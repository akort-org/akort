//! Transactional `UpdateService` command handlers for check, stage, apply, cancel, and policy.

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::attempt::arm_stage_attempt;
use super::manual::end_downloads;
use super::ownership::{Download, Owners, Party, Subject, may_touch};
use super::staged_files::{
    files_changed, let_go_of_replaced, permit_manual, settle_interrupted_stage,
};
use super::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, DESKTOP_HANDOFF_SCHEMA_VERSION, DesktopHandoffRecord,
    PendingDaemonActivation, PersistedCandidate, PersistedProgress, PersistedUpdateState,
    PostCommitJob, auto_check_allowed, check_expected_revision, clear_error_overlay,
    is_auto_check_request, pending_update_receipt, read_persisted_state, read_stage_attempt,
    refuse_if_daemon_activation_in_progress, settle_dropped_desktop_receipt, staged_files_are,
    update_ref,
};
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::storage::{Accepted, Decision, Tx};
use crate::updater::outcome::{refuse_unsaved, store_update_state};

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
        let refuse = |error| refuse_unsaved("read whether an update is in flight", error);
        if is_auto_check_request(&state_dir, request.meta.as_ref())
            && !auto_check_allowed(&state_dir, tx.sql, &state).map_err(refuse)?
        {
            return Err(issue(IssueCode::GateBlocked));
        }
        let owners = Owners::read(tx.sql, &state_dir, &state).map_err(refuse)?;
        let is_in_flight = may_touch(&Party::Check, &Subject::State(&owners)).is_err();
        drop(owners);
        if is_in_flight {
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());
            state.revision += 1;
            store_update_state(tx, &state)?;
            return Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "current", state.revision)),
            ));
        }
        if state.phase == v1::UpdatePhase::Staging as i32 {
            tracing::warn!(
                "a background download was left behind without an end; this check settles it"
            );
            settle_interrupted_stage(&state_dir, &mut state);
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
            clear_error_overlay(tx, &state_dir, None);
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
            is_corrupt,
            post_commit,
        } => {
            let version = candidate.version.clone();
            let identity = candidate.identity();
            let is_staged = !is_corrupt && staged_files_are(&state_dir, &identity);

            state.available = Some(candidate.clone());
            state.last_error = None;
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());
            state.revision += 1;

            if is_staged {
                state.phase = v1::UpdatePhase::Staged as i32;
                state.staged = Some(candidate.clone());
                state.progress = Some(PersistedProgress {
                    downloaded_bytes: candidate.size_bytes,
                    total_bytes: candidate.size_bytes,
                });
                store_update_state(tx, &state)?;
            } else if state.policy.auto_stage {
                let (attempt, live) = arm_stage_attempt(tx, &state_dir, &mut state, &candidate)?;
                post_commit.arm(
                    tx,
                    PostCommitJob::StartBackgroundStage {
                        attempt,
                        live,
                        verified,
                        overrides,
                    },
                );
            } else {
                let_go_of_replaced(&mut state, &identity, false);
                state.phase = v1::UpdatePhase::Available as i32;
                state.progress = None;
                store_update_state(tx, &state)?;
            }
            clear_error_overlay(tx, &state_dir, None);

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
    let mut leaves_phase = false;
    if let AdmittedUpdateOpKind::StageCompleted {
        state_dir,
        candidate,
        download,
        own_revision,
    } = &admitted.0
    {
        let identity = candidate.identity();
        let owners = Owners::read(tx.sql, state_dir, &state)
            .map_err(|error| refuse_unsaved("read who owns the update", error))?;
        // First, because an Install committed during the download also moved the revision, which would hide the reason.
        permit_manual(state_dir, &owners, state.revision, download, &identity)?;
        // Its begin transaction checked the revision it was asked for, and only what that itself wrote is no conflict.
        if *own_revision != Some(state.revision) {
            check_expected_revision(request.meta.as_ref(), state.revision)?;
        }
        let other = owners.attempt.as_ref().map(Download::of_attempt);
        let manual = Party::Manual(download, &identity);
        leaves_phase = other.is_some_and(|o| may_touch(&manual, &Subject::Download(o)).is_err());
    } else {
        check_expected_revision(request.meta.as_ref(), state.revision)?;
    }

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::StageCompleted {
            state_dir,
            candidate,
            ..
        } => {
            if !staged_files_are(&state_dir, &candidate.identity()) {
                return Err(files_changed(&state_dir, state.revision));
            }
            let version = candidate.version.clone();
            if !leaves_phase {
                state.phase = v1::UpdatePhase::Staged as i32;
                state.progress = Some(whole(&candidate));
            }
            state.staged = Some(candidate);
            state.last_error = None;
            state.revision += 1;
            store_update_state(tx, &state)?;
            clear_error_overlay(tx, &state_dir, None);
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
            if !staged_files_are(&state_dir, &candidate.identity()) {
                return Err(files_changed(&state_dir, state.revision));
            }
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
            clear_error_overlay(tx, &state_dir, None);

            post_commit.arm(
                tx,
                PostCommitJob::PublishDesktopHandoff {
                    committed_rev: state.revision,
                    record,
                },
            );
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
            if !staged_files_are(&state_dir, &candidate.identity()) {
                return Err(files_changed(&state_dir, state.revision));
            }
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
            clear_error_overlay(tx, &state_dir, None);
            Ok(Accepted::intent(
                state.revision,
                Some(update_ref(tx.env, &update_id, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

fn whole(candidate: &PersistedCandidate) -> PersistedProgress {
    PersistedProgress {
        downloaded_bytes: candidate.size_bytes,
        total_bytes: candidate.size_bytes,
    }
}

/// The phase once a cancel has removed its version and no Install or attempt is left: that of what is still saved.
fn settle_after_cancel(state: &mut PersistedUpdateState) {
    let is_phase = |phase: v1::UpdatePhase| state.phase == phase as i32;
    let keeps_phase = is_phase(v1::UpdatePhase::Staged) && state.staged.is_some()
        || (is_phase(v1::UpdatePhase::Available) || is_phase(v1::UpdatePhase::Failed))
            && state.available.is_some();
    state.active_update_id = None;
    state.pending_target = None;
    if keeps_phase {
        return;
    }
    state.last_error = None;
    let (phase, progress) = match (&state.available, &state.staged) {
        (None, None) => (v1::UpdatePhase::Idle, None),
        (Some(_), None) => (v1::UpdatePhase::Available, None),
        (_, Some(staged)) => (v1::UpdatePhase::Staged, Some(whole(staged))),
    };
    state.phase = phase as i32;
    state.progress = progress;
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
            let requested = cancelled_version.as_deref();
            let attempt = read_stage_attempt(tx.sql)
                .map_err(|error| refuse_unsaved("read the download attempt", error))?;
            let ended = end_downloads(tx, &state_dir, requested, attempt.as_ref());
            let keeps_attempt = attempt.is_some() && ended.download.attempt_id.is_none();

            if let Some(requested) = cancelled_version.as_deref() {
                let matches_state = ended.is_any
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
                    if let Some(version) = &ended.holder_version {
                        versions_to_clean.push(version.clone());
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
            let keeps_install = keeps_activation || keeps_desktop_handoff;
            if !keeps_install && !keeps_attempt {
                settle_after_cancel(&mut state);
            }
            // The epoch ends what is under way, so it stays while something of another version goes on.
            if !keeps_install && !keeps_attempt && !ended.spares_holder {
                state.cancel_epoch += 1;
            }
            state.revision += 1;
            settle_dropped_desktop_receipt(tx, &mut state);
            store_update_state(tx, &state)?;
            let pending = state.pending_desktop_handoff.as_ref();
            clear_error_overlay(tx, &state_dir, pending.map(|h| h.update_id.as_str()));

            post_commit.arm(
                tx,
                PostCommitJob::CleanupCancel {
                    download: ended.download,
                    target_version: cancelled_version.clone(),
                    versions_to_clean,
                },
            );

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
            clear_error_overlay(tx, &state_dir, None);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "policy", state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}
