use std::sync::atomic::Ordering;

use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::DATABASE_FILE;
use akort_daemon_updater::updater::control::{UpdaterRuntimeOverrides, install_runtime_overrides};
use akort_daemon_updater::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, current_target, verify_manifest_with,
};
use akort_proto::v1;

use super::support::*;

#[tokio::test]
async fn owner_update_status_succeeds() {
    let dir = TempDir::new("status");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let status = daemon
        .read_update_status(
            &owner,
            v1::GetUpdateStatusRequest {
                target: Some(v1::Target {
                    environment_id: daemon.environment_id().to_owned(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("owner GetUpdateStatus must succeed");
    assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    daemon.shutdown();
}

#[test]
fn empty_release_key_fails_closed_not_unsupported() {
    let opts = ManifestVerifyOptions {
        public_key_b64url: "",
        current_version: "1.0.0",
        current_schema_version: 1,
        target: current_target().expect("host target"),
        allow_http_loopback: false,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    let err = verify_manifest_with(b"{}", &opts).expect_err("empty verifying key must fail closed");
    assert!(
        matches!(err, DaemonError::QuarantineRejected(_)),
        "expected fail-closed quarantine error, got {err:?}"
    );
}

#[tokio::test]
async fn set_update_policy_round_trips_through_status() {
    let dir = TempDir::new("policy");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let receipt = daemon
        .submit(
            &owner,
            v1::SetUpdatePolicyRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                policy: Some(v1::UpdatePolicy {
                    auto_check: true,
                    auto_stage: false,
                    channel: Some(v1::UpdateChannel::Beta as i32),
                    drain_grace_secs: 45,
                    manifest_url: Some(
                        "https://releases.akort.dev/beta/release-manifest.json".into(),
                    ),
                }),
            },
        )
        .await
        .expect("SetUpdatePolicy submit");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("GetUpdateStatus after policy update");
    let policy = status.policy.expect("policy present");
    assert!(policy.auto_check);
    assert!(!policy.auto_stage);
    assert_eq!(policy.channel, Some(v1::UpdateChannel::Beta as i32));
    assert_eq!(policy.drain_grace_secs, 45);
    assert_eq!(
        policy.manifest_url.as_deref(),
        Some("https://releases.akort.dev/beta/release-manifest.json")
    );
    daemon.shutdown();
}

#[tokio::test]
async fn tampered_signature_and_wrong_key_are_rejected_end_to_end() {
    let dir = TempDir::new("tampered-sig");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(11);
    let (other_key, _) = test_keypair(22);

    let payload = b"genuine akort release archive bytes".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64.clone()),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    // 1) Tamper a signed field after signing.
    let valid_raw = build_signed_manifest(
        &signing_key,
        "1.1.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let mut tampered: serde_json::Value = serde_json::from_slice(&valid_raw).expect("json");
    tampered["version"] = serde_json::Value::String("1.1.1".into());
    *server.state.manifest_bytes.lock() = serde_json::to_vec(&tampered).expect("encode");

    let receipt = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("tampered manifest receipt");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        receipt.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(status.available.is_none());
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("signature")),
        "expected signature error, got {:?}",
        status.last_error
    );

    // 2) Signed by an untrusted key.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &other_key,
        "1.1.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let wrong_key_receipt = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("wrong key receipt");
    assert_eq!(
        wrong_key_receipt.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(server.state.artifact_hits.load(Ordering::SeqCst), 0);

    // 3) Non-HTTPS artifact URL is rejected under production URL policy.
    let prod_opts = ManifestVerifyOptions {
        public_key_b64url: &pub_b64,
        current_version: "1.0.0",
        current_schema_version: CURRENT_SCHEMA_VERSION,
        target: current_target().expect("host target"),
        allow_http_loopback: false,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    let err = verify_manifest_with(&valid_raw, &prod_opts)
        .expect_err("http URL must be rejected without explicit test override");
    assert!(matches!(err, DaemonError::QuarantineRejected(_)));

    daemon.shutdown();
}

#[tokio::test]
async fn downgrade_and_schema_below_current_are_rejected() {
    let dir = TempDir::new("downgrade-schema");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(33);

    let payload = b"archive".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.5.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    let check = || async {
        daemon
            .submit(
                &owner,
                v1::CheckForUpdateRequest {
                    meta: cmd_meta(&owner, daemon.environment_id()),
                    manifest_url: Some(manifest_url.clone()),
                },
            )
            .await
            .expect("check receipt")
    };

    // 1) Downgrade: 1.4.9 < 1.5.0.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.4.9",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let downgrade = check().await;
    assert_eq!(downgrade.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        downgrade.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("downgrade")),
        "expected downgrade error, got {:?}",
        status.last_error
    );

    // 2) Pre-release downgrade: 1.5.0-rc.2 < 1.5.0.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.0-rc.2",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let pre_downgrade = check().await;
    assert_eq!(pre_downgrade.phase, Some(v1::ReceiptPhase::Rejected as i32));

    // 3) Schema below current live SQLite migration version.
    rusqlite::Connection::open(daemon.state_dir().join(DATABASE_FILE))
        .expect("open db")
        .execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at)
             VALUES (?1, 'later-release', '2027-01-01T00:00:00Z')",
            [CURRENT_SCHEMA_VERSION + 1],
        )
        .expect("a later schema is live");
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.6.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let bad_schema = check().await;
    assert_eq!(bad_schema.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("is below current schema version")),
        "expected schema error, got {:?}",
        status.last_error
    );

    daemon.shutdown();
}

#[tokio::test]
async fn wrong_digest_is_rejected_and_leaves_no_staged_or_partial_artifact() {
    let dir = TempDir::new("wrong-digest");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(44);

    let expected_payload = b"expected release bytes 1234567890".to_vec();
    let mut corrupted_payload = expected_payload.clone();
    corrupted_payload[0] ^= 0xff;

    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(corrupted_payload)).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.2.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&expected_payload),
        expected_payload.len() as u64,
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
                version: "1.2.0".into(),
            },
        )
        .await
        .expect("stage receipt");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stage.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );

    let version_dir = daemon.state_dir().join("updates").join("1.2.0");
    assert!(!version_dir.join("artifact.bin").exists());
    assert!(!version_dir.join("staged.json").exists());
    assert!(
        !version_dir.join("artifact.part").exists(),
        "corrupted partial file must be removed on digest mismatch"
    );

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(status.staged.is_none());
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("sha256 mismatch")),
        "expected sha256 mismatch error, got {:?}",
        status.last_error
    );
    daemon.shutdown();
}

