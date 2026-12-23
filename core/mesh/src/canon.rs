//! Canonical, domain-separated encodings for every mesh signature and transcript.
//!
//! Each encoding starts with its label, then every field in a fixed order. A field is
//! a big-endian `u64` byte length followed by its bytes; integers are 8 big-endian bytes
//! inside that frame, optional values carry a one-byte presence frame first, and string
//! sets are sorted, deduplicated and preceded by their count. Persisted records decode
//! strictly (re-encoding must reproduce the bytes). The Mode 2 rendezvous and path
//! formulas are plain concatenations shared with the coordination relay, and the coord
//! v2 strings are newline-joined text. Golden vectors below pin all of it.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

pub const PEER_ENVELOPE_LABEL: &str = "akort-peer-envelope-v1";
pub const FWD_CMD_LABEL: &str = "akort-fwd-cmd-v1";
pub const READ_PROOF_LABEL: &str = "akort-read-proof-v1";
pub const CHANNEL_BINDING_LABEL: &str = "akort-channel-binding-v1";
pub const INTEREST_SCOPE_LABEL: &str = "akort-interest-scope-v1";
pub const SUBSCRIBE_LABEL: &str = "akort-subscribe-v1";
pub const CACHE_READ_GRANT_LABEL: &str = "akort-cache-read-grant-v1";
pub const DEVICE_CERT_LABEL: &str = "akort-device-cert-v1";
pub const SPKI_ROTATION_LABEL: &str = "akort-spki-rotation-v1";
pub const HOST_PINS_LABEL: &str = "akort-host-pins-v1";
pub const PURGE_PROOF_LABEL: &str = "akort-purge-proof";
pub const RENDEZVOUS_LABEL: &str = "akort-rdv-v1";
pub const PAIR_AAD_LABEL: &str = "akort-pair-v1";
pub const PAIR_PATH_LABEL: &str = "akort-pair-path-v1";
pub const COORD_ENROLL_V2_LABEL: &str = "akort-enroll-v2";
pub const COORD_REVOCATION_V2_LABEL: &str = "akort-revocation-v2";

pub const PURGE_PROOF_VERSION: u64 = 1;
pub const SYNC_EVENTS_METHOD: &str = "/akort.v1.EventStreamService/SyncEvents";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CanonError {
    #[error("canonical text field contains a newline")]
    FieldContainsNewline,
    #[error("invalid ed25519 public key")]
    InvalidPublicKey,
    #[error("invalid ed25519 signature")]
    InvalidSignature,
    #[error("signed record names a different signing key than the pin")]
    SignerMismatch,
    #[error("malformed canonical record")]
    Malformed,
    #[error("unsupported record version")]
    UnsupportedVersion,
    #[error("timestamp is negative or out of range")]
    InvalidTimestamp,
    #[error("timestamp has sub-millisecond precision")]
    SubMillisecondTimestamp,
    #[error("expired")]
    Expired,
}

/// Bytes produced only by this module's encoders; the only input `sign` and `verify` accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalMessage(Vec<u8>);

impl CanonicalMessage {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn sha256(&self) -> [u8; 32] {
        sha256(&self.0)
    }
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Protobuf `Timestamp` upper bound: 9999-12-31T23:59:59Z.
pub const MAX_TIMESTAMP_SECONDS: i64 = 253_402_300_799;

/// The one proto `Timestamp` → signed-milliseconds conversion; sub-ms nanos are rejected.
pub fn timestamp_ms(ts: &prost_types::Timestamp) -> Result<u64, CanonError> {
    if !(0..=MAX_TIMESTAMP_SECONDS).contains(&ts.seconds) || !(0..1_000_000_000).contains(&ts.nanos)
    {
        return Err(CanonError::InvalidTimestamp);
    }
    if ts.nanos % 1_000_000 != 0 {
        return Err(CanonError::SubMillisecondTimestamp);
    }
    (ts.seconds as u64)
        .checked_mul(1_000)
        .and_then(|ms| ms.checked_add((ts.nanos / 1_000_000) as u64))
        .ok_or(CanonError::InvalidTimestamp)
}

pub fn timestamp_from_ms(ms: u64) -> Result<prost_types::Timestamp, CanonError> {
    let seconds = i64::try_from(ms / 1_000).map_err(|_| CanonError::InvalidTimestamp)?;
    if seconds > MAX_TIMESTAMP_SECONDS {
        return Err(CanonError::InvalidTimestamp);
    }
    Ok(prost_types::Timestamp {
        seconds,
        nanos: ((ms % 1_000) * 1_000_000) as i32,
    })
}

/// Signed expiries are exclusive: valid only while `now_ms < expires_at_ms`.
pub fn check_unexpired(now_ms: u64, expires_at_ms: u64) -> Result<(), CanonError> {
    if now_ms < expires_at_ms {
        Ok(())
    } else {
        Err(CanonError::Expired)
    }
}

struct Encoder(Vec<u8>);

impl Encoder {
    fn new(label: &str) -> Self {
        let mut encoder = Self(Vec::with_capacity(256));
        encoder.bytes(label.as_bytes());
        encoder
    }

    fn bytes(&mut self, value: &[u8]) -> &mut Self {
        self.0
            .extend_from_slice(&(value.len() as u64).to_be_bytes());
        self.0.extend_from_slice(value);
        self
    }

    fn str(&mut self, value: &str) -> &mut Self {
        self.bytes(value.as_bytes())
    }

    fn u64(&mut self, value: u64) -> &mut Self {
        self.bytes(&value.to_be_bytes())
    }

    fn opt_bytes(&mut self, value: Option<&[u8]>) -> &mut Self {
        match value {
            None => self.bytes(&[0]),
            Some(value) => self.bytes(&[1]).bytes(value),
        }
    }

    fn opt_str(&mut self, value: Option<&str>) -> &mut Self {
        self.opt_bytes(value.map(str::as_bytes))
    }

    fn opt_u64(&mut self, value: Option<u64>) -> &mut Self {
        match value {
            None => self.bytes(&[0]),
            Some(value) => self.bytes(&[1]).u64(value),
        }
    }

    fn str_set(&mut self, values: &[&str]) -> &mut Self {
        let mut sorted = values.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        self.u64(sorted.len() as u64);
        for value in sorted {
            self.str(value);
        }
        self
    }

    fn finish(&mut self) -> CanonicalMessage {
        CanonicalMessage(std::mem::take(&mut self.0))
    }
}

struct Decoder<'a>(&'a [u8]);

impl<'a> Decoder<'a> {
    fn new(label: &str, bytes: &'a [u8]) -> Result<Self, CanonError> {
        let mut decoder = Self(bytes);
        if decoder.bytes()? != label.as_bytes() {
            return Err(CanonError::Malformed);
        }
        Ok(decoder)
    }

    fn bytes(&mut self) -> Result<&'a [u8], CanonError> {
        let (len, rest) = self
            .0
            .split_first_chunk::<8>()
            .ok_or(CanonError::Malformed)?;
        let len = usize::try_from(u64::from_be_bytes(*len)).map_err(|_| CanonError::Malformed)?;
        if rest.len() < len {
            return Err(CanonError::Malformed);
        }
        let (value, rest) = rest.split_at(len);
        self.0 = rest;
        Ok(value)
    }

    fn str(&mut self) -> Result<&'a str, CanonError> {
        std::str::from_utf8(self.bytes()?).map_err(|_| CanonError::Malformed)
    }

    fn u64(&mut self) -> Result<u64, CanonError> {
        let bytes: [u8; 8] = self
            .bytes()?
            .try_into()
            .map_err(|_| CanonError::Malformed)?;
        Ok(u64::from_be_bytes(bytes))
    }

    fn arr32(&mut self) -> Result<&'a [u8; 32], CanonError> {
        self.bytes()?.try_into().map_err(|_| CanonError::Malformed)
    }

    fn opt_bytes(&mut self) -> Result<Option<&'a [u8]>, CanonError> {
        match self.bytes()? {
            [0] => Ok(None),
            [1] => self.bytes().map(Some),
            _ => Err(CanonError::Malformed),
        }
    }

    fn str_set(&mut self) -> Result<Vec<&'a str>, CanonError> {
        let count = self.u64()?;
        let mut values: Vec<&'a str> = Vec::new();
        for _ in 0..count {
            let value = self.str()?;
            if values.last().is_some_and(|last| *last >= value) {
                return Err(CanonError::Malformed);
            }
            values.push(value);
        }
        Ok(values)
    }

    fn end(self) -> Result<(), CanonError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(CanonError::Malformed)
        }
    }
}

