//! An RPC to the daemon's own router over the in-memory relay.

use tonic::Code;

use super::{DaemonHost, OnDaemon};
use crate::mesh::coord_tunnel::dial_peer_via_relay;
use crate::mesh::coord_tunnel::test_support::*;
use crate::mesh::peer_router::test_support::peer_pin;
use crate::mesh_rpc::coord_test_support::relay_pair;
use crate::v1;

fn origin(label: &str, env: &str) -> OnDaemon<Origin> {
    let host = DaemonHost::new();
    let origin = origin_on(&host.host, label, |config| {
        config.with_environment(env, env)
    });
    host.attach(origin)
}

#[tokio::test]
async fn relay_pair_carries_a_unary_rpc_from_a_to_b() {
    let a = origin("pair-a", "env-a");
    let b = origin("pair-b", "env-b");
    let (pin_b, pin_a) = (peer_pin(&b.daemon, "env-b"), peer_pin(&a.daemon, "env-a"));
    a.daemon
        .host(move |tx| crate::mesh::pin_peer(tx, &pin_b, 0))
        .await
        .unwrap()
        .unwrap();
    b.daemon
        .host(move |tx| crate::mesh::pin_peer(tx, &pin_a, 0))
        .await
        .unwrap()
        .unwrap();
    let pair = relay_pair(&a.daemon, &b.daemon).await.unwrap();
    let (channel, ctx) = dial_peer_via_relay(&a.daemon, "env-b").await.unwrap();
    assert_eq!(ctx.mesh_peer.unwrap().env_id, "env-b");
    let pins = akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
        .get_host_pins(v1::GetHostPinsRequest {})
        .await
        .unwrap()
        .into_inner()
        .pins
        .unwrap();
    assert_eq!(pins.env_id, "env-b");
    let (_, back) = dial_peer_via_relay(&b.daemon, "env-a").await.unwrap();
    assert_eq!(back.mesh_peer.unwrap().env_id, "env-a");
    drop(pair);
    let off = dial_peer_via_relay(&a.daemon, "env-b").await.unwrap_err();
    assert_eq!(
        off.code(),
        Code::Unavailable,
        "dropping the pair stops Mode 2"
    );
}
