// SPDX-License-Identifier: AGPL-3.0-only
//! Owner-only `UpdateService` control handlers, durable state persistence in SQLite `meta`,
//! post-commit intent dispatch, candidate-identity background auto-staging, cryptographically
//! verified desktop handoff claims, and daemon activation handoff to `updater::activate`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::event_scope::UPDATE_STATUS_KIND;
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use akort_proto::v1::event::Change;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::error::{DaemonError, Rejection, issue, revision_conflict};
use crate::storage::{self, Tx};
use crate::updater::activate::{self, ActivationPlan};
use crate::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, RELEASE_SIGNING_PUBLIC_KEY_B64URL,
    current_target, parse_verifying_key, validate_safe_version, validate_update_url,
    verify_manifest_with,
};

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
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Waits for all committed post-commit dispatches (handoff publish, cancel cleanup, background arm)
/// for `state_dir` to finish.
pub async fn wait_for_post_commit(state_dir: &Path) {
    loop {
        let waiters: Vec<watch::Receiver<bool>> = {
            let rt = runtime_for(state_dir);
            let guard = rt.inner.lock();
            let pending = guard.pending_dispatches.values();
            pending.map(|(_, done_rx)| done_rx.clone()).collect()
        };
        if waiters.is_empty() {
            return;
        }
        for mut rx in waiters {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Waits for any post-commit dispatch and any active staging task for `state_dir` to finish.
pub async fn wait_for_active_stage(state_dir: &Path) {
    wait_for_post_commit(state_dir).await;
    let done_rx = {
        let rt = runtime_for(state_dir);
        let guard = rt.inner.lock();
        guard.active_stage.as_ref().map(|s| s.done_rx.clone())
    };
    if let Some(mut rx) = done_rx {
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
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
        .map_err(|_| issue(IssueCode::GateBlocked))
}

/// [`write_persisted_state`] for a host transaction, which signals the change to clients.
#[doc(hidden)]
pub fn store_update_state(tx: &mut Tx, state: &PersistedUpdateState) -> Result<(), Rejection> {
    write_persisted_state(tx.sql, state)?;
    signal_update_status(tx);
    Ok(())
}

/// Tells the owner's clients to read the update status again; call it once per transaction that writes the state.
#[doc(hidden)]
pub fn signal_update_status(tx: &mut Tx) {
    let changed = tx.make_ref(UPDATE_STATUS_KIND, "current", 0);
    tx.emit(Change::Invalidated(changed));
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

/// Durably records `outcome` for `update_id` in the updater state; false when another update is active.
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
    state.phase = match outcome {
        DaemonActivationOutcome::Completed => v1::UpdatePhase::Idle,
        DaemonActivationOutcome::RolledBack => v1::UpdatePhase::RolledBack,
        DaemonActivationOutcome::Failed => v1::UpdatePhase::Failed,
    } as i32;
    if outcome == DaemonActivationOutcome::Completed {
        state.available = None;
        state.staged = None;
    }
    state.progress = None;
    state.active_update_id = None;
    state.pending_target = None;
    state.pending_daemon_activation = None;
    state.last_error = error.map(str::to_owned);
    state.revision += 1;
    let encoded = serde_json::to_string(&state)?;
    storage::set_meta(sql, UPDATER_STATE_META_KEY, &encoded)?;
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
    Ok(auto_check_allowed(&state) && due)
}

/// A staging, applying or draining update owns `phase`; a check must not overwrite it.
fn update_in_flight(state: &PersistedUpdateState) -> bool {
    [
        v1::UpdatePhase::Staging,
        v1::UpdatePhase::Applying,
        v1::UpdatePhase::Draining,
    ]
    .iter()
    .any(|phase| *phase as i32 == state.phase)
}

/// Whether an Install still needs its staged files: a daemon activation reads them only before its commit, and never rolls back after it.
fn install_needs_files(
    sql: &Connection,
    state: &PersistedUpdateState,
) -> Result<bool, DaemonError> {
    if state.pending_desktop_handoff.is_some() {
        return Ok(true);
    }
    let Some(pending) = &state.pending_daemon_activation else {
        return Ok(false);
    };
    let activation = storage::get_update_activation(sql, &pending.update_id)?;
    Ok(activation.is_none_or(|activation| activation.activation_committed_at_ms.is_none()))
}

/// Refuses a manual download while an Install needs its files; before touching files, ask in a writer transaction with the slot taken.
#[doc(hidden)]
pub fn refuse_download_during_install(
    sql: &Connection,
    state: &PersistedUpdateState,
) -> Result<(), Rejection> {
    if install_needs_files(sql, state).map_err(|_| issue(IssueCode::GateBlocked))? {
        return Err(issue(IssueCode::GateBlocked).with_reason(
            "Another update is being installed. Try this download again once that has finished.",
        ));
    }
    Ok(())
}

/// Refuses an Install while a download into the folder of `version` runs, or if one began since `verified_at`; returns the current mark.
#[doc(hidden)]
pub fn refuse_install_during_download(
    state_dir: &Path,
    version: &str,
    verified_at: Option<u64>,
) -> Result<u64, Rejection> {
    idle_stage_mark(state_dir, version)
        .filter(|mark| verified_at.is_none_or(|seen| seen == *mark))
        .ok_or_else(|| {
            issue(IssueCode::GateBlocked).with_reason(
                "A download may have changed the files of this update. Try to install again once it has ended.",
            )
        })
}

fn auto_check_allowed(state: &PersistedUpdateState) -> bool {
    state.policy.auto_check && !update_in_flight(state)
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

mod commands;
mod handoff;
mod persisted;
mod runtime;
#[cfg(test)]
mod tests;

pub use commands::{
    apply_update, cancel_update, check_for_update, set_update_policy, stage_update,
};
#[cfg(any(test, feature = "test-support"))]
use handoff::DesktopHandoffFailure;
use handoff::read_consumed_handoff_ids_locked;
pub use handoff::{
    DesktopHandoffClaim, ReconciledHandoff, acquire_desktop_handoff_lock, claim_desktop_handoff,
    claim_desktop_handoff_with, complete_desktop_handoff_if_installed, handoff_artifacts_present,
    read_desktop_handoff, read_desktop_handoff_with, read_handoff_marker_locked,
    recover_pending_desktop_handoff_locked, remove_handoff_file_locked,
    try_acquire_desktop_handoff_lock,
};
#[cfg(test)]
use handoff::{HandoffClaim, parse_expected_handoff, sweep_handoff_claims_locked};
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
    ActiveStageGuard, ActiveStageHandle, AdmittedUpdateOp, AdmittedUpdateOpKind,
    CompletedBackgroundStage, PendingDispatchGuard, PostCommitArm, PostCommitJob, RuntimeInner,
    UpdaterRuntime, cancel_active_stage, clear_error_overlay, effective_overrides,
    publish_desktop_handoff, record_handoff_publish_error, record_runtime_error, runtime_for,
    stage_policy_for, try_begin_stage, wait_for_shutdown,
};
use runtime::{clear_runtime_stage_state, idle_stage_mark, registry, runtime_for_key, runtime_key};
