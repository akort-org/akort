use akort_mesh::{canon, pake};

use super::*;
use crate::identity::{ChannelBinding, DeviceKeys};
use crate::mesh::fake_coord::{FakeCoord, PairingHandler};
use crate::test_support::pairing_origin::*;

fn offer_for(fake: &FakeCoord) -> v1::RendezvousOffer {
    v1::RendezvousOffer {
        version: 1,
        origin_node_pub: fake.origin_node_pub.to_vec(),
        origin_env_id: ENV.into(),
        offer_id: "offer-1".into(),
        expires_at_ms: NOW + 60_000,
    }
}

/// The origin's side of one Mode 2 pairing session, bound to that session's `path_binding`.
fn mode2_origin(origin: Origin, w: pake::PasswordScalar, signer: DeviceSigner) -> PairingHandler {
    let mut keys = None;
    Box::new(
        move |ctx, frame| match mode2::decode_pairing_frame(frame).unwrap() {
            PairingFrame::StartRequest(body) => {
                let request = v1::PairStartRequest::decode(body).unwrap();
                let binding = canon::pair_path_binding_mode2(
                    &ctx.session_id,
                    &ctx.joiner_node,
                    &ctx.origin_node,
                );
                let (response, k) = origin_start(&origin, &context(&origin), &w, &request, binding);
                keys = Some(k);
                mode2::encode_pairing_frame(&PairingFrame::StartResponse(&response.encode_to_vec()))
            }
            PairingFrame::FinishRequest(body) => {
                let request = v1::PairFinishRequest::decode(body).unwrap();
                let result = good_result(&origin, &signer);
                let response = origin_finish(keys.as_ref().unwrap(), &request, &result);
                mode2::encode_pairing_frame(&PairingFrame::FinishResponse(
                    &response.encode_to_vec(),
                ))
            }
            other => panic!("joiner sent {other:?}"),
        },
    )
}

fn real_noise_origin() -> (Origin, [u8; 32]) {
    let noise = akort_mesh::noise::StaticKeypair::generate().unwrap();
    (
        Origin {
            noise: noise.public,
            ..origin()
        },
        *noise.private,
    )
}

#[tokio::test]
async fn mode2_typed_pairing_then_steady_state_dial_uses_fresh_unlinked_node_keys() {
    let (origin, noise_private) = real_noise_origin();
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = DeviceSigner::new(keys.clone(), "phone", "owner", ENV);
    let (typed, code) = typed_code();
    let w = pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator)).unwrap();
    let origin_noise = origin.noise;
    let fake = FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
    fake.put_rendezvous(
        &canon::rendezvous_handle(&typed.locator),
        seal_offer(&typed.locator, &offer_for(&fake)),
    );
    let input = PairingInput::TypedCode {
        address: format!("{}/", fake.url),
        code,
    };
    let paired = pair_mode2(&input, &signer, Some(fake.tls.clone()), || NOW)
        .await
        .unwrap();
    assert_eq!(paired.result.bearer.as_deref(), Some("bearer"));
    assert_eq!(paired.origin_node_pub, fake.origin_node_pub);
    assert_eq!(paired.tunnel_url, mode2::tunnel_url(&fake.url).unwrap());

    let crate::BackendMode::Coord {
        tunnel_url,
        peer: Some(peer),
        ..
    } = paired.backend(signer.clone()).unwrap()
    else {
        panic!("expected a paired Coord backend");
    };
    assert_eq!(peer.origin_noise_pub, origin_noise);
    assert!(
        paired
            .backend(DeviceSigner::new(
                Arc::new(DeviceKeys::generate().unwrap()),
                "phone",
                "owner",
                ENV,
            ))
            .is_err()
    );
    let (_stream, binding) = crate::mesh::coord_dial(&tunnel_url, &peer, Some(fake.tls.clone()))
        .await
        .unwrap();
    let (ik_session, session) = fake.next_ik().await;
    assert_eq!(binding, ChannelBinding::Noise(session.handshake_hash.0));

    let seen = fake.seen.lock();
    assert_eq!(seen.pairing_frames, 2);
    let [
        (pair_session, pair_node, pair_mode),
        (ik_sid, ik_node, ik_mode),
    ] = &seen.sessions[..]
    else {
        panic!(
            "expected one pairing and one IK session: {:?}",
            seen.sessions
        );
    };
    assert_eq!(*pair_mode, mode2::FirstFrame::Pairing);
    assert_eq!(*ik_mode, mode2::FirstFrame::Ik);
    assert_eq!(ik_sid, &ik_session);
    assert_ne!(pair_session, ik_sid);
    assert_ne!(pair_node, ik_node);
    let identity_node = akort_mesh::tunnel::node_id_from_pub(&keys.ed25519_public());
    assert!(!seen.hellos.contains(&identity_node));
}

