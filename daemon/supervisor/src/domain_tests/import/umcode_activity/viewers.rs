//! The readers of the journal: the owner, and paired devices that prove each subscription.

use std::collections::BTreeSet;

use akort_daemon_runtime::PeerTransport;
use akort_daemon_runtime::mesh::read_auth::subscribe_request_scope_digest;
use akort_daemon_runtime::mesh::{
    ChannelBinding, ConnCtx, DeviceGrant, Locality, Scope, ScopeSet, Transport, insert_device_key,
};
use akort_daemon_runtime::stream::{Outbound, sync_events};
use akort_mesh::canon;
use akort_proto::v1;
use akort_proto::v1::event::Change;
use akort_proto::v1::server_frame::Frame;
use akort_rpc::v1::activity_service_server::ActivityService;
use ed25519_dalek::SigningKey;
use tokio::sync::mpsc;
use tonic::codegen::tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tonic::{Request, Status};

use super::super::umcode_support::{Rig, within};
use super::write;
use crate::daemon::Actor;
use crate::server::{AkortService, CREDENTIAL_HEADER};
use crate::state::Entity;

const PROOF_TTL_MS: u64 = 5 * 60 * 1_000;

/// One reader of the journal; a paired device proves each subscription with its key.
pub(super) struct Viewer {
    pub(super) actor: Actor,
    ctx: ConnCtx,
    key: Option<SigningKey>,
}

impl Viewer {
    pub(super) fn owner() -> Self {
        Self {
            actor: Actor::owner(),
            ctx: ConnCtx::from_peer_transport(PeerTransport::InProcess),
            key: None,
        }
    }

    /// The device `{principal}-phone`, paired with the host and connected over its own channel.
    pub(super) async fn paired(rig: &Rig, principal: &str, seed: u8) -> Self {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let actor = Actor::device(principal, format!("{principal}-phone"));
        let grant = DeviceGrant {
            device_id: actor.device.clone(),
            principal_id: principal.into(),
            ed25519_pub: key.verifying_key().to_bytes(),
            x25519_pub: [seed; 32],
            scopes: ScopeSet::of(&[Scope::Read]),
            revoked: false,
        };
        write(rig, move |tx| {
            assert!(insert_device_key(tx, &grant, b"cert", 0).expect("pair"));
        })
        .await;
        let ctx = ConnCtx {
            locality: Locality::Remote,
            transport: Transport::CoordNoise,
            binding: ChannelBinding::Noise([seed; 32]),
            mesh_peer: None,
            device_static: Some([seed; 32]),
        };
        let key = Some(key);
        Self { actor, ctx, key }
    }

    /// The ids `GetActivity` answers.
    pub(super) async fn listed(&self, rig: &Rig) -> BTreeSet<String> {
        let mut request = Request::new(v1::GetActivityRequest::default());
        request.extensions_mut().insert(self.ctx.clone());
        if self.key.is_none() {
            let token = rig.daemon.owner_session_token().parse().expect("token");
            request.metadata_mut().insert(CREDENTIAL_HEADER, token);
        }
        let service = AkortService::new(rig.daemon.clone());
        let answer = within("list", service.get_activity(request)).await;
        let journal = answer.expect("journal").into_inner();
        journal.rows.iter().map(Entity::key).collect()
    }

