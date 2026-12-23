use akort_mesh::canon::ForwardedCommandFields;

use super::*;

#[test]
fn device_keys_round_trip_and_reject_malformed_bytes() {
    let keys = DeviceKeys::generate().unwrap();
    let restored = DeviceKeys::from_bytes(&keys.to_bytes()[..]).unwrap();
    assert_eq!(restored, keys);
    assert_eq!(restored.noise().private, keys.noise().private);
    assert_ne!(keys, DeviceKeys::generate().unwrap());
    let mut bad = *keys.to_bytes();
    bad[0] = 9;
    assert!(DeviceKeys::from_bytes(&bad).is_err());
    assert!(DeviceKeys::from_bytes(&bad[..64]).is_err());
    assert!(!format!("{keys:?}").contains(&format!("{:?}", keys.signing.as_bytes())));
}

fn fwd_fields(expires_at_ms: u64) -> ForwardedCommandFields<'static> {
    ForwardedCommandFields {
        device_id: "dev-1",
        principal_id: "owner",
        target_env_id: "env-dest",
        method: "/akort.v1.CommandService/StartThread",
        payload: b"payload",
        client_request_id: "req-1",
        owner_epoch: 3,
        dispatch_fence: 4,
        operation_scope: "write",
        expires_at_ms,
    }
}

#[test]
fn forwarded_command_signature_verifies_and_expiry_window_is_enforced() {
    let keys = DeviceKeys::generate().unwrap();
    let now = 1_000_000;
    let env =
        sign_forwarded_fields(&keys, &fwd_fields(now + MAX_SIGNED_TTL_MS), None, now).unwrap();
    let expires_at_ms = canon::timestamp_ms(env.expires_at.as_ref().unwrap()).unwrap();
    let message = canon::forwarded_command(&ForwardedCommandFields {
        device_id: &env.device_id,
        principal_id: &env.principal_id,
        target_env_id: &env.target_env_id,
        method: &env.method,
        payload: &env.command_payload,
        client_request_id: &env.client_request_id,
        owner_epoch: env.owner_epoch,
        dispatch_fence: env.dispatch_fence,
        operation_scope: &env.operation_scope,
        expires_at_ms,
    });
    canon::verify(&keys.ed25519_public(), &message, &env.device_ed25519_sig).unwrap();
    assert_eq!(env.canonical_command_sha256, canon::sha256(b"payload"));
    let other = DeviceKeys::generate().unwrap();
    assert!(canon::verify(&other.ed25519_public(), &message, &env.device_ed25519_sig).is_err());

    for bad in [now, now - 1, now + MAX_SIGNED_TTL_MS + 1] {
        assert!(matches!(
            sign_forwarded_fields(&keys, &fwd_fields(bad), None, now),
            Err(MeshError::ExpiryWindow)
        ));
    }
}

#[test]
fn signers_reject_methods_that_are_not_full_grpc_paths() {
    let keys = DeviceKeys::generate().unwrap();
    let now = 1_000_000;
    let scope = crate::subscribe_scope_digest(&v1::SubscribeRequest {
        collection: "threads".into(),
        ..Default::default()
    });
    let digest = [5u8; 32];
    for bad in [
        "StartThread",
        "ForwardedCommandEnvelope",
        "/akort.v1.CommandService",
        "/akort.v1.CommandService/",
        "/akort.v1./StartThread",
        "/akort.v1.Command Service/StartThread",
        "/akort.v1.CommandService/StartThread/x",
        "/other.v1.CommandService/StartThread",
        "",
    ] {
        let mut fields = fwd_fields(now + 1_000);
        fields.method = bad;
        assert!(
            matches!(
                sign_forwarded_fields(&keys, &fields, None, now),
                Err(MeshError::MethodPath(_))
            ),
            "{bad}"
        );
        let proof = canon::DeviceReadProofFields {
            device_id: "dev-1",
            principal_id: "owner",
            destination_env_id: "env-dest",
            method: bad,
            request_sha256: &digest,
            subscription_id: None,
            interest_scope_digest: &scope,
            channel_binding_hash: &digest,
            read_nonce: &[1u8; 16],
            issued_at_ms: now,
            expires_at_ms: now + 1_000,
        };
        assert!(
            matches!(
                sign_read_proof(&keys, &proof, now),
                Err(MeshError::MethodPath(_))
            ),
            "{bad}"
        );
    }
    let ok = canon::DeviceReadProofFields {
        method: canon::SYNC_EVENTS_METHOD,
        device_id: "dev-1",
        principal_id: "owner",
        destination_env_id: "env-dest",
        request_sha256: &digest,
        subscription_id: None,
        interest_scope_digest: &scope,
        channel_binding_hash: &digest,
        read_nonce: &[1u8; 16],
        issued_at_ms: now,
        expires_at_ms: now + 1_000,
    };
    sign_read_proof(&keys, &ok, now).unwrap();
    let mut fields = fwd_fields(now + 1_000);
    fields.method = "/akort.v1.EnvironmentService/AnswerRequest";
    sign_forwarded_fields(&keys, &fields, None, now).unwrap();
}

