use std::sync::Arc;

use ed25519_dalek::SigningKey;

use super::*;
use crate::test_support::pairing_origin::*;

const EXPORTER: [u8; 32] = [4; 32];

fn connection(spki: [u8; 32], exporter: [u8; 32]) -> ObservedConnection {
    ObservedConnection {
        binding: ChannelBinding::TlsExporter(exporter),
        spki_sha256: Some(spki),
    }
}

#[test]
fn qr_pairing_round_trips_and_returns_the_verified_result() {
    let (origin, signer) = (origin(), signer());
    let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
    let ctx = context(&origin);
    let (response, origin_keys) = origin_start(&origin, &ctx, &qr_w(&origin), &request, EXPORTER);
    let (finish, awaiting) = joiner
        .finish_start(
            &response,
            PairingPath::Direct(connection(origin.spki, EXPORTER)),
            &signer,
            NOW,
        )
        .unwrap();
    let sealed = origin_finish(&origin_keys, &finish, &good_result(&origin, &signer));
    let result = awaiting.open_result(&sealed, &signer).unwrap();
    assert_eq!(result.bearer.as_deref(), Some("bearer"));
    assert_eq!(result.cert.unwrap().device_id, "phone");
}

#[test]
fn typed_code_pairing_binds_the_observed_spki_and_exporter() {
    let (origin, signer) = (origin(), signer());
    let typed = pake::TypedCode::generate().unwrap();
    let code = pake::format_typed_code(&typed).unwrap();
    let input = PairingInput::TypedCode {
        address: "host:1".into(),
        code,
    };
    let (joiner, request) = Joiner::start(&input).unwrap();
    assert_eq!(
        request.offer,
        Some(v1::pair_start_request::Offer::Locator(
            typed.locator.clone()
        ))
    );
    let salt = pake::pake_salt_typed(&typed.locator);
    let w = pake::password_scalar(&typed.secret, &salt).unwrap();
    let (response, origin_keys) = origin_start(&origin, &context(&origin), &w, &request, EXPORTER);
    let (finish, awaiting) = joiner
        .finish_start(
            &response,
            PairingPath::Direct(connection(origin.spki, EXPORTER)),
            &signer,
            NOW,
        )
        .unwrap();
    let sealed = origin_finish(&origin_keys, &finish, &good_result(&origin, &signer));
    awaiting.open_result(&sealed, &signer).unwrap();

    let (joiner, request) = Joiner::start(&input).unwrap();
    let (response, _) = origin_start(&origin, &context(&origin), &w, &request, EXPORTER);
    let other_channel = joiner.finish_start(
        &response,
        PairingPath::Direct(connection(origin.spki, [5; 32])),
        &signer,
        NOW,
    );
    assert!(matches!(
        other_channel,
        Err(ClientError::Pairing(PairingFailure::WrongCode))
    ));
}

#[test]
fn a_mitm_that_rewrites_the_spki_still_fails_confirmation() {
    let (origin, signer) = (origin(), signer());
    let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
    let mitm_spki = [99; 32];
    let mut forged = context(&origin);
    forged.origin_direct_spki = mitm_spki.to_vec();
    let (response, _) = origin_start(
        &origin,
        &context(&origin),
        &qr_w(&origin),
        &request,
        EXPORTER,
    );
    let mut response = response;
    response.context = Some(forged);
    let outcome = joiner.finish_start(
        &response,
        PairingPath::Direct(connection(mitm_spki, EXPORTER)),
        &signer,
        NOW,
    );
    assert!(matches!(outcome, Err(ClientError::Unauthorized(_))));

    // Typed path has no QR pins to catch it first, so the relayed `cB` must fail on its own.
    let typed = pake::TypedCode::generate().unwrap();
    let input = PairingInput::TypedCode {
        address: "host:1".into(),
        code: pake::format_typed_code(&typed).unwrap(),
    };
    let (joiner, request) = Joiner::start(&input).unwrap();
    let w = pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator)).unwrap();
    let (mut response, _) = origin_start(&origin, &context(&origin), &w, &request, EXPORTER);
    response.context.as_mut().unwrap().origin_direct_spki = mitm_spki.to_vec();
    let outcome = joiner.finish_start(
        &response,
        PairingPath::Direct(connection(mitm_spki, EXPORTER)),
        &signer,
        NOW,
    );
    assert!(matches!(
        outcome,
        Err(ClientError::Pairing(PairingFailure::WrongCode))
    ));
}

