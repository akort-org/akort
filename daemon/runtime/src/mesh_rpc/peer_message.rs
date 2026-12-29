//! `DeliverPeerMessage`: the inbox command, then the effects of its payload.

use std::sync::Arc;

use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::identity::Actor;
use crate::mesh::ConnCtx;
use crate::mesh::peer_router::settle_delivered;
use crate::v1;

/// Receiver: the deduped inbox row commits pending; effects run until it is marked completed, so a crash heals on retry.
pub async fn receive_peer_message(
    daemon: &Arc<AkortDaemon>,
    actor: &Actor,
    ctx: &ConnCtx,
    request: v1::DeliverPeerMessageRequest,
) -> Result<v1::Receipt, Status> {
    let receipt = daemon.submit_from(actor, ctx, request.clone()).await?;
    settle_delivered(daemon, &request, receipt).await
}
