use super::*;

fn remote_spec(id: &str) -> InterestSpec {
    InterestSpec {
        target: v1::Target {
            environment_id: "env-peer".into(),
            ..Default::default()
        },
        ..spec(id)
    }
}

fn challenge(nonce: u8) -> v1::ReadChallenge {
    v1::ReadChallenge {
        nonce: vec![nonce; 32],
        device_id: "phone".into(),
        destination_env_id: "env-peer".into(),
        expires_at: canon::timestamp_from_ms(now_ms() + 120_000).ok(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn proof_verifies(proof: &v1::DeviceReadProof, keys: &DeviceKeys) -> bool {
    let digest = |bytes: &[u8]| <[u8; 32]>::try_from(bytes).unwrap();
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &proof.device_id,
        principal_id: &proof.principal_id,
        destination_env_id: &proof.destination_env_id,
        method: &proof.method,
        request_sha256: &digest(&proof.request_sha256),
        subscription_id: proof.subscription_id.as_deref(),
        interest_scope_digest: &digest(&proof.interest_scope_digest),
        channel_binding_hash: &digest(&proof.channel_binding_hash),
        read_nonce: &proof.read_nonce,
        issued_at_ms: canon::timestamp_ms(proof.issued_at.as_ref().unwrap()).unwrap(),
        expires_at_ms: canon::timestamp_ms(proof.expires_at.as_ref().unwrap()).unwrap(),
    });
    canon::verify(&keys.ed25519_public(), &message, &proof.device_ed25519_sig).is_ok()
}

#[test]
fn remote_resubscribes_need_fresh_proofs_bound_to_the_new_request_and_connection() {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = DeviceSigner::new(keys.clone(), "phone", "owner", ENV);
    let mut table = InterestTable::new(ENV);
    let first_frame = table.subscribe(remote_spec("peer"));
    let mut first = subscribe(&first_frame).clone();
    assert!(signer.remote_destination(&first).is_some());
    signer
        .prove_subscribe(
            &mut first,
            &challenge(1),
            ChannelBinding::TlsExporter([1; 32]),
            now_ms(),
        )
        .unwrap();
    let (dest, gateway) = (
        first.read_proof.clone().unwrap(),
        first.gateway_read_proof.clone().unwrap(),
    );
    assert!(proof_verifies(&dest, &keys) && proof_verifies(&gateway, &keys));
    assert_eq!(dest.request_sha256, subscribe_request_digest(&first));
    assert_eq!(dest.interest_scope_digest, subscribe_scope_digest(&first));
    assert_eq!(
        dest.channel_binding_hash,
        canon::h_cd(DestinationBinding::DestChallenge(&[1; 32]))
    );

    let frames = table.reconnect();
    let mut again = subscribe(&frames[0]).clone();
    assert_eq!(again.generation, first.generation + 1);
    assert!(again.read_proof.is_none() && again.gateway_read_proof.is_none());
    let stale = (dest.clone(), gateway.clone());
    assert_ne!(stale.0.request_sha256, subscribe_request_digest(&again));
    signer
        .prove_subscribe(
            &mut again,
            &challenge(2),
            ChannelBinding::TlsExporter([2; 32]),
            now_ms(),
        )
        .unwrap();
    let (dest2, gateway2) = (again.read_proof.unwrap(), again.gateway_read_proof.unwrap());
    assert!(proof_verifies(&dest2, &keys) && proof_verifies(&gateway2, &keys));
    assert_ne!(gateway2.channel_binding_hash, stale.1.channel_binding_hash);
    assert_ne!(dest2.read_nonce, stale.0.read_nonce);
    assert_eq!(dest2.request_sha256, gateway2.request_sha256);
}

#[test]
fn local_interests_stay_proofless() {
    let signer = DeviceSigner::new(
        Arc::new(DeviceKeys::generate().unwrap()),
        "phone",
        "owner",
        ENV,
    );
    let mut table = InterestTable::new(ENV);
    let frame = table.subscribe(spec("home"));
    let request = subscribe(&frame);
    assert!(signer.remote_destination(request).is_none());
    assert!(request.read_proof.is_none() && request.gateway_read_proof.is_none());
    for frame in table.reconnect() {
        assert!(subscribe(&frame).read_proof.is_none());
    }
}
