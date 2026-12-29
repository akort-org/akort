//! An in-memory relay that joins the Mode 2 links of several daemons.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use akort_mesh::tunnel::{self, DeliveryCursor, SignalKind, TunnelError, TunnelEvent};
use tokio::sync::mpsc;

use super::TunnelLink;
use crate::mesh::DaemonCore;

/// An in-process relay: `send_data` lands on the destination node's link, numbered from 0.
#[derive(Default)]
pub struct Hub {
    nodes: parking_lot::Mutex<HashMap<String, (mpsc::UnboundedSender<TunnelEvent>, u64)>>,
    /// Drops every frame without closing anything, like a relay that went quiet.
    pub silent: std::sync::atomic::AtomicBool,
}

pub struct BridgeLink {
    node: String,
    events: mpsc::UnboundedReceiver<TunnelEvent>,
    hub: Arc<Hub>,
}

impl Hub {
    /// Registers `daemon`'s node (its host ed25519 key); the link's first event is a welcome.
    pub fn link(self: &Arc<Self>, daemon: &DaemonCore) -> BridgeLink {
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
