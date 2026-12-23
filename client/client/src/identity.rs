//! Who this device is: its keys, the channel bindings it observes, and the S5 signers over both.

use std::fmt;
use std::io;
use std::sync::Arc;

use akort_mesh::canon::{self, CanonicalMessage, DestinationBinding, GatewayBinding};
use akort_mesh::mode2::Mode2Error;
use akort_mesh::noise::{self, StaticKeypair};
use akort_mesh::tls::TlsError;
use akort_mesh::tunnel::TunnelError;
use ed25519_dalek::SigningKey;
use rand::RngCore;
use zeroize::Zeroizing;

use crate::{ClientError, PairingFailure, v1};

pub const DEFAULT_OWNER_ACTOR: &str = "owner";
pub const DEFAULT_DESKTOP_DEVICE_ID: &str = "desktop-local";
/// Signed forwards and read proofs must expire within `(now, now + 5 min]`.
pub const MAX_SIGNED_TTL_MS: u64 = 5 * 60 * 1000;
pub const DEVICE_KEYS_LEN: usize = 1 + 32 + 32;
const DEVICE_KEYS_VERSION: u8 = 1;
/// Lifetime of a subscribe proof; the destination challenge outlives it by design.
pub const READ_PROOF_TTL_MS: u64 = 60_000;
const READ_NONCE_LEN: std::ops::RangeInclusive<usize> = 16..=64;

