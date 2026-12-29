//! A fixed leaf pin and a fixed peer pin, for every crate that tests a mesh connection.

use akort_mesh::tls::SpkiPolicy;

use super::MeshRuntime;
use crate::mesh::{MeshEffect, PeerPin};

#[derive(Debug)]
pub struct FixedSpki(pub [u8; 32]);

impl SpkiPolicy for FixedSpki {
    fn accepts(&self, spki_sha256: &[u8; 32], _now_ms: u64) -> bool {
        *spki_sha256 == self.0
    }
}

pub fn pin(runtime: &MeshRuntime, env_id: &str, noise_static: [u8; 32]) {
    runtime.apply_for_test(MeshEffect::Pin(PeerPin {
        env_id: env_id.into(),
        ed25519_pub: [1; 32],
        noise_x25519_pub: noise_static,
        sealing_x25519_pub: [3; 32],
        revoked: false,
    }));
}
