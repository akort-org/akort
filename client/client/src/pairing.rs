//! Joiner side of S2 SPAKE2 pairing (direct and Mode 2 rendezvous) and the host-pin checks.

use std::sync::Arc;

use akort_mesh::canon::{self, JoinerKind};
use akort_mesh::mode2::{self, ErrorCode, PairingFrame};
use akort_mesh::pake::{self, PakeError, PakeKeys, Role, Spake2};
use prost::Message;
use zeroize::Zeroizing;

use crate::client::PairingInput;
use crate::mesh::{
    ChannelBinding, Mode2Pairing, ObservedConnection, PairingTunnel, fetch_rendezvous,
};
use crate::sync::DeviceSigner;
use crate::{ClientError, PairingFailure, v1};

fn bad(message: &str) -> ClientError {
    ClientError::InvalidArgument(message.to_owned())
}

fn denied(message: &str) -> ClientError {
    ClientError::Unauthorized(message.to_owned())
}

fn pake_error(error: PakeError) -> ClientError {
    match error {
        PakeError::ConfirmationMismatch => ClientError::Pairing(PairingFailure::WrongCode),
        PakeError::Aead | PakeError::IdentityElement => {
            denied(&format!("pairing failed closed: {error}"))
        }
        other => ClientError::InvalidArgument(other.to_string()),
    }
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

impl PairingInput {
    /// A typed code normalised to canonical `LLLLLLLL-SSSSSSSSSS`; malformed input never reaches a dial.
    pub fn typed_code(address: &str, code: &str) -> Result<Self, ClientError> {
        let address = address.trim();
        if address.is_empty() {
            return Err(bad(
                "typed pairing needs a host address or coordination URL",
            ));
        }
        let parsed = pake::parse_typed_code(code).map_err(pake_error)?;
        Ok(Self::TypedCode {
            address: address.to_owned(),
            code: pake::format_typed_code(&parsed).map_err(pake_error)?,
        })
    }
}

fn array32(bytes: &[u8], field: &str) -> Result<[u8; 32], ClientError> {
    bytes
        .try_into()
        .map_err(|_| bad(&format!("{field} must be 32 bytes")))
}

/// What the origin asserts about itself in `PairStartResponse.context`.
#[derive(Debug, PartialEq, Eq)]
struct OriginContext {
    offer_id: String,
    env_id: String,
    ed25519_pub: [u8; 32],
    noise_pub: [u8; 32],
    sealing_pub: [u8; 32],
    direct_spki: [u8; 32],
    audience: String,
    scopes: Vec<String>,
    expires_at_ms: u64,
}

impl OriginContext {
    fn parse(context: &v1::PairingContext) -> Result<Self, ClientError> {
        let device = context
            .joiner_kind
            .is_none_or(|kind| kind == v1::PairingJoinerKind::Device as i32);
        if !device {
            return Err(denied("origin offered a pairing for another joiner kind"));
        }
        Ok(Self {
            offer_id: context.offer_id.clone(),
            env_id: context.origin_env_id.clone(),
            ed25519_pub: array32(&context.origin_ed25519_pub, "origin_ed25519_pub")?,
            noise_pub: array32(&context.origin_noise_x25519_pub, "origin_noise_x25519_pub")?,
            sealing_pub: array32(
                &context.origin_sealing_x25519_pub,
                "origin_sealing_x25519_pub",
            )?,
            direct_spki: array32(&context.origin_direct_spki, "origin_direct_spki")?,
            audience: context.audience.clone(),
            scopes: context.scopes.clone(),
            expires_at_ms: context.expires_at_ms,
        })
    }
}

/// The Mode 2 addressing a QR carries: the relay to ask, the locator whose `handle` and `k_rdv` find and
/// unwrap the offer, and the pins the unwrapped offer must repeat. The QR secret feeds only `w`.
pub(crate) struct QrRendezvous {
    pub coordination_url: String,
    pub origin_node_pub: [u8; 32],
    pub handle: String,
    locator: String,
    offer_id: String,
    env_id: String,
}

/// `None` for a direct-only QR. `coordination_url`, `origin_node_pub` and `locator` travel together
/// (Mode 2 on) or not at all; a QR with only some of them is malformed and refused.
pub(crate) fn qr_rendezvous(qr: &v1::PairingQr) -> Result<Option<QrRendezvous>, ClientError> {
    let (Some(url), Some(node), Some(locator)) = (
        qr.coordination_url.as_ref(),
        qr.origin_node_pub.as_ref(),
        qr.locator.as_ref(),
    ) else {
        let any =
            qr.coordination_url.is_some() || qr.origin_node_pub.is_some() || qr.locator.is_some();
        return if any {
            Err(bad(
                "pairing QR carries only part of its Mode 2 addressing; refusing it",
            ))
        } else {
            Ok(None)
        };
    };
    let canonical = pake::parse_locator(locator).map_err(pake_error)?;
    if url.is_empty() || canonical != *locator {
        return Err(bad("pairing QR carries malformed Mode 2 addressing"));
    }
    Ok(Some(QrRendezvous {
        coordination_url: url.clone(),
        origin_node_pub: array32(node, "origin_node_pub")?,
        handle: canon::rendezvous_handle(locator),
        locator: canonical,
        offer_id: qr.offer_id.clone(),
        env_id: qr.origin_env_id.clone(),
    }))
}

/// Opens the single per-offer rendezvous blob with `k_rdv = HKDF(locator, "akort-rdv-wrap-v1")`.
fn open_rendezvous_offer(
    locator: &str,
    handle: &str,
    wrapped: &[u8],
) -> Result<v1::RendezvousOffer, ClientError> {
    let plaintext = pake::open_rendezvous(pake::RendezvousSecret::Typed(locator), handle, wrapped)
        .map_err(pake_error)?;
    let offer = v1::RendezvousOffer::decode(plaintext.as_slice())
        .map_err(|_| bad("malformed rendezvous offer"))?;
    if offer.version != RENDEZVOUS_OFFER_VERSION || offer.origin_node_pub.len() != 32 {
        return Err(bad("unsupported rendezvous offer"));
    }
    Ok(offer)
}

const RENDEZVOUS_OFFER_VERSION: u32 = 1;

impl QrRendezvous {
    /// Unwraps the relay's answer for `handle` and accepts it only if it names the QR's own offer,
    /// environment and node.
    pub(crate) fn open_offer(&self, wrapped: &[u8]) -> Result<v1::RendezvousOffer, ClientError> {
        let offer = open_rendezvous_offer(&self.locator, &self.handle, wrapped)?;
        let same = offer.offer_id == self.offer_id
            && offer.origin_env_id == self.env_id
            && offer.origin_node_pub == self.origin_node_pub;
        if same {
            Ok(offer)
        } else {
            Err(denied("rendezvous answer does not match the scanned QR"))
        }
    }
}

/// The channel a pairing runs over, which fixes its AAD `path_binding` and `tls_spki_sha256`.
pub(crate) enum PairingPath {
    /// Pinned or observed TLS: the exporter, and the leaf this client saw.
    Direct(ObservedConnection),
    /// A relay session: the session `path_binding`; the SPKI is the origin-asserted direct one, authenticated by `cB`.
    Mode2 { path_binding: [u8; 32] },
}

impl From<ObservedConnection> for PairingPath {
    fn from(connection: ObservedConnection) -> Self {
        Self::Direct(connection)
    }
}

/// A joiner between `PairStart` and the origin's reply.
pub(crate) struct Joiner {
    spake: Spake2,
    /// The pins a scanned QR carries; the origin's context must reproduce them exactly. `None` for typed codes.
    qr_pins: Option<Box<OriginContext>>,
}

/// A joiner whose `cB` verified and whose `PairFinish` is in flight.
pub(crate) struct Awaiting {
    keys: PakeKeys,
    origin: OriginContext,
}

impl Joiner {
    pub(crate) fn start(input: &PairingInput) -> Result<(Self, v1::PairStartRequest), ClientError> {
        let (offer, qr_pins, secret, salt) = match input {
            PairingInput::Qr(qr) => {
                qr_rendezvous(qr)?;
                let secret = Zeroizing::new(array32(&qr.secret, "secret")?);
                let pins = OriginContext {
                    offer_id: qr.offer_id.clone(),
                    env_id: qr.origin_env_id.clone(),
                    ed25519_pub: array32(&qr.origin_ed25519_pub, "origin_ed25519_pub")?,
                    noise_pub: array32(&qr.origin_noise_x25519_pub, "origin_noise_x25519_pub")?,
                    sealing_pub: array32(
                        &qr.origin_sealing_x25519_pub,
                        "origin_sealing_x25519_pub",
                    )?,
                    direct_spki: array32(&qr.tls_spki_sha256, "tls_spki_sha256")?,
                    audience: String::new(),
                    scopes: Vec::new(),
                    expires_at_ms: 0,
                };
                if pins.offer_id.is_empty() || pins.env_id.is_empty() {
                    return Err(bad("pairing QR names no offer or environment"));
                }
                let salt = pake::pake_salt_qr(&pins.offer_id);
                let offer = v1::pair_start_request::Offer::OfferId(pins.offer_id.clone());
                (
                    offer,
                    Some(Box::new(pins)),
                    Zeroizing::new(secret.to_vec()),
                    salt,
                )
            }
            PairingInput::TypedCode { code, .. } => {
                let typed = pake::parse_typed_code(code).map_err(pake_error)?;
                let salt = pake::pake_salt_typed(&typed.locator);
                let offer = v1::pair_start_request::Offer::Locator(typed.locator.clone());
                (offer, None, Zeroizing::new(typed.secret.to_vec()), salt)
            }
        };
        let w = pake::password_scalar(&secret, &salt).map_err(pake_error)?;
        let (spake, p_a) = Spake2::start(Role::Joiner, &w).map_err(pake_error)?;
        let request = v1::PairStartRequest {
            p_a,
            offer: Some(offer),
        };
        Ok((Self { spake, qr_pins }, request))
    }

    /// Rebuilds the AAD from this joiner's own observation of the channel, verifies `cB`, and only then
    /// seals the join message and returns `PairFinish`.
    pub(crate) fn finish_start(
        self,
        response: &v1::PairStartResponse,
        path: impl Into<PairingPath>,
        signer: &DeviceSigner,
        now_ms: u64,
    ) -> Result<(v1::PairFinishRequest, Awaiting), ClientError> {
        let context = response
            .context
            .as_ref()
            .ok_or_else(|| denied("origin sent no pairing context"))?;
        let origin = OriginContext::parse(context)?;
        if let Some(pinned) = self.qr_pins.as_deref() {
            let same = origin.offer_id == pinned.offer_id
                && origin.env_id == pinned.env_id
                && origin.ed25519_pub == pinned.ed25519_pub
                && origin.noise_pub == pinned.noise_pub
                && origin.sealing_pub == pinned.sealing_pub
                && origin.direct_spki == pinned.direct_spki;
            if !same {
                return Err(denied("pairing context does not match the scanned QR pins"));
            }
        }
        let (path_binding, tls_spki) = match path.into() {
            PairingPath::Direct(connection) => {
                let ChannelBinding::TlsExporter(exporter) = connection.binding else {
                    return Err(bad("direct pairing needs a TLS channel"));
                };
                let observed = connection
                    .spki_sha256
                    .ok_or_else(|| bad("pairing channel presented no TLS leaf"))?;
                if origin.direct_spki != observed {
                    return Err(denied(
                        "origin's TLS key is not the one this channel presented",
                    ));
                }
                (exporter, observed)
            }
            PairingPath::Mode2 { path_binding } => (path_binding, origin.direct_spki),
        };
        if origin.expires_at_ms <= now_ms {
            return Err(ClientError::Pairing(PairingFailure::Expired));
        }
        let scopes: Vec<&str> = origin.scopes.iter().map(String::as_str).collect();
        let aad = canon::pair_aad(&canon::PairAadFields {
            offer_id: &origin.offer_id,
            origin_env_id: &origin.env_id,
            origin_ed25519_pub: &origin.ed25519_pub,
            origin_noise_x25519_pub: &origin.noise_pub,
            origin_sealing_x25519_pub: &origin.sealing_pub,
            tls_spki_sha256: &tls_spki,
            audience: &origin.audience,
            scopes: &scopes,
            expires_at_ms: origin.expires_at_ms,
            joiner_kind: JoinerKind::Device,
            path_binding: &path_binding,
        });
        let keys = self
            .spake
            .finish(
                &pake::identity_a(JoinerKind::Device),
                &pake::identity_b(&origin.env_id),
                &response.p_b,
                &aad,
            )
            .map_err(pake_error)?;
        keys.verify_peer_confirmation(&response.c_b)
            .map_err(pake_error)?;
        let join = v1::PairingJoin {
            joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
            device: Some(v1::DeviceIdentity {
                device_id: signer.device_id().to_owned(),
                label: signer.label().to_owned(),
                ed25519_pub: signer.keys().ed25519_public().to_vec(),
                x25519_pub: signer.keys().noise_public().to_vec(),
                ..Default::default()
            }),
            daemon_env_id: None,
            ed25519_pub: signer.keys().ed25519_public().to_vec(),
            noise_x25519_pub: signer.keys().noise_public().to_vec(),
            sealing_x25519_pub: Vec::new(),
            principal_id: signer.principal_id().to_owned(),
        };
        let request = v1::PairFinishRequest {
            offer_id: origin.offer_id.clone(),
            attempt_id: response.attempt_id.clone(),
            c_a: keys.confirm_mine.to_vec(),
            join_ciphertext: keys
                .take_sealer()
                .and_then(|sealer| sealer.seal(&join.encode_to_vec()))
                .map(|sealed| sealed.into_bytes())
                .map_err(pake_error)?,
        };
        Ok((request, Awaiting { keys, origin }))
    }
}

impl Awaiting {
    /// Opens the origin's sealed result and accepts it only if the cert and host pins are signed by the
    /// origin identity this pairing authenticated and describe this device.
    pub(crate) fn open_result(
        &self,
        response: &v1::PairFinishResponse,
        signer: &DeviceSigner,
    ) -> Result<v1::PairingResult, ClientError> {
        let plaintext = self
            .keys
            .open_from_peer(&response.result_ciphertext)
            .map_err(pake_error)?;
        let result = v1::PairingResult::decode(plaintext.as_slice())
            .map_err(|_| bad("malformed pairing result"))?;
        let origin = &self.origin;
        let cert = result
            .cert
            .as_ref()
            .ok_or_else(|| denied("pairing result carries no device cert"))?;
        let cert_ed = array32(&cert.ed25519_pub, "cert ed25519_pub")?;
        let cert_x = array32(&cert.x25519_pub, "cert x25519_pub")?;
        let ours = cert.device_id == signer.device_id()
            && cert.principal_id == signer.principal_id()
            && cert_ed == signer.keys().ed25519_public()
            && cert_x == signer.keys().noise_public()
            && cert.issuer_env_id == origin.env_id;
        let within_offer = cert.scopes.iter().all(|s| origin.scopes.contains(s));
        if !ours || !within_offer {
            return Err(denied(
                "device cert is not for this device or exceeds the offered scopes",
            ));
        }
        let message = canon::device_cert(&canon::DeviceCertFields {
            device_id: &cert.device_id,
            principal_id: &cert.principal_id,
            issuer_env_id: &cert.issuer_env_id,
            ed25519_pub: &cert_ed,
            x25519_pub: &cert_x,
            scopes: cert.scopes.iter().map(String::as_str).collect(),
            issued_at_ms: cert.issued_at_ms,
        });
        canon::verify(&origin.ed25519_pub, &message, &cert.issuer_ed25519_sig)
            .map_err(|_| denied("device cert is not signed by the paired origin"))?;
        let pins = result
            .host_pins
            .as_ref()
            .ok_or_else(|| denied("pairing result carries no host pins"))?;
        verify_host_pins(pins, &origin.ed25519_pub, &origin.env_id)?;
        let same_pins = array32(&pins.noise_x25519_pub, "noise_x25519_pub")? == origin.noise_pub
            && array32(&pins.sealing_x25519_pub, "sealing_x25519_pub")? == origin.sealing_pub
            && array32(&pins.origin_direct_spki, "origin_direct_spki")? == origin.direct_spki;
        if !same_pins {
            return Err(denied("host pins disagree with the authenticated pairing"));
        }
        Ok(result)
    }
}

/// Where a Mode 2 joiner finds its offer: a Mode 2 QR, or a typed code whose address is the `https://`
/// coordination URL. Either way the locator names and unwraps the one rendezvous blob.
enum Mode2Target {
    Qr(QrRendezvous),
    Typed {
        coordination_url: String,
        locator: String,
        handle: String,
    },
}

impl Mode2Target {
    fn resolve(input: &PairingInput) -> Result<Self, ClientError> {
        match input {
            PairingInput::Qr(qr) => qr_rendezvous(qr)?
                .map(Self::Qr)
                .ok_or_else(|| bad("this QR has no coordination route; pair directly")),
            PairingInput::TypedCode { address, code } => {
                let coordination_url = address.trim();
                if !coordination_url.starts_with("https://") {
                    return Err(bad(
                        "Mode 2 typed pairing needs the https:// coordination URL",
                    ));
                }
                let locator = pake::parse_typed_code(code).map_err(pake_error)?.locator;
                Ok(Self::Typed {
                    coordination_url: coordination_url.to_owned(),
                    handle: canon::rendezvous_handle(&locator),
                    locator,
                })
            }
        }
    }

    fn coordination_url(&self) -> &str {
        match self {
            Self::Qr(qr) => &qr.coordination_url,
            Self::Typed {
                coordination_url, ..
            } => coordination_url,
        }
    }

    fn handle(&self) -> &str {
        match self {
            Self::Qr(qr) => &qr.handle,
            Self::Typed { handle, .. } => handle,
        }
    }

    /// A typed code cannot check the offer; a substituted origin then gets one guess and fails `cB`.
    fn open_offer(&self, wrapped: &[u8]) -> Result<v1::RendezvousOffer, ClientError> {
        match self {
            Self::Qr(qr) => qr.open_offer(wrapped),
            Self::Typed {
                locator, handle, ..
            } => open_rendezvous_offer(locator, handle, wrapped),
        }
    }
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

/// What the origin asserted and `cB` authenticated, for the user to confirm before enrolment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContext {
    pub origin_env_id: String,
    pub origin_ed25519_pub: [u8; 32],
    /// `0³²` when the origin has no direct listener (Mode 2 only).
    pub origin_direct_spki: [u8; 32],
    pub audience: String,
    pub scopes: Vec<String>,
    pub expires_at_ms: u64,
}

/// Sends the sealed `PairFinish` and returns the origin's reply; a retry resends the same bytes.
pub(crate) type FinishSender =
    Box<dyn FnMut(v1::PairFinishRequest) -> crate::Rpc<v1::PairFinishResponse> + Send>;

/// Ends a Mode 2 pairing session: `true` once the result authenticated (ack and close), `false` to abandon it.
pub(crate) type SessionEnd =
    Box<dyn FnOnce(bool) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// A pairing whose `cB` verified but whose `PairFinish` is unsent: the device is not enrolled yet.
/// [`PendingPair::finish`] enrols it; dropping the value rejects the offer without sending anything.
pub struct PendingPair {
    /// Sealed exactly once in `finish_start`; every `finish` attempt resends these bytes.
    request: v1::PairFinishRequest,
    awaiting: Awaiting,
    signer: DeviceSigner,
    send: FinishSender,
    now_ms: fn() -> u64,
    coord_route: Option<(String, [u8; 32])>,
    /// Mode 2 only: the relay session, acked and closed after authentication or abandoned on drop.
    session_end: Option<SessionEnd>,
    /// The runtime the pair was started on, so a drop from synchronous (FFI) code still sends the close.
    runtime: Option<tokio::runtime::Handle>,
}

impl Drop for PendingPair {
    fn drop(&mut self) {
        if let Some(end) = self.session_end.take()
            && let Some(runtime) = self
                .runtime
                .clone()
                .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            runtime.spawn(end(false));
        }
    }
}