#[derive(Debug, thiserror::Error)]
pub enum MeshError {
    #[error("presented TLS SPKI is not covered by a signed rotation record; re-pair required")]
    SpkiPinMismatch,
    #[error("refusing plaintext gRPC to non-loopback host `{0}`")]
    InsecureListener(String),
    #[error("host is not paired: {0}")]
    NotPaired(&'static str),
    #[error("server did not negotiate ALPN h2")]
    Alpn,
    #[error("expires_at must lie in (now, now + {MAX_SIGNED_TTL_MS} ms]")]
    ExpiryWindow,
    #[error("method `{0}` is not a full gRPC path like `/akort.v1.<Service>/<Rpc>`")]
    MethodPath(String),
    #[error("malformed device key material")]
    MalformedKeys,
    #[error("invalid endpoint `{0}`")]
    Endpoint(String),
    #[error("tls: {0}")]
    Tls(#[from] TlsError),
    #[error("noise: {0}")]
    Noise(#[from] noise::NoiseError),
    #[error("tunnel: {0}")]
    Tunnel(#[from] TunnelError),
    #[error("canon: {0}")]
    Canon(#[from] canon::CanonError),
    #[error("i/o: {0}")]
    Io(#[from] io::Error),
    #[error("mode 2: {0}")]
    Mode2(#[from] Mode2Error),
    #[error("no live rendezvous offer for this code")]
    RendezvousNotFound,
    #[error("coordination server rate-limited this pairing")]
    RendezvousLockedOut,
    #[error("cannot forward: {0}")]
    Forward(&'static str),
    #[error("handshake timed out")]
    HandshakeTimeout,
    #[error("transport: {0}")]
    Transport(String),
}

impl From<MeshError> for ClientError {
    fn from(error: MeshError) -> Self {
        match error {
            MeshError::SpkiPinMismatch => Self::SpkiPinMismatch,
            MeshError::NotPaired(_) => Self::Unauthorized(error.to_string()),
            MeshError::InsecureListener(_)
            | MeshError::Endpoint(_)
            | MeshError::ExpiryWindow
            | MeshError::MethodPath(_)
            | MeshError::MalformedKeys
            | MeshError::Forward(_)
            | MeshError::Mode2(Mode2Error::InsecureUrl | Mode2Error::Handle) => {
                Self::InvalidArgument(error.to_string())
            }
            MeshError::RendezvousNotFound => Self::Pairing(PairingFailure::NotFound),
            MeshError::RendezvousLockedOut => Self::Pairing(PairingFailure::LockedOut),
            _ => Self::Transport(error.to_string()),
        }
    }
}

/// The device's ed25519 signing key and x25519 Noise static, both zeroized on drop.
pub struct DeviceKeys {
    signing: SigningKey,
    noise: StaticKeypair,
}

impl DeviceKeys {
    pub fn generate() -> Result<Self, MeshError> {
        let mut seed = Zeroizing::new([0u8; 32]);
        rand::rng().fill_bytes(&mut seed[..]);
        Ok(Self {
            signing: SigningKey::from_bytes(&seed),
            noise: StaticKeypair::generate()?,
        })
    }

    /// Stable storage form: `version(1) ‖ ed25519 seed(32) ‖ x25519 private(32)`.
    pub fn to_bytes(&self) -> Zeroizing<[u8; DEVICE_KEYS_LEN]> {
        let mut out = Zeroizing::new([0u8; DEVICE_KEYS_LEN]);
        out[0] = DEVICE_KEYS_VERSION;
        out[1..33].copy_from_slice(self.signing.as_bytes());
        out[33..].copy_from_slice(&self.noise.private[..]);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MeshError> {
        if bytes.len() != DEVICE_KEYS_LEN || bytes[0] != DEVICE_KEYS_VERSION {
            return Err(MeshError::MalformedKeys);
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        seed.copy_from_slice(&bytes[1..33]);
        let mut private = Zeroizing::new([0u8; 32]);
        private.copy_from_slice(&bytes[33..]);
        Ok(Self {
            signing: SigningKey::from_bytes(&seed),
            noise: StaticKeypair::from_private(private),
        })
    }

    pub fn ed25519_public(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn noise_public(&self) -> [u8; 32] {
        self.noise.public
    }

    pub fn noise(&self) -> &StaticKeypair {
        &self.noise
    }

    fn sign(&self, message: &CanonicalMessage) -> [u8; 64] {
        canon::sign(&self.signing, message)
    }
}

impl fmt::Debug for DeviceKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKeys")
            .field("ed25519_public", &self.ed25519_public())
            .field("noise_public", &self.noise.public)
            .finish_non_exhaustive()
    }
}

impl PartialEq for DeviceKeys {
    fn eq(&self, other: &Self) -> bool {
        self.ed25519_public() == other.ed25519_public() && self.noise.public == other.noise.public
    }
}

impl Eq for DeviceKeys {}

/// The per-connection channel binding a read proof signs (S1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelBinding {
    TlsExporter([u8; 32]),
    Noise([u8; 32]),
}

impl ChannelBinding {
    /// `h_cg` for a proof the directly connected gateway checks.
    pub fn gateway_hash(&self) -> [u8; 32] {
        match self {
            Self::TlsExporter(v) => canon::h_cg(GatewayBinding::TlsExporter(v)),
            Self::Noise(v) => canon::h_cg(GatewayBinding::NoiseHandshake(v)),
        }
    }

    /// `h_cd` when this connection ends at the destination itself; TLS never does.
    pub fn destination_hash(&self) -> Option<[u8; 32]> {
        match self {
            Self::TlsExporter(_) => None,
            Self::Noise(v) => Some(canon::h_cd(DestinationBinding::NoiseHandshake(v))),
        }
    }
}

/// What one established connection looks like to this client: its binding and, for TLS, the leaf SPKI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedConnection {
    pub binding: ChannelBinding,
    pub spki_sha256: Option<[u8; 32]>,
}

/// What a device signs with: its keys, identity, and the environment its connection terminates at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSigner {
    keys: Arc<DeviceKeys>,
    device_id: String,
    principal_id: String,
    home_env_id: String,
    label: String,
}

/// `SHA-256` over every `SubscribeRequest` field except its proofs (the `request_sha256` both proofs sign).
pub fn subscribe_request_digest(request: &v1::SubscribeRequest) -> [u8; 32] {
    let target = request.target.as_ref().map(|t| canon::TargetFields {
        environment_id: &t.environment_id,
        project_id: t.project_id.as_deref(),
        mission_id: t.mission_id.as_deref(),
        node_id: t.node_id.as_deref(),
        thread_id: t.thread_id.as_deref(),
        turn_id: t.turn_id.as_deref(),
        entity_id: t.entity_id.as_deref(),
        owner_epoch: t.owner_epoch,
    });
    canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
        interest_id: &request.interest_id,
        generation: request.generation,
        target,
        collection: &request.collection,
        filter: &request.filter,
        after_cursor: request.after_cursor,
        stream_epoch: request.stream_epoch.as_deref(),
    })
}

/// The proof's scope digest over the subscribe's collection, filter and target, exactly as the daemon recomputes it.
pub fn subscribe_scope_digest(request: &v1::SubscribeRequest) -> [u8; 32] {
    let target = request.target.as_ref();
    let opt = |field: fn(&v1::Target) -> &Option<String>| target.and_then(|t| field(t).as_deref());
    canon::subscribe_scope_digest(&canon::SubscribeScope {
        collection: &request.collection,
        filter: &request.filter,
        environment_id: target.map_or("", |t| t.environment_id.as_str()),
        project_id: opt(|t| &t.project_id),
        mission_id: opt(|t| &t.mission_id),
        node_id: opt(|t| &t.node_id),
        thread_id: opt(|t| &t.thread_id),
        turn_id: opt(|t| &t.turn_id),
        entity_id: opt(|t| &t.entity_id),
    })
}

impl DeviceSigner {
    pub fn new(
        keys: Arc<DeviceKeys>,
        device_id: impl Into<String>,
        principal_id: impl Into<String>,
        home_env_id: impl Into<String>,
    ) -> Self {
        Self {
            keys,
            device_id: device_id.into(),
            principal_id: principal_id.into(),
            home_env_id: home_env_id.into(),
            label: String::new(),
        }
    }

    /// The human label (hostname/platform) the origin lists this device under for revocation.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn keys(&self) -> &DeviceKeys {
        &self.keys
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn principal_id(&self) -> &str {
        &self.principal_id
    }

    /// The destination environment when the subscribe targets a peer reached through this connection.
    pub fn remote_destination<'a>(&self, request: &'a v1::SubscribeRequest) -> Option<&'a str> {
        let env = request.target.as_ref()?.environment_id.as_str();
        (!env.is_empty() && env != self.home_env_id).then_some(env)
    }

    /// Signs both S5 proofs for one (re)subscribe: `read_proof` for the destination `challenge` (`h_cd`)
    /// and `gateway_read_proof` for the connection's current `binding` (`h_cg`). Nothing is cached, so a
    /// reconnect's new binding can never meet a proof signed before it; `request` is untouched on error.
    pub fn prove_subscribe(
        &self,
        request: &mut v1::SubscribeRequest,
        challenge: &v1::ReadChallenge,
        binding: ChannelBinding,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        let destination = self
            .remote_destination(request)
            .ok_or_else(|| {
                ClientError::InvalidArgument(
                    "subscribe targets the connected environment; it takes no read proof".into(),
                )
            })?
            .to_owned();
        self.check_challenge(challenge, &destination, now_ms)?;
        let destination_hash = canon::h_cd(DestinationBinding::DestChallenge(&challenge.nonce));
        let mut gateway_nonce = [0u8; 32];
        rand::rng().fill_bytes(&mut gateway_nonce);
        let read_proof = self.sign_subscribe(
            request,
            &destination,
            &challenge.nonce,
            &destination_hash,
            now_ms,
        )?;
        let gateway_read_proof = self.sign_subscribe(
            request,
            &destination,
            &gateway_nonce,
            &binding.gateway_hash(),
            now_ms,
        )?;
        request.read_proof = Some(read_proof);
        request.gateway_read_proof = Some(gateway_read_proof);
        Ok(())
    }

    /// The one `read_proof` a paired device sends its own host on every (re)subscribe, bound to the
    /// connection it subscribes on: `h_cg(TlsExporter)` on direct TLS (this host terminates it), or
    /// `h_cd(Noise h)` over a Mode 2 session. Its fresh nonce is consumed once by the host.
    pub fn prove_home_subscribe(
        &self,
        request: &mut v1::SubscribeRequest,
        binding: ChannelBinding,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        if self.remote_destination(request).is_some() {
            return Err(ClientError::InvalidArgument(
                "a peer subscribe takes the dual gateway and destination proofs".into(),
            ));
        }
        let channel_binding_hash = match binding {
            ChannelBinding::TlsExporter(_) => binding.gateway_hash(),
            ChannelBinding::Noise(hash) => canon::h_cd(DestinationBinding::NoiseHandshake(&hash)),
        };
        let mut nonce = [0u8; 32];
        rand::rng().fill_bytes(&mut nonce);
        let home = self.home_env_id.clone();
        let read_proof =
            self.sign_subscribe(request, &home, &nonce, &channel_binding_hash, now_ms)?;
        request.read_proof = Some(read_proof);
        request.gateway_read_proof = None;
        Ok(())
    }

    fn sign_subscribe(
        &self,
        request: &v1::SubscribeRequest,
        destination: &str,
        nonce: &[u8],
        channel_binding_hash: &[u8; 32],
        now_ms: u64,
    ) -> Result<v1::DeviceReadProof, ClientError> {
        Ok(sign_read_proof(
            &self.keys,
            &canon::DeviceReadProofFields {
                device_id: &self.device_id,
                principal_id: &self.principal_id,
                destination_env_id: destination,
                method: canon::SYNC_EVENTS_METHOD,
                request_sha256: &subscribe_request_digest(request),
                subscription_id: Some(&request.interest_id),
                interest_scope_digest: &subscribe_scope_digest(request),
                channel_binding_hash,
                read_nonce: nonce,
                issued_at_ms: now_ms,
                expires_at_ms: now_ms + READ_PROOF_TTL_MS,
            },
            now_ms,
        )?)
    }

    fn check_challenge(
        &self,
        challenge: &v1::ReadChallenge,
        destination: &str,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        let live = challenge
            .expires_at
            .as_ref()
            .and_then(|ts| canon::timestamp_ms(ts).ok())
            .is_some_and(|expires| expires > now_ms);
        if challenge.device_id != self.device_id
            || challenge.destination_env_id != destination
            || !READ_NONCE_LEN.contains(&challenge.nonce.len())
            || !live
        {
            return Err(ClientError::Unauthorized(
                "read challenge is not for this device and destination, or has expired".into(),
            ));
        }
        Ok(())
    }
}

fn check_expiry(now_ms: u64, expires_at_ms: u64) -> Result<(), MeshError> {
    if expires_at_ms > now_ms && expires_at_ms - now_ms <= MAX_SIGNED_TTL_MS {
        Ok(())
    } else {
        Err(MeshError::ExpiryWindow)
    }
}

/// A signed `method` is the full gRPC path (`/akort.v1.<Service>/<Rpc>`), never a request type name.
fn check_method(method: &str) -> Result<(), MeshError> {
    let ident = |s: &str| {
        s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric())
    };
    let shaped = method
        .strip_prefix("/akort.v1.")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(service, rpc)| ident(service) && ident(rpc));
    if shaped {
        Ok(())
    } else {
        Err(MeshError::MethodPath(method.to_owned()))
    }
}

