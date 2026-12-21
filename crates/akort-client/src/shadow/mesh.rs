//! F2b · deterministic shadow of S2 pairing, S5 signed forwarding and remote routes.
//!
//! Pairing runs both SPAKE2 roles in-process over the real protobuf messages, so the shadow proves
//! the codecs and key schedule rather than faking them. Errors use the `ClientError` kinds the gRPC
//! path maps the daemon's statuses to.

use std::any::TypeId;
use std::collections::BTreeMap;
use std::sync::Arc;

use akort_mesh::canon::{
    self, DestinationBinding, DeviceCertFields, DeviceReadProofFields, ForwardedCommandFields,
    HostPinsFields, JoinerKind, PairAadFields, SpkiRotationFields,
};
use akort_mesh::noise::StaticKeypair;
use akort_mesh::pake::{self, PakeError, PakeKeys, Role, Spake2};
use ed25519_dalek::SigningKey;
use parking_lot::Mutex;
use prost::Message;
use rand::RngCore;
use zeroize::Zeroizing;

use super::{ShadowBackend, Shared, with_caller_device};
use crate::client::{PairingInput, RemoteRoute};
use crate::mesh::{
    ChannelBinding, DEVICE_KEYS_LEN, DeviceKeys, MAX_SIGNED_TTL_MS, ObservedConnection,
};
use crate::pairing::{FinishSender, Joiner, PendingPair};
use crate::sync::DeviceSigner;
use crate::{ClientError, PairingFailure, v1};

const DEFAULT_SCOPES: [&str; 3] = ["read", "write", "answer"];
const KNOWN_SCOPES: [&str; 6] = [
    "answer",
    "credentials:read",
    "forward",
    "logs",
    "read",
    "write",
];
const DEFAULT_OFFER_TTL_SECS: u32 = 300;
const MAX_OFFER_TTL_SECS: u32 = 3_600;
const CHALLENGE_TTL_MS: u64 = 2 * 60 * 1_000;
const ROTATION_WINDOW_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const MAX_FORWARD_PAYLOAD: usize = 1 << 20;
const OWNER_PRINCIPAL: &str = "principal-owner";

fn not_found(what: &str) -> ClientError {
    ClientError::NotFound(what.to_owned())
}

fn unauthorized(what: &str) -> ClientError {
    ClientError::Unauthorized(what.to_owned())
}

fn invalid(what: &str) -> ClientError {
    ClientError::InvalidArgument(what.to_owned())
}

fn offer_miss() -> ClientError {
    ClientError::Pairing(PairingFailure::NotFound)
}

impl From<PakeError> for ClientError {
    fn from(error: PakeError) -> Self {
        match error {
            PakeError::ConfirmationMismatch => Self::Pairing(PairingFailure::WrongCode),
            PakeError::Aead | PakeError::IdentityElement => Self::Unauthorized(error.to_string()),
            PakeError::Rng => Self::Transport(error.to_string()),
            _ => Self::InvalidArgument(error.to_string()),
        }
    }
}

impl From<canon::CanonError> for ClientError {
    fn from(error: canon::CanonError) -> Self {
        match error {
            canon::CanonError::InvalidSignature
            | canon::CanonError::InvalidPublicKey
            | canon::CanonError::SignerMismatch
            | canon::CanonError::Expired => Self::Unauthorized(error.to_string()),
            _ => Self::InvalidArgument(error.to_string()),
        }
    }
}

fn seed(label: &str, extra: &str) -> [u8; 32] {
    canon::sha256(format!("akort-shadow/{label}/{extra}").as_bytes())
}

fn keys_from_seeds(ed25519: [u8; 32], x25519: [u8; 32]) -> DeviceKeys {
    let mut bytes = Zeroizing::new([0u8; DEVICE_KEYS_LEN]);
    bytes[0] = 1;
    bytes[1..33].copy_from_slice(&ed25519);
    bytes[33..].copy_from_slice(&x25519);
    DeviceKeys::from_bytes(&bytes[..]).expect("shadow device keys are well formed")
}

fn array32(bytes: &[u8], what: &str) -> Result<[u8; 32], ClientError> {
    bytes
        .try_into()
        .map_err(|_| ClientError::InvalidArgument(format!("{what} must be 32 bytes")))
}

fn joiner_kind(kind: Option<i32>) -> Result<JoinerKind, ClientError> {
    match kind.map(v1::PairingJoinerKind::try_from) {
        None | Some(Ok(v1::PairingJoinerKind::Device)) => Ok(JoinerKind::Device),
        Some(Ok(v1::PairingJoinerKind::Daemon)) => Ok(JoinerKind::Daemon),
        Some(Err(_)) => Err(invalid("unknown joiner kind")),
    }
}

fn joiner_kind_wire(kind: JoinerKind) -> i32 {
    match kind {
        JoinerKind::Device => v1::PairingJoinerKind::Device as i32,
        JoinerKind::Daemon => v1::PairingJoinerKind::Daemon as i32,
    }
}

/// The shadow origin's identity; fixed so every run produces the same pins.
struct Origin {
    signing: SigningKey,
    noise: StaticKeypair,
    sealing: StaticKeypair,
    spki: [u8; 32],
}

impl Origin {
    fn new() -> Self {
        Self {
            signing: SigningKey::from_bytes(&seed("origin", "ed25519")),
            noise: StaticKeypair::from_private(Zeroizing::new(seed("origin", "noise"))),
            sealing: StaticKeypair::from_private(Zeroizing::new(seed("origin", "sealing"))),
            spki: seed("origin", "spki"),
        }
    }

    fn ed25519_public(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }
}

enum OfferState {
    Fresh,
    Started {
        attempt_id: String,
        source_binding: [u8; 32],
        keys: Box<PakeKeys>,
    },
    Finishing,
    Consumed,
    Burned,
}

struct Offer {
    offer_id: String,
    locator: String,
    qr_secret: Zeroizing<[u8; pake::QR_SECRET_LEN]>,
    typed_secret: Zeroizing<Vec<u8>>,
    audience: String,
    scopes: Vec<String>,
    expires_at_ms: u64,
    joiner_kind: JoinerKind,
    state: OfferState,
}

struct PairedDevice {
    ed25519_pub: [u8; 32],
    principal_id: String,
    scopes: Vec<String>,
}

struct Challenge {
    device_id: String,
    destination_env_id: String,
    expires_at_ms: u64,
}

#[derive(Default)]
struct HostState {
    counter: u64,
    offers: BTreeMap<String, Offer>,
    devices: BTreeMap<String, PairedDevice>,
    challenges: BTreeMap<Vec<u8>, Challenge>,
    routes: BTreeMap<String, Vec<crate::client::RouteHop>>,
    device_keys: BTreeMap<String, Arc<DeviceKeys>>,
}

impl HostState {
    fn next_id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("shadow-{prefix}-{}", self.counter)
    }

    fn offer_for_start(&self, start: &v1::PairStartRequest) -> Option<String> {
        match start.offer.as_ref()? {
            v1::pair_start_request::Offer::OfferId(id) => Some(id.clone()),
            v1::pair_start_request::Offer::Locator(locator) => {
                let locator = pake::parse_locator(locator).ok()?;
                self.offers
                    .values()
                    .find(|offer| offer.locator == locator)
                    .map(|offer| offer.offer_id.clone())
            }
        }
    }
}

/// The shadow host's pairing, device and route state; one per simulated host.
pub(crate) struct MeshHost {
    origin: Origin,
    state: Mutex<HostState>,
}

impl MeshHost {
    pub(crate) fn new() -> Self {
        Self {
            origin: Origin::new(),
            state: Mutex::new(HostState::default()),
        }
    }

    pub(crate) fn is_paired(&self, device_id: &str) -> bool {
        self.state.lock().devices.contains_key(device_id)
    }

    /// Drops a mesh-paired device so its cert stops authorizing anything.
    pub(crate) fn revoke(&self, device_id: &str) {
        self.state.lock().devices.remove(device_id);
    }
}

/// Everything the AAD and `PairingContext` carry about an offer.
struct OfferView<'a> {
    offer: &'a Offer,
    origin_env_id: &'a str,
    origin: &'a Origin,
}