/// Fields of `PeerEnvelope`; `payload` is the exact encoded `PeerPayload` that travels.
#[derive(Debug, Clone, Copy)]
pub struct PeerEnvelopeFields<'a> {
    pub origin_env_id: &'a str,
    pub destination_env_id: &'a str,
    pub message_id: &'a str,
    pub sent_at_ms: u64,
    pub payload: &'a [u8],
}

pub fn peer_envelope(f: &PeerEnvelopeFields<'_>) -> CanonicalMessage {
    Encoder::new(PEER_ENVELOPE_LABEL)
        .str(f.origin_env_id)
        .str(f.destination_env_id)
        .str(f.message_id)
        .u64(f.sent_at_ms)
        .bytes(&sha256(f.payload))
        .finish()
}

pub const BUNDLE_MANIFEST_LABEL: &str = "akort-bundle-manifest-v1";
pub const EMPTY_DELTA_LABEL: &str = "akort-empty-delta-v1";
pub const NO_CHANGE_RETURN_LABEL: &str = "akort-no-change-return-v1";
pub const LANE_RETURN_LABEL: &str = "akort-lane-return-v1";

/// A `v1::Ref` as signed inside bundle-wire messages; encoded sorted and count-prefixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ArtifactRef<'a> {
    pub kind: &'a str,
    pub id: &'a str,
    pub revision: u64,
    pub environment_id: &'a str,
}

impl Encoder {
    fn artifact_refs(&mut self, refs: &[ArtifactRef<'_>]) -> &mut Self {
        let mut sorted = refs.to_vec();
        sorted.sort_unstable();
        self.u64(sorted.len() as u64);
        for r in sorted {
            self.str(r.kind)
                .str(r.id)
                .u64(r.revision)
                .str(r.environment_id);
        }
        self
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BundleManifestFields<'a> {
    pub dispatch_id: &'a str,
    pub repo_id: &'a str,
    pub expected_prerequisites: &'a [&'a str],
    pub advertised_ref: &'a str,
    pub expected_tip_sha: &'a str,
    pub bundle_sha256: &'a str,
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
}

pub fn bundle_manifest(f: &BundleManifestFields<'_>) -> CanonicalMessage {
    Encoder::new(BUNDLE_MANIFEST_LABEL)
        .str(f.dispatch_id)
        .str(f.repo_id)
        .str_set(f.expected_prerequisites)
        .str(f.advertised_ref)
        .str(f.expected_tip_sha)
        .str(f.bundle_sha256)
        .u64(f.owner_epoch)
        .u64(f.dispatch_fence)
        .finish()
}

#[derive(Debug, Clone, Copy)]
pub struct EmptyDeltaFields<'a> {
    pub repo_id: &'a str,
    pub base_sha: &'a str,
    pub tip_sha: &'a str,
    pub ref_name: &'a str,
    pub dispatch_id: &'a str,
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
}

pub fn empty_delta_notice(f: &EmptyDeltaFields<'_>) -> CanonicalMessage {
    Encoder::new(EMPTY_DELTA_LABEL)
        .str(f.repo_id)
        .str(f.base_sha)
        .str(f.tip_sha)
        .str(f.ref_name)
        .str(f.dispatch_id)
        .u64(f.owner_epoch)
        .u64(f.dispatch_fence)
        .finish()
}

#[derive(Debug, Clone, Copy)]
pub struct NoChangeReturnFields<'a> {
    pub dispatch_id: &'a str,
    pub lane_id: &'a str,
    pub repo_id: &'a str,
    pub dispatched_sha: &'a str,
    pub clean_tree_digest: &'a str,
    pub test_artifact_refs: &'a [ArtifactRef<'a>],
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
}

pub fn no_change_return(f: &NoChangeReturnFields<'_>) -> CanonicalMessage {
    Encoder::new(NO_CHANGE_RETURN_LABEL)
        .str(f.dispatch_id)
        .str(f.lane_id)
        .str(f.repo_id)
        .str(f.dispatched_sha)
        .str(f.clean_tree_digest)
        .artifact_refs(f.test_artifact_refs)
        .u64(f.owner_epoch)
        .u64(f.dispatch_fence)
        .finish()
}

#[derive(Debug, Clone, Copy)]
pub struct LaneReturnFields<'a> {
    pub dispatch_id: &'a str,
    pub lane_id: &'a str,
    pub repo_id: &'a str,
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
    pub base_sha: &'a str,
    pub dispatched_sha: &'a str,
    pub result_head_sha: &'a str,
    pub bundle_sha256: &'a str,
    pub test_artifact_refs: &'a [ArtifactRef<'a>],
}

pub fn lane_return_attestation(f: &LaneReturnFields<'_>) -> CanonicalMessage {
    Encoder::new(LANE_RETURN_LABEL)
        .str(f.dispatch_id)
        .str(f.lane_id)
        .str(f.repo_id)
        .u64(f.owner_epoch)
        .u64(f.dispatch_fence)
        .str(f.base_sha)
        .str(f.dispatched_sha)
        .str(f.result_head_sha)
        .str(f.bundle_sha256)
        .artifact_refs(f.test_artifact_refs)
        .finish()
}

#[derive(Debug, Clone, Copy)]
pub struct ForwardedCommandFields<'a> {
    pub device_id: &'a str,
    pub principal_id: &'a str,
    pub target_env_id: &'a str,
    pub method: &'a str,
    pub payload: &'a [u8],
    pub client_request_id: &'a str,
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
    pub operation_scope: &'a str,
    pub expires_at_ms: u64,
}

pub fn forwarded_command(f: &ForwardedCommandFields<'_>) -> CanonicalMessage {
    Encoder::new(FWD_CMD_LABEL)
        .str(f.device_id)
        .str(f.principal_id)
        .str(f.target_env_id)
        .str(f.method)
        .bytes(&sha256(f.payload))
        .str(f.client_request_id)
        .u64(f.owner_epoch)
        .u64(f.dispatch_fence)
        .str(f.operation_scope)
        .u64(f.expires_at_ms)
        .finish()
}

