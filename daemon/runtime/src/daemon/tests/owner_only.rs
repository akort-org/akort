use super::*;

#[tokio::test]
async fn pairing_requires_owner_protects_active_devices_and_rejects_reserved_ids() {
    let dir = TempDir::new("pairing-authz");
    let daemon = open_seeded(&dir);

    let owner = Actor::owner();
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let env_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    };
    let identity = |device_id: &str, secret: &str| {
        Some(v1::DeviceIdentity {
            device_id: device_id.into(),
            label: "Test Device".into(),
            public_key: secret.into(),
            platform_key: "ios".into(),
            ..Default::default()
        })
    };

    assert_eq!(
        daemon
            .submit(
                &phone,
                v1::BeginPairingRequest {
                    meta: cmd_meta(&phone, env_target.clone(), 0),
                    identity: identity("device-new", "sec-1"),
                },
            )
            .await
            .expect_err("paired device cannot BeginPairing")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &phone,
                v1::PairDeviceRequest {
                    meta: cmd_meta(&phone, env_target.clone(), 0),
                    code_ref: Some(v1::Ref {
                        kind: "pairing_codes".into(),
                        id: "pair-000001".into(),
                        ..Default::default()
                    }),
                    identity: identity("device-new", "sec-1"),
                },
            )
            .await
            .expect_err("paired device cannot PairDevice")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .submit(
                &phone,
                v1::RevokeDeviceRequest {
                    meta: cmd_meta(&phone, env_target.clone(), 0),
                    device_id: "device-pixel".into(),
                },
            )
            .await
            .expect_err("paired device cannot RevokeDevice")
            .code(),
        tonic::Code::PermissionDenied
    );

    for reserved in [
        "",
        "   ",
        "desktop-local",
        "local",
        "owner",
        "host",
        "agent-w001",
        "agent:agent-w001",
    ] {
        let receipt = daemon
            .submit(
                &owner,
                v1::BeginPairingRequest {
                    meta: cmd_meta(&owner, env_target.clone(), 0),
                    identity: identity(reserved, "sec-1"),
                },
            )
            .await
            .expect("owner submit reserved device_id");
        assert_eq!(
            receipt.phase,
            Some(v1::ReceiptPhase::Rejected as i32),
            "reserved device_id {reserved:?} must be rejected"
        );
        assert_eq!(
            receipt.issue.and_then(|i| i.code),
            Some(v1::IssueCode::InvalidArgument as i32)
        );
    }

    let overwrite_active = daemon
        .submit(
            &owner,
            v1::BeginPairingRequest {
                meta: cmd_meta(&owner, env_target.clone(), 0),
                identity: identity(ids::DEVICE_PHONE, "hijack-secret"),
            },
        )
        .await
        .expect("owner overwrite attempt");
    assert_eq!(
        overwrite_active.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(
        overwrite_active.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    daemon
        .authenticate(
            None,
            Some(ids::DEVICE_PHONE),
            Some(ids::DEVICE_PHONE_CREDENTIAL),
            false,
        )
        .expect("original active device credential stays intact");

    let revoked = daemon
        .submit(
            &owner,
            v1::RevokeDeviceRequest {
                meta: cmd_meta(&owner, env_target.clone(), 0),
                device_id: ids::DEVICE_PHONE.into(),
            },
        )
        .await
        .expect("owner revokes device");
    assert_eq!(revoked.phase, Some(v1::ReceiptPhase::Completed as i32));

    let begun = daemon
        .submit(
            &owner,
            v1::BeginPairingRequest {
                meta: cmd_meta(&owner, env_target.clone(), 0),
                identity: identity(ids::DEVICE_PHONE, "clean-repaired-secret"),
            },
        )
        .await
        .expect("owner begins clean re-pair after revoke");
    assert_eq!(begun.phase, Some(v1::ReceiptPhase::Completed as i32));
    let repaired = daemon
        .submit(
            &owner,
            v1::PairDeviceRequest {
                meta: cmd_meta(&owner, env_target, 0),
                code_ref: begun.result,
                identity: identity(ids::DEVICE_PHONE, "clean-repaired-secret"),
            },
        )
        .await
        .expect("owner completes clean re-pair");
    assert_eq!(repaired.phase, Some(v1::ReceiptPhase::Completed as i32));
    daemon
        .authenticate(
            None,
            Some(ids::DEVICE_PHONE),
            Some("clean-repaired-secret"),
            false,
        )
        .expect("re-paired credential authenticates");

    daemon.shutdown();
}

#[tokio::test]
async fn update_role_is_owner_only_and_only_narrows_builtin_tools() {
    use crate::harness::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride, read_role_config};
    let dir = TempDir::new("update-role");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        entity_id: Some("implementer".into()),
        ..Default::default()
    };
    let update = |config_ref: v1::Ref| v1::UpdateRoleRequest {
        meta: cmd_meta(&owner, target.clone(), 0),
        config_ref: Some(config_ref),
    };
    let stage = |cfg: &RoleConfigOverride| {
        stage_for_actor(
            &daemon,
            &owner,
            target.clone(),
            v1::StagePurpose::Config,
            serde_json::to_vec(cfg).expect("json"),
        )
    };

    let widen = stage(&RoleConfigOverride {
        allowed_builtin_tools: Some(vec!["plan_compact".into()]),
        ..Default::default()
    })
    .await;
    let rejected = daemon
        .submit(&owner, update(widen))
        .await
        .expect("widening is rejected through the receipt");
    assert_eq!(
        rejected.phase,
        Some(v1::ReceiptPhase::Rejected as i32),
        "{rejected:?}"
    );
    assert_eq!(
        rejected.issue.and_then(|i| i.code),
        Some(v1::IssueCode::PermissionDenied as i32)
    );
    assert!(
        read_role_config(&daemon, "implementer")
            .await
            .expect("read")
            .is_none(),
        "{ROLE_CONFIG_META_PREFIX} row must not be written by a rejected override"
    );

    let narrow_cfg = RoleConfigOverride {
        allowed_builtin_tools: Some(vec!["plan_read".into()]),
        ..Default::default()
    };
    let narrow = stage(&narrow_cfg).await;
    let receipt = daemon
        .submit(&owner, update(narrow.clone()))
        .await
        .expect("owner narrows allowed_builtin_tools");
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{receipt:?}"
    );
    assert_eq!(
        read_role_config(&daemon, "implementer")
            .await
            .expect("read"),
        Some(narrow_cfg)
    );

    let (agent, _) = auth_agent(
        &daemon,
        "tok-update-role",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let denied = daemon
        .submit(&agent, update(narrow))
        .await
        .expect_err("agent actor cannot update roles");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    daemon.shutdown();
}

