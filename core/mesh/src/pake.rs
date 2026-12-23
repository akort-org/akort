//! S2 RFC 9382 SPAKE2-P256-SHA256-HKDF-HMAC pairing and code codecs (lane T3).
//!
//! The joiner is RFC party A (uses `M`), the origin is party B (uses `N`). Typed codes
//! use Crockford base32; QR payloads are `akort-pair-v1:` + base64url of a strict binary
//! record; Mode 2 rendezvous blobs are XChaCha20-Poly1305 under `k_rdv` with a random nonce.

use std::sync::{LazyLock, Mutex};

use base64::Engine;
use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::elliptic_curve::ff::{Field, FromUniformBytes, PrimeField};
use p256::elliptic_curve::group::Group;
use p256::elliptic_curve::sec1::{FromSec1Point, ToSec1Point};
use p256::{AffinePoint, ProjectivePoint, Scalar, Sec1Point};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::canon::{CanonicalMessage, JoinerKind, sha256};

pub const SUITE: &str = "SPAKE2-P256-SHA256-HKDF-HMAC";
pub const SHARE_LEN: usize = 65;
pub const QR_SECRET_LEN: usize = 32;
pub const QR_PREFIX: &str = "akort-pair-v1:";
/// Longest pairing QR text accepted or produced; checked before any decoding allocates.
pub const MAX_QR_TEXT_LEN: usize = 4096;
pub const TYPED_SECRET_LEN: usize = 7;
pub const LOCATOR_CHARS: usize = 8;
pub const TYPED_SECRET_CHARS: usize = 10;

const W_INFO: &[u8] = b"akort-pair-v1 w";
const CONFIRMATION_INFO: &[u8] = b"ConfirmationKeys";
const J2O_INFO: &[u8] = b"akort-pair-v1 aead joiner->origin";
const O2J_INFO: &[u8] = b"akort-pair-v1 aead origin->joiner";
const RDV_WRAP_INFO: &[u8] = b"akort-rdv-wrap-v1";
const QR_VERSION: u8 = 1;
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// RFC 9382 §6 P-256 seeds, SEC1-compressed.
const M_COMPRESSED: &str = "02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f";
const N_COMPRESSED: &str = "03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49";

static M: LazyLock<ProjectivePoint> = LazyLock::new(|| fixed_point(M_COMPRESSED));
static N: LazyLock<ProjectivePoint> = LazyLock::new(|| fixed_point(N_COMPRESSED));