impl OfferView<'_> {
    fn aad(&self, binding: &[u8; 32]) -> canon::CanonicalMessage {
        let scopes: Vec<&str> = self.offer.scopes.iter().map(String::as_str).collect();
        canon::pair_aad(&PairAadFields {
            offer_id: &self.offer.offer_id,
            origin_env_id: self.origin_env_id,
            origin_ed25519_pub: &self.origin.ed25519_public(),
            origin_noise_x25519_pub: &self.origin.noise.public,
            origin_sealing_x25519_pub: &self.origin.sealing.public,
            tls_spki_sha256: &self.origin.spki,
            audience: &self.offer.audience,
            scopes: &scopes,
            expires_at_ms: self.offer.expires_at_ms,
            joiner_kind: self.offer.joiner_kind,
            path_binding: binding,
        })
    }

    fn context(&self) -> v1::PairingContext {
        v1::PairingContext {
            offer_id: self.offer.offer_id.clone(),
            origin_env_id: self.origin_env_id.to_owned(),
            origin_ed25519_pub: self.origin.ed25519_public().to_vec(),
            origin_noise_x25519_pub: self.origin.noise.public.to_vec(),
            origin_sealing_x25519_pub: self.origin.sealing.public.to_vec(),
            origin_direct_spki: self.origin.spki.to_vec(),
            audience: self.offer.audience.clone(),
            scopes: self.offer.scopes.clone(),
            expires_at_ms: self.offer.expires_at_ms,
            joiner_kind: Some(joiner_kind_wire(self.offer.joiner_kind)),
        }
    }
}

impl Shared {
    fn clock(&self) -> (String, u64) {
        let world = self.world.lock();
        (
            world.env_id.clone(),
            world.now.timestamp_millis().max(0) as u64,
        )
    }

    pub(crate) fn create_pairing_offer(
        &self,
        request: v1::CreatePairingOfferRequest,
    ) -> Result<v1::CreatePairingOfferResponse, ClientError> {
        let (env_id, now) = self.clock();
        let mut scopes: Vec<String> = if request.requested_scopes.is_empty() {
            DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect()
        } else {
            request.requested_scopes
        };
        if let Some(unknown) = scopes.iter().find(|s| !KNOWN_SCOPES.contains(&s.as_str())) {
            return Err(ClientError::InvalidArgument(format!(
                "unknown scope `{unknown}`"
            )));
        }
        scopes.sort_unstable();
        scopes.dedup();
        let ttl = request.ttl_secs.unwrap_or(DEFAULT_OFFER_TTL_SECS);
        if ttl == 0 || ttl > MAX_OFFER_TTL_SECS {
            return Err(ClientError::InvalidArgument(format!(
                "ttl_secs must be in 1..={MAX_OFFER_TTL_SECS}"
            )));
        }
        let kind = joiner_kind(request.joiner_kind)?;
        let origin = &self.mesh.origin;
        let mut host = self.mesh.state.lock();
        let typed = loop {
            let typed = pake::TypedCode::generate()?;
            if !host.offers.values().any(|offer| {
                offer.locator == typed.locator
                    && !matches!(offer.state, OfferState::Burned | OfferState::Consumed)
            }) {
                break typed;
            }
        };
        let offer_id = host.next_id("offer");
        let expires_at_ms = now + u64::from(ttl) * 1_000;
        let qr_secret = pake::generate_qr_secret()?;
        let typed_code = pake::format_typed_code(&typed)?;
        let offer = Offer {
            offer_id: offer_id.clone(),
            locator: typed.locator.clone(),
            qr_secret: qr_secret.clone(),
            typed_secret: typed.secret.clone(),
            audience: request.audience.clone(),
            scopes: scopes.clone(),
            expires_at_ms,
            joiner_kind: kind,
            state: OfferState::Fresh,
        };
        let wire = v1::PairingOffer {
            offer_id: offer_id.clone(),
            origin_env_id: env_id.clone(),
            origin_ed25519_pub: origin.ed25519_public().to_vec(),
            origin_x25519_pub: origin.noise.public.to_vec(),
            tls_spki_sha256: hex_lower(&origin.spki),
            audience: request.audience,
            allowed_scopes: scopes,
            expires_at: Some(canon::timestamp_from_ms(expires_at_ms)?),
            spake2_salt: pake::pake_salt_qr(&offer_id),
            origin_sealing_x25519_pub: origin.sealing.public.to_vec(),
            locator: typed.locator,
        };
        let qr = v1::PairingQr {
            offer_id: offer_id.clone(),
            origin_env_id: env_id,
            origin_ed25519_pub: origin.ed25519_public().to_vec(),
            origin_noise_x25519_pub: origin.noise.public.to_vec(),
            origin_sealing_x25519_pub: origin.sealing.public.to_vec(),
            tls_spki_sha256: origin.spki.to_vec(),
            coordination_url: None,
            origin_node_pub: None,
            secret: qr_secret.to_vec(),
            locator: None,
        };
        host.offers.insert(offer_id, offer);
        Ok(v1::CreatePairingOfferResponse {
            offer: Some(wire),
            secret: qr_secret.to_vec(),
            typed_code,
            qr: Some(qr),
            rendezvous_handle: None,
        })
    }

    /// Origin `PairStart`: only a live `Fresh` offer starts, and it leaves `Fresh` before `pB` exists.
    fn origin_pair_start(
        &self,
        binding: [u8; 32],
        request: v1::PairStartRequest,
    ) -> Result<v1::PairStartResponse, ClientError> {
        let (env_id, now) = self.clock();
        let by_qr = matches!(
            request.offer,
            Some(v1::pair_start_request::Offer::OfferId(_))
        );
        let mut host = self.mesh.state.lock();
        let offer_id = host.offer_for_start(&request).ok_or_else(offer_miss)?;
        let attempt_id = host.next_id("attempt");
        let offer = host.offers.get_mut(&offer_id).ok_or_else(offer_miss)?;
        if !matches!(offer.state, OfferState::Fresh) || now >= offer.expires_at_ms {
            return Err(offer_miss());
        }
        offer.state = OfferState::Burned;
        let (secret, salt): (&[u8], Vec<u8>) = if by_qr {
            (&offer.qr_secret[..], pake::pake_salt_qr(&offer.offer_id))
        } else {
            (
                &offer.typed_secret[..],
                pake::pake_salt_typed(&offer.locator),
            )
        };
        let w = pake::password_scalar(secret, &salt)?;
        let (spake, p_b) = Spake2::start(Role::Origin, &w)?;
        let view = OfferView {
            offer,
            origin_env_id: &env_id,
            origin: &self.mesh.origin,
        };
        let keys = spake.finish(
            &pake::identity_a(offer.joiner_kind),
            &pake::identity_b(&env_id),
            &request.p_a,
            &view.aad(&binding),
        )?;
        let response = v1::PairStartResponse {
            attempt_id: attempt_id.clone(),
            p_b,
            c_b: keys.confirm_mine.to_vec(),
            context: Some(view.context()),
        };
        offer.state = OfferState::Started {
            attempt_id,
            source_binding: binding,
            keys: Box::new(keys),
        };
        Ok(response)
    }

    /// Origin `PairFinish`: claims `Started → Finishing` before any MAC or AEAD work.
    fn origin_pair_finish(
        &self,
        binding: [u8; 32],
        request: v1::PairFinishRequest,
    ) -> Result<v1::PairFinishResponse, ClientError> {
        let (env_id, now) = self.clock();
        let mut host = self.mesh.state.lock();
        let offer = host
            .offers
            .get_mut(&request.offer_id)
            .ok_or_else(offer_miss)?;
        let claimable = match &offer.state {
            OfferState::Started {
                attempt_id,
                source_binding,
                ..
            } => *attempt_id == request.attempt_id && *source_binding == binding,
            _ => false,
        };
        if claimable && now >= offer.expires_at_ms {
            offer.state = OfferState::Burned;
            return Err(ClientError::Pairing(PairingFailure::Expired));
        }
        if !claimable {
            return Err(offer_miss());
        }
        let OfferState::Started { keys, .. } =
            std::mem::replace(&mut offer.state, OfferState::Finishing)
        else {
            return Err(offer_miss());
        };
        let outcome = self.finish_claimed(&mut host, &env_id, now, &request, &keys);
        let offer = host
            .offers
            .get_mut(&request.offer_id)
            .ok_or_else(offer_miss)?;
        match outcome {
            Ok(result) => {
                offer.state = OfferState::Consumed;
                Ok(v1::PairFinishResponse {
                    result_ciphertext: keys
                        .take_sealer()
                        .and_then(|sealer| sealer.seal(&result.encode_to_vec()))
                        .map(|sealed| sealed.into_bytes())?,
                })
            }
            Err(error) => {
                offer.state = OfferState::Burned;
                Err(error)
            }
        }
    }