#[test]
fn wrong_secret_and_forged_context_fail_closed_before_pair_finish() {
    let (origin, signer) = (origin(), signer());
    let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
    let wrong = pake::password_scalar(&[1; 32], &pake::pake_salt_qr("offer-1")).unwrap();
    let (response, _) = origin_start(&origin, &context(&origin), &wrong, &request, EXPORTER);
    assert!(matches!(
        joiner.finish_start(
            &response,
            PairingPath::Direct(connection(origin.spki, EXPORTER)),
            &signer,
            NOW
        ),
        Err(ClientError::Pairing(PairingFailure::WrongCode))
    ));

    let mut impostor = origin_for_key(&origin, [77; 32]);
    impostor.qr_secret = origin.qr_secret;
    let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
    let (response, _) = origin_start(
        &impostor,
        &context(&impostor),
        &qr_w(&origin),
        &request,
        EXPORTER,
    );
    let outcome = joiner.finish_start(
        &response,
        PairingPath::Direct(connection(origin.spki, EXPORTER)),
        &signer,
        NOW,
    );
    assert!(
        matches!(&outcome, Err(ClientError::Unauthorized(m)) if m.contains("QR pins")),
        "{}",
        outcome.err().map_or_else(String::new, |e| e.to_string())
    );
}

fn origin_for_key(base: &Origin, seed: [u8; 32]) -> Origin {
    Origin {
        key: SigningKey::from_bytes(&seed),
        noise: base.noise,
        sealing: base.sealing,
        spki: base.spki,
        qr_secret: base.qr_secret,
    }
}

