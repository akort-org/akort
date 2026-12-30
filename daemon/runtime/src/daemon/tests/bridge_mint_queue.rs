use super::*;

#[tokio::test]
async fn a_cancelled_mint_holds_the_mint_lock_until_its_queued_commit_reconciles() {
    let dir = TempDir::new("bridge-mint-cancel");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let token_path = akort_daemon_kernel::ipc::bridge_token_path(&dir.0);
    let (release, parked) = park_writer(&daemon).await;
    let queued = arm_enqueue_probe(&daemon);
    let first_request = mint_request(&owner, "default");
    let first = tokio::spawn({
        let (daemon, owner, request) = (daemon.clone(), owner.clone(), first_request.clone());
        async move { daemon.mint_bridge_token(&owner, request).await }
    });
    queued
        .await
        .expect("mint #1 queued behind the parked writer");
    let pending = pending_bridge_files(&dir.0);
    assert_eq!(pending.len(), 1, "{pending:?}");
    let staged = std::fs::read_to_string(dir.0.join(&pending[0])).expect("staged secret");
    first.abort();
    assert!(first.await.expect_err("aborted").is_cancelled());
    assert!(
        daemon.bridge_mint.try_lock().is_err(),
        "the queued mint #1 job still owns the mint lock after its caller is gone"
    );

    let metaless = v1::MintBridgeTokenRequest {
        meta: None,
        ..mint_request(&owner, "default")
    };
    let mut second = std::pin::pin!(daemon.mint_bridge_token(&owner, metaless));
    let first_poll =
        std::future::poll_fn(|cx| std::task::Poll::Ready(second.as_mut().poll(cx).is_pending()))
            .await;
    assert!(
        first_poll,
        "mint #2 must block on the mint lock before validating"
    );
    assert_eq!(pending_bridge_files(&dir.0), pending);
    assert!(!token_path.exists());

    release.send(()).expect("release writer");
    parked.await.expect("parked job");
    let rejected = second.await;
    assert!(rejected.is_err(), "{rejected:?}");
    assert_eq!(
        std::fs::read_to_string(&token_path).expect("mint #1 promoted"),
        staged
    );
    assert!(pending_bridge_files(&dir.0).is_empty());

    let replayed = daemon
        .mint_bridge_token(&owner, first_request)
        .await
        .expect("replay mint #1");
    assert!(staged.starts_with(&format!(
        "{}{}:",
        authz::BRIDGE_TOKEN_PREFIX,
        replayed.token_id
    )));
    assert_eq!(std::fs::read_to_string(&token_path).unwrap(), staged);
    let actor = daemon
        .authenticate_request(None, None, Some(&staged), PeerTransport::UnixSocket)
        .await
        .expect("mint #1 secret is usable");
    assert_eq!(actor, Actor::bridge(&replayed.token_id, "default"));
    daemon.shutdown();
}

#[tokio::test]
async fn a_bridge_token_expiring_while_queued_for_the_writer_is_refused_in_the_transaction() {
    let dir = TempDir::new("bridge-queued-expiry");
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
    daemon
        .verify_actor_active(&bridge)
        .await
        .expect("live when submitted");
    let (release, parked) = park_writer(&daemon).await;
    let queued = arm_enqueue_probe(&daemon);
    let bind = tokio::spawn({
        let (daemon, bridge) = (daemon.clone(), bridge.clone());
        async move {
            daemon
                .submit(
                    &bridge,
                    v1::BindTabRequest {
                        meta: cmd_meta(&bridge, live_env_target(), 0),
                        ..Default::default()
                    },
                )
                .await
        }
    });
    queued.await.expect("bind queued behind the parked writer");
    clock.advance(chrono::Duration::seconds(61));
    release.send(()).expect("release writer");
    parked.await.expect("parked job");
    let refused = bind
        .await
        .expect("bind task")
        .expect_err("expired in the writer");
    assert_eq!(refused.code(), tonic::Code::Unauthenticated, "{refused:?}");
    daemon.shutdown();
}

#[tokio::test]
async fn a_historical_mint_replay_keeps_the_newer_active_bridge_token() {
    let dir = TempDir::new("bridge-mint-replay");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let first_request = mint_request(&owner, "default");
    let first = daemon
        .mint_bridge_token(&owner, first_request.clone())
        .await
        .expect("first mint");
    let second = daemon
        .mint_bridge_token(&owner, mint_request(&owner, "default"))
        .await
        .expect("second mint");
    assert_ne!(first.token_id, second.token_id);
    let token_path = akort_daemon_kernel::ipc::bridge_token_path(&dir.0);
    let active = std::fs::read_to_string(&token_path).expect("bridge.token");
    assert!(active.contains(&second.token_id));
    let replayed = daemon
        .mint_bridge_token(&owner, first_request)
        .await
        .expect("historical replay");
    assert_eq!(replayed.token_id, first.token_id);
    assert_eq!(replayed.expires_at, first.expires_at);
    assert_eq!(std::fs::read_to_string(&token_path).unwrap(), active);
    assert!(pending_bridge_files(&dir.0).is_empty());
    daemon.shutdown();
}
