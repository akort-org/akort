// SPDX-License-Identifier: AGPL-3.0-only
//! Owner-only `UpdateService` control handlers, durable state persistence in SQLite `meta`,
//! post-commit intent dispatch, candidate-identity background auto-staging, cryptographically
//! verified desktop handoff claims, and daemon activation handoff to `updater::activate`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::error::{DaemonError, Rejection, issue, revision_conflict};
use crate::storage;
use crate::updater::activate::{self, ActivationPlan};
use crate::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, RELEASE_SIGNING_PUBLIC_KEY_B64URL,
    current_target, parse_verifying_key, validate_safe_version, validate_update_url,
    verify_manifest_with,
};
use crate::updater::outcome::{OutcomeKind, UpdateOutcome, refuse_unsaved};

pub const DESKTOP_HANDOFF_FILE: &str = "desktop-handoff.json";
pub const DESKTOP_HANDOFF_LOCK_FILE: &str = ".desktop-handoff.lock";
pub const DESKTOP_HANDOFF_CONSUMED_FILE: &str = ".desktop-handoff.consumed";
pub const DESKTOP_HANDOFF_CLAIM_PREFIX: &str = ".desktop-handoff.claim.";
pub const DESKTOP_HANDOFF_FAILED_FILE: &str = ".desktop-handoff.failed";
const MAX_CONSUMED_HANDOFF_IDS: usize = 64;
pub const DESKTOP_HANDOFF_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_STABLE_MANIFEST_URL: &str =
    "https://github.com/akort-org/akort/releases/latest/download/release-manifest.json";
pub const DEFAULT_BETA_MANIFEST_URL: &str =
    "https://github.com/akort-org/akort/releases/download/beta/release-manifest.json";
pub const DEFAULT_DRAIN_GRACE_SECS: u32 = 60;
pub const MAX_DRAIN_GRACE_SECS: u32 = 3600;

const UPDATER_STATE_META_KEY: &str = "updater.state.v1";
const UPDATE_REF_KIND: &str = "update";
/// How long anybody waits for a cancelled download to stop.
#[doc(hidden)]
pub const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the daemon waits for a desktop to release the handoff lock.
const HANDOFF_LOCK_LIMIT: Duration = Duration::from_secs(5);

/// Verified handoff record written post-commit on desktop-only `ApplyUpdate` and exclusively
/// claimed by the desktop supervisor with zero daemon disruption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopHandoffRecord {
    pub schema_version: u32,
    pub update_id: String,
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub target: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub artifact_path: PathBuf,
    pub requested_at_ms: i64,
    pub daemon_disruption: bool,
    /// Original Ed25519-signed `release-manifest.json` anchoring consumption to the release key.
    pub signed_manifest_json: String,
}

/// Durable committed daemon activation intent (carrying verified artifact identity and owner drain settings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDaemonActivation {
    pub update_id: String,
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub target: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub drain_mode: i32,
    pub grace_secs: u32,
    pub requested_at_ms: i64,
    pub signed_manifest_json: String,
}

/// Verification inputs for authenticating a desktop handoff record against the release key
/// and the installed desktop's version floor.
#[derive(Debug, Clone)]
pub struct DesktopHandoffVerifyOptions<'a> {
    pub public_key_b64url: &'a str,
    pub current_desktop_version: &'a str,
    pub current_schema_version: u32,
    pub target: &'a str,
    pub allow_http_loopback: bool,
}

/// Optional per-`state_dir` runtime overrides for deterministic verification tests.
pub type ActivationHook = Arc<dyn Fn(ActivationPlan) -> Result<(), DaemonError> + Send + Sync>;