/// Channel a client↔gateway proof (`h_cg`) binds to: a hop the gateway terminates.
#[derive(Debug, Clone, Copy)]
pub enum GatewayBinding<'a> {
    TlsExporter(&'a [u8; 32]),
    NoiseHandshake(&'a [u8; 32]),
}

/// Channel a client↔destination proof (`h_cd`) binds to: never a gateway-local socket.
#[derive(Debug, Clone, Copy)]
pub enum DestinationBinding<'a> {
    NoiseHandshake(&'a [u8; 32]),
    DestChallenge(&'a [u8]),
}

pub fn h_cg(binding: GatewayBinding<'_>) -> [u8; 32] {
    let (kind, value): (&str, &[u8]) = match binding {
        GatewayBinding::TlsExporter(v) => ("tls-exporter", v),
        GatewayBinding::NoiseHandshake(v) => ("noise", v),
    };
    Encoder::new(CHANNEL_BINDING_LABEL)
        .str("client-gateway")
        .str(kind)
        .bytes(value)
        .finish()
        .sha256()
}

pub fn h_cd(binding: DestinationBinding<'_>) -> [u8; 32] {
    let (kind, value): (&str, &[u8]) = match binding {
        DestinationBinding::NoiseHandshake(v) => ("noise", v),
        DestinationBinding::DestChallenge(v) => ("dest-challenge", v),
    };
    Encoder::new(CHANNEL_BINDING_LABEL)
        .str("client-destination")
        .str(kind)
        .bytes(value)
        .finish()
        .sha256()
}

/// `interest_scope_digest = SHA-256(canonical_sorted_interests)`.
pub fn interest_scope_digest(interests: &[&str]) -> [u8; 32] {
    Encoder::new(INTEREST_SCOPE_LABEL)
        .str_set(interests)
        .finish()
        .sha256()
}

pub const SUBSCRIBE_SCOPE_LABEL: &str = "akort-subscribe-scope-v1";

/// Every field of a `SubscribeRequest` that defines what may be read (collection, filter, full target).
/// `owner_epoch` is excluded: it fences writes, not read scope.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubscribeScope<'a> {
    pub collection: &'a str,
    pub filter: &'a str,
    pub environment_id: &'a str,
    pub project_id: Option<&'a str>,
    pub mission_id: Option<&'a str>,
    pub node_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub turn_id: Option<&'a str>,
    pub entity_id: Option<&'a str>,
}

/// The one scope digest for subscribe proofs and cache read grants; client and daemon both call this.
pub fn subscribe_scope_digest(scope: &SubscribeScope<'_>) -> [u8; 32] {
    Encoder::new(SUBSCRIBE_SCOPE_LABEL)
        .str(scope.collection)
        .str(scope.filter)
        .str(scope.environment_id)
        .opt_str(scope.project_id)
        .opt_str(scope.mission_id)
        .opt_str(scope.node_id)
        .opt_str(scope.thread_id)
        .opt_str(scope.turn_id)
        .opt_str(scope.entity_id)
        .finish()
        .sha256()
}

#[derive(Debug, Clone, Copy)]
pub struct DeviceReadProofFields<'a> {
    pub device_id: &'a str,
    pub principal_id: &'a str,
    pub destination_env_id: &'a str,
    pub method: &'a str,
    pub request_sha256: &'a [u8; 32],
    pub subscription_id: Option<&'a str>,
    pub interest_scope_digest: &'a [u8; 32],
    pub channel_binding_hash: &'a [u8; 32],
    pub read_nonce: &'a [u8],
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

pub fn device_read_proof(f: &DeviceReadProofFields<'_>) -> CanonicalMessage {
    Encoder::new(READ_PROOF_LABEL)
        .str(f.device_id)
        .str(f.principal_id)
        .str(f.destination_env_id)
        .str(f.method)
        .bytes(f.request_sha256)
        .str(f.subscription_id.unwrap_or(""))
        .bytes(f.interest_scope_digest)
        .bytes(f.channel_binding_hash)
        .bytes(f.read_nonce)
        .u64(f.issued_at_ms)
        .u64(f.expires_at_ms)
        .finish()
}

#[derive(Debug, Clone, Copy)]
pub struct TargetFields<'a> {
    pub environment_id: &'a str,
    pub project_id: Option<&'a str>,
    pub mission_id: Option<&'a str>,
    pub node_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub turn_id: Option<&'a str>,
    pub entity_id: Option<&'a str>,
    pub owner_epoch: u64,
}

/// `SubscribeRequest` minus its proofs; `target: None` is an absent proto `Target`.
#[derive(Debug, Clone, Copy)]
pub struct SubscribeRequestFields<'a> {
    pub interest_id: &'a str,
    pub generation: u64,
    pub target: Option<TargetFields<'a>>,
    pub collection: &'a str,
    pub filter: &'a str,
    pub after_cursor: Option<u64>,
    pub stream_epoch: Option<&'a str>,
}

/// The `request_sha256` a `SyncEvents` subscribe proof signs (with `SYNC_EVENTS_METHOD`).
pub fn subscribe_request_sha256(f: &SubscribeRequestFields<'_>) -> [u8; 32] {
    let mut encoder = Encoder::new(SUBSCRIBE_LABEL);
    encoder.str(f.interest_id).u64(f.generation);
    match &f.target {
        None => {
            encoder.bytes(&[0]);
        }
        Some(t) => {
            encoder
                .bytes(&[1])
                .str(t.environment_id)
                .opt_str(t.project_id)
                .opt_str(t.mission_id)
                .opt_str(t.node_id)
                .opt_str(t.thread_id)
                .opt_str(t.turn_id)
                .opt_str(t.entity_id)
                .u64(t.owner_epoch);
        }
    }
    encoder
        .str(f.collection)
        .str(f.filter)
        .opt_u64(f.after_cursor)
        .opt_str(f.stream_epoch)
        .finish()
        .sha256()
}

/// Its canonical bytes are the `grant_envelope_blob`; the destination signs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheReadGrantFields<'a> {
    pub device_id: &'a str,
    pub principal_id: &'a str,
    pub interest_scope: &'a str,
    pub grant_expires_at_ms: u64,
    pub owner_epoch: u64,
}

pub fn cache_read_grant(f: &CacheReadGrantFields<'_>) -> CanonicalMessage {
    Encoder::new(CACHE_READ_GRANT_LABEL)
        .str(f.device_id)
        .str(f.principal_id)
        .str(f.interest_scope)
        .u64(f.grant_expires_at_ms)
        .u64(f.owner_epoch)
        .finish()
}

fn decode_cache_read_grant(bytes: &[u8]) -> Result<CacheReadGrantFields<'_>, CanonError> {
    let mut d = Decoder::new(CACHE_READ_GRANT_LABEL, bytes)?;
    let fields = CacheReadGrantFields {
        device_id: d.str()?,
        principal_id: d.str()?,
        interest_scope: d.str()?,
        grant_expires_at_ms: d.u64()?,
        owner_epoch: d.u64()?,
    };
    d.end()?;
    Ok(fields)
}

/// Re-verifies a stored `grant_envelope_blob`; callers compare the fields to their cache row.
pub fn verify_cache_read_grant<'a>(
    blob: &'a [u8],
    signature: &[u8],
    destination_pub: &[u8],
) -> Result<CacheReadGrantFields<'a>, CanonError> {
    let fields = decode_cache_read_grant(blob)?;
    verify_record(blob, &cache_read_grant(&fields), destination_pub, signature)?;
    Ok(fields)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCertFields<'a> {
    pub device_id: &'a str,
    pub principal_id: &'a str,
    pub issuer_env_id: &'a str,
    pub ed25519_pub: &'a [u8; 32],
    pub x25519_pub: &'a [u8; 32],
    pub scopes: Vec<&'a str>,
    pub issued_at_ms: u64,
}

pub fn device_cert(f: &DeviceCertFields<'_>) -> CanonicalMessage {
    Encoder::new(DEVICE_CERT_LABEL)
        .str(f.device_id)
        .str(f.principal_id)
        .str(f.issuer_env_id)
        .bytes(f.ed25519_pub)
        .bytes(f.x25519_pub)
        .str_set(&f.scopes)
        .u64(f.issued_at_ms)
        .finish()
}

fn decode_device_cert(bytes: &[u8]) -> Result<DeviceCertFields<'_>, CanonError> {
    let mut d = Decoder::new(DEVICE_CERT_LABEL, bytes)?;
    let fields = DeviceCertFields {
        device_id: d.str()?,
        principal_id: d.str()?,
        issuer_env_id: d.str()?,
        ed25519_pub: d.arr32()?,
        x25519_pub: d.arr32()?,
        scopes: d.str_set()?,
        issued_at_ms: d.u64()?,
    };
    d.end()?;
    Ok(fields)
}