/// What the caller chooses about a forward; everything else is read from the command itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardOptions<'a> {
    pub operation_scope: &'a str,
    /// The fence of the target lane's active remote dispatch, or 0 when it has none.
    pub dispatch_fence: u64,
    pub expires_at_ms: u64,
}

/// Signs an `akort-fwd-cmd-v1` envelope for a bound `command`, deriving what the destination checks
/// from it: `method` from `grpc_path`, the payload from `encode`, and `client_request_id`, `device_id`,
/// `target_env_id` and `owner_epoch` from `meta`. Keyed recovery commands carry no meta and cannot be forwarded.
pub fn sign_forwarded_command(
    signer: &crate::DeviceSigner,
    command: &crate::Command,
    options: ForwardOptions<'_>,
    now_ms: u64,
) -> Result<v1::ForwardedCommandEnvelope, MeshError> {
    let meta = command.meta().ok_or(MeshError::Forward(
        "keyed recovery commands cannot be forwarded",
    ))?;
    let target = meta
        .target
        .as_ref()
        .ok_or(MeshError::Forward("the command names no target"))?;
    if meta.client_request_id.is_empty()
        || target.environment_id.is_empty()
        || meta.device_id != signer.device_id()
    {
        return Err(MeshError::Forward(
            "bind the command to this device and its target before forwarding",
        ));
    }
    let (method, payload) = (command.grpc_path(), command.encode());
    sign_forwarded_fields(
        signer.keys(),
        &canon::ForwardedCommandFields {
            device_id: &meta.device_id,
            principal_id: signer.principal_id(),
            target_env_id: &target.environment_id,
            method: &method,
            payload: &payload,
            client_request_id: &meta.client_request_id,
            owner_epoch: target.owner_epoch,
            dispatch_fence: options.dispatch_fence,
            operation_scope: options.operation_scope,
            expires_at_ms: options.expires_at_ms,
        },
        Some(meta.clone()),
        now_ms,
    )
}

