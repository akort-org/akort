use std::path::Path;
use std::sync::Arc;

use akort_daemon_updater::updater::control::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, CANCEL_WAIT_TIMEOUT, CommitProof,
    DEFAULT_BETA_MANIFEST_URL, DEFAULT_STABLE_MANIFEST_URL, DownloadBy, MAX_DRAIN_GRACE_SECS,
    ManualDownload, PersistedCandidate, PersistedPolicy, SlotTaken, UpdaterGate,
    begin_manual_stage, check_expected_revision, current_target_for, current_version_for,
    effective_overrides, read_current_schema_version, read_persisted_state,
    recheck_candidate_policy, record_runtime_error, stage_policy_for, staged_files_are,
    try_begin_stage, wait_for_prior_commands, wait_for_shutdown,
};
use akort_daemon_updater::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, MAX_MANIFEST_BYTES, ManifestVerifyOptions,
    RELEASE_SIGNING_PUBLIC_KEY_B64URL, parse_verifying_key, validate_safe_version,
    validate_update_url, verify_manifest_with,
};
use akort_daemon_updater::updater::stage::{
    DEFAULT_REQUEST_TIMEOUT, StagedUpdate, fetch_bytes_capped, stage_candidate,
    verify_staged_update,
};
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::bound::update_status::{is_replayed_request, prepare_post_commit_dispatcher};
use crate::daemon::{Actor, AkortDaemon};
use crate::error::{invalid, issue, not_found};