fn fixed_point(hex_point: &str) -> ProjectivePoint {
    let bytes = hex::decode(hex_point).expect("RFC 9382 constant is valid hex");
    let point = Sec1Point::from_bytes(&bytes).expect("RFC 9382 constant is valid SEC1");
    Option::<AffinePoint>::from(AffinePoint::from_sec1_point(&point))
        .expect("RFC 9382 constant is on P-256")
        .into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PakeError {
    #[error("peer share is not a valid P-256 point")]
    InvalidShare,
    #[error("SPAKE2 produced the identity element")]
    IdentityElement,
    #[error("key confirmation failed")]
    ConfirmationMismatch,
    #[error("pairing secret is empty or derives a zero scalar")]
    InvalidSecret,
    #[error("malformed typed pairing code")]
    MalformedCode,
    #[error("malformed pairing QR payload")]
    MalformedQr,
    #[error("AEAD seal or open failed")]
    Aead,
    #[error("this direction's one message was already sealed; retransmit the original bytes")]
    AlreadySealed,
    #[error("system randomness unavailable")]
    Rng,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Joiner,
    Origin,
}

pub struct Spake2 {
    role: Role,
    secret: Zeroizing<Scalar>,
    w: Zeroizing<Scalar>,
    share: [u8; SHARE_LEN],
}

pub struct PakeKeys {
    pub confirm_mine: [u8; 32],
    pub confirm_peer: [u8; 32],
    pub k_j2o: Zeroizing<[u8; 32]>,
    pub k_o2j: Zeroizing<[u8; 32]>,
    pub transcript_sha256: [u8; 32],
    role: Role,
    /// S2 allows one message per direction under nonce 0, so the sealer can be taken once.
    sealer: Mutex<Option<Sealer>>,
}

/// This side's single outbound message: `seal` consumes it, so a second seal does not compile.
///
/// ```compile_fail
/// fn twice(sealer: akort_mesh::pake::Sealer) {
///     let _ = sealer.seal(b"first");
///     let _ = sealer.seal(b"second");
/// }
/// ```
pub struct Sealer {
    key: Zeroizing<[u8; 32]>,
    transcript_sha256: [u8; 32],
}

/// The one sealed message of a direction; a retry retransmits these bytes, never a re-seal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed(Vec<u8>);

impl Sealed {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl Sealer {
    /// XChaCha20-Poly1305 with nonce 0 and AAD `SHA-256(TT)`; the output is the bare ciphertext (S2).
    pub fn seal(self, plaintext: &[u8]) -> Result<Sealed, PakeError> {
        aead_seal(
            &self.key,
            &XNonce::default(),
            &self.transcript_sha256,
            plaintext,
        )
        .map(Sealed)
    }
}

/// `LLLLLLLL-SSSSSSSSSS`: a 40-bit public locator and a 50-bit secret.
/// `secret` is the 50-bit value as 7 big-endian bytes.
pub struct TypedCode {
    pub locator: String,
    pub secret: Zeroizing<Vec<u8>>,
}

pub fn identity_a(kind: JoinerKind) -> Vec<u8> {
    format!("akort-pair-v1/joiner/{}", kind.as_str()).into_bytes()
}

pub fn identity_b(origin_env_id: &str) -> Vec<u8> {
    format!("akort-pair-v1/origin/{origin_env_id}").into_bytes()
}

/// QR `pake_salt = "qr"‖offer_id`.
pub fn pake_salt_qr(offer_id: &str) -> Vec<u8> {
    [b"qr".as_slice(), offer_id.as_bytes()].concat()
}

/// Typed `pake_salt = "typed"‖locator`; `locator` must be canonical (see [`parse_locator`]).
pub fn pake_salt_typed(locator: &str) -> Vec<u8> {
    [b"typed".as_slice(), locator.as_bytes()].concat()
}

/// `w = wide_reduce(HKDF(secret, salt=pake_salt, "akort-pair-v1 w", 64))`.
pub struct PasswordScalar {
    scalar: Zeroizing<Scalar>,
}

pub fn password_scalar(secret: &[u8], pake_salt: &[u8]) -> Result<PasswordScalar, PakeError> {
    if secret.is_empty() {
        return Err(PakeError::InvalidSecret);
    }
    let mut okm = Zeroizing::new([0u8; 64]);
    Hkdf::<Sha256>::new(Some(pake_salt), secret)
        .expand(W_INFO, okm.as_mut())
        .map_err(|_| PakeError::InvalidSecret)?;
    let scalar = Zeroizing::new(Scalar::from_uniform_bytes(&okm));
    if bool::from(scalar.is_zero()) {
        return Err(PakeError::InvalidSecret);
    }
    Ok(PasswordScalar { scalar })
}

impl Spake2 {
    /// Computes this side's share from `w` alone; a typed-code joiner learns
    /// `origin_env_id` (and so `identity_b`) only from `PairStartResponse`.
    pub fn start(role: Role, w: &PasswordScalar) -> Result<(Self, Vec<u8>), PakeError> {
        let mut wide = Zeroizing::new([0u8; 64]);
        loop {
            fill_random(wide.as_mut())?;
            let secret = Zeroizing::new(Scalar::from_uniform_bytes(&wide));
            if !bool::from(secret.is_zero()) {
                return Ok(Self::start_with(role, w, secret));
            }
        }
    }

    fn start_with(role: Role, w: &PasswordScalar, secret: Zeroizing<Scalar>) -> (Self, Vec<u8>) {
        let blind = match role {
            Role::Joiner => *M,
            Role::Origin => *N,
        };
        let share = encode_point(&(ProjectivePoint::GENERATOR * *secret + blind * *w.scalar));
        let state = Self {
            role,
            secret,
            w: w.scalar.clone(),
            share,
        };
        (state, share.to_vec())
    }

    /// Builds the RFC 9382 transcript over `A, B, pA, pB, K, w` and derives keys under `aad`.
    pub fn finish(
        self,
        identity_a: &[u8],
        identity_b: &[u8],
        peer_share: &[u8],
        aad: &CanonicalMessage,
    ) -> Result<PakeKeys, PakeError> {
        self.finish_raw(identity_a, identity_b, peer_share, aad.as_bytes())
            .map(|(keys, _)| keys)
    }

    fn finish_raw(
        self,
        identity_a: &[u8],
        identity_b: &[u8],
        peer_share: &[u8],
        aad: &[u8],
    ) -> Result<(PakeKeys, Schedule), PakeError> {
        let peer = decode_point(peer_share)?;
        let peer_blind = match self.role {
            Role::Joiner => *N,
            Role::Origin => *M,
        };
        let shared = (peer - peer_blind * *self.w) * *self.secret;
        if bool::from(shared.is_identity()) {
            return Err(PakeError::IdentityElement);
        }
        let (p_a, p_b) = match self.role {
            Role::Joiner => (&self.share[..], peer_share),
            Role::Origin => (peer_share, &self.share[..]),
        };
        let w_bytes = Zeroizing::new(<[u8; 32]>::from(self.w.to_repr()));
        let shared_bytes = Zeroizing::new(encode_point(&shared));
        let tt = transcript(&[
            identity_a,
            identity_b,
            p_a,
            p_b,
            &shared_bytes[..],
            &w_bytes[..],
        ]);
        let schedule = Schedule::derive(&tt, aad)?;
        let (confirm_mine, confirm_peer) = match self.role {
            Role::Joiner => (schedule.c_a, schedule.c_b),
            Role::Origin => (schedule.c_b, schedule.c_a),
        };
        let aad_hash = sha256(aad);
        let k_j2o = expand32(&schedule.ke[..], Some(aad_hash.as_slice()), J2O_INFO)?;
        let k_o2j = expand32(&schedule.ke[..], Some(aad_hash.as_slice()), O2J_INFO)?;
        let transcript_sha256 = sha256(&tt);
        let sending = match self.role {
            Role::Joiner => k_j2o.clone(),
            Role::Origin => k_o2j.clone(),
        };
        let keys = PakeKeys {
            confirm_mine,
            confirm_peer,
            k_j2o,
            k_o2j,
            transcript_sha256,
            role: self.role,
            sealer: Mutex::new(Some(Sealer {
                key: sending,
                transcript_sha256,
            })),
        };
        Ok((keys, schedule))
    }
}

/// Length-prefixed parts in one buffer sized exactly up front: it holds the shared point and `w`,
/// and growing it would free an unwiped copy.
fn transcript(parts: &[&[u8]]) -> Zeroizing<Vec<u8>> {
    let len = parts.iter().map(|part| 8 + part.len()).sum();
    let mut tt = Zeroizing::new(Vec::with_capacity(len));
    let origin = tt.as_ptr();
    for part in parts {
        tt.extend_from_slice(&(part.len() as u64).to_le_bytes());
        tt.extend_from_slice(part);
    }
    debug_assert_eq!(tt.len(), len);
    debug_assert_eq!(tt.as_ptr(), origin, "the transcript buffer must never move");
    tt
}

struct Schedule {
    ke: Zeroizing<[u8; 16]>,
    #[cfg_attr(not(test), allow(dead_code))]
    ka: Zeroizing<[u8; 16]>,
    #[cfg_attr(not(test), allow(dead_code))]
    kc: Zeroizing<[u8; 32]>,
    c_a: [u8; 32],
    c_b: [u8; 32],
}

impl Schedule {
    fn derive(tt: &[u8], aad: &[u8]) -> Result<Self, PakeError> {
        let digest = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(tt)));
        let mut ke = Zeroizing::new([0u8; 16]);
        let mut ka = Zeroizing::new([0u8; 16]);
        ke.copy_from_slice(&digest[..16]);
        ka.copy_from_slice(&digest[16..]);
        let info = [CONFIRMATION_INFO, aad].concat();
        let kc = expand32(&ka[..], None, &info)?;
        Ok(Self {
            c_a: hmac_sha256(&kc[..16], tt),
            c_b: hmac_sha256(&kc[16..], tt),
            ke,
            ka,
            kc,
        })
    }
}

impl PakeKeys {
    /// Constant-time check of the peer's `cA`/`cB`.
    pub fn verify_peer_confirmation(&self, received: &[u8]) -> Result<(), PakeError> {
        if bool::from(self.confirm_peer.as_slice().ct_eq(received)) {
            Ok(())
        } else {
            Err(PakeError::ConfirmationMismatch)
        }
    }

    /// This direction's one-shot sealer; a second take is refused.
    pub fn take_sealer(&self) -> Result<Sealer, PakeError> {
        self.sealer
            .lock()
            .map_err(|_| PakeError::Aead)?
            .take()
            .ok_or(PakeError::AlreadySealed)
    }