/// Signs an `akort-fwd-cmd-v1` envelope from raw fields; `canonical_command_sha256` is `SHA-256(payload)`.
pub(crate) fn sign_forwarded_fields(
    device: &DeviceKeys,
    fields: &canon::ForwardedCommandFields<'_>,
    meta: Option<v1::CommandMeta>,
    now_ms: u64,
) -> Result<v1::ForwardedCommandEnvelope, MeshError> {
    check_method(fields.method)?;
    check_expiry(now_ms, fields.expires_at_ms)?;
    let signature = device.sign(&canon::forwarded_command(fields));
    Ok(v1::ForwardedCommandEnvelope {
        meta,
        device_id: fields.device_id.to_owned(),
        principal_id: fields.principal_id.to_owned(),
        target_env_id: fields.target_env_id.to_owned(),
        client_request_id: fields.client_request_id.to_owned(),
        owner_epoch: fields.owner_epoch,
        operation_scope: fields.operation_scope.to_owned(),
        canonical_command_sha256: canon::sha256(fields.payload).to_vec(),
        device_ed25519_sig: signature.to_vec(),
        command_payload: fields.payload.to_vec(),
        method: fields.method.to_owned(),
        dispatch_fence: fields.dispatch_fence,
        expires_at: Some(canon::timestamp_from_ms(fields.expires_at_ms)?),
    })
}

