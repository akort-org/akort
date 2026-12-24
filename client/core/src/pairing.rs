//! Pure half of S2 SPAKE2 pairing: the joiner state machine, Mode 2 addressing and the host-pin checks.

use akort_mesh::canon::{self, JoinerKind};
use akort_mesh::pake::{self, PakeError, PakeKeys, Role, Spake2};
use prost::Message;
use zeroize::Zeroizing;

use crate::client::PairingInput;
use crate::identity::{ChannelBinding, DeviceSigner, ObservedConnection};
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
#[doc(hidden)]
pub struct QrRendezvous {
    pub coordination_url: String,
    pub origin_node_pub: [u8; 32],
    pub handle: String,
    locator: String,
    offer_id: String,
    env_id: String,
}

/// `None` for a direct-only QR. `coordination_url`, `origin_node_pub` and `locator` travel together
/// (Mode 2 on) or not at all; a QR with only some of them is malformed and refused.
#[doc(hidden)]
pub fn qr_rendezvous(qr: &v1::PairingQr) -> Result<Option<QrRendezvous>, ClientError> {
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
#[doc(hidden)]
pub enum PairingPath {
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
#[doc(hidden)]
pub struct Joiner {
    spake: Spake2,
    /// The pins a scanned QR carries; the origin's context must reproduce them exactly. `None` for typed codes.
    qr_pins: Option<Box<OriginContext>>,
}

/// A joiner whose `cB` verified and whose `PairFinish` is in flight.
#[doc(hidden)]
pub struct Awaiting {
    keys: PakeKeys,
    origin: OriginContext,
}

impl Joiner {
    #[doc(hidden)]
    pub fn start(input: &PairingInput) -> Result<(Self, v1::PairStartRequest), ClientError> {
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
    #[doc(hidden)]
    pub fn finish_start(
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
#[doc(hidden)]
pub enum Mode2Target {
    Qr(QrRendezvous),
    Typed(TypedRendezvous),
}

/// The typed-code counterpart of [`QrRendezvous`]; its locator unwraps the offer and stays private.
#[doc(hidden)]
pub struct TypedRendezvous {
    coordination_url: String,
    locator: String,
    handle: String,
}

impl Mode2Target {
    #[doc(hidden)]
    pub fn resolve(input: &PairingInput) -> Result<Self, ClientError> {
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
                Ok(Self::Typed(TypedRendezvous {
                    coordination_url: coordination_url.to_owned(),
                    handle: canon::rendezvous_handle(&locator),
                    locator,
                }))
            }
        }
    }

    #[doc(hidden)]
    pub fn coordination_url(&self) -> &str {
        match self {
            Self::Qr(qr) => &qr.coordination_url,
            Self::Typed(typed) => &typed.coordination_url,
        }
    }

    #[doc(hidden)]
    pub fn handle(&self) -> &str {
        match self {
            Self::Qr(qr) => &qr.handle,
            Self::Typed(typed) => &typed.handle,
        }
    }

    /// A typed code cannot check the offer; a substituted origin then gets one guess and fails `cB`.
    #[doc(hidden)]
    pub fn open_offer(&self, wrapped: &[u8]) -> Result<v1::RendezvousOffer, ClientError> {
        match self {
            Self::Qr(qr) => qr.open_offer(wrapped),
            Self::Typed(typed) => open_rendezvous_offer(&typed.locator, &typed.handle, wrapped),
        }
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
#[doc(hidden)]
pub type FinishSender =
    Box<dyn FnMut(v1::PairFinishRequest) -> crate::Rpc<v1::PairFinishResponse> + Send>;

/// Ends a Mode 2 pairing session: `true` once the result authenticated (ack and close), `false` to abandon it.
#[doc(hidden)]
pub type SessionEnd =
    Box<dyn FnOnce(bool) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Keeps [`PendingPair::with_relay_session`] uncallable outside the SDK.
#[doc(hidden)]
pub struct RelaySessionEnd(pub SessionEnd);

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
    #[doc(hidden)]
    pub fn new(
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

    /// Mode 2: the relay `(tunnel_url, origin node key)` this pair ran over and how its session ends.
    #[doc(hidden)]
    pub fn with_relay_session(
        mut self,
        route: (String, [u8; 32]),
        RelaySessionEnd(end): RelaySessionEnd,
    ) -> Self {
        self.coord_route = Some(route);
        self.session_end = Some(end);
        self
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

/// A host-pins record whose signatures verified; `rotation_*` is what `MeshPins` and `RotationPolicy` consume.
#[doc(hidden)]
pub struct VerifiedHostPins {
    pub rotation_record: Vec<u8>,
    pub rotation_signature: Vec<u8>,
}

/// The one check for signed `HostPins` (pairing and `GetHostPins`): env, origin key, and both signatures.
#[doc(hidden)]
pub fn verify_host_pins(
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
mod tests;
