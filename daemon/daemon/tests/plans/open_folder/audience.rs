//! Who sees the refusal of a moved folder on the event stream. Only a system that gives folder keys makes one.

use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::identity::{Actor, PeerTransport};
use akort_daemon_kernel::mesh::clock::FakeBootClock;
use akort_daemon_kernel::mesh::{
    ChannelBinding, ConnCtx, DeviceGrant, Locality, Scope, ScopeSet, Transport, insert_device_key,
};
use akort_daemon_mesh::read_auth::subscribe_request_scope_digest;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_runtime::stream::sync_events;
use akort_mesh::canon;
use akort_proto::v1;
use ed25519_dalek::SigningKey;
use tokio_stream::StreamExt as _;

use super::Rig;
use crate::common::*;

const PHONE: &str = "phone";
const PHONE_X25519: [u8; 32] = [9; 32];
const MESH_NOW_MS: i64 = 1_800_000_000_000;

fn phone_key() -> SigningKey {
    SigningKey::from_bytes(&[3; 32])
}

fn subscribe_sha256(request: &v1::SubscribeRequest) -> [u8; 32] {
    canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
        interest_id: &request.interest_id,
        generation: request.generation,
        target: Some(canon::TargetFields {
            environment_id: ids::ENV_LOCAL,
            project_id: None,
            mission_id: None,
            node_id: None,
            thread_id: None,
            turn_id: None,
            entity_id: None,
            owner_epoch: 0,
        }),
        collection: &request.collection,
        filter: &request.filter,
        after_cursor: request.after_cursor,
        stream_epoch: request.stream_epoch.as_deref(),
    })
}

/// Signs `request` as the phone, for a stream over the channel of [`phone_channel`].
fn proved(mut request: v1::SubscribeRequest) -> v1::SubscribeRequest {
    let (sha256, scope) = (
        subscribe_sha256(&request),
        subscribe_request_scope_digest(&request),
    );
    let binding = canon::h_cd(canon::DestinationBinding::NoiseHandshake(&[4; 32]));
    let (issued_at_ms, expires_at_ms) = (MESH_NOW_MS as u64, MESH_NOW_MS as u64 + 30_000);
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: PHONE,
        principal_id: "owner",
        destination_env_id: ids::ENV_LOCAL,
        method: canon::SYNC_EVENTS_METHOD,
        request_sha256: &sha256,
        subscription_id: Some(&request.interest_id),
        interest_scope_digest: &scope,
        channel_binding_hash: &binding,
        read_nonce: &[1; 16],
        issued_at_ms,
        expires_at_ms,
    });
    request.read_proof = Some(v1::DeviceReadProof {
        device_id: PHONE.into(),
        principal_id: "owner".into(),
        destination_env_id: ids::ENV_LOCAL.into(),
        subscription_id: Some(request.interest_id.clone()),
        interest_scope_digest: scope.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: vec![1; 16],
        issued_at: canon::timestamp_from_ms(issued_at_ms).ok(),
        expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
        device_ed25519_sig: canon::sign(&phone_key(), &message).to_vec(),
        method: canon::SYNC_EVENTS_METHOD.into(),
        request_sha256: sha256.to_vec(),
    });
    request
}

fn phone_channel() -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::CoordNoise,
        binding: ChannelBinding::Noise([4; 32]),
        mesh_peer: None,
        device_static: Some(PHONE_X25519),
    }
}

/// The request ids of every receipt that the stream of `actor` carries, from the start to now.
async fn streamed_receipts(rig: &Rig, actor: Actor) -> Vec<String> {
    let mut request = v1::SubscribeRequest {
        interest_id: "receipts".into(),
        generation: 1,
        target: Some(local()),
        collection: "receipts".into(),
        after_cursor: Some(0),
        stream_epoch: Some(rig.daemon.stream_epoch().into()),
        ..Default::default()
    };
    let mut channel = ConnCtx::from_peer_transport(PeerTransport::InProcess);
    if actor.device == PHONE {
        (request, channel) = (proved(request), phone_channel());
    }
    let head = rig.daemon.head();
    let (subscribe, inbound) = tokio::sync::mpsc::channel(1);
    let inbound = tokio_stream::wrappers::ReceiverStream::new(inbound);
    let mut frames = sync_events(rig.daemon.clone(), actor, channel, inbound);
    let frame = Some(v1::client_frame::Frame::Subscribe(request));
    let sent = subscribe.try_send(Ok(v1::ClientFrame { frame }));
    sent.expect("subscribe");
    let mut seen = Vec::new();
    let replay = async {
        loop {
            let frame = frames.next().await.expect("open stream").expect("admitted");
            match frame.frame {
                Some(v1::server_frame::Frame::Delta(delta)) => {
                    let change = delta.event.and_then(|event| event.change);
                    if let Some(v1::event::Change::Receipt(receipt)) = change {
                        seen.push(receipt.client_request_id);
                    }
                }
                Some(v1::server_frame::Frame::CaughtUp(at)) if at.cursor >= head => return,
                _ => {}
            }
        }
    };
    let replayed = tokio::time::timeout(Duration::from_secs(10), replay).await;
    replayed.expect("caught up within the deadline");
    seen
}

#[tokio::test]
async fn only_the_owners_stream_carries_the_old_path() {
    let rig = Rig::with("open-audience", |config| {
        config.with_mesh_clock(Arc::new(FakeBootClock::new(MESH_NOW_MS)))
    });
    let grant = DeviceGrant {
        device_id: PHONE.into(),
        principal_id: "owner".into(),
        ed25519_pub: phone_key().verifying_key().to_bytes(),
        x25519_pub: PHONE_X25519,
        scopes: ScopeSet::of(&[Scope::Read]),
        revoked: false,
    };
    let paired = rig.host(move |tx| insert_device_key(tx, &grant, b"cert", 0));
    paired.await.expect("pair the phone");

    let (old, new) = (rig.folder("old"), rig.work.join("new"));
    rig.opened(&old).await;
    std::fs::rename(&old, &new).expect("move");
    let moved = rig.open(&new).await;
    let moved_folder = moved.issue.as_ref().and_then(|i| i.moved_folder.as_ref());
    assert!(moved_folder.is_some(), "{moved:?}");
    let other = v1::UpdateProjectRequest {
        meta: meta(local(), 0),
        ..Default::default()
    };
    let other = rig.daemon.submit(&owner(), other).await.expect("receipt");
    assert_eq!(phase(&other), v1::ReceiptPhase::Rejected);

    for (viewer, sees_move) in [(owner(), true), (Actor::device("owner", PHONE), false)] {
        let device = viewer.device.clone();
        let seen = streamed_receipts(&rig, viewer).await;
        assert!(seen.contains(&other.client_request_id), "{device}");
        assert_eq!(
            seen.contains(&moved.client_request_id),
            sees_move,
            "{device}"
        );
    }
    shutdown(rig.daemon);
}
