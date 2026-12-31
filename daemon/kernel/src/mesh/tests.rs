use super::test_support::grant;
use super::*;

#[test]
fn scope_set_round_trips_and_refuses_unknown_names() {
    let set = ScopeSet::of(&[Scope::Read, Scope::CredentialsRead]);
    assert_eq!(set.to_json(), r#"["read","credentials:read"]"#);
    assert_eq!(ScopeSet::from_json(&set.to_json()).expect("parse"), set);
    assert!(!set.contains(Scope::Write));
    assert!(ScopeSet::from_json(r#"["read","admin"]"#).is_err());
}

#[test]
fn effects_bump_epoch_only_on_change_and_revoke_ends_streams() {
    let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
    let mut rx = runtime.subscribe_authz("phone");
    runtime.apply_all([MeshEffect::Grant(grant()), MeshEffect::Grant(grant())].into_iter());
    assert_eq!(runtime.authz_epoch("phone"), 1);
    assert!(rx.has_changed().expect("open"));
    rx.mark_unchanged();
    runtime.apply_all(std::iter::once(MeshEffect::DeviceRevoked("phone".into())));
    assert!(rx.has_changed().expect("open"));
    assert!(runtime.device_grant("phone").expect("grant").revoked);
    assert!(
        runtime
            .device_by_static(&[2; 32])
            .expect("by static")
            .revoked
    );
}

#[test]
fn peer_by_static_returns_only_a_unique_unrevoked_pin() {
    let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
    let pin = |env_id: &str| PeerPin {
        env_id: env_id.into(),
        ed25519_pub: [1; 32],
        noise_x25519_pub: [9; 32],
        sealing_x25519_pub: [3; 32],
        revoked: false,
    };
    assert_eq!(runtime.peer_by_static(&[9; 32]), None);
    runtime.apply_all(std::iter::once(MeshEffect::Pin(pin("env-b"))));
    let peer = runtime.peer_by_static(&[9; 32]).expect("pinned");
    assert_eq!(peer.env_id, "env-b");
    assert!(runtime.is_live_peer(&peer));
    assert_eq!(runtime.peer_by_static(&[8; 32]), None);
    runtime.apply_all(std::iter::once(MeshEffect::Pin(pin("env-c"))));
    assert_eq!(
        runtime.peer_by_static(&[9; 32]),
        None,
        "ambiguous static is denied"
    );
    runtime.apply_all(std::iter::once(MeshEffect::PeerRevoked("env-c".into())));
    assert_eq!(
        runtime.peer_by_static(&[9; 32]).expect("unique").env_id,
        "env-b"
    );
    runtime.apply_all(std::iter::once(MeshEffect::PeerRevoked("env-b".into())));
    assert_eq!(
        runtime.peer_by_static(&[9; 32]),
        None,
        "revoked pin is denied"
    );
}

#[test]
fn peer_daemons_are_refused_only_while_held_back_and_clones_share_the_mode() {
    let runtime =
        |mode| MeshRuntime::with_peer_daemons(Arc::new(clock::FakeBootClock::new(0)), mode);
    let held_back = runtime(PeerDaemons::HeldBack);
    for runtime in [held_back.clone(), held_back] {
        assert!(matches!(
            runtime.require_peer_daemons(),
            Err(DaemonError::PeerDaemonsHeldBack)
        ));
    }
    let enabled = runtime(PeerDaemons::Enabled);
    for runtime in [enabled.clone(), enabled, MeshRuntime::default()] {
        assert!(runtime.require_peer_daemons().is_ok());
    }
}

#[tokio::test]
async fn revocable_stream_ends_on_epoch_change() {
    use tokio_stream::StreamExt;
    let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
    let authz = runtime.subscribe_authz("phone");
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<u32, Status>>(4);
    let mut stream = revocable(authz, tokio_stream::wrappers::ReceiverStream::new(rx));
    tx.send(Ok(1)).await.expect("send");
    assert_eq!(stream.next().await.expect("frame").expect("ok"), 1);
    tx.send(Ok(2)).await.expect("send");
    runtime.bump_authz_epoch("phone");
    let denied = stream.next().await.expect("item").expect_err("revoked");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert!(stream.next().await.is_none(), "buffered frame 2 is dropped");
}
