use std::sync::Arc;

use super::connection_actor;
use crate::{ConnCtx, MeshEffect, MeshPeer, MeshRuntime, PeerPin, PeerTransport, Transport, clock};
use akort_daemon_kernel::mesh::test_support::grant;

#[test]
fn connection_actor_comes_from_live_pins_only() {
    let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
    let peer = MeshPeer {
        env_id: "env-b".into(),
        noise_static: [9; 32],
    };
    let ctx = ConnCtx {
        mesh_peer: Some(peer.clone()),
        ..ConnCtx::from_peer_transport(PeerTransport::RemoteTcp)
    };
    assert!(
        connection_actor(&runtime, &ctx).is_none(),
        "plaintext is not a Noise transport"
    );
    let mesh = ConnCtx {
        transport: Transport::MeshNoise,
        ..ctx
    };
    assert!(connection_actor(&runtime, &mesh).expect("noise").is_err());
    let pin = PeerPin {
        env_id: "env-b".into(),
        ed25519_pub: [1; 32],
        noise_x25519_pub: [9; 32],
        sealing_x25519_pub: [3; 32],
        revoked: false,
    };
    runtime.apply_for_test(MeshEffect::Pin(pin));
    let actor = connection_actor(&runtime, &mesh)
        .expect("noise")
        .expect("pinned");
    assert_eq!(actor.device, "peer:env-b");
    let rotated = ConnCtx {
        mesh_peer: Some(MeshPeer {
            noise_static: [8; 32],
            ..peer
        }),
        ..mesh.clone()
    };
    assert!(
        connection_actor(&runtime, &rotated)
            .expect("noise")
            .is_err()
    );
    runtime.apply_for_test(MeshEffect::PeerRevoked("env-b".into()));
    assert!(connection_actor(&runtime, &mesh).expect("noise").is_err());

    runtime.apply_for_test(MeshEffect::Grant(grant()));
    let coord = ConnCtx {
        transport: Transport::CoordNoise,
        mesh_peer: None,
        device_static: Some([2; 32]),
        ..mesh
    };
    let device = connection_actor(&runtime, &coord)
        .expect("noise")
        .expect("device");
    assert_eq!(
        (device.principal.as_str(), device.device.as_str()),
        ("owner", "phone")
    );
}
