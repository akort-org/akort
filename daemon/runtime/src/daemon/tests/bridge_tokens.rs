use super::*;

#[tokio::test]
async fn bridge_tokens_mint_owner_only_and_authenticate_only_over_local_ipc() {
    let dir = TempDir::new("bridge-auth");
    let clock = Arc::new(ManualClock::new(at(10, 50)));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_clock(clock.clone())
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let owner = Actor::owner();
    let target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    };
    let request = v1::MintBridgeTokenRequest {
        meta: cmd_meta(&owner, target.clone(), 0),
        profile_id: "default".into(),
        ttl_secs: Some(60),
    };
    let minted = daemon
        .mint_bridge_token(&owner, request.clone())
        .await
        .expect("owner mints");
    assert!(!minted.token_id.is_empty());
    let token_path = akort_daemon_kernel::ipc::bridge_token_path(&dir.0);
    assert_eq!(minted.token_path, token_path.display().to_string());
    let expires_at = minted.expires_at.expect("expiry");
    assert_eq!(expires_at.seconds, at(10, 50).timestamp() + 60);
    let replayed = daemon
        .mint_bridge_token(&owner, request)
        .await
        .expect("replay");
    assert_eq!(replayed.token_id, minted.token_id);
    assert_eq!(replayed.expires_at, Some(expires_at));
    let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with(".bridge.token.pending."))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let bearer = std::fs::read_to_string(&token_path).expect("bridge.token");
    assert!(bearer.starts_with(authz::BRIDGE_TOKEN_PREFIX));

    let auth = |peer, device: Option<&str>, bearer: &str| {
        let bearer = bearer.to_owned();
        let device = device.map(str::to_owned);
        let daemon = daemon.clone();
        async move {
            daemon
                .authenticate_request(None, device.as_deref(), Some(&bearer), peer)
                .await
        }
    };
    let actor = auth(PeerTransport::UnixSocket, None, &bearer)
        .await
        .expect("bridge over UDS");
    assert_eq!(actor, Actor::bridge(&minted.token_id, "default"));
    let expected_device = authz::bridge_device_id(&minted.token_id);
    auth(PeerTransport::UnixSocket, Some(&expected_device), &bearer)
        .await
        .expect("matching device header");
    let code = |r: Result<Actor, Status>| r.expect_err("refused").code();
    for peer in [
        PeerTransport::LoopbackTcp,
        PeerTransport::RemoteTcp,
        PeerTransport::InProcess,
    ] {
        assert_eq!(
            code(auth(peer, None, &bearer).await),
            tonic::Code::PermissionDenied,
            "{peer:?}"
        );
    }
    assert_eq!(
        code(daemon.authenticate(None, None, Some(&bearer), true)),
        tonic::Code::Unauthenticated
    );
    assert_eq!(
        code(auth(PeerTransport::UnixSocket, Some("desktop-local"), &bearer).await),
        tonic::Code::Unauthenticated
    );
    let forged = format!(
        "{}{}:{}",
        authz::BRIDGE_TOKEN_PREFIX,
        minted.token_id,
        "0".repeat(64)
    );
    assert_eq!(
        code(auth(PeerTransport::UnixSocket, None, &forged).await),
        tonic::Code::Unauthenticated
    );
    let bridge_mint = v1::MintBridgeTokenRequest {
        meta: cmd_meta(&actor, target.clone(), 0),
        profile_id: "default".into(),
        ttl_secs: None,
    };
    assert_eq!(
        daemon
            .mint_bridge_token(&actor, bridge_mint)
            .await
            .expect_err("a bridge cannot mint")
            .code(),
        tonic::Code::PermissionDenied
    );

    clock.advance(chrono::Duration::seconds(60));
    assert_eq!(
        code(auth(PeerTransport::UnixSocket, None, &bearer).await),
        tonic::Code::Unauthenticated,
        "expired"
    );
    assert_eq!(
        daemon
            .verify_actor_active(&actor)
            .await
            .expect_err("expired actor")
            .code(),
        tonic::Code::Unauthenticated
    );
    daemon
        .submit(
            &owner,
            v1::RevokeBridgeTokenRequest {
                meta: cmd_meta(&owner, target, 0),
                token_id: minted.token_id.clone(),
            },
        )
        .await
        .expect("owner revokes");
    assert_eq!(
        code(auth(PeerTransport::UnixSocket, None, &bearer).await),
        tonic::Code::PermissionDenied,
        "revoked"
    );
    assert_eq!(
        daemon
            .verify_actor_active(&actor)
            .await
            .expect_err("revoked actor")
            .code(),
        tonic::Code::PermissionDenied
    );
    daemon.shutdown();
}

