use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::bound::update_status::settle_desktop_handoff;
use akort_daemon_updater::updater::control::{
    DesktopHandoffRecord, DesktopHandoffVerifyOptions, UpdaterRuntimeOverrides,
    claim_desktop_handoff, claim_desktop_handoff_with, install_runtime_overrides,
    read_desktop_handoff, wait_for_post_commit,
};
use akort_daemon_updater::updater::manifest::current_target;
use akort_proto::v1;

use super::support::*;

#[tokio::test]
async fn get_update_status_is_non_blocking_while_handoff_lock_and_post_commit_job_are_held() {
    let dir = TempDir::new("status-nonblocking-handoff-lock");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(97);

    let payload = b"nonblocking-status-desktop-handoff-payload".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.6.9",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.6.9".into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));

    // Hold `.desktop-handoff.lock` across Apply so the post-commit publish job stays pending.
    let lock_path = daemon
        .state_dir()
        .join("updates")
        .join(".desktop-handoff.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open handoff lock");
    lock_file.lock().expect("hold handoff lock");

    let apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.6.9".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("desktop apply");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;

    // The post-commit publish is genuinely still pending behind the held lock.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            wait_for_post_commit(daemon.state_dir())
        )
        .await
        .is_err(),
        "post-commit publish must remain pending while the handoff lock is held"
    );

    let started = Instant::now();
    let status = tokio::time::timeout(
        Duration::from_millis(250),
        daemon.read_update_status(&owner, v1::GetUpdateStatusRequest::default()),
    )
    .await
    .expect("GetUpdateStatus must not block on the held handoff lock or pending post-commit job")
    .expect("status");
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "GetUpdateStatus took {:?} while handoff lock was held",
        started.elapsed()
    );
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::DesktopOnly as i32)
    );
    assert_eq!(status.active_update_id.as_deref(), Some(update_id.as_str()));

    lock_file.unlock().expect("release handoff lock");
    wait_for_post_commit(daemon.state_dir()).await;

    let handoff = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff unlocked")
        .expect("handoff published after lock release");
    assert_eq!(handoff.update_id, update_id);
    assert_eq!(handoff.sha256, expected_sha);

    // Verification still enforces archive integrity once the lock is no longer held.
    let artifact_path = daemon
        .state_dir()
        .join("updates")
        .join("1.6.9")
        .join("artifact.bin");
    let original_bytes = std::fs::read(&artifact_path).expect("read artifact");
    let mut tampered_bytes = original_bytes.clone();
    tampered_bytes[0] ^= 0x80;
    std::fs::write(&artifact_path, &tampered_bytes).expect("tamper artifact");
    let tamper_err = read_desktop_handoff(daemon.state_dir())
        .await
        .expect_err("tampered artifact must fail handoff verification");
    assert!(matches!(tamper_err, DaemonError::QuarantineRejected(_)));
    std::fs::write(&artifact_path, &original_bytes).expect("restore artifact");

    let consumed = claim_desktop_handoff(daemon.state_dir())
        .await
        .expect("claim handoff unlocked")
        .expect("handoff claimed")
        .complete()
        .await
        .expect("complete claim");
    assert_eq!(consumed.update_id, update_id);
    assert!(
        claim_desktop_handoff(daemon.state_dir())
            .await
            .expect("second claim")
            .is_none(),
        "consumed handoff must not be returned twice"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn desktop_only_apply_signed_anchor_exclusive_claim_and_settle() {
    let dir = TempDir::new("desktop-apply");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(99);
    let activation_calls = Arc::new(AtomicUsize::new(0));
    let activation_calls_hook = activation_calls.clone();

    let payload = b"desktop-binary-bundle-v1.7.0".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.7.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64.clone()),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            activation_hook: Some(Arc::new(move |_| {
                activation_calls_hook.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));

    // Apply desktop-only: writes verified signed handoff record with 0 daemon disruption.
    let apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("desktop apply");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    assert_eq!(
        activation_calls.load(Ordering::SeqCst),
        0,
        "desktop-only apply must never invoke daemon activation"
    );
    let expected_update_id = apply.result.as_ref().expect("update ref").id.clone();

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status while desktop applies");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::DesktopOnly as i32)
    );
    assert_eq!(
        status.active_update_id.as_deref(),
        Some(expected_update_id.as_str())
    );

    // Desktop version floor enforcement: an installed desktop already on 1.7.0 rejects downgrade/re-install.
    let floor_opts = DesktopHandoffVerifyOptions {
        public_key_b64url: &pub_b64,
        current_desktop_version: "1.7.0",
        current_schema_version: CURRENT_SCHEMA_VERSION,
        target: current_target().expect("host target"),
        allow_http_loopback: true,
    };
    let floor_err = akort_daemon_updater::updater::control::read_desktop_handoff_with(
        daemon.state_dir(),
        &floor_opts,
    )
    .await
    .expect_err("desktop version floor must reject non-upgrade");
    assert!(matches!(floor_err, DaemonError::QuarantineRejected(_)));

    // Two concurrent consumers race to claim the handoff: strictly ONE wins, the other gets None.
    let dir_a = daemon.state_dir().to_path_buf();
    let dir_b = daemon.state_dir().to_path_buf();
    let (res_a, res_b) =
        tokio::join!(claim_desktop_handoff(&dir_a), claim_desktop_handoff(&dir_b),);
    let mut winners: Vec<_> = [res_a.expect("claim a"), res_b.expect("claim b")]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(
        winners.len(),
        1,
        "atomic exclusive claim must return the handoff to strictly one consumer"
    );
    let claimed = [winners
        .pop()
        .expect("winner")
        .complete()
        .await
        .expect("complete winning claim")];
    assert_eq!(claimed[0].update_id, expected_update_id);
    assert!(!claimed[0].daemon_disruption);
    assert_eq!(claimed[0].sha256, expected_sha);

    // Recovery must never resurrect an already-consumed handoff even before `settle_desktop_handoff`.
    assert!(
        read_desktop_handoff(daemon.state_dir())
            .await
            .expect("read after consume before settle")
            .is_none(),
        "consumed handoff update_id must not be resurrected by SQLite recovery"
    );

    // Settle Applying -> Idle after the desktop swap completes.
    assert!(
        settle_desktop_handoff(&daemon, &expected_update_id)
            .await
            .expect("settle desktop handoff")
    );
    let settled_status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after settle");
    assert_eq!(settled_status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(settled_status.active_update_id.is_none());

    // Re-apply and forge desktop-handoff.json + staged.json + artifact.bin consistently with an unsigned payload:
    // consumption MUST reject because signed_manifest_json does not authenticate the forged digest!
    let apply2 = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("second apply");
    assert_eq!(apply2.phase, Some(v1::ReceiptPhase::Accepted as i32));
    wait_for_post_commit(daemon.state_dir()).await;

    // Simulate interrupted publication / crashed claim: delete desktop-handoff.json and leave an orphan claim.
    let updates_dir = daemon.state_dir().join("updates");
    let handoff_path = updates_dir.join("desktop-handoff.json");
    let orphan_claim = updates_dir.join(".desktop-handoff.claim.crashed");
    std::fs::rename(&handoff_path, &orphan_claim).expect("simulate crashed claim");
    assert!(!handoff_path.exists());
    let recovered = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("recover desktop handoff from SQLite")
        .expect("recovered handoff present");
    assert_eq!(
        recovered.update_id,
        apply2.result.as_ref().expect("apply2 ref").id
    );
    assert!(
        !orphan_claim.exists(),
        "recovery must clean up orphaned claim files"
    );
    assert!(
        handoff_path.exists(),
        "recovery must re-materialize desktop-handoff.json"
    );

    // Superseded handoff reconciliation (F620): if Apply A's stale file remains on disk after
    // Apply B commits (interrupted publication), recovery replaces it with Apply B's committed record.
    let stale_a_record = claimed[0].clone();
    assert_ne!(
        stale_a_record.update_id, recovered.update_id,
        "Apply A and Apply B must have distinct update_ids"
    );
    std::fs::write(
        &handoff_path,
        serde_json::to_vec_pretty(&stale_a_record).unwrap(),
    )
    .expect("plant superseded Apply A file");
    let reconciled_b = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("reconcile superseded file")
        .expect("Apply B handoff returned");
    assert_eq!(
        reconciled_b.update_id, recovered.update_id,
        "recovery must replace superseded Apply A file with committed Apply B"
    );

    // Now forge desktop-handoff.json + staged.json + artifact.bin consistently with an unsigned payload:
    // consumption MUST reject because signed_manifest_json does not authenticate the forged digest!
    let forged_bytes = b"attacker-substituted-desktop-binary".to_vec();
    let forged_sha = sha256_hex(&forged_bytes);
    let version_dir = daemon.state_dir().join("updates").join("1.7.0");
    std::fs::write(version_dir.join("artifact.bin"), &forged_bytes).expect("forge bin");
    let mut staged_meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(version_dir.join("staged.json")).unwrap()).unwrap();
    staged_meta["sha256"] = serde_json::Value::String(forged_sha.clone());
    staged_meta["size_bytes"] = serde_json::Value::from(forged_bytes.len() as u64);
    std::fs::write(
        version_dir.join("staged.json"),
        serde_json::to_vec(&staged_meta).unwrap(),
    )
    .expect("forge staged.json");
    let mut handoff_json: DesktopHandoffRecord =
        serde_json::from_slice(&std::fs::read(&handoff_path).unwrap()).unwrap();
    handoff_json.sha256 = forged_sha;
    handoff_json.size_bytes = forged_bytes.len() as u64;
    std::fs::write(&handoff_path, serde_json::to_vec(&handoff_json).unwrap())
        .expect("forge handoff.json");

    let forged_err = claim_desktop_handoff_with(
        daemon.state_dir(),
        &DesktopHandoffVerifyOptions {
            public_key_b64url: &pub_b64,
            current_desktop_version: "1.0.0",
            current_schema_version: CURRENT_SCHEMA_VERSION,
            target: current_target().expect("host target"),
            allow_http_loopback: true,
        },
    )
    .await
    .expect_err(
        "forged handoff + staged.json + artifact.bin must fail signed manifest verification",
    );
    assert!(matches!(forged_err, DaemonError::QuarantineRejected(_)));

    // Post-stage tamper before ApplyUpdate must also fail closed and write no handoff record.
    let tampered_apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("tampered apply receipt");
    assert_eq!(
        tampered_apply.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(
        tampered_apply.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(!handoff_path.exists());

    // Cancel cleans up staged version directory and resets phase to Idle.
    let cancel = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: Some("1.7.0".into()),
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(!version_dir.exists());

    // If a stale desktop-handoff.json remains on disk when SQLite has no pending desktop handoff
    // (e.g. cleanup interrupted after Cancel/Settle), recovery removes it and returns None.
    std::fs::write(
        &handoff_path,
        serde_json::to_vec_pretty(&stale_a_record).unwrap(),
    )
    .expect("plant stale file after cancel");
    assert!(
        read_desktop_handoff(daemon.state_dir())
            .await
            .expect("stale file removed when no pending handoff")
            .is_none(),
        "stale desktop handoff must be removed when committed pending_desktop_handoff is None"
    );
    assert!(
        !handoff_path.exists(),
        "stale desktop-handoff.json must be deleted on reconciliation"
    );

    let final_status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("final status");
    assert_eq!(final_status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(final_status.staged.is_none());
    daemon.shutdown();
}