impl PendingPair {
    /// Any route (direct, Mode 2, Shadow) builds one from `Joiner::finish_start` plus its own sender.
    pub(crate) fn new(
        (request, awaiting): (v1::PairFinishRequest, Awaiting),
        signer: DeviceSigner,
        send: FinishSender,
        now_ms: fn() -> u64,
    ) -> Self {
        Self {
            request,
            awaiting,
            signer,
            send,
            now_ms,
            coord_route: None,
            session_end: None,
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    pub fn context(&self) -> PendingContext {
        let origin = &self.awaiting.origin;
        PendingContext {
            origin_env_id: origin.env_id.clone(),
            origin_ed25519_pub: origin.ed25519_pub,
            origin_direct_spki: origin.direct_spki,
            audience: origin.audience.clone(),
            scopes: origin.scopes.clone(),
            expires_at_ms: origin.expires_at_ms,
        }
    }

    pub fn device_id(&self) -> &str {
        self.signer.device_id()
    }

    /// Mode 2 only: the relay `tunnel_url` and origin node key that steady-state dials use.
    pub fn coord_route(&self) -> Option<(&str, [u8; 32])> {
        self.coord_route
            .as_ref()
            .map(|(url, node)| (url.as_str(), *node))
    }

    /// Enrols the device; an offer that expired while the user looked is refused before anything is sent.
    /// After a transport error the caller may call it again: it retransmits the same sealed bytes.
    pub async fn finish(&mut self) -> Result<v1::PairingResult, ClientError> {
        if (self.now_ms)() >= self.awaiting.origin.expires_at_ms {
            return Err(ClientError::Pairing(PairingFailure::Expired));
        }
        let finished = match (self.send)(self.request.clone()).await {
            Err(refusal @ ClientError::Pairing(_)) => {
                if let Some(end) = self.session_end.take() {
                    end(true).await;
                }
                return Err(refusal);
            }
            other => other?,
        };
        let result = self.awaiting.open_result(&finished, &self.signer)?;
        // S4: the reply is acked (and its session closed) only after it authenticated.
        if let Some(end) = self.session_end.take() {
            end(true).await;
        }
        Ok(result)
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
    let (tunnel_url, origin_node_pub) = pending.coord_route.clone().unwrap_or_default();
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
        .map_err(crate::mesh::MeshError::from)?;
    let wrapped = fetch_rendezvous(&url, tls.clone()).await?;
    let offer = target.open_offer(&wrapped)?;
    if offer.expires_at_ms <= now_ms() {
        return Err(ClientError::Pairing(PairingFailure::Expired));
    }
    let origin_node_pub = array32(&offer.origin_node_pub, "origin_node_pub")?;
    let tunnel_url =
        mode2::tunnel_url(target.coordination_url()).map_err(crate::mesh::MeshError::from)?;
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
    let mut pending = PendingPair::new(started, signer.clone(), send, now_ms);
    pending.coord_route = Some((tunnel_url, origin_node_pub));
    pending.session_end = Some(Box::new(move |authenticated| {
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
    Ok(pending)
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

/// A host-pins record whose signatures verified; `rotation_*` is what `MeshPins` and `RotationPolicy` consume.
pub(crate) struct VerifiedHostPins {
    pub rotation_record: Vec<u8>,
    pub rotation_signature: Vec<u8>,
}

/// The one check for signed `HostPins` (pairing and `GetHostPins`): env, origin key, and both signatures.
pub(crate) fn verify_host_pins(
    pins: &v1::HostPins,
    origin_pub: &[u8; 32],
    env_id: &str,
) -> Result<VerifiedHostPins, ClientError> {
    let rotation = pins
        .spki_rotation
        .as_ref()
        .ok_or_else(|| denied("host pins carry no rotation record"))?;
    if pins.env_id != env_id
        || rotation.env_id != env_id
        || pins.ed25519_pub != origin_pub.as_slice()
    {
        return Err(denied("host pins name another environment or origin key"));
    }
    let (noise, sealing) = (
        array32(&pins.noise_x25519_pub, "noise_x25519_pub")?,
        array32(&pins.sealing_x25519_pub, "sealing_x25519_pub")?,
    );
    let rotation_fields = canon::SpkiRotationFields {
        env_id: &rotation.env_id,
        rotation_seq: rotation.rotation_seq,
        current_spki: &rotation.current_spki,
        current_not_after_ms: rotation.current_not_after_ms,
        next_spki: rotation.next_spki.as_deref(),
        next_not_before_ms: rotation.next_not_before_ms,
        issued_at_ms: rotation.issued_at_ms,
    };
    let record = canon::spki_rotation(&rotation_fields);
    let message = canon::host_pins(&canon::HostPinsFields {
        env_id: &pins.env_id,
        ed25519_pub: origin_pub,
        noise_x25519_pub: &noise,
        sealing_x25519_pub: &sealing,
        origin_direct_spki: &pins.origin_direct_spki,
        spki_rotation: rotation_fields,
        spki_rotation_sig: &rotation.origin_ed25519_sig,
        issued_at_ms: pins.issued_at_ms,
    });
    canon::verify(origin_pub, &message, &pins.origin_ed25519_sig)
        .and_then(|()| canon::verify(origin_pub, &record, &rotation.origin_ed25519_sig))
        .map_err(|_| denied("host pins are not signed by the pinned origin"))?;
    Ok(VerifiedHostPins {
        rotation_record: record.as_bytes().to_vec(),
        rotation_signature: rotation.origin_ed25519_sig.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::mesh::DeviceKeys;

    const ENV: &str = "env-origin";
    const NOW: u64 = 1_700_000_000_000;
    const EXPORTER: [u8; 32] = [4; 32];

    struct Origin {
        key: SigningKey,
        noise: [u8; 32],
        sealing: [u8; 32],
        spki: [u8; 32],
        qr_secret: [u8; 32],
    }

    fn origin() -> Origin {
        Origin {
            key: SigningKey::from_bytes(&[7; 32]),
            noise: [8; 32],
            sealing: [9; 32],
            spki: [10; 32],
            qr_secret: [11; 32],
        }
    }

    fn signer() -> DeviceSigner {
        DeviceSigner::new(
            Arc::new(DeviceKeys::generate().unwrap()),
            "phone",
            "owner",
            ENV,
        )
    }

    fn qr(origin: &Origin) -> v1::PairingQr {
        v1::PairingQr {
            offer_id: "offer-1".into(),
            origin_env_id: ENV.into(),
            origin_ed25519_pub: origin.key.verifying_key().to_bytes().to_vec(),
            origin_noise_x25519_pub: origin.noise.to_vec(),
            origin_sealing_x25519_pub: origin.sealing.to_vec(),
            tls_spki_sha256: origin.spki.to_vec(),
            coordination_url: None,
            origin_node_pub: None,
            secret: origin.qr_secret.to_vec(),
            locator: None,
        }
    }

    fn context(origin: &Origin) -> v1::PairingContext {
        v1::PairingContext {
            offer_id: "offer-1".into(),
            origin_env_id: ENV.into(),
            origin_ed25519_pub: origin.key.verifying_key().to_bytes().to_vec(),
            origin_noise_x25519_pub: origin.noise.to_vec(),
            origin_sealing_x25519_pub: origin.sealing.to_vec(),
            origin_direct_spki: origin.spki.to_vec(),
            audience: "phone".into(),
            scopes: vec!["read".into(), "write".into()],
            expires_at_ms: NOW + 60_000,
            joiner_kind: None,
        }
    }

    fn connection(spki: [u8; 32], exporter: [u8; 32]) -> ObservedConnection {
        ObservedConnection {
            binding: ChannelBinding::TlsExporter(exporter),
            spki_sha256: Some(spki),
        }
    }

    /// Origin side of `PairStart`: RFC 9382 party B over the AAD it computes from its own view.
    fn origin_start(
        origin: &Origin,
        context: &v1::PairingContext,
        w: &pake::PasswordScalar,
        request: &v1::PairStartRequest,
        exporter: [u8; 32],
    ) -> (v1::PairStartResponse, PakeKeys) {
        let (spake, p_b) = Spake2::start(Role::Origin, w).unwrap();
        let scopes: Vec<&str> = context.scopes.iter().map(String::as_str).collect();
        let aad = canon::pair_aad(&canon::PairAadFields {
            offer_id: &context.offer_id,
            origin_env_id: ENV,
            origin_ed25519_pub: &origin.key.verifying_key().to_bytes(),
            origin_noise_x25519_pub: &origin.noise,
            origin_sealing_x25519_pub: &origin.sealing,
            tls_spki_sha256: &array32(&context.origin_direct_spki, "spki").unwrap(),
            audience: &context.audience,
            scopes: &scopes,
            expires_at_ms: context.expires_at_ms,
            joiner_kind: JoinerKind::Device,
            path_binding: &exporter,
        });
        let keys = spake
            .finish(
                &pake::identity_a(JoinerKind::Device),
                &pake::identity_b(ENV),
                &request.p_a,
                &aad,
            )
            .unwrap();
        let response = v1::PairStartResponse {
            attempt_id: "attempt-1".into(),
            p_b,
            c_b: keys.confirm_mine.to_vec(),
            context: Some(context.clone()),
        };
        (response, keys)
    }

    fn host_pins(origin: &Origin) -> v1::HostPins {
        let rotation = canon::SpkiRotationFields {
            env_id: ENV,
            rotation_seq: 1,
            current_spki: &origin.spki,
            current_not_after_ms: NOW + 86_400_000,
            next_spki: None,
            next_not_before_ms: 0,
            issued_at_ms: NOW,
        };
        let rotation_sig = canon::sign(&origin.key, &canon::spki_rotation(&rotation));
        let pub_key = origin.key.verifying_key().to_bytes();
        let message = canon::host_pins(&canon::HostPinsFields {
            env_id: ENV,
            ed25519_pub: &pub_key,
            noise_x25519_pub: &origin.noise,
            sealing_x25519_pub: &origin.sealing,
            origin_direct_spki: &origin.spki,
            spki_rotation: rotation,
            spki_rotation_sig: &rotation_sig,
            issued_at_ms: NOW,
        });
        v1::HostPins {
            env_id: ENV.into(),
            ed25519_pub: pub_key.to_vec(),
            noise_x25519_pub: origin.noise.to_vec(),
            sealing_x25519_pub: origin.sealing.to_vec(),
            origin_direct_spki: origin.spki.to_vec(),
            spki_rotation: Some(v1::SpkiRotationRecord {
                env_id: ENV.into(),
                rotation_seq: 1,
                current_spki: origin.spki.to_vec(),
                current_not_after_ms: NOW + 86_400_000,
                next_spki: None,
                next_not_before_ms: 0,
                issued_at_ms: NOW,
                origin_ed25519_sig: rotation_sig.to_vec(),
            }),
            issued_at_ms: NOW,
            origin_ed25519_sig: canon::sign(&origin.key, &message).to_vec(),
        }
    }

    fn cert(origin: &Origin, signer: &DeviceSigner, scopes: &[&str]) -> v1::DeviceCert {
        let (ed, x) = (signer.keys().ed25519_public(), signer.keys().noise_public());
        let message = canon::device_cert(&canon::DeviceCertFields {
            device_id: signer.device_id(),
            principal_id: signer.principal_id(),
            issuer_env_id: ENV,
            ed25519_pub: &ed,
            x25519_pub: &x,
            scopes: scopes.to_vec(),
            issued_at_ms: NOW,
        });
        v1::DeviceCert {
            device_id: signer.device_id().into(),
            principal_id: signer.principal_id().into(),
            issuer_env_id: ENV.into(),
            ed25519_pub: ed.to_vec(),
            x25519_pub: x.to_vec(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            issued_at_ms: NOW,
            issuer_ed25519_sig: canon::sign(&origin.key, &message).to_vec(),
        }
    }

    /// Origin side of `PairFinish`: checks `cA`, opens the join, and seals `result`.
    fn origin_finish(
        keys: &PakeKeys,
        request: &v1::PairFinishRequest,
        result: &v1::PairingResult,
    ) -> v1::PairFinishResponse {
        keys.verify_peer_confirmation(&request.c_a).unwrap();
        let join = v1::PairingJoin::decode(
            keys.open_from_peer(&request.join_ciphertext)
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        assert_eq!(join.principal_id, "owner");
        assert_eq!(join.device.unwrap().device_id, "phone");
        v1::PairFinishResponse {
            result_ciphertext: keys
                .take_sealer()
                .and_then(|sealer| sealer.seal(&result.encode_to_vec()))
                .map(|sealed| sealed.into_bytes())
                .unwrap(),
        }
    }

    fn qr_w(origin: &Origin) -> pake::PasswordScalar {
        pake::password_scalar(&origin.qr_secret, &pake::pake_salt_qr("offer-1")).unwrap()
    }

    fn good_result(origin: &Origin, signer: &DeviceSigner) -> v1::PairingResult {
        v1::PairingResult {
            cert: Some(cert(origin, signer, &["read", "write"])),
            bearer: Some("bearer".into()),
            host_pins: Some(host_pins(origin)),
        }
    }

    #[test]
    fn qr_pairing_round_trips_and_returns_the_verified_result() {
        let (origin, signer) = (origin(), signer());
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let ctx = context(&origin);
        let (response, origin_keys) =
            origin_start(&origin, &ctx, &qr_w(&origin), &request, EXPORTER);
        let (finish, awaiting) = joiner
            .finish_start(
                &response,
                PairingPath::Direct(connection(origin.spki, EXPORTER)),
                &signer,
                NOW,
            )
            .unwrap();
        let sealed = origin_finish(&origin_keys, &finish, &good_result(&origin, &signer));
        let result = awaiting.open_result(&sealed, &signer).unwrap();
        assert_eq!(result.bearer.as_deref(), Some("bearer"));
        assert_eq!(result.cert.unwrap().device_id, "phone");
    }

    #[test]
    fn typed_code_pairing_binds_the_observed_spki_and_exporter() {
        let (origin, signer) = (origin(), signer());
        let typed = pake::TypedCode::generate().unwrap();
        let code = pake::format_typed_code(&typed).unwrap();
        let input = PairingInput::TypedCode {
            address: "host:1".into(),
            code,
        };
        let (joiner, request) = Joiner::start(&input).unwrap();
        assert_eq!(
            request.offer,
            Some(v1::pair_start_request::Offer::Locator(
                typed.locator.clone()
            ))
        );
        let salt = pake::pake_salt_typed(&typed.locator);
        let w = pake::password_scalar(&typed.secret, &salt).unwrap();
        let (response, origin_keys) =
            origin_start(&origin, &context(&origin), &w, &request, EXPORTER);
        let (finish, awaiting) = joiner
            .finish_start(
                &response,
                PairingPath::Direct(connection(origin.spki, EXPORTER)),
                &signer,
                NOW,
            )
            .unwrap();
        let sealed = origin_finish(&origin_keys, &finish, &good_result(&origin, &signer));
        awaiting.open_result(&sealed, &signer).unwrap();

        let (joiner, request) = Joiner::start(&input).unwrap();
        let (response, _) = origin_start(&origin, &context(&origin), &w, &request, EXPORTER);
        let other_channel = joiner.finish_start(
            &response,
            PairingPath::Direct(connection(origin.spki, [5; 32])),
            &signer,
            NOW,
        );
        assert!(matches!(
            other_channel,
            Err(ClientError::Pairing(PairingFailure::WrongCode))
        ));
    }

    #[test]
    fn a_mitm_that_rewrites_the_spki_still_fails_confirmation() {
        let (origin, signer) = (origin(), signer());
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let mitm_spki = [99; 32];
        let mut forged = context(&origin);
        forged.origin_direct_spki = mitm_spki.to_vec();
        let (response, _) = origin_start(
            &origin,
            &context(&origin),
            &qr_w(&origin),
            &request,
            EXPORTER,
        );
        let mut response = response;
        response.context = Some(forged);
        let outcome = joiner.finish_start(
            &response,
            PairingPath::Direct(connection(mitm_spki, EXPORTER)),
            &signer,
            NOW,
        );
        assert!(matches!(outcome, Err(ClientError::Unauthorized(_))));

        // Typed path has no QR pins to catch it first, so the relayed `cB` must fail on its own.
        let typed = pake::TypedCode::generate().unwrap();
        let input = PairingInput::TypedCode {
            address: "host:1".into(),
            code: pake::format_typed_code(&typed).unwrap(),
        };
        let (joiner, request) = Joiner::start(&input).unwrap();
        let w =
            pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator)).unwrap();
        let (mut response, _) = origin_start(&origin, &context(&origin), &w, &request, EXPORTER);
        response.context.as_mut().unwrap().origin_direct_spki = mitm_spki.to_vec();
        let outcome = joiner.finish_start(
            &response,
            PairingPath::Direct(connection(mitm_spki, EXPORTER)),
            &signer,
            NOW,
        );
        assert!(matches!(
            outcome,
            Err(ClientError::Pairing(PairingFailure::WrongCode))
        ));
    }

    #[test]
    fn wrong_secret_and_forged_context_fail_closed_before_pair_finish() {
        let (origin, signer) = (origin(), signer());
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let wrong = pake::password_scalar(&[1; 32], &pake::pake_salt_qr("offer-1")).unwrap();
        let (response, _) = origin_start(&origin, &context(&origin), &wrong, &request, EXPORTER);
        assert!(matches!(
            joiner.finish_start(
                &response,
                PairingPath::Direct(connection(origin.spki, EXPORTER)),
                &signer,
                NOW
            ),
            Err(ClientError::Pairing(PairingFailure::WrongCode))
        ));

        let mut impostor = origin_for_key(&origin, [77; 32]);
        impostor.qr_secret = origin.qr_secret;
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let (response, _) = origin_start(
            &impostor,
            &context(&impostor),
            &qr_w(&origin),
            &request,
            EXPORTER,
        );
        let outcome = joiner.finish_start(
            &response,
            PairingPath::Direct(connection(origin.spki, EXPORTER)),
            &signer,
            NOW,
        );
        assert!(
            matches!(&outcome, Err(ClientError::Unauthorized(m)) if m.contains("QR pins")),
            "{}",
            outcome.err().map_or_else(String::new, |e| e.to_string())
        );
    }

    fn origin_for_key(base: &Origin, seed: [u8; 32]) -> Origin {
        Origin {
            key: SigningKey::from_bytes(&seed),
            noise: base.noise,
            sealing: base.sealing,
            spki: base.spki,
            qr_secret: base.qr_secret,
        }
    }

    #[test]
    fn unsupported_channel_unobserved_leaf_and_expired_offer_are_refused() {
        let (origin, signer) = (origin(), signer());
        let attempt = |connection: ObservedConnection, now: u64| {
            let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
            let (response, _) = origin_start(
                &origin,
                &context(&origin),
                &qr_w(&origin),
                &request,
                EXPORTER,
            );
            joiner
                .finish_start(&response, PairingPath::Direct(connection), &signer, now)
                .err()
        };
        let noise = ObservedConnection {
            binding: ChannelBinding::Noise([1; 32]),
            spki_sha256: None,
        };
        assert!(matches!(
            attempt(noise, NOW),
            Some(ClientError::InvalidArgument(_))
        ));
        let no_leaf = ObservedConnection {
            binding: ChannelBinding::TlsExporter(EXPORTER),
            spki_sha256: None,
        };
        assert!(matches!(
            attempt(no_leaf, NOW),
            Some(ClientError::InvalidArgument(_))
        ));
        assert!(matches!(
            attempt(connection(origin.spki, EXPORTER), NOW + 60_000),
            Some(ClientError::Pairing(PairingFailure::Expired))
        ));
        assert!(attempt(connection(origin.spki, EXPORTER), NOW).is_none());
    }

    #[test]
    fn scanned_qr_text_keeps_pins_secret_and_the_mode_2_locator() {
        let origin = origin();
        let payload = |coordination| pake::QrPayload {
            offer_id: "offer-1".into(),
            origin_env_id: ENV.into(),
            origin_ed25519_pub: origin.key.verifying_key().to_bytes(),
            origin_noise_x25519_pub: origin.noise,
            origin_sealing_x25519_pub: origin.sealing,
            tls_spki_sha256: origin.spki,
            coordination,
            secret: zeroize::Zeroizing::new(origin.qr_secret),
        };
        let direct = pake::format_qr_payload(&payload(None)).unwrap();
        assert_eq!(
            PairingInput::from_qr_text(&format!(" {direct}\n")).unwrap(),
            PairingInput::Qr(qr(&origin))
        );
        let locator = pake::TypedCode::generate().unwrap().locator;
        let mode2 = pake::format_qr_payload(&payload(Some(pake::QrCoordination {
            coordination_url: "wss://relay.example".into(),
            origin_node_pub: vec![3; 32],
            locator: locator.clone(),
        })))
        .unwrap();
        let input = PairingInput::from_qr_text(&mode2).unwrap();
        let PairingInput::Qr(scanned) = &input else {
            panic!("expected a QR input");
        };
        assert_eq!(scanned.locator.as_deref(), Some(locator.as_str()));
        assert_eq!(
            scanned.coordination_url.as_deref(),
            Some("wss://relay.example")
        );
        assert!(PairingInput::from_qr_text("akort-pair-v1:garbage").is_err());
        let oversized = format!("{}{}", pake::QR_PREFIX, "A".repeat(pake::MAX_QR_TEXT_LEN));
        assert_eq!(
            PairingInput::from_qr_text(&oversized),
            Err(ClientError::Pairing(PairingFailure::Invalid))
        );
    }

    #[test]
    fn qr_mode_2_addressing_derives_handle_and_key_and_is_all_or_none() {
        let origin = origin();
        assert!(qr_rendezvous(&qr(&origin)).unwrap().is_none());

        let locator = "ABCDEFGH".to_owned();
        let mode2 = v1::PairingQr {
            coordination_url: Some("wss://relay.example/v1/tunnel".into()),
            origin_node_pub: Some(vec![3; 32]),
            locator: Some(locator.clone()),
            ..qr(&origin)
        };
        let rendezvous = qr_rendezvous(&mode2).unwrap().unwrap();
        assert_eq!(rendezvous.handle, canon::rendezvous_handle(&locator));
        assert_eq!(rendezvous.origin_node_pub, [3; 32]);
        assert_eq!(rendezvous.coordination_url, "wss://relay.example/v1/tunnel");

        let offer = v1::RendezvousOffer {
            version: 1,
            origin_node_pub: vec![3; 32],
            origin_env_id: ENV.into(),
            offer_id: "offer-1".into(),
            expires_at_ms: NOW,
        };
        let wrap = |locator: &str, handle: &str, offer: &v1::RendezvousOffer| {
            pake::seal_rendezvous(
                pake::RendezvousSecret::Typed(locator),
                handle,
                &offer.encode_to_vec(),
            )
            .unwrap()
        };
        let sealed = wrap(&locator, &rendezvous.handle, &offer);
        assert_eq!(rendezvous.open_offer(&sealed).unwrap(), offer);
        assert!(
            rendezvous
                .open_offer(&wrap("ZZZZZZZZ", &rendezvous.handle, &offer))
                .is_err()
        );
        assert!(
            rendezvous
                .open_offer(&wrap(&locator, "other-handle", &offer))
                .is_err()
        );
        let swapped = v1::RendezvousOffer {
            origin_node_pub: vec![4; 32],
            ..offer.clone()
        };
        assert!(matches!(
            rendezvous.open_offer(&wrap(&locator, &rendezvous.handle, &swapped)),
            Err(ClientError::Unauthorized(_))
        ));

        for partial in [
            v1::PairingQr {
                coordination_url: mode2.coordination_url.clone(),
                ..qr(&origin)
            },
            v1::PairingQr {
                locator: mode2.locator.clone(),
                ..qr(&origin)
            },
            v1::PairingQr {
                origin_node_pub: mode2.origin_node_pub.clone(),
                ..qr(&origin)
            },
            v1::PairingQr {
                locator: Some(locator.to_lowercase()),
                ..mode2.clone()
            },
            v1::PairingQr {
                origin_node_pub: Some(vec![3; 31]),
                ..mode2.clone()
            },
        ] {
            assert!(qr_rendezvous(&partial).is_err());
            assert!(Joiner::start(&PairingInput::Qr(partial)).is_err());
        }
        assert!(Joiner::start(&PairingInput::Qr(mode2)).is_ok());
    }

    #[test]
    fn malformed_inputs_never_reach_the_network() {
        let origin = origin();
        let mut short = qr(&origin);
        short.secret.truncate(31);
        assert!(Joiner::start(&PairingInput::Qr(short)).is_err());
        let mut nameless = qr(&origin);
        nameless.offer_id.clear();
        assert!(Joiner::start(&PairingInput::Qr(nameless)).is_err());
        for code in ["", "ABCDEFGH", "ABCDEFGH-12345", "UUUUUUUU-UUUUUUUUUU!"] {
            let input = PairingInput::TypedCode {
                address: "host:1".into(),
                code: code.into(),
            };
            assert!(Joiner::start(&input).is_err(), "{code}");
        }
    }

    #[test]
    fn tampered_results_are_rejected() {
        let (origin, signer) = (origin(), signer());
        let run = |tamper: &dyn Fn(&mut v1::PairingResult)| {
            let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
            let (response, keys) = origin_start(
                &origin,
                &context(&origin),
                &qr_w(&origin),
                &request,
                EXPORTER,
            );
            let (finish, awaiting) = joiner
                .finish_start(
                    &response,
                    PairingPath::Direct(connection(origin.spki, EXPORTER)),
                    &signer,
                    NOW,
                )
                .unwrap();
            let mut result = good_result(&origin, &signer);
            tamper(&mut result);
            awaiting.open_result(&origin_finish(&keys, &finish, &result), &signer)
        };
        assert!(run(&|_| {}).is_ok());
        assert!(run(&|r| r.cert.as_mut().unwrap().scopes.push("forward".into())).is_err());
        assert!(run(&|r| r.cert.as_mut().unwrap().device_id = "other".into()).is_err());
        assert!(run(&|r| r.cert.as_mut().unwrap().issuer_ed25519_sig[0] ^= 1).is_err());
        assert!(run(&|r| r.cert = None).is_err());
        assert!(run(&|r| r.host_pins.as_mut().unwrap().origin_ed25519_sig[0] ^= 1).is_err());
        assert!(
            run(&|r| {
                r.host_pins
                    .as_mut()
                    .unwrap()
                    .spki_rotation
                    .as_mut()
                    .unwrap()
                    .current_spki = vec![1; 32];
            })
            .is_err()
        );
        assert!(run(&|r| r.host_pins.as_mut().unwrap().noise_x25519_pub = vec![1; 32]).is_err());
        assert!(run(&|r| r.host_pins = None).is_err());
    }

    #[test]
    fn host_pins_verify_only_under_the_pinned_origin_and_env() {
        let origin = origin();
        let pins = host_pins(&origin);
        let pub_key = origin.key.verifying_key().to_bytes();
        let verified = verify_host_pins(&pins, &pub_key, ENV).unwrap();
        assert_eq!(
            verified.rotation_signature,
            pins.spki_rotation.as_ref().unwrap().origin_ed25519_sig
        );
        assert!(verify_host_pins(&pins, &pub_key, "other-env").is_err());
        assert!(verify_host_pins(&pins, &[1; 32], ENV).is_err());
        let mut stale = pins;
        stale.issued_at_ms += 1;
        assert!(verify_host_pins(&stale, &pub_key, ENV).is_err());
    }

    use crate::mesh::fake_coord::{FakeCoord, PairingHandler};

    fn offer_for(fake: &FakeCoord) -> v1::RendezvousOffer {
        v1::RendezvousOffer {
            version: 1,
            origin_node_pub: fake.origin_node_pub.to_vec(),
            origin_env_id: ENV.into(),
            offer_id: "offer-1".into(),
            expires_at_ms: NOW + 60_000,
        }
    }

    fn seal_offer(locator: &str, offer: &v1::RendezvousOffer) -> Vec<u8> {
        pake::seal_rendezvous(
            pake::RendezvousSecret::Typed(locator),
            &canon::rendezvous_handle(locator),
            &offer.encode_to_vec(),
        )
        .unwrap()
    }

    /// The origin's side of one Mode 2 pairing session, bound to that session's `path_binding`.
    fn mode2_origin(
        origin: Origin,
        w: pake::PasswordScalar,
        signer: DeviceSigner,
    ) -> PairingHandler {
        let mut keys = None;
        Box::new(
            move |ctx, frame| match mode2::decode_pairing_frame(frame).unwrap() {
                PairingFrame::StartRequest(body) => {
                    let request = v1::PairStartRequest::decode(body).unwrap();
                    let binding = canon::pair_path_binding_mode2(
                        &ctx.session_id,
                        &ctx.joiner_node,
                        &ctx.origin_node,
                    );
                    let (response, k) =
                        origin_start(&origin, &context(&origin), &w, &request, binding);
                    keys = Some(k);
                    mode2::encode_pairing_frame(&PairingFrame::StartResponse(
                        &response.encode_to_vec(),
                    ))
                }
                PairingFrame::FinishRequest(body) => {
                    let request = v1::PairFinishRequest::decode(body).unwrap();
                    let result = good_result(&origin, &signer);
                    let response = origin_finish(keys.as_ref().unwrap(), &request, &result);
                    mode2::encode_pairing_frame(&PairingFrame::FinishResponse(
                        &response.encode_to_vec(),
                    ))
                }
                other => panic!("joiner sent {other:?}"),
            },
        )
    }

    fn real_noise_origin() -> (Origin, [u8; 32]) {
        let noise = akort_mesh::noise::StaticKeypair::generate().unwrap();
        (
            Origin {
                noise: noise.public,
                ..origin()
            },
            *noise.private,
        )
    }

    fn typed_code() -> (pake::TypedCode, String) {
        let typed = pake::TypedCode::generate().unwrap();
        let code = pake::format_typed_code(&typed).unwrap();
        (typed, code)
    }

    #[tokio::test]
    async fn mode2_typed_pairing_then_steady_state_dial_uses_fresh_unlinked_node_keys() {
        let (origin, noise_private) = real_noise_origin();
        let keys = Arc::new(DeviceKeys::generate().unwrap());
        let signer = DeviceSigner::new(keys.clone(), "phone", "owner", ENV);
        let (typed, code) = typed_code();
        let w =
            pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator)).unwrap();
        let origin_noise = origin.noise;
        let fake = FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
        fake.put_rendezvous(
            &canon::rendezvous_handle(&typed.locator),
            seal_offer(&typed.locator, &offer_for(&fake)),
        );
        let input = PairingInput::TypedCode {
            address: format!("{}/", fake.url),
            code,
        };
        let paired = pair_mode2(&input, &signer, Some(fake.tls.clone()), || NOW)
            .await
            .unwrap();
        assert_eq!(paired.result.bearer.as_deref(), Some("bearer"));
        assert_eq!(paired.origin_node_pub, fake.origin_node_pub);
        assert_eq!(paired.tunnel_url, mode2::tunnel_url(&fake.url).unwrap());

        let crate::BackendMode::Coord {
            tunnel_url,
            peer: Some(peer),
            ..
        } = paired.backend(signer.clone()).unwrap()
        else {
            panic!("expected a paired Coord backend");
        };
        assert_eq!(peer.origin_noise_pub, origin_noise);
        assert!(
            paired
                .backend(DeviceSigner::new(
                    Arc::new(DeviceKeys::generate().unwrap()),
                    "phone",
                    "owner",
                    ENV,
                ))
                .is_err()
        );
        let (_stream, binding) =
            crate::mesh::coord_dial(&tunnel_url, &peer, Some(fake.tls.clone()))
                .await
                .unwrap();
        let (ik_session, session) = fake.next_ik().await;
        assert_eq!(binding, ChannelBinding::Noise(session.handshake_hash.0));

        let seen = fake.seen.lock();
        assert_eq!(seen.pairing_frames, 2);
        let [
            (pair_session, pair_node, pair_mode),
            (ik_sid, ik_node, ik_mode),
        ] = &seen.sessions[..]
        else {
            panic!(
                "expected one pairing and one IK session: {:?}",
                seen.sessions
            );
        };
        assert_eq!(*pair_mode, mode2::FirstFrame::Pairing);
        assert_eq!(*ik_mode, mode2::FirstFrame::Ik);
        assert_eq!(ik_sid, &ik_session);
        assert_ne!(pair_session, ik_sid);
        assert_ne!(pair_node, ik_node);
        let identity_node = akort_mesh::tunnel::node_id_from_pub(&keys.ed25519_public());
        assert!(!seen.hellos.contains(&identity_node));
    }

    #[tokio::test]
    async fn mode2_qr_pairing_runs_over_the_relay() {
        let (origin, noise_private) = real_noise_origin();
        let signer = signer();
        let locator = typed_code().0.locator;
        let w = qr_w(&origin);
        let base_qr = qr(&origin);
        let fake = FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
        fake.put_rendezvous(
            &canon::rendezvous_handle(&locator),
            seal_offer(&locator, &offer_for(&fake)),
        );
        let input = PairingInput::Qr(v1::PairingQr {
            coordination_url: Some(fake.url.clone()),
            origin_node_pub: Some(fake.origin_node_pub.to_vec()),
            locator: Some(locator),
            ..base_qr
        });
        let paired = pair_mode2(&input, &signer, Some(fake.tls.clone()), || NOW)
            .await
            .unwrap();
        assert_eq!(paired.result.host_pins.unwrap().env_id, ENV);
        assert_eq!(fake.seen.lock().pairing_frames, 2);
    }

    #[tokio::test]
    async fn mode2_substituted_origin_node_gets_one_guess_and_fails_cb() {
        let (origin, noise_private) = real_noise_origin();
        let signer = signer();
        let (typed, code) = typed_code();
        let guess = pake::password_scalar(
            &[0, 1, 2, 3, 4, 5, 6],
            &pake::pake_salt_typed(&typed.locator),
        )
        .unwrap();
        let fake =
            FakeCoord::start(noise_private, mode2_origin(origin, guess, signer.clone())).await;
        fake.put_rendezvous(
            &canon::rendezvous_handle(&typed.locator),
            seal_offer(&typed.locator, &offer_for(&fake)),
        );
        let input = PairingInput::TypedCode {
            address: fake.url.clone(),
            code,
        };
        let outcome = pair_mode2(&input, &signer, Some(fake.tls.clone()), || NOW).await;
        assert!(
            matches!(
                outcome,
                Err(ClientError::Pairing(PairingFailure::WrongCode))
            ),
            "{outcome:?}"
        );
        assert_eq!(
            fake.seen.lock().pairing_frames,
            1,
            "no PairFinish after a failed cB"
        );
    }

    #[tokio::test]
    async fn mode2_wrong_locator_and_origin_not_found_are_not_found() {
        let (_, noise_private) = real_noise_origin();
        let signer = signer();
        let (stored, _) = typed_code();
        let (_, other_code) = typed_code();
        let fake = FakeCoord::start(
            noise_private,
            Box::new(|_, _| mode2::encode_pairing_frame(&PairingFrame::Error(ErrorCode::NotFound))),
        )
        .await;
        let blob = seal_offer(&stored.locator, &offer_for(&fake));
        fake.put_rendezvous(&canon::rendezvous_handle(&stored.locator), blob);
        let wrong = PairingInput::TypedCode {
            address: fake.url.clone(),
            code: other_code,
        };
        assert!(matches!(
            pair_mode2(&wrong, &signer, Some(fake.tls.clone()), || NOW).await,
            Err(ClientError::Pairing(PairingFailure::NotFound))
        ));
        assert!(
            fake.seen.lock().hellos.is_empty(),
            "a miss never opens a tunnel"
        );

        let stored_code = pake::format_typed_code(&stored).unwrap();
        let right = PairingInput::TypedCode {
            address: fake.url.clone(),
            code: stored_code.clone(),
        };
        assert!(matches!(
            pair_mode2(&right, &signer, Some(fake.tls.clone()), || NOW).await,
            Err(ClientError::Pairing(PairingFailure::NotFound))
        ));
        assert!(
            matches!(
                pair_mode2(&right, &signer, Some(fake.tls.clone()), || NOW).await,
                Err(ClientError::Pairing(PairingFailure::NotFound))
            ),
            "the blob is taken once"
        );
    }

    #[test]
    fn rendezvous_blob_opens_identically_through_typed_and_qr_paths() {
        let origin = origin();
        let (typed, code) = typed_code();
        let offer = v1::RendezvousOffer {
            version: 1,
            origin_node_pub: vec![3; 32],
            origin_env_id: ENV.into(),
            offer_id: "offer-1".into(),
            expires_at_ms: NOW,
        };
        let blob = seal_offer(&typed.locator, &offer);
        let typed_target = Mode2Target::resolve(&PairingInput::TypedCode {
            address: "https://coord.example".into(),
            code,
        })
        .unwrap();
        let qr_target = Mode2Target::resolve(&PairingInput::Qr(v1::PairingQr {
            coordination_url: Some("https://coord.example".into()),
            origin_node_pub: Some(vec![3; 32]),
            locator: Some(typed.locator.clone()),
            ..qr(&origin)
        }))
        .unwrap();
        assert_eq!(typed_target.handle(), qr_target.handle());
        assert_eq!(typed_target.open_offer(&blob).unwrap(), offer);
        assert_eq!(qr_target.open_offer(&blob).unwrap(), offer);
        assert!(
            Mode2Target::resolve(&PairingInput::TypedCode {
                address: "coord.example:443".into(),
                code: pake::format_typed_code(&typed).unwrap(),
            })
            .is_err()
        );
    }

    #[test]
    fn mesh_pins_from_pairing_verify_the_signed_host_pins() {
        let (origin, signer) = (origin(), signer());
        let result = good_result(&origin, &signer);
        let pins = crate::mesh::MeshPins::from_pairing(&result).unwrap();
        assert_eq!(pins.env_id, ENV);
        assert_eq!(
            pins.origin_ed25519_pub,
            origin.key.verifying_key().to_bytes()
        );
        assert_eq!(pins.rotation_policy().unwrap().rotation_seq(), Some(1));

        let mut tampered = result.clone();
        tampered.host_pins.as_mut().unwrap().origin_direct_spki = vec![1; 32];
        assert!(crate::mesh::MeshPins::from_pairing(&tampered).is_err());
        let pinless = v1::PairingResult {
            host_pins: None,
            ..result
        };
        assert!(crate::mesh::MeshPins::from_pairing(&pinless).is_err());
    }

    #[test]
    fn typed_code_input_is_normalised_and_garbage_never_reaches_a_dial() {
        let (_, canonical) = typed_code();
        let sloppy = canonical.to_lowercase().replace('-', " ");
        assert_eq!(
            PairingInput::typed_code(" https://coord.example ", &sloppy).unwrap(),
            PairingInput::TypedCode {
                address: "https://coord.example".into(),
                code: canonical.clone(),
            }
        );
        for garbage in ["", "ABCDEFGH", "ABCDEFGH-12345", "UUUUUUUU-UUUUUUUUUU"] {
            assert!(
                matches!(
                    PairingInput::typed_code("host:1", garbage),
                    Err(ClientError::InvalidArgument(_))
                ),
                "{garbage}"
            );
        }
        assert!(PairingInput::typed_code("  ", &canonical).is_err());
    }

    #[test]
    fn pairing_failures_map_to_typed_classes() {
        use tonic::{Code, Status};
        for (code, want) in [
            (Code::NotFound, PairingFailure::NotFound),
            (Code::PermissionDenied, PairingFailure::WrongCode),
            (Code::ResourceExhausted, PairingFailure::LockedOut),
            (Code::InvalidArgument, PairingFailure::Invalid),
            (Code::FailedPrecondition, PairingFailure::Invalid),
        ] {
            assert_eq!(
                pairing_status(Status::new(code, "x")),
                ClientError::Pairing(want)
            );
        }
        assert_eq!(
            pairing_status(Status::failed_precondition(
                "channel_binding_required: pairing requires a TLS or Mode 2 channel binding"
            )),
            ClientError::Pairing(PairingFailure::Invalid),
            "the daemon refuses PAKE on an unbound transport"
        );
        assert!(matches!(
            pairing_status(Status::unavailable("down")),
            ClientError::Transport(_)
        ));
        for (code, want) in [
            (ErrorCode::NotFound, PairingFailure::NotFound),
            (ErrorCode::LockedOut, PairingFailure::LockedOut),
            (ErrorCode::Expired, PairingFailure::Expired),
            (ErrorCode::Invalid, PairingFailure::Invalid),
        ] {
            assert_eq!(refused(code), ClientError::Pairing(want));
        }
        assert_eq!(
            pake_error(PakeError::ConfirmationMismatch),
            ClientError::Pairing(PairingFailure::WrongCode)
        );
    }

    fn recorded_pending(
        sent: Arc<std::sync::atomic::AtomicUsize>,
        now_ms: fn() -> u64,
    ) -> (PendingPair, v1::PairingResult) {
        let (origin, signer) = (origin(), signer());
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let (response, origin_keys) = origin_start(
            &origin,
            &context(&origin),
            &qr_w(&origin),
            &request,
            EXPORTER,
        );
        let started = joiner
            .finish_start(&response, connection(origin.spki, EXPORTER), &signer, NOW)
            .unwrap();
        let result = good_result(&origin, &signer);
        let reply_with = result.clone();
        let send: FinishSender = Box::new(move |request| {
            sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let response = origin_finish(&origin_keys, &request, &reply_with);
            Box::pin(async move { Ok(response) })
        });
        (PendingPair::new(started, signer, send, now_ms), result)
    }

    #[tokio::test]
    async fn pending_pair_shows_context_drop_sends_nothing_and_expiry_is_local() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let sent = Arc::new(AtomicUsize::new(0));
        let (pending, _) = recorded_pending(sent.clone(), || NOW);
        let origin = origin();
        assert_eq!(
            pending.context(),
            PendingContext {
                origin_env_id: ENV.into(),
                origin_ed25519_pub: origin.key.verifying_key().to_bytes(),
                origin_direct_spki: origin.spki,
                audience: "phone".into(),
                scopes: vec!["read".into(), "write".into()],
                expires_at_ms: NOW + 60_000,
            }
        );
        assert_eq!(pending.device_id(), "phone");
        assert_eq!(pending.coord_route(), None);
        drop(pending);
        assert_eq!(sent.load(Ordering::SeqCst), 0, "reject sends no PairFinish");

        let (mut late, _) = recorded_pending(sent.clone(), || NOW + 60_000);
        assert_eq!(
            late.finish().await,
            Err(ClientError::Pairing(PairingFailure::Expired))
        );
        assert_eq!(
            sent.load(Ordering::SeqCst),
            0,
            "an expired offer is refused locally"
        );

        let (mut pending, expected) = recorded_pending(sent.clone(), || NOW + 59_999);
        assert_eq!(pending.finish().await.unwrap(), expected);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mode2_start_then_finish_equals_one_shot_and_dropping_sends_no_pair_finish() {
        let keys = Arc::new(DeviceKeys::generate().unwrap());
        let signer = DeviceSigner::new(keys, "phone", "owner", ENV);
        let origin_noise = akort_mesh::noise::StaticKeypair::generate().unwrap();
        let mut results = Vec::new();
        for split in [false, true] {
            let origin = Origin {
                noise: origin_noise.public,
                ..origin()
            };
            let noise_private = *origin_noise.private;
            let (typed, code) = typed_code();
            let w = pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator))
                .unwrap();
            let fake =
                FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
            fake.put_rendezvous(
                &canon::rendezvous_handle(&typed.locator),
                seal_offer(&typed.locator, &offer_for(&fake)),
            );
            let input = PairingInput::TypedCode {
                address: fake.url.clone(),
                code,
            };
            let tls = Some(fake.tls.clone());
            let result = if split {
                let mut pending = pair_mode2_start(&input, &signer, tls, || NOW)
                    .await
                    .unwrap();
                assert_eq!(pending.context().origin_env_id, ENV);
                let tunnel_url = mode2::tunnel_url(&fake.url).unwrap();
                assert_eq!(
                    pending.coord_route(),
                    Some((tunnel_url.as_str(), fake.origin_node_pub))
                );
                assert_eq!(fake.seen.lock().pairing_frames, 1);
                pending.finish().await.unwrap()
            } else {
                pair_mode2(&input, &signer, tls, || NOW)
                    .await
                    .unwrap()
                    .result
            };
            assert_eq!(fake.seen.lock().pairing_frames, 2);
            results.push(result);
        }
        assert_eq!(results[0], results[1]);

        let (origin, noise_private) = real_noise_origin();
        let (typed, code) = typed_code();
        let w =
            pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator)).unwrap();
        let fake = FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
        fake.put_rendezvous(
            &canon::rendezvous_handle(&typed.locator),
            seal_offer(&typed.locator, &offer_for(&fake)),
        );
        let input = PairingInput::TypedCode {
            address: fake.url.clone(),
            code,
        };
        let pending = pair_mode2_start(&input, &signer, Some(fake.tls.clone()), || NOW)
            .await
            .unwrap();
        drop(pending);
        assert_eq!(
            fake.seen.lock().pairing_frames,
            1,
            "reject sends no PairFinish"
        );
    }

    #[tokio::test]
    async fn finish_retry_resends_byte_identical_sealed_join() {
        let (origin, signer) = (origin(), signer());
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let (response, origin_keys) = origin_start(
            &origin,
            &context(&origin),
            &qr_w(&origin),
            &request,
            EXPORTER,
        );
        let started = joiner
            .finish_start(&response, connection(origin.spki, EXPORTER), &signer, NOW)
            .unwrap();
        let result = good_result(&origin, &signer);
        let sent = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
        let log = sent.clone();
        let send: FinishSender = Box::new(move |request| {
            let attempt = {
                let mut log = log.lock();
                log.push(request.join_ciphertext.clone());
                log.len()
            };
            let reply = (attempt > 1).then(|| origin_finish(&origin_keys, &request, &result));
            Box::pin(async move { reply.ok_or_else(|| ClientError::Transport("dropped".into())) })
        });
        let mut pending = PendingPair::new(started, signer, send, || NOW);
        assert!(matches!(
            pending.finish().await,
            Err(ClientError::Transport(_))
        ));
        pending.finish().await.unwrap();
        let sent = sent.lock();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1], "a retry never re-seals");
        assert!(!sent[0].is_empty());
    }
    /// S4: a Mode 2 reply is acked (session ended `true`) only once its result authenticated; a forged
    /// reply leaves the session unacked, a uniform refusal ends it, and dropping the pair abandons it.
    #[tokio::test]
    async fn mode2_session_ends_only_after_the_result_authenticates() {
        let ends = Arc::new(parking_lot::Mutex::new(Vec::<bool>::new()));
        let end = |ends: &Arc<parking_lot::Mutex<Vec<bool>>>| -> SessionEnd {
            let ends = ends.clone();
            Box::new(move |authenticated| Box::pin(async move { ends.lock().push(authenticated) }))
        };
        let start = |origin: &Origin, signer: &DeviceSigner| {
            let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(origin))).unwrap();
            let (response, keys) =
                origin_start(origin, &context(origin), &qr_w(origin), &request, EXPORTER);
            let started = joiner
                .finish_start(&response, connection(origin.spki, EXPORTER), signer, NOW)
                .unwrap();
            (started, keys)
        };

