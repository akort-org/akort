//! Two daemons on one in-memory relay, for peer_router and integration gates.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use akort_mesh::tunnel::{self, DeliveryCursor, SignalKind, TunnelError, TunnelEvent};
use tokio::sync::mpsc;

use super::coord::start_with;
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::mesh::coord_tunnel::{
    CoordConfig, CoordHttp, CoordTunnel, HttpReply, HttpRequest, TunnelConnector, TunnelLink,
};
use crate::v1;

/// The address both tunnels claim; only its normalized form is ever compared.
pub const RELAY_URL: &str = "https://relay.test";

/// An in-process relay: `send_data` lands on the destination node's link, numbered from 0.
#[derive(Default)]
pub(crate) struct Hub {
    nodes: parking_lot::Mutex<HashMap<String, (mpsc::UnboundedSender<TunnelEvent>, u64)>>,
    /// Drops every frame without closing anything, like a relay that went quiet.
    pub(crate) silent: std::sync::atomic::AtomicBool,
}

pub(crate) struct BridgeLink {
    node: String,
    events: mpsc::UnboundedReceiver<TunnelEvent>,
    hub: Arc<Hub>,
}

impl Hub {
    /// Registers `daemon`'s node (its host ed25519 key); the link's first event is a welcome.
    pub(crate) fn link(self: &Arc<Self>, daemon: &AkortDaemon) -> BridgeLink {
        let keys = daemon.mesh().host_keys().expect("host keys");
        let node = tunnel::node_id_from_pub(&keys.ed25519.verifying_key().to_bytes());
        let (tx, events) = mpsc::unbounded_channel();
        let _ = tx.send(TunnelEvent::Welcome {
            relay_instance_id: "relay-test".into(),
            resumed: false,
        });
        self.nodes.lock().insert(node.clone(), (tx, 0));
        BridgeLink {
            node,
            events,
            hub: self.clone(),
        }
    }
}

impl TunnelLink for BridgeLink {
    type Cursor = DeliveryCursor;

    fn node_id(&self) -> &str {
        &self.node
    }

    fn cursor(&self) -> DeliveryCursor {
        DeliveryCursor::default()
    }

    async fn recv(&mut self) -> Result<TunnelEvent, TunnelError> {
        Ok(self.events.recv().await.unwrap_or(TunnelEvent::Closed))
    }

    async fn ack(&mut self, _seq: u64) -> Result<(), TunnelError> {
        Ok(())
    }

    fn send_data(
        &mut self,
        session_id: &str,
        dest_node: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = Result<(), TunnelError>> + Send {
        if !self.hub.silent.load(std::sync::atomic::Ordering::SeqCst)
            && let Some((tx, next_seq)) = self.hub.nodes.lock().get_mut(dest_node)
        {
            let _ = tx.send(TunnelEvent::Data {
                session_id: session_id.to_owned(),
                source_node: self.node.clone(),
                seq: *next_seq,
                ciphertext: ciphertext.to_vec(),
            });
            *next_seq += 1;
        }
        async { Ok(()) }
    }

    fn send_signal(
        &mut self,
        session_id: &str,
        dest_node: &str,
        kind: SignalKind,
        payload: &[u8],
    ) -> impl Future<Output = Result<(), TunnelError>> + Send {
        if !self.hub.silent.load(std::sync::atomic::Ordering::SeqCst)
            && let Some((tx, next_seq)) = self.hub.nodes.lock().get_mut(dest_node)
        {
            let _ = tx.send(TunnelEvent::Signal {
                session_id: session_id.to_owned(),
                source_node: self.node.clone(),
                seq: *next_seq,
                kind,
                ciphertext: payload.to_vec(),
            });
            *next_seq += 1;
        }
        async { Ok(()) }
    }
}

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