#[test]
fn read_proof_signature_verifies_and_expiry_window_is_enforced() {
    let keys = DeviceKeys::generate().unwrap();
    let now = 2_000_000;
    let request = [5u8; 32];
    let scope = crate::subscribe_scope_digest(&v1::SubscribeRequest {
        collection: "threads".into(),
        ..Default::default()
    });
    let binding = ChannelBinding::TlsExporter([9u8; 32]).gateway_hash();
    let fields = |expires_at_ms| canon::DeviceReadProofFields {
        device_id: "dev-1",
        principal_id: "owner",
        destination_env_id: "env-dest",
        method: canon::SYNC_EVENTS_METHOD,
        request_sha256: &request,
        subscription_id: Some("sub-1"),
        interest_scope_digest: &scope,
        channel_binding_hash: &binding,
        read_nonce: &[1u8; 16],
        issued_at_ms: now,
        expires_at_ms,
    };
    let proof = sign_read_proof(&keys, &fields(now + 60_000), now).unwrap();
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &proof.device_id,
        principal_id: &proof.principal_id,
        destination_env_id: &proof.destination_env_id,
        method: &proof.method,
        request_sha256: &proof.request_sha256.as_slice().try_into().unwrap(),
        subscription_id: proof.subscription_id.as_deref(),
        interest_scope_digest: &proof.interest_scope_digest.as_slice().try_into().unwrap(),
        channel_binding_hash: &proof.channel_binding_hash.as_slice().try_into().unwrap(),
        read_nonce: &proof.read_nonce,
        issued_at_ms: canon::timestamp_ms(proof.issued_at.as_ref().unwrap()).unwrap(),
        expires_at_ms: canon::timestamp_ms(proof.expires_at.as_ref().unwrap()).unwrap(),
    });
    canon::verify(&keys.ed25519_public(), &message, &proof.device_ed25519_sig).unwrap();
    for bad in [now, now + MAX_SIGNED_TTL_MS + 1] {
        assert!(matches!(
            sign_read_proof(&keys, &fields(bad), now),
            Err(MeshError::ExpiryWindow)
        ));
    }
}

fn bound_pause(device_id: &str, owner_epoch: u64) -> crate::Command {
    crate::Command::PauseTree(v1::PauseTreeRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: "req-1".into(),
            device_id: device_id.into(),
            target: Some(v1::Target {
                environment_id: "env-dest".into(),
                mission_id: Some("mission-1".into()),
                owner_epoch,
                ..Default::default()
            }),
            ..Default::default()
        }),
    })
}

/// Mirrors the destination's `forward::decode`: digest, decode under the signed method, meta bound to the envelope.
#[test]
fn typed_forward_satisfies_the_destination_decode_and_meta_checks() {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = crate::DeviceSigner::new(keys.clone(), "dev-1", "owner", "env-home");
    let command = bound_pause("dev-1", 3);
    let now = 1_000_000;
    let options = ForwardOptions {
        operation_scope: "write",
        dispatch_fence: 2,
        expires_at_ms: now + 60_000,
    };
    let env = sign_forwarded_command(&signer, &command, options, now).unwrap();

    assert_eq!(
        env.canonical_command_sha256,
        canon::sha256(&env.command_payload)
    );
    assert_eq!(env.method, command.grpc_path());
    let decoded = crate::Command::decode(command.method(), &env.command_payload).unwrap();
    assert_eq!(decoded, command);
    let meta = decoded.meta().unwrap();
    let target = meta.target.as_ref().unwrap();
    assert_eq!(meta.client_request_id, env.client_request_id);
    assert_eq!(meta.device_id, env.device_id);
    assert_eq!(target.environment_id, env.target_env_id);
    assert_eq!(target.owner_epoch, env.owner_epoch);
    assert_eq!(env.meta.as_ref().unwrap().target.as_ref(), Some(target));
    assert_eq!((env.owner_epoch, env.dispatch_fence), (3, 2));
    let message = canon::forwarded_command(&canon::ForwardedCommandFields {
        device_id: &env.device_id,
        principal_id: &env.principal_id,
        target_env_id: &env.target_env_id,
        method: &env.method,
        payload: &env.command_payload,
        client_request_id: &env.client_request_id,
        owner_epoch: env.owner_epoch,
        dispatch_fence: env.dispatch_fence,
        operation_scope: &env.operation_scope,
        expires_at_ms: canon::timestamp_ms(env.expires_at.as_ref().unwrap()).unwrap(),
    });
    canon::verify(&keys.ed25519_public(), &message, &env.device_ed25519_sig).unwrap();

    for refused in [
        bound_pause("another-device", 3),
        crate::Command::PauseTree(v1::PauseTreeRequest::default()),
        crate::Command::SetAccountStatus(v1::SetAccountStatusRequest::default()),
    ] {
        assert!(matches!(
            sign_forwarded_command(&signer, &refused, options, now),
            Err(MeshError::Forward(_))
        ));
    }
}