#[derive(Clone, Default)]
pub struct UpdaterRuntimeOverrides {
    pub public_key_b64url: Option<String>,
    pub current_version: Option<String>,
    pub current_source_sha: Option<String>,
    pub current_target: Option<String>,
    pub allow_http_loopback: bool,
    pub extra_root_certs_der: Vec<Vec<u8>>,
    pub max_stage_bytes: Option<u64>,
    pub activation_hook: Option<ActivationHook>,
    /// Notified once a concurrent `StageUpdate` has joined the active stage's completion watch.
    pub stage_join_probe: Option<Arc<tokio::sync::Notify>>,
    /// Holds a manual download that has read the state, before it looks for a cancel or the slot.
    pub manual_admitted_gate: Option<Arc<UpdaterGate>>,
    /// Runs in the transaction of a cancel once it has marked its downloads.
    pub cancel_marked_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Holds a manual download that has the slot, before its begin transaction.
    pub slot_taken_gate: Option<Arc<UpdaterGate>>,
    /// Holds a manual download after its begin transaction, before it touches a file.
    pub download_begun_gate: Option<Arc<UpdaterGate>>,
    /// Runs while a status is read, between the saved state and the runtime.
    pub status_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Holds a background download after its end is saved and before its slot is free.
    pub stage_ended_gate: Option<Arc<UpdaterGate>>,
    /// Holds a check, a manual download or an Install after it verified its files and before its transaction.
    pub files_verified_gate: Option<Arc<UpdaterGate>>,
    /// Holds the cleanup of a cancel before it looks whether that cancel was committed.
    pub cancel_cleanup_gate: Option<Arc<UpdaterGate>>,
    /// How many more transactions that end a background download are refused.
    pub failing_stage_ends: Option<Arc<AtomicUsize>>,
}

/// RAII guard that removes installed [`UpdaterRuntimeOverrides`] for `state_dir` on drop.
pub struct UpdaterOverrideGuard {
    key: PathBuf,
}

impl Drop for UpdaterOverrideGuard {
    fn drop(&mut self) {
        let map = registry().lock();
        if let Some(rt) = map.get(&self.key) {
            rt.inner.lock().overrides = None;
        }
    }
}

/// Installs runtime overrides scoped strictly to `state_dir` until the returned guard drops.
pub fn install_runtime_overrides(
    state_dir: &Path,
    overrides: UpdaterRuntimeOverrides,
) -> UpdaterOverrideGuard {
    let key = runtime_key(state_dir);
    let rt = runtime_for_key(&key);
    rt.inner.lock().overrides = Some(overrides);
    UpdaterOverrideGuard { key }
}

/// Waits for everything that follows a commit in `state_dir`, the cleanup of a cancel included.
pub async fn wait_for_post_commit(state_dir: &Path) {
    wait_for_dispatches(state_dir, DispatchStage::Done).await;
}

/// Waits only for the post-commit work that a command must see done; each has a limit of its own.
#[doc(hidden)]
pub async fn wait_for_prior_commands(state_dir: &Path) {
    wait_for_dispatches(state_dir, DispatchStage::HoldsUpNobody).await;
}

async fn wait_for_dispatches(state_dir: &Path, stage: DispatchStage) {
    loop {
        let waiters: Vec<watch::Receiver<DispatchStage>> = {
            let rt = runtime_for(state_dir);
            let guard = rt.inner.lock();
            let dispatches = guard.pending_dispatches.values();
            dispatches
                .filter(|dispatch| *dispatch.borrow() < stage)
                .cloned()
                .collect()
        };
        if waiters.is_empty() {
            return;
        }
        for mut dispatch in waiters {
            let _ = dispatch.wait_for(|reached| *reached >= stage).await;
        }
    }
}

/// Waits until no post-commit dispatch, background download or holder of the download slot is left for `state_dir`.
pub async fn wait_for_active_stage(state_dir: &Path) {
    loop {
        wait_for_post_commit(state_dir).await;
        let waiters: Vec<watch::Receiver<bool>> = {
            let rt = runtime_for(state_dir);
            let guard = rt.inner.lock();
            let live = guard.live_attempts.values().cloned();
            live.chain(guard.active_stage.as_ref().map(|s| s.done_rx.clone()))
                .collect()
        };
        if waiters.is_empty() {
            return;
        }
        for mut done_rx in waiters {
            let _ = done_rx.wait_for(|done| *done).await;
        }
    }
}

#[doc(hidden)]
pub fn read_persisted_state(sql: &Connection) -> Result<PersistedUpdateState, DaemonError> {
    match storage::read_meta(sql, UPDATER_STATE_META_KEY)? {
        Some(raw) => serde_json::from_str(&raw).map_err(DaemonError::from),
        None => Ok(PersistedUpdateState::default()),
    }
}

