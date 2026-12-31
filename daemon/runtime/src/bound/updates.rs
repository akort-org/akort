use akort_daemon_updater::updater::control::{
    AdmittedUpdateOp, AdmittedUpdateOpKind, DEFAULT_BETA_MANIFEST_URL, DEFAULT_STABLE_MANIFEST_URL,
    MAX_DRAIN_GRACE_SECS, PersistedCandidate, PersistedPolicy, check_expected_revision,
    current_target_for, current_version_for, effective_overrides, read_current_schema_version,
    read_persisted_state, recheck_candidate_policy, record_runtime_error,
    refuse_download_during_install, refuse_install_during_download, runtime_for, stage_policy_for,
    try_begin_stage, wait_for_post_commit,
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

use crate::bound::update_status::{
    is_replayed_request, prepare_post_commit_dispatcher, settle_finished_handoff,
};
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
    wait_for_post_commit(&state_dir).await;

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
    let already_staged = verify_staged_update(
        &state_dir,
        &candidate.version,
        &candidate.sha256,
        candidate.size_bytes,
    )
    .await
    .is_ok_and(|s| {
        s.source_sha == candidate.source_sha
            && s.target == candidate.target
            && s.min_schema_version == candidate.min_schema_version
    });

    let post_commit = prepare_post_commit_dispatcher(daemon);
    AdmittedUpdateOp(AdmittedUpdateOpKind::CheckAvailable {
        state_dir,
        verified: Box::new(verified),
        candidate,
        overrides,
        already_staged,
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
    wait_for_post_commit(&state_dir).await;

    // A desktop that has finished must not refuse the download until somebody reads the status.
    if let Ok(state) = daemon.store.read_sql(read_persisted_state).await
        && state.pending_desktop_handoff.is_some()
    {
        settle_finished_handoff(daemon, &state).await;
    }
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
    let cancel_epoch = persisted.cancel_epoch;

    // If a background auto-stage is already running for this exact candidate, join it rather than duplicating.
    let (stage_guard, progress_tx, mut cancel_rx) =
        match try_begin_stage(&state_dir, identity.clone(), cancel_epoch) {
            Ok(handles) => handles,
            Err(Some(mut done_rx)) => {
                if let Some(probe) = overrides.stage_join_probe.as_ref() {
                    probe.notify_one();
                }
                while !*done_rx.borrow() {
                    if done_rx.changed().await.is_err() {
                        break;
                    }
                }
                wait_for_post_commit(&state_dir).await;
                // Re-check persisted cancel_epoch and candidate before reusing or reacquiring the lease.
                let refreshed = match daemon.store.read_sql(read_persisted_state).await {
                    Ok(st) => st,
                    Err(_) => {
                        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                            IssueCode::GateBlocked,
                        )));
                    }
                };
                let still_live = refreshed.cancel_epoch == cancel_epoch
                    && (refreshed
                        .available
                        .as_ref()
                        .is_some_and(|c| c.identity() == identity)
                        || refreshed
                            .staged
                            .as_ref()
                            .is_some_and(|c| c.identity() == identity));
                if !still_live {
                    return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(not_found()));
                }
                if verify_staged_update(
                    &state_dir,
                    &candidate.version,
                    &candidate.sha256,
                    candidate.size_bytes,
                )
                .await
                .is_ok()
                {
                    return AdmittedUpdateOp(AdmittedUpdateOpKind::StageCompleted {
                        state_dir,
                        size_bytes: candidate.size_bytes,
                        candidate,
                        cancel_epoch,
                    });
                }
                match try_begin_stage(&state_dir, identity, cancel_epoch) {
                    Ok(handles) => handles,
                    Err(_) => {
                        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                            IssueCode::GateBlocked,
                        )));
                    }
                }
            }
            Err(None) => {
                return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                    IssueCode::GateBlocked,
                )));
            }
        };

    let _guard = stage_guard;
    // In the writer, so an Install either committed first and is seen here, or finds the slot taken.
    let install_check = daemon.host(|tx| {
        let state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
        refuse_download_during_install(tx.sql, &state)
    });
    let refusal = match install_check.await {
        Ok(checked) => checked.err(),
        Err(_) => Some(issue(IssueCode::GateBlocked)),
    };
    if let Some(rejection) = refusal {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rejection));
    }

    let verified = candidate.to_verified();
    let stage_policy = stage_policy_for(&overrides, true);
    let now_ms = daemon.clock.now().timestamp_millis();

    match stage_candidate(
        &state_dir,
        &verified,
        &stage_policy,
        now_ms,
        Some(&progress_tx),
        Some(&mut cancel_rx),
    )
    .await
    {
        Ok(staged) => AdmittedUpdateOp(AdmittedUpdateOpKind::StageCompleted {
            state_dir,
            size_bytes: staged.size_bytes,
            candidate,
            cancel_epoch,
        }),
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )))
        }
    }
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
    wait_for_post_commit(&state_dir).await;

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

    // Match persisted `staged`, or an `available` candidate whose background stage already completed.
    let Some(staged_candidate) = persisted
        .staged
        .as_ref()
        .filter(|c| c.version == request.version)
        .or_else(|| {
            persisted
                .available
                .as_ref()
                .filter(|c| c.version == request.version)
                .filter(|c| {
                    let rt = runtime_for(&state_dir);
                    let guard = rt.inner.lock();
                    let bg_ok = guard.completed_background.as_ref().is_some_and(|bg| {
                        bg.identity == c.identity()
                            && bg.cancel_epoch == persisted.cancel_epoch
                            && bg.outcome.is_ok()
                    });
                    bg_ok || persisted.phase == v1::UpdatePhase::Staging as i32
                })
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

    let stage_mark =
        match refuse_install_during_download(&state_dir, &staged_candidate.version, None) {
            Ok(mark) => mark,
            Err(rej) => return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej)),
        };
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
                stage_mark,
                post_commit,
            })
        }
        v1::UpdateApplyTarget::Daemon => AdmittedUpdateOp(AdmittedUpdateOpKind::ApplyDaemonReady {
            state_dir,
            candidate: staged_candidate,
            drain_mode,
            grace_secs,
            stage_mark,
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
