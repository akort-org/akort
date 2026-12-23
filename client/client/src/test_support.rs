//! What the tests of every SDK layer share; never part of the public API.

use akort_mesh::canon;

use crate::identity::{self, DeviceKeys, MeshError};
use crate::v1;

pub mod pairing_origin;

/// Re-derives a proof's canonical message from its own fields and verifies the device signature.
pub fn verify_proof(proof: &v1::DeviceReadProof, keys: &DeviceKeys) -> bool {
    let digest = |bytes: &[u8]| <[u8; 32]>::try_from(bytes).unwrap();
    let (request, scope, binding) = (
        digest(&proof.request_sha256),
        digest(&proof.interest_scope_digest),
        digest(&proof.channel_binding_hash),
    );
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &proof.device_id,
        principal_id: &proof.principal_id,
        destination_env_id: &proof.destination_env_id,
        method: &proof.method,
        request_sha256: &request,
        subscription_id: proof.subscription_id.as_deref(),
        interest_scope_digest: &scope,
        channel_binding_hash: &binding,
        read_nonce: &proof.read_nonce,
        issued_at_ms: canon::timestamp_ms(proof.issued_at.as_ref().unwrap()).unwrap(),
        expires_at_ms: canon::timestamp_ms(proof.expires_at.as_ref().unwrap()).unwrap(),
    });
    canon::verify(&keys.ed25519_public(), &message, &proof.device_ed25519_sig).is_ok()
}

/// Signs a forward from raw fields, which production code can only do from a bound command.
pub fn sign_forwarded_fields(
    device: &DeviceKeys,
    fields: &canon::ForwardedCommandFields<'_>,
    meta: Option<v1::CommandMeta>,
    now_ms: u64,
) -> Result<v1::ForwardedCommandEnvelope, MeshError> {
    identity::sign_forwarded_fields(device, fields, meta, now_ms)
}
