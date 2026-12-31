//! Persisted updater state records and activation claims.

use std::path::{Path, PathBuf};

use akort_proto::v1;
use serde::{Deserialize, Serialize};

use super::{DEFAULT_DRAIN_GRACE_SECS, PendingDaemonActivation, runtime_for};
use crate::updater::manifest::{ReleaseManifest, TargetArtifact, VerifiedManifest};

/// Reserves an update_id in `dispatched_activations` so it is dispatched once; released on drop unless kept.
#[doc(hidden)]
pub struct ActivationClaim {
    state_dir: PathBuf,
    update_id: Option<String>,
}

impl ActivationClaim {
    #[doc(hidden)]
    pub fn reserve(state_dir: &Path, update_id: &str) -> Option<Self> {
        let rt = runtime_for(state_dir);
        let fresh = rt
            .inner
            .lock()
            .dispatched_activations
            .insert(update_id.to_owned());
        fresh.then(|| Self {
            state_dir: state_dir.to_path_buf(),
            update_id: Some(update_id.to_owned()),
        })
    }

    #[doc(hidden)]
    pub fn keep(mut self) {
        self.update_id = None;
    }
}

impl Drop for ActivationClaim {
    fn drop(&mut self) {
        if let Some(update_id) = self.update_id.take() {
            runtime_for(&self.state_dir)
                .inner
                .lock()
                .dispatched_activations
                .remove(&update_id);
        }
    }
}

/// Whether the committed intent a dispatcher claimed survived any concurrent `CancelUpdate`.
#[doc(hidden)]
pub fn activation_still_current(
    state: &PersistedUpdateState,
    update_id: &str,
    cancel_epoch: u64,
) -> bool {
    state.cancel_epoch == cancel_epoch
        && state.active_update_id.as_deref() == Some(update_id)
        && state
            .pending_daemon_activation
            .as_ref()
            .is_some_and(|pending| pending.update_id == update_id)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[doc(hidden)]
pub struct CandidateIdentity {
    pub(super) version: String,
    source_sha: String,
    min_schema_version: u32,
    target: String,
    sha256: String,
    pub(super) size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc(hidden)]
pub struct PersistedPolicy {
    #[doc(hidden)]
    pub auto_check: bool,
    #[doc(hidden)]
    pub auto_stage: bool,
    #[doc(hidden)]
    pub channel: i32,
    #[doc(hidden)]
    pub drain_grace_secs: u32,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub manifest_url: Option<String>,
}

impl Default for PersistedPolicy {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_stage: true,
            channel: v1::UpdateChannel::Stable as i32,
            drain_grace_secs: DEFAULT_DRAIN_GRACE_SECS,
            manifest_url: None,
        }
    }
}

impl PersistedPolicy {
    #[doc(hidden)]
    pub fn to_proto(&self) -> v1::UpdatePolicy {
        v1::UpdatePolicy {
            auto_check: self.auto_check,
            auto_stage: self.auto_stage,
            channel: Some(self.channel),
            drain_grace_secs: self.drain_grace_secs,
            manifest_url: self.manifest_url.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct PersistedCandidate {
    #[doc(hidden)]
    pub version: String,
    #[doc(hidden)]
    pub source_sha: String,
    #[doc(hidden)]
    pub min_schema_version: u32,
    #[doc(hidden)]
    pub target: String,
    #[doc(hidden)]
    pub sha256: String,
    #[doc(hidden)]
    pub size_bytes: u64,
    pub(super) changelog: String,
    pub(super) url: String,
    pub(super) signed_manifest_json: String,
}

impl PersistedCandidate {
    #[doc(hidden)]
    pub fn from_verified(verified: &VerifiedManifest, signed_manifest_json: String) -> Self {
        Self {
            version: verified.manifest.version.clone(),
            source_sha: verified.manifest.source_sha.clone(),
            min_schema_version: verified.manifest.min_schema_version,
            target: verified.target.clone(),
            sha256: verified.artifact.sha256.clone(),
            size_bytes: verified.artifact.size_bytes,
            changelog: verified.manifest.changelog.clone(),
            url: verified.artifact.url.clone(),
            signed_manifest_json,
        }
    }

    #[doc(hidden)]
    pub fn identity(&self) -> CandidateIdentity {
        CandidateIdentity {
            version: self.version.clone(),
            source_sha: self.source_sha.clone(),
            min_schema_version: self.min_schema_version,
            target: self.target.clone(),
            sha256: self.sha256.clone(),
            size_bytes: self.size_bytes,
        }
    }

    #[doc(hidden)]
    pub fn to_verified(&self) -> VerifiedManifest {
        let mut targets = std::collections::BTreeMap::new();
        let artifact = TargetArtifact {
            url: self.url.clone(),
            sha256: self.sha256.clone(),
            size_bytes: self.size_bytes,
        };
        targets.insert(self.target.clone(), artifact.clone());
        VerifiedManifest {
            manifest: ReleaseManifest {
                version: self.version.clone(),
                source_sha: self.source_sha.clone(),
                min_schema_version: self.min_schema_version,
                targets,
                changelog: self.changelog.clone(),
                ed25519_sig: None,
            },
            target: self.target.clone(),
            artifact,
            is_newer: true,
        }
    }

    #[doc(hidden)]
    pub fn to_proto(&self) -> v1::UpdateCandidate {
        v1::UpdateCandidate {
            version: self.version.clone(),
            source_sha: self.source_sha.clone(),
            min_schema_version: self.min_schema_version,
            target: self.target.clone(),
            sha256: self.sha256.clone(),
            size_bytes: self.size_bytes,
            changelog: self.changelog.clone(),
            url: self.url.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[doc(hidden)]
pub struct PersistedProgress {
    #[doc(hidden)]
    pub downloaded_bytes: u64,
    #[doc(hidden)]
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc(hidden)]
pub struct PersistedUpdateState {
    #[doc(hidden)]
    pub revision: u64,
    #[doc(hidden)]
    pub cancel_epoch: u64,
    #[doc(hidden)]
    pub policy: PersistedPolicy,
    #[doc(hidden)]
    pub phase: i32,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub available: Option<PersistedCandidate>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub staged: Option<PersistedCandidate>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub progress: Option<PersistedProgress>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_error: Option<String>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_checked_at_ms: Option<i64>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub active_update_id: Option<String>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_target: Option<i32>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_daemon_activation: Option<PendingDaemonActivation>,
}

impl Default for PersistedUpdateState {
    fn default() -> Self {
        Self {
            revision: 0,
            cancel_epoch: 0,
            policy: PersistedPolicy::default(),
            phase: v1::UpdatePhase::Idle as i32,
            available: None,
            staged: None,
            progress: None,
            last_error: None,
            last_checked_at_ms: None,
            active_update_id: None,
            pending_target: None,
            pending_daemon_activation: None,
        }
    }
}
