//! Mesh RPC entry points, each gated by `policy::check` in `server.rs` before the lane handler runs.

use std::pin::Pin;
use std::sync::Arc;

use akort_proto::v1::peer_mesh_service_server::PeerMeshService;
use tokio_stream::Stream;
use tonic::{Request, Response, Status, Streaming};

use super::ConnCtx;
use super::policy::{Rpc, Verdict};
use crate::daemon::{Actor, AkortDaemon};
use crate::server::AkortService;
use crate::storage::{Accepted, Decision, Tx};
use crate::v1;

pub async fn create_pairing_offer(
    daemon: &Arc<AkortDaemon>,
    actor: &Actor,
    ctx: &ConnCtx,
    request: v1::CreatePairingOfferRequest,
) -> Result<v1::CreatePairingOfferResponse, Status> {
    super::pairing::create_offer(daemon, actor, ctx, request).await
}

pub async fn pair_start(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::PairStartRequest,
) -> Result<v1::PairStartResponse, Status> {
    super::pairing::pair_start(daemon, ctx, request).await
}

pub async fn pair_finish(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::PairFinishRequest,
) -> Result<v1::PairFinishResponse, Status> {
    super::pairing::pair_finish(daemon, ctx, request).await
}

pub async fn get_host_pins(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::GetHostPinsRequest,
) -> Result<v1::GetHostPinsResponse, Status> {
    super::pairing::get_host_pins(daemon, ctx, request).await
}

pub async fn issue_read_challenge(
    daemon: &Arc<AkortDaemon>,
    actor: &Actor,
    ctx: &ConnCtx,
    _verdict: Verdict,
    request: v1::IssueReadChallengeRequest,
) -> Result<v1::IssueReadChallengeResponse, Status> {
    super::peer_router::issue_read_challenge(daemon, actor, ctx, request).await
}

/// Inbox first, then payload effects; the receipt reaches the sender only after they apply.
pub async fn deliver_peer_message(
    daemon: &Arc<AkortDaemon>,
    actor: &Actor,
    ctx: &ConnCtx,
    request: v1::DeliverPeerMessageRequest,
) -> Result<v1::Receipt, Status> {
    super::peer_router::receive_peer_message(daemon, actor, ctx, request).await
}

/// The `DispatchBranchRequest` ledger route: readiness, cap, worktree, both S8 guards and the `staging`
/// row; the origin dispatcher drives it from there.
pub(crate) fn dispatch_branch(tx: &mut Tx, request: &v1::DispatchBranchRequest) -> Decision {
    let begun = super::dispatch::route_dispatch_branch(tx, request)?;
    let result = v1::Ref {
        kind: "remote_dispatches".into(),
        id: begun.dispatch_id,
        revision: begun.fence,
        environment_id: tx.env.to_owned(),
    };
    Ok(Accepted::completed(begun.fence, Some(result)))
}

type LogStream = Pin<Box<dyn Stream<Item = Result<v1::LogChunk, Status>> + Send + 'static>>;

macro_rules! peer_mesh_service {
    (
        stubs { $($method:ident($req:ty) -> $resp:ty => $rpc:ident;)* }
        handled { $($hmethod:ident($hreq:ty) -> $hresp:ty => $hrpc:ident, $handler:path;)* }
    ) => {
        #[tonic::async_trait]
        impl PeerMeshService for AkortService {
            type StreamRemoteCommandLogsStream = LogStream;
            $(
                async fn $method(&self, request: Request<$req>) -> Result<Response<$resp>, Status> {
                    self.authorize(&request, Rpc::$rpc).await?;
                    Err(pending(stringify!($rpc)))
                }
            )*
            $(
                async fn $hmethod(&self, request: Request<$hreq>) -> Result<Response<$hresp>, Status> {
                    self.authorize(&request, Rpc::$hrpc).await?;
                    $handler(self.daemon(), request).await.map(Response::new)
                }
            )*
        }
    };
}

/// Track B dispatch RPCs; every S3 peer condition is re-proved inside the writer by the callee.
mod dispatch_rpc {
    use std::sync::Arc;

    use tonic::{Request, Status, Streaming};

    use crate::daemon::AkortDaemon;
    use crate::mesh::{bundle, conn_ctx, dispatch, peer_lane};
    use crate::v1;

    pub(super) async fn negotiate(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::NegotiateBundleRefsRequest>,
    ) -> Result<v1::NegotiateBundleRefsResponse, Status> {
        let ctx = conn_ctx(&request);
        Ok(bundle::negotiate_bundle_refs(daemon, &ctx, request.into_inner()).await?)
    }

    pub(super) async fn stream_git_bundle(
        daemon: &Arc<AkortDaemon>,
        request: Request<Streaming<v1::BundleChunk>>,
    ) -> Result<v1::BundleReceipt, Status> {
        let ctx = conn_ctx(&request);
        bundle::stream_git_bundle(daemon, &ctx, request.into_inner()).await
    }

    /// Origin → peer (a mesh caller) cancels that peer's lane; a local owner cancels its own dispatch.
    pub(super) async fn cancel(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::CancelDispatchRequest>,
    ) -> Result<v1::Receipt, Status> {
        if conn_ctx(&request).mesh_peer.is_some() {
            return peer_lane::cancel_dispatch_rpc(daemon, request).await;
        }
        Ok(dispatch::cancel_dispatch(daemon, request.into_inner()).await?)
    }

