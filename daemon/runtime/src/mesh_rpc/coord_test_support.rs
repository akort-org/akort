//! Two daemons on one in-memory relay, for peer_router and integration gates.

use std::future::Future;
use std::sync::Arc;

use akort_mesh::tunnel::{DeliveryCursor, TunnelError};

use super::coord::start_with;
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::mesh::coord_tunnel::relay_hub::{BridgeLink, Hub};
use crate::mesh::coord_tunnel::{
    CoordConfig, CoordHttp, CoordTunnel, HttpReply, HttpRequest, TunnelConnector,
};
use crate::v1;

/// The address both tunnels claim; only its normalized form is ever compared.
pub const RELAY_URL: &str = "https://relay.test";

/// Hands out one link; later reconnects wait forever (the pair lives as long as its relay).
struct BridgeConnector(parking_lot::Mutex<Option<BridgeLink>>);

impl TunnelConnector for BridgeConnector {
    type Link = BridgeLink;

    fn connect(
        &self,
        _: DeliveryCursor,
    ) -> impl Future<Output = Result<BridgeLink, TunnelError>> + Send {
        let link = self.0.lock().take();
        async move {
            match link {
                Some(link) => Ok(link),
                None => std::future::pending().await,
            }
        }
    }
}

/// The coordination HTTP routes with nothing enrolled, revoked or registered.
pub struct NullHttp;

impl CoordHttp for NullHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpReply, DaemonError> {
        let body = match request.method {
            http::Method::GET => serde_json::json!({ "revocations": [] }),
            _ => serde_json::json!({}),
        };
        Ok(HttpReply {
            status: 200,
            body: serde_json::to_vec(&body)?,
        })
    }
}

/// Mode 2 running on both daemons over one in-memory relay; dropping it stops both.
pub struct RelayPair {
    _a: CoordTunnel<NullHttp>,
    _b: CoordTunnel<NullHttp>,
}

/// Starts Mode 2 on `a` and `b` and adds each a `SelfHostedRelay` route to the other, so
/// `dial_peer_via_relay` works both ways. Peer pins are the caller's: the relay never pins.
pub async fn relay_pair(
    a: &Arc<AkortDaemon>,
    b: &Arc<AkortDaemon>,
) -> Result<RelayPair, DaemonError> {
    for (owner, peer) in [(a, b), (b, a)] {
        let peer_env = peer.environment_id().to_owned();
        owner
            .host(move |tx| {
                let r#ref = Some(tx.make_ref("routes", &format!("mode2-{peer_env}"), 1));
                tx.put(v1::ConnectionRoute {
                    r#ref,
                    environment_id: peer_env,
                    kind: Some(v1::ConnectionRouteKind::SelfHostedRelay as i32),
                    coordination_url: Some(RELAY_URL.into()),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
            .map_err(|rejection| DaemonError::Invalid(format!("{rejection:?}")))?;
    }
    let hub = Arc::new(Hub::default());
    let config = CoordConfig {
        coordination_url: RELAY_URL.into(),
        enabled: true,
        ..CoordConfig::default()
    };
    let start = |daemon: &Arc<AkortDaemon>| {
        let connector = BridgeConnector(parking_lot::Mutex::new(Some(hub.link(daemon))));
        start_with(daemon, &config, connector, NullHttp)?
            .ok_or_else(|| DaemonError::Invalid("Mode 2 did not start".into()))
    };
    Ok(RelayPair {
        _a: start(a)?,
        _b: start(b)?,
    })
}
