//! S9 sealing to a peer's `sealing_x25519` key (lane C1): HKDF `akort-seal-v1`, XChaCha.
//!
//! Wire: `version(1) || eph_pub(32) || nonce(24) || ciphertext+tag`. The caller's header is
//! the AEAD associated data, so a sealed lease cannot be replayed under another header.
//!
//! Vault lane: `keyring` calls block on D-Bus, so the daemon's vault must run every
//! keyring get/set/delete under `tokio::task::spawn_blocking`, never on a runtime worker.

use chacha20poly1305::aead::{Aead, Generate, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

pub const SEAL_INFO: &[u8] = b"akort-seal-v1";
pub const SEAL_VERSION: u8 = 1;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const PREFIX_LEN: usize = 1 + 32 + NONCE_LEN;

#[derive(Debug, thiserror::Error)]
pub enum SealError {
    #[error("unsupported sealed version {0}")]
    Version(u8),
    #[error("sealed payload truncated")]
    Truncated,
    #[error("non-contributory x25519 key")]
    WeakKey,
    #[error("sealed payload failed authentication")]
    Open,
    #[error("seal failed")]
    Seal,
}

fn derive_key(
    shared: &[u8; 32],
    eph_pub: &[u8; 32],
    recipient_pub: &[u8; 32],
) -> Result<XChaCha20Poly1305, SealError> {
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(eph_pub);
    salt[32..].copy_from_slice(recipient_pub);
    let mut okm = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&salt), shared)
        .expand(SEAL_INFO, okm.as_mut())
        .map_err(|_| SealError::Seal)?;
    XChaCha20Poly1305::new_from_slice(okm.as_ref()).map_err(|_| SealError::Seal)
}

pub fn seal(
    recipient_sealing_x25519: &[u8; 32],
    header: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, SealError> {
    let eph_secret = StaticSecret::from(*Zeroizing::new(<[u8; 32]>::generate()));
    let eph_pub = PublicKey::from(&eph_secret).to_bytes();
    let shared = eph_secret.diffie_hellman(&PublicKey::from(*recipient_sealing_x25519));
    if !shared.was_contributory() {
        return Err(SealError::WeakKey);
    }
    let cipher = derive_key(shared.as_bytes(), &eph_pub, recipient_sealing_x25519)?;
    let nonce = XNonce::generate();
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: header,
            },
        )
        .map_err(|_| SealError::Seal)?;
    let mut out = Vec::with_capacity(PREFIX_LEN + ciphertext.len());
    out.push(SEAL_VERSION);
    out.extend_from_slice(&eph_pub);
    out.extend_from_slice(nonce.as_slice());
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub fn open(
    sealing_x25519_secret: &Zeroizing<[u8; 32]>,
    header: &[u8],
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, SealError> {
    let Some(&version) = sealed.first() else {
        return Err(SealError::Truncated);
    };
    if version != SEAL_VERSION {
        return Err(SealError::Version(version));
    }
    if sealed.len() < PREFIX_LEN + TAG_LEN {
        return Err(SealError::Truncated);
    }
    let mut eph_pub = [0u8; 32];
    eph_pub.copy_from_slice(&sealed[1..33]);
    let nonce = XNonce::try_from(&sealed[33..PREFIX_LEN]).map_err(|_| SealError::Truncated)?;
    let secret = StaticSecret::from(**sealing_x25519_secret);
    let recipient_pub = PublicKey::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&PublicKey::from(eph_pub));
    if !shared.was_contributory() {
        return Err(SealError::WeakKey);
    }
    let cipher = derive_key(shared.as_bytes(), &eph_pub, &recipient_pub)?;
    cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &sealed[PREFIX_LEN..],
                aad: header,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| SealError::Open)
}

/// The public sealing key for a host's `sealing_x25519` secret.
pub fn sealing_public(secret: &Zeroizing<[u8; 32]>) -> [u8; 32] {
    PublicKey::from(&StaticSecret::from(**secret)).to_bytes()
}

#[cfg(test)]
mod sealed_tests {
    use super::*;

    fn keypair() -> (Zeroizing<[u8; 32]>, [u8; 32]) {
        let secret = Zeroizing::new(<[u8; 32]>::generate());
        let public = sealing_public(&secret);
        (secret, public)
    }

    #[test]
    fn roundtrip() {
        let (secret, public) = keypair();
        let sealed = seal(&public, b"hdr", b"token").unwrap();
        assert_eq!(&**open(&secret, b"hdr", &sealed).unwrap(), b"token");
    }

    #[test]
    fn wrong_recipient_fails() {
        let (_, public) = keypair();
        let (other, _) = keypair();
        let sealed = seal(&public, b"hdr", b"token").unwrap();
        assert!(matches!(
            open(&other, b"hdr", &sealed),
            Err(SealError::Open)
        ));
    }

    #[test]
    fn header_tamper_fails() {
        let (secret, public) = keypair();
        let sealed = seal(&public, b"hdr", b"token").unwrap();
        assert!(matches!(
            open(&secret, b"hdX", &sealed),
            Err(SealError::Open)
        ));
    }

    #[test]
    fn ciphertext_and_prefix_tamper_fail() {
        let (secret, public) = keypair();
        let sealed = seal(&public, b"hdr", b"token").unwrap();
        for index in [1, 33, PREFIX_LEN, sealed.len() - 1] {
            let mut bad = sealed.clone();
            bad[index] ^= 1;
            assert!(open(&secret, b"hdr", &bad).is_err(), "byte {index}");
        }
    }

    #[test]
    fn version_and_truncation_rejected() {
        let (secret, public) = keypair();
        let mut sealed = seal(&public, b"hdr", b"token").unwrap();
        assert!(matches!(
            open(&secret, b"hdr", &sealed[..PREFIX_LEN + TAG_LEN - 1]),
            Err(SealError::Truncated)
        ));
        assert!(matches!(
            open(&secret, b"hdr", &[]),
            Err(SealError::Truncated)
        ));
        sealed[0] = 2;
        assert!(matches!(
            open(&secret, b"hdr", &sealed),
            Err(SealError::Version(2))
        ));
    }

    #[test]
    fn low_order_keys_rejected() {
        assert!(matches!(
            seal(&[0u8; 32], b"hdr", b"t"),
            Err(SealError::WeakKey)
        ));
        let (secret, public) = keypair();
        let mut sealed = seal(&public, b"hdr", b"token").unwrap();
        sealed[1..33].fill(0);
        assert!(matches!(
            open(&secret, b"hdr", &sealed),
            Err(SealError::WeakKey)
        ));
    }
}