    /// An open interest in the journal, past its first `CaughtUp`, with what it replayed until then.
    pub(super) async fn subscribe(
        &self,
        rig: &Rig,
        after_cursor: Option<u64>,
    ) -> (Subscription, Seen) {
        let environment_id = rig.daemon.environment_id().to_owned();
        let mut request = v1::SubscribeRequest {
            interest_id: "activity".into(),
            generation: 1,
            target: Some(v1::Target {
                environment_id: environment_id.clone(),
                ..Default::default()
            }),
            collection: v1::ActivityEvent::KIND.into(),
            after_cursor,
            ..Default::default()
        };
        if let Some(key) = &self.key {
            request.read_proof = Some(self.proof(key, &environment_id, &request));
        }
        let (inbound, frames) = mpsc::channel(1);
        let subscribe = v1::ClientFrame {
            frame: Some(v1::client_frame::Frame::Subscribe(request)),
        };
        inbound.try_send(Ok(subscribe)).expect("subscribe");
        let head = rig.daemon.head();
        let frames = sync_events(
            rig.daemon.clone(),
            self.actor.clone(),
            self.ctx.clone(),
            ReceiverStream::new(frames),
        );
        let mut subscription = Subscription {
            _inbound: inbound,
            frames,
        };
        let seen = subscription.until(head).await;
        (subscription, seen)
    }

    fn proof(
        &self,
        key: &SigningKey,
        environment_id: &str,
        request: &v1::SubscribeRequest,
    ) -> v1::DeviceReadProof {
        let request_sha256 = canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
            interest_id: &request.interest_id,
            generation: request.generation,
            target: Some(canon::TargetFields {
                environment_id,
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
            stream_epoch: None,
        });
        let ChannelBinding::Noise(channel) = &self.ctx.binding else {
            panic!("a paired device has a channel of its own");
        };
        let binding = canon::h_cd(canon::DestinationBinding::NoiseHandshake(channel));
        let interest = subscribe_request_scope_digest(request);
        let nonce = uuid::Uuid::now_v7().into_bytes();
        let issued_at_ms = chrono::Utc::now().timestamp_millis() as u64;
        let expires_at_ms = issued_at_ms + PROOF_TTL_MS;
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: &self.actor.device,
            principal_id: &self.actor.principal,
            destination_env_id: environment_id,
            method: canon::SYNC_EVENTS_METHOD,
            request_sha256: &request_sha256,
            subscription_id: Some(&request.interest_id),
            interest_scope_digest: &interest,
            channel_binding_hash: &binding,
            read_nonce: &nonce,
            issued_at_ms,
            expires_at_ms,
        });
        v1::DeviceReadProof {
            device_id: self.actor.device.clone(),
            principal_id: self.actor.principal.clone(),
            destination_env_id: environment_id.to_owned(),
            subscription_id: Some(request.interest_id.clone()),
            interest_scope_digest: interest.to_vec(),
            channel_binding_hash: binding.to_vec(),
            read_nonce: nonce.to_vec(),
            issued_at: canon::timestamp_from_ms(issued_at_ms).ok(),
            expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
            device_ed25519_sig: canon::sign(key, &message).to_vec(),
            method: canon::SYNC_EVENTS_METHOD.into(),
            request_sha256: request_sha256.to_vec(),
        }
    }
}

/// Ids an interest got as rows, and ids it got as deletions.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Seen {
    pub(super) rows: BTreeSet<String>,
    pub(super) deleted: BTreeSet<String>,
}

pub(super) struct Subscription {
    _inbound: mpsc::Sender<Result<v1::ClientFrame, Status>>,
    frames: Outbound,
}

impl Subscription {
    /// Journal events delivered until the interest has caught up with `head`.
    pub(super) async fn until(&mut self, head: u64) -> Seen {
        within("the stream", async {
            let mut seen = Seen::default();
            loop {
                let frame = self.frames.next().await.expect("open stream");
                match frame.expect("admitted").frame {
                    Some(Frame::Delta(delta)) => match delta.event.and_then(|event| event.change) {
                        Some(Change::Activity(row)) => {
                            seen.rows.insert(row.key());
                        }
                        Some(Change::Deleted(gone)) if gone.kind == v1::ActivityEvent::KIND => {
                            seen.deleted.insert(gone.id);
                        }
                        other => panic!("no journal event: {other:?}"),
                    },
                    Some(Frame::CaughtUp(at)) if at.cursor >= head => return seen,
                    Some(Frame::CaughtUp(_) | Frame::Ready(_)) => {}
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        })
        .await
    }
}