pub(crate) async fn admit_check_for_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CheckForUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }

    let state_dir = daemon.state_dir().to_path_buf();
    wait_for_prior_commands(&state_dir).await;

    let (persisted, schema_version) = match daemon
        .store
        .read_sql(|sql| {
            Ok((
                read_persisted_state(sql)?,
                read_current_schema_version(sql)?,
            ))
        })
        .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if let Err(rej) = check_expected_revision(request.meta.as_ref(), persisted.revision) {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej));
    }

    let overrides = effective_overrides(&state_dir);
    let pubkey = overrides
        .public_key_b64url
        .as_deref()
        .unwrap_or(RELEASE_SIGNING_PUBLIC_KEY_B64URL);
    if let Err(err) = parse_verifying_key(pubkey) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
            IssueCode::GateBlocked,
        )));
    }

    let url = match request
        .manifest_url
        .as_deref()
        .or(persisted.policy.manifest_url.as_deref())
    {
        Some(custom) => custom.to_owned(),
        None => match v1::UpdateChannel::try_from(persisted.policy.channel) {
            Ok(v1::UpdateChannel::Beta) => DEFAULT_BETA_MANIFEST_URL.to_owned(),
            _ => DEFAULT_STABLE_MANIFEST_URL.to_owned(),
        },
    };

    if let Err(err) = validate_update_url(&url, overrides.allow_http_loopback) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let target = match current_target_for(&overrides) {
        Ok(t) => t,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    let raw = match fetch_bytes_capped(
        &url,
        MAX_MANIFEST_BYTES,
        overrides.allow_http_loopback,
        &overrides.extra_root_certs_der,
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::ProviderFailure,
            )));
        }
    };

    let signed_manifest_json = match String::from_utf8(raw.clone()) {
        Ok(text) => text,
        Err(_) => {
            record_runtime_error(
                &state_dir,
                persisted.revision,
                "release manifest is not valid UTF-8",
            );
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    let verify_opts = ManifestVerifyOptions {
        public_key_b64url: pubkey,
        current_version: current_version_for(&overrides),
        current_schema_version: schema_version,
        target: &target,
        allow_http_loopback: overrides.allow_http_loopback,
        allow_same_version: true,
        max_artifact_bytes: overrides.max_stage_bytes.unwrap_or(MAX_ARTIFACT_SIZE_BYTES),
    };
    let verified = match verify_manifest_with(&raw, &verify_opts) {
        Ok(v) => v,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if !verified.is_newer {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::CheckUpToDate { state_dir });
    }

    let candidate = PersistedCandidate::from_verified(&verified, signed_manifest_json);
    // Only the transaction decides what is staged; it cannot hash, so it is told of files that only look right.
    let is_corrupt = staged_files_are(&state_dir, &candidate.identity())
        && verify_staged_update(
            &state_dir,
            &candidate.version,
            &candidate.sha256,
            candidate.size_bytes,
        )
        .await
        .is_err();
    UpdaterGate::pass(overrides.files_verified_gate.as_ref()).await;

    let post_commit = prepare_post_commit_dispatcher(daemon);
    AdmittedUpdateOp(AdmittedUpdateOpKind::CheckAvailable {
        state_dir,
        verified: Box::new(verified),
        candidate,
        overrides: Box::new(overrides),
        is_corrupt,
        post_commit,
    })
}

pub(crate) async fn admit_stage_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::StageUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    if validate_safe_version(&request.version).is_err() {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let state_dir = daemon.state_dir().to_path_buf();
    wait_for_prior_commands(&state_dir).await;

    // Registered before the read, which waits for a running transaction: no cancel can fall between the two.
    let download = ManualDownload::register(&state_dir, &request.version);
    let (persisted, schema_version) = match daemon
        .read_snapshot(
            |_, sql| {
                Ok((
                    read_persisted_state(sql)?,
                    read_current_schema_version(sql)?,
                ))
            },
            |read, _| read,
        )
        .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if let Err(rej) = check_expected_revision(request.meta.as_ref(), persisted.revision) {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej));
    }

    let Some(candidate) = persisted
        .available
        .as_ref()
        .filter(|c| c.version == request.version)
        .or_else(|| {
            persisted
                .staged
                .as_ref()
                .filter(|c| c.version == request.version)
        })
        .cloned()
    else {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(not_found()));
    };

    let overrides = effective_overrides(&state_dir);
    if let Err(err) = recheck_candidate_policy(&candidate, &overrides, schema_version) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
            IssueCode::GateBlocked,
        )));
    }

    let identity = candidate.identity();

    // Joins a running download of this exact candidate rather than duplicating it, and waits for a cancelled one to stop.
    UpdaterGate::pass(overrides.manual_admitted_gate.as_ref()).await;
    let (stage_guard, progress_tx, mut cancel_rx) = loop {
        match is_ended_by(download.cancel()).await {
            Some(false) => {}
            Some(true) => return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(not_found())),
            None => {
                return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                    IssueCode::GateBlocked,
                )));
            }
        }
        let SlotTaken {
            is_same_download,
            cancel,
            mut done_rx,
        } = match try_begin_stage(&state_dir, identity.clone(), DownloadBy::Manual) {
            Ok(lease) => break lease,
            Err(taken) => taken,
        };
        let is_stopping = is_ended_by(cancel).await;
        if is_same_download && is_stopping == Some(false) {
            if let Some(probe) = overrides.stage_join_probe.as_ref() {
                probe.notify_one();
            }
            let _ = done_rx.wait_for(|done| *done).await;
            if is_intact(&state_dir, &candidate).await {
                UpdaterGate::pass(overrides.files_verified_gate.as_ref()).await;
                return AdmittedUpdateOp(AdmittedUpdateOpKind::StageCompleted {
                    state_dir,
                    candidate,
                    download,
                    own_revision: None,
                });
            }
            continue;
        }
        let stopped = done_rx.wait_for(|done| *done);
        if is_stopping != Some(true)
            || tokio::time::timeout(CANCEL_WAIT_TIMEOUT, stopped)
                .await
                .is_err()
        {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };
    UpdaterGate::pass(overrides.slot_taken_gate.as_ref()).await;

    // Hashed only once: complete files stay as they are, and all others are let go of before they are replaced.
    let is_intact = is_intact(&state_dir, &candidate).await;
    let begun = {
        let (state_dir, candidate) = (state_dir.clone(), candidate.clone());
        let (download, meta) = (Arc::clone(&download), request.meta.clone());
        daemon
            .host(move |tx| {
                let meta = meta.as_ref();
                begin_manual_stage(tx, &state_dir, meta, &download, &candidate, is_intact)
            })
            .await
    };
    let (begun_revision, is_own) = match begun {
        Ok(Ok(revision)) => revision,
        Ok(Err(rejection)) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rejection));
        }
        Err(status) => {
            record_runtime_error(&state_dir, persisted.revision, status.message());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };
    UpdaterGate::pass(overrides.download_begun_gate.as_ref()).await;

    if !is_intact {
        let verified = candidate.to_verified();
        let stage_policy = stage_policy_for(&overrides, true);
        let now_ms = daemon.clock.now().timestamp_millis();
        let mut shutdown_rx = daemon.shutdown_receiver();
        let staged = tokio::select! {
            staged = stage_candidate(
                &state_dir,
                &verified,
                &stage_policy,
                now_ms,
                Some(&progress_tx),
                Some(&mut cancel_rx),
            ) => staged,
            // The successor may write in this folder as soon as this daemon has released the state directory.
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                    IssueCode::GateBlocked,
                )));
            }
        };
        if let Err(err) = staged {
            record_runtime_error(&state_dir, begun_revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    }
    // A waiting attempt may start before the commit below; the transaction looks at the files again.
    drop(stage_guard);
    UpdaterGate::pass(overrides.files_verified_gate.as_ref()).await;
    AdmittedUpdateOp(AdmittedUpdateOpKind::StageCompleted {
        state_dir,
        candidate,
        download,
        own_revision: is_own.then_some(begun_revision),
    })
}

/// Whether a cancel that marked a download has ended it; `None` when that cancel was still open after the limit.
async fn is_ended_by(cancel: Option<CommitProof>) -> Option<bool> {
    let Some(cancel) = cancel else {
        return Some(false);
    };
    let ended = tokio::time::timeout(CANCEL_WAIT_TIMEOUT, cancel.is_committed()).await;
    ended
        .inspect_err(|_| tracing::warn!("a cancel is still being saved; a download is refused"))
        .ok()
}