#[doc(hidden)]
pub fn write_persisted_state(
    sql: &Connection,
    state: &PersistedUpdateState,
) -> Result<(), Rejection> {
    let encoded = serde_json::to_string(state).map_err(|_| issue(IssueCode::GateBlocked))?;
    storage::set_meta(sql, UPDATER_STATE_META_KEY, &encoded)
        .and_then(|()| attempt::drop_ended_attempt(sql, state))
        .map_err(|error| refuse_unsaved("save the updater state", error))
}

#[doc(hidden)]
pub fn read_current_schema_version(sql: &Connection) -> Result<u32, DaemonError> {
    let version = storage::schema_version_conn(sql)?;
    if version < 1 {
        return Err(DaemonError::QuarantineRejected(
            "schema_migrations has no applied schema version".into(),
        ));
    }
    Ok(version)
}

/// Refuses to overwrite or clear a daemon activation that was dispatched or holds the update lock.
fn refuse_if_daemon_activation_in_progress(
    state_dir: &Path,
    state: &PersistedUpdateState,
) -> Result<(), Rejection> {
    let dispatched = state
        .pending_daemon_activation
        .as_ref()
        .is_some_and(|pending| {
            runtime_for(state_dir)
                .inner
                .lock()
                .dispatched_activations
                .contains(&pending.update_id)
        });
    if dispatched || activate::is_activation_locked(state_dir) {
        return Err(issue(IssueCode::GateBlocked));
    }
    Ok(())
}

/// Where a daemon activation ended up; each one clears the pending activation so status never sticks in `Draining`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonActivationOutcome {
    /// The candidate is live: back to `Idle` with no candidate left to apply.
    Completed,
    /// Pre-commit failure restored the predecessor.
    RolledBack,
    Failed,
}

/// Saves how `update_id` ended, in one SQL transaction of the caller; false when another update is active.
pub fn record_daemon_activation_outcome(
    sql: &Connection,
    update_id: &str,
    outcome: DaemonActivationOutcome,
    error: Option<&str>,
) -> Result<bool, DaemonError> {
    let mut state = read_persisted_state(sql)?;
    if state.active_update_id.as_deref() != Some(update_id) {
        return Ok(false);
    }
    let (phase, kind) = match outcome {
        DaemonActivationOutcome::Completed => (v1::UpdatePhase::Idle, OutcomeKind::Installed),
        DaemonActivationOutcome::RolledBack => {
            (v1::UpdatePhase::RolledBack, OutcomeKind::RolledBack)
        }
        DaemonActivationOutcome::Failed => (v1::UpdatePhase::Failed, OutcomeKind::Failed),
    };
    let pending = state.pending_daemon_activation.as_ref();
    let version = pending
        .map(|pending| pending.version.as_str())
        .or(state.staged.as_ref().map(|staged| staged.version.as_str()));
    let now_ms = chrono::Utc::now().timestamp_millis();
    UpdateOutcome::of_update(update_id, kind, version, now_ms).save(sql)?;
    let is_completed = outcome == DaemonActivationOutcome::Completed;
    let version = version.map(str::to_owned).filter(|_| !is_completed);
    if is_completed {
        state.available = None;
        state.staged = None;
    }
    state.claim(phase, version.as_deref(), None, error.map(str::to_owned));
    state.active_update_id = None;
    state.pending_target = None;
    state.pending_daemon_activation = None;
    state.revision += 1;
    let encoded = serde_json::to_string(&state)?;
    storage::set_meta(sql, UPDATER_STATE_META_KEY, &encoded)?;
    attempt::drop_ended_attempt(sql, &state)?;
    Ok(true)
}

