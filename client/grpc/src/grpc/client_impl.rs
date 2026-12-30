//! `AkortClient` trait implementation generated from the RPC tables.

use std::sync::Arc;

use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use super::transcript_guard::{
    GuardedBrowserClient, GuardedTranscriptClient, guarded_sync_events,
};
use super::{
    ChallengeIssuer, DEFAULT_MAX_ARTIFACT_CHUNK_BYTES, DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
    GrpcTransport, attach_auth, pairing_only_refusal, prove_outbound,
};
use crate::client::{
    AkortClient, ArtifactStream, Inbound, PairingInput, RemoteRoute, Rpc,
    for_each_extended_unary_rpc, for_each_unary_rpc,
};
use crate::mesh::{MeshLink, status_error};
use crate::v1;

/// Picks the generated stub, or the guarded one for RPCs whose responses carry attachments.
macro_rules! unary_stub {
    (list_transcript, $module:ident :: $client:ident, $channel:expr) => {
        GuardedTranscriptClient($channel)
    };
    (invoke_browser_tool, $module:ident :: $client:ident, $channel:expr) => {
        GuardedBrowserClient($channel)
    };
    ($method:ident, $module:ident :: $client:ident, $channel:expr) => {
        akort_rpc::v1::$module::$client::new($channel)
    };
}

/// The extended RPCs' stub; `upload_artifact` raises the encode cap to the daemon's 16 MiB plus framing headroom.
macro_rules! extended_stub {
    (upload_artifact, $module:ident :: $client:ident, $channel:expr) => {
        akort_rpc::v1::$module::$client::new($channel).max_encoding_message_size(
            crate::client::MAX_UPLOAD_ARTIFACT_BYTES + UPLOAD_FRAMING_HEADROOM_BYTES,
        )
    };
    ($method:ident, $module:ident :: $client:ident, $channel:expr) => {
        akort_rpc::v1::$module::$client::new($channel)
    };
}

/// Room for the request's non-payload fields and gRPC framing above the 16 MiB data cap.
const UPLOAD_FRAMING_HEADROOM_BYTES: usize = 64 * 1024;

/// One generated unary call: refused when pairing-only, authenticated, and resent once after a token reload.
macro_rules! grpc_unary_call {
    ($stub:ident, $auth:ident, $refused:ident, $rpc:ident, $request:ident) => {
        Box::pin(async move {
            if $refused {
                return Err(pairing_only_refusal());
            }
            // The only automatic resend: once, for a generated unary RPC the server refused as
            // `Unauthenticated` before executing, after the token reloaded. Commands carry the same
            // `client_request_id`, so the receipt ledger makes it idempotent; streams and the
            // nonce-consuming RPCs (challenges, pairing, forwarding) never come through here.
            let retry_payload = $auth
                .as_ref()
                .filter(|a| a.token_path().is_some())
                .map(|_| $request.clone());
            let (req, sent_gen) = attach_auth($auth.as_ref(), $request)?;
            match $stub.$rpc(req).await {
                Ok(response) => Ok(response.into_inner()),
                Err(status)
                    if status.code() == tonic::Code::Unauthenticated && retry_payload.is_some() =>
                {
                    let auth_ref = $auth.as_ref().expect("retry_payload implies auth");
                    let reloaded = auth_ref.reload_from_disk().unwrap_or(false);
                    if reloaded || auth_ref.generation() != sent_gen {
                        let payload = retry_payload.expect("checked is_some");
                        let (retry_req, _) = attach_auth(Some(auth_ref), payload)?;
                        $stub
                            .$rpc(retry_req)
                            .await
                            .map(tonic::Response::into_inner)
                            .map_err(status_error)
                    } else {
                        Err(status_error(status))
                    }
                }
                Err(status) => Err(status_error(status)),
            }
        })
    };
}

macro_rules! impl_grpc_extended_methods {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                let mut stub = extended_stub!($method, $module::$client, self.channel.clone());
                let auth = self.auth.clone();
                let refused = self.pairing_only;
                grpc_unary_call!(stub, auth, refused, $rpc, request)
            }
        )*)*
    };
}

macro_rules! impl_grpc_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for GrpcTransport {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let mut stub = unary_stub!($method, $module::$client, self.channel.clone());
                    let auth = self.auth.clone();
                    let refused = self.pairing_only;
                    grpc_unary_call!(stub, auth, refused, $method, request)
                }
            )*)*

            for_each_extended_unary_rpc!(impl_grpc_extended_methods);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let channel = self.channel.clone();
                let auth = self.auth.clone();
                let refused = self.pairing_only;
                let stream_generation = self.mesh.as_ref().and_then(MeshLink::current).map(|(g, _)| g);
                let proving = self.device.clone().map(|signer| {
                    let issuer = self.clone();
                    let issue: ChallengeIssuer =
                        Arc::new(move |request| issuer.issue_read_challenge_rpc(request));
                    (signer, self.mesh.clone(), issue)
                });
                Box::pin(async move {
                    if refused {
                        return Err(pairing_only_refusal());
                    }
                    if let Some(auth_ref) = auth.as_ref() {
                        let _ = auth_ref.reload_from_disk();
                    }
                    let (outbound, proof_errors) = match proving {
                        Some((signer, link, issue)) => {
                            let (outbound, errors) =
                                prove_outbound(signer, link, stream_generation, issue, outbound);
                            (outbound, Some(errors))
                        }
                        None => (outbound, None),
                    };
                    let (request, _) = attach_auth(auth.as_ref(), outbound)?;
                    let inbound = guarded_sync_events(channel, request)
                        .await
                        .map_err(status_error)?
                        .into_inner()
                        .map(|frame| frame.map_err(status_error));
                    Ok(match proof_errors {
                        Some(errors) => Box::pin(inbound.merge(errors)) as Inbound,
                        None => Box::pin(inbound) as Inbound,
                    })
                })
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.fetch_artifact_with_limits(
                    request,
                    DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                    DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
                )
            }

            fn create_pairing_offer(
                &self,
                request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                self.create_pairing_offer_rpc(request)
            }

            fn pair_with_offer(&self, offer: PairingInput) -> Rpc<v1::PairingResult> {
                self.pair_with_offer_rpc(offer)
            }

            fn get_host_pins(&self, request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                self.get_host_pins_rpc(request)
            }

            fn forward_signed_command(&self, envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                self.forward_signed_command_rpc(envelope)
            }

            fn issue_read_challenge(
                &self,
                request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                self.issue_read_challenge_rpc(request)
            }

            fn set_remote_route(&self, route: RemoteRoute) -> Rpc<()> {
                self.set_remote_route_rpc(route)
            }

            fn shutdown(&self) {
                if let Some(link) = &self.mesh {
                    link.close();
                }
            }
        }
    };
}
for_each_unary_rpc!(impl_grpc_client);