#[test]
fn unsupported_channel_unobserved_leaf_and_expired_offer_are_refused() {
    let (origin, signer) = (origin(), signer());
    let attempt = |connection: ObservedConnection, now: u64| {
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let (response, _) = origin_start(
            &origin,
            &context(&origin),
            &qr_w(&origin),
            &request,
            EXPORTER,
        );
        joiner
            .finish_start(&response, PairingPath::Direct(connection), &signer, now)
            .err()
    };
    let noise = ObservedConnection {
        binding: ChannelBinding::Noise([1; 32]),
        spki_sha256: None,
    };
    assert!(matches!(
        attempt(noise, NOW),
        Some(ClientError::InvalidArgument(_))
    ));
    let no_leaf = ObservedConnection {
        binding: ChannelBinding::TlsExporter(EXPORTER),
        spki_sha256: None,
    };
    assert!(matches!(
        attempt(no_leaf, NOW),
        Some(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        attempt(connection(origin.spki, EXPORTER), NOW + 60_000),
        Some(ClientError::Pairing(PairingFailure::Expired))
    ));
    assert!(attempt(connection(origin.spki, EXPORTER), NOW).is_none());
}

#[test]
fn scanned_qr_text_keeps_pins_secret_and_the_mode_2_locator() {
    let origin = origin();
    let payload = |coordination| pake::QrPayload {
        offer_id: "offer-1".into(),
        origin_env_id: ENV.into(),
        origin_ed25519_pub: origin.key.verifying_key().to_bytes(),
        origin_noise_x25519_pub: origin.noise,
        origin_sealing_x25519_pub: origin.sealing,
        tls_spki_sha256: origin.spki,
        coordination,
        secret: zeroize::Zeroizing::new(origin.qr_secret),
    };
    let direct = pake::format_qr_payload(&payload(None)).unwrap();
    assert_eq!(
        PairingInput::from_qr_text(&format!(" {direct}\n")).unwrap(),
        PairingInput::Qr(qr(&origin))
    );
    let locator = pake::TypedCode::generate().unwrap().locator;
    let mode2 = pake::format_qr_payload(&payload(Some(pake::QrCoordination {
        coordination_url: "wss://relay.example".into(),
        origin_node_pub: vec![3; 32],
        locator: locator.clone(),
    })))
    .unwrap();
    let input = PairingInput::from_qr_text(&mode2).unwrap();
    let PairingInput::Qr(scanned) = &input else {
        panic!("expected a QR input");
    };
    assert_eq!(scanned.locator.as_deref(), Some(locator.as_str()));
    assert_eq!(
        scanned.coordination_url.as_deref(),
        Some("wss://relay.example")
    );
    assert!(PairingInput::from_qr_text("akort-pair-v1:garbage").is_err());
    let oversized = format!("{}{}", pake::QR_PREFIX, "A".repeat(pake::MAX_QR_TEXT_LEN));
    assert_eq!(
        PairingInput::from_qr_text(&oversized),
        Err(ClientError::Pairing(PairingFailure::Invalid))
    );
}

#[test]
fn qr_mode_2_addressing_derives_handle_and_key_and_is_all_or_none() {
    let origin = origin();
    assert!(qr_rendezvous(&qr(&origin)).unwrap().is_none());

    let locator = "ABCDEFGH".to_owned();
    let mode2 = v1::PairingQr {
        coordination_url: Some("wss://relay.example/v1/tunnel".into()),
        origin_node_pub: Some(vec![3; 32]),
        locator: Some(locator.clone()),
        ..qr(&origin)
    };
    let rendezvous = qr_rendezvous(&mode2).unwrap().unwrap();
    assert_eq!(rendezvous.handle, canon::rendezvous_handle(&locator));
    assert_eq!(rendezvous.origin_node_pub, [3; 32]);
    assert_eq!(rendezvous.coordination_url, "wss://relay.example/v1/tunnel");

    let offer = v1::RendezvousOffer {
        version: 1,
        origin_node_pub: vec![3; 32],
        origin_env_id: ENV.into(),
        offer_id: "offer-1".into(),
        expires_at_ms: NOW,
    };
    let wrap = |locator: &str, handle: &str, offer: &v1::RendezvousOffer| {
        pake::seal_rendezvous(
            pake::RendezvousSecret::Typed(locator),
            handle,
            &offer.encode_to_vec(),
        )
        .unwrap()
    };
    let sealed = wrap(&locator, &rendezvous.handle, &offer);
    assert_eq!(rendezvous.open_offer(&sealed).unwrap(), offer);
    assert!(
        rendezvous
            .open_offer(&wrap("ZZZZZZZZ", &rendezvous.handle, &offer))
            .is_err()
    );
    assert!(
        rendezvous
            .open_offer(&wrap(&locator, "other-handle", &offer))
            .is_err()
    );
    let swapped = v1::RendezvousOffer {
        origin_node_pub: vec![4; 32],
        ..offer.clone()
    };
    assert!(matches!(
        rendezvous.open_offer(&wrap(&locator, &rendezvous.handle, &swapped)),
        Err(ClientError::Unauthorized(_))
    ));

    for partial in [
        v1::PairingQr {
            coordination_url: mode2.coordination_url.clone(),
            ..qr(&origin)
        },
        v1::PairingQr {
            locator: mode2.locator.clone(),
            ..qr(&origin)
        },
        v1::PairingQr {
            origin_node_pub: mode2.origin_node_pub.clone(),
            ..qr(&origin)
        },
        v1::PairingQr {
            locator: Some(locator.to_lowercase()),
            ..mode2.clone()
        },
        v1::PairingQr {
            origin_node_pub: Some(vec![3; 31]),
            ..mode2.clone()
        },
    ] {
        assert!(qr_rendezvous(&partial).is_err());
        assert!(Joiner::start(&PairingInput::Qr(partial)).is_err());
    }
    assert!(Joiner::start(&PairingInput::Qr(mode2)).is_ok());
}

#[test]
fn malformed_inputs_never_reach_the_network() {
    let origin = origin();
    let mut short = qr(&origin);
    short.secret.truncate(31);
    assert!(Joiner::start(&PairingInput::Qr(short)).is_err());
    let mut nameless = qr(&origin);
    nameless.offer_id.clear();
    assert!(Joiner::start(&PairingInput::Qr(nameless)).is_err());
    for code in ["", "ABCDEFGH", "ABCDEFGH-12345", "UUUUUUUU-UUUUUUUUUU!"] {
        let input = PairingInput::TypedCode {
            address: "host:1".into(),
            code: code.into(),
        };
        assert!(Joiner::start(&input).is_err(), "{code}");
    }
}

#[test]
fn tampered_results_are_rejected() {
    let (origin, signer) = (origin(), signer());
    let run = |tamper: &dyn Fn(&mut v1::PairingResult)| {
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
        let (response, keys) = origin_start(
            &origin,
            &context(&origin),
            &qr_w(&origin),
            &request,
            EXPORTER,
        );
        let (finish, awaiting) = joiner
            .finish_start(
                &response,
                PairingPath::Direct(connection(origin.spki, EXPORTER)),
                &signer,
                NOW,
            )
            .unwrap();
        let mut result = good_result(&origin, &signer);
        tamper(&mut result);
        awaiting.open_result(&origin_finish(&keys, &finish, &result), &signer)
    };
    assert!(run(&|_| {}).is_ok());
    assert!(run(&|r| r.cert.as_mut().unwrap().scopes.push("forward".into())).is_err());
    assert!(run(&|r| r.cert.as_mut().unwrap().device_id = "other".into()).is_err());
    assert!(run(&|r| r.cert.as_mut().unwrap().issuer_ed25519_sig[0] ^= 1).is_err());
    assert!(run(&|r| r.cert = None).is_err());
    assert!(run(&|r| r.host_pins.as_mut().unwrap().origin_ed25519_sig[0] ^= 1).is_err());
    assert!(
        run(&|r| {
            r.host_pins
                .as_mut()
                .unwrap()
                .spki_rotation
                .as_mut()
                .unwrap()
                .current_spki = vec![1; 32];
        })
        .is_err()
    );
    assert!(run(&|r| r.host_pins.as_mut().unwrap().noise_x25519_pub = vec![1; 32]).is_err());
    assert!(run(&|r| r.host_pins = None).is_err());
}

#[test]
fn host_pins_verify_only_under_the_pinned_origin_and_env() {
    let origin = origin();
    let pins = host_pins(&origin);
    let pub_key = origin.key.verifying_key().to_bytes();
    let verified = verify_host_pins(&pins, &pub_key, ENV).unwrap();
    assert_eq!(
        verified.rotation_signature,
        pins.spki_rotation.as_ref().unwrap().origin_ed25519_sig
    );
    assert!(verify_host_pins(&pins, &pub_key, "other-env").is_err());
    assert!(verify_host_pins(&pins, &[1; 32], ENV).is_err());
    let mut stale = pins;
    stale.issued_at_ms += 1;
    assert!(verify_host_pins(&stale, &pub_key, ENV).is_err());
}

#[test]
fn rendezvous_blob_opens_identically_through_typed_and_qr_paths() {
    let origin = origin();
    let (typed, code) = typed_code();
    let offer = v1::RendezvousOffer {
        version: 1,
        origin_node_pub: vec![3; 32],
        origin_env_id: ENV.into(),
        offer_id: "offer-1".into(),
        expires_at_ms: NOW,
    };
    let blob = seal_offer(&typed.locator, &offer);
    let typed_target = Mode2Target::resolve(&PairingInput::TypedCode {
        address: "https://coord.example".into(),
        code,
    })
    .unwrap();
    let qr_target = Mode2Target::resolve(&PairingInput::Qr(v1::PairingQr {
        coordination_url: Some("https://coord.example".into()),
        origin_node_pub: Some(vec![3; 32]),
        locator: Some(typed.locator.clone()),
        ..qr(&origin)
    }))
    .unwrap();
    assert_eq!(typed_target.handle(), qr_target.handle());
    assert_eq!(typed_target.open_offer(&blob).unwrap(), offer);
    assert_eq!(qr_target.open_offer(&blob).unwrap(), offer);
    assert!(
        Mode2Target::resolve(&PairingInput::TypedCode {
            address: "coord.example:443".into(),
            code: pake::format_typed_code(&typed).unwrap(),
        })
        .is_err()
    );
}

#[test]
fn typed_code_input_is_normalised_and_garbage_never_reaches_a_dial() {
    let (_, canonical) = typed_code();
    let sloppy = canonical.to_lowercase().replace('-', " ");
    assert_eq!(
        PairingInput::typed_code(" https://coord.example ", &sloppy).unwrap(),
        PairingInput::TypedCode {
            address: "https://coord.example".into(),
            code: canonical.clone(),
        }
    );
    for garbage in ["", "ABCDEFGH", "ABCDEFGH-12345", "UUUUUUUU-UUUUUUUUUU"] {
        assert!(
            matches!(
                PairingInput::typed_code("host:1", garbage),
                Err(ClientError::InvalidArgument(_))
            ),
            "{garbage}"
        );
    }
    assert!(PairingInput::typed_code("  ", &canonical).is_err());
}

fn recorded_pending(
    sent: Arc<std::sync::atomic::AtomicUsize>,
    now_ms: fn() -> u64,
) -> (PendingPair, v1::PairingResult) {
    let (origin, signer) = (origin(), signer());
    let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
    let (response, origin_keys) = origin_start(
        &origin,
        &context(&origin),
        &qr_w(&origin),
        &request,
        EXPORTER,
    );
    let started = joiner
        .finish_start(&response, connection(origin.spki, EXPORTER), &signer, NOW)
        .unwrap();
    let result = good_result(&origin, &signer);
    let reply_with = result.clone();
    let send: FinishSender = Box::new(move |request| {
        sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let response = origin_finish(&origin_keys, &request, &reply_with);
        Box::pin(async move { Ok(response) })
    });
    (PendingPair::new(started, signer, send, now_ms), result)
}

#[tokio::test]
async fn pending_pair_shows_context_drop_sends_nothing_and_expiry_is_local() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let sent = Arc::new(AtomicUsize::new(0));
    let (pending, _) = recorded_pending(sent.clone(), || NOW);
    let origin = origin();
    assert_eq!(
        pending.context(),
        PendingContext {
            origin_env_id: ENV.into(),
            origin_ed25519_pub: origin.key.verifying_key().to_bytes(),
            origin_direct_spki: origin.spki,
            audience: "phone".into(),
            scopes: vec!["read".into(), "write".into()],
            expires_at_ms: NOW + 60_000,
        }
    );
    assert_eq!(pending.device_id(), "phone");
    assert_eq!(pending.coord_route(), None);
    drop(pending);
    assert_eq!(sent.load(Ordering::SeqCst), 0, "reject sends no PairFinish");

    let (mut late, _) = recorded_pending(sent.clone(), || NOW + 60_000);
    assert_eq!(
        late.finish().await,
        Err(ClientError::Pairing(PairingFailure::Expired))
    );
    assert_eq!(
        sent.load(Ordering::SeqCst),
        0,
        "an expired offer is refused locally"
    );

    let (mut pending, expected) = recorded_pending(sent.clone(), || NOW + 59_999);
    assert_eq!(pending.finish().await.unwrap(), expected);
    assert_eq!(sent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn finish_retry_resends_byte_identical_sealed_join() {
    let (origin, signer) = (origin(), signer());
    let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(&origin))).unwrap();
    let (response, origin_keys) = origin_start(
        &origin,
        &context(&origin),
        &qr_w(&origin),
        &request,
        EXPORTER,
    );
    let started = joiner
        .finish_start(&response, connection(origin.spki, EXPORTER), &signer, NOW)
        .unwrap();
    let result = good_result(&origin, &signer);
    let sent = Arc::new(parking_lot::Mutex::new(Vec::<Vec<u8>>::new()));
    let log = sent.clone();
    let send: FinishSender = Box::new(move |request| {
        let attempt = {
            let mut log = log.lock();
            log.push(request.join_ciphertext.clone());
            log.len()
        };
        let reply = (attempt > 1).then(|| origin_finish(&origin_keys, &request, &result));
        Box::pin(async move { reply.ok_or_else(|| ClientError::Transport("dropped".into())) })
    });
    let mut pending = PendingPair::new(started, signer, send, || NOW);
    assert!(matches!(
        pending.finish().await,
        Err(ClientError::Transport(_))
    ));
    pending.finish().await.unwrap();
    let sent = sent.lock();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1], "a retry never re-seals");
    assert!(!sent[0].is_empty());
}

