//! Relay half of S2 pairing: the Mode 2 joiner over a coordination tunnel, and the origin's refusals.

use std::sync::Arc;

use akort_mesh::mode2::{self, ErrorCode, PairingFrame};
use prost::Message;

use crate::client::PairingInput;
use crate::identity::{DeviceSigner, MeshError};
use crate::mesh::{Mode2Pairing, PairingTunnel, fetch_rendezvous};
use crate::pairing::{
    Awaiting, FinishSender, Joiner, Mode2Target, PairingPath, PendingPair, RelaySessionEnd,
};
use crate::{ClientError, PairingFailure, v1};

fn bad(message: &str) -> ClientError {
    ClientError::InvalidArgument(message.to_owned())
}

/// The daemon's `PairStart`/`PairFinish` statuses: `not_found` for any missing, expired or spent offer,
/// `permission_denied` for a failed `cA`, and `resource_exhausted` for the attempt budget.
pub(crate) fn pairing_status(status: tonic::Status) -> ClientError {
    let failure = match status.code() {
        tonic::Code::NotFound => PairingFailure::NotFound,
        tonic::Code::PermissionDenied => PairingFailure::WrongCode,
        tonic::Code::ResourceExhausted => PairingFailure::LockedOut,
        tonic::Code::InvalidArgument | tonic::Code::FailedPrecondition => PairingFailure::Invalid,
        _ => return crate::mesh::status_error(status),
    };
    ClientError::Pairing(failure)
}

fn refused(code: ErrorCode) -> ClientError {
    ClientError::Pairing(match code {
        ErrorCode::NotFound => PairingFailure::NotFound,
        ErrorCode::LockedOut => PairingFailure::LockedOut,
        ErrorCode::Expired => PairingFailure::Expired,
        ErrorCode::Invalid => PairingFailure::Invalid,
    })
}

/// The typed failure for an origin's in-band close of a pairing session.
fn closed(reason: mode2::CloseReason) -> ClientError {
    ClientError::Pairing(match reason {
        mode2::CloseReason::NotFound => PairingFailure::NotFound,
        mode2::CloseReason::LockedOut => PairingFailure::LockedOut,
        mode2::CloseReason::Expired => PairingFailure::Expired,
        mode2::CloseReason::Invalid | mode2::CloseReason::Revoked => PairingFailure::Invalid,
    })
}

/// Decodes the origin's next pairing frame, turning an error frame into its uniform refusal.
fn origin_reply(frame: &[u8]) -> Result<PairingFrame<'_>, ClientError> {
    if let Ok(reason) = mode2::decode_close(frame) {
        return Err(closed(reason));
    }
    match mode2::decode_pairing_frame(frame) {
        Ok(PairingFrame::Error(code)) => Err(refused(code)),
        Ok(other) => Ok(other),
        Err(_) => Err(bad("origin sent a malformed pairing frame")),
    }
}

/// S2 Mode 2 joiner, one shot: [`pair_mode2_start`] then [`PendingPair::finish`].
pub(crate) async fn pair_mode2(
    input: &PairingInput,
    signer: &DeviceSigner,
    tls: Option<Arc<rustls::ClientConfig>>,
    now_ms: fn() -> u64,
) -> Result<Mode2Pairing, ClientError> {
    let relay_tls = tls.clone().map(crate::RelayTls);
    let mut pending = pair_mode2_start(input, signer, tls, now_ms).await?;
    let (tunnel_url, origin_node_pub) = pending
        .coord_route()
        .map(|(url, node)| (url.to_owned(), node))
        .unwrap_or_default();
    Ok(Mode2Pairing {
        result: pending.finish().await?,
        tunnel_url,
        origin_node_pub,
        relay_tls,
    })
}

/// S2 Mode 2 joiner up to a verified `cB`: take the rendezvous offer, open a fresh relay session with an
/// ephemeral node key, and run `PairStart`. The session stays open, unsent, inside the [`PendingPair`].
pub(crate) async fn pair_mode2_start(
    input: &PairingInput,
    signer: &DeviceSigner,
    tls: Option<Arc<rustls::ClientConfig>>,
    now_ms: fn() -> u64,
) -> Result<PendingPair, ClientError> {
    let target = Mode2Target::resolve(input)?;
    let url = mode2::rendezvous_url(target.coordination_url(), target.handle())
        .map_err(MeshError::from)?;
    let wrapped = fetch_rendezvous(&url, tls.clone()).await?;
    let offer = target.open_offer(&wrapped)?;
    if offer.expires_at_ms <= now_ms() {
        return Err(ClientError::Pairing(PairingFailure::Expired));
    }
    let origin_node_pub: [u8; 32] = offer
        .origin_node_pub
        .as_slice()
        .try_into()
        .map_err(|_| bad("origin_node_pub must be 32 bytes"))?;
    let tunnel_url = mode2::tunnel_url(target.coordination_url()).map_err(MeshError::from)?;
    let mut session =
        PairingTunnel::open(&tunnel_url, &offer.origin_env_id, &origin_node_pub, tls).await?;
    let started = match start_over_session(&mut session, input, signer, now_ms()).await {
        Ok(started) => started,
        Err(error) => {
            session.abandon(mode2::CloseReason::Invalid).await;
            return Err(error);
        }
    };
    session.ack_processed().await.map_err(ClientError::from)?;
    let session = Arc::new(tokio::sync::Mutex::new(Some(session)));
    let finish_session = session.clone();
    let send: FinishSender = Box::new(move |request| {
        let session = finish_session.clone();
        Box::pin(async move {
            let mut slot = session.lock().await;
            let open = slot
                .as_mut()
                .ok_or_else(|| bad("this pairing session already finished"))?;
            let raw = open
                .exchange(&PairingFrame::FinishRequest(&request.encode_to_vec()))
                .await?;
            // Nothing is acked here: `PendingPair::finish` ends the session once the result authenticated
            // or the origin refused, so a garbled reply stays unacked for a retry.
            match origin_reply(&raw)? {
                PairingFrame::FinishResponse(body) => v1::PairFinishResponse::decode(body)
                    .map_err(|_| bad("malformed PairFinish response")),
                _ => Err(bad("origin answered out of order")),
            }
        })
    });
    let end = RelaySessionEnd(Box::new(move |authenticated| {
        Box::pin(async move {
            if let Some(open) = session.lock().await.take() {
                if authenticated {
                    open.close().await;
                } else {
                    open.abandon(mode2::CloseReason::Invalid).await;
                }
            }
        })
    }));
    Ok(PendingPair::new(started, signer.clone(), send, now_ms)
        .with_relay_session((tunnel_url, origin_node_pub), end))
}

async fn start_over_session(
    session: &mut PairingTunnel,
    input: &PairingInput,
    signer: &DeviceSigner,
    now_ms: u64,
) -> Result<(v1::PairFinishRequest, Awaiting), ClientError> {
    let (joiner, start) = Joiner::start(input)?;
    let raw = session
        .exchange(&PairingFrame::StartRequest(&start.encode_to_vec()))
        .await?;
    let PairingFrame::StartResponse(body) = origin_reply(&raw)? else {
        return Err(bad("origin answered out of order"));
    };
    let started =
        v1::PairStartResponse::decode(body).map_err(|_| bad("malformed PairStart response"))?;
    let path = PairingPath::Mode2 {
        path_binding: session.path_binding(),
    };
    joiner.finish_start(&started, path, signer, now_ms)
}

#[cfg(test)]
mod tests;