    fn finish_claimed(
        &self,
        host: &mut HostState,
        env_id: &str,
        now: u64,
        request: &v1::PairFinishRequest,
        keys: &PakeKeys,
    ) -> Result<v1::PairingResult, ClientError> {
        keys.verify_peer_confirmation(&request.c_a)?;
        let join = v1::PairingJoin::decode(&keys.open_from_peer(&request.join_ciphertext)?[..])
            .map_err(|_| invalid("malformed pairing join"))?;
        let identity = join.device.ok_or_else(|| invalid("join names no device"))?;
        let (offer_kind, scopes) = {
            let offer = &host.offers[&request.offer_id];
            (offer.joiner_kind, offer.scopes.clone())
        };
        if joiner_kind(join.joiner_kind)? != offer_kind {
            return Err(unauthorized("joiner kind differs from the offer"));
        }
        let ed25519_pub = array32(&join.ed25519_pub, "ed25519_pub")?;
        let x25519_pub = array32(&join.noise_x25519_pub, "noise_x25519_pub")?;
        if identity.device_id.is_empty() || join.principal_id.is_empty() {
            return Err(invalid("join needs a device id and principal"));
        }
        if host.devices.contains_key(&identity.device_id) {
            return Err(ClientError::Conflict(format!(
                "device `{}` is already paired",
                identity.device_id
            )));
        }
        let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
        let cert_fields = DeviceCertFields {
            device_id: &identity.device_id,
            principal_id: &join.principal_id,
            issuer_env_id: env_id,
            ed25519_pub: &ed25519_pub,
            x25519_pub: &x25519_pub,
            scopes: scope_refs,
            issued_at_ms: now,
        };
        let signature = canon::sign(&self.mesh.origin.signing, &canon::device_cert(&cert_fields));
        let cert = v1::DeviceCert {
            device_id: identity.device_id.clone(),
            principal_id: join.principal_id.clone(),
            issuer_env_id: env_id.to_owned(),
            ed25519_pub: ed25519_pub.to_vec(),
            x25519_pub: x25519_pub.to_vec(),
            scopes: scopes.clone(),
            issued_at_ms: now,
            issuer_ed25519_sig: signature.to_vec(),
        };
        host.devices.insert(
            identity.device_id,
            PairedDevice {
                ed25519_pub,
                principal_id: join.principal_id,
                scopes,
            },
        );
        Ok(v1::PairingResult {
            cert: Some(cert),
            bearer: None,
            host_pins: Some(self.host_pins_at(env_id, now)?),
        })
    }

    fn host_pins_at(&self, env_id: &str, now: u64) -> Result<v1::HostPins, ClientError> {
        let origin = &self.mesh.origin;
        let rotation = SpkiRotationFields {
            env_id,
            rotation_seq: 1,
            current_spki: &origin.spki,
            current_not_after_ms: now + ROTATION_WINDOW_MS,
            next_spki: None,
            next_not_before_ms: 0,
            issued_at_ms: now,
        };
        let rotation_sig = canon::sign(&origin.signing, &canon::spki_rotation(&rotation));
        let ed25519_pub = origin.ed25519_public();
        let pins_sig = canon::sign(
            &origin.signing,
            &canon::host_pins(&HostPinsFields {
                env_id,
                ed25519_pub: &ed25519_pub,
                noise_x25519_pub: &origin.noise.public,
                sealing_x25519_pub: &origin.sealing.public,
                origin_direct_spki: &origin.spki,
                spki_rotation: rotation,
                spki_rotation_sig: &rotation_sig,
                issued_at_ms: now,
            }),
        );
        Ok(v1::HostPins {
            env_id: env_id.to_owned(),
            ed25519_pub: ed25519_pub.to_vec(),
            noise_x25519_pub: origin.noise.public.to_vec(),
            sealing_x25519_pub: origin.sealing.public.to_vec(),
            origin_direct_spki: origin.spki.to_vec(),
            spki_rotation: Some(v1::SpkiRotationRecord {
                env_id: env_id.to_owned(),
                rotation_seq: 1,
                current_spki: origin.spki.to_vec(),
                current_not_after_ms: now + ROTATION_WINDOW_MS,
                next_spki: None,
                next_not_before_ms: 0,
                issued_at_ms: now,
                origin_ed25519_sig: rotation_sig.to_vec(),
            }),
            issued_at_ms: now,
            origin_ed25519_sig: pins_sig.to_vec(),
        })
    }

    pub(crate) fn get_host_pins(
        &self,
        _request: v1::GetHostPinsRequest,
    ) -> Result<v1::GetHostPinsResponse, ClientError> {
        let (env_id, now) = self.clock();
        Ok(v1::GetHostPinsResponse {
            pins: Some(self.host_pins_at(&env_id, now)?),
        })
    }

    /// Joiner side up to a verified `cB`: SPAKE2 runs in-process over the RPC messages, and nothing is
    /// enrolled until the returned pairing is finished.
    pub(crate) fn pair_begin(
        self: &Arc<Self>,
        device_id: &str,
        device: Arc<DeviceKeys>,
        input: PairingInput,
    ) -> Result<PendingPair, ClientError> {
        if let PairingInput::TypedCode { address, .. } = &input
            && address.trim().is_empty()
        {
            return Err(invalid("typed pairing needs the host address"));
        }
        let (env_id, now) = self.clock();
        let signer = DeviceSigner::new(device, device_id, OWNER_PRINCIPAL, env_id);
        let (joiner, start) = Joiner::start(&input)?;
        // Stands in for the pairing channel both ends observe: a TLS exporter and the origin's leaf.
        let mut binding = [0u8; 32];
        rand::rng().fill_bytes(&mut binding);
        let started = self.origin_pair_start(binding, start)?;
        let connection = ObservedConnection {
            binding: ChannelBinding::TlsExporter(binding),
            spki_sha256: Some(self.mesh.origin.spki),
        };
        let finish_start = match joiner.finish_start(&started, connection, &signer, now) {
            Ok(finished) => finished,
            Err(error) => {
                if let Some(context) = &started.context
                    && let Some(offer) = self.mesh.state.lock().offers.get_mut(&context.offer_id)
                {
                    offer.state = OfferState::Burned;
                }
                return Err(error);
            }
        };
        let shared = self.clone();
        let send: FinishSender = Box::new(move |request| {
            let shared = shared.clone();
            Box::pin(async move { shared.origin_pair_finish(binding, request) })
        });
        // Offer expiry is the shadow clock's, which only the origin side reads.
        Ok(PendingPair::new(finish_start, signer, send, || 0))
    }

