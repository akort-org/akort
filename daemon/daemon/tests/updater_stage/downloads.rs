use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_updater::updater::control::{
    UpdaterRuntimeOverrides, install_runtime_overrides, wait_for_active_stage, wait_for_post_commit,
};
use akort_proto::v1;
use tokio::sync::Notify;

use super::support::*;

#[tokio::test]
async fn oversized_download_content_length_and_insecure_redirect_are_rejected() {
    let dir = TempDir::new("oversized");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(66);

    let declared_payload = vec![0x42u8; 4096];
    let oversized_stream = vec![0x42u8; 8192];
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::StreamOversized {
            payload: oversized_stream,
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            max_stage_bytes: Some(5000),
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    // 1) Manifest declaring size above max_stage_bytes is rejected at check time.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.4.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&declared_payload),
        9999,
    );
    let over_declared = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("over cap check");
    assert_eq!(over_declared.phase, Some(v1::ReceiptPhase::Rejected as i32));

    // 2) Manifest declares 4096 bytes, server streams 8192 chunked bytes -> aborted mid-stream.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.4.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&declared_payload),
        declared_payload.len() as u64,
    );
    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("valid check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("oversized stream stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let version_dir = daemon.state_dir().join("updates").join("1.4.0");
    assert!(!version_dir.join("artifact.bin").exists());
    assert!(!version_dir.join("artifact.part").exists());

    // 3) Server advertises oversized Content-Length -> rejected before streaming body.
    let body_polled = Arc::new(AtomicUsize::new(0));
    *server.state.artifact_behavior.lock() = ArtifactBehavior::OversizedContentLength {
        advertised_len: 9_000,
        body_polled: body_polled.clone(),
    };
    let over_cl = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("oversized content-length stage");
    assert_eq!(over_cl.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after oversized Content-Length");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("Content-Length")),
        "expected Content-Length rejection, got {:?}",
        status.last_error
    );

    // 4) Redirect to non-loopback plain HTTP is rejected by URL policy (not a downstream network error).
    *server.state.artifact_behavior.lock() =
        ArtifactBehavior::Redirect("http://evil.example.com/payload.tar.gz".into());
    let bad_redir = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("bad redirect stage");
    assert_eq!(bad_redir.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after insecure redirect");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("update URL must use https")),
        "expected explicit HTTPS redirect policy rejection, got {:?}",
        status.last_error
    );

    // 5) Redirect carrying userinfo is also rejected by URL policy without dialing the target.
    *server.state.artifact_behavior.lock() =
        ArtifactBehavior::Redirect("http://user:pass@127.0.0.1:1/payload.tar.gz".into());
    let userinfo_redir = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("userinfo redirect stage");
    assert_eq!(
        userinfo_redir.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after userinfo redirect");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("userinfo")),
        "expected explicit userinfo redirect rejection, got {:?}",
        status.last_error
    );

    daemon.shutdown();
}

#[tokio::test]
async fn background_auto_stage_supports_opt_out_and_stages_when_enabled() {
    let dir = TempDir::new("auto-stage-optout");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(77);

    let payload = b"background staged payload".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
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

    // 1) Opt out via SetUpdatePolicy(auto_stage = false).
    disable_auto_stage(&daemon, &owner).await;
    let check_opt_out = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("check opt-out");
    assert_eq!(
        check_opt_out.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );
    wait_for_active_stage(daemon.state_dir()).await;

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after opt-out check");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Available as i32));
    assert!(status.staged.is_none());
    assert_eq!(
        server.state.artifact_hits.load(Ordering::SeqCst),
        0,
        "opt-out must not download artifact"
    );
    assert!(!daemon.state_dir().join("updates").join("1.5.0").exists());

    // 2) Re-enable auto_stage and check again -> background download stages automatically.
    let enable = daemon
        .submit(
            &owner,
            v1::SetUpdatePolicyRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                policy: Some(v1::UpdatePolicy {
                    auto_check: true,
                    auto_stage: true,
                    channel: Some(v1::UpdateChannel::Stable as i32),
                    drain_grace_secs: 60,
                    manifest_url: None,
                }),
            },
        )
        .await
        .expect("enable auto_stage");
    assert_eq!(enable.phase, Some(v1::ReceiptPhase::Completed as i32));

    let check_bg = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check with auto_stage");
    assert_eq!(check_bg.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_active_stage(daemon.state_dir()).await;

    let staged_status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after background stage");
    assert_eq!(staged_status.phase, Some(v1::UpdatePhase::Staged as i32));
    assert_eq!(
        staged_status.staged.as_ref().map(|c| c.version.as_str()),
        Some("1.5.0")
    );
    assert_eq!(server.state.artifact_hits.load(Ordering::SeqCst), 1);
    daemon.shutdown();
}

