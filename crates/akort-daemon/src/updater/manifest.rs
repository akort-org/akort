use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::DaemonError;

/// Embedded Ed25519 release verifying key (base64url, no padding), parsed by `scripts/release/manifest.py`.
pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetArtifact {
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub targets: BTreeMap<String, TargetArtifact>,
    pub changelog: String,
    #[serde(default)]
    pub ed25519_sig: Option<String>,
}

pub fn verify_manifest_json(_raw: &[u8]) -> Result<ReleaseManifest, DaemonError> {
    Err(DaemonError::Unsupported(
        "updater::manifest::verify_manifest_json".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_signing_key_is_unset_and_verification_is_unsupported() {
        assert!(RELEASE_SIGNING_PUBLIC_KEY_B64URL.is_empty());
        assert!(matches!(
            verify_manifest_json(b"{}"),
            Err(DaemonError::Unsupported(_))
        ));
    }
}