    pub(super) async fn force_fence(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::ForceFenceDispatchRequest>,
    ) -> Result<v1::Receipt, Status> {
        let ctx = conn_ctx(&request);
        Ok(dispatch::force_fence_dispatch(daemon, &ctx, request.into_inner()).await?)
    }
}

/// C2/C3 credential RPCs; the S3 peer conditions are re-proved inside the writer.
mod credential_rpc {
    use std::sync::Arc;

    use tonic::{Request, Status};

    use crate::daemon::AkortDaemon;
    use crate::mesh::{credentials, refresh};
    use crate::server::conn_ctx;
    use crate::v1;

    pub(super) async fn push_lease(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::PushCredentialLeaseRequest>,
    ) -> Result<v1::Receipt, Status> {
        let ctx = conn_ctx(&request);
        Ok(credentials::push_credential_lease(daemon, &ctx, request.into_inner()).await?)
    }

    pub(super) async fn request_access_token(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::RequestAccessTokenRequest>,
    ) -> Result<v1::RequestAccessTokenResponse, Status> {
        let ctx = conn_ctx(&request);
        Ok(credentials::request_access_token(daemon, &ctx, request.into_inner()).await?)
    }

    pub(super) async fn revoke_lease(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::RevokeTokenLeaseRequest>,
    ) -> Result<v1::Receipt, Status> {
        let ctx = conn_ctx(&request);
        Ok(credentials::revoke_token_lease(daemon, &ctx, request.into_inner()).await?)
    }

    pub(super) async fn set_share(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::SetCredentialShareRequest>,
    ) -> Result<v1::Receipt, Status> {
        let ctx = conn_ctx(&request);
        Ok(credentials::set_credential_share(daemon, &ctx, request.into_inner()).await?)
    }

    pub(super) async fn transfer_owner(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::TransferCredentialOwnerRequest>,
    ) -> Result<v1::Receipt, Status> {
        Ok(refresh::transfer_credential_owner(daemon, request.into_inner()).await?)
    }

    pub(super) async fn activate_owner(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::ActivateCredentialOwnerRequest>,
    ) -> Result<v1::Receipt, Status> {
        let ctx = conn_ctx(&request);
        Ok(refresh::activate_credential_owner(daemon, &ctx, request.into_inner()).await?)
    }

    pub(super) async fn list_grants(
        daemon: &Arc<AkortDaemon>,
        request: Request<v1::ListCredentialGrantsRequest>,
    ) -> Result<v1::ListCredentialGrantsResponse, Status> {
        let ctx = conn_ctx(&request);
        Ok(credentials::list_credential_grants(daemon, &ctx, request.into_inner()).await?)
    }
}

peer_mesh_service! {
    stubs {
    }
    handled {
        run_remote_command(v1::RunRemoteCommandRequest) -> v1::Receipt => RunRemoteCommand, super::remote_command::run_remote_command;
        stream_remote_command_logs(v1::RemoteCommandLogRequest) -> LogStream => StreamRemoteCommandLogs, super::remote_command::stream_remote_command_logs;
        negotiate_bundle_refs(v1::NegotiateBundleRefsRequest) -> v1::NegotiateBundleRefsResponse => NegotiateBundleRefs, dispatch_rpc::negotiate;
        stream_git_bundle(Streaming<v1::BundleChunk>) -> v1::BundleReceipt => StreamGitBundle, dispatch_rpc::stream_git_bundle;
        return_lane_bundle(Streaming<v1::BundleChunk>) -> v1::BundleReceipt => ReturnLaneBundle, super::dispatch::return_lane_bundle_rpc;
        cancel_dispatch(v1::CancelDispatchRequest) -> v1::Receipt => CancelDispatch, dispatch_rpc::cancel;
        force_fence_dispatch(v1::ForceFenceDispatchRequest) -> v1::Receipt => ForceFenceDispatch, dispatch_rpc::force_fence;
        start_remote_lane(v1::StartRemoteLaneRequest) -> v1::Receipt => StartRemoteLane, super::peer_lane::start_remote_lane_rpc;
        renew_dispatch_lease(v1::RenewDispatchLeaseRequest) -> v1::Receipt => RenewDispatchLease, super::peer_lane::renew_dispatch_lease_rpc;
        forward_signed_command(v1::ForwardedCommandEnvelope) -> v1::Receipt => ForwardSignedCommand, super::forward::forward_signed_command;
        forward_signed_read(v1::ForwardSignedReadRequest) -> v1::ForwardSignedReadResponse => ForwardSignedRead, super::peer_router::forward_signed_read;
        push_credential_lease(v1::PushCredentialLeaseRequest) -> v1::Receipt => PushCredentialLease, credential_rpc::push_lease;
        request_access_token(v1::RequestAccessTokenRequest) -> v1::RequestAccessTokenResponse => RequestAccessToken, credential_rpc::request_access_token;
        revoke_token_lease(v1::RevokeTokenLeaseRequest) -> v1::Receipt => RevokeTokenLease, credential_rpc::revoke_lease;
        set_credential_share(v1::SetCredentialShareRequest) -> v1::Receipt => SetCredentialShare, credential_rpc::set_share;
        transfer_credential_owner(v1::TransferCredentialOwnerRequest) -> v1::Receipt => TransferCredentialOwner, credential_rpc::transfer_owner;
        activate_credential_owner(v1::ActivateCredentialOwnerRequest) -> v1::Receipt => ActivateCredentialOwner, credential_rpc::activate_owner;
        list_credential_grants(v1::ListCredentialGrantsRequest) -> v1::ListCredentialGrantsResponse => ListCredentialGrants, credential_rpc::list_grants;
    }
}