    pub(crate) fn forward_signed_command(
        &self,
        envelope: v1::ForwardedCommandEnvelope,
    ) -> Result<v1::Receipt, ClientError> {
        let (env_id, now) = self.clock();
        if envelope.command_payload.len() > MAX_FORWARD_PAYLOAD {
            return Err(invalid("command payload exceeds 1 MiB"));
        }
        let expires_at_ms = canon::timestamp_ms(
            envelope
                .expires_at
                .as_ref()
                .ok_or_else(|| invalid("envelope has no expiry"))?,
        )?;
        if expires_at_ms > now.saturating_add(MAX_SIGNED_TTL_MS) {
            return Err(invalid("expires_at is more than 5 minutes ahead"));
        }
        canon::check_unexpired(now, expires_at_ms)?;
        if envelope.target_env_id != env_id {
            return Err(not_found("environment is not served by this host"));
        }
        let device = {
            let host = self.mesh.state.lock();
            host.devices.get(&envelope.device_id).map(|device| {
                (
                    device.ed25519_pub,
                    device.principal_id.clone(),
                    device.scopes.clone(),
                )
            })
        };
        let (device_pub, principal_id, scopes) =
            device.ok_or_else(|| unauthorized("device is unknown or revoked"))?;
        let in_scope = |scope: &str| scopes.iter().any(|s| s == scope);
        // Mirrors the destination: the method decides the scope (`answer` for AnswerRequest, else `write`).
        let required = if envelope.method.ends_with("/AnswerRequest") {
            "answer"
        } else {
            "write"
        };
        if principal_id != envelope.principal_id
            || !in_scope("forward")
            || envelope.operation_scope != required
            || !in_scope(required)
        {
            return Err(unauthorized(
                "device certificate does not allow this forward",
            ));
        }
        let message = canon::forwarded_command(&ForwardedCommandFields {
            device_id: &envelope.device_id,
            principal_id: &envelope.principal_id,
            target_env_id: &envelope.target_env_id,
            method: &envelope.method,
            payload: &envelope.command_payload,
            client_request_id: &envelope.client_request_id,
            owner_epoch: envelope.owner_epoch,
            dispatch_fence: envelope.dispatch_fence,
            operation_scope: &envelope.operation_scope,
            expires_at_ms,
        });
        canon::verify(&device_pub, &message, &envelope.device_ed25519_sig)?;
        if canon::sha256(&envelope.command_payload)[..] != envelope.canonical_command_sha256[..] {
            return Err(unauthorized("command digest does not match the payload"));
        }
        if !is_forwardable(&envelope.method) {
            return Err(unauthorized(
                "forwarded method is not a forwardable command",
            ));
        }
        let probe = MetaProbe::decode(&envelope.command_payload[..])
            .ok()
            .and_then(|probe| probe.meta)
            .ok_or_else(|| invalid("forwarded command carries no meta"))?;
        let target = probe.target.as_ref();
        if probe.client_request_id != envelope.client_request_id
            || probe.device_id != envelope.device_id
            || target.map(|t| (t.environment_id.as_str(), t.owner_epoch))
                != Some((envelope.target_env_id.as_str(), envelope.owner_epoch))
            || envelope.meta.as_ref().is_some_and(|meta| *meta != probe)
        {
            return Err(invalid("payload meta differs from the signed envelope"));
        }
        self.check_fences(target, &envelope)?;
        with_caller_device(&envelope.device_id, || {
            self.dispatch_forwarded(&envelope.method, &envelope.command_payload)
        })
    }

    /// The daemon's `check_fences`: the signed `owner_epoch` is the target mission's current one, and a
    /// command carries the lane's active dispatch fence, or 0 when it has none. Shadow models no remote
    /// dispatches, so every lane is undispatched here.
    fn check_fences(
        &self,
        target: Option<&v1::Target>,
        envelope: &v1::ForwardedCommandEnvelope,
    ) -> Result<(), ClientError> {
        let non_empty = |value: Option<&String>| value.filter(|v| !v.is_empty()).cloned();
        let world = self.world.lock();
        let lane = target.and_then(|t| non_empty(t.node_id.as_ref()));
        let mission = target
            .and_then(|t| non_empty(t.mission_id.as_ref()))
            .or_else(|| {
                lane.as_ref()
                    .and_then(|lane| world.nodes.get(lane).map(|n| n.mission_id.clone()))
            });
        if mission
            .as_deref()
            .and_then(|id| world.missions.get(id))
            .is_some_and(|rec| rec.owner_epoch != envelope.owner_epoch)
        {
            return Err(unauthorized("forwarded command owner_epoch is stale"));
        }
        if envelope.dispatch_fence != 0 {
            return Err(unauthorized(
                "forwarded command dispatch_fence is not current",
            ));
        }
        Ok(())
    }

    pub(crate) fn issue_read_challenge(
        &self,
        request: v1::IssueReadChallengeRequest,
    ) -> Result<v1::IssueReadChallengeResponse, ClientError> {
        let (env_id, now) = self.clock();
        if request.destination_env_id != env_id {
            return Err(not_found("environment is not served by this host"));
        }
        let mut host = self.mesh.state.lock();
        if !host.devices.contains_key(&request.device_id) {
            return Err(unauthorized("device is unknown or revoked"));
        }
        host.challenges.retain(|_, c| c.expires_at_ms > now);
        let mut nonce = [0u8; 32];
        rand::rng().fill_bytes(&mut nonce);
        let expires_at_ms = now + CHALLENGE_TTL_MS;
        host.challenges.insert(
            nonce.to_vec(),
            Challenge {
                device_id: request.device_id.clone(),
                destination_env_id: request.destination_env_id.clone(),
                expires_at_ms,
            },
        );
        Ok(v1::IssueReadChallengeResponse {
            challenge: Some(v1::ReadChallenge {
                nonce: nonce.to_vec(),
                device_id: request.device_id,
                destination_env_id: request.destination_env_id,
                expires_at: Some(canon::timestamp_from_ms(expires_at_ms)?),
            }),
        })
    }

    /// Destination read-proof check: signature, `h_cd(DestChallenge)` binding, then one atomic challenge consume.
    fn consume_read_proof(&self, proof: &v1::DeviceReadProof) -> Result<(), ClientError> {
        let (env_id, now) = self.clock();
        if proof.destination_env_id != env_id {
            return Err(unauthorized("read proof names another destination"));
        }
        let expires_at_ms = canon::timestamp_ms(
            proof
                .expires_at
                .as_ref()
                .ok_or_else(|| invalid("proof has no expiry"))?,
        )?;
        let issued_at_ms = canon::timestamp_ms(
            proof
                .issued_at
                .as_ref()
                .ok_or_else(|| invalid("proof has no issue time"))?,
        )?;
        canon::check_unexpired(now, expires_at_ms)?;
        let request_sha256 = array32(&proof.request_sha256, "request_sha256")?;
        let scope_digest = array32(&proof.interest_scope_digest, "interest_scope_digest")?;
        let binding = array32(&proof.channel_binding_hash, "channel_binding_hash")?;
        let mut host = self.mesh.state.lock();
        let device = host
            .devices
            .get(&proof.device_id)
            .filter(|device| device.principal_id == proof.principal_id)
            .ok_or_else(|| unauthorized("device is unknown or revoked"))?;
        let message = canon::device_read_proof(&DeviceReadProofFields {
            device_id: &proof.device_id,
            principal_id: &proof.principal_id,
            destination_env_id: &proof.destination_env_id,
            method: &proof.method,
            request_sha256: &request_sha256,
            subscription_id: proof.subscription_id.as_deref(),
            interest_scope_digest: &scope_digest,
            channel_binding_hash: &binding,
            read_nonce: &proof.read_nonce,
            issued_at_ms,
            expires_at_ms,
        });
        canon::verify(&device.ed25519_pub, &message, &proof.device_ed25519_sig)?;
        if binding != canon::h_cd(DestinationBinding::DestChallenge(&proof.read_nonce)) {
            return Err(unauthorized("proof is not bound to its read challenge"));
        }
        let live = host.challenges.get(&proof.read_nonce).is_some_and(|c| {
            c.device_id == proof.device_id
                && c.destination_env_id == proof.destination_env_id
                && c.expires_at_ms > now
        });
        if !live {
            return Err(unauthorized("read challenge is unknown, used or expired"));
        }
        host.challenges.remove(&proof.read_nonce);
        Ok(())
    }

    pub(crate) fn set_remote_route(&self, route: RemoteRoute) -> Result<(), ClientError> {
        let mut seen = Vec::new();
        for hop in &route.hops {
            if hop.endpoint.trim().is_empty() || seen.contains(&(hop.kind, &hop.endpoint)) {
                return Err(invalid("route hops need distinct, non-empty endpoints"));
            }
            seen.push((hop.kind, &hop.endpoint));
        }
        if route.env_id.is_empty() || route.hops.is_empty() {
            return Err(invalid("a route names an environment and at least one hop"));
        }
        self.mesh
            .state
            .lock()
            .routes
            .insert(route.env_id, route.hops);
        Ok(())
    }
}

