//! `ForwardSignedRead`: picks the hop, authenticates it, and runs the read on the destination.

use std::sync::Arc;

use tonic::Status;

use super::forward::caller;
use crate::daemon::AkortDaemon;
use crate::identity::Actor;
use crate::mesh::conn_ctx;
use crate::mesh::peer_router::{destination_read, gateway_read};
use crate::v1;

/// `ForwardSignedRead`: a live pinned peer is the relaying gateway (destination hop); anyone else is ingress.
pub async fn forward_signed_read(
    daemon: &Arc<AkortDaemon>,
    request: tonic::Request<v1::ForwardSignedReadRequest>,
) -> Result<v1::ForwardSignedReadResponse, Status> {
    let ctx = conn_ctx(&request);
    if let Some(peer) = ctx
        .mesh_peer
        .as_ref()
        .filter(|peer| daemon.mesh().is_live_peer(peer))
    {
        let relay = Actor::device(peer.device_id(), peer.device_id());
        let get_receipt =
            |actor: Actor, query| async move { daemon.get_receipt(&actor, query).await };
        return destination_read(daemon, &ctx, &relay, request.into_inner(), get_receipt).await;
    }
    let actor = caller(daemon, &request, &ctx).await?;
    gateway_read(daemon, &ctx, &actor, request.into_inner()).await
}
