use super::{DeviceGrant, Scope, ScopeSet};

#[doc(hidden)]
pub fn grant() -> DeviceGrant {
    DeviceGrant {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        ed25519_pub: [1; 32],
        x25519_pub: [2; 32],
        scopes: ScopeSet::of(&[Scope::Read, Scope::Write]),
        revoked: false,
    }
}
