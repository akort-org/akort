//! Persisted updater state records, receipts, activation claims, and handoff verification.

use std::path::{Path, PathBuf};

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use serde::{Deserialize, Serialize};

use super::{
    DEFAULT_DRAIN_GRACE_SECS, DESKTOP_HANDOFF_FILE, DESKTOP_HANDOFF_SCHEMA_VERSION,
    DesktopHandoffRecord, DesktopHandoffVerifyOptions, PendingDaemonActivation, PhaseClaim,
    runtime_for,
};
use crate::error::DaemonError;
use crate::storage::Tx;
use crate::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, ReleaseManifest, TargetArtifact,
    VerifiedManifest, verify_manifest_with,
};
use crate::updater::stage::{StagedUpdate, UPDATES_DIR_NAME, verify_staged_update_sync};

/// The `ApplyUpdate` receipt a desktop apply settles once the supervisor reports its outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc(hidden)]
pub struct PendingUpdateReceipt {
    actor: String,
    device_id: String,
    client_request_id: String,
    target_bytes: Vec<u8>,
}

pub(super) fn pending_update_receipt(
    tx: &Tx,
    meta: Option<&v1::CommandMeta>,
) -> PendingUpdateReceipt {
    PendingUpdateReceipt {
        actor: tx.actor.to_owned(),
        device_id: (!tx.device.is_empty())
            .then(|| tx.device.to_owned())
            .or_else(|| meta.map(|m| m.device_id.clone()))
            .unwrap_or_default(),
        client_request_id: tx
            .request_id
            .map(str::to_owned)
            .or_else(|| meta.map(|m| m.client_request_id.clone()))
            .unwrap_or_default(),
        target_bytes: meta
            .and_then(|m| m.target.as_ref())
            .map(prost::Message::encode_to_vec)
            .unwrap_or_default(),
    }
}

#[doc(hidden)]
pub fn settle_pending_update_receipt(
    tx: &mut Tx,
    pending: PendingUpdateReceipt,
    revision: u64,
    outcome: Result<v1::Ref, IssueCode>,
) {
    let target = (!pending.target_bytes.is_empty())
        .then(|| <v1::Target as prost::Message>::decode(pending.target_bytes.as_slice()).ok())
        .flatten()
        .unwrap_or_else(|| v1::Target {
            environment_id: tx.env.to_owned(),
            ..Default::default()
        });
    let (phase, result, issue) = match outcome {
        Ok(result) => (v1::ReceiptPhase::Completed, Some(result), None),
        Err(code) => (
            v1::ReceiptPhase::Failed,
            None,
            Some(v1::Issue {
                code: Some(code as i32),
                ..Default::default()
            }),
        ),
    };
    tx.settle_receipt(
        pending.actor,
        pending.device_id,
        v1::Receipt {
            client_request_id: pending.client_request_id,
            target: Some(target),
            phase: Some(phase as i32),
            revision,
            result,
            issue,
            ..Default::default()
        },
    );
}

/// Fails the desktop apply receipt once its handoff is dropped; a receipt lives exactly as long as its handoff.
pub(super) fn settle_dropped_desktop_receipt(tx: &mut Tx, state: &mut PersistedUpdateState) {
    if state.pending_desktop_handoff.is_none()
        && let Some(receipt) = state.pending_desktop_receipt.take()
    {
        settle_pending_update_receipt(tx, receipt, state.revision, Err(IssueCode::GateBlocked));
    }
}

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

pub(super) fn verify_desktop_handoff_record_sync(
    state_dir: &Path,
    record: &DesktopHandoffRecord,
    options: &DesktopHandoffVerifyOptions<'_>,
) -> Result<(), DaemonError> {
    if record.schema_version != DESKTOP_HANDOFF_SCHEMA_VERSION || record.daemon_disruption {
        return Err(DaemonError::QuarantineRejected(
            "invalid desktop handoff record schema or disruption flag".into(),
        ));
    }
    let manifest_opts = ManifestVerifyOptions {
        public_key_b64url: options.public_key_b64url,
        current_version: options.current_desktop_version,
        current_schema_version: options.current_schema_version,
        target: options.target,
        allow_http_loopback: options.allow_http_loopback,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    let verified = verify_manifest_with(record.signed_manifest_json.as_bytes(), &manifest_opts)?;
    if record.version != verified.manifest.version
        || record.source_sha != verified.manifest.source_sha
        || record.min_schema_version != verified.manifest.min_schema_version
        || record.target != verified.target
        || record.sha256 != verified.artifact.sha256
        || record.size_bytes != verified.artifact.size_bytes
    {
        return Err(DaemonError::QuarantineRejected(
            "desktop handoff record fields diverge from signed release manifest".into(),
        ));
    }
    // Verify the artifact on disk strictly against the signed manifest's digest and size.
    let staged = verify_staged_update_sync(
        state_dir,
        &verified.manifest.version,
        &verified.artifact.sha256,
        verified.artifact.size_bytes,
    )?;
    if staged.source_sha != verified.manifest.source_sha
        || staged.target != verified.target
        || staged.min_schema_version != verified.manifest.min_schema_version
        || staged.artifact_path != record.artifact_path
    {
        return Err(DaemonError::QuarantineRejected(
            "desktop handoff record does not match verified staged artifact".into(),
        ));
    }
    Ok(())
}

pub(super) fn desktop_handoff_path(state_dir: &Path) -> PathBuf {
    state_dir.join(UPDATES_DIR_NAME).join(DESKTOP_HANDOFF_FILE)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[doc(hidden)]
pub struct CandidateIdentity {
    #[doc(hidden)]
    pub version: String,
    source_sha: String,
    min_schema_version: u32,
    target: String,
    sha256: String,
    pub(super) size_bytes: u64,
}

impl From<&StagedUpdate> for CandidateIdentity {
    fn from(staged: &StagedUpdate) -> Self {
        Self {
            version: staged.version.clone(),
            source_sha: staged.source_sha.clone(),
            min_schema_version: staged.min_schema_version,
            target: staged.target.clone(),
            sha256: staged.sha256.clone(),
            size_bytes: staged.size_bytes,
        }
    }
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
    pub pending_desktop_handoff: Option<DesktopHandoffRecord>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_daemon_activation: Option<PendingDaemonActivation>,
    #[doc(hidden)]
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_desktop_receipt: Option<PendingUpdateReceipt>,
    /// `None` only in a state saved before phases named their version; a start replaces it unless an Install is active.
    #[doc(hidden)]
    #[serde(default)]
    pub claim: Option<PhaseClaim>,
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
            pending_desktop_handoff: None,
            pending_daemon_activation: None,
            pending_desktop_receipt: None,
            claim: Some(PhaseClaim::default()),
        }
    }
}