/// Whether a scheduled background check should run now: enabled, provisioned, due, and no update in flight.
pub fn should_run_auto_check(
    state_dir: &Path,
    sql: &Connection,
    interval_secs: u64,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    if interval_secs == 0 {
        return Ok(false);
    }
    let overrides = effective_overrides(state_dir);
    let key = overrides
        .public_key_b64url
        .as_deref()
        .unwrap_or(RELEASE_SIGNING_PUBLIC_KEY_B64URL);
    if key.is_empty() || parse_verifying_key(key).is_err() {
        return Ok(false);
    }
    let state = read_persisted_state(sql)?;
    let interval_ms = i64::try_from(interval_secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
    let due = state
        .last_checked_at_ms
        .is_none_or(|last| now_ms.saturating_sub(last) >= interval_ms);
    Ok(due && auto_check_allowed(state_dir, sql, &state)?)
}

/// Whether an Install owns the state and its files, from its commit until its outcome is saved.
#[doc(hidden)]
pub fn is_install_pending(state: &PersistedUpdateState) -> bool {
    let phases = [v1::UpdatePhase::Applying, v1::UpdatePhase::Draining];
    phases.iter().any(|phase| *phase as i32 == state.phase)
        || state.pending_desktop_handoff.is_some()
        || state.pending_daemon_activation.is_some()
}

fn auto_check_allowed(
    state_dir: &Path,
    sql: &Connection,
    state: &PersistedUpdateState,
) -> Result<bool, DaemonError> {
    let owners = Owners::read(sql, state_dir, state)?;
    Ok(state.policy.auto_check && may_touch(&Party::Check, &Subject::State(&owners)).is_ok())
}

/// Marks one in-flight auto-check request so its commit re-checks the policy; unmarked on drop.
#[doc(hidden)]
pub struct AutoCheckMark {
    state_dir: PathBuf,
    request_id: String,
}

impl AutoCheckMark {
    #[doc(hidden)]
    pub fn new(state_dir: &Path, request_id: &str) -> Self {
        runtime_for(state_dir)
            .inner
            .lock()
            .auto_check_requests
            .insert(request_id.to_owned());
        Self {
            state_dir: state_dir.to_path_buf(),
            request_id: request_id.to_owned(),
        }
    }
}

impl Drop for AutoCheckMark {
    fn drop(&mut self) {
        runtime_for(&self.state_dir)
            .inner
            .lock()
            .auto_check_requests
            .remove(&self.request_id);
    }
}

fn is_auto_check_request(state_dir: &Path, meta: Option<&v1::CommandMeta>) -> bool {
    meta.is_some_and(|meta| {
        runtime_for(state_dir)
            .inner
            .lock()
            .auto_check_requests
            .contains(&meta.client_request_id)
    })
}

#[doc(hidden)]
pub fn check_expected_revision(
    meta: Option<&v1::CommandMeta>,
    current: u64,
) -> Result<(), Rejection> {
    let expected = meta.map_or(0, |m| m.expected_revision);
    if expected != 0 && expected != current {
        return Err(revision_conflict(current));
    }
    Ok(())
}

#[doc(hidden)]
pub fn update_ref(env: &str, id: &str, revision: u64) -> v1::Ref {
    v1::Ref {
        kind: UPDATE_REF_KIND.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: env.to_owned(),
    }
}

#[doc(hidden)]
pub fn ms_to_timestamp(ms: i64) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: ms.div_euclid(1_000),
        nanos: (ms.rem_euclid(1_000) * 1_000_000) as i32,
    }
}

