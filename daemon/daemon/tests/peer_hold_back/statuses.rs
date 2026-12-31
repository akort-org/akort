//! The exact status of every refused call: as the Owner, as a phone, and not signed in.

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_runtime::server::{ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER};
use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;
use akort_rpc::v1::peer_mesh_service_client::PeerMeshServiceClient;
use tonic::transport::Channel;
use tonic::{Code, Status};

use super::*;

const RECEIPTS: &str = "SELECT COUNT(*) FROM receipts";

/// The credential headers of one caller.
#[derive(Clone)]
struct Headers(Vec<(&'static str, String)>);

impl tonic::service::Interceptor for Headers {
    fn call(&mut self, mut request: tonic::Request<()>) -> Result<tonic::Request<()>, Status> {
        for (name, value) in &self.0 {
            let value = value.parse().expect("header value");
            request.metadata_mut().insert(*name, value);
        }
        Ok(request)
    }
}

struct Host {
    daemon: Arc<AkortDaemon>,
    channel: Channel,
    _dir: TestDir,
}

impl Host {
    async fn open() -> Self {
        let dir = TestDir::new("hold-back-status");
        let daemon = AkortDaemon::open(config(&dir, PeerDaemons::HeldBack).with_atlas_seed())
            .expect("open daemon");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon.clone(),
            std::future::pending(),
        ));
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        Self {
            daemon,
            channel,
            _dir: dir,
        }
    }

    fn owner(&self) -> Headers {
        Headers(vec![
            (ACTOR_HEADER, "owner".into()),
            (DEVICE_HEADER, "desktop-local".into()),
            (
                CREDENTIAL_HEADER,
                self.daemon.owner_session_token().to_string(),
            ),
        ])
    }

    fn phone() -> Headers {
        Headers(vec![
            (DEVICE_HEADER, ids::DEVICE_PHONE.into()),
            (CREDENTIAL_HEADER, ids::DEVICE_PHONE_CREDENTIAL.into()),
        ])
    }

    fn receipts(&self) -> i64 {
        common::count(&self.daemon, RECEIPTS)
    }

    async fn offer(
        &self,
        caller: Headers,
        joiner: v1::PairingJoinerKind,
    ) -> Result<v1::CreatePairingOfferResponse, Status> {
        let mut client = EnvironmentServiceClient::with_interceptor(self.channel.clone(), caller);
        let request = v1::CreatePairingOfferRequest {
            joiner_kind: Some(joiner as i32),
            ..Default::default()
        };
        within("CreatePairingOffer", client.create_pairing_offer(request))
            .await
            .map(tonic::Response::into_inner)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

macro_rules! refusals {
    ($caller:expr, $channel:expr; $($client:ident { $($method:ident($request:expr);)* })*) => {{
        let mut refused: Vec<(&'static str, Status)> = Vec::new();
        $(
            let mut client = $client::with_interceptor($channel.clone(), $caller.clone());
            $(
                let answer = within(stringify!($method), client.$method($request)).await;
                refused.push((
                    stringify!($method),
                    answer.map(drop).expect_err(stringify!($method)),
                ));
            )*
        )*
        refused
    }};
}

/// The 18 `PeerMeshService` RPCs, `DeliverPeerMessage`, and the peer commands `EnvironmentService` serves.
async fn call_every_peer_rpc(host: &Host, caller: Headers) -> Vec<(&'static str, Status)> {
    refusals! { caller, host.channel;
        PeerMeshServiceClient {
            negotiate_bundle_refs(v1::NegotiateBundleRefsRequest::default());
            run_remote_command(v1::RunRemoteCommandRequest::default());
            cancel_dispatch(v1::CancelDispatchRequest::default());
            force_fence_dispatch(v1::ForceFenceDispatchRequest::default());
            push_credential_lease(v1::PushCredentialLeaseRequest::default());
            request_access_token(v1::RequestAccessTokenRequest::default());
            revoke_token_lease(v1::RevokeTokenLeaseRequest::default());
            set_credential_share(v1::SetCredentialShareRequest::default());
            transfer_credential_owner(v1::TransferCredentialOwnerRequest::default());
            activate_credential_owner(v1::ActivateCredentialOwnerRequest::default());
            list_credential_grants(v1::ListCredentialGrantsRequest::default());
            forward_signed_command(v1::ForwardedCommandEnvelope::default());
            forward_signed_read(v1::ForwardSignedReadRequest::default());
            stream_git_bundle(tokio_stream::empty::<v1::BundleChunk>());
            return_lane_bundle(tokio_stream::empty::<v1::BundleChunk>());
            stream_remote_command_logs(v1::RemoteCommandLogRequest::default());
            start_remote_lane(v1::StartRemoteLaneRequest::default());
            renew_dispatch_lease(v1::RenewDispatchLeaseRequest::default());
        }
        EnvironmentServiceClient {
            deliver_peer_message(v1::DeliverPeerMessageRequest::default());
            link_environment(v1::LinkEnvironmentRequest::default());
            dispatch_branch(v1::DispatchBranchRequest::default());
            handoff_mission(v1::HandoffMissionRequest::default());
            prepare_transfer(v1::PrepareTransferRequest::default());
        }
    }
}

fn assert_held_back(status: &Status, what: &str) {
    assert_eq!(status.code(), Code::FailedPrecondition, "{what}: {status}");
    assert_eq!(status.message(), PEER_DAEMONS_HELD_BACK, "{what}");
}

#[tokio::test]
async fn every_peer_rpc_answers_the_fixed_text_to_whoever_is_signed_in() {
    let host = Host::open().await;
    let before = host.receipts();
    for (who, caller) in [("owner", host.owner()), ("phone", Host::phone())] {
        let refused = call_every_peer_rpc(&host, caller).await;
        assert_eq!(refused.len(), 23);
        for (rpc, status) in &refused {
            assert_held_back(status, &format!("{who} {rpc}"));
        }
    }
    let refused = call_every_peer_rpc(&host, Headers(Vec::new())).await;
    assert_eq!(refused.len(), 23);
    for (rpc, status) in &refused {
        assert_eq!(status.code(), Code::Unauthenticated, "{rpc}: {status}");
    }
    assert_eq!(host.receipts(), before, "a refusal leaves no receipt");
}

#[tokio::test]
async fn an_in_process_peer_command_is_refused_before_it_leaves_a_receipt() {
    let host = Host::open().await;
    let before = host.receipts();
    macro_rules! submit_each {
        ($($command:ident)*) => {$(
            for actor in [
                Actor::owner(),
                Actor::device("principal-owner", ids::DEVICE_PHONE),
            ] {
                let submitted = host.daemon.submit(&actor, v1::$command::default());
                let status = within(stringify!($command), submitted)
                    .await
                    .expect_err(stringify!($command));
                assert_held_back(&status, stringify!($command));
            }
            let nobody = Actor::device("owner", "");
            let submitted = host.daemon.submit(&nobody, v1::$command::default());
            let status = within(stringify!($command), submitted)
                .await
                .expect_err(stringify!($command));
            assert_eq!(status.code(), Code::Unauthenticated, "{status}");
        )*};
    }
    submit_each! {
        LinkEnvironmentRequest DispatchBranchRequest RunRemoteCommandRequest
        HandoffMissionRequest PrepareTransferRequest DeliverPeerMessageRequest
    }
    assert_eq!(host.receipts(), before, "a refusal leaves no receipt");
}

#[tokio::test]
async fn only_the_owner_offers_pairing_and_only_to_phones() {
    let host = Host::open().await;
    let nobody = || Headers(Vec::new());
    let (phone, computer) = (v1::PairingJoinerKind::Device, v1::PairingJoinerKind::Daemon);
    let refused = host.offer(host.owner(), computer).await;
    assert_held_back(&refused.expect_err("a computer"), "owner");
    host.offer(host.owner(), phone)
        .await
        .expect("the Owner offers pairing to a phone");
    for joiner in [phone, computer] {
        let refused = host.offer(Host::phone(), joiner).await;
        let status = refused.expect_err("a phone offers no pairing");
        assert_eq!(
            status.code(),
            Code::PermissionDenied,
            "{joiner:?}: {status}"
        );
        let refused = host.offer(nobody(), joiner).await;
        let status = refused.expect_err("nobody is signed in");
        assert_eq!(status.code(), Code::Unauthenticated, "{joiner:?}: {status}");
    }
}

#[tokio::test]
async fn the_owner_can_still_unlink_a_computer() {
    let host = Host::open().await;
    let mut client = EnvironmentServiceClient::with_interceptor(host.channel.clone(), host.owner());
    let request = v1::UnlinkEnvironmentRequest {
        meta: common::meta(common::local(), 0),
    };
    let before = host.receipts();
    within("UnlinkEnvironment", client.unlink_environment(request))
        .await
        .expect("the command is decided, not refused");
    assert_eq!(host.receipts(), before + 1);
}
