//! S1 pinned TLS 1.3 (lane T2): leaf, SPKI-rollover verifier, RFC 9266 exporter.

use std::sync::{Arc, RwLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, OtherError, SignatureScheme};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::canon::{self, CanonError};

pub const ALPN_H2: &[u8] = b"h2";
pub const ALPN_MESH: &[u8] = b"akort-mesh/1";
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-Channel-Binding";

const SPKI_LEN: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("leaf generation failed: {0}")]
    Generate(#[from] rcgen::Error),
    #[error("malformed certificate")]
    MalformedCertificate,
    #[error("tls configuration: {0}")]
    Config(#[from] rustls::Error),
    #[error("presented SPKI is not covered by a signed rotation record")]
    SpkiPinMismatch,
    #[error("rotation record rejected: {0}")]
    InvalidRotationRecord(#[from] CanonError),
    #[error("rotation record names a different environment")]
    RotationEnvMismatch,
    #[error("rotation record has a malformed SPKI digest")]
    RotationSpkiLength,
    #[error("rotation record is older than the stored one")]
    StaleRotationRecord,
}

pub struct LeafIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Zeroizing<Vec<u8>>,
    pub spki_sha256: [u8; 32],
}

/// Decides whether a presented SPKI digest is currently covered by a signed rotation record.
pub trait SpkiPolicy: Send + Sync + std::fmt::Debug {
    fn accepts(&self, spki_sha256: &[u8; 32], now_ms: u64) -> bool;
}

/// The single ring `CryptoProvider` every mesh TLS config uses; aws-lc is excluded.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    // rustls 0.23.48 deprecates ring only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Self-signed ECDSA P-256 leaf; trust comes only from the SPKI pin, never from a CA.
pub fn generate_leaf(subject_alt_names: &[String]) -> Result<LeafIdentity, TlsError> {
    let certified = rcgen::generate_simple_self_signed(subject_alt_names)?;
    let cert_der = certified.cert.der().to_vec();
    let spki_sha256 = spki_sha256(&cert_der)?;
    Ok(LeafIdentity {
        cert_der,
        key_der: Zeroizing::new(certified.signing_key.serialize_der()),
        spki_sha256,
    })
}

/// SHA-256 over the DER `SubjectPublicKeyInfo` of the end-entity certificate.
pub fn spki_sha256(cert_der: &[u8]) -> Result<[u8; 32], TlsError> {
    let cert = CertificateDer::from(cert_der);
    let end_entity =
        webpki::EndEntityCert::try_from(&cert).map_err(|_| TlsError::MalformedCertificate)?;
    Ok(Sha256::digest(end_entity.subject_public_key_info().as_ref()).into())
}

/// TLS 1.3 only, no client auth, no tickets and no early data, so every connection re-runs the pin check.
pub fn server_config(
    leaf: &LeafIdentity,
    alpn: &[&[u8]],
) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.key_der.to_vec()));
    let mut config = rustls::ServerConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(leaf.cert_der.clone())], key)?;
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config.max_early_data_size = 0;
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    Ok(Arc::new(config))
}

pub fn pinned_client_config(
    policy: Arc<dyn SpkiPolicy>,
    alpn: &[&[u8]],
) -> Result<Arc<rustls::ClientConfig>, TlsError> {
    let provider = crypto_provider();
    let verifier = PinnedVerifier::new(policy, &provider);
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config.enable_early_data = false;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

/// RFC 9266 `tls-exporter` channel binding (32 bytes).
pub fn tls_exporter<D>(conn: &rustls::ConnectionCommon<D>) -> Result<[u8; 32], TlsError> {
    Ok(conn.export_keying_material([0u8; 32], EXPORTER_LABEL, Some(&[]))?)
}

/// Wall-clock milliseconds since the Unix epoch.
pub type ClockMs = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Accepts a leaf only when `policy` covers its SPKI at the handshake time; the hostname is ignored.
/// Time comes from a millisecond clock: rustls hands over whole seconds, which would let a retired
/// SPKI through for up to 999 ms past `current_not_after`.
pub struct PinnedVerifier {
    policy: Arc<dyn SpkiPolicy>,
    algorithms: WebPkiSupportedAlgorithms,
    clock_ms: ClockMs,
}

impl std::fmt::Debug for PinnedVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedVerifier").finish_non_exhaustive()
    }
}

