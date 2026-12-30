//! Wire types for the frozen coordination contract. Requests deny unknown fields.

use actix_web::error::QueryPayloadError;
use actix_web::web;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::crypto;
use crate::error::ApiError;

pub const MAX_RENDEZVOUS_CIPHERTEXT_BYTES: usize = 16_384;
pub const MAX_RENDEZVOUS_TTL_SECS: u64 = 600;
pub const MAX_FRAME_CIPHERTEXT_BYTES: usize = 1_048_576;
/// Largest JSON body or WS text frame: a 1 MiB ciphertext as base64url plus envelope.
pub const MAX_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PUSH_TOKEN_LEN: usize = 4096;
pub const MAX_REVOCATION_NONCE_BYTES: usize = 64;

fn charset_ok(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `environment_id`, `device_id`, `session_id`: `^[A-Za-z0-9_-]{1,64}$`.
pub fn is_valid_id(value: &str) -> bool {
    charset_ok(value, 1, 64)
}

/// Rendezvous handle: `^[A-Za-z0-9_-]{22,64}$`.
pub fn is_valid_handle(value: &str) -> bool {
    charset_ok(value, 22, 64)
}

/// Wakeup `opaque_nonce`: `^[A-Za-z0-9_-]{16,64}$`.
pub fn is_valid_opaque_nonce(value: &str) -> bool {
    charset_ok(value, 16, 64)
}

/// `node_id`: 64 lowercase hex chars (SHA-256 of the Ed25519 public key).
pub fn is_valid_node_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn require(ok: bool, code: &'static str) -> Result<(), ApiError> {
    if ok {
        Ok(())
    } else {
        Err(ApiError::Validation(code))
    }
}

fn decode_bounded(value: &str, max: usize, code: &'static str) -> Result<Vec<u8>, ApiError> {
    let bytes = crypto::b64_decode(value).map_err(|_| ApiError::Validation(code))?;
    require(!bytes.is_empty() && bytes.len() <= max, code)?;
    Ok(bytes)
}

/// Parses a JSON body or WS text frame, mapping serde failures through [`ApiError::from_deserialize`].
pub fn parse_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ApiError> {
    if bytes.len() > MAX_JSON_BODY_BYTES {
        return Err(ApiError::PayloadTooLarge);
    }
    serde_json::from_slice(bytes).map_err(|e| ApiError::from_deserialize(&e, "invalid_body"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusBody {
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRendezvousRequest {
    pub handle: String,
    pub ciphertext_b64: String,
    pub ttl_secs: u64,
}

impl CreateRendezvousRequest {
    /// Returns the decoded ciphertext.
    pub fn validate(&self) -> Result<Vec<u8>, ApiError> {
        require(is_valid_handle(&self.handle), "invalid_handle")?;
        require(
            (1..=MAX_RENDEZVOUS_TTL_SECS).contains(&self.ttl_secs),
            "invalid_ttl",
        )?;
        decode_bounded(
            &self.ciphertext_b64,
            MAX_RENDEZVOUS_CIPHERTEXT_BYTES,
            "invalid_ciphertext",
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRendezvousResponse {
    pub handle: String,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RendezvousOffer {
    pub handle: String,
    pub ciphertext_b64: String,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    IceOffer,
    IceAnswer,
    IceCandidate,
    DirectUpgraded,
    DirectLost,
    /// The sender ended this session; the 1-byte ciphertext is its reason code. Forwarded like
    /// any signal.
    SessionClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPath {
    Relay,
    Direct,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataFrame {
    pub source_id: String,
    pub dest_id: String,
    pub session_id: String,
    pub byte_len: u64,
    pub timestamp_ms: u64,
    pub ciphertext_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalFrame {
    pub source_id: String,
    pub dest_id: String,
    pub session_id: String,
    pub timestamp_ms: u64,
    pub kind: SignalKind,
    pub ciphertext_b64: String,
}

/// A forwardable frame: WS `data`/`signal` and the `POST /v1/relay` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayFrame {
    Data(DataFrame),
    Signal(SignalFrame),
}

impl RelayFrame {
    pub fn source_id(&self) -> &str {
        match self {
            Self::Data(f) => &f.source_id,
            Self::Signal(f) => &f.source_id,
        }
    }

    pub fn dest_id(&self) -> &str {
        match self {
            Self::Data(f) => &f.dest_id,
            Self::Signal(f) => &f.dest_id,
        }
    }

    pub fn session_id(&self) -> &str {
        match self {
            Self::Data(f) => &f.session_id,
            Self::Signal(f) => &f.session_id,
        }
    }

    pub fn timestamp_ms(&self) -> u64 {
        match self {
            Self::Data(f) => f.timestamp_ms,
            Self::Signal(f) => f.timestamp_ms,
        }
    }

    pub fn ciphertext_b64(&self) -> &str {
        match self {
            Self::Data(f) => &f.ciphertext_b64,
            Self::Signal(f) => &f.ciphertext_b64,
        }
    }

    /// Format checks only (ids, base64, size, `byte_len`); callers authenticate `source_id`.
    pub fn validate(&self) -> Result<Vec<u8>, ApiError> {
        require(is_valid_node_id(self.source_id()), "invalid_node_id")?;
        require(is_valid_node_id(self.dest_id()), "invalid_node_id")?;
        require(is_valid_id(self.session_id()), "invalid_id")?;
        let bytes = crypto::b64_decode(self.ciphertext_b64())
            .map_err(|_| ApiError::Validation("invalid_ciphertext"))?;
        require(!bytes.is_empty(), "invalid_ciphertext")?;
        require(
            bytes.len() <= MAX_FRAME_CIPHERTEXT_BYTES,
            "ciphertext_too_large",
        )?;
        if let Self::Data(f) = self {
            require(f.byte_len == bytes.len() as u64, "byte_len_mismatch")?;
        }
        Ok(bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloFrame {
    pub node_pub_b64: String,
    pub environment_id: String,
    pub sig_b64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AckFrame {
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientFrame {
    Hello(HelloFrame),
    Data(DataFrame),
    Signal(SignalFrame),
    /// Cumulative: frees every queued frame for this node with `seq <= ack.seq`.
    Ack(AckFrame),
}

/// A forwarded frame plus its per-destination delivery `seq`; receivers dedupe on
/// `(relay_instance_id, seq)` from the connection's `welcome`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sequenced<T> {
    pub seq: u64,
    #[serde(flatten)]
    pub frame: T,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    Challenge {
        nonce_b64: String,
    },
    /// `relay_instance_id` is random per relay process and `seq` restarts with it: receivers
    /// dedupe on `(relay_instance_id, seq)` and reset their dedupe state when it changes.
    Welcome {
        node_id: String,
        queued: usize,
        relay_instance_id: String,
    },
    Data(Sequenced<DataFrame>),
    Signal(Sequenced<SignalFrame>),
    Error {
        error: String,
    },
}

impl ServerFrame {
    pub fn relayed(seq: u64, frame: RelayFrame) -> Self {
        match frame {
            RelayFrame::Data(frame) => Self::Data(Sequenced { seq, frame }),
            RelayFrame::Signal(frame) => Self::Signal(Sequenced { seq, frame }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Live,
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayResponse {
    pub delivered: Delivery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Apns,
    Fcm,
    Test,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apns => "apns",
            Self::Fcm => "fcm",
            Self::Test => "test",
        }
    }
}

/// Per-environment privacy mode and the server-wide wake policy share this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyMode {
    Typed,
    Generic,
}

impl PrivacyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Typed => "typed",
            Self::Generic => "generic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeKind {
    NeedsYou,
    WaveDone,
    CiFailed,
    Generic,
}

impl WakeKind {
    pub const ALL: [WakeKind; 4] = [
        WakeKind::NeedsYou,
        WakeKind::WaveDone,
        WakeKind::CiFailed,
        WakeKind::Generic,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs_you",
            Self::WaveDone => "wave_done",
            Self::CiFailed => "ci_failed",
            Self::Generic => "generic",
        }
    }
}

/// Body of both `PUT` and `DELETE /v1/push/registrations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushRegistrationRequest {
    pub environment_id: String,
    pub platform: Platform,
    pub push_token: String,
    pub privacy_mode: PrivacyMode,
    pub sender_pub_b64: String,
    pub issued_at_ms: u64,
    pub sig_b64: String,
}

impl PushRegistrationRequest {
    pub fn validate(&self) -> Result<(), ApiError> {
        require(is_valid_id(&self.environment_id), "invalid_id")?;
        require(
            !self.push_token.is_empty()
                && self.push_token.len() <= MAX_PUSH_TOKEN_LEN
                && !self.push_token.contains('\n'),
            "invalid_push_token",
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushRegistrationResponse {
    pub environment_id: String,
    pub privacy_mode: PrivacyMode,
    pub registrations: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeupRequest {
    pub environment_id: String,
    pub wake_kind: WakeKind,
    pub opaque_nonce: String,
}

impl WakeupRequest {
    pub fn validate(&self) -> Result<(), ApiError> {
        require(is_valid_id(&self.environment_id), "invalid_id")?;
        require(is_valid_opaque_nonce(&self.opaque_nonce), "invalid_nonce")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeupResponse {
    pub delivered: usize,
}

/// Stored and returned verbatim; the server never creates or alters envelopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationEnvelope {
    pub environment_id: String,
    pub device_id: String,
    pub operator_pub_b64: String,
    pub issued_at_ms: u64,
    pub nonce_b64: String,
    pub signature_b64: String,
}

impl RevocationEnvelope {
    pub fn validate(&self) -> Result<(), ApiError> {
        require(is_valid_id(&self.environment_id), "invalid_id")?;
        require(is_valid_id(&self.device_id), "invalid_id")?;
        decode_bounded(&self.nonce_b64, MAX_REVOCATION_NONCE_BYTES, "invalid_nonce").map(drop)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationAccepted {
    pub accepted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationListQuery {
    #[serde(default)]
    pub since_ms: Option<u64>,
    #[serde(default)]
    pub operator_pub_b64: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationListResponse {
    pub revocations: Vec<RevocationEnvelope>,
}

/// v2 namespace: `hex(SHA-256(env_pub))`, the same shape as a `node_id`.
pub fn is_valid_namespace(value: &str) -> bool {
    is_valid_node_id(value)
}

/// `POST /v2/ns/{ns}/signers`, signed by `env_pub` over the enroll-v2 string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignerEnrollment {
    pub env_pub_b64: String,
    pub operator_pub_b64: String,
    pub issued_at_ms: u64,
    pub nonce_b64: String,
    pub sig_b64: String,
}

impl SignerEnrollment {
    pub fn validate(&self) -> Result<(), ApiError> {
        decode_bounded(&self.nonce_b64, MAX_REVOCATION_NONCE_BYTES, "invalid_nonce").map(drop)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignerEnrolled {
    pub enrolled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NsRevocationListQuery {
    #[serde(default)]
    pub since_ms: Option<u64>,
}

impl NsRevocationListQuery {
    /// Parses a raw query string with the same errors as the `Query` extractor. Handlers call this
    /// themselves, after the per-IP bucket, because an extractor failure would skip the bucket.
    pub fn parse(query: &str) -> Result<Self, ApiError> {
        web::Query::<Self>::from_query(query)
            .map(web::Query::into_inner)
            .map_err(|err| match err {
                QueryPayloadError::Deserialize(e) => {
                    ApiError::from_deserialize(&e, "invalid_query")
                }
                _ => ApiError::Validation("invalid_query"),
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminCounters {
    pub rendezvous_created: u64,
    pub rendezvous_consumed: u64,
    pub rendezvous_pending: u64,
    pub lockouts: u64,
    pub tunnel_frames: u64,
    pub tunnel_bytes: u64,
    pub wakeups: u64,
    pub revocations: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminOverview {
    pub version: String,
    pub uptime_secs: u64,
    pub zero_knowledge: bool,
    pub wake_policy: PrivacyMode,
    pub counters: AdminCounters,
    pub connected_nodes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminSession {
    pub session_id: String,
    pub peer_node_id: String,
    pub path: SessionPath,
    pub last_frame_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminNode {
    pub node_id: String,
    pub connected_since_ms: u64,
    pub sessions: Vec<AdminSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminEnvironment {
    pub environment_id: String,
    pub privacy_mode: Option<PrivacyMode>,
    pub push_registrations: usize,
    pub revocations: usize,
    pub nodes: Vec<AdminNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminEnvironmentsResponse {
    pub environments: Vec<AdminEnvironment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakePolicyRequest {
    pub mode: PrivacyMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakePolicyResponse {
    pub wake_policy: PrivacyMode,
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NODE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn ns_list_query_parses_like_the_extractor() {
        assert_eq!(
            NsRevocationListQuery::parse("").unwrap(),
            NsRevocationListQuery { since_ms: None }
        );
        assert_eq!(
            NsRevocationListQuery::parse("since_ms=7").unwrap().since_ms,
            Some(7)
        );
        for bad in ["since_ms=abc", "since_ms=-1", "since_ms=1&since_ms=2"] {
            assert_eq!(
                NsRevocationListQuery::parse(bad).unwrap_err().code(),
                "invalid_query",
                "{bad}"
            );
        }
        assert_eq!(
            NsRevocationListQuery::parse("operator_pub_b64=x")
                .unwrap_err()
                .code(),
            "unknown_field"
        );
    }

    #[test]
    fn validators_enforce_charset_and_length() {
        assert!(is_valid_id("env_1-A"));
        assert!(!is_valid_id(""));
        assert!(!is_valid_id(&"a".repeat(65)));
        assert!(!is_valid_id("a/b"));
        assert!(is_valid_handle(&"h".repeat(22)));
        assert!(!is_valid_handle(&"h".repeat(21)));
        assert!(is_valid_opaque_nonce(&"n".repeat(16)));
        assert!(!is_valid_opaque_nonce(&"n".repeat(15)));
        assert!(is_valid_node_id(NODE_A));
        assert!(!is_valid_node_id(&NODE_A.to_uppercase()));
    }

    #[test]
    fn unknown_fields_are_rejected_on_requests_and_tagged_frames() {
        let err = parse_json::<WakeupRequest>(
            br#"{"environment_id":"e","wake_kind":"generic","opaque_nonce":"nnnnnnnnnnnnnnnn","title":"x"}"#,
        )
        .unwrap_err();
        assert_eq!(err.code(), "unknown_field");

        let frame = format!(
            r#"{{"type":"data","source_id":"{NODE_A}","dest_id":"{NODE_B}","session_id":"s","byte_len":1,"timestamp_ms":1,"ciphertext_b64":"AA","extra":1}}"#
        );
        assert_eq!(
            parse_json::<ClientFrame>(frame.as_bytes())
                .unwrap_err()
                .code(),
            "unknown_field"
        );
        assert_eq!(
            parse_json::<ClientFrame>(br#"{"type":"bogus"}"#)
                .unwrap_err()
                .code(),
            "invalid_body"
        );
    }

    #[test]
    fn relay_frame_round_trips_adding_only_seq() {
        let json = format!(
            r#"{{"type":"signal","source_id":"{NODE_A}","dest_id":"{NODE_B}","session_id":"s1","timestamp_ms":5,"kind":"direct_upgraded","ciphertext_b64":"AQI"}}"#
        );
        let frame: RelayFrame = parse_json(json.as_bytes()).unwrap();
        assert_eq!(frame.validate().unwrap(), vec![1, 2]);
        let server = ServerFrame::relayed(7, frame);
        let mut back: serde_json::Value = serde_json::to_value(&server).unwrap();
        assert_eq!(back["seq"], 7);
        let reparsed: ServerFrame = serde_json::from_value(back.clone()).unwrap();
        assert_eq!(reparsed, server);
        back.as_object_mut().unwrap().remove("seq");
        let orig: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(back, orig);
    }

    #[test]
    fn session_close_signal_parses_and_an_unknown_kind_is_a_clean_validation_error() {
        let frame = |kind: &str| {
            format!(
                r#"{{"type":"signal","source_id":"a","dest_id":"b","session_id":"s","timestamp_ms":1,"kind":"{kind}","ciphertext_b64":"AQ"}}"#
            )
        };
        let ClientFrame::Signal(signal) =
            parse_json::<ClientFrame>(frame("session_close").as_bytes()).unwrap()
        else {
            panic!("expected a signal");
        };
        assert_eq!(signal.kind, SignalKind::SessionClose);
        assert_eq!(
            parse_json::<ClientFrame>(frame("not_a_kind").as_bytes())
                .unwrap_err()
                .code(),
            "invalid_body"
        );
    }

    #[test]
    fn ack_frame_parses_strictly() {
        assert_eq!(
            parse_json::<ClientFrame>(br#"{"type":"ack","seq":3}"#).unwrap(),
            ClientFrame::Ack(AckFrame { seq: 3 })
        );
        assert_eq!(
            parse_json::<ClientFrame>(br#"{"type":"ack","seq":3,"x":1}"#)
                .unwrap_err()
                .code(),
            "unknown_field"
        );
    }

    #[test]
    fn data_frame_byte_len_must_match() {
        let frame = RelayFrame::Data(DataFrame {
            source_id: NODE_A.into(),
            dest_id: NODE_B.into(),
            session_id: "s".into(),
            byte_len: 3,
            timestamp_ms: 0,
            ciphertext_b64: "AQI".into(),
        });
        assert_eq!(frame.validate().unwrap_err().code(), "byte_len_mismatch");
    }

    #[test]
    fn rendezvous_request_bounds() {
        let ok = CreateRendezvousRequest {
            handle: "h".repeat(22),
            ciphertext_b64: "AQ".into(),
            ttl_secs: 600,
        };
        assert_eq!(ok.validate().unwrap(), vec![1]);
        let bad_ttl = CreateRendezvousRequest {
            ttl_secs: 601,
            ..ok.clone()
        };
        assert_eq!(bad_ttl.validate().unwrap_err().code(), "invalid_ttl");
        let empty = CreateRendezvousRequest {
            ciphertext_b64: String::new(),
            ..ok
        };
        assert_eq!(empty.validate().unwrap_err().code(), "invalid_ciphertext");
    }
}