#[tokio::test]
async fn updater_and_bridge_token_rpcs_are_owner_only() {
    let dir = TempDir::new("updater-ipc-seam");
    let daemon = open_seeded(&dir);
    let device = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let (agent, _) = auth_agent(
        &daemon,
        "tok-updater-seam",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    };

    for non_owner in [&device, &agent] {
        let meta = || cmd_meta(non_owner, target.clone(), 0);
        assert_eq!(
            daemon
                .read_update_status(
                    non_owner,
                    v1::GetUpdateStatusRequest {
                        target: Some(target.clone()),
                    },
                )
                .await
                .expect_err("non-owner GetUpdateStatus")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    non_owner,
                    v1::CheckForUpdateRequest {
                        meta: meta(),
                        manifest_url: None,
                    },
                )
                .await
                .expect_err("non-owner CheckForUpdate")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    non_owner,
                    v1::StageUpdateRequest {
                        meta: meta(),
                        version: "1.0.1".into(),
                    },
                )
                .await
                .expect_err("non-owner StageUpdate")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    non_owner,
                    v1::ApplyUpdateRequest {
                        meta: meta(),
                        version: "1.0.1".into(),
                        apply_target: None,
                        drain_mode: None,
                        grace_secs: None,
                    },
                )
                .await
                .expect_err("non-owner ApplyUpdate")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    non_owner,
                    v1::CancelUpdateRequest {
                        meta: meta(),
                        version: Some("1.0.1".into()),
                    },
                )
                .await
                .expect_err("non-owner CancelUpdate")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    non_owner,
                    v1::SetUpdatePolicyRequest {
                        meta: meta(),
                        policy: Some(v1::UpdatePolicy::default()),
                    },
                )
                .await
                .expect_err("non-owner SetUpdatePolicy")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .mint_bridge_token(
                    non_owner,
                    v1::MintBridgeTokenRequest {
                        meta: meta(),
                        profile_id: "default".into(),
                        ttl_secs: None,
                    },
                )
                .await
                .expect_err("non-owner MintBridgeToken")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            daemon
                .submit(
                    non_owner,
                    v1::RevokeBridgeTokenRequest {
                        meta: meta(),
                        token_id: "tok-1".into(),
                    },
                )
                .await
                .expect_err("non-owner RevokeBridgeToken")
                .code(),
            tonic::Code::PermissionDenied
        );
    }
    daemon.shutdown();
}