#[tokio::test]
async fn mode2_qr_pairing_runs_over_the_relay() {
    let (origin, noise_private) = real_noise_origin();
    let signer = signer();
    let locator = typed_code().0.locator;
    let w = qr_w(&origin);
    let base_qr = qr(&origin);
    let fake = FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
    fake.put_rendezvous(
        &canon::rendezvous_handle(&locator),
        seal_offer(&locator, &offer_for(&fake)),
    );
    let input = PairingInput::Qr(v1::PairingQr {
        coordination_url: Some(fake.url.clone()),
        origin_node_pub: Some(fake.origin_node_pub.to_vec()),
        locator: Some(locator),
        ..base_qr
    });
    let paired = pair_mode2(&input, &signer, Some(fake.tls.clone()), || NOW)
        .await
        .unwrap();
    assert_eq!(paired.result.host_pins.unwrap().env_id, ENV);
    assert_eq!(fake.seen.lock().pairing_frames, 2);
}

#[tokio::test]
async fn mode2_substituted_origin_node_gets_one_guess_and_fails_cb() {
    let (origin, noise_private) = real_noise_origin();
    let signer = signer();
    let (typed, code) = typed_code();
    let guess = pake::password_scalar(
        &[0, 1, 2, 3, 4, 5, 6],
        &pake::pake_salt_typed(&typed.locator),
    )
    .unwrap();
    let fake = FakeCoord::start(noise_private, mode2_origin(origin, guess, signer.clone())).await;
    fake.put_rendezvous(
        &canon::rendezvous_handle(&typed.locator),
        seal_offer(&typed.locator, &offer_for(&fake)),
    );
    let input = PairingInput::TypedCode {
        address: fake.url.clone(),
        code,
    };
    let outcome = pair_mode2(&input, &signer, Some(fake.tls.clone()), || NOW).await;
    assert!(
        matches!(
            outcome,
            Err(ClientError::Pairing(PairingFailure::WrongCode))
        ),
        "{outcome:?}"
    );
    assert_eq!(
        fake.seen.lock().pairing_frames,
        1,
        "no PairFinish after a failed cB"
    );
}

#[tokio::test]
async fn mode2_wrong_locator_and_origin_not_found_are_not_found() {
    let (_, noise_private) = real_noise_origin();
    let signer = signer();
    let (stored, _) = typed_code();
    let (_, other_code) = typed_code();
    let fake = FakeCoord::start(
        noise_private,
        Box::new(|_, _| mode2::encode_pairing_frame(&PairingFrame::Error(ErrorCode::NotFound))),
    )
    .await;
    let blob = seal_offer(&stored.locator, &offer_for(&fake));
    fake.put_rendezvous(&canon::rendezvous_handle(&stored.locator), blob);
    let wrong = PairingInput::TypedCode {
        address: fake.url.clone(),
        code: other_code,
    };
    assert!(matches!(
        pair_mode2(&wrong, &signer, Some(fake.tls.clone()), || NOW).await,
        Err(ClientError::Pairing(PairingFailure::NotFound))
    ));
    assert!(
        fake.seen.lock().hellos.is_empty(),
        "a miss never opens a tunnel"
    );

    let stored_code = pake::format_typed_code(&stored).unwrap();
    let right = PairingInput::TypedCode {
        address: fake.url.clone(),
        code: stored_code.clone(),
    };
    assert!(matches!(
        pair_mode2(&right, &signer, Some(fake.tls.clone()), || NOW).await,
        Err(ClientError::Pairing(PairingFailure::NotFound))
    ));
    assert!(
        matches!(
            pair_mode2(&right, &signer, Some(fake.tls.clone()), || NOW).await,
            Err(ClientError::Pairing(PairingFailure::NotFound))
        ),
        "the blob is taken once"
    );
}

#[test]
fn mesh_pins_from_pairing_verify_the_signed_host_pins() {
    let (origin, signer) = (origin(), signer());
    let result = good_result(&origin, &signer);
    let pins = crate::mesh::MeshPins::from_pairing(&result).unwrap();
    assert_eq!(pins.env_id, ENV);
    assert_eq!(
        pins.origin_ed25519_pub,
        origin.key.verifying_key().to_bytes()
    );
    assert_eq!(pins.rotation_policy().unwrap().rotation_seq(), Some(1));

    let mut tampered = result.clone();
    tampered.host_pins.as_mut().unwrap().origin_direct_spki = vec![1; 32];
    assert!(crate::mesh::MeshPins::from_pairing(&tampered).is_err());
    let pinless = v1::PairingResult {
        host_pins: None,
        ..result
    };
    assert!(crate::mesh::MeshPins::from_pairing(&pinless).is_err());
}

