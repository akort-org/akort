//! A paired device's bearer authenticates at the daemon.

use akort_mesh::canon::{self, JoinerKind};

use super::{DaemonHost, OnDaemon};
use crate::mesh::pairing::test_support::*;
use crate::mesh::pairing::{OfferState, host_pins_message, key32, pair_finish};

fn origin(label: &str) -> OnDaemon<Origin> {
    let host = DaemonHost::new();
    let origin = origin_on(&host.host, label);
    host.attach(origin)
}

#[tokio::test]
async fn qr_and_typed_codes_pair_devices_with_bearer_verifier_apart_from_public_key() {
    let o = origin("codes");
    let ctx = tls(7);
    let joiner = Joiner::over(&ctx, served(&o.daemon), JoinerKind::Device);

    let by_qr = offer(&o.daemon, JoinerKind::Device).await;
    let qr = by_qr.qr.as_ref().expect("qr");
    let join = device_join("phone-qr", 1);
    let pending = joiner
        .start(&o.daemon, &ctx, &qr.offer_id, Code::Qr(&qr.secret), &join)
        .await
        .expect("start");
    let keys = pending.keys.expect("cB verifies");
    let response = pair_finish(&o.daemon, &ctx, pending.finish)
        .await
        .expect("finish");
    let result = open_result(&keys, &response);
    let bearer = result.bearer.expect("direct TLS device gets a bearer");
    let cert = result.cert.expect("cert");
    let identity = o.daemon.mesh().host_keys().unwrap().identity(ENV);
    canon::verify_device_cert(
        canon::device_cert(&canon::DeviceCertFields {
            device_id: &cert.device_id,
            principal_id: &cert.principal_id,
            issuer_env_id: &cert.issuer_env_id,
            ed25519_pub: &key32(&cert.ed25519_pub).unwrap(),
            x25519_pub: &key32(&cert.x25519_pub).unwrap(),
            scopes: cert.scopes.iter().map(String::as_str).collect(),
            issued_at_ms: cert.issued_at_ms,
        })
        .as_bytes(),
        &cert.issuer_ed25519_sig,
        &identity.ed25519_pub,
    )
    .expect("cert signed by the origin");
    assert_eq!(cert.scopes, vec!["read", "write", "answer"]);
    let pins = result.host_pins.expect("pins");
    canon::verify_host_pins(
        host_pins_message(&pins).unwrap().as_bytes(),
        &pins.origin_ed25519_sig,
        &identity.ed25519_pub,
    )
    .expect("signed host pins");

    let grant = o.daemon.mesh().device_grant("phone-qr").expect("grant");
    assert_eq!(grant.ed25519_pub.to_vec(), join.ed25519_pub);
    let verifier = o
        .daemon
        .read(|s| s.internal.device_credentials.get("phone-qr").cloned());
    assert_eq!(
        verifier,
        Some(crate::identity::credential_digest("phone-qr", &bearer)),
        "the verifier is a digest of the random bearer"
    );
    assert_ne!(
        verifier,
        Some(crate::identity::credential_digest(
            "phone-qr",
            &hex::encode(&join.ed25519_pub)
        )),
        "the public key is never the credential"
    );
    let actor = o
        .daemon
        .authenticate(None, Some("phone-qr"), Some(&bearer), false)
        .expect("bearer authenticates");
    assert_eq!(actor.device, "phone-qr");
    assert_eq!(
        o.daemon.mesh().pairing().offer_state(&qr.offer_id),
        Some(OfferState::Consumed)
    );

    let by_code = offer(&o.daemon, JoinerKind::Device).await;
    let pending = joiner
        .start(
            &o.daemon,
            &ctx,
            &by_code.offer.as_ref().unwrap().offer_id,
            Code::Typed(&by_code.typed_code),
            &device_join("phone-typed", 9),
        )
        .await
        .expect("typed start");
    let keys = pending.keys.expect("typed cB");
    let response = pair_finish(&o.daemon, &ctx, pending.finish)
        .await
        .expect("typed finish");
    assert!(open_result(&keys, &response).bearer.is_some());
    assert_eq!(
        scalar(&o.daemon, "SELECT COUNT(*) FROM device_keys").await,
        2
    );
}
