//! The origin and joiner sides of a pairing, for every crate that tests one.

use chrono::{TimeZone, Utc};

use super::*;
use crate::Locality;
use crate::identity::PeerTransport;
use crate::test_host::{CoreConfig, TestHost};
use crate::test_support::TempDir;
use akort_daemon_kernel::clock::ManualClock;

pub const ENV: &str = "env-origin";

pub struct Origin {
    pub daemon: Arc<DaemonCore>,
    pub clock: Arc<ManualClock>,
    pub _dir: TempDir,
}

pub fn origin_on(host: &TestHost, label: &str) -> Origin {
    let dir = TempDir::new(&format!("pair-{label}"));
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap(),
    ));
    let daemon = host.open(
        CoreConfig::new(&dir.0)
            .with_environment(ENV, ENV)
            .with_clock(clock.clone()),
    );
    Origin {
        daemon,
        clock,
        _dir: dir,
    }
}

pub fn tls(exporter: u8) -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::Tls,
        binding: ChannelBinding::TlsExporter([exporter; 32]),
        mesh_peer: None,
        device_static: None,
    }
}

pub fn served(daemon: &DaemonCore) -> [u8; 32] {
    daemon
        .mesh()
        .host_keys()
        .expect("keys")
        .tls_leaf
        .spki_sha256
}

pub async fn offer(daemon: &Arc<DaemonCore>, kind: JoinerKind) -> v1::CreatePairingOfferResponse {
    create_offer(
        daemon,
        &Actor::owner(),
        &ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
        v1::CreatePairingOfferRequest {
            joiner_kind: Some(joiner_kind_proto(kind)),
            ..Default::default()
        },
    )
    .await
    .expect("create offer")
}

#[derive(Clone, Copy)]
pub enum Code<'a> {
    Qr(&'a [u8]),
    Typed(&'a str),
}

/// The joiner side of S2, rebuilding the AAD from what it observed itself.
pub struct Joiner {
    pub kind: JoinerKind,
    pub observed_spki: [u8; 32],
    pub path_binding: [u8; 32],
}

pub struct Pending {
    pub keys: Result<PakeKeys, PakeError>,
    pub finish: v1::PairFinishRequest,
}

impl Joiner {
    pub fn over(ctx: &ConnCtx, observed_spki: [u8; 32], kind: JoinerKind) -> Self {
        Self {
            kind,
            observed_spki,
            path_binding: *ctx.binding.hash().expect("bound"),
        }
    }

    pub async fn start(
        &self,
        daemon: &Arc<DaemonCore>,
        ctx: &ConnCtx,
        offer_id: &str,
        code: Code<'_>,
        join: &v1::PairingJoin,
    ) -> Result<Pending, Status> {
        use v1::pair_start_request::Offer as Sel;
        let (secret, salt, selector) = match code {
            Code::Qr(secret) => (
                secret.to_vec(),
                pake::pake_salt_qr(offer_id),
                Sel::OfferId(offer_id.to_owned()),
            ),
            Code::Typed(typed) => {
                let parsed = pake::parse_typed_code(typed).expect("typed code");
                (
                    parsed.secret.to_vec(),
                    pake::pake_salt_typed(&parsed.locator),
                    Sel::Locator(typed[..pake::LOCATOR_CHARS].to_ascii_lowercase()),
                )
            }
        };
        let w = pake::password_scalar(&secret, &salt).expect("w");
        let (spake, p_a) = Spake2::start(Role::Joiner, &w).expect("pA");
        let started = pair_start(
            daemon,
            ctx,
            v1::PairStartRequest {
                offer: Some(selector),
                p_a,
            },
        )
        .await?;
        let context = started.context.expect("context");
        let aad = pair_aad(&context, &self.observed_spki, &self.path_binding).expect("aad");
        let keys = spake
            .finish(
                &pake::identity_a(self.kind),
                &pake::identity_b(&context.origin_env_id),
                &started.p_b,
                &aad,
            )
            .and_then(|keys| keys.verify_peer_confirmation(&started.c_b).map(|()| keys));
        let finish = match &keys {
            Ok(keys) => v1::PairFinishRequest {
                offer_id: context.offer_id.clone(),
                attempt_id: started.attempt_id,
                c_a: keys.confirm_mine.to_vec(),
                join_ciphertext: keys
                    .take_sealer()
                    .and_then(|sealer| sealer.seal(&join.encode_to_vec()))
                    .map(|sealed| sealed.into_bytes())
                    .expect("seal"),
            },
            Err(_) => v1::PairFinishRequest {
                offer_id: context.offer_id.clone(),
                attempt_id: started.attempt_id,
                c_a: vec![0; 32],
                join_ciphertext: vec![0; 48],
            },
        };
        Ok(Pending { keys, finish })
    }
}

pub fn device_join(device_id: &str, seed: u8) -> v1::PairingJoin {
    v1::PairingJoin {
        joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
        device: Some(v1::DeviceIdentity {
            device_id: device_id.into(),
            label: "Phone".into(),
            platform_key: "ios".into(),
            ..Default::default()
        }),
        ed25519_pub: SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes()
            .to_vec(),
        noise_x25519_pub: vec![seed.wrapping_add(1); 32],
        ..Default::default()
    }
}

pub fn open_result(keys: &PakeKeys, response: &v1::PairFinishResponse) -> v1::PairingResult {
    let plain = keys
        .open_from_peer(&response.result_ciphertext)
        .expect("open result");
    v1::PairingResult::decode(plain.as_slice()).expect("decode result")
}

pub async fn scalar(daemon: &Arc<DaemonCore>, sql: &'static str) -> i64 {
    daemon
        .host(move |tx| {
            tx.sql()
                .query_row(sql, [], |row| row.get(0))
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("query")
}

pub fn key32(bytes: &[u8]) -> Result<[u8; 32], Status> {
    super::key32(bytes)
}