/// Signs an `akort-read-proof-v1` proof; take `channel_binding_hash` from [`ChannelBinding`] or `h_cd(DestChallenge)`.
pub fn sign_read_proof(
    device: &DeviceKeys,
    fields: &canon::DeviceReadProofFields<'_>,
    now_ms: u64,
) -> Result<v1::DeviceReadProof, MeshError> {
    check_method(fields.method)?;
    check_expiry(now_ms, fields.expires_at_ms)?;
    let signature = device.sign(&canon::device_read_proof(fields));
    Ok(v1::DeviceReadProof {
        device_id: fields.device_id.to_owned(),
        principal_id: fields.principal_id.to_owned(),
        destination_env_id: fields.destination_env_id.to_owned(),
        subscription_id: fields.subscription_id.map(str::to_owned),
        interest_scope_digest: fields.interest_scope_digest.to_vec(),
        channel_binding_hash: fields.channel_binding_hash.to_vec(),
        read_nonce: fields.read_nonce.to_vec(),
        issued_at: Some(canon::timestamp_from_ms(fields.issued_at_ms)?),
        expires_at: Some(canon::timestamp_from_ms(fields.expires_at_ms)?),
        device_ed25519_sig: signature.to_vec(),
        method: fields.method.to_owned(),
        request_sha256: fields.request_sha256.to_vec(),
    })
}

#[cfg(test)]
mod tests;