pub fn verify_device_cert<'a>(
    bytes: &'a [u8],
    signature: &[u8],
    issuer_pub: &[u8],
) -> Result<DeviceCertFields<'a>, CanonError> {
    let fields = decode_device_cert(bytes)?;
    verify_record(bytes, &device_cert(&fields), issuer_pub, signature)?;
    Ok(fields)
}

/// `next_not_before_ms` is signed as given even when `next_spki` is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpkiRotationFields<'a> {
    pub env_id: &'a str,
    pub rotation_seq: u64,
    pub current_spki: &'a [u8],
    pub current_not_after_ms: u64,
    pub next_spki: Option<&'a [u8]>,
    pub next_not_before_ms: u64,
    pub issued_at_ms: u64,
}

pub fn spki_rotation(f: &SpkiRotationFields<'_>) -> CanonicalMessage {
    Encoder::new(SPKI_ROTATION_LABEL)
        .str(f.env_id)
        .u64(f.rotation_seq)
        .bytes(f.current_spki)
        .u64(f.current_not_after_ms)
        .opt_bytes(f.next_spki)
        .u64(f.next_not_before_ms)
        .u64(f.issued_at_ms)
        .finish()
}

fn decode_spki_rotation(bytes: &[u8]) -> Result<SpkiRotationFields<'_>, CanonError> {
    let mut d = Decoder::new(SPKI_ROTATION_LABEL, bytes)?;
    let fields = SpkiRotationFields {
        env_id: d.str()?,
        rotation_seq: d.u64()?,
        current_spki: d.bytes()?,
        current_not_after_ms: d.u64()?,
        next_spki: d.opt_bytes()?,
        next_not_before_ms: d.u64()?,
        issued_at_ms: d.u64()?,
    };
    d.end()?;
    Ok(fields)
}

pub fn verify_spki_rotation<'a>(
    bytes: &'a [u8],
    signature: &[u8],
    origin_pub: &[u8],
) -> Result<SpkiRotationFields<'a>, CanonError> {
    let fields = decode_spki_rotation(bytes)?;
    verify_record(bytes, &spki_rotation(&fields), origin_pub, signature)?;
    Ok(fields)
}

/// `HostPins` covers the rotation record's canonical bytes and its signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostPinsFields<'a> {
    pub env_id: &'a str,
    pub ed25519_pub: &'a [u8; 32],
    pub noise_x25519_pub: &'a [u8; 32],
    pub sealing_x25519_pub: &'a [u8; 32],
    pub origin_direct_spki: &'a [u8],
    pub spki_rotation: SpkiRotationFields<'a>,
    pub spki_rotation_sig: &'a [u8],
    pub issued_at_ms: u64,
}

pub fn host_pins(f: &HostPinsFields<'_>) -> CanonicalMessage {
    Encoder::new(HOST_PINS_LABEL)
        .str(f.env_id)
        .bytes(f.ed25519_pub)
        .bytes(f.noise_x25519_pub)
        .bytes(f.sealing_x25519_pub)
        .bytes(f.origin_direct_spki)
        .bytes(spki_rotation(&f.spki_rotation).as_bytes())
        .bytes(f.spki_rotation_sig)
        .u64(f.issued_at_ms)
        .finish()
}

fn decode_host_pins(bytes: &[u8]) -> Result<HostPinsFields<'_>, CanonError> {
    let mut d = Decoder::new(HOST_PINS_LABEL, bytes)?;
    let fields = HostPinsFields {
        env_id: d.str()?,
        ed25519_pub: d.arr32()?,
        noise_x25519_pub: d.arr32()?,
        sealing_x25519_pub: d.arr32()?,
        origin_direct_spki: d.bytes()?,
        spki_rotation: decode_spki_rotation(d.bytes()?)?,
        spki_rotation_sig: d.bytes()?,
        issued_at_ms: d.u64()?,
    };
    d.end()?;
    Ok(fields)
}

/// Verifies `HostPins` and its embedded rotation record against the pinned origin key,
/// which must also be the key the pins name.
pub fn verify_host_pins<'a>(
    bytes: &'a [u8],
    signature: &[u8],
    origin_pub: &[u8],
) -> Result<HostPinsFields<'a>, CanonError> {
    let fields = decode_host_pins(bytes)?;
    if fields.ed25519_pub.as_slice() != origin_pub {
        return Err(CanonError::SignerMismatch);
    }
    if fields.spki_rotation.env_id != fields.env_id {
        return Err(CanonError::Malformed);
    }
    verify_record(bytes, &host_pins(&fields), origin_pub, signature)?;
    verify(
        origin_pub,
        &spki_rotation(&fields.spki_rotation),
        fields.spki_rotation_sig,
    )?;
    Ok(fields)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurgeProofFields<'a> {
    pub version: u64,
    pub transfer_id: &'a str,
    pub account: &'a str,
    pub old_owner_env: &'a str,
    pub successor_env: &'a str,
    pub old_epoch: u64,
    pub new_epoch: u64,
    pub purged_at_ms: u64,
    pub tombstone_digest: &'a [u8; 32],
}

fn encode_purge_proof(f: &PurgeProofFields<'_>) -> CanonicalMessage {
    Encoder::new(PURGE_PROOF_LABEL)
        .u64(f.version)
        .str(f.transfer_id)
        .str(f.account)
        .str(f.old_owner_env)
        .str(f.successor_env)
        .u64(f.old_epoch)
        .u64(f.new_epoch)
        .u64(f.purged_at_ms)
        .bytes(f.tombstone_digest)
        .finish()
}

pub fn purge_proof(f: &PurgeProofFields<'_>) -> Result<CanonicalMessage, CanonError> {
    if f.version != PURGE_PROOF_VERSION {
        return Err(CanonError::UnsupportedVersion);
    }
    Ok(encode_purge_proof(f))
}

fn decode_purge_proof(bytes: &[u8]) -> Result<PurgeProofFields<'_>, CanonError> {
    let mut d = Decoder::new(PURGE_PROOF_LABEL, bytes)?;
    let version = d.u64()?;
    if version != PURGE_PROOF_VERSION {
        return Err(CanonError::UnsupportedVersion);
    }
    let fields = PurgeProofFields {
        version,
        transfer_id: d.str()?,
        account: d.str()?,
        old_owner_env: d.str()?,
        successor_env: d.str()?,
        old_epoch: d.u64()?,
        new_epoch: d.u64()?,
        purged_at_ms: d.u64()?,
        tombstone_digest: d.arr32()?,
    };
    d.end()?;
    Ok(fields)
}

/// Rejects any version other than 1 before checking the signature.
pub fn verify_purge_proof<'a>(
    bytes: &'a [u8],
    signature: &[u8],
    old_owner_pub: &[u8],
) -> Result<PurgeProofFields<'a>, CanonError> {
    let fields = decode_purge_proof(bytes)?;
    verify_record(
        bytes,
        &encode_purge_proof(&fields),
        old_owner_pub,
        signature,
    )?;
    Ok(fields)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinerKind {
    Device,
    Daemon,
}

impl JoinerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JoinerKind::Device => "device",
            JoinerKind::Daemon => "daemon",
        }
    }
}

/// SPAKE2 AAD inputs (S2). `tls_spki_sha256` is all-zero when Mode 2 has no direct listener.
#[derive(Debug, Clone, Copy)]
pub struct PairAadFields<'a> {
    pub offer_id: &'a str,
    pub origin_env_id: &'a str,
    pub origin_ed25519_pub: &'a [u8; 32],
    pub origin_noise_x25519_pub: &'a [u8; 32],
    pub origin_sealing_x25519_pub: &'a [u8; 32],
    pub tls_spki_sha256: &'a [u8; 32],
    pub audience: &'a str,
    pub scopes: &'a [&'a str],
    pub expires_at_ms: u64,
    pub joiner_kind: JoinerKind,
    pub path_binding: &'a [u8; 32],
}

