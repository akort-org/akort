use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::bound::update_status::dispatch_pending_activation;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_updater::updater::control::{
    UpdaterRuntimeOverrides, install_runtime_overrides, read_desktop_handoff, wait_for_post_commit,
};
use akort_proto::v1;

use super::support::*;

#[tokio::test]
async fn non_owner_callers_are_rejected_on_all_update_rpcs() {
    let dir = TempDir::new("non-owner");
    let daemon = open_seeded_daemon(&dir);
    let device = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let agent = Actor::agent(
        "tok-non-owner-update",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
        1,
        1,
    );
    let (signing_key, pub_b64) = test_keypair(88);
    let payload = b"owner-only-payload".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.9.0",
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

    let agent_row_env = daemon.environment_id().to_owned();
    for caller in [&device, &agent] {
        let meta = || cmd_meta(caller, &agent_row_env);
        let err = daemon
            .read_update_status(
                caller,
                v1::GetUpdateStatusRequest {
                    target: Some(v1::Target {
                        environment_id: agent_row_env.clone(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("non-owner GetUpdateStatus");
        assert!(
            matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
            ),
            "unexpected code {err:?}"
        );

        for res in [
            daemon
                .submit(
                    caller,
                    v1::CheckForUpdateRequest {
                        meta: meta(),
                        manifest_url: Some(manifest_url.clone()),
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::StageUpdateRequest {
                        meta: meta(),
                        version: "1.9.0".into(),
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::ApplyUpdateRequest {
                        meta: meta(),
                        version: "1.9.0".into(),
                        apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                        drain_mode: None,
                        grace_secs: None,
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::CancelUpdateRequest {
                        meta: meta(),
                        version: Some("1.9.0".into()),
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::SetUpdatePolicyRequest {
                        meta: meta(),
                        policy: Some(v1::UpdatePolicy::default()),
                    },
                )
                .await,
        ] {
            let err = res.expect_err("non-owner command must fail");
            assert!(matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
            ));
        }
    }
    assert_eq!(
        server.state.manifest_hits.load(Ordering::SeqCst),
        0,
        "non-owner calls must be rejected before any network I/O"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn stale_revision_and_replayed_commands_never_leak_side_effects() {
    let dir = TempDir::new("stale-rev-no-leak");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(91);
    let activation_calls = Arc::new(AtomicUsize::new(0));
    let activation_calls_hook = activation_calls.clone();

    let payload = b"revision-guarded-artifact-v1.6.5".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.6.5",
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
            activation_hook: Some(Arc::new(move |_| {
                activation_calls_hook.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            ..Default::default()
        },
    );

    let policy_rev = disable_auto_stage(&daemon, &owner).await;

    // Stale expected_revision on CheckForUpdate must not mutate state or download.
    let stale_check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), policy_rev + 99),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("stale check");
    assert_eq!(stale_check.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_check.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), policy_rev),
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
                meta: cmd_meta_rev(&owner, daemon.environment_id(), check.revision),
                version: "1.6.5".into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));
    let staged_rev = stage.revision;

    // 1) Stale CancelUpdate must NOT delete the staged artifact on disk.
    let stale_cancel = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), staged_rev - 1),
                version: Some("1.6.5".into()),
            },
        )
        .await
        .expect("stale cancel");
    assert_eq!(stale_cancel.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_cancel.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(
        daemon
            .state_dir()
            .join("updates")
            .join("1.6.5")
            .join("artifact.bin")
            .exists(),
        "rejected stale CancelUpdate must never delete staged artifact"
    );

    // 2) Stale ApplyUpdate(DesktopOnly) must NOT publish desktop-handoff.json.
    let stale_desktop = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), staged_rev - 1),
                version: "1.6.5".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("stale desktop apply");
    assert_eq!(stale_desktop.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_desktop.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(
        !daemon
            .state_dir()
            .join("updates")
            .join("desktop-handoff.json")
            .exists(),
        "rejected stale ApplyUpdate must never publish desktop handoff"
    );

    // 3) Stale ApplyUpdate(Daemon) must NOT commit activation intent or fire activation hook.
    let stale_daemon = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), staged_rev - 1),
                version: "1.6.5".into(),
                apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("stale daemon apply");
    assert_eq!(stale_daemon.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_daemon.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    assert!(
        dispatch_pending_activation(&daemon)
            .await
            .expect("no pending activation")
            .is_none()
    );
    assert_eq!(activation_calls.load(Ordering::SeqCst), 0);

    // 4) Valid ApplyUpdate(DesktopOnly) publishes exact update_id; exact & conflicting replays preserve it.
    let apply_meta = cmd_meta_rev(&owner, daemon.environment_id(), staged_rev);
    let apply_req = v1::ApplyUpdateRequest {
        meta: apply_meta.clone(),
        version: "1.6.5".into(),
        apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
        drain_mode: None,
        grace_secs: None,
    };
    let apply = daemon
        .submit(&owner, apply_req.clone())
        .await
        .expect("valid desktop apply");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let winning_update_id = apply
        .result
        .as_ref()
        .expect("winning update ref")
        .id
        .clone();

    let handoff_before = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read winning handoff")
        .expect("winning handoff present");
    assert_eq!(handoff_before.update_id, winning_update_id);

    // Exact replay: identical receipt AND published handoff still has the exact winning update_id.
    let replay = daemon
        .submit(&owner, apply_req)
        .await
        .expect("exact replay");
    assert_eq!(replay.result, apply.result);
    let handoff_after_replay = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff after replay")
        .expect("handoff still present");
    assert_eq!(handoff_after_replay.update_id, winning_update_id);

    // Conflicting replay (same client_request_id, different version): IdempotencyConflict, handoff untouched.
    let conflict = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: apply_meta,
                version: "9.9.9".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("conflicting replay");
    assert_eq!(conflict.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        conflict.issue.and_then(|i| i.code),
        Some(v1::IssueCode::IdempotencyConflict as i32)
    );
    let handoff_after_conflict = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff after conflict")
        .expect("handoff untouched");
    assert_eq!(handoff_after_conflict.update_id, winning_update_id);

    daemon.shutdown();
}