#[tokio::test]
async fn bridge_actor_reaches_only_browser_service_entry_points() {
    let dir = TempDir::new("bridge-entry-points");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let minted = daemon
        .mint_bridge_token(&owner, mint_request(&owner, "default"))
        .await
        .expect("mint");
    let bridge = Actor::bridge(&minted.token_id, "default");
    let denied = |result: Result<(), Status>| result.expect_err("bridge refused").code();
    let gate = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        entity_id: Some(ids::NODE_MAP_VIEW.into()),
        ..Default::default()
    };
    assert_eq!(
        denied(daemon.read_design_gate(&bridge, gate).await.map(drop)),
        tonic::Code::PermissionDenied
    );
    let receipt = v1::ReceiptQuery {
        environment_id: daemon.environment_id().into(),
        device_id: bridge.device.clone(),
        client_request_id: akort_proto::new_request_id(),
    };
    assert_eq!(
        denied(daemon.get_receipt(&bridge, receipt).await.map(drop)),
        tonic::Code::PermissionDenied
    );
    daemon
        .read_tab_bindings(&bridge, v1::ListTabBindingsRequest::default())
        .await
        .expect("bridge lists tab bindings");
    let tool = daemon
        .invoke_browser_tool(&bridge, v1::BrowserToolRequest::default())
        .await
        .expect_err("empty tool call");
    assert_eq!(tool.code(), tonic::Code::InvalidArgument, "{tool:?}");
    daemon.shutdown();
}

#[tokio::test]
async fn bridge_expiry_and_revocation_are_checked_inside_the_transaction() {
    let dir = TempDir::new("bridge-tx-expiry");
    let clock = Arc::new(ManualClock::new(at(10, 50)));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_clock(clock.clone())
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let owner = Actor::owner();
    let minted = daemon
        .mint_bridge_token(&owner, mint_request(&owner, "default"))
        .await
        .expect("mint");
    let bridge = Actor::bridge(&minted.token_id, "default");
    let in_tx = |now_ms: i64| {
        let state = daemon.store.state.clone();
        let actor = bridge.clone();
        daemon.store.read_sql(move |conn| {
            Ok(authz::verify_actor_active_in_tx_at(
                conn,
                &state.read(),
                &actor,
                now_ms,
            ))
        })
    };
    assert!(in_tx(clock.now().timestamp_millis()).await.unwrap().is_ok());

    clock.advance(chrono::Duration::seconds(61));
    let expired = in_tx(clock.now().timestamp_millis()).await.unwrap();
    assert_eq!(
        expired.expect_err("expired").code(),
        tonic::Code::Unauthenticated
    );
    let read = daemon
        .read_tab_bindings(&bridge, v1::ListTabBindingsRequest::default())
        .await
        .expect_err("expired read");
    assert_eq!(read.code(), tonic::Code::Unauthenticated, "{read:?}");
    let bind = daemon
        .submit(
            &bridge,
            v1::BindTabRequest {
                meta: cmd_meta(&bridge, live_env_target(), 0),
                ..Default::default()
            },
        )
        .await
        .expect_err("expired bind");
    assert_eq!(bind.code(), tonic::Code::Unauthenticated, "{bind:?}");

    daemon
        .submit(
            &owner,
            v1::RevokeBridgeTokenRequest {
                meta: cmd_meta(&owner, live_env_target(), 0),
                token_id: minted.token_id.clone(),
            },
        )
        .await
        .expect("revoke");
    let revoked = in_tx(clock.now().timestamp_millis()).await.unwrap();
    assert_eq!(
        revoked.expect_err("revoked").code(),
        tonic::Code::PermissionDenied
    );
    let read = daemon
        .read_tab_bindings(&bridge, v1::ListTabBindingsRequest::default())
        .await
        .expect_err("revoked read");
    assert_eq!(read.code(), tonic::Code::PermissionDenied, "{read:?}");
    daemon.shutdown();
}

#[tokio::test]
async fn a_rejected_mint_promotes_the_stranded_active_bridge_token() {
    let dir = TempDir::new("bridge-mint-recover");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let minted = daemon
        .mint_bridge_token(&owner, mint_request(&owner, "default"))
        .await
        .expect("mint");
    let bearer = strand_bridge_token(&dir.0, &minted.token_id);
    let _ = daemon
        .mint_bridge_token(&owner, mint_request(&owner, "bad:profile"))
        .await;
    assert_eq!(
        std::fs::read_to_string(akort_daemon_kernel::ipc::bridge_token_path(&dir.0))
            .expect("promoted"),
        bearer
    );
    assert!(pending_bridge_files(&dir.0).is_empty());
    daemon.shutdown();
}

#[tokio::test]
async fn open_promotes_a_bridge_token_stranded_by_a_crash() {
    let dir = TempDir::new("bridge-boot-recover");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let minted = daemon
        .mint_bridge_token(&owner, mint_request(&owner, "default"))
        .await
        .expect("mint");
    let bearer = strand_bridge_token(&dir.0, &minted.token_id);
    daemon.shutdown();
    drop(daemon);
    let reopened = open_seeded(&dir);
    assert_eq!(
        std::fs::read_to_string(akort_daemon_kernel::ipc::bridge_token_path(&dir.0))
            .expect("promoted"),
        bearer
    );
    assert!(pending_bridge_files(&dir.0).is_empty());
    reopened.shutdown();
}