pub fn pair_aad(f: &PairAadFields<'_>) -> CanonicalMessage {
    Encoder::new(PAIR_AAD_LABEL)
        .str(f.offer_id)
        .str(f.origin_env_id)
        .bytes(f.origin_ed25519_pub)
        .bytes(f.origin_noise_x25519_pub)
        .bytes(f.origin_sealing_x25519_pub)
        .bytes(f.tls_spki_sha256)
        .str(f.audience)
        .str_set(f.scopes)
        .u64(f.expires_at_ms)
        .str(f.joiner_kind.as_str())
        .bytes(f.path_binding)
        .finish()
}

/// Mode 2 `path_binding = SHA-256("akort-pair-path-v1"‖session_id‖joiner_node‖origin_node)`.
pub fn pair_path_binding_mode2(session_id: &str, joiner_node: &str, origin_node: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(PAIR_PATH_LABEL);
    hasher.update(session_id);
    hasher.update(joiner_node);
    hasher.update(origin_node);
    hasher.finalize().into()
}

/// `handle = b64url(SHA-256("akort-rdv-v1"‖locator))`, unpadded.
pub fn rendezvous_handle(locator: &str) -> String {
    use base64::Engine;
    let mut hasher = Sha256::new();
    hasher.update(RENDEZVOUS_LABEL);
    hasher.update(locator);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize())
}

/// Rendezvous ciphertext AAD: `"akort-rdv-v1"‖handle`.
pub fn rendezvous_aad(handle: &str) -> Vec<u8> {
    [RENDEZVOUS_LABEL.as_bytes(), handle.as_bytes()].concat()
}

/// Coordination v2 namespace: `hex(SHA-256(env_pub))`.
pub fn coord_namespace(env_ed25519_pub: &[u8; 32]) -> String {
    hex::encode(sha256(env_ed25519_pub))
}

fn newline_text(fields: &[&str]) -> Result<CanonicalMessage, CanonError> {
    if fields.iter().any(|f| f.contains('\n')) {
        return Err(CanonError::FieldContainsNewline);
    }
    Ok(CanonicalMessage(fields.join("\n").into_bytes()))
}

/// `akort-enroll-v2\n{ns}\n{operator_pub_b64}\n{issued_at_ms}\n{nonce_b64}`, signed by `env_pub`.
pub fn coord_enroll_v2(
    ns: &str,
    operator_pub_b64: &str,
    issued_at_ms: u64,
    nonce_b64: &str,
) -> Result<CanonicalMessage, CanonError> {
    newline_text(&[
        COORD_ENROLL_V2_LABEL,
        ns,
        operator_pub_b64,
        &issued_at_ms.to_string(),
        nonce_b64,
    ])
}

/// `akort-revocation-v2\n{ns}\n{environment_id}\n{device_id}\n{issued_at_ms}\n{nonce_b64}`.
pub fn coord_revocation_v2(
    ns: &str,
    environment_id: &str,
    device_id: &str,
    issued_at_ms: u64,
    nonce_b64: &str,
) -> Result<CanonicalMessage, CanonError> {
    newline_text(&[
        COORD_REVOCATION_V2_LABEL,
        ns,
        environment_id,
        device_id,
        &issued_at_ms.to_string(),
        nonce_b64,
    ])
}

pub fn sign(key: &SigningKey, message: &CanonicalMessage) -> [u8; 64] {
    key.sign(message.as_bytes()).to_bytes()
}

/// Strict Ed25519 verification: rejects weak keys, non-canonical and malleable signatures.
pub fn verify(
    public_key: &[u8],
    message: &CanonicalMessage,
    signature: &[u8],
) -> Result<(), CanonError> {
    let key_bytes: &[u8; 32] = public_key
        .try_into()
        .map_err(|_| CanonError::InvalidPublicKey)?;
    let key = VerifyingKey::from_bytes(key_bytes).map_err(|_| CanonError::InvalidPublicKey)?;
    if key.is_weak() {
        return Err(CanonError::InvalidPublicKey);
    }
    let sig_bytes: &[u8; 64] = signature
        .try_into()
        .map_err(|_| CanonError::InvalidSignature)?;
    key.verify_strict(message.as_bytes(), &Signature::from_bytes(sig_bytes))
        .map_err(|_| CanonError::InvalidSignature)
}