/// Whether the files of exactly this candidate are in place and their hash is right.
async fn is_intact(state_dir: &Path, candidate: &PersistedCandidate) -> bool {
    staged_files_are(state_dir, &candidate.identity())
        && verify_staged_update(
            state_dir,
            &candidate.version,
            &candidate.sha256,
            candidate.size_bytes,
        )
        .await
        .is_ok()
}

pub(crate) async fn admit_apply_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::ApplyUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    if validate_safe_version(&request.version).is_err() {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let apply_target = match request.apply_target {
        None => v1::UpdateApplyTarget::DesktopOnly,
        Some(raw) => match v1::UpdateApplyTarget::try_from(raw) {
            Ok(target) => target,
            Err(_) => return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid())),
        },
    };
    let drain_mode = match request.drain_mode {
        None => v1::UpdateDrainMode::WaitActiveTurns as i32,
        Some(raw_drain) => match v1::UpdateDrainMode::try_from(raw_drain) {
            Ok(mode) => mode as i32,
            Err(_) => return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid())),
        },
    };
    if let Some(grace) = request.grace_secs
        && grace > MAX_DRAIN_GRACE_SECS
    {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let state_dir = daemon.state_dir().to_path_buf();
    wait_for_prior_commands(&state_dir).await;

    let (persisted, schema_version) = match daemon
        .store
        .read_sql(|sql| {
            Ok((
                read_persisted_state(sql)?,
                read_current_schema_version(sql)?,
            ))
        })
        .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if let Err(rej) = check_expected_revision(request.meta.as_ref(), persisted.revision) {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej));
    }

    // Match persisted `staged`, or an `available` candidate whose files are in place before its download ends.
    let Some(staged_candidate) = persisted
        .staged
        .as_ref()
        .filter(|c| c.version == request.version)
        .or_else(|| {
            persisted
                .available
                .as_ref()
                .filter(|c| c.version == request.version)
                .filter(|_| persisted.phase == v1::UpdatePhase::Staging as i32)
        })
        .cloned()
    else {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(not_found()));
    };

    let overrides = effective_overrides(&state_dir);
    if let Err(err) = recheck_candidate_policy(&staged_candidate, &overrides, schema_version) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
            IssueCode::GateBlocked,
        )));
    }

    // Re-verify both the signed manifest and the on-disk staged binary before committing intent.
    let verified_staged: StagedUpdate = match verify_staged_update(
        &state_dir,
        &staged_candidate.version,
        &staged_candidate.sha256,
        staged_candidate.size_bytes,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    UpdaterGate::pass(overrides.files_verified_gate.as_ref()).await;

    let grace_secs = request
        .grace_secs
        .unwrap_or(persisted.policy.drain_grace_secs);

    // Zero disk writes or activation calls here; side effects dispatch strictly after SQLite commit.
    match apply_target {
        v1::UpdateApplyTarget::DesktopOnly => {
            let post_commit = prepare_post_commit_dispatcher(daemon);
            AdmittedUpdateOp(AdmittedUpdateOpKind::ApplyDesktopReady {
                state_dir,
                candidate: staged_candidate,
                artifact_path: verified_staged.artifact_path,
                post_commit,
            })
        }
        v1::UpdateApplyTarget::Daemon => AdmittedUpdateOp(AdmittedUpdateOpKind::ApplyDaemonReady {
            state_dir,
            candidate: staged_candidate,
            drain_mode,
            grace_secs,
        }),
    }
}

pub(crate) async fn admit_cancel_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CancelUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    if let Some(version) = request.version.as_deref()
        && validate_safe_version(version).is_err()
    {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    // Zero cancellations or deletions here; cleanup dispatches strictly after SQLite commit.
    let state_dir = daemon.state_dir().to_path_buf();
    let post_commit = prepare_post_commit_dispatcher(daemon);
    AdmittedUpdateOp(AdmittedUpdateOpKind::CancelReady {
        state_dir,
        cancelled_version: request.version.clone(),
        post_commit,
    })
}

pub(crate) async fn admit_set_update_policy(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::SetUpdatePolicyRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    let Some(policy) = request.policy.as_ref() else {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    };
    let channel = match policy.channel {
        None => v1::UpdateChannel::Stable as i32,
        Some(raw) => match v1::UpdateChannel::try_from(raw) {
            Ok(ch) => ch as i32,
            Err(_) => return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid())),
        },
    };
    if policy.drain_grace_secs > MAX_DRAIN_GRACE_SECS {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }
    let state_dir = daemon.state_dir().to_path_buf();
    let overrides = effective_overrides(&state_dir);
    if let Some(url) = policy.manifest_url.as_deref()
        && validate_update_url(url, overrides.allow_http_loopback).is_err()
    {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    AdmittedUpdateOp(AdmittedUpdateOpKind::PolicyUpdated {
        state_dir,
        policy: PersistedPolicy {
            auto_check: policy.auto_check,
            auto_stage: policy.auto_stage,
            channel,
            drain_grace_secs: policy.drain_grace_secs,
            manifest_url: policy.manifest_url.clone(),
        },
    })
}