    /// Opens the peer's one message (nonce 0); stateless, so opening a retransmission again is harmless.
    pub fn open_from_peer(&self, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, PakeError> {
        let key = match self.role {
            Role::Joiner => &self.k_o2j,
            Role::Origin => &self.k_j2o,
        };
        aead_open(key, &XNonce::default(), &self.transcript_sha256, ciphertext)
    }
}

impl TypedCode {
    pub fn generate() -> Result<Self, PakeError> {
        let mut raw = Zeroizing::new([0u8; 12]);
        fill_random(raw.as_mut())?;
        let locator = encode_crockford(
            u64::from_be_bytes([0, 0, 0, raw[0], raw[1], raw[2], raw[3], raw[4]]),
            LOCATOR_CHARS,
        );
        let mut secret = Zeroizing::new(raw[5..12].to_vec());
        secret[0] &= 0x03;
        Ok(Self { locator, secret })
    }
}

pub fn parse_typed_code(code: &str) -> Result<TypedCode, PakeError> {
    let symbols = Zeroizing::new(crockford_symbols(code)?);
    if symbols.len() != LOCATOR_CHARS + TYPED_SECRET_CHARS {
        return Err(PakeError::MalformedCode);
    }
    let locator_value = pack_symbols(&symbols[..LOCATOR_CHARS]);
    let secret_value = Zeroizing::new(pack_symbols(&symbols[LOCATOR_CHARS..]));
    Ok(TypedCode {
        locator: encode_crockford(locator_value, LOCATOR_CHARS),
        secret: Zeroizing::new(secret_value.to_be_bytes()[1..].to_vec()),
    })
}

pub fn format_typed_code(code: &TypedCode) -> Result<String, PakeError> {
    let locator = parse_locator(&code.locator)?;
    if locator != code.locator {
        return Err(PakeError::MalformedCode);
    }
    let secret: [u8; TYPED_SECRET_LEN] = code
        .secret
        .as_slice()
        .try_into()
        .map_err(|_| PakeError::MalformedCode)?;
    if secret[0] > 0x03 {
        return Err(PakeError::MalformedCode);
    }
    let mut padded = Zeroizing::new([0u8; 8]);
    padded[1..].copy_from_slice(&secret);
    let secret_text = Zeroizing::new(encode_crockford(
        u64::from_be_bytes(*padded),
        TYPED_SECRET_CHARS,
    ));
    Ok(format!("{locator}-{}", secret_text.as_str()))
}

/// Normalizes a 40-bit Crockford locator to its canonical uppercase form.
pub fn parse_locator(locator: &str) -> Result<String, PakeError> {
    let symbols = crockford_symbols(locator)?;
    if symbols.len() != LOCATOR_CHARS {
        return Err(PakeError::MalformedCode);
    }
    Ok(encode_crockford(pack_symbols(&symbols), LOCATOR_CHARS))
}

/// Pins and secret carried by a pairing QR code.
#[derive(Clone, PartialEq, Eq)]
pub struct QrPayload {
    pub offer_id: String,
    pub origin_env_id: String,
    pub origin_ed25519_pub: [u8; 32],
    pub origin_noise_x25519_pub: [u8; 32],
    pub origin_sealing_x25519_pub: [u8; 32],
    pub tls_spki_sha256: [u8; 32],
    /// Present only when Mode 2 is enabled; `None` means a direct-only QR.
    pub coordination: Option<QrCoordination>,
    pub secret: Zeroizing<[u8; QR_SECRET_LEN]>,
}

/// Mode 2 addressing in a QR: the joiner derives both the rendezvous handle and `k_rdv` from
/// `locator`, exactly like a typed-code joiner; the QR secret only feeds the PAKE password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCoordination {
    pub coordination_url: String,
    pub origin_node_pub: Vec<u8>,
    /// Canonical locator (see [`parse_locator`]).
    pub locator: String,
}

impl QrCoordination {
    fn validate(&self) -> Result<(), PakeError> {
        let canonical = parse_locator(&self.locator).map_err(|_| PakeError::MalformedQr)?;
        if self.coordination_url.is_empty()
            || self.origin_node_pub.is_empty()
            || canonical != self.locator
        {
            return Err(PakeError::MalformedQr);
        }
        Ok(())
    }
}

impl std::fmt::Debug for QrPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QrPayload")
            .field("offer_id", &self.offer_id)
            .field("origin_env_id", &self.origin_env_id)
            .field("coordination", &self.coordination)
            .finish_non_exhaustive()
    }
}

pub fn format_qr_payload(qr: &QrPayload) -> Result<String, PakeError> {
    if qr_text_len(qr)? > MAX_QR_TEXT_LEN {
        return Err(PakeError::MalformedQr);
    }
    encode_qr_text(qr)
}

fn var_len(value: &[u8]) -> Result<usize, PakeError> {
    u16::try_from(value.len()).map_err(|_| PakeError::MalformedQr)?;
    Ok(2 + value.len())
}

/// The exact record length, computed without touching the secret.
fn qr_record_len(qr: &QrPayload) -> Result<usize, PakeError> {
    if qr.offer_id.is_empty() || qr.origin_env_id.is_empty() {
        return Err(PakeError::MalformedQr);
    }
    let coordination = match &qr.coordination {
        None => 1,
        Some(coordination) => {
            coordination.validate()?;
            1 + var_len(coordination.coordination_url.as_bytes())?
                + var_len(&coordination.origin_node_pub)?
                + var_len(coordination.locator.as_bytes())?
        }
    };
    Ok(1 + var_len(qr.offer_id.as_bytes())?
        + var_len(qr.origin_env_id.as_bytes())?
        + 4 * 32
        + coordination
        + QR_SECRET_LEN)
}

/// Unpadded base64url of the record plus the prefix.
fn qr_text_len(qr: &QrPayload) -> Result<usize, PakeError> {
    let record = qr_record_len(qr)?;
    Ok(QR_PREFIX.len() + (record * 4).div_ceil(3))
}

#[cfg(test)]
thread_local! {
    static QR_ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Builds the text in buffers sized up front, so no reallocation leaves a copy of the secret behind.
fn encode_qr_text(qr: &QrPayload) -> Result<String, PakeError> {
    #[cfg(test)]
    QR_ENCODINGS.with(|count| count.set(count.get() + 1));
    let record_len = qr_record_len(qr)?;
    let mut out = Zeroizing::new(Vec::with_capacity(record_len));
    out.push(QR_VERSION);
    put_var(&mut out, qr.offer_id.as_bytes())?;
    put_var(&mut out, qr.origin_env_id.as_bytes())?;
    for key in [
        &qr.origin_ed25519_pub,
        &qr.origin_noise_x25519_pub,
        &qr.origin_sealing_x25519_pub,
        &qr.tls_spki_sha256,
    ] {
        out.extend_from_slice(key);
    }
    match &qr.coordination {
        None => out.push(0),
        Some(coordination) => {
            out.push(1);
            put_var(&mut out, coordination.coordination_url.as_bytes())?;
            put_var(&mut out, &coordination.origin_node_pub)?;
            put_var(&mut out, coordination.locator.as_bytes())?;
        }
    }
    out.extend_from_slice(qr.secret.as_slice());
    debug_assert_eq!(out.len(), record_len);
    let mut text = String::with_capacity(qr_text_len(qr)?);
    text.push_str(QR_PREFIX);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode_string(&*out, &mut text);
    debug_assert_eq!(text.len(), text.capacity());
    Ok(text)
}

pub fn parse_qr_payload(text: &str) -> Result<QrPayload, PakeError> {
    if text.len() > MAX_QR_TEXT_LEN {
        return Err(PakeError::MalformedQr);
    }
    decode_qr_text(text)
}

fn decode_qr_text(text: &str) -> Result<QrPayload, PakeError> {
    let body = text.strip_prefix(QR_PREFIX).ok_or(PakeError::MalformedQr)?;
    let bytes = Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| PakeError::MalformedQr)?,
    );
    let mut reader = Reader(&bytes);
    if reader.take(1)? != [QR_VERSION] {
        return Err(PakeError::MalformedQr);
    }
    let offer_id = reader.string()?;
    let origin_env_id = reader.string()?;
    if offer_id.is_empty() || origin_env_id.is_empty() {
        return Err(PakeError::MalformedQr);
    }
    let origin_ed25519_pub = reader.arr32()?;
    let origin_noise_x25519_pub = reader.arr32()?;
    let origin_sealing_x25519_pub = reader.arr32()?;
    let tls_spki_sha256 = reader.arr32()?;
    let coordination = match reader.take(1)? {
        [0] => None,
        [1] => {
            let coordination = QrCoordination {
                coordination_url: reader.string()?,
                origin_node_pub: reader.var()?.to_vec(),
                locator: reader.string()?,
            };
            coordination.validate()?;
            Some(coordination)
        }
        _ => return Err(PakeError::MalformedQr),
    };
    let secret = Zeroizing::new(reader.arr32()?);
    if !reader.0.is_empty() {
        return Err(PakeError::MalformedQr);
    }
    Ok(QrPayload {
        offer_id,
        origin_env_id,
        origin_ed25519_pub,
        origin_noise_x25519_pub,
        origin_sealing_x25519_pub,
        tls_spki_sha256,
        coordination,
        secret,
    })
}

