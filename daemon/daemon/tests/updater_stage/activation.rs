use std::sync::Arc;

use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::bound::update_status::dispatch_pending_activation;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_updater::updater::control::{UpdaterRuntimeOverrides, install_runtime_overrides};
use akort_proto::v1;
use parking_lot::Mutex;

use super::support::*;

async fn submit_daemon_apply(daemon: &AkortDaemon, owner: &Actor) -> String {
    let apply = daemon
        .submit(
            owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(owner, daemon.environment_id()),
                version: "1.8.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                drain_mode: Some(v1::UpdateDrainMode::HibernateNow as i32),
                grace_secs: Some(15),
            },
        )
        .await
        .expect("daemon apply intent");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    apply.result.expect("update ref").id
}

async fn assert_activation_failed(daemon: &AkortDaemon, owner: &Actor, update_id: &str) {
    let status = daemon
        .read_update_status(owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after a failed dispatch");
    assert_eq!(
        status.phase,
        Some(v1::UpdatePhase::Failed as i32),
        "update {update_id} must not stay Draining"
    );
    assert!(status.active_update_id.is_none());
    assert!(status.pending_target.is_none());
    assert!(status.last_error.is_some_and(|error| !error.is_empty()));
}

#[tokio::test]
async fn daemon_apply_commits_verified_intent_and_dispatches_to_updater_activate() {
    let dir = TempDir::new("daemon-apply");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(101);

    let payload = b"akortd-daemon-release-v1.8.0".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.8.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    // Phase 1: Unstaged rejected with NotFound; staged commits Accepted intent; real dispatch hits activate stub.
    let committed_update_id = {
        let _guard = install_runtime_overrides(
            daemon.state_dir(),
            UpdaterRuntimeOverrides {
                public_key_b64url: Some(pub_b64.clone()),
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

        let unstaged = daemon
            .submit(
                &owner,
                v1::ApplyUpdateRequest {
                    meta: cmd_meta(&owner, daemon.environment_id()),
                    version: "1.8.0".into(),
                    apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                    drain_mode: Some(v1::UpdateDrainMode::WaitActiveTurns as i32),
                    grace_secs: Some(30),
                },
            )
            .await
            .expect("unstaged apply");
        assert_eq!(unstaged.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert_eq!(
            unstaged.issue.and_then(|i| i.code),
            Some(v1::IssueCode::NotFound as i32)
        );

        let stage = daemon
            .submit(
                &owner,
                v1::StageUpdateRequest {
                    meta: cmd_meta(&owner, daemon.environment_id()),
                    version: "1.8.0".into(),
                },
            )
            .await
            .expect("stage");
        assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));

        let first = submit_daemon_apply(&daemon, &owner).await;

        // With no activation runtime installed, `begin_daemon_activation` fails and the intent is durably Failed.
        let stub_err = dispatch_pending_activation(&daemon)
            .await
            .expect_err("no activation runtime returns Unsupported");
        assert!(matches!(stub_err, DaemonError::Unsupported(_)));
        assert_activation_failed(&daemon, &owner, &first).await;
        assert!(
            dispatch_pending_activation(&daemon)
                .await
                .expect("a failed intent is not dispatched again")
                .is_none()
        );

        submit_daemon_apply(&daemon, &owner).await
    };

    // Phase 2: Tampering artifact.bin before dispatch fails closed without invoking activation.
    let handed_plans = Arc::new(Mutex::new(Vec::new()));
    let handed_plans_hook = handed_plans.clone();
    let artifact_path = daemon
        .state_dir()
        .join("updates")
        .join("1.8.0")
        .join("artifact.bin");
    let original_bytes = std::fs::read(&artifact_path).expect("read artifact");
    let mut tampered_bytes = original_bytes.clone();
    tampered_bytes[0] ^= 0x80;
    std::fs::write(&artifact_path, &tampered_bytes).expect("tamper artifact");

    let committed_update_id = {
        let _guard = install_runtime_overrides(
            daemon.state_dir(),
            UpdaterRuntimeOverrides {
                public_key_b64url: Some(pub_b64),
                current_version: Some("1.0.0".into()),
                allow_http_loopback: true,
                activation_hook: Some(Arc::new(move |plan| {
                    handed_plans_hook.lock().push(plan);
                    Ok(())
                })),
                ..Default::default()
            },
        );

        let tamper_err = dispatch_pending_activation(&daemon)
            .await
            .expect_err("tampered artifact must fail before activation");
        assert!(matches!(tamper_err, DaemonError::QuarantineRejected(_)));
        assert!(handed_plans.lock().is_empty());
        assert_activation_failed(&daemon, &owner, &committed_update_id).await;

        // Restore genuine bytes and apply afresh -> post-commit dispatch fires ONCE and a repeat is a no-op.
        std::fs::write(&artifact_path, &original_bytes).expect("restore artifact");
        let committed_update_id = submit_daemon_apply(&daemon, &owner).await;
        let dispatched = dispatch_pending_activation(&daemon)
            .await
            .expect("dispatch activation");
        assert_eq!(dispatched.as_deref(), Some(committed_update_id.as_str()));

        let duplicate = dispatch_pending_activation(&daemon)
            .await
            .expect("idempotent second dispatch");
        assert!(
            duplicate.is_none(),
            "post-commit activation dispatch must be idempotent per update_id"
        );
        committed_update_id
    };

    {
        let plans = handed_plans.lock();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].version, "1.8.0");
    }

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after daemon apply");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Draining as i32));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::Daemon as i32)
    );
    assert_eq!(
        status.active_update_id.as_deref(),
        Some(committed_update_id.as_str())
    );
    assert!(
        !daemon
            .state_dir()
            .join("updates")
            .join("desktop-handoff.json")
            .exists(),
        "daemon apply must not write a desktop-only handoff record"
    );

    daemon.shutdown();
}