/// Tag 1 is `meta` in every command request; unrelated fields are skipped by protobuf decoding.
#[derive(Clone, PartialEq, prost::Message)]
struct MetaProbe {
    #[prost(message, optional, tag = "1")]
    meta: Option<v1::CommandMeta>,
}

/// The daemon's `mesh::forward` allowlist; Owner-only, wave/scope and tab-binding commands stay local.
const FORWARDABLE_METHODS: [&str; 38] = [
    "/akort.v1.MissionService/StageBatch",
    "/akort.v1.MissionService/CreateProject",
    "/akort.v1.MissionService/PreviewImport",
    "/akort.v1.MissionService/StageImport",
    "/akort.v1.MissionService/CommitImport",
    "/akort.v1.MissionService/CancelImport",
    "/akort.v1.MissionService/RemoveImport",
    "/akort.v1.MissionService/CreateMission",
    "/akort.v1.MissionService/ArchiveMission",
    "/akort.v1.MissionService/RenameMission",
    "/akort.v1.MissionService/RegenerateMissionTitle",
    "/akort.v1.MissionService/ClearContext",
    "/akort.v1.MissionService/Send",
    "/akort.v1.MissionService/Queue",
    "/akort.v1.MissionService/EditQueue",
    "/akort.v1.MissionService/Steer",
    "/akort.v1.MissionService/AnswerRequest",
    "/akort.v1.MissionService/UpdateStage",
    "/akort.v1.MissionService/UpdateTodo",
    "/akort.v1.MissionService/AskParent",
    "/akort.v1.MissionService/Escalate",
    "/akort.v1.MissionService/SetPermissions",
    "/akort.v1.TreeService/Spawn",
    "/akort.v1.TreeService/StopAgent",
    "/akort.v1.TreeService/StopSubtree",
    "/akort.v1.TreeService/StopAll",
    "/akort.v1.TreeService/ResumeAgent",
    "/akort.v1.TreeService/RestartAgent",
    "/akort.v1.TreeService/PauseTree",
    "/akort.v1.TreeService/ResumeTree",
    "/akort.v1.TreeService/SetWatcher",
    "/akort.v1.TreeService/KillProcess",
    "/akort.v1.PlanService/EditNode",
    "/akort.v1.PlanService/ReviewDelta",
    "/akort.v1.PlanService/RunReady",
    "/akort.v1.PlanService/GrantFiles",
    "/akort.v1.PlanService/AdoptAgent",
    "/akort.v1.PlanService/AttachDesign",
];

fn is_forwardable(method: &str) -> bool {
    FORWARDABLE_METHODS.contains(&method)
}

fn method_path(client: &str, method: &str) -> String {
    let service = client.strip_suffix("Client").unwrap_or(client);
    let name: String = method
        .split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        })
        .collect();
    format!("/akort.v1.{service}/{name}")
}

macro_rules! impl_forward_dispatch {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl Shared {
            fn dispatch_forwarded_core(
                &self,
                method: &str,
                payload: &[u8],
            ) -> Option<Result<v1::Receipt, ClientError>> {
                $($(
                    if method == method_path(stringify!($client), stringify!($method)) {
                        if TypeId::of::<v1::$resp>() != TypeId::of::<v1::Receipt>() {
                            return Some(Err(invalid("method is not a command")));
                        }
                        let request = match v1::$req::decode(payload) {
                            Ok(request) => request,
                            Err(_) => {
                                return Some(Err(invalid(
                                    "payload does not decode under the signed method",
                                )));
                            }
                        };
                        let response = match self.$method(request) {
                            Ok(response) => response,
                            Err(err) => return Some(Err(err)),
                        };
                        let any: &dyn std::any::Any = &response;
                        return Some(
                            any.downcast_ref::<v1::Receipt>()
                                .cloned()
                                .ok_or_else(|| invalid("method is not a command")),
                        );
                    }
                )*)*
                None
            }
        }
    };
}
crate::client::for_each_unary_rpc!(impl_forward_dispatch);