pub fn generate_qr_secret() -> Result<Zeroizing<[u8; QR_SECRET_LEN]>, PakeError> {
    let mut secret = Zeroizing::new([0u8; QR_SECRET_LEN]);
    fill_random(secret.as_mut())?;
    Ok(secret)
}

/// Input keying material for the Mode 2 rendezvous wrap key `k_rdv`: the locator, for every joiner.
/// A QR joiner reads the same locator from its payload; the QR secret never keys the rendezvous blob.
#[derive(Clone, Copy)]
pub enum RendezvousSecret<'a> {
    /// Canonical locator (see [`parse_locator`]).
    Typed(&'a str),
}

/// `k_rdv = HKDF(locator, "akort-rdv-wrap-v1")`.
pub fn rendezvous_key(secret: RendezvousSecret<'_>) -> Result<Zeroizing<[u8; 32]>, PakeError> {
    let RendezvousSecret::Typed(locator) = secret;
    expand32(locator.as_bytes(), None, RDV_WRAP_INFO)
}

/// `nonce(24)‖XChaCha(k_rdv, offer, AAD = "akort-rdv-v1"‖handle)`; `offer` is an encoded `RendezvousOffer`.
pub fn seal_rendezvous(
    secret: RendezvousSecret<'_>,
    handle: &str,
    offer: &[u8],
) -> Result<Vec<u8>, PakeError> {
    let key = rendezvous_key(secret)?;
    let mut nonce = XNonce::default();
    fill_random(nonce.as_mut_slice())?;
    let sealed = aead_seal(&key, &nonce, &crate::canon::rendezvous_aad(handle), offer)?;
    Ok([nonce.as_slice(), &sealed].concat())
}