#[tokio::test]
async fn truncated_download_is_rejected_and_resumes_cleanly_on_retry() {
    let dir = TempDir::new("truncate-resume");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(55);

    let full_payload: Vec<u8> = (0u8..=255).cycle().take(16_384).collect();
    let first_chunk_len = 6_000;
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::TruncateOnceThenResume {
            full: full_payload.clone(),
            first_chunk_len,
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.3.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&full_payload),
        full_payload.len() as u64,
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

    // Attempt 1: truncated download must be rejected, leaving valid prefix in artifact.part only.
    let first_stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.3.0".into(),
            },
        )
        .await
        .expect("first stage");
    assert_eq!(first_stage.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let version_dir = daemon.state_dir().join("updates").join("1.3.0");
    assert!(!version_dir.join("artifact.bin").exists());
    assert!(!version_dir.join("staged.json").exists());
    assert_eq!(
        std::fs::metadata(version_dir.join("artifact.part"))
            .expect("partial preserved for resume")
            .len(),
        first_chunk_len as u64
    );

    // Attempt 2: resumes via HTTP Range from exact offset and commits atomically.
    let second_stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.3.0".into(),
            },
        )
        .await
        .expect("second stage");
    assert_eq!(second_stage.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(
        server.state.range_headers.lock().as_slice(),
        &[format!("bytes={first_chunk_len}-")]
    );
    assert!(version_dir.join("artifact.bin").exists());
    assert!(version_dir.join("staged.json").exists());
    assert!(!version_dir.join("artifact.part").exists());
    assert_eq!(
        std::fs::read(version_dir.join("artifact.bin")).expect("read staged"),
        full_payload
    );

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Staged as i32));
    assert_eq!(
        status.staged.as_ref().map(|c| c.version.as_str()),
        Some("1.3.0")
    );
    daemon.shutdown();
}