macro_rules! impl_forward_dispatch_extended {
    ($( $module:ident :: $client:ident { $( $trait_method:ident => $rpc_method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl Shared {
            fn dispatch_forwarded_extended(
                &self,
                method: &str,
                payload: &[u8],
            ) -> Option<Result<v1::Receipt, ClientError>> {
                $($(
                    if method == method_path(stringify!($client), stringify!($rpc_method)) {
                        if TypeId::of::<v1::$resp>() != TypeId::of::<v1::Receipt>() {
                            return Some(Err(invalid("method is not a command")));
                        }
                        let request = match v1::$req::decode(payload) {
                            Ok(request) => request,
                            Err(_) => {
                                return Some(Err(invalid(
                                    "payload does not decode under the signed method",
                                )));
                            }
                        };
                        let response = match self.$trait_method(request) {
                            Ok(response) => response,
                            Err(err) => return Some(Err(err)),
                        };
                        let any: &dyn std::any::Any = &response;
                        return Some(
                            any.downcast_ref::<v1::Receipt>()
                                .cloned()
                                .ok_or_else(|| invalid("method is not a command")),
                        );
                    }
                )*)*
                None
            }
        }
    };
}
crate::client::for_each_extended_unary_rpc!(impl_forward_dispatch_extended);

impl Shared {
    /// Applies a verified payload through the shadow's own command path; only `Receipt` RPCs forward.
    fn dispatch_forwarded(&self, method: &str, payload: &[u8]) -> Result<v1::Receipt, ClientError> {
        if let Some(res) = self.dispatch_forwarded_core(method, payload) {
            return res;
        }
        if let Some(res) = self.dispatch_forwarded_extended(method, payload) {
            return res;
        }
        Err(invalid("unknown method"))
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl ShadowBackend {
    /// Pairing up to a verified `cB`, like `GrpcTransport::pair_start`: nothing is enrolled until
    /// `PendingPair::finish`, and dropping it sends nothing.
    pub fn pair_start(&self, input: PairingInput) -> Result<PendingPair, ClientError> {
        self.shared
            .pair_begin(&self.caller_device_id, self.device_keys(), input)
    }

    /// This handle's device identity; derived from the device id unless set with `with_device_keys`.
    pub fn device_keys(&self) -> Arc<DeviceKeys> {
        self.shared
            .mesh
            .state
            .lock()
            .device_keys
            .entry(self.caller_device_id.clone())
            .or_insert_with(|| {
                Arc::new(keys_from_seeds(
                    seed("device", &format!("{}/ed25519", self.caller_device_id)),
                    seed("device", &format!("{}/x25519", self.caller_device_id)),
                ))
            })
            .clone()
    }

    /// Sets the keys this handle's device pairs with; call after `with_device_id`.
    pub fn with_device_keys(self, keys: Arc<DeviceKeys>) -> Self {
        self.shared
            .mesh
            .state
            .lock()
            .device_keys
            .insert(self.caller_device_id.clone(), keys);
        self
    }

    /// The routes the operator set for `env_id`, in the operator's order.
    pub fn remote_route(&self, env_id: &str) -> Option<RemoteRoute> {
        let host = self.shared.mesh.state.lock();
        host.routes.get(env_id).map(|hops| RemoteRoute {
            env_id: env_id.to_owned(),
            hops: hops.clone(),
        })
    }

    /// Destination-side check of a device read proof; consumes its challenge so a replay is refused.
    pub fn consume_read_proof(&self, proof: &v1::DeviceReadProof) -> Result<(), ClientError> {
        self.shared.consume_read_proof(proof)
    }
}

#[cfg(test)]
mod tests {
    use akort_mesh::canon::ForwardedCommandFields;

    use super::*;
    use crate::client::{AkortClient, RouteHop, RouteKind};
    use crate::mesh::sign_forwarded_fields;
    use crate::shadow::ShadowBackend;

    fn backend() -> ShadowBackend {
        ShadowBackend::atlas().0
    }

    async fn offer(client: &ShadowBackend) -> v1::CreatePairingOfferResponse {
        client
            .create_pairing_offer(v1::CreatePairingOfferRequest {
                requested_scopes: vec!["read".into(), "write".into(), "forward".into()],
                ..Default::default()
            })
            .await
            .expect("offer")
    }

    #[tokio::test]
    async fn qr_pairing_returns_a_cert_and_pins_the_origin_signed() {
        let client = backend();
        let created = offer(&client).await;
        let qr = created.qr.clone().unwrap();
        let result = client
            .pair_with_offer(PairingInput::Qr(qr.clone()))
            .await
            .unwrap();
        let cert = result.cert.unwrap();
        assert_eq!(cert.ed25519_pub, client.device_keys().ed25519_public());
        assert_eq!(cert.scopes, ["forward", "read", "write"]);
        crate::pairing::verify_host_pins(
            &result.host_pins.unwrap(),
            &qr.origin_ed25519_pub.as_slice().try_into().unwrap(),
            &qr.origin_env_id,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn finish_with_another_channel_binding_or_attempt_is_not_found() {
        let (client, _) = ShadowBackend::atlas();
        let created = offer(&client).await;
        let qr = created.qr.unwrap();
        let w = pake::password_scalar(&qr.secret, &pake::pake_salt_qr(&qr.offer_id)).unwrap();
        let (_spake, p_a) = Spake2::start(Role::Joiner, &w).unwrap();
        let binding = [3u8; 32];
        let started = client
            .shared
            .origin_pair_start(
                binding,
                v1::PairStartRequest {
                    offer: Some(v1::pair_start_request::Offer::OfferId(qr.offer_id.clone())),
                    p_a,
                },
            )
            .unwrap();
        for (binding, attempt_id) in [
            ([4u8; 32], started.attempt_id.clone()),
            (binding, "someone-else".to_owned()),
        ] {
            let result = client.shared.origin_pair_finish(
                binding,
                v1::PairFinishRequest {
                    offer_id: qr.offer_id.clone(),
                    attempt_id,
                    ..Default::default()
                },
            );
            assert!(matches!(
                result,
                Err(ClientError::Pairing(PairingFailure::NotFound))
            ));
        }
    }

    #[tokio::test]
    async fn offers_expire_with_the_shadow_clock() {
        let (client, controls) = ShadowBackend::atlas();
        let created = client
            .create_pairing_offer(v1::CreatePairingOfferRequest {
                ttl_secs: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        controls
            .inject(crate::ScenarioInput::AdvanceClock { seconds: 2 })
            .await
            .unwrap();
        let result = client
            .pair_with_offer(PairingInput::Qr(created.qr.unwrap()))
            .await;
        assert!(matches!(
            result,
            Err(ClientError::Pairing(PairingFailure::NotFound))
        ));
    }

    #[tokio::test]
    async fn forward_requires_a_signature_the_device_cert_and_the_forward_scope() {
        let client = backend();
        let created = offer(&client).await;
        client
            .pair_with_offer(PairingInput::Qr(created.qr.unwrap()))
            .await
            .unwrap();
        let keys = client.device_keys();
        let payload = b"not a protobuf command".to_vec();
        let fields = ForwardedCommandFields {
            device_id: client.caller_device_id(),
            principal_id: OWNER_PRINCIPAL,
            target_env_id: crate::shadow::atlas::ENV_LOCAL,
            method: "/akort.v1.MissionService/Send",
            payload: &payload,
            client_request_id: "req-1",
            owner_epoch: 0,
            dispatch_fence: 0,
            operation_scope: "write",
            expires_at_ms: client.shared.clock().1 + 60_000,
        };
        let envelope =
            sign_forwarded_fields(&keys, &fields, None, client.shared.clock().1).unwrap();
        let mut forged = envelope.clone();
        forged.command_payload.push(0);
        assert!(matches!(
            client.forward_signed_command(forged).await,
            Err(ClientError::Unauthorized(_))
        ));
        // A valid signature over a payload that is not a command is a shape error, not a pass.
        assert!(matches!(
            client.forward_signed_command(envelope).await,
            Err(ClientError::InvalidArgument(_))
        ));
    }

    /// Parity with the daemon's `check_fences`: the mission's current `owner_epoch`, and fence 0 on an undispatched lane.
    #[tokio::test]
    async fn forward_requires_the_current_owner_epoch_and_dispatch_fence() {
        use crate::shadow::atlas::{ENV_LOCAL, MISSION_LIVE};
        let client = backend();
        let created = offer(&client).await;
        client
            .pair_with_offer(PairingInput::Qr(created.qr.unwrap()))
            .await
            .unwrap();
        let signer = crate::DeviceSigner::new(
            client.device_keys(),
            client.caller_device_id(),
            OWNER_PRINCIPAL,
            ENV_LOCAL,
        );
        let now = client.shared.clock().1;
        let pause = |request_id: &str, owner_epoch: u64| {
            crate::Command::PauseTree(v1::PauseTreeRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: request_id.into(),
                    device_id: client.caller_device_id().into(),
                    target: Some(v1::Target {
                        environment_id: ENV_LOCAL.into(),
                        mission_id: Some(MISSION_LIVE.into()),
                        owner_epoch,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })
        };
        let options = |dispatch_fence| crate::mesh::ForwardOptions {
            operation_scope: "write",
            dispatch_fence,
            expires_at_ms: now + 60_000,
        };
        let sign = |command: &crate::Command, fence| {
            crate::mesh::sign_forwarded_command(&signer, command, options(fence), now).unwrap()
        };
        for (name, envelope) in [
            (
                "stale owner_epoch",
                sign(&pause(&akort_proto::new_request_id(), 2), 0),
            ),
            (
                "unset owner_epoch",
                sign(&pause(&akort_proto::new_request_id(), 0), 0),
            ),
            (
                "fence on an undispatched lane",
                sign(&pause(&akort_proto::new_request_id(), 1), 3),
            ),
        ] {
            let refused = client.forward_signed_command(envelope).await;
            assert!(
                matches!(refused, Err(ClientError::Unauthorized(_))),
                "{name}: {refused:?}"
            );
        }
        client
            .forward_signed_command(sign(&pause(&akort_proto::new_request_id(), 1), 0))
            .await
            .expect("the current owner epoch with fence 0 is accepted");
    }

    #[tokio::test]
    async fn forward_needs_the_scope_its_method_requires_and_stops_on_revoke() {
        use crate::shadow::atlas::{ENV_LOCAL, MISSION_LIVE};
        let client = backend();
        let created = offer(&client).await;
        client
            .pair_with_offer(PairingInput::Qr(created.qr.unwrap()))
            .await
            .unwrap();
        let signer = crate::DeviceSigner::new(
            client.device_keys(),
            client.caller_device_id(),
            OWNER_PRINCIPAL,
            ENV_LOCAL,
        );
        let now = client.shared.clock().1;
        let pause = crate::Command::PauseTree(v1::PauseTreeRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                device_id: client.caller_device_id().into(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    mission_id: Some(MISSION_LIVE.into()),
                    owner_epoch: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        });
        let sign = |scope| {
            crate::mesh::sign_forwarded_command(
                &signer,
                &pause,
                crate::mesh::ForwardOptions {
                    operation_scope: scope,
                    dispatch_fence: 0,
                    expires_at_ms: now + 60_000,
                },
                now,
            )
            .unwrap()
        };
        let read_scoped = client.forward_signed_command(sign("read")).await;
        assert!(
            matches!(read_scoped, Err(ClientError::Unauthorized(_))),
            "a granted `read` scope never authorizes a write: {read_scoped:?}"
        );
        let receipt = revoke_in(&client, ENV_LOCAL).await;
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
        let revoked = client.forward_signed_command(sign("write")).await;
        assert!(
            matches!(revoked, Err(ClientError::Unauthorized(_))),
            "a revoked device cannot forward: {revoked:?}"
        );
    }

    async fn revoke_in(client: &ShadowBackend, environment_id: &str) -> v1::Receipt {
        client
            .revoke_device(v1::RevokeDeviceRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: akort_proto::new_request_id(),
                    device_id: client.caller_device_id().into(),
                    target: Some(v1::Target {
                        environment_id: environment_id.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                device_id: client.caller_device_id().into(),
            })
            .await
            .expect("revoke returns a receipt")
    }

    #[tokio::test]
    async fn a_rejected_revoke_keeps_the_mesh_cert_and_forwarding() {
        use crate::shadow::atlas::{ENV_LOCAL, MISSION_LIVE};
        let client = backend();
        let created = offer(&client).await;
        client
            .pair_with_offer(PairingInput::Qr(created.qr.unwrap()))
            .await
            .unwrap();
        let signer = crate::DeviceSigner::new(
            client.device_keys(),
            client.caller_device_id(),
            OWNER_PRINCIPAL,
            ENV_LOCAL,
        );
        let now = client.shared.clock().1;
        let pause = crate::Command::PauseTree(v1::PauseTreeRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                device_id: client.caller_device_id().into(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    mission_id: Some(MISSION_LIVE.into()),
                    owner_epoch: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        });
        let envelope = crate::mesh::sign_forwarded_command(
            &signer,
            &pause,
            crate::mesh::ForwardOptions {
                operation_scope: "write",
                dispatch_fence: 0,
                expires_at_ms: now + 60_000,
            },
            now,
        )
        .unwrap();

        let receipt = revoke_in(&client, "env-other").await;
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
        client
            .forward_signed_command(envelope)
            .await
            .expect("a rejected revoke leaves the device's mesh cert in place");
    }

    #[tokio::test]
    async fn routes_keep_the_operators_order_and_refuse_empty_or_duplicate_hops() {
        let client = backend();
        let hops = vec![
            RouteHop {
                kind: RouteKind::Coord,
                endpoint: "wss://relay".into(),
            },
            RouteHop {
                kind: RouteKind::DirectTls,
                endpoint: "host:7443".into(),
            },
        ];
        let route = RemoteRoute {
            env_id: "env-remote".into(),
            hops,
        };
        client.set_remote_route(route.clone()).await.unwrap();
        assert_eq!(client.remote_route("env-remote"), Some(route.clone()));
        let own = client
            .set_remote_route(RemoteRoute {
                env_id: crate::shadow::atlas::ENV_LOCAL.into(),
                hops: route.hops.clone(),
            })
            .await;
        assert!(
            own.is_ok(),
            "a client may route to the host it is connected to"
        );
        let doubled = RouteHop {
            kind: RouteKind::Coord,
            endpoint: "wss://relay".into(),
        };
        for hops in [Vec::new(), vec![doubled.clone(), doubled]] {
            let refused = client
                .set_remote_route(RemoteRoute {
                    hops,
                    ..route.clone()
                })
                .await;
            assert!(matches!(refused, Err(ClientError::InvalidArgument(_))));
        }
        assert_eq!(client.remote_route("env-remote"), Some(route));
    }

    macro_rules! receipt_rpcs_core {
        ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
            fn push_core_receipt_rpcs(rpcs: &mut Vec<(String, &'static str)>) {
                $($(
                    if TypeId::of::<v1::$resp>() == TypeId::of::<v1::Receipt>() {
                        rpcs.push((method_path(stringify!($client), stringify!($method)), stringify!($req)));
                    }
                )*)*
            }
        };
    }
    crate::client::for_each_unary_rpc!(receipt_rpcs_core);

    macro_rules! receipt_rpcs_extended {
        ($( $module:ident :: $client:ident { $( $trait_method:ident => $rpc_method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
            fn push_extended_receipt_rpcs(rpcs: &mut Vec<(String, &'static str)>) {
                $($(
                    if TypeId::of::<v1::$resp>() == TypeId::of::<v1::Receipt>() {
                        rpcs.push((method_path(stringify!($client), stringify!($rpc_method)), stringify!($req)));
                    }
                )*)*
            }
        };
    }
    crate::client::for_each_extended_unary_rpc!(receipt_rpcs_extended);

    /// `(gRPC path, request type)` for every unary RPC that answers with a `Receipt`.
    fn receipt_rpcs() -> Vec<(String, &'static str)> {
        let mut rpcs = Vec::new();
        push_core_receipt_rpcs(&mut rpcs);
        push_extended_receipt_rpcs(&mut rpcs);
        rpcs
    }

    fn path_of(request_type: &str) -> String {
        receipt_rpcs()
            .into_iter()
            .find(|(_, req)| *req == request_type)
            .map(|(path, _)| path)
            .unwrap_or_else(|| panic!("{request_type} is not a Receipt RPC"))
    }

    #[test]
    fn forwardability_matches_the_daemon_allowlist_for_every_receipt_rpc() {
        let rpcs = receipt_rpcs();
        let mut allowed = 0;
        for (path, request_type) in &rpcs {
            let daemon = akort_daemon::mesh::forward::method_path(request_type);
            assert!(
                daemon.is_none_or(|daemon| daemon == path),
                "{request_type}: daemon path {daemon:?} differs from shadow {path}"
            );
            assert_eq!(
                is_forwardable(path),
                daemon.is_some(),
                "{request_type} forwardability differs from the daemon"
            );
            allowed += usize::from(daemon.is_some());
        }
        assert_eq!((rpcs.len(), allowed), (110, 38));
        assert!(
            FORWARDABLE_METHODS
                .iter()
                .all(|path| rpcs.iter().any(|(p, _)| p == path)),
            "every allowlisted path is a Receipt RPC"
        );
    }

    async fn paired() -> ShadowBackend {
        let client = backend();
        let created = offer(&client).await;
        client
            .pair_with_offer(PairingInput::Qr(created.qr.unwrap()))
            .await
            .unwrap();
        client
    }

    fn meta(client: &ShadowBackend, request_id: &str, target: v1::Target) -> v1::CommandMeta {
        v1::CommandMeta {
            client_request_id: request_id.into(),
            device_id: client.caller_device_id().into(),
            target: Some(v1::Target {
                environment_id: crate::shadow::atlas::ENV_LOCAL.into(),
                ..target
            }),
            ..Default::default()
        }
    }

    fn signed_payload(
        client: &ShadowBackend,
        request_type: &str,
        request_id: &str,
        owner_epoch: u64,
        payload: &[u8],
    ) -> v1::ForwardedCommandEnvelope {
        let now = client.shared.clock().1;
        let method = path_of(request_type);
        let fields = ForwardedCommandFields {
            device_id: client.caller_device_id(),
            principal_id: OWNER_PRINCIPAL,
            target_env_id: crate::shadow::atlas::ENV_LOCAL,
            method: &method,
            payload,
            client_request_id: request_id,
            owner_epoch,
            dispatch_fence: 0,
            operation_scope: "write",
            expires_at_ms: now + 60_000,
        };
        sign_forwarded_fields(&client.device_keys(), &fields, None, now).unwrap()
    }

    fn signed(
        client: &ShadowBackend,
        request_type: &str,
        request_id: &str,
    ) -> v1::ForwardedCommandEnvelope {
        let payload = MetaProbe {
            meta: Some(meta(client, request_id, v1::Target::default())),
        }
        .encode_to_vec();
        signed_payload(client, request_type, request_id, 0, &payload)
    }

    async fn receipt_of(client: &ShadowBackend, request_id: &str) -> Option<v1::Receipt> {
        let lookup = client
            .get_receipt(v1::ReceiptQuery {
                client_request_id: request_id.into(),
                device_id: client.caller_device_id().into(),
                environment_id: crate::shadow::atlas::ENV_LOCAL.into(),
            })
            .await
            .expect("receipt lookup");
        match lookup.lookup {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => Some(receipt),
            _ => None,
        }
    }

    #[tokio::test]
    async fn owner_only_and_update_commands_are_never_forwarded() {
        let client = paired().await;
        for request_type in [
            "RevokeDeviceRequest",
            "ApproveModelRequest",
            "SetModelApprovalPolicyRequest",
            "AddAccountSourceRequest",
            "CreateThreadReadGrantRequest",
            "ApproveDesignRequest",
            "CheckForUpdateRequest",
        ] {
            let request_id = akort_proto::new_request_id();
            let before = client.shared.world.lock().dispatch_count.clone();
            let refused = client
                .forward_signed_command(signed(&client, request_type, &request_id))
                .await;
            assert!(
                matches!(&refused, Err(ClientError::Unauthorized(m)) if m == "forwarded method is not a forwardable command"),
                "{request_type}: {refused:?}"
            );
            assert_eq!(
                receipt_of(&client, &request_id).await,
                None,
                "{request_type} left a receipt"
            );
            assert_eq!(
                client.shared.world.lock().dispatch_count,
                before,
                "{request_type} dispatched"
            );
        }
    }

    #[tokio::test]
    async fn allowlist_refuses_owner_only_methods_before_decoding_the_payload() {
        let client = paired().await;
        let garbage = [0xff, 0xff, 0xff];
        assert!(MetaProbe::decode(&garbage[..]).is_err());
        for request_type in [
            "RevokeDeviceRequest",
            "ApproveModelRequest",
            "CheckForUpdateRequest",
        ] {
            let request_id = akort_proto::new_request_id();
            let before = client.shared.world.lock().dispatch_count.clone();
            let refused = client
                .forward_signed_command(signed_payload(
                    &client,
                    request_type,
                    &request_id,
                    0,
                    &garbage,
                ))
                .await;
            assert!(
                matches!(&refused, Err(ClientError::Unauthorized(m)) if m == "forwarded method is not a forwardable command"),
                "{request_type}: {refused:?}"
            );
            assert_eq!(receipt_of(&client, &request_id).await, None);
            assert_eq!(client.shared.world.lock().dispatch_count, before);
        }
    }

    fn dispatched(client: &ShadowBackend, method: &str) -> u64 {
        let w = client.shared.world.lock();
        w.dispatch_count.get(method).copied().unwrap_or(0)
    }

    /// Makes `NODE_MAP_VIEW` adoptable: an unlaunched, lock-free node and a running depth-1 lead.
    fn seed_adoptable(client: &ShadowBackend) -> (String, String, u64) {
        use crate::shadow::atlas::{NODE_MAP_VIEW, PROJECT_ATLAS};
        let mut w = client.shared.world.lock();
        let mission_id = w.nodes[NODE_MAP_VIEW].mission_id.clone();
        let root = w
            .agents
            .iter()
            .find(|(_, a)| a.mission_id == mission_id && a.agent.parent_id.is_none())
            .map(|(id, a)| (id.clone(), a.clone()))
            .expect("mission root agent");
        let lead_id = "agent-forward-lead".to_owned();
        let mut lead = root.1;
        lead.agent.parent_id = Some(root.0);
        lead.agent.role_key = "lead".into();
        lead.agent.wave_id = None;
        lead.agent.state = Some(v1::AgentState::Running as i32);
        w.agents.insert(lead_id.clone(), lead);
        let node = w.nodes.get_mut(NODE_MAP_VIEW).unwrap();
        node.done = false;
        node.launched = false;
        node.node.owner = String::new();
        w.file_locks
            .retain(|_, lock| lock.holder_lane_id != NODE_MAP_VIEW);
        let project = w.missions[&mission_id].mission.project_id.clone();
        assert_eq!(project, PROJECT_ATLAS);
        crate::shadow::wave4_plan::inject_set_project_root(&mut w, project, "/repo".into())
            .unwrap();
        let owner_epoch = w.missions[&mission_id].owner_epoch;
        (lead_id, mission_id, owner_epoch)
    }

    #[tokio::test]
    async fn forwardable_wave4_commands_dispatch_full_payloads() {
        use crate::shadow::atlas::NODE_MAP_VIEW;
        let client = paired().await;
        let (lead_id, mission_id, owner_epoch) = seed_adoptable(&client);
        let path = "web/map.akort.design.json".to_owned();
        let digest = "d".repeat(64);
        {
            let mut w = client.shared.world.lock();
            crate::shadow::wave4_plan::inject_seed_design_file(
                &mut w,
                path.clone(),
                digest.clone(),
                true,
            )
            .unwrap();
            crate::shadow::wave4_plan::inject_seed_import_source(
                &mut w,
                "repo".into(),
                "/src/forwarded".into(),
                "fp-forwarded".into(),
                "Forwarded".into(),
                Vec::new(),
            )
            .unwrap();
        }
        let node_target = v1::Target {
            mission_id: Some(mission_id.clone()),
            node_id: Some(NODE_MAP_VIEW.into()),
            owner_epoch,
            ..Default::default()
        };
        let forward = async |request_type: &str,
                             method: &str,
                             payload: Vec<u8>,
                             id: &str,
                             epoch| {
            let before = dispatched(&client, method);
            let receipt = client
                .forward_signed_command(signed_payload(&client, request_type, id, epoch, &payload))
                .await
                .unwrap_or_else(|e| panic!("{request_type}: {e:?}"));
            assert_eq!(
                receipt.phase,
                Some(v1::ReceiptPhase::Completed as i32),
                "{request_type}: {receipt:?}"
            );
            assert_eq!(dispatched(&client, method), before + 1, "{request_type}");
            assert_eq!(receipt_of(&client, id).await.as_ref(), Some(&receipt));
            receipt.result.expect("result ref")
        };

        let id = akort_proto::new_request_id();
        let adopt = v1::AdoptAgentRequest {
            meta: Some(meta(&client, &id, node_target.clone())),
            agent_id: lead_id.clone(),
        };
        let adopted = forward(
            "AdoptAgentRequest",
            "adopt_agent",
            adopt.encode_to_vec(),
            &id,
            owner_epoch,
        )
        .await;
        assert_eq!(
            (adopted.kind.as_str(), adopted.id.as_str()),
            ("plan_adoptions", NODE_MAP_VIEW)
        );
        {
            let w = client.shared.world.lock();
            assert_eq!(w.nodes[NODE_MAP_VIEW].node.owner, lead_id);
            assert!(w.nodes[NODE_MAP_VIEW].launched);
        }

        let id = akort_proto::new_request_id();
        let attach = v1::AttachDesignRequest {
            meta: Some(meta(&client, &id, node_target.clone())),
            source: Some(v1::attach_design_request::Source::Path(path.clone())),
            content_digest: digest.clone(),
        };
        let attached = forward(
            "AttachDesignRequest",
            "attach_design",
            attach.encode_to_vec(),
            &id,
            owner_epoch,
        )
        .await;
        let artifact_id = format!("{NODE_MAP_VIEW}@1");
        assert_eq!(
            (attached.kind.as_str(), attached.id.as_str()),
            ("design_artifacts", artifact_id.as_str())
        );
        let gate = client
            .get_design_gate(v1::Target {
                entity_id: Some(NODE_MAP_VIEW.into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let artifact = gate.artifact.expect("attached artifact");
        assert_eq!(artifact.r#ref.map(|r| r.id), Some(artifact_id));
        assert_eq!(artifact.content_digest, digest);
        assert_eq!(
            artifact.source,
            Some(v1::design_artifact::Source::Path(path))
        );

        let id = akort_proto::new_request_id();
        let preview = v1::PreviewImportRequest {
            meta: Some(meta(&client, &id, v1::Target::default())),
            source_ref: Some(v1::Ref {
                kind: "repo".into(),
                id: "/src/forwarded".into(),
                ..Default::default()
            }),
        };
        let manifest = forward(
            "PreviewImportRequest",
            "preview_import",
            preview.encode_to_vec(),
            &id,
            0,
        )
        .await;
        assert_eq!(manifest.kind, "imports");
        let imports = client
            .list_imports(v1::ListImportsRequest::default())
            .await
            .unwrap();
        assert!(
            imports
                .rows
                .iter()
                .any(|m| m.r#ref.as_ref().map(|r| &r.id) == Some(&manifest.id)
                    && m.source_ref.as_ref().map(|r| r.id.as_str()) == Some("/src/forwarded")),
            "{imports:?}"
        );
    }
}