fn verify_record(
    stored: &[u8],
    reencoded: &CanonicalMessage,
    public_key: &[u8],
    signature: &[u8],
) -> Result<(), CanonError> {
    if reencoded.as_bytes() != stored {
        return Err(CanonError::Malformed);
    }
    verify(public_key, reencoded, signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    #[test]
    fn bundle_wire_encoders_bind_every_field_and_sort_sets() {
        let refs = [
            ArtifactRef {
                kind: "log",
                id: "b",
                revision: 1,
                environment_id: "e",
            },
            ArtifactRef {
                kind: "log",
                id: "a",
                revision: 1,
                environment_id: "e",
            },
        ];
        let reversed = [refs[1], refs[0]];
        let base = LaneReturnFields {
            dispatch_id: "d",
            lane_id: "l",
            repo_id: "r",
            owner_epoch: 1,
            dispatch_fence: 2,
            base_sha: "b0",
            dispatched_sha: "d0",
            result_head_sha: "h0",
            bundle_sha256: "s0",
            test_artifact_refs: &refs,
        };
        let m = lane_return_attestation(&base);
        assert_eq!(
            m,
            lane_return_attestation(&LaneReturnFields {
                test_artifact_refs: &reversed,
                ..base
            })
        );
        for changed in [
            LaneReturnFields {
                dispatch_fence: 3,
                ..base
            },
            LaneReturnFields {
                owner_epoch: 2,
                ..base
            },
            LaneReturnFields {
                result_head_sha: "h1",
                ..base
            },
            LaneReturnFields {
                test_artifact_refs: &refs[..1],
                ..base
            },
        ] {
            assert_ne!(lane_return_attestation(&changed), m);
        }
        let prereqs = ["b", "a"];
        let manifest = BundleManifestFields {
            dispatch_id: "d",
            repo_id: "r",
            expected_prerequisites: &prereqs,
            advertised_ref: "refs/x",
            expected_tip_sha: "t",
            bundle_sha256: "s",
            owner_epoch: 1,
            dispatch_fence: 1,
        };
        assert_eq!(
            bundle_manifest(&manifest),
            bundle_manifest(&BundleManifestFields {
                expected_prerequisites: &["a", "b"],
                ..manifest
            })
        );
        assert_ne!(
            bundle_manifest(&manifest),
            bundle_manifest(&BundleManifestFields {
                dispatch_fence: 2,
                ..manifest
            })
        );
        let empty = EmptyDeltaFields {
            repo_id: "r",
            base_sha: "b",
            tip_sha: "b",
            ref_name: "refs/x",
            dispatch_id: "d",
            owner_epoch: 1,
            dispatch_fence: 1,
        };
        assert_ne!(
            empty_delta_notice(&empty),
            empty_delta_notice(&EmptyDeltaFields {
                tip_sha: "c",
                ..empty
            })
        );
        let no_change = NoChangeReturnFields {
            dispatch_id: "d",
            lane_id: "l",
            repo_id: "r",
            dispatched_sha: "d0",
            clean_tree_digest: "c",
            test_artifact_refs: &refs,
            owner_epoch: 1,
            dispatch_fence: 1,
        };
        assert_ne!(
            no_change_return(&no_change),
            no_change_return(&NoChangeReturnFields {
                clean_tree_digest: "x",
                ..no_change
            })
        );
        let k = key();
        let sig = sign(&k, &m);
        assert!(verify(k.verifying_key().as_bytes(), &m, &sig).is_ok());
        assert!(
            verify(
                k.verifying_key().as_bytes(),
                &lane_return_attestation(&LaneReturnFields {
                    dispatch_fence: 9,
                    ..base
                }),
                &sig
            )
            .is_err()
        );
    }

    #[test]
    fn subscribe_scope_digest_binds_every_scope_field() {
        let base = SubscribeScope {
            collection: "threads",
            filter: "",
            environment_id: "env-a",
            mission_id: Some("m1"),
            ..Default::default()
        };
        let d = subscribe_scope_digest(&base);
        let widened = [
            SubscribeScope {
                collection: "missions",
                ..base
            },
            SubscribeScope {
                filter: "x",
                ..base
            },
            SubscribeScope {
                environment_id: "env-b",
                ..base
            },
            SubscribeScope {
                mission_id: None,
                ..base
            },
            SubscribeScope {
                mission_id: Some(""),
                ..base
            },
            SubscribeScope {
                node_id: Some("n"),
                ..base
            },
            SubscribeScope {
                thread_id: Some("t"),
                ..base
            },
            SubscribeScope {
                turn_id: Some("u"),
                ..base
            },
            SubscribeScope {
                entity_id: Some("e"),
                ..base
            },
            SubscribeScope {
                project_id: Some("p"),
                ..base
            },
        ];
        for scope in widened {
            assert_ne!(subscribe_scope_digest(&scope), d, "{scope:?}");
        }
        assert_eq!(subscribe_scope_digest(&base), d);
    }

    fn pk() -> [u8; 32] {
        key().verifying_key().to_bytes()
    }

    fn rotation() -> SpkiRotationFields<'static> {
        SpkiRotationFields {
            env_id: "env-a",
            rotation_seq: 2,
            current_spki: &[0xA1; 32],
            current_not_after_ms: 2_000,
            next_spki: Some(&[0xB2; 32]),
            next_not_before_ms: 1_500,
            issued_at_ms: 1_000,
        }
    }

    fn grant() -> CacheReadGrantFields<'static> {
        CacheReadGrantFields {
            device_id: "dev-1",
            principal_id: "p-1",
            interest_scope: "missions",
            grant_expires_at_ms: 900,
            owner_epoch: 1,
        }
    }

    fn cert() -> DeviceCertFields<'static> {
        DeviceCertFields {
            device_id: "dev-1",
            principal_id: "p-1",
            issuer_env_id: "env-a",
            ed25519_pub: &[1; 32],
            x25519_pub: &[2; 32],
            scopes: vec!["write", "read"],
            issued_at_ms: 5,
        }
    }

    fn purge(version: u64) -> PurgeProofFields<'static> {
        PurgeProofFields {
            version,
            transfer_id: "t-1",
            account: "acct",
            old_owner_env: "env-a",
            successor_env: "env-b",
            old_epoch: 1,
            new_epoch: 2,
            purged_at_ms: 77,
            tombstone_digest: &[9; 32],
        }
    }

    fn all_messages() -> Vec<(&'static str, CanonicalMessage)> {
        let digest = [9u8; 32];
        let cb = h_cd(DestinationBinding::DestChallenge(b"nonce"));
        vec![
            (
                "peer_envelope",
                peer_envelope(&PeerEnvelopeFields {
                    origin_env_id: "env-a",
                    destination_env_id: "env-b",
                    message_id: "m1",
                    sent_at_ms: 42,
                    payload: b"payload",
                }),
            ),
            (
                "forwarded_command",
                forwarded_command(&ForwardedCommandFields {
                    device_id: "dev-1",
                    principal_id: "p-1",
                    target_env_id: "env-b",
                    method: "/akort.v1.MissionService/StartMission",
                    payload: b"cmd",
                    client_request_id: "req-1",
                    owner_epoch: 3,
                    dispatch_fence: 4,
                    operation_scope: "write",
                    expires_at_ms: 99,
                }),
            ),
            (
                "device_read_proof",
                device_read_proof(&DeviceReadProofFields {
                    device_id: "dev-1",
                    principal_id: "p-1",
                    destination_env_id: "env-b",
                    method: SYNC_EVENTS_METHOD,
                    request_sha256: &digest,
                    subscription_id: Some("sub-1"),
                    interest_scope_digest: &interest_scope_digest(&["b", "a"]),
                    channel_binding_hash: &cb,
                    read_nonce: b"rn",
                    issued_at_ms: 10,
                    expires_at_ms: 20,
                }),
            ),
            ("cache_read_grant", cache_read_grant(&grant())),
            ("device_cert", device_cert(&cert())),
            ("spki_rotation", spki_rotation(&rotation())),
            (
                "host_pins",
                host_pins(&HostPinsFields {
                    env_id: "env-a",
                    ed25519_pub: &[1; 32],
                    noise_x25519_pub: &[2; 32],
                    sealing_x25519_pub: &[3; 32],
                    origin_direct_spki: &[4; 32],
                    spki_rotation: rotation(),
                    spki_rotation_sig: &[5; 64],
                    issued_at_ms: 1_000,
                }),
            ),
            ("purge_proof", purge_proof(&purge(1)).unwrap()),
            (
                "pair_aad",
                pair_aad(&PairAadFields {
                    offer_id: "offer-1",
                    origin_env_id: "env-a",
                    origin_ed25519_pub: &[1; 32],
                    origin_noise_x25519_pub: &[2; 32],
                    origin_sealing_x25519_pub: &[3; 32],
                    tls_spki_sha256: &[0; 32],
                    audience: "phone",
                    scopes: &["write", "read", "read"],
                    expires_at_ms: 600,
                    joiner_kind: JoinerKind::Device,
                    path_binding: &pair_path_binding_mode2("s", "jn", "on"),
                }),
            ),
            (
                "coord_enroll_v2",
                coord_enroll_v2(&coord_namespace(&[1; 32]), "op", 1, "nn").unwrap(),
            ),
            (
                "coord_revocation_v2",
                coord_revocation_v2(&coord_namespace(&[1; 32]), "env-a", "dev-1", 1, "nn").unwrap(),
            ),
        ]
    }

    #[test]
    fn canon_peer_envelope_exact_bytes() {
        let message = peer_envelope(&PeerEnvelopeFields {
            origin_env_id: "a",
            destination_env_id: "b",
            message_id: "",
            sent_at_ms: 1,
            payload: b"",
        });
        let mut expected = Vec::new();
        expected.extend_from_slice(&22u64.to_be_bytes());
        expected.extend_from_slice(b"akort-peer-envelope-v1");
        for field in [&b"a"[..], b"b", b""] {
            expected.extend_from_slice(&(field.len() as u64).to_be_bytes());
            expected.extend_from_slice(field);
        }
        expected.extend_from_slice(&8u64.to_be_bytes());
        expected.extend_from_slice(&1u64.to_be_bytes());
        expected.extend_from_slice(&32u64.to_be_bytes());
        expected.extend_from_slice(&sha256(b""));
        assert_eq!(message.as_bytes(), expected.as_slice());
    }

    #[test]
    fn canon_golden_vectors() {
        let golden = [
            (
                "peer_envelope",
                "9aa59ed2a5f40c67fd5b656a40c49165940331eb3a25adb05802ab4a50df3c63",
            ),
            (
                "forwarded_command",
                "c49ed4d65139bb649b7ea184875b0824de3b0d7721c514054bd106c92aa86b6c",
            ),
            (
                "device_read_proof",
                "3d4f617a274d9f3f2f4b1aed57deb021e7f0e2405f0003ca46453742ea7e22e3",
            ),
            (
                "cache_read_grant",
                "f5af6d1b0c455427e142a5f2ccdc6c7ce3e2cde692b695574681d9ba4054c814",
            ),
            (
                "device_cert",
                "745d07994707e3bc43ee18c475a247d583b28d9baefc059cc79b4a1e8c3661be",
            ),
            (
                "spki_rotation",
                "0793a60f82666650d07b64b6db930111c5e0064bc7f1337957dee4329bb8bcf9",
            ),
            (
                "host_pins",
                "14a5bdf9ddc06cbbc92eb13b87543133115a77ef119c09df5405f9a17fcaae6f",
            ),
            (
                "purge_proof",
                "0cdeba67945a6c11ff7e1c8b1327d8d7d9bfd8743e8f27a8992032ee4886ca85",
            ),
            (
                "pair_aad",
                "9b89618a6f09ca4051cec290cca64f595bf50f2b2913604063071f8ce00972fe",
            ),
            (
                "coord_enroll_v2",
                "b3439076424e2984c22cedc44a79298877615ac45d653bf181c33c25dfecb3f1",
            ),
            (
                "coord_revocation_v2",
                "40347283e8e5b62e5a94453a083a1780e222499808aeeb4b8584745dccd23c13",
            ),
        ];
        let actual = all_messages();
        assert_eq!(actual.len(), golden.len());
        for ((name, message), (golden_name, golden_hex)) in actual.iter().zip(golden) {
            assert_eq!(*name, golden_name);
            assert_eq!(hex::encode(message.sha256()), golden_hex, "{name}");
        }
    }

    // Independent vectors from Python: hashlib.sha256(b"akort-rdv-v1" + b"ABCD2345") etc.
    #[test]
    fn canon_mode2_formulas_match_external_vectors() {
        let handle = rendezvous_handle("ABCD2345");
        assert_eq!(handle, "x5VeIjc-A8pgnBe1ys5i_WtRau13xvtN7i9eu7D13do");
        assert_eq!(
            hex::encode(rendezvous_aad(&handle)),
            "616b6f72742d7264762d763178355665496a632d413870676e426531797335695f577452617531337876744e376939657537443133646f"
        );
        assert_eq!(
            hex::encode(pair_path_binding_mode2(
                "sess-1",
                &"a".repeat(64),
                &"b".repeat(64)
            )),
            "d64593f330f51778d0ec8a549eb926e82070fa36dc36b2a7e6742431a898eccc"
        );
    }

    #[test]
    fn canon_derived_digest_goldens() {
        assert_eq!(
            hex::encode(h_cg(GatewayBinding::TlsExporter(&[1; 32]))),
            "59012e7a164908176718c6979df5ce27a46969ebec5c182d61b0e053464b3458"
        );
        assert_eq!(
            hex::encode(h_cg(GatewayBinding::NoiseHandshake(&[1; 32]))),
            "56aebacaa2f89e54a45c022b1d1e2201344cb35dfeeedf34f5b8a3d7615202c1"
        );
        assert_eq!(
            hex::encode(h_cd(DestinationBinding::NoiseHandshake(&[1; 32]))),
            "2ad3a94034d6ec305f283022ce01a1961037e8335371e5cb5177b8a12ed9a01f"
        );
        assert_eq!(
            hex::encode(subscribe_request_sha256(&SubscribeRequestFields {
                interest_id: "i",
                generation: 1,
                target: Some(TargetFields {
                    environment_id: "env-b",
                    project_id: None,
                    mission_id: Some("m"),
                    node_id: None,
                    thread_id: None,
                    turn_id: None,
                    entity_id: None,
                    owner_epoch: 1,
                }),
                collection: "missions",
                filter: "",
                after_cursor: Some(7),
                stream_epoch: None,
            })),
            "54025e4c993b1766c96c285af31a47ea91260b858bfea5cecb5af59dc3c1209f"
        );
        assert_eq!(
            coord_namespace(&[1; 32]),
            "72cd6e8422c407fb6d098690f1130b7ded7ec2f7f5e1d30bd9d521f015363793"
        );
    }

    #[test]
    fn canon_coord_v2_text_matches_wire_contract() {
        let revoke = coord_revocation_v2("ns", "env", "dev", 4, "n").unwrap();
        assert_eq!(
            revoke.as_bytes(),
            b"akort-revocation-v2\nns\nenv\ndev\n4\nn"
        );
        let enroll = coord_enroll_v2("ns", "op", 4, "n").unwrap();
        assert_eq!(enroll.as_bytes(), b"akort-enroll-v2\nns\nop\n4\nn");
        assert_eq!(
            coord_revocation_v2("ns", "env\nx", "dev", 4, "n"),
            Err(CanonError::FieldContainsNewline)
        );
    }

    #[test]
    fn canon_labels_are_distinct() {
        let mut labels = vec![
            PEER_ENVELOPE_LABEL,
            FWD_CMD_LABEL,
            READ_PROOF_LABEL,
            CHANNEL_BINDING_LABEL,
            INTEREST_SCOPE_LABEL,
            SUBSCRIBE_LABEL,
            CACHE_READ_GRANT_LABEL,
            DEVICE_CERT_LABEL,
            SPKI_ROTATION_LABEL,
            HOST_PINS_LABEL,
            PURGE_PROOF_LABEL,
            RENDEZVOUS_LABEL,
            PAIR_AAD_LABEL,
            PAIR_PATH_LABEL,
            COORD_ENROLL_V2_LABEL,
            COORD_REVOCATION_V2_LABEL,
        ];
        let count = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), count);
    }

    #[test]
    fn canon_length_prefix_prevents_field_shifting() {
        let shifted = |origin, destination| {
            peer_envelope(&PeerEnvelopeFields {
                origin_env_id: origin,
                destination_env_id: destination,
                message_id: "m",
                sent_at_ms: 1,
                payload: b"",
            })
        };
        assert_ne!(shifted("ab", "c"), shifted("a", "bc"));
        assert_eq!(
            interest_scope_digest(&["b", "a", "a"]),
            interest_scope_digest(&["a", "b"])
        );
        assert_ne!(
            interest_scope_digest(&["ab"]),
            interest_scope_digest(&["a", "b"])
        );
    }

    #[test]
    fn canon_bindings_are_hop_separated() {
        let h = [3u8; 32];
        assert_ne!(
            h_cg(GatewayBinding::NoiseHandshake(&h)),
            h_cd(DestinationBinding::NoiseHandshake(&h))
        );
        assert_ne!(
            h_cg(GatewayBinding::TlsExporter(&h)),
            h_cg(GatewayBinding::NoiseHandshake(&h))
        );
    }

    #[test]
    fn canon_optional_fields_are_unambiguous() {
        let with_next = |next: Option<&'static [u8]>| {
            spki_rotation(&SpkiRotationFields {
                next_spki: next,
                ..rotation()
            })
        };
        assert_ne!(with_next(None), with_next(Some(b"")));
        let read = |sub: Option<&'static str>| {
            device_read_proof(&DeviceReadProofFields {
                device_id: "d",
                principal_id: "p",
                destination_env_id: "e",
                method: "m",
                request_sha256: &[0; 32],
                subscription_id: sub,
                interest_scope_digest: &[0; 32],
                channel_binding_hash: &[0; 32],
                read_nonce: b"n",
                issued_at_ms: 1,
                expires_at_ms: 2,
            })
        };
        assert_eq!(read(None), read(Some("")), "plan: subscription_id|\"\"");
    }

    #[test]
    fn canon_sign_verify_golden_and_roundtrip() {
        let message = cache_read_grant(&grant());
        let sig = sign(&key(), &message);
        assert_eq!(
            hex::encode(sig),
            "0a2edceb225568efb256e28dea39b88d7643f7fcad1d281dd81c565f3749ed1da2ec7e40ddbcf31ea5553addea7a02a850d2ba6a159862276619e35a9ac9b509"
        );
        assert_eq!(verify(&pk(), &message, &sig), Ok(()));
    }

    #[test]
    fn canon_verify_rejects_tampering() {
        let sk = key();
        for (name, message) in all_messages() {
            let sig = sign(&sk, &message);
            assert_eq!(verify(&pk(), &message, &sig), Ok(()), "{name}");

            let mut bytes = message.as_bytes().to_vec();
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            let tampered = CanonicalMessage(bytes);
            assert_eq!(
                verify(&pk(), &tampered, &sig),
                Err(CanonError::InvalidSignature),
                "{name}"
            );

            let mut bad_sig = sig;
            bad_sig[0] ^= 1;
            assert_eq!(
                verify(&pk(), &message, &bad_sig),
                Err(CanonError::InvalidSignature)
            );

            let other = SigningKey::from_bytes(&[8u8; 32])
                .verifying_key()
                .to_bytes();
            assert_eq!(
                verify(&other, &message, &sig),
                Err(CanonError::InvalidSignature)
            );
        }
    }

    #[test]
    fn canon_verify_rejects_malformed_inputs() {
        let message = cache_read_grant(&grant());
        let sig = sign(&key(), &message);
        assert_eq!(
            verify(&pk()[..31], &message, &sig),
            Err(CanonError::InvalidPublicKey)
        );
        assert_eq!(
            verify(&pk(), &message, &sig[..63]),
            Err(CanonError::InvalidSignature)
        );
        let mut identity = [0u8; 32];
        identity[0] = 1;
        assert_eq!(
            verify(&identity, &message, &sig),
            Err(CanonError::InvalidPublicKey)
        );
    }

    #[test]
    fn canon_field_change_changes_signature_input() {
        let base = ForwardedCommandFields {
            device_id: "d",
            principal_id: "p",
            target_env_id: "t",
            method: "m",
            payload: b"x",
            client_request_id: "c",
            owner_epoch: 1,
            dispatch_fence: 1,
            operation_scope: "write",
            expires_at_ms: 1,
        };
        let original = forwarded_command(&base);
        let variants = [
            ForwardedCommandFields {
                method: "m2",
                ..base
            },
            ForwardedCommandFields {
                payload: b"y",
                ..base
            },
            ForwardedCommandFields {
                dispatch_fence: 2,
                ..base
            },
            ForwardedCommandFields {
                owner_epoch: 2,
                ..base
            },
            ForwardedCommandFields {
                expires_at_ms: 2,
                ..base
            },
            ForwardedCommandFields {
                target_env_id: "t2",
                ..base
            },
        ];
        for variant in variants {
            assert_ne!(forwarded_command(&variant), original);
        }
    }

    #[test]
    fn canon_cache_grant_reverifies_stored_bytes() {
        let blob = cache_read_grant(&grant());
        let sig = sign(&key(), &blob);
        let stored = blob.as_bytes().to_vec();
        assert_eq!(verify_cache_read_grant(&stored, &sig, &pk()), Ok(grant()));

        let other = sign(&SigningKey::from_bytes(&[8u8; 32]), &blob);
        assert_eq!(
            verify_cache_read_grant(&stored, &other, &pk()),
            Err(CanonError::InvalidSignature)
        );
        let mut trailing = stored.clone();
        trailing.push(0);
        assert_eq!(
            verify_cache_read_grant(&trailing, &sig, &pk()),
            Err(CanonError::Malformed)
        );
        let later = cache_read_grant(&CacheReadGrantFields {
            grant_expires_at_ms: 901,
            ..grant()
        });
        assert_eq!(
            verify_cache_read_grant(later.as_bytes(), &sig, &pk()),
            Err(CanonError::InvalidSignature)
        );
        assert_eq!(
            verify_cache_read_grant(device_cert(&cert()).as_bytes(), &sig, &pk()),
            Err(CanonError::Malformed)
        );
    }

    #[test]
    fn canon_device_cert_and_rotation_roundtrip() {
        let bytes = device_cert(&cert());
        let sig = sign(&key(), &bytes);
        let decoded = verify_device_cert(bytes.as_bytes(), &sig, &pk()).unwrap();
        assert_eq!(decoded.scopes, vec!["read", "write"]);
        assert_eq!(device_cert(&decoded), bytes);

        let record = spki_rotation(&rotation());
        let sig = sign(&key(), &record);
        assert_eq!(
            verify_spki_rotation(record.as_bytes(), &sig, &pk()),
            Ok(rotation())
        );
    }

    #[test]
    fn canon_host_pins_verify_embedded_rotation_and_signer() {
        let origin = pk();
        let record = spki_rotation(&rotation());
        let record_sig = sign(&key(), &record);
        let pins = |rotation_sig: &[u8]| {
            host_pins(&HostPinsFields {
                env_id: "env-a",
                ed25519_pub: &origin,
                noise_x25519_pub: &[2; 32],
                sealing_x25519_pub: &[3; 32],
                origin_direct_spki: &[4; 32],
                spki_rotation: rotation(),
                spki_rotation_sig: rotation_sig,
                issued_at_ms: 1_000,
            })
        };
        let good = pins(&record_sig);
        let sig = sign(&key(), &good);
        let decoded = verify_host_pins(good.as_bytes(), &sig, &origin).unwrap();
        assert_eq!(decoded.spki_rotation, rotation());

        let forged = pins(&[0; 64]);
        let forged_sig = sign(&key(), &forged);
        assert_eq!(
            verify_host_pins(forged.as_bytes(), &forged_sig, &origin),
            Err(CanonError::InvalidSignature)
        );
        let other = SigningKey::from_bytes(&[8u8; 32])
            .verifying_key()
            .to_bytes();
        assert_eq!(
            verify_host_pins(good.as_bytes(), &sig, &other),
            Err(CanonError::SignerMismatch)
        );
    }

    #[test]
    fn canon_purge_proof_rejects_other_versions_before_signature() {
        let good = purge_proof(&purge(1)).unwrap();
        let sig = sign(&key(), &good);
        assert_eq!(
            verify_purge_proof(good.as_bytes(), &sig, &pk()),
            Ok(purge(1))
        );
        assert_eq!(purge_proof(&purge(2)), Err(CanonError::UnsupportedVersion));
        let v2 = encode_purge_proof(&purge(2));
        let v2_sig = sign(&key(), &v2);
        assert_eq!(
            verify_purge_proof(v2.as_bytes(), &v2_sig, &pk()),
            Err(CanonError::UnsupportedVersion)
        );
    }

    #[test]
    fn canon_timestamps_are_millisecond_aligned() {
        let ts = |seconds, nanos| prost_types::Timestamp { seconds, nanos };
        assert_eq!(timestamp_ms(&ts(1, 2_000_000)), Ok(1_002));
        assert_eq!(timestamp_from_ms(1_002).unwrap(), ts(1, 2_000_000));
        assert!(timestamp_from_ms((MAX_TIMESTAMP_SECONDS as u64 + 1) * 1_000).is_err());
        assert!(timestamp_ms(&ts(MAX_TIMESTAMP_SECONDS + 1, 0)).is_err());
        assert!(timestamp_ms(&ts(MAX_TIMESTAMP_SECONDS, 999_000_000)).is_ok());
        assert_eq!(
            timestamp_ms(&ts(1, 2_000_001)),
            Err(CanonError::SubMillisecondTimestamp)
        );
        assert_eq!(timestamp_ms(&ts(-1, 0)), Err(CanonError::InvalidTimestamp));
        assert_eq!(
            timestamp_ms(&ts(1, 1_000_000_000)),
            Err(CanonError::InvalidTimestamp)
        );
        assert_eq!(
            timestamp_ms(&ts(i64::MAX, 0)),
            Err(CanonError::InvalidTimestamp)
        );
        assert_eq!(check_unexpired(9, 10), Ok(()));
        assert_eq!(check_unexpired(10, 10), Err(CanonError::Expired));
    }
}
