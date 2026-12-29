//! Pins and routes between two daemons, for every crate that tests a peer session.

use super::*;
use crate::{PeerPin, pin_peer};

pub fn peer_pin(daemon: &DaemonCore, env_id: &str) -> PeerPin {
    let keys = daemon.mesh().host_keys().expect("keys");
    PeerPin {
        env_id: env_id.into(),
        ed25519_pub: keys.ed25519.verifying_key().to_bytes(),
        noise_x25519_pub: keys.noise.public,
        sealing_x25519_pub: keys.sealing_pub(),
        revoked: false,
    }
}

pub async fn link(from: &Arc<DaemonCore>, to: &Arc<DaemonCore>, address: Option<String>) {
    let spki = to.mesh().host_keys().expect("keys").tls_leaf.spki_sha256;
    link_pinned(from, to, address, spki).await;
}

/// Links with an explicit route-row SPKI pin (a stale one models a peer that rotated its leaf).
pub async fn link_pinned(
    from: &Arc<DaemonCore>,
    to: &Arc<DaemonCore>,
    address: Option<String>,
    spki: [u8; 32],
) {
    let pin = peer_pin(to, to.environment_id());
    let spki = hex::encode(spki);
    from.host(move |tx| {
        pin_peer(tx, &pin, 0)?;
        if let Some(address) = address {
            let id = format!("route-{}-lan", pin.env_id);
            tx.put(v1::ConnectionRoute {
                r#ref: Some(tx.make_ref("routes", &id, 1)),
                environment_id: pin.env_id.clone(),
                kind: Some(v1::ConnectionRouteKind::Lan as i32),
                address,
                preferred: true,
                tls_spki_sha256: Some(spki),
                ..Default::default()
            });
        }
        Ok(())
    })
    .await
    .expect("host")
    .expect("link");
}

pub async fn stored_rotation(daemon: &DaemonCore) -> (i64, Option<Vec<u8>>) {
    daemon
        .query_ledger(|sql| {
            Ok(sql.query_row(
                "SELECT rotation_seq, rotation_record FROM mesh_peer_pins WHERE env_id = 'env-b'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .expect("pin row")
}

/// The bootstrap's last step: verifies `pins` against the live pin and stores their rotation record.
pub async fn store_host_pins(
    daemon: &DaemonCore,
    env_id: &str,
    pins: &v1::HostPins,
) -> Result<u64, Status> {
    let pin = live_pin(daemon, env_id).await?;
    let (record, _) = verified_record(env_id, &pin, pins)?;
    persist_rotation(daemon, env_id, &pin, &record).await
}

pub fn signed_delivery(
    daemon: &DaemonCore,
    env_id: &str,
    message_id: &str,
    payload: &v1::PeerPayload,
) -> Result<v1::DeliverPeerMessageRequest, Status> {
    super::signed_delivery(daemon, env_id, message_id, payload)
}

pub async fn deliver(
    daemon: &Arc<DaemonCore>,
    env_id: &str,
    request: v1::DeliverPeerMessageRequest,
) -> Result<v1::Receipt, Status> {
    super::deliver(daemon, env_id, request).await
}

pub fn read_scope(service_method: &str, payload: &[u8]) -> Result<[u8; 32], Status> {
    super::read_scope(service_method, payload)
}

pub async fn execute_read<F>(
    authorized: &ReadAuthorized,
    service_method: &str,
    payload: &[u8],
    get_receipt: impl FnOnce(Actor, v1::ReceiptQuery) -> F,
) -> Result<Vec<u8>, Status>
where
    F: Future<Output = Result<v1::ReceiptLookup, Status>>,
{
    super::execute_read(authorized, service_method, payload, get_receipt).await
}