#[doc(hidden)]
pub fn current_version_for(overrides: &UpdaterRuntimeOverrides) -> &str {
    overrides
        .current_version
        .as_deref()
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

#[doc(hidden)]
pub fn current_source_sha_for(overrides: &UpdaterRuntimeOverrides) -> &str {
    overrides
        .current_source_sha
        .as_deref()
        .unwrap_or_else(|| option_env!("AKORT_SOURCE_SHA").unwrap_or(""))
}

#[doc(hidden)]
pub fn current_target_for(overrides: &UpdaterRuntimeOverrides) -> Result<String, DaemonError> {
    match &overrides.current_target {
        Some(target) => Ok(target.clone()),
        None => current_target().map(str::to_owned),
    }
}

#[doc(hidden)]
pub fn recheck_candidate_policy(
    candidate: &PersistedCandidate,
    overrides: &UpdaterRuntimeOverrides,
    schema_version: u32,
) -> Result<(), DaemonError> {
    let cand_ver = validate_safe_version(&candidate.version)?;
    let curr_ver = validate_safe_version(current_version_for(overrides))?;
    if cand_ver <= curr_ver {
        return Err(DaemonError::QuarantineRejected(format!(
            "downgrade or non-upgrade rejected: {} <= {}",
            candidate.version,
            current_version_for(overrides)
        )));
    }
    if candidate.min_schema_version < schema_version {
        return Err(DaemonError::QuarantineRejected(format!(
            "candidate min_schema_version {} is below current schema version {schema_version}",
            candidate.min_schema_version
        )));
    }
    let expected_target = current_target_for(overrides)?;
    if candidate.target != expected_target {
        return Err(DaemonError::QuarantineRejected(format!(
            "candidate target {} does not match host target {expected_target}",
            candidate.target
        )));
    }
    validate_update_url(&candidate.url, overrides.allow_http_loopback)?;
    let pubkey = overrides
        .public_key_b64url
        .as_deref()
        .unwrap_or(RELEASE_SIGNING_PUBLIC_KEY_B64URL);
    let verify_opts = ManifestVerifyOptions {
        public_key_b64url: pubkey,
        current_version: current_version_for(overrides),
        current_schema_version: schema_version,
        target: &expected_target,
        allow_http_loopback: overrides.allow_http_loopback,
        allow_same_version: false,
        max_artifact_bytes: overrides.max_stage_bytes.unwrap_or(MAX_ARTIFACT_SIZE_BYTES),
    };
    let verified = verify_manifest_with(candidate.signed_manifest_json.as_bytes(), &verify_opts)?;
    if verified.manifest.version != candidate.version
        || verified.manifest.source_sha != candidate.source_sha
        || verified.manifest.min_schema_version != candidate.min_schema_version
        || verified.target != candidate.target
        || verified.artifact.sha256 != candidate.sha256
        || verified.artifact.size_bytes != candidate.size_bytes
    {
        return Err(DaemonError::QuarantineRejected(
            "persisted update candidate diverges from its signed manifest".into(),
        ));
    }
    Ok(())
}

mod saved_state;
pub(crate) use saved_state::saved_state_defect;
pub use saved_state::{check_saved_state, read_committed_state_from_path};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;

mod attempt;
#[cfg(test)]
mod cancel_tests;
mod claim;
mod commands;
mod gate;
mod handoff;
mod manual;
mod ownership;
mod persisted;
mod runtime;
mod staged_files;
#[cfg(test)]
mod tests;

pub use attempt::{
    LiveAttempt, StageAttempt, StageEnd, begin_stage_attempt, end_stage_attempt, read_stage_attempt,
};
pub use claim::PhaseClaim;
pub use commands::{
    apply_update, cancel_update, check_for_update, set_update_policy, stage_update,
};
pub use gate::UpdaterGate;
#[cfg(any(test, feature = "test-support"))]
use handoff::DesktopHandoffFailure;
#[doc(hidden)]
pub use handoff::acquire_desktop_handoff_lock_for_daemon;
pub use handoff::{
    DesktopHandoffClaim, ReconciledHandoff, acquire_desktop_handoff_lock, claim_desktop_handoff,
    claim_desktop_handoff_with, complete_desktop_handoff_if_installed, handoff_artifacts_present,
    read_desktop_handoff, read_desktop_handoff_with, read_handoff_marker_locked,
    recover_pending_desktop_handoff_locked, remove_handoff_file_locked,
    try_acquire_desktop_handoff_lock,
};
#[cfg(test)]
use handoff::{HandoffClaim, parse_expected_handoff, sweep_handoff_claims_locked};
use handoff::{acquire_desktop_handoff_lock_within, read_consumed_handoff_ids_locked};
pub use manual::ManualDownload;
use ownership::{Owners, Party, Subject, may_touch};
pub use persisted::{
    ActivationClaim, CandidateIdentity, PendingUpdateReceipt, PersistedCandidate, PersistedPolicy,
    PersistedProgress, PersistedUpdateState, activation_still_current,
    settle_pending_update_receipt,
};
use persisted::{
    desktop_handoff_path, pending_update_receipt, settle_dropped_desktop_receipt,
    verify_desktop_handoff_record_sync,
};
pub use runtime::{
    ActiveStageGuard, ActiveStageHandle, AdmittedUpdateOp, AdmittedUpdateOpKind, CancelledDownload,
    CommitProof, DispatchStage, DownloadBy, PendingDispatchGuard, PostCommitArm, PostCommitJob,
    RuntimeInner, SlotTaken, UpdaterRuntime, cancel_active_stage, clear_error_overlay,
    effective_overrides, publish_desktop_handoff, record_handoff_publish_error,
    record_runtime_error, runtime_for, stage_policy_for, try_begin_stage, wait_for_shutdown,
};
use runtime::{registry, runtime_for_key, runtime_key};
pub use staged_files::{
    begin_manual_stage, remove_unreferenced_versions, settle_stage_at_boot, staged_files_are,
};
