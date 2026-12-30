use akort_daemon_kernel::ipc::test_support::{TempDir, pending_files};

use super::*;

#[tokio::test]
async fn admission_stages_secrets_only_for_fresh_valid_mints() {
    let root = TempDir::new("admit");
    let daemon = AkortDaemon::open(crate::daemon::DaemonConfig::new(&root.0).with_atlas_seed())
        .expect("open");
    let owner = Actor::owner();
    let request = |profile_id: &str| v1::MintBridgeTokenRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: crate::fixture::ids::ENV_LOCAL.into(),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: owner.device.clone(),
        }),
        profile_id: profile_id.into(),
        ttl_secs: Some(60),
    };
    let skipped = |admitted| matches!(admitted, Ok(AdmittedBridgeMint::Skipped));

    assert!(skipped(
        admit_mint_bridge_token(&daemon, &owner, &request("bad:profile")).await
    ));
    let unidentified = v1::MintBridgeTokenRequest {
        meta: None,
        ..request("default")
    };
    assert!(skipped(
        admit_mint_bridge_token(&daemon, &owner, &unidentified).await
    ));
    assert!(
        pending_files(&root.0).is_empty(),
        "nothing staged for rejected requests"
    );

    let minted = request("default");
    daemon
        .mint_bridge_token(&owner, minted.clone())
        .await
        .expect("mint");
    assert!(skipped(
        admit_mint_bridge_token(&daemon, &owner, &minted).await
    ));
    let conflicting = v1::MintBridgeTokenRequest {
        profile_id: "other".into(),
        ..minted
    };
    assert!(skipped(
        admit_mint_bridge_token(&daemon, &owner, &conflicting).await
    ));
    assert!(pending_files(&root.0).is_empty(), "replays stage no secret");

    let fresh = admit_mint_bridge_token(&daemon, &owner, &request("default")).await;
    let Ok(AdmittedBridgeMint::Staged { token_id, .. }) = fresh else {
        panic!("fresh mint must stage: {fresh:?}");
    };
    assert_eq!(
        pending_files(&root.0),
        [format!("{BRIDGE_PENDING_PREFIX}{token_id}")]
    );
    daemon.shutdown();
}
