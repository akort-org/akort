//! The origin half of a pairing, played in-process for joiner tests.

use std::sync::Arc;

use akort_mesh::canon::{self, JoinerKind};
use akort_mesh::pake::{self, PakeKeys, Role, Spake2};
use ed25519_dalek::SigningKey;
use prost::Message;

use crate::identity::{DeviceKeys, DeviceSigner};
use crate::v1;

pub const ENV: &str = "env-origin";
pub const NOW: u64 = 1_700_000_000_000;

pub struct Origin {
    pub key: SigningKey,
    pub noise: [u8; 32],
    pub sealing: [u8; 32],
    pub spki: [u8; 32],
    pub qr_secret: [u8; 32],
}

pub fn origin() -> Origin {
    Origin {
        key: SigningKey::from_bytes(&[7; 32]),
        noise: [8; 32],
        sealing: [9; 32],
        spki: [10; 32],
        qr_secret: [11; 32],
    }
}

pub fn signer() -> DeviceSigner {
    DeviceSigner::new(
        Arc::new(DeviceKeys::generate().unwrap()),
        "phone",
        "owner",
        ENV,
    )
}

pub fn qr(origin: &Origin) -> v1::PairingQr {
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

pub fn context(origin: &Origin) -> v1::PairingContext {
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

/// Origin side of `PairStart`: RFC 9382 party B over the AAD it computes from its own view.
pub fn origin_start(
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
        tls_spki_sha256: &context.origin_direct_spki.as_slice().try_into().unwrap(),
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

pub fn host_pins(origin: &Origin) -> v1::HostPins {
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

pub fn cert(origin: &Origin, signer: &DeviceSigner, scopes: &[&str]) -> v1::DeviceCert {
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
pub fn origin_finish(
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

pub fn qr_w(origin: &Origin) -> pake::PasswordScalar {
    pake::password_scalar(&origin.qr_secret, &pake::pake_salt_qr("offer-1")).unwrap()
}

pub fn good_result(origin: &Origin, signer: &DeviceSigner) -> v1::PairingResult {
    v1::PairingResult {
        cert: Some(cert(origin, signer, &["read", "write"])),
        bearer: Some("bearer".into()),
        host_pins: Some(host_pins(origin)),
    }
}

pub fn seal_offer(locator: &str, offer: &v1::RendezvousOffer) -> Vec<u8> {
    pake::seal_rendezvous(
        pake::RendezvousSecret::Typed(locator),
        &canon::rendezvous_handle(locator),
        &offer.encode_to_vec(),
    )
    .unwrap()
}

pub fn typed_code() -> (pake::TypedCode, String) {
    let typed = pake::TypedCode::generate().unwrap();
    let code = pake::format_typed_code(&typed).unwrap();
    (typed, code)
}