impl PinnedVerifier {
    pub fn new(policy: Arc<dyn SpkiPolicy>, provider: &CryptoProvider) -> Self {
        Self::with_clock(policy, provider, Arc::new(system_clock_ms))
    }

    pub fn with_clock(
        policy: Arc<dyn SpkiPolicy>,
        provider: &CryptoProvider,
        clock_ms: ClockMs,
    ) -> Self {
        Self {
            policy,
            algorithms: provider.signature_verification_algorithms,
            clock_ms,
        }
    }
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = spki_sha256(end_entity)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        if self.policy.accepts(&digest, (self.clock_ms)()) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(CertificateError::Other(
                OtherError(Arc::new(TlsError::SpkiPinMismatch)),
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls13RequiredForQuic,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[derive(Debug, Clone)]
struct StoredRotation {
    rotation_seq: u64,
    issued_at_ms: u64,
    current_spki: [u8; SPKI_LEN],
    current_not_after_ms: u64,
    next_spki: Option<[u8; SPKI_LEN]>,
    next_not_before_ms: u64,
}

/// S1 rollover: a SPKI is accepted only while a signed record (Announce, Switch, Finalize) covers it.
#[derive(Debug)]
pub struct RotationPolicy {
    env_id: String,
    origin_ed25519_pub: [u8; 32],
    stored: RwLock<Option<StoredRotation>>,
}

impl RotationPolicy {
    /// Fails closed until the first signed record is installed.
    pub fn new(env_id: impl Into<String>, origin_ed25519_pub: [u8; 32]) -> Self {
        Self {
            env_id: env_id.into(),
            origin_ed25519_pub,
            stored: RwLock::new(None),
        }
    }

    /// Verifies and stores a record; it must not be older than the stored one by `(rotation_seq, issued_at_ms)`.
    pub fn install(&self, record: &[u8], signature: &[u8]) -> Result<u64, TlsError> {
        let fields = canon::verify_spki_rotation(record, signature, &self.origin_ed25519_pub)?;
        if fields.env_id != self.env_id {
            return Err(TlsError::RotationEnvMismatch);
        }
        let next_spki = fields.next_spki.map(spki_array).transpose()?;
        let incoming = StoredRotation {
            rotation_seq: fields.rotation_seq,
            issued_at_ms: fields.issued_at_ms,
            current_spki: spki_array(fields.current_spki)?,
            current_not_after_ms: fields.current_not_after_ms,
            next_spki,
            next_not_before_ms: fields.next_not_before_ms,
        };
        let mut stored = self.stored.write().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = stored.as_ref()
            && (incoming.rotation_seq, incoming.issued_at_ms) < (old.rotation_seq, old.issued_at_ms)
        {
            return Err(TlsError::StaleRotationRecord);
        }
        let seq = incoming.rotation_seq;
        *stored = Some(incoming);
        Ok(seq)
    }

    pub fn rotation_seq(&self) -> Option<u64> {
        let stored = self.stored.read().unwrap_or_else(|e| e.into_inner());
        stored.as_ref().map(|r| r.rotation_seq)
    }
}

fn spki_array(bytes: &[u8]) -> Result<[u8; SPKI_LEN], TlsError> {
    bytes.try_into().map_err(|_| TlsError::RotationSpkiLength)
}

impl SpkiPolicy for RotationPolicy {
    fn accepts(&self, spki_sha256: &[u8; 32], now_ms: u64) -> bool {
        let stored = self.stored.read().unwrap_or_else(|e| e.into_inner());
        let Some(r) = stored.as_ref() else {
            return false;
        };
        if now_ms >= r.current_not_after_ms {
            return false;
        }
        *spki_sha256 == r.current_spki
            || (r.next_spki.as_ref() == Some(spki_sha256) && now_ms >= r.next_not_before_ms)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::canon::{SpkiRotationFields, spki_rotation};

    const ENV: &str = "env-a";

    fn origin_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn origin_pub() -> [u8; 32] {
        origin_key().verifying_key().to_bytes()
    }

    fn leaf() -> LeafIdentity {
        generate_leaf(&["localhost".to_owned()]).unwrap()
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    #[derive(Clone, Copy)]
    struct Rec<'a> {
        seq: u64,
        current: &'a [u8; 32],
        not_after: u64,
        next: Option<&'a [u8; 32]>,
        not_before: u64,
        issued: u64,
    }

    fn signed(key: &SigningKey, env: &str, r: &Rec<'_>) -> (Vec<u8>, [u8; 64]) {
        let msg = spki_rotation(&SpkiRotationFields {
            env_id: env,
            rotation_seq: r.seq,
            current_spki: r.current,
            current_not_after_ms: r.not_after,
            next_spki: r.next.map(|n| n.as_slice()),
            next_not_before_ms: r.not_before,
            issued_at_ms: r.issued,
        });
        (msg.as_bytes().to_vec(), canon::sign(key, &msg))
    }

    fn install(policy: &RotationPolicy, r: &Rec<'_>) -> Result<u64, TlsError> {
        let (bytes, sig) = signed(&origin_key(), ENV, r);
        policy.install(&bytes, &sig)
    }

    fn policy() -> Arc<RotationPolicy> {
        Arc::new(RotationPolicy::new(ENV, origin_pub()))
    }

    fn handshake(
        client: Arc<rustls::ClientConfig>,
        server: Arc<rustls::ServerConfig>,
    ) -> Result<(rustls::ClientConnection, rustls::ServerConnection), rustls::Error> {
        let name = ServerName::try_from("localhost").unwrap();
        let mut c = rustls::ClientConnection::new(client, name).unwrap();
        let mut s = rustls::ServerConnection::new(server).unwrap();
        while c.is_handshaking() || s.is_handshaking() {
            pump(&mut c, &mut s)?;
            pump(&mut s, &mut c)?;
        }
        Ok((c, s))
    }

    trait Wire {
        fn drain(&mut self) -> Vec<u8>;
        fn feed(&mut self, wire: &[u8]) -> Result<(), rustls::Error>;
    }

    macro_rules! wire {
        ($t:ty) => {
            impl Wire for $t {
                fn drain(&mut self) -> Vec<u8> {
                    let mut out = Vec::new();
                    while self.wants_write() {
                        self.write_tls(&mut out).unwrap();
                    }
                    out
                }
                fn feed(&mut self, wire: &[u8]) -> Result<(), rustls::Error> {
                    let mut cursor = Cursor::new(wire);
                    while (cursor.position() as usize) < wire.len() {
                        self.read_tls(&mut cursor).unwrap();
                        self.process_new_packets()?;
                    }
                    Ok(())
                }
            }
        };
    }
    wire!(rustls::ClientConnection);
    wire!(rustls::ServerConnection);

    fn pump(from: &mut impl Wire, to: &mut impl Wire) -> Result<(), rustls::Error> {
        let bytes = from.drain();
        if bytes.is_empty() {
            return Ok(());
        }
        to.feed(&bytes)
    }

    fn dial(
        policy: &Arc<RotationPolicy>,
        server_leaf: &LeafIdentity,
    ) -> Result<(rustls::ClientConnection, rustls::ServerConnection), rustls::Error> {
        let client = pinned_client_config(policy.clone(), &[ALPN_H2]).unwrap();
        let server = server_config(server_leaf, &[ALPN_H2]).unwrap();
        handshake(client, server)
    }

    fn at(ms: u64) -> UnixTime {
        UnixTime::since_unix_epoch(Duration::from_millis(ms))
    }

    /// A verifier whose millisecond clock the test sets.
    struct Clocked {
        verifier: PinnedVerifier,
        now: Arc<std::sync::atomic::AtomicU64>,
    }

    fn clocked(policy: Arc<RotationPolicy>) -> Clocked {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let clock = now.clone();
        let verifier = PinnedVerifier::with_clock(
            policy,
            &crypto_provider(),
            Arc::new(move || clock.load(std::sync::atomic::Ordering::Relaxed)),
        );
        Clocked { verifier, now }
    }

    fn verify_at(
        clocked: &Clocked,
        leaf: &LeafIdentity,
        ms: u64,
    ) -> Result<ServerCertVerified, rustls::Error> {
        clocked.now.store(ms, std::sync::atomic::Ordering::Relaxed);
        // rustls' own whole-second `now` is deliberately wrong-footed: it must not matter.
        clocked.verifier.verify_server_cert(
            &CertificateDer::from(leaf.cert_der.clone()),
            &[],
            &ServerName::try_from("localhost").unwrap(),
            &[],
            at(ms.saturating_sub(ms % 1000)),
        )
    }

    fn is_pin_mismatch(err: &rustls::Error) -> bool {
        matches!(
            err,
            rustls::Error::InvalidCertificate(CertificateError::Other(other))
                if matches!(other.0.downcast_ref::<TlsError>(), Some(TlsError::SpkiPinMismatch))
        )
    }

    #[test]
    fn tls_leaf_spki_matches_generated_digest_and_rejects_garbage() {
        let l = leaf();
        assert_eq!(spki_sha256(&l.cert_der).unwrap(), l.spki_sha256);
        assert_ne!(l.spki_sha256, leaf().spki_sha256);
        assert!(!l.key_der.is_empty());
        assert!(matches!(
            spki_sha256(b"not a certificate"),
            Err(TlsError::MalformedCertificate)
        ));
    }

    #[test]
    fn tls_pinned_handshake_negotiates_alpn_and_binds_exporter() {
        let l = leaf();
        let p = policy();
        let now = now_ms();
        install(
            &p,
            &Rec {
                seq: 1,
                current: &l.spki_sha256,
                not_after: now + 60_000,
                next: None,
                not_before: 0,
                issued: now,
            },
        )
        .unwrap();
        let (c, s) = dial(&p, &l).unwrap();
        assert_eq!(c.alpn_protocol(), Some(ALPN_H2));
        assert_eq!(s.alpn_protocol(), Some(ALPN_H2));
        assert_eq!(c.protocol_version(), Some(rustls::ProtocolVersion::TLSv1_3));
        let (ec, es) = (tls_exporter(&c).unwrap(), tls_exporter(&s).unwrap());
        assert_eq!(ec, es);
        assert_ne!(ec, [0u8; 32]);
        let (c2, _s2) = dial(&p, &l).unwrap();
        assert_ne!(tls_exporter(&c2).unwrap(), ec);
    }

    #[test]
    fn tls_exporter_fails_before_handshake_completes() {
        let client = pinned_client_config(policy(), &[ALPN_H2]).unwrap();
        let c = rustls::ClientConnection::new(client, ServerName::try_from("localhost").unwrap())
            .unwrap();
        assert!(tls_exporter(&c).is_err());
    }

    #[test]
    fn tls_unannounced_spki_and_empty_policy_fail_closed() {
        let (a, stranger) = (leaf(), leaf());
        let p = policy();
        let err = dial(&p, &a).map(|_| ()).expect_err("no record installed");
        assert!(is_pin_mismatch(&err), "{err:?}");

        let now = now_ms();
        install(
            &p,
            &Rec {
                seq: 1,
                current: &a.spki_sha256,
                not_after: now + 60_000,
                next: None,
                not_before: 0,
                issued: now,
            },
        )
        .unwrap();
        let err = dial(&p, &stranger)
            .map(|_| ())
            .expect_err("unannounced SPKI");
        assert!(is_pin_mismatch(&err), "{err:?}");
        dial(&p, &a).unwrap();
    }

    #[test]
    fn tls_rollover_announce_switch_finalize() {
        let (a, b) = (leaf(), leaf());
        let p = policy();
        let (t_switch, t_a_end) = (1_000_000u64, 2_000_000u64);
        let verifier = clocked(p.clone());

        install(
            &p,
            &Rec {
                seq: 1,
                current: &a.spki_sha256,
                not_after: t_a_end,
                next: Some(&b.spki_sha256),
                not_before: t_switch,
                issued: 10,
            },
        )
        .unwrap();
        assert!(verify_at(&verifier, &a, t_switch - 1).is_ok());
        assert!(is_pin_mismatch(
            &verify_at(&verifier, &b, t_switch - 1).unwrap_err()
        ));
        assert!(verify_at(&verifier, &a, t_switch).is_ok());
        assert!(verify_at(&verifier, &b, t_switch).is_ok());
        assert!(verify_at(&verifier, &b, t_a_end - 1).is_ok());
        assert!(verify_at(&verifier, &b, t_a_end).is_err());

        install(
            &p,
            &Rec {
                seq: 2,
                current: &b.spki_sha256,
                not_after: t_a_end + 30_000,
                next: None,
                not_before: 0,
                issued: t_switch + 5,
            },
        )
        .unwrap();
        assert!(is_pin_mismatch(
            &verify_at(&verifier, &a, t_switch + 10).unwrap_err()
        ));
        assert!(verify_at(&verifier, &b, t_switch + 10).is_ok());
        assert!(verify_at(&verifier, &b, t_a_end + 29_999).is_ok());
        assert!(verify_at(&verifier, &b, t_a_end + 30_000).is_err());
    }

    #[test]
    fn tls_rollover_switch_is_served_in_a_real_handshake() {
        let (a, b) = (leaf(), leaf());
        let p = policy();
        let now = now_ms();
        install(
            &p,
            &Rec {
                seq: 1,
                current: &a.spki_sha256,
                not_after: now + 60_000,
                next: Some(&b.spki_sha256),
                not_before: now.saturating_sub(1_000),
                issued: now,
            },
        )
        .unwrap();
        dial(&p, &a).unwrap();
        dial(&p, &b).unwrap();

        install(
            &p,
            &Rec {
                seq: 2,
                current: &b.spki_sha256,
                not_after: now + 60_000,
                next: None,
                not_before: 0,
                issued: now + 1,
            },
        )
        .unwrap();
        dial(&p, &b).unwrap();
        let err = dial(&p, &a)
            .map(|_| ())
            .expect_err("Finalize retires A, no resumption bypass");
        assert!(is_pin_mismatch(&err), "{err:?}");
    }

    #[test]
    fn tls_retired_spki_is_rejected_within_the_second_it_expires() {
        let (a, b) = (leaf(), leaf());
        let p = policy();
        let verifier = clocked(p.clone());
        let t_a_end = 2_000_500u64;
        install(
            &p,
            &Rec {
                seq: 1,
                current: &a.spki_sha256,
                not_after: t_a_end,
                next: Some(&b.spki_sha256),
                not_before: 1_000_250,
                issued: 10,
            },
        )
        .unwrap();
        assert!(verify_at(&verifier, &a, t_a_end - 1).is_ok());
        assert!(verify_at(&verifier, &a, t_a_end).is_err());
        assert!(verify_at(&verifier, &a, t_a_end + 499).is_err());
        assert!(verify_at(&verifier, &b, 1_000_249).is_err());
        assert!(verify_at(&verifier, &b, 1_000_250).is_ok());
    }

    #[test]
    fn tls_client_that_missed_finalize_rejects_a_then_recovers_via_signed_record() {
        let (a, b) = (leaf(), leaf());
        let p = policy();
        let verifier = clocked(p.clone());
        let t_a_end = 2_000_000u64;
        install(
            &p,
            &Rec {
                seq: 1,
                current: &a.spki_sha256,
                not_after: t_a_end,
                next: Some(&b.spki_sha256),
                not_before: 1_000_000,
                issued: 10,
            },
        )
        .unwrap();
        assert!(verify_at(&verifier, &a, t_a_end - 1).is_ok());
        assert!(verify_at(&verifier, &a, t_a_end).is_err());
        assert!(verify_at(&verifier, &b, t_a_end).is_err());

        let seq = install(
            &p,
            &Rec {
                seq: 2,
                current: &b.spki_sha256,
                not_after: t_a_end + 2_592_000_000,
                next: None,
                not_before: 0,
                issued: t_a_end,
            },
        )
        .unwrap();
        assert_eq!(seq, 2);
        assert_eq!(p.rotation_seq(), Some(2));
        assert!(verify_at(&verifier, &b, t_a_end + 1).is_ok());
        assert!(verify_at(&verifier, &a, t_a_end + 1).is_err());
    }

    #[test]
    fn tls_record_forged_with_stolen_a_key_is_rejected() {
        let (a, b) = (leaf(), leaf());
        let p = policy();
        let verifier = clocked(p.clone());
        let t_a_end = 2_000_000u64;
        install(
            &p,
            &Rec {
                seq: 1,
                current: &a.spki_sha256,
                not_after: t_a_end,
                next: None,
                not_before: 0,
                issued: 10,
            },
        )
        .unwrap();

        let attacker = SigningKey::from_bytes(&[9u8; 32]);
        let forged = Rec {
            seq: 9,
            current: &a.spki_sha256,
            not_after: u64::MAX,
            next: Some(&b.spki_sha256),
            not_before: 0,
            issued: t_a_end,
        };
        let (bytes, sig) = signed(&attacker, ENV, &forged);
        assert!(matches!(
            p.install(&bytes, &sig),
            Err(TlsError::InvalidRotationRecord(
                CanonError::InvalidSignature
            ))
        ));

        let (genuine_bytes, genuine_sig) = signed(&origin_key(), ENV, &forged);
        let mut tampered = genuine_bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(p.install(&tampered, &genuine_sig).is_err());

        assert_eq!(p.rotation_seq(), Some(1));
        assert!(verify_at(&verifier, &a, t_a_end).is_err());
    }

    #[test]
    fn tls_rotation_install_rejects_wrong_env_stale_and_malformed_records() {
        let a = leaf();
        let p = policy();
        let base = Rec {
            seq: 5,
            current: &a.spki_sha256,
            not_after: 9_000,
            next: None,
            not_before: 0,
            issued: 100,
        };
        install(&p, &base).unwrap();

        let (bytes, sig) = signed(&origin_key(), "env-other", &base);
        assert!(matches!(
            p.install(&bytes, &sig),
            Err(TlsError::RotationEnvMismatch)
        ));

        for stale in [
            Rec {
                seq: 4,
                issued: 999,
                ..base
            },
            Rec { issued: 99, ..base },
        ] {
            assert!(matches!(
                install(&p, &stale),
                Err(TlsError::StaleRotationRecord)
            ));
        }
        assert_eq!(
            install(
                &p,
                &Rec {
                    issued: 101,
                    ..base
                }
            )
            .unwrap(),
            5
        );

        let msg = spki_rotation(&SpkiRotationFields {
            env_id: ENV,
            rotation_seq: 6,
            current_spki: &[1u8; 31],
            current_not_after_ms: 9_000,
            next_spki: None,
            next_not_before_ms: 0,
            issued_at_ms: 200,
        });
        assert!(matches!(
            p.install(msg.as_bytes(), &canon::sign(&origin_key(), &msg)),
            Err(TlsError::RotationSpkiLength)
        ));
        assert_eq!(p.rotation_seq(), Some(5));
    }

    #[test]
    fn tls_configs_disable_early_data_and_tickets() {
        let l = leaf();
        let server = server_config(&l, &[ALPN_MESH, ALPN_H2]).unwrap();
        assert_eq!(server.max_early_data_size, 0);
        assert_eq!(server.send_tls13_tickets, 0);
        assert_eq!(
            server.alpn_protocols,
            vec![ALPN_MESH.to_vec(), ALPN_H2.to_vec()]
        );
        let client = pinned_client_config(policy(), &[ALPN_MESH]).unwrap();
        assert!(!client.enable_early_data);
        assert_eq!(client.alpn_protocols, vec![ALPN_MESH.to_vec()]);
    }
}