#[test]
fn pairing_failures_map_to_typed_classes() {
    use tonic::{Code, Status};
    for (code, want) in [
        (Code::NotFound, PairingFailure::NotFound),
        (Code::PermissionDenied, PairingFailure::WrongCode),
        (Code::ResourceExhausted, PairingFailure::LockedOut),
        (Code::InvalidArgument, PairingFailure::Invalid),
        (Code::FailedPrecondition, PairingFailure::Invalid),
    ] {
        assert_eq!(
            pairing_status(Status::new(code, "x")),
            ClientError::Pairing(want)
        );
    }
    assert_eq!(
        pairing_status(Status::failed_precondition(
            "channel_binding_required: pairing requires a TLS or Mode 2 channel binding"
        )),
        ClientError::Pairing(PairingFailure::Invalid),
        "the daemon refuses PAKE on an unbound transport"
    );
    assert!(matches!(
        pairing_status(Status::unavailable("down")),
        ClientError::Transport(_)
    ));
    for (code, want) in [
        (ErrorCode::NotFound, PairingFailure::NotFound),
        (ErrorCode::LockedOut, PairingFailure::LockedOut),
        (ErrorCode::Expired, PairingFailure::Expired),
        (ErrorCode::Invalid, PairingFailure::Invalid),
    ] {
        assert_eq!(refused(code), ClientError::Pairing(want));
    }
}

#[tokio::test]
async fn mode2_start_then_finish_equals_one_shot_and_dropping_sends_no_pair_finish() {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = DeviceSigner::new(keys, "phone", "owner", ENV);
    let origin_noise = akort_mesh::noise::StaticKeypair::generate().unwrap();
    let mut results = Vec::new();
    for split in [false, true] {
        let origin = Origin {
            noise: origin_noise.public,
            ..origin()
        };
        let noise_private = *origin_noise.private;
        let (typed, code) = typed_code();
        let w =
            pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator)).unwrap();
        let fake = FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
        fake.put_rendezvous(
            &canon::rendezvous_handle(&typed.locator),
            seal_offer(&typed.locator, &offer_for(&fake)),
        );
        let input = PairingInput::TypedCode {
            address: fake.url.clone(),
            code,
        };
        let tls = Some(fake.tls.clone());
        let result = if split {
            let mut pending = pair_mode2_start(&input, &signer, tls, || NOW)
                .await
                .unwrap();
            assert_eq!(pending.context().origin_env_id, ENV);
            let tunnel_url = mode2::tunnel_url(&fake.url).unwrap();
            assert_eq!(
                pending.coord_route(),
                Some((tunnel_url.as_str(), fake.origin_node_pub))
            );
            assert_eq!(fake.seen.lock().pairing_frames, 1);
            pending.finish().await.unwrap()
        } else {
            pair_mode2(&input, &signer, tls, || NOW)
                .await
                .unwrap()
                .result
        };
        assert_eq!(fake.seen.lock().pairing_frames, 2);
        results.push(result);
    }
    assert_eq!(results[0], results[1]);

    let (origin, noise_private) = real_noise_origin();
    let (typed, code) = typed_code();
    let w = pake::password_scalar(&typed.secret, &pake::pake_salt_typed(&typed.locator)).unwrap();
    let fake = FakeCoord::start(noise_private, mode2_origin(origin, w, signer.clone())).await;
    fake.put_rendezvous(
        &canon::rendezvous_handle(&typed.locator),
        seal_offer(&typed.locator, &offer_for(&fake)),
    );
    let input = PairingInput::TypedCode {
        address: fake.url.clone(),
        code,
    };
    let pending = pair_mode2_start(&input, &signer, Some(fake.tls.clone()), || NOW)
        .await
        .unwrap();
    drop(pending);
    assert_eq!(
        fake.seen.lock().pairing_frames,
        1,
        "reject sends no PairFinish"
    );
}

#[test]
fn origin_close_frames_map_to_typed_refusals() {
    for (reason, failure) in [
        (mode2::CloseReason::NotFound, PairingFailure::NotFound),
        (mode2::CloseReason::LockedOut, PairingFailure::LockedOut),
        (mode2::CloseReason::Expired, PairingFailure::Expired),
        (mode2::CloseReason::Invalid, PairingFailure::Invalid),
        (mode2::CloseReason::Revoked, PairingFailure::Invalid),
    ] {
        assert_eq!(
            origin_reply(&mode2::encode_close(reason)),
            Err(ClientError::Pairing(failure))
        );
    }
}