#[tokio::test]
async fn repeated_check_while_auto_staging_does_not_strand_verified_download() {
    let dir = TempDir::new("repeat-check-inflight");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(79);

    let payload = b"in-flight-background-stage-payload-bytes".to_vec();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::GatedStream {
            full: payload.clone(),
            started: started.clone(),
            release: release.clone(),
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.1",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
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

    // Check #1 triggers background auto-stage; wait until the first chunk is streaming.
    let started_wait = started.notified();
    let check1 = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("check 1");
    assert_eq!(check1.phase, Some(v1::ReceiptPhase::Completed as i32));
    started_wait.await;

    // Check #2 arrives while auto-stage is active for the exact same candidate.
    let check2 = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check 2 while staging");
    assert_eq!(check2.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(
        server.state.artifact_hits.load(Ordering::SeqCst),
        1,
        "repeated check must reuse active stage instead of duplicating downloads"
    );

    // Release the second half of the stream and await background stage completion.
    release.notify_waiters();
    wait_for_active_stage(daemon.state_dir()).await;

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after repeated check + background completion");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Staged as i32));
    assert_eq!(
        status.staged.as_ref().map(|c| c.version.as_str()),
        Some("1.5.1")
    );

    // ApplyUpdate must succeed without stranding the verified download.
    let apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.5.1".into(),
                apply_target: None,
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("apply after repeated check");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after apply");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Draining as i32));
    assert_eq!(
        status.active_update_id,
        apply.result.map(|update| update.id)
    );
    daemon.shutdown();
}

#[tokio::test]
async fn stage_update_waiting_on_background_download_cannot_undo_cancel() {
    let dir = TempDir::new("stage-cancel-race");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(83);

    let payload = b"raced-stage-vs-cancel-payload-bytes".to_vec();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let stage_join_probe = Arc::new(Notify::new());
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::GatedStream {
            full: payload.clone(),
            started: started.clone(),
            release: release.clone(),
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.3",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            stage_join_probe: Some(stage_join_probe.clone()),
            ..Default::default()
        },
    );

    let started_wait = started.notified();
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
    started_wait.await;

    // Launch StageUpdate (expected_revision = 0) which joins the active background stage and waits.
    let daemon_for_stage = daemon.clone();
    let owner_for_stage = owner.clone();
    let stage_task = tokio::spawn(async move {
        daemon_for_stage
            .submit(
                &owner_for_stage,
                v1::StageUpdateRequest {
                    meta: cmd_meta(&owner_for_stage, daemon_for_stage.environment_id()),
                    version: "1.5.3".into(),
                },
            )
            .await
    });
    // Wait deterministically until StageUpdate has entered `admit_stage_update` and joined the active stage's `done_rx`.
    tokio::time::timeout(Duration::from_secs(5), stage_join_probe.notified())
        .await
        .expect("second StageUpdate must join active stage before cancel");

    // CancelUpdate cancels the background download and increments `cancel_epoch`.
    let cancel = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: Some("1.5.3".into()),
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage_receipt = stage_task
        .await
        .expect("stage join")
        .expect("stage receipt");
    assert_eq!(
        stage_receipt.phase,
        Some(v1::ReceiptPhase::Rejected as i32),
        "StageUpdate waking after Cancel must reject rather than undo Cancel"
    );
    assert_eq!(
        stage_receipt.issue.and_then(|i| i.code),
        Some(v1::IssueCode::NotFound as i32)
    );
    assert_eq!(
        server.state.artifact_hits.load(Ordering::SeqCst),
        1,
        "StageUpdate must not restart download after Cancel"
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(!daemon.state_dir().join("updates").join("1.5.3").exists());
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(status.staged.is_none());
    daemon.shutdown();
}

#[tokio::test]
async fn active_download_cancellation_stops_staging_and_cleans_artifacts() {
    let dir = TempDir::new("active-cancel");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(81);

    let payload = b"cancellable-in-flight-artifact-bytes".to_vec();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::GatedStream {
            full: payload.clone(),
            started: started.clone(),
            release: release.clone(),
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.2",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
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

    let started_wait = started.notified();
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
    started_wait.await;

    // Cancel while the artifact download is blocked mid-stream (release is never notified).
    let cancel_req = v1::CancelUpdateRequest {
        meta: cmd_meta(&owner, daemon.environment_id()),
        version: Some("1.5.2".into()),
    };
    let cancel = daemon
        .submit(&owner, cancel_req.clone())
        .await
        .expect("cancel active download");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(daemon.state_dir()).await;

    assert!(
        !daemon.state_dir().join("updates").join("1.5.2").exists(),
        "cancelled active download directory must be removed"
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after active cancel");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(status.available.is_none());
    assert!(status.staged.is_none());

    // Direct replay of CancelUpdate returns the original receipt cleanly.
    let cancel_replay = daemon
        .submit(&owner, cancel_req)
        .await
        .expect("cancel replay");
    assert_eq!(cancel_replay.phase, cancel.phase);
    assert_eq!(cancel_replay.result, cancel.result);

    daemon.shutdown();
}
