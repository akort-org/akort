use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::ApiError;
use crate::wire::{Platform, PrivacyMode, WakeKind};

pub const CHALLENGE_NONCE_BYTES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    InvalidBase64,
    InvalidKey,
    InvalidSignature,
}

impl From<CryptoError> for ApiError {
    fn from(err: CryptoError) -> Self {
        match err {
            CryptoError::InvalidBase64 => ApiError::Validation("invalid_base64"),
            CryptoError::InvalidKey | CryptoError::InvalidSignature => ApiError::BadSignature,
        }
    }
}

pub fn b64_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Strict base64url without padding; padded or standard-alphabet input is rejected.
pub fn b64_decode(value: &str) -> Result<Vec<u8>, CryptoError> {
    URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| CryptoError::InvalidBase64)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `node_id` = lowercase hex SHA-256 of the 32-byte Ed25519 public key.
pub fn node_id_from_pub(pub_bytes: &[u8; 32]) -> String {
    sha256_hex(pub_bytes)
}

pub fn decode_public_key(pub_b64: &str) -> Result<VerifyingKey, CryptoError> {
    let bytes: [u8; 32] = b64_decode(pub_b64)?
        .try_into()
        .map_err(|_| CryptoError::InvalidKey)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| CryptoError::InvalidKey)
}

/// Strict Ed25519 verification (rejects weak keys and malleable signatures).
pub fn verify_ed25519(pub_b64: &str, msg: &[u8], sig_b64: &str) -> Result<(), CryptoError> {
    let key = decode_public_key(pub_b64)?;
    let sig_bytes: [u8; 64] = b64_decode(sig_b64)?
        .try_into()
        .map_err(|_| CryptoError::InvalidSignature)?;
    key.verify_strict(msg, &Signature::from_bytes(&sig_bytes))
        .map_err(|_| CryptoError::InvalidSignature)
}

pub fn random_nonce_b64() -> String {
    let mut bytes = [0u8; CHALLENGE_NONCE_BYTES];
    rand::rng().fill_bytes(&mut bytes);
    b64_encode(&bytes)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

pub fn tunnel_hello_message(challenge_nonce_b64: &str, environment_id: &str) -> String {
    format!("akort-tunnel-v1\n{challenge_nonce_b64}\n{environment_id}")
}

/// `signal_kind` is `None` for `data` frames (encoded as `-`).
pub fn relay_message_v2(
    source_id: &str,
    dest_id: &str,
    session_id: &str,
    signal_kind: Option<&str>,
    timestamp_ms: u64,
    ciphertext: &[u8],
) -> String {
    format!(
        "akort-relay-v2\n{source_id}\n{dest_id}\n{session_id}\n{}\n{timestamp_ms}\n{}",
        signal_kind.unwrap_or("-"),
        sha256_hex(ciphertext)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOp {
    Register,
    Unregister,
}

impl PushOp {
    pub fn as_str(self) -> &'static str {
        match self {
            PushOp::Register => "register",
            PushOp::Unregister => "unregister",
        }
    }
}

pub fn push_mutation_message(
    op: PushOp,
    environment_id: &str,
    platform: Platform,
    push_token: &str,
    privacy_mode: PrivacyMode,
    issued_at_ms: u64,
) -> String {
    format!(
        "akort-push-v2\n{}\n{environment_id}\n{}\n{push_token}\n{}\n{issued_at_ms}",
        op.as_str(),
        platform.as_str(),
        privacy_mode.as_str()
    )
}

pub fn wakeup_message(environment_id: &str, wake_kind: WakeKind, opaque_nonce: &str) -> String {
    format!(
        "akort-wakeup-v1\n{environment_id}\n{}\n{opaque_nonce}",
        wake_kind.as_str()
    )
}

/// `ns = hex(SHA-256(env_pub))`.
pub fn namespace_of(env_pub: &[u8; 32]) -> String {
    sha256_hex(env_pub)
}

pub fn enroll_message_v2(
    ns: &str,
    operator_pub_b64: &str,
    issued_at_ms: u64,
    nonce_b64: &str,
) -> String {
    format!("akort-enroll-v2\n{ns}\n{operator_pub_b64}\n{issued_at_ms}\n{nonce_b64}")
}

/// Binds `ns`, so an envelope cannot be replayed into another namespace.
pub fn revocation_message_v2(
    ns: &str,
    environment_id: &str,
    device_id: &str,
    issued_at_ms: u64,
    nonce_b64: &str,
) -> String {
    format!("akort-revocation-v2\n{ns}\n{environment_id}\n{device_id}\n{issued_at_ms}\n{nonce_b64}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    #[test]
    fn verify_accepts_valid_and_rejects_tampered() {
        let sk = key();
        let pub_b64 = b64_encode(sk.verifying_key().as_bytes());
        let msg = wakeup_message("env", WakeKind::NeedsYou, "nonce_nonce_nonce");
        let sig_b64 = b64_encode(&sk.sign(msg.as_bytes()).to_bytes());
        assert_eq!(verify_ed25519(&pub_b64, msg.as_bytes(), &sig_b64), Ok(()));
        assert_eq!(
            verify_ed25519(&pub_b64, b"other", &sig_b64),
            Err(CryptoError::InvalidSignature)
        );
        assert_eq!(
            verify_ed25519("not*b64", msg.as_bytes(), &sig_b64),
            Err(CryptoError::InvalidBase64)
        );
    }

    #[test]
    fn b64_rejects_padding() {
        assert_eq!(b64_decode("AQ").unwrap(), vec![1]);
        assert!(b64_decode("AQ==").is_err());
        assert!(b64_decode("+/").is_err());
    }

    #[test]
    fn node_id_is_lowercase_sha256_hex() {
        let id = node_id_from_pub(key().verifying_key().as_bytes());
        assert!(crate::wire::is_valid_node_id(&id));
    }

    #[test]
    fn canonical_strings_have_no_trailing_newline() {
        assert_eq!(tunnel_hello_message("n", "e"), "akort-tunnel-v1\nn\ne");
        assert_eq!(
            relay_message_v2("a", "b", "s", None, 9, b""),
            "akort-relay-v2\na\nb\ns\n-\n9\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            enroll_message_v2("ns", "op", 4, "n"),
            "akort-enroll-v2\nns\nop\n4\nn"
        );
        assert_eq!(
            revocation_message_v2("ns", "e", "d", 4, "n"),
            "akort-revocation-v2\nns\ne\nd\n4\nn"
        );
    }

    #[test]
    fn constant_time_eq_compares_content_and_length() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
