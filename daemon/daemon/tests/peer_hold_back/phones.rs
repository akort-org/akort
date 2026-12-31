//! A phone pairs, reads, sends and is revoked while peers are held back.

use akort_client::identity::DeviceKeys;
use akort_client::mesh::MeshPins;
use akort_client::{
    AkortClient, BackendMode, DeviceSigner, GrpcAuth, GrpcTransport, PairingInput,
    connect_with_auth,
};
use akort_daemon_kernel::identity::PeerTransport;
use akort_daemon_kernel::mesh::ConnCtx;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_runtime::server::AkortService;
use akort_rpc::v1::environment_service_server::EnvironmentService;

use super::*;

#[derive(Debug, Clone, Copy)]
pub(super) enum Code {
    Qr,
    Typed,
}

pub(super) const CODES: [(Code, &str); 2] = [(Code::Qr, "phone-qr"), (Code::Typed, "phone-typed")];

/// The seeded atlas on a daemon that holds peers back.
pub(super) struct Host {
    pub(super) daemon: Arc<AkortDaemon>,
    _dir: TestDir,
}

impl Host {
    pub(super) fn open() -> Self {
        let dir = TestDir::new("hold-back-phone");
        let daemon = AkortDaemon::open(config(&dir, PeerDaemons::HeldBack).with_atlas_seed())
            .expect("open daemon");
        Self { daemon, _dir: dir }
    }

    /// The Owner's offer through the RPC, as the joiner enters it at `address`.
    pub(super) async fn offer(&self, code: Code, address: &str) -> PairingInput {
        let mut request = common::owner_request(
            &self.daemon,
            v1::CreatePairingOfferRequest {
                joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                ..Default::default()
            },
        );
        let local = ConnCtx::from_peer_transport(PeerTransport::UnixSocket);
        request.extensions_mut().insert(local);
        let service = AkortService::new(self.daemon.clone());
        let offer = within("CreatePairingOffer", service.create_pairing_offer(request))
            .await
            .expect("the Owner offers pairing to a phone")
            .into_inner();
        match code {
            Code::Qr => PairingInput::Qr(offer.qr.expect("qr")),
            Code::Typed => PairingInput::TypedCode {
                address: address.to_owned(),
                code: offer.typed_code,
            },
        }
    }

    pub(super) fn signer(device_id: &str) -> DeviceSigner {
        let keys = Arc::new(DeviceKeys::generate().expect("device keys"));
        DeviceSigner::new(keys, device_id, "owner", ids::ENV_LOCAL)
    }

    /// Reads and sends as `phone`, then revokes it and proves it is cut off.
    pub(super) async fn uses_and_loses(&self, phone: &dyn AkortClient, device_id: &str) {
        let list = || {
            phone.list_missions(v1::ListMissionsRequest {
                window: Some(v1::Window {
                    target: Some(common::local()),
                    page: Some(v1::PageRequest {
                        page_size: 10,
                        page_token: String::new(),
                    }),
                    ..Default::default()
                }),
            })
        };
        let read = within("ListMissions", list()).await.expect("a phone reads");
        assert!(!read.rows.is_empty(), "{device_id} sees the missions");

        let mut stage = common::stage_message(common::local(), "from the phone");
        stage.meta.as_mut().expect("meta").device_id = device_id.to_owned();
        let staged = within("StageBatch", phone.stage_batch(stage))
            .await
            .expect("a phone stages");
        common::assert_accepted(&staged);
        let coordinator = common::entity(ids::AGENT_COORDINATOR);
        let mut send = common::queue_send(coordinator, staged.result.expect("staged ref"));
        send.meta.as_mut().expect("meta").device_id = device_id.to_owned();
        let sent = within("Send", phone.send(send))
            .await
            .expect("a phone sends");
        common::assert_accepted(&sent);

        let revoke = v1::RevokeDeviceRequest {
            meta: common::meta(common::local(), 0),
            device_id: device_id.to_owned(),
        };
        let revoked = within("RevokeDevice", self.daemon.submit(&common::owner(), revoke))
            .await
            .expect("the Owner revokes the phone");
        common::assert_accepted(&revoked);
        let cut_off = within("ListMissions after the revocation", list()).await;
        assert!(cut_off.is_err(), "{device_id} still reads after revocation");
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_pairs_over_tls_by_qr_and_by_typed_code() {
    HoldBackLog::install();
    let host = Host::open();
    let authority = serve_tls(&host.daemon).await.to_string();
    for (code, device_id) in CODES {
        let input = host.offer(code, &authority).await;
        let signer = Host::signer(device_id);
        let started = GrpcTransport::pair_start_at(&authority, input, signer.clone());
        let mut pending = within("PairStart", started)
            .await
            .unwrap_or_else(|error| panic!("{code:?} PairStart: {error:?}"));
        let paired = within("PairFinish", pending.finish())
            .await
            .unwrap_or_else(|error| panic!("{code:?} PairFinish: {error:?}"));
        let bearer = paired.bearer.clone().expect("a direct pairing's bearer");
        let mode = BackendMode::GrpcTls {
            authority: authority.clone(),
            pins: Some(MeshPins::from_pairing(&paired).expect("host pins")),
            device: Some(signer),
        };
        let auth = GrpcAuth::new("owner", device_id, bearer);
        let phone = within("connect", connect_with_auth(mode, Some(auth)))
            .await
            .expect("connect over TLS");
        host.uses_and_loses(phone.client.as_ref(), device_id).await;
    }
}