        let (origin, signer) = (origin(), signer());
        let (started, origin_keys) = start(&origin, &signer);
        let genuine = origin_finish(&origin_keys, &started.0, &good_result(&origin, &signer));
        let mut forged = genuine.clone();
        let last = forged.result_ciphertext.len() - 1;
        forged.result_ciphertext[last] ^= 1;
        let mut replies = vec![genuine, forged];
        let send: FinishSender = Box::new(move |_| {
            let reply = replies.pop().expect("two attempts");
            Box::pin(async move { Ok(reply) })
        });
        let mut pending = PendingPair::new(started, signer.clone(), send, || NOW);
        pending.session_end = Some(end(&ends));
        assert!(
            pending.finish().await.is_err(),
            "a forged result is refused"
        );
        assert!(ends.lock().is_empty(), "and its reply is not acked");
        pending.finish().await.unwrap();
        assert_eq!(*ends.lock(), [true]);
        drop(pending);
        assert_eq!(*ends.lock(), [true], "a finished pair does not abandon");

        ends.lock().clear();
        let (started, _) = start(&origin, &signer);
        let refuse: FinishSender =
            Box::new(|_| Box::pin(async { Err(ClientError::Pairing(PairingFailure::NotFound)) }));
        let mut refused = PendingPair::new(started, signer.clone(), refuse, || NOW);
        refused.session_end = Some(end(&ends));
        assert!(matches!(
            refused.finish().await,
            Err(ClientError::Pairing(PairingFailure::NotFound))
        ));
        assert_eq!(*ends.lock(), [true], "a uniform refusal is final and acked");

        ends.lock().clear();
        let (started, _) = start(&origin, &signer);
        let never: FinishSender = Box::new(|_| Box::pin(async { unreachable!() }));
        let mut dropped = PendingPair::new(started, signer, never, || NOW);
        dropped.session_end = Some(end(&ends));
        drop(dropped);
        tokio::task::yield_now().await;
        assert_eq!(
            *ends.lock(),
            [false],
            "dropping the pair abandons its session"
        );
    }

    #[test]
    fn origin_close_frames_map_to_typed_refusals() {
        for (reason, failure) in [
            (mode2::CloseReason::NotFound, PairingFailure::NotFound),
            (mode2::CloseReason::LockedOut, PairingFailure::LockedOut),
            (mode2::CloseReason::Expired, PairingFailure::Expired),
            (mode2::CloseReason::Invalid, PairingFailure::Invalid),
            (mode2::CloseReason::Revoked, PairingFailure::Invalid),
        ] {
            assert_eq!(
                origin_reply(&mode2::encode_close(reason)),
                Err(ClientError::Pairing(failure))
            );
        }
    }
}