pub fn open_rendezvous(
    secret: RendezvousSecret<'_>,
    handle: &str,
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>, PakeError> {
    let (nonce, body) = ciphertext
        .split_first_chunk::<24>()
        .ok_or(PakeError::Aead)?;
    let key = rendezvous_key(secret)?;
    aead_open(
        &key,
        &XNonce::from(*nonce),
        &crate::canon::rendezvous_aad(handle),
        body,
    )
}

fn fill_random(buf: &mut [u8]) -> Result<(), PakeError> {
    crate::tls::crypto_provider()
        .secure_random
        .fill(buf)
        .map_err(|_| PakeError::Rng)
}

fn encode_point(point: &ProjectivePoint) -> [u8; SHARE_LEN] {
    let encoded = AffinePoint::from(point).to_sec1_point(false);
    let mut out = [0u8; SHARE_LEN];
    out.copy_from_slice(encoded.as_bytes());
    out
}

/// Accepts only uncompressed, on-curve, non-identity points (RFC 9382 §7).
fn decode_point(bytes: &[u8]) -> Result<ProjectivePoint, PakeError> {
    if bytes.len() != SHARE_LEN || bytes[0] != 0x04 {
        return Err(PakeError::InvalidShare);
    }
    let encoded = Sec1Point::from_bytes(bytes).map_err(|_| PakeError::InvalidShare)?;
    let point: ProjectivePoint =
        Option::<AffinePoint>::from(AffinePoint::from_sec1_point(&encoded))
            .ok_or(PakeError::InvalidShare)?
            .into();
    if bool::from(point.is_identity()) {
        return Err(PakeError::InvalidShare);
    }
    Ok(point)
}

fn expand32(
    ikm: &[u8],
    salt: Option<&[u8]>,
    info: &[u8],
) -> Result<Zeroizing<[u8; 32]>, PakeError> {
    let mut okm = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(salt, ikm)
        .expand(info, okm.as_mut())
        .map_err(|_| PakeError::InvalidSecret)?;
    Ok(okm)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn aead_seal(
    key: &[u8; 32],
    nonce: &XNonce,
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, PakeError> {
    XChaCha20Poly1305::new(key.into())
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| PakeError::Aead)
}

fn aead_open(
    key: &[u8; 32],
    nonce: &XNonce,
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>, PakeError> {
    XChaCha20Poly1305::new(key.into())
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| PakeError::Aead)
}

/// Uppercases, maps `I`/`L`→1 and `O`→0, skips `-` and spaces, rejects anything else.
fn crockford_symbols(text: &str) -> Result<Vec<u8>, PakeError> {
    let mut symbols = Vec::with_capacity(text.len());
    for c in text.bytes() {
        let symbol = match c.to_ascii_uppercase() {
            b'-' | b' ' => continue,
            b'I' | b'L' => 1,
            b'O' => 0,
            c => CROCKFORD
                .iter()
                .position(|&a| a == c)
                .ok_or(PakeError::MalformedCode)? as u8,
        };
        symbols.push(symbol);
    }
    Ok(symbols)
}

fn pack_symbols(symbols: &[u8]) -> u64 {
    symbols
        .iter()
        .fold(0u64, |acc, &symbol| (acc << 5) | u64::from(symbol))
}

fn encode_crockford(value: u64, chars: usize) -> String {
    (0..chars)
        .rev()
        .map(|i| char::from(CROCKFORD[((value >> (5 * i)) & 31) as usize]))
        .collect()
}

fn put_var(out: &mut Vec<u8>, value: &[u8]) -> Result<(), PakeError> {
    let len = u16::try_from(value.len()).map_err(|_| PakeError::MalformedQr)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], PakeError> {
        if self.0.len() < len {
            return Err(PakeError::MalformedQr);
        }
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(head)
    }

    fn var(&mut self) -> Result<&'a [u8], PakeError> {
        let len = u16::from_be_bytes([self.take(1)?[0], self.take(1)?[0]]);
        self.take(usize::from(len))
    }

    fn string(&mut self) -> Result<String, PakeError> {
        String::from_utf8(self.var()?.to_vec()).map_err(|_| PakeError::MalformedQr)
    }

    fn arr32(&mut self) -> Result<[u8; 32], PakeError> {
        self.take(32)?
            .try_into()
            .map_err(|_| PakeError::MalformedQr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::elliptic_curve::group::GroupEncoding;

    struct Vector {
        a: &'static str,
        b: &'static str,
        w: &'static str,
        x: &'static str,
        p_a: &'static str,
        y: &'static str,
        p_b: &'static str,
        hash_tt: &'static str,
        kc_a: &'static str,
        kc_b: &'static str,
        conf_a: &'static str,
        conf_b: &'static str,
    }

    const VECTORS: [Vector; 4] = [
        Vector {
            a: "server",
            b: "client",
            w: "2ee57912099d31560b3a44b1184b9b4866e904c49d12ac5042c97dca461b1a5f",
            x: "43dd0fd7215bdcb482879fca3220c6a968e66d70b1356cac18bb26c84a78d729",
            p_a: "04a56fa807caaa53a4d28dbb9853b9815c61a411118a6fe516a8798434751470f9010153ac33d0d5f2047ffdb1a3e42c9b4e6be662766e1eeb4116988ede5f912c",
            y: "dcb60106f276b02606d8ef0a328c02e4b629f84f89786af5befb0bc75b6e66be",
            p_b: "0406557e482bd03097ad0cbaa5df82115460d951e3451962f1eaf4367a420676d09857ccbc522686c83d1852abfa8ed6e4a1155cf8f1543ceca528afb591a1e0b7",
            hash_tt: "0e0672dc86f8e45565d338b0540abe6915bdf72e2b35b5c9e5663168e960a91b",
            kc_a: "00c12546835755c86d8c0db7851ae86f",
            kc_b: "a9fa3406c3b781b93d804485430ca27a",
            conf_a: "58ad4aa88e0b60d5061eb6b5dd93e80d9c4f00d127c65b3b35b1b5281fee38f0",
            conf_b: "d3e2e547f1ae04f2dbdbf0fc4b79f8ecff2dff314b5d32fe9fcef2fb26dc459b",
        },
        Vector {
            a: "",
            b: "client",
            w: "0548d8729f730589e579b0475a582c1608138ddf7054b73b5381c7e883e2efae",
            x: "403abbe3b1b4b9ba17e3032849759d723939a27a27b9d921c500edde18ed654b",
            p_a: "04a897b769e681c62ac1c2357319a3d363f610839c4477720d24cbe32f5fd85f44fb92ba966578c1b712be6962498834078262caa5b441ecfa9d4a9485720e918a",
            y: "903023b6598908936ea7c929bd761af6039577a9c3f9581064187c3049d87065",
            p_b: "04e0f816fd1c35e22065d5556215c097e799390d16661c386e0ecc84593974a61b881a8c82327687d0501862970c64565560cb5671f696048050ca66ca5f8cc7fc",
            hash_tt: "642f05c473c2cd79909f9a841e2f30a70bf89b18180af97353ba198789c2b963",
            kc_a: "c6be376fc7cd1301fd0a13adf3e7bffd",
            kc_b: "b7243f4ae60440a49b3f8cab3c1fba07",
            conf_a: "47d29e6666af1b7dd450d571233085d7a9866e4d49d2645e2df975489521232b",
            conf_b: "3313c5cefc361d27fb16847a91c2a73b766ffa90a4839122a9b70a2f6bd1d6df",
        },
        Vector {
            a: "server",
            b: "",
            w: "626e0cdc7b14c9db3e52a0b1b3a768c98e37852d5db30febe0497b14eae8c254",
            x: "07adb3db6bc623d3399726bfdbfd3d15a58ea776ab8a308b00392621291f9633",
            p_a: "04f88fb71c99bfffaea370966b7eb99cd4be0ff1a7d335caac4211c4afd855e2e15a873b298503ad8ba1d9cbb9a392d2ba309b48bfd7879aefd0f2cea6009763b0",
            y: "b6a4fc8dbb629d4ba51d6f91ed1532cf87adec98f25dd153a75accafafedec16",
            p_b: "040c269d6be017dccb15182ac6bfcd9e2a14de019dd587eaf4bdfd353f031101e7cca177f8eb362a6e83e7d5e729c0732e1b528879c086f39ba0f31a9661bd34db",
            hash_tt: "005184ff460da2ce59062c87733c299c3521297d736598fc0a1127600efa1afb",
            kc_a: "f3da53604f0aeecea5a33be7bddf6edf",
            kc_b: "9e3f86848736f159bd92b6e107ec6799",
            conf_a: "bc9f9bbe99f26d0b2260e6456e05a86196a3307ec6663a18bf6ac825736533b2",
            conf_b: "c2370e1bf813b086dff0d834e74425a06e6390f48f5411900276dcccc5a297ec",
        },
        Vector {
            a: "",
            b: "",
            w: "7bf46c454b4c1b25799527d896508afd5fc62ef4ec59db1efb49113063d70cca",
            x: "8cef65df64bb2d0f83540c53632de911b5b24b3eab6cc74a97609fd659e95473",
            p_a: "04a65b367a3f613cf9f0654b1b28a1e3a8a40387956c8ba6063e8658563890f46ca1ef6a676598889fc28de2950ab8120b79a5ef1ea4c9f44bc98f585634b46d66",
            y: "d7a66f64074a84652d8d623a92e20c9675c61cb5b4f6a0063e4648a2fdc02d53",
            p_b: "04589f13218822710d98d8b2123a079041052d9941b9cf88c6617ddb2fcc0494662eea8ba6b64692dc318250030c6af045cb738bc81ba35b043c3dcb46adf6f58d",
            hash_tt: "fc6374762ba5cf11f4b2caa08b2cd1b9907ae0e26e8d6234318d91583cd74c86",
            kc_a: "5dbd2f477166b7fb6d61febbd77a5563",
            kc_b: "7689b4654407a5faeffdc8f18359d8a3",
            conf_a: "dfb4db8d48ae5a675963ea5e6c19d98d4ea028d8e898dad96ea19a80ade95dca",
            conf_b: "d0f0609d1613138d354f7e95f19fb556bf52d751947241e8c7118df5ef0ae175",
        },
    ];

    fn scalar(hex_scalar: &str) -> Scalar {
        let bytes: [u8; 32] = hex::decode(hex_scalar).unwrap().try_into().unwrap();
        Option::from(Scalar::from_repr(bytes.into())).unwrap()
    }

    fn w_of(hex_scalar: &str) -> PasswordScalar {
        PasswordScalar {
            scalar: Zeroizing::new(scalar(hex_scalar)),
        }
    }

    #[test]
    fn pake_rfc9382_appendix_b_vectors() {
        for v in &VECTORS {
            let w = w_of(v.w);
            let (joiner, p_a) = Spake2::start_with(Role::Joiner, &w, Zeroizing::new(scalar(v.x)));
            let (origin, p_b) = Spake2::start_with(Role::Origin, &w, Zeroizing::new(scalar(v.y)));
            assert_eq!(hex::encode(&p_a), v.p_a);
            assert_eq!(hex::encode(&p_b), v.p_b);

            let (jk, js) = joiner
                .finish_raw(v.a.as_bytes(), v.b.as_bytes(), &p_b, b"")
                .unwrap();
            let (ok, os) = origin
                .finish_raw(v.a.as_bytes(), v.b.as_bytes(), &p_a, b"")
                .unwrap();
            for s in [&js, &os] {
                assert_eq!(hex::encode([&s.ke[..], &s.ka[..]].concat()), v.hash_tt);
                assert_eq!(hex::encode(&s.kc[..16]), v.kc_a);
                assert_eq!(hex::encode(&s.kc[16..]), v.kc_b);
            }
            assert_eq!(hex::encode(jk.confirm_mine), v.conf_a);
            assert_eq!(hex::encode(jk.confirm_peer), v.conf_b);
            assert_eq!(hex::encode(ok.confirm_mine), v.conf_b);
            jk.verify_peer_confirmation(&ok.confirm_mine).unwrap();
            ok.verify_peer_confirmation(&jk.confirm_mine).unwrap();
        }
    }

    fn aad(offer_id: &str) -> CanonicalMessage {
        crate::canon::pair_aad(&crate::canon::PairAadFields {
            offer_id,
            origin_env_id: "env-o",
            origin_ed25519_pub: &[1; 32],
            origin_noise_x25519_pub: &[2; 32],
            origin_sealing_x25519_pub: &[3; 32],
            tls_spki_sha256: &[4; 32],
            audience: "env-o",
            scopes: &["read"],
            expires_at_ms: 1,
            joiner_kind: JoinerKind::Device,
            path_binding: &[5; 32],
        })
    }

    fn run(joiner_secret: &[u8], origin_secret: &[u8], joiner_aad: &str) -> (PakeKeys, PakeKeys) {
        let salt = pake_salt_typed("ABCD2345");
        let (joiner, p_a) = Spake2::start(
            Role::Joiner,
            &password_scalar(joiner_secret, &salt).unwrap(),
        )
        .unwrap();
        let (origin, p_b) = Spake2::start(
            Role::Origin,
            &password_scalar(origin_secret, &salt).unwrap(),
        )
        .unwrap();
        let a = identity_a(JoinerKind::Device);
        let b = identity_b("env-o");
        let ok = origin.finish(&a, &b, &p_a, &aad("offer-1")).unwrap();
        let jk = joiner.finish(&a, &b, &p_b, &aad(joiner_aad)).unwrap();
        (jk, ok)
    }

    #[test]
    fn pake_matching_code_confirms_and_aead_round_trips() {
        let (jk, ok) = run(b"secret", b"secret", "offer-1");
        jk.verify_peer_confirmation(&ok.confirm_mine).unwrap();
        ok.verify_peer_confirmation(&jk.confirm_mine).unwrap();
        assert_eq!(*jk.k_j2o, *ok.k_j2o);
        assert_eq!(jk.transcript_sha256, ok.transcript_sha256);
        let join = jk.take_sealer().unwrap().seal(b"join").unwrap();
        assert_eq!(&**ok.open_from_peer(join.as_bytes()).unwrap(), b"join");
        let result = ok.take_sealer().unwrap().seal(b"result").unwrap();
        assert_eq!(&**jk.open_from_peer(result.as_bytes()).unwrap(), b"result");
        assert_eq!(
            ok.open_from_peer(result.as_bytes()).unwrap_err(),
            PakeError::Aead
        );
    }

    #[test]
    fn pake_wrong_code_fails_confirmation() {
        let (jk, ok) = run(b"secret", b"secreT", "offer-1");
        assert_eq!(
            jk.verify_peer_confirmation(&ok.confirm_mine).unwrap_err(),
            PakeError::ConfirmationMismatch
        );
        assert_eq!(
            ok.verify_peer_confirmation(&jk.confirm_mine).unwrap_err(),
            PakeError::ConfirmationMismatch
        );
        assert!(
            ok.open_from_peer(jk.take_sealer().unwrap().seal(b"join").unwrap().as_bytes())
                .is_err()
        );
    }

    #[test]
    fn pake_mismatched_aad_fails_confirmation() {
        let (jk, ok) = run(b"secret", b"secret", "offer-2");
        assert_eq!(
            jk.verify_peer_confirmation(&ok.confirm_mine).unwrap_err(),
            PakeError::ConfirmationMismatch
        );
    }

    #[test]
    fn pake_rejects_bad_shares_and_secrets() {
        let w = password_scalar(b"s", b"qrx").unwrap();
        let identity = [0u8; 1];
        let mut off_curve = encode_point(&ProjectivePoint::GENERATOR);
        off_curve[64] ^= 1;
        let compressed = ProjectivePoint::GENERATOR.to_affine().to_bytes();
        for bad in [
            &[][..],
            &identity[..],
            &off_curve[..],
            &compressed[..],
            &[4u8; 65][..],
        ] {
            let (state, _) = Spake2::start(Role::Origin, &w).unwrap();
            let err = state.finish(b"a", b"b", bad, &aad("o")).err();
            assert_eq!(err, Some(PakeError::InvalidShare));
        }
        let (state, _) = Spake2::start(Role::Origin, &w).unwrap();
        let blinded_identity = encode_point(&(*M * *w.scalar));
        assert_eq!(
            state.finish(b"a", b"b", &blinded_identity, &aad("o")).err(),
            Some(PakeError::IdentityElement)
        );
        assert_eq!(password_scalar(b"", b"x").err().map(|_| ()), Some(()));
    }

    #[test]
    fn pake_password_scalar_is_salted() {
        let a = password_scalar(b"s", &pake_salt_qr("o1")).unwrap();
        let b = password_scalar(b"s", &pake_salt_qr("o2")).unwrap();
        let c = password_scalar(b"s", &pake_salt_qr("o1")).unwrap();
        assert_ne!(*a.scalar, *b.scalar);
        assert_eq!(*a.scalar, *c.scalar);
        assert_ne!(pake_salt_qr("x"), pake_salt_typed("x"));
    }

    #[test]
    fn pake_typed_code_round_trip() {
        for _ in 0..64 {
            let code = TypedCode::generate().unwrap();
            let text = format_typed_code(&code).unwrap();
            assert_eq!(text.len(), 19);
            assert_eq!(&text[8..9], "-");
            let parsed = parse_typed_code(&text).unwrap();
            assert_eq!(parsed.locator, code.locator);
            assert_eq!(*parsed.secret, *code.secret);
            assert_eq!(
                parse_typed_code(&text.to_lowercase()).unwrap().locator,
                code.locator
            );
        }
        let max = TypedCode {
            locator: "ZZZZZZZZ".into(),
            secret: Zeroizing::new(vec![0x03, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        };
        assert_eq!(format_typed_code(&max).unwrap(), "ZZZZZZZZ-ZZZZZZZZZZ");
        let lenient = parse_typed_code(" abcd-2345 o1il000000 ").unwrap();
        assert_eq!(lenient.locator, "ABCD2345");
        assert_eq!(format_typed_code(&lenient).unwrap(), "ABCD2345-0111000000");
    }

    #[test]
    fn pake_typed_code_rejects_malformed() {
        for bad in [
            "",
            "ABCD2345",
            "ABCD2345-000000000",
            "ABCD2345-00000000000",
            "ABCD234U-0000000000",
            "ABCD2345-000000000!",
            "ABCD2345-00000000é0",
        ] {
            assert_eq!(
                parse_typed_code(bad).err().map(|e| e.to_string()),
                Some(PakeError::MalformedCode.to_string()),
                "{bad}"
            );
        }
        let too_big = TypedCode {
            locator: "ABCD2345".into(),
            secret: Zeroizing::new(vec![0x04, 0, 0, 0, 0, 0, 0]),
        };
        assert!(format_typed_code(&too_big).is_err());
        let short = TypedCode {
            locator: "ABCD2345".into(),
            secret: Zeroizing::new(vec![0; 6]),
        };
        assert!(format_typed_code(&short).is_err());
        let non_canonical = TypedCode {
            locator: "abcd2345".into(),
            secret: Zeroizing::new(vec![0; 7]),
        };
        assert!(format_typed_code(&non_canonical).is_err());
        assert!(parse_locator("ABCD234").is_err());
        assert_eq!(parse_locator("abcd-2345").unwrap(), "ABCD2345");
    }

    fn sample_qr() -> QrPayload {
        QrPayload {
            offer_id: "offer-1".into(),
            origin_env_id: "env-o".into(),
            origin_ed25519_pub: [1; 32],
            origin_noise_x25519_pub: [2; 32],
            origin_sealing_x25519_pub: [3; 32],
            tls_spki_sha256: [4; 32],
            coordination: Some(QrCoordination {
                coordination_url: "https://coord.example".into(),
                origin_node_pub: vec![6; 32],
                locator: "ABCD2345".into(),
            }),
            secret: generate_qr_secret().unwrap(),
        }
    }

    #[test]
    fn pake_qr_round_trip() {
        let full = sample_qr();
        assert_eq!(
            parse_qr_payload(&format_qr_payload(&full).unwrap()).unwrap(),
            full
        );
        let bare = QrPayload {
            coordination: None,
            ..sample_qr()
        };
        let text = format_qr_payload(&bare).unwrap();
        assert!(text.starts_with(QR_PREFIX));
        assert_eq!(parse_qr_payload(&text).unwrap(), bare);
    }

    #[test]
    fn pake_qr_rejects_malformed() {
        let text = format_qr_payload(&sample_qr()).unwrap();
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&text[QR_PREFIX.len()..])
            .unwrap();
        let wrap = |bytes: &[u8]| {
            format!(
                "{QR_PREFIX}{}",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
            )
        };
        let mut wrong_version = body.clone();
        wrong_version[0] = 2;
        let mut trailing = body.clone();
        trailing.push(0);
        let mut bad_flag = body.clone();
        let flag_at = 1 + 2 + 7 + 2 + 5 + 4 * 32;
        bad_flag[flag_at] = 2;
        let direct = QrPayload {
            coordination: None,
            ..sample_qr()
        };
        let direct_body = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&format_qr_payload(&direct).unwrap()[QR_PREFIX.len()..])
            .unwrap();
        let tail = |c: &QrCoordination| {
            let mut out = vec![1];
            put_var(&mut out, c.coordination_url.as_bytes()).unwrap();
            put_var(&mut out, &c.origin_node_pub).unwrap();
            put_var(&mut out, c.locator.as_bytes()).unwrap();
            out
        };
        let with_tail = |t: &[u8]| {
            let secret_at = direct_body.len() - QR_SECRET_LEN;
            wrap(&[&direct_body[..flag_at], t, &direct_body[secret_at..]].concat())
        };
        let full = sample_qr().coordination.unwrap();
        let url_only = with_tail(&tail(&QrCoordination {
            origin_node_pub: Vec::new(),
            locator: String::new(),
            ..full.clone()
        }));
        let no_node = with_tail(&tail(&QrCoordination {
            origin_node_pub: Vec::new(),
            ..full.clone()
        }));
        let no_url = with_tail(&tail(&QrCoordination {
            coordination_url: String::new(),
            ..full.clone()
        }));
        let lower_locator = with_tail(&tail(&QrCoordination {
            locator: "abcd2345".into(),
            ..full.clone()
        }));
        let missing_locator = with_tail(&tail(&full)[..tail(&full).len() - 10]);
        for bad in [
            url_only,
            no_node,
            no_url,
            lower_locator,
            missing_locator,
            String::new(),
            text[QR_PREFIX.len()..].to_string(),
            format!("akort-pair-v2:{}", &text[QR_PREFIX.len()..]),
            format!("{text}="),
            format!("{QR_PREFIX}!!!"),
            wrap(&body[..body.len() - 1]),
            wrap(&wrong_version),
            wrap(&trailing),
            wrap(&bad_flag),
        ] {
            assert_eq!(
                parse_qr_payload(&bad).err(),
                Some(PakeError::MalformedQr),
                "{bad}"
            );
        }
        let partial = QrPayload {
            coordination: Some(QrCoordination {
                locator: String::new(),
                ..full
            }),
            ..sample_qr()
        };
        assert_eq!(
            format_qr_payload(&partial).err(),
            Some(PakeError::MalformedQr)
        );
        let empty_offer = QrPayload {
            offer_id: String::new(),
            ..sample_qr()
        };
        assert_eq!(
            format_qr_payload(&empty_offer).err(),
            Some(PakeError::MalformedQr)
        );
    }

    #[test]
    fn pake_typed_and_qr_joiners_open_the_same_locator_sealed_blob() {
        let origin_qr = sample_qr();
        let locator = origin_qr.coordination.as_ref().unwrap().locator.clone();
        let handle = crate::canon::rendezvous_handle(&locator);
        let blob = seal_rendezvous(RendezvousSecret::Typed(&locator), &handle, b"offer").unwrap();

        // A typed-code joiner knows the locator from the code it was given.
        let typed = format_typed_code(&TypedCode {
            locator: locator.clone(),
            secret: Zeroizing::new(vec![0, 1, 2, 3, 4, 5, 6]),
        })
        .unwrap();
        let typed_locator = parse_typed_code(&typed).unwrap().locator;
        let typed_handle = crate::canon::rendezvous_handle(&typed_locator);

        // A QR joiner reads it from the scanned payload, with an unrelated secret.
        let scanned = parse_qr_payload(&format_qr_payload(&origin_qr).unwrap()).unwrap();
        let qr_locator = scanned.coordination.as_ref().unwrap().locator.clone();
        let qr_handle = crate::canon::rendezvous_handle(&qr_locator);

        assert_eq!(typed_handle, handle);
        assert_eq!(qr_handle, handle);
        for (locator, handle) in [(&typed_locator, &typed_handle), (&qr_locator, &qr_handle)] {
            assert_eq!(
                &**open_rendezvous(RendezvousSecret::Typed(locator), handle, &blob).unwrap(),
                b"offer"
            );
        }
        assert_eq!(
            *rendezvous_key(RendezvousSecret::Typed(&typed_locator)).unwrap(),
            *rendezvous_key(RendezvousSecret::Typed(&qr_locator)).unwrap()
        );
    }

    #[test]
    fn pake_rendezvous_round_trip_and_rejects_tampering() {
        let locator = parse_locator("abcd2345").unwrap();
        let handle = crate::canon::rendezvous_handle(&locator);
        let typed = RendezvousSecret::Typed(&locator);
        let sealed = seal_rendezvous(typed, &handle, b"offer").unwrap();
        assert_eq!(
            &**open_rendezvous(typed, &handle, &sealed).unwrap(),
            b"offer"
        );
        assert_ne!(sealed, seal_rendezvous(typed, &handle, b"offer").unwrap());

        let other_handle = crate::canon::rendezvous_handle("ABCD2346");
        assert!(open_rendezvous(typed, &other_handle, &sealed).is_err());
        assert!(open_rendezvous(RendezvousSecret::Typed("ABCD2346"), &handle, &sealed).is_err());
        let mut flipped = sealed.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(open_rendezvous(typed, &handle, &flipped).is_err());
        assert!(open_rendezvous(typed, &handle, &sealed[..20]).is_err());
    }

    #[test]
    fn pake_each_direction_seals_once_and_retries_retransmit_the_original_bytes() {
        let (jk, ok) = run(b"secret", b"secret", "offer-1");
        let first = jk.take_sealer().unwrap().seal(b"finish").unwrap();
        assert_eq!(jk.take_sealer().err(), Some(PakeError::AlreadySealed));
        let retransmitted = first.clone();
        assert_eq!(&**ok.open_from_peer(first.as_bytes()).unwrap(), b"finish");
        assert_eq!(
            &**ok.open_from_peer(retransmitted.as_bytes()).unwrap(),
            b"finish"
        );
        assert_eq!(
            jk.open_from_peer(first.as_bytes()).unwrap_err(),
            PakeError::Aead
        );
        assert_eq!(
            ok.open_from_peer(&first.as_bytes()[..7]).unwrap_err(),
            PakeError::Aead
        );
        ok.take_sealer()
            .expect("the other direction still has its one seal");
    }

    const EXPECTED_S2_VECTOR: &str = "510b81b00270383a062ba1ca2679d6c5cb0b27fdc8";

    /// Fixed vector: S2 is the bare XChaCha20-Poly1305 ciphertext under nonce 0 and AAD `SHA-256(TT)`.
    #[test]
    fn pake_seal_wire_format_is_bare_ciphertext_under_nonce_zero() {
        let sealer = Sealer {
            key: Zeroizing::new([7; 32]),
            transcript_sha256: [9; 32],
        };
        let sealed = sealer.seal(b"akort").unwrap().into_bytes();
        assert_eq!(sealed.len(), b"akort".len() + 16, "no prefix, 16-byte tag");
        assert_eq!(
            hex::encode(&sealed),
            EXPECTED_S2_VECTOR,
            "S2 wire format drifted"
        );
        let opened = aead_open(&[7; 32], &XNonce::default(), &[9; 32], &sealed).unwrap();
        assert_eq!(&**opened, b"akort");
    }

    #[test]
    fn pake_transcript_buffer_is_sized_once_for_any_identity_length() {
        for (a, b) in [(0, 0), (1, 200), (200, 1)] {
            let (ia, ib) = (vec![1u8; a], vec![2u8; b]);
            let share = [3u8; SHARE_LEN];
            let tt = transcript(&[&ia, &ib, &share, &share, &share, &[4u8; 32]]);
            assert_eq!(tt.len(), 6 * 8 + a + b + 3 * SHARE_LEN + 32);
            assert_eq!(tt.capacity(), tt.len());
        }
    }

    #[test]
    fn pake_oversized_qr_text_is_refused_before_decoding() {
        let padded = QrPayload {
            origin_env_id: "e".repeat(MAX_QR_TEXT_LEN),
            ..sample_qr()
        };
        let before = QR_ENCODINGS.with(std::cell::Cell::get);
        assert_eq!(
            format_qr_payload(&padded).unwrap_err(),
            PakeError::MalformedQr
        );
        assert_eq!(
            QR_ENCODINGS.with(std::cell::Cell::get),
            before,
            "rejected from its computed length, before any encoding"
        );
        let giant = encode_qr_text(&padded).unwrap();
        assert_eq!(giant.len(), qr_text_len(&padded).unwrap());
        assert!(giant.len() > MAX_QR_TEXT_LEN);
        assert!(
            decode_qr_text(&giant).is_ok(),
            "valid apart from its length"
        );
        assert_eq!(
            parse_qr_payload(&giant).unwrap_err(),
            PakeError::MalformedQr
        );
        let huge = format!("{QR_PREFIX}{}", "A".repeat(64 * 1024 * 1024));
        assert_eq!(parse_qr_payload(&huge).unwrap_err(), PakeError::MalformedQr);
        let long = QrPayload {
            origin_env_id: "e".repeat(MAX_QR_TEXT_LEN),
            ..sample_qr()
        };
        assert_eq!(
            format_qr_payload(&long).unwrap_err(),
            PakeError::MalformedQr
        );
        let text = format_qr_payload(&sample_qr()).unwrap();
        assert!(text.len() <= MAX_QR_TEXT_LEN);
        assert_eq!(
            format_qr_payload(&parse_qr_payload(&text).unwrap()).unwrap(),
            text
        );
    }

    #[test]
    fn pake_qr_text_length_is_exact_for_every_record_size() {
        for extra in 0..6 {
            for coordination in [None, sample_qr().coordination] {
                let qr = QrPayload {
                    origin_env_id: format!("env{}", "x".repeat(extra)),
                    coordination: coordination.clone(),
                    ..sample_qr()
                };
                let text = encode_qr_text(&qr).unwrap();
                assert_eq!(text.len(), qr_text_len(&qr).unwrap());
                assert_eq!(text.capacity(), text.len(), "no reallocation");
            }
        }
    }
}