/// S4: a Mode 2 reply is acked (session ended `true`) only once its result authenticated; a forged
/// reply leaves the session unacked, a uniform refusal ends it, and dropping the pair abandons it.
#[tokio::test]
async fn mode2_session_ends_only_after_the_result_authenticates() {
    let ends = Arc::new(parking_lot::Mutex::new(Vec::<bool>::new()));
    let end = |ends: &Arc<parking_lot::Mutex<Vec<bool>>>| -> SessionEnd {
        let ends = ends.clone();
        Box::new(move |authenticated| Box::pin(async move { ends.lock().push(authenticated) }))
    };
    let start = |origin: &Origin, signer: &DeviceSigner| {
        let (joiner, request) = Joiner::start(&PairingInput::Qr(qr(origin))).unwrap();
        let (response, keys) =
            origin_start(origin, &context(origin), &qr_w(origin), &request, EXPORTER);
        let started = joiner
            .finish_start(&response, connection(origin.spki, EXPORTER), signer, NOW)
            .unwrap();
        (started, keys)
    };

    let (origin, signer) = (origin(), signer());
    let (started, origin_keys) = start(&origin, &signer);
    let genuine = origin_finish(&origin_keys, &started.0, &good_result(&origin, &signer));
    let mut forged = genuine.clone();
    let last = forged.result_ciphertext.len() - 1;
    forged.result_ciphertext[last] ^= 1;
    let mut replies = vec![genuine, forged];
    let send: FinishSender = Box::new(move |_| {
        let reply = replies.pop().expect("two attempts");
        Box::pin(async move { Ok(reply) })
    });
    let mut pending = PendingPair::new(started, signer.clone(), send, || NOW);
    pending.session_end = Some(end(&ends));
    assert!(
        pending.finish().await.is_err(),
        "a forged result is refused"
    );
    assert!(ends.lock().is_empty(), "and its reply is not acked");
    pending.finish().await.unwrap();
    assert_eq!(*ends.lock(), [true]);
    drop(pending);
    assert_eq!(*ends.lock(), [true], "a finished pair does not abandon");

    ends.lock().clear();
    let (started, _) = start(&origin, &signer);
    let refuse: FinishSender =
        Box::new(|_| Box::pin(async { Err(ClientError::Pairing(PairingFailure::NotFound)) }));
    let mut refused = PendingPair::new(started, signer.clone(), refuse, || NOW);
    refused.session_end = Some(end(&ends));
    assert!(matches!(
        refused.finish().await,
        Err(ClientError::Pairing(PairingFailure::NotFound))
    ));
    assert_eq!(*ends.lock(), [true], "a uniform refusal is final and acked");

    ends.lock().clear();
    let (started, _) = start(&origin, &signer);
    let never: FinishSender = Box::new(|_| Box::pin(async { unreachable!() }));
    let mut dropped = PendingPair::new(started, signer, never, || NOW);
    dropped.session_end = Some(end(&ends));
    drop(dropped);
    tokio::task::yield_now().await;
    assert_eq!(
        *ends.lock(),
        [false],
        "dropping the pair abandons its session"
    );
}

#[test]
fn a_pake_confirmation_mismatch_maps_to_the_wrong_code_class() {
    assert_eq!(
        pake_error(PakeError::ConfirmationMismatch),
        ClientError::Pairing(PairingFailure::WrongCode)
    );
}
