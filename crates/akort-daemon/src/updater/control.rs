// SPDX-License-Identifier: AGPL-3.0-only
//! Owner-only `UpdateService` control handlers, durable state persistence in SQLite `meta`,
//! background auto-staging coordination, desktop-only verified handoff records, and daemon
//! activation handoff to `updater::activate`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, Rejection, invalid, issue, not_found, revision_conflict};
use crate::storage::{self, Accepted, Decision, Tx};
use crate::updater::activate::{ActivationPlan, begin_daemon_activation};
use crate::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, MAX_MANIFEST_BYTES, ManifestVerifyOptions,
    RELEASE_SIGNING_PUBLIC_KEY_B64URL, ReleaseManifest, TargetArtifact, VerifiedManifest,
    current_target, parse_verifying_key, validate_safe_version, validate_update_url,
    verify_manifest_with,
};
use crate::updater::stage::{
    DEFAULT_CHUNK_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, StageOutcome, StagePolicy, StageProgress,
    StagedUpdate, UPDATES_DIR_NAME, atomic_write_secure_file, fetch_bytes_capped, fsync_dir,
    reject_if_symlink, remove_staged_version, stage_background_if_enabled, stage_candidate,
    verify_staged_update,
};

/// All `UpdateService` RPCs are implemented; none remain pending.
pub const PENDING_RPCS: &[&str] = &[];

pub const DESKTOP_HANDOFF_FILE: &str = "desktop-handoff.json";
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

/// Verified handoff record written on desktop-only `ApplyUpdate` and consumed by the desktop
/// supervisor with zero daemon disruption.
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

/// Waits for any active staging task (such as background auto-stage) for `state_dir` to finish.
pub async fn wait_for_active_stage(state_dir: &Path) {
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

/// Reads and cryptographically re-verifies the pending desktop-only update handoff record, if any.
pub async fn read_desktop_handoff(
    state_dir: &Path,
) -> Result<Option<DesktopHandoffRecord>, DaemonError> {
    let path = desktop_handoff_path(state_dir);
    reject_if_symlink(&state_dir.join(UPDATES_DIR_NAME))?;
    reject_if_symlink(&path)?;
    let raw = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let record: DesktopHandoffRecord = serde_json::from_slice(&raw).map_err(|err| {
        DaemonError::QuarantineRejected(format!("corrupt desktop handoff record: {err}"))
    })?;
    if record.schema_version != DESKTOP_HANDOFF_SCHEMA_VERSION || record.daemon_disruption {
        return Err(DaemonError::QuarantineRejected(
            "invalid desktop handoff record schema or disruption flag".into(),
        ));
    }
    let verified = verify_staged_update(
        state_dir,
        &record.version,
        &record.sha256,
        record.size_bytes,
    )
    .await?;
    if verified.source_sha != record.source_sha
        || verified.target != record.target
        || verified.min_schema_version != record.min_schema_version
        || verified.artifact_path != record.artifact_path
    {
        return Err(DaemonError::QuarantineRejected(
            "desktop handoff record does not match verified staged artifact".into(),
        ));
    }
    Ok(Some(record))
}

/// Verifies and consumes the pending desktop-only update handoff record so the desktop supervisor
/// can swap the UI binary with zero daemon disruption.
pub async fn consume_desktop_handoff(
    state_dir: &Path,
) -> Result<Option<DesktopHandoffRecord>, DaemonError> {
    let Some(record) = read_desktop_handoff(state_dir).await? else {
        return Ok(None);
    };
    let path = desktop_handoff_path(state_dir);
    if let Err(err) = std::fs::remove_file(&path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err.into());
    }
    let updates_dir = state_dir.join(UPDATES_DIR_NAME);
    if updates_dir.exists() {
        fsync_dir(&updates_dir)?;
    }
    Ok(Some(record))
}

fn desktop_handoff_path(state_dir: &Path) -> PathBuf {
    state_dir.join(UPDATES_DIR_NAME).join(DESKTOP_HANDOFF_FILE)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedPolicy {
    auto_check: bool,
    auto_stage: bool,
    channel: i32,
    drain_grace_secs: u32,
    manifest_url: Option<String>,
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
    fn to_proto(&self) -> v1::UpdatePolicy {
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
struct PersistedCandidate {
    version: String,
    source_sha: String,
    min_schema_version: u32,
    target: String,
    sha256: String,
    size_bytes: u64,
    changelog: String,
    url: String,
}

impl PersistedCandidate {
    fn from_verified(verified: &VerifiedManifest) -> Self {
        Self {
            version: verified.manifest.version.clone(),
            source_sha: verified.manifest.source_sha.clone(),
            min_schema_version: verified.manifest.min_schema_version,
            target: verified.target.clone(),
            sha256: verified.artifact.sha256.clone(),
            size_bytes: verified.artifact.size_bytes,
            changelog: verified.manifest.changelog.clone(),
            url: verified.artifact.url.clone(),
        }
    }

    fn to_verified(&self) -> VerifiedManifest {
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

    fn to_proto(&self) -> v1::UpdateCandidate {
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
struct PersistedProgress {
    downloaded_bytes: u64,
    total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedUpdateState {
    revision: u64,
    policy: PersistedPolicy,
    phase: i32,
    available: Option<PersistedCandidate>,
    staged: Option<PersistedCandidate>,
    progress: Option<PersistedProgress>,
    last_error: Option<String>,
    last_checked_at_ms: Option<i64>,
    active_update_id: Option<String>,
    pending_target: Option<i32>,
}

impl Default for PersistedUpdateState {
    fn default() -> Self {
        Self {
            revision: 0,
            policy: PersistedPolicy::default(),
            phase: v1::UpdatePhase::Idle as i32,
            available: None,
            staged: None,
            progress: None,
            last_error: None,
            last_checked_at_ms: None,
            active_update_id: None,
            pending_target: None,
        }
    }
}

struct ActiveStageHandle {
    id: u64,
    version: String,
    progress_rx: watch::Receiver<StageProgress>,
    cancel_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

#[derive(Debug, Clone)]
struct CompletedBackgroundStage {
    base_revision: u64,
    version: String,
    sha256: String,
    outcome: Result<PersistedCandidate, String>,
}

#[derive(Default)]
struct RuntimeInner {
    next_stage_id: u64,
    active_stage: Option<ActiveStageHandle>,
    completed_background: Option<CompletedBackgroundStage>,
    last_error_overlay: Option<(u64, String)>,
    overrides: Option<UpdaterRuntimeOverrides>,
}

struct UpdaterRuntime {
    inner: Mutex<RuntimeInner>,
}

struct ActiveStageGuard {
    runtime: Arc<UpdaterRuntime>,
    id: u64,
    done_tx: watch::Sender<bool>,
}

impl Drop for ActiveStageGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.runtime.inner.lock();
            if guard.active_stage.as_ref().is_some_and(|s| s.id == self.id) {
                guard.active_stage = None;
            }
        }
        let _ = self.done_tx.send(true);
    }
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<UpdaterRuntime>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<UpdaterRuntime>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn runtime_key(state_dir: &Path) -> PathBuf {
    std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf())
}

fn runtime_for_key(key: &Path) -> Arc<UpdaterRuntime> {
    let mut map = registry().lock();
    map.entry(key.to_path_buf())
        .or_insert_with(|| {
            Arc::new(UpdaterRuntime {
                inner: Mutex::new(RuntimeInner::default()),
            })
        })
        .clone()
}

fn runtime_for(state_dir: &Path) -> Arc<UpdaterRuntime> {
    runtime_for_key(&runtime_key(state_dir))
}

fn effective_overrides(state_dir: &Path) -> UpdaterRuntimeOverrides {
    runtime_for(state_dir)
        .inner
        .lock()
        .overrides
        .clone()
        .unwrap_or_default()
}

fn record_runtime_error(state_dir: &Path, base_revision: u64, message: impl Into<String>) {
    runtime_for(state_dir).inner.lock().last_error_overlay = Some((base_revision, message.into()));
}

fn clear_runtime_error(state_dir: &Path) {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    guard.last_error_overlay = None;
    guard.completed_background = None;
}

fn read_persisted_state(sql: &Connection) -> Result<PersistedUpdateState, DaemonError> {
    match storage::read_meta(sql, UPDATER_STATE_META_KEY)? {
        Some(raw) => serde_json::from_str(&raw).map_err(DaemonError::from),
        None => Ok(PersistedUpdateState::default()),
    }
}

fn write_persisted_state(sql: &Connection, state: &PersistedUpdateState) -> Result<(), Rejection> {
    let encoded = serde_json::to_string(state).map_err(|_| issue(IssueCode::GateBlocked))?;
    storage::set_meta(sql, UPDATER_STATE_META_KEY, &encoded)
        .map_err(|_| issue(IssueCode::GateBlocked))
}

fn read_current_schema_version(sql: &Connection) -> Result<u32, DaemonError> {
    let version: i64 = sql
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    u32::try_from(version.max(0))
        .map_err(|_| DaemonError::Invalid("schema_migrations version overflow".into()))
}

async fn is_replayed_request(
    daemon: &AkortDaemon,
    actor: &Actor,
    meta: Option<&v1::CommandMeta>,
) -> bool {
    let Some(request_id) = meta.map(|m| m.client_request_id.clone()) else {
        return false;
    };
    if request_id.is_empty() {
        return false;
    }
    let principal = actor.principal.clone();
    let env = daemon.environment_id().to_owned();
    daemon
        .store
        .read_sql(move |sql| {
            let exists: Option<i64> = sql
                .query_row(
                    "SELECT 1 FROM receipts WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3",
                    params![principal, env, request_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
        .await
        .unwrap_or(false)
}

fn check_expected_revision(meta: Option<&v1::CommandMeta>, current: u64) -> Result<(), Rejection> {
    let expected = meta.map_or(0, |m| m.expected_revision);
    if expected != 0 && expected != current {
        return Err(revision_conflict(current));
    }
    Ok(())
}

fn update_ref(env: &str, id: &str, revision: u64) -> v1::Ref {
    v1::Ref {
        kind: UPDATE_REF_KIND.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: env.to_owned(),
    }
}

fn ms_to_timestamp(ms: i64) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: ms.div_euclid(1_000),
        nanos: (ms.rem_euclid(1_000) * 1_000_000) as i32,
    }
}

fn current_version_for(overrides: &UpdaterRuntimeOverrides) -> &str {
    overrides
        .current_version
        .as_deref()
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn current_source_sha_for(overrides: &UpdaterRuntimeOverrides) -> &str {
    overrides
        .current_source_sha
        .as_deref()
        .unwrap_or_else(|| option_env!("AKORT_SOURCE_SHA").unwrap_or(""))
}

fn current_target_for(overrides: &UpdaterRuntimeOverrides) -> Result<String, DaemonError> {
    match &overrides.current_target {
        Some(target) => Ok(target.clone()),
        None => current_target().map(str::to_owned),
    }
}

fn stage_policy_for(
    overrides: &UpdaterRuntimeOverrides,
    background_auto_stage: bool,
) -> StagePolicy {
    StagePolicy {
        max_bytes: overrides
            .max_stage_bytes
            .unwrap_or(MAX_ARTIFACT_SIZE_BYTES)
            .min(MAX_ARTIFACT_SIZE_BYTES),
        allow_http_loopback: overrides.allow_http_loopback,
        extra_root_certs_der: overrides.extra_root_certs_der.clone(),
        request_timeout: DEFAULT_REQUEST_TIMEOUT,
        chunk_timeout: DEFAULT_CHUNK_TIMEOUT,
        background_auto_stage,
    }
}

type StageLease = (
    ActiveStageGuard,
    watch::Sender<StageProgress>,
    watch::Receiver<bool>,
);

fn try_begin_stage(
    state_dir: &Path,
    version: &str,
    total_bytes: u64,
) -> Result<StageLease, Option<watch::Receiver<bool>>> {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    if let Some(existing) = guard.active_stage.as_ref() {
        if existing.version == version {
            return Err(Some(existing.done_rx.clone()));
        }
        return Err(None);
    }
    guard.next_stage_id += 1;
    let id = guard.next_stage_id;
    let (progress_tx, progress_rx) = watch::channel(StageProgress {
        downloaded_bytes: 0,
        total_bytes,
    });
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (done_tx, done_rx) = watch::channel(false);
    guard.active_stage = Some(ActiveStageHandle {
        id,
        version: version.to_owned(),
        progress_rx,
        cancel_tx,
        done_rx,
    });
    drop(guard);
    Ok((
        ActiveStageGuard {
            runtime: rt,
            id,
            done_tx,
        },
        progress_tx,
        cancel_rx,
    ))
}

async fn cancel_active_stage(state_dir: &Path, target_version: Option<&str>) -> Option<String> {
    let active = {
        let rt = runtime_for(state_dir);
        let guard = rt.inner.lock();
        guard.active_stage.as_ref().and_then(|s| {
            if target_version.is_none_or(|v| v == s.version) {
                Some((s.version.clone(), s.cancel_tx.clone(), s.done_rx.clone()))
            } else {
                None
            }
        })
    };
    let (version, cancel_tx, mut done_rx) = active?;
    let _ = cancel_tx.send(true);
    let _ = tokio::time::timeout(CANCEL_WAIT_TIMEOUT, async {
        while !*done_rx.borrow() {
            if done_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;
    Some(version)
}

pub(crate) struct AdmittedUpdateOp(AdmittedUpdateOpKind);

enum AdmittedUpdateOpKind {
    Replay,
    Rejected(Rejection),
    CheckUpToDate {
        state_dir: PathBuf,
    },
    CheckAvailable {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        background_arm: Option<oneshot::Sender<u64>>,
        already_staged: bool,
    },
    StageCompleted {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        size_bytes: u64,
    },
    ApplyDesktopHandoff {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        update_id: String,
        handoff_path: PathBuf,
    },
    ApplyDaemonStarted {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        update_id: String,
    },
    CancelCompleted {
        state_dir: PathBuf,
        cancelled_version: Option<String>,
    },
    PolicyUpdated {
        state_dir: PathBuf,
        policy: PersistedPolicy,
    },
}

pub async fn get_update_status(
    daemon: &AkortDaemon,
    _actor: &Actor,
    request: &v1::GetUpdateStatusRequest,
) -> Result<v1::UpdateStatus, DaemonError> {
    if let Some(target) = request.target.as_ref()
        && !target.environment_id.is_empty()
        && target.environment_id != daemon.environment_id()
    {
        return Err(DaemonError::Invalid(format!(
            "target environment_id {:?} does not match daemon environment {:?}",
            target.environment_id,
            daemon.environment_id()
        )));
    }

    let persisted = daemon.store.read_sql(read_persisted_state).await?;
    let overrides = effective_overrides(daemon.state_dir());

    let (active_progress, completed_bg, error_overlay) = {
        let rt = runtime_for(daemon.state_dir());
        let guard = rt.inner.lock();
        let progress = guard.active_stage.as_ref().map(|s| *s.progress_rx.borrow());
        let completed = guard
            .completed_background
            .as_ref()
            .filter(|bg| bg.base_revision == persisted.revision)
            .cloned();
        let overlay = guard
            .last_error_overlay
            .as_ref()
            .filter(|(rev, _)| *rev == persisted.revision)
            .map(|(_, msg)| msg.clone());
        (progress, completed, overlay)
    };

    let mut staged = persisted.staged.clone();
    let mut last_error = persisted.last_error.or(error_overlay);
    let (phase, progress) = if let Some(live) = active_progress {
        (
            v1::UpdatePhase::Staging as i32,
            Some(v1::UpdateProgress {
                downloaded_bytes: live.downloaded_bytes,
                total_bytes: live.total_bytes,
            }),
        )
    } else if let Some(bg) = completed_bg
        && persisted
            .available
            .as_ref()
            .is_some_and(|a| a.version == bg.version && a.sha256 == bg.sha256)
    {
        match bg.outcome {
            Ok(candidate) => {
                let total = candidate.size_bytes;
                staged = Some(candidate);
                last_error = None;
                (
                    v1::UpdatePhase::Staged as i32,
                    Some(v1::UpdateProgress {
                        downloaded_bytes: total,
                        total_bytes: total,
                    }),
                )
            }
            Err(err) => {
                last_error = Some(err);
                (v1::UpdatePhase::Failed as i32, None)
            }
        }
    } else if persisted.phase == v1::UpdatePhase::Staging as i32
        && let Some(avail) = persisted.available.as_ref()
    {
        // Reconcile after a daemon restart if background staging finished before exit.
        let version_dir = daemon
            .state_dir()
            .join(UPDATES_DIR_NAME)
            .join(&avail.version);
        if version_dir.join("staged.json").is_file() && version_dir.join("artifact.bin").is_file() {
            staged = Some(avail.clone());
            (
                v1::UpdatePhase::Staged as i32,
                Some(v1::UpdateProgress {
                    downloaded_bytes: avail.size_bytes,
                    total_bytes: avail.size_bytes,
                }),
            )
        } else {
            (v1::UpdatePhase::Available as i32, None)
        }
    } else {
        (
            persisted.phase,
            persisted.progress.map(|p| v1::UpdateProgress {
                downloaded_bytes: p.downloaded_bytes,
                total_bytes: p.total_bytes,
            }),
        )
    };

    Ok(v1::UpdateStatus {
        current_version: current_version_for(&overrides).to_owned(),
        current_source_sha: current_source_sha_for(&overrides).to_owned(),
        phase: Some(phase),
        policy: Some(persisted.policy.to_proto()),
        available: persisted
            .available
            .as_ref()
            .map(PersistedCandidate::to_proto),
        staged: staged.as_ref().map(PersistedCandidate::to_proto),
        progress,
        last_error,
        last_checked_at: persisted.last_checked_at_ms.map(ms_to_timestamp),
        active_update_id: persisted.active_update_id,
        pending_target: persisted.pending_target,
    })
}

pub(crate) async fn admit_check_for_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CheckForUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }

    let state_dir = daemon.state_dir().to_path_buf();
    let (persisted, schema_version) = match daemon
        .store
        .read_sql(|sql| {
            Ok((
                read_persisted_state(sql)?,
                read_current_schema_version(sql)?,
            ))
        })
        .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if let Err(rej) = check_expected_revision(request.meta.as_ref(), persisted.revision) {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej));
    }

    let overrides = effective_overrides(&state_dir);
    let pubkey = overrides
        .public_key_b64url
        .as_deref()
        .unwrap_or(RELEASE_SIGNING_PUBLIC_KEY_B64URL);
    if let Err(err) = parse_verifying_key(pubkey) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
            IssueCode::GateBlocked,
        )));
    }

    let url = match request
        .manifest_url
        .as_deref()
        .or(persisted.policy.manifest_url.as_deref())
    {
        Some(custom) => custom.to_owned(),
        None => match v1::UpdateChannel::try_from(persisted.policy.channel) {
            Ok(v1::UpdateChannel::Beta) => DEFAULT_BETA_MANIFEST_URL.to_owned(),
            _ => DEFAULT_STABLE_MANIFEST_URL.to_owned(),
        },
    };

    if let Err(err) = validate_update_url(&url, overrides.allow_http_loopback) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let target = match current_target_for(&overrides) {
        Ok(t) => t,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    let raw = match fetch_bytes_capped(
        &url,
        MAX_MANIFEST_BYTES,
        overrides.allow_http_loopback,
        &overrides.extra_root_certs_der,
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::ProviderFailure,
            )));
        }
    };

    let verify_opts = ManifestVerifyOptions {
        public_key_b64url: pubkey,
        current_version: current_version_for(&overrides),
        current_schema_version: schema_version,
        target: &target,
        allow_http_loopback: overrides.allow_http_loopback,
        allow_same_version: true,
        max_artifact_bytes: overrides.max_stage_bytes.unwrap_or(MAX_ARTIFACT_SIZE_BYTES),
    };
    let verified = match verify_manifest_with(&raw, &verify_opts) {
        Ok(v) => v,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if !verified.is_newer {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::CheckUpToDate { state_dir });
    }

    let candidate = PersistedCandidate::from_verified(&verified);
    let already_staged = persisted.staged.as_ref() == Some(&candidate)
        && verify_staged_update(
            &state_dir,
            &candidate.version,
            &candidate.sha256,
            candidate.size_bytes,
        )
        .await
        .is_ok();

    let background_arm = if persisted.policy.auto_stage && !already_staged {
        spawn_armed_background_stage(daemon, verified, candidate.clone(), overrides)
    } else {
        None
    };

    AdmittedUpdateOp(AdmittedUpdateOpKind::CheckAvailable {
        state_dir,
        candidate,
        background_arm,
        already_staged,
    })
}

fn spawn_armed_background_stage(
    daemon: &AkortDaemon,
    verified: VerifiedManifest,
    candidate: PersistedCandidate,
    overrides: UpdaterRuntimeOverrides,
) -> Option<oneshot::Sender<u64>> {
    let state_dir = daemon.state_dir().to_path_buf();
    let Ok((stage_guard, progress_tx, mut cancel_rx)) =
        try_begin_stage(&state_dir, &candidate.version, candidate.size_bytes)
    else {
        return None;
    };

    let (arm_tx, arm_rx) = oneshot::channel::<u64>();
    let clock = daemon.clock.clone();
    let mut shutdown_rx = daemon.shutdown_tx.subscribe();
    let stage_policy = stage_policy_for(&overrides, true);

    tokio::spawn(async move {
        let _guard = stage_guard;
        // Wait for CheckForUpdate's SQLite transaction to commit and pass its committed revision.
        let Ok(committed_rev) = arm_rx.await else {
            return;
        };
        if *shutdown_rx.borrow() || *cancel_rx.borrow() {
            return;
        }
        let now_ms = clock.now().timestamp_millis();
        let outcome = tokio::select! {
            res = stage_background_if_enabled(
                &state_dir,
                &verified,
                &stage_policy,
                now_ms,
                Some(&progress_tx),
                Some(&mut cancel_rx),
            ) => res,
            _ = wait_for_shutdown(&mut shutdown_rx) => return,
        };

        if *cancel_rx.borrow() || *shutdown_rx.borrow() {
            return;
        }

        let recorded = match outcome {
            Ok(StageOutcome::Staged(_)) => Some(Ok(candidate.clone())),
            Ok(StageOutcome::OptedOut) => None,
            Err(err) => Some(Err(err.to_string())),
        };
        if let Some(outcome) = recorded {
            // Recorded before `_guard` drops so `wait_for_active_stage` observes it race-free.
            runtime_for(&state_dir).inner.lock().completed_background =
                Some(CompletedBackgroundStage {
                    base_revision: committed_rev,
                    version: candidate.version,
                    sha256: candidate.sha256,
                    outcome,
                });
        }
    });

    Some(arm_tx)
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) fn check_for_update(
    tx: &mut Tx,
    request: &v1::CheckForUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::CheckUpToDate { state_dir } => {
            state.phase = v1::UpdatePhase::Idle as i32;
            state.available = None;
            state.last_error = None;
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_error(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "current", state.revision)),
            ))
        }
        AdmittedUpdateOpKind::CheckAvailable {
            state_dir,
            candidate,
            background_arm,
            already_staged,
        } => {
            let version = candidate.version.clone();
            state.available = Some(candidate.clone());
            state.last_error = None;
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());
            if already_staged {
                state.phase = v1::UpdatePhase::Staged as i32;
                state.staged = Some(candidate.clone());
                state.progress = Some(PersistedProgress {
                    downloaded_bytes: candidate.size_bytes,
                    total_bytes: candidate.size_bytes,
                });
            } else if background_arm.is_some() {
                state.phase = v1::UpdatePhase::Staging as i32;
                state.progress = Some(PersistedProgress {
                    downloaded_bytes: 0,
                    total_bytes: candidate.size_bytes,
                });
            } else {
                state.phase = v1::UpdatePhase::Available as i32;
                state.progress = None;
            }
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_error(&state_dir);
            if let Some(arm_tx) = background_arm {
                let _ = arm_tx.send(state.revision);
            }
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, &version, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

pub(crate) async fn admit_stage_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::StageUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    if validate_safe_version(&request.version).is_err() {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let state_dir = daemon.state_dir().to_path_buf();
    let (persisted, schema_version) = match daemon
        .store
        .read_sql(|sql| {
            Ok((
                read_persisted_state(sql)?,
                read_current_schema_version(sql)?,
            ))
        })
        .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if let Err(rej) = check_expected_revision(request.meta.as_ref(), persisted.revision) {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej));
    }

    let Some(candidate) = persisted
        .available
        .as_ref()
        .filter(|c| c.version == request.version)
        .or_else(|| {
            persisted
                .staged
                .as_ref()
                .filter(|c| c.version == request.version)
        })
        .cloned()
    else {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(not_found()));
    };

    let overrides = effective_overrides(&state_dir);
    if let Err(err) = recheck_candidate_policy(&candidate, &overrides, schema_version) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
            IssueCode::GateBlocked,
        )));
    }

    // If a background auto-stage is already running for this exact version, join it rather than duplicating.
    let (stage_guard, progress_tx, mut cancel_rx) =
        match try_begin_stage(&state_dir, &candidate.version, candidate.size_bytes) {
            Ok(handles) => handles,
            Err(Some(mut done_rx)) => {
                while !*done_rx.borrow() {
                    if done_rx.changed().await.is_err() {
                        break;
                    }
                }
                if verify_staged_update(
                    &state_dir,
                    &candidate.version,
                    &candidate.sha256,
                    candidate.size_bytes,
                )
                .await
                .is_ok()
                {
                    return AdmittedUpdateOp(AdmittedUpdateOpKind::StageCompleted {
                        state_dir,
                        size_bytes: candidate.size_bytes,
                        candidate,
                    });
                }
                match try_begin_stage(&state_dir, &candidate.version, candidate.size_bytes) {
                    Ok(handles) => handles,
                    Err(_) => {
                        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                            IssueCode::GateBlocked,
                        )));
                    }
                }
            }
            Err(None) => {
                return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                    IssueCode::GateBlocked,
                )));
            }
        };

    let _guard = stage_guard;
    let verified = candidate.to_verified();
    let stage_policy = stage_policy_for(&overrides, true);
    let now_ms = daemon.clock.now().timestamp_millis();

    match stage_candidate(
        &state_dir,
        &verified,
        &stage_policy,
        now_ms,
        Some(&progress_tx),
        Some(&mut cancel_rx),
    )
    .await
    {
        Ok(staged) => AdmittedUpdateOp(AdmittedUpdateOpKind::StageCompleted {
            state_dir,
            size_bytes: staged.size_bytes,
            candidate,
        }),
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )))
        }
    }
}

pub(crate) fn stage_update(
    tx: &mut Tx,
    request: &v1::StageUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::StageCompleted {
            state_dir,
            candidate,
            size_bytes,
        } => {
            let version = candidate.version.clone();
            state.phase = v1::UpdatePhase::Staged as i32;
            state.staged = Some(candidate);
            state.progress = Some(PersistedProgress {
                downloaded_bytes: size_bytes,
                total_bytes: size_bytes,
            });
            state.last_error = None;
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_error(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, &version, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

pub(crate) async fn admit_apply_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::ApplyUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    if validate_safe_version(&request.version).is_err() {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let apply_target = match request.apply_target {
        None => v1::UpdateApplyTarget::DesktopOnly,
        Some(raw) => match v1::UpdateApplyTarget::try_from(raw) {
            Ok(target) => target,
            Err(_) => return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid())),
        },
    };
    if let Some(raw_drain) = request.drain_mode
        && v1::UpdateDrainMode::try_from(raw_drain).is_err()
    {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }
    if let Some(grace) = request.grace_secs
        && grace > MAX_DRAIN_GRACE_SECS
    {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let state_dir = daemon.state_dir().to_path_buf();
    let (persisted, schema_version) = match daemon
        .store
        .read_sql(|sql| {
            Ok((
                read_persisted_state(sql)?,
                read_current_schema_version(sql)?,
            ))
        })
        .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    if let Err(rej) = check_expected_revision(request.meta.as_ref(), persisted.revision) {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej));
    }

    let Some(staged_candidate) = persisted
        .staged
        .as_ref()
        .filter(|c| c.version == request.version)
        .or_else(|| {
            // Allow applying a candidate completed by background auto-stage (still re-verified on disk below).
            (persisted.phase == v1::UpdatePhase::Staging as i32)
                .then_some(persisted.available.as_ref())
                .flatten()
                .filter(|c| c.version == request.version)
        })
        .cloned()
    else {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(not_found()));
    };

    let overrides = effective_overrides(&state_dir);
    if let Err(err) = recheck_candidate_policy(&staged_candidate, &overrides, schema_version) {
        record_runtime_error(&state_dir, persisted.revision, err.to_string());
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
            IssueCode::GateBlocked,
        )));
    }

    // Re-verify the staged binary's exact SHA-256 and length on disk right before handoff.
    let verified_staged: StagedUpdate = match verify_staged_update(
        &state_dir,
        &staged_candidate.version,
        &staged_candidate.sha256,
        staged_candidate.size_bytes,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            record_runtime_error(&state_dir, persisted.revision, err.to_string());
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };

    let update_id = format!("upd-{}", uuid::Uuid::now_v7());

    match apply_target {
        v1::UpdateApplyTarget::DesktopOnly => {
            // Desktop-only apply writes a verified handoff record for the desktop supervisor
            // and leaves the running daemon completely undisturbed.
            let record = DesktopHandoffRecord {
                schema_version: DESKTOP_HANDOFF_SCHEMA_VERSION,
                update_id: update_id.clone(),
                version: verified_staged.version,
                source_sha: verified_staged.source_sha,
                min_schema_version: verified_staged.min_schema_version,
                target: verified_staged.target,
                sha256: verified_staged.sha256,
                size_bytes: verified_staged.size_bytes,
                artifact_path: verified_staged.artifact_path,
                requested_at_ms: daemon.clock.now().timestamp_millis(),
                daemon_disruption: false,
            };
            let encoded = match serde_json::to_vec_pretty(&record) {
                Ok(bytes) => bytes,
                Err(_) => {
                    return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                        IssueCode::GateBlocked,
                    )));
                }
            };
            let handoff_path = desktop_handoff_path(&state_dir);
            if let Err(err) = atomic_write_secure_file(&handoff_path, &encoded) {
                record_runtime_error(&state_dir, persisted.revision, err.to_string());
                return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                    IssueCode::GateBlocked,
                )));
            }
            AdmittedUpdateOp(AdmittedUpdateOpKind::ApplyDesktopHandoff {
                state_dir,
                candidate: staged_candidate,
                update_id,
                handoff_path,
            })
        }
        v1::UpdateApplyTarget::Daemon => {
            let plan = ActivationPlan {
                version: verified_staged.version,
            };
            let res = match overrides.activation_hook {
                Some(hook) => hook(plan),
                None => begin_daemon_activation(daemon, plan).await,
            };
            match res {
                Ok(()) => AdmittedUpdateOp(AdmittedUpdateOpKind::ApplyDaemonStarted {
                    state_dir,
                    candidate: staged_candidate,
                    update_id,
                }),
                Err(DaemonError::Unsupported(msg)) => {
                    record_runtime_error(&state_dir, persisted.revision, msg);
                    AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                        IssueCode::Unsupported,
                    )))
                }
                Err(err) => {
                    record_runtime_error(&state_dir, persisted.revision, err.to_string());
                    AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                        IssueCode::GateBlocked,
                    )))
                }
            }
        }
    }
}

pub(crate) fn apply_update(
    tx: &mut Tx,
    request: &v1::ApplyUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::ApplyDesktopHandoff {
            state_dir,
            candidate,
            update_id,
            handoff_path,
        } => {
            if let Err(rej) = check_expected_revision(request.meta.as_ref(), state.revision) {
                cleanup_handoff_if_matching(&handoff_path, &update_id);
                return Err(rej);
            }
            let version_matches = state
                .staged
                .as_ref()
                .is_some_and(|c| c.version == request.version)
                || (state.phase == v1::UpdatePhase::Staging as i32
                    && state
                        .available
                        .as_ref()
                        .is_some_and(|c| c.version == request.version));
            if !version_matches {
                cleanup_handoff_if_matching(&handoff_path, &update_id);
                return Err(not_found());
            }
            state.staged = Some(candidate);
            state.phase = v1::UpdatePhase::Applying as i32;
            state.active_update_id = Some(update_id.clone());
            state.pending_target = Some(v1::UpdateApplyTarget::DesktopOnly as i32);
            state.last_error = None;
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_error(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, &update_id, state.revision)),
            ))
        }
        AdmittedUpdateOpKind::ApplyDaemonStarted {
            state_dir,
            candidate,
            update_id,
        } => {
            check_expected_revision(request.meta.as_ref(), state.revision)?;
            state.staged = Some(candidate);
            state.phase = v1::UpdatePhase::Draining as i32;
            state.active_update_id = Some(update_id.clone());
            state.pending_target = Some(v1::UpdateApplyTarget::Daemon as i32);
            state.last_error = None;
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_error(&state_dir);
            Ok(Accepted::intent(
                state.revision,
                Some(update_ref(tx.env, &update_id, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

fn cleanup_handoff_if_matching(path: &Path, update_id: &str) {
    if let Ok(raw) = std::fs::read(path)
        && let Ok(record) = serde_json::from_slice::<DesktopHandoffRecord>(&raw)
        && record.update_id == update_id
    {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) async fn admit_cancel_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CancelUpdateRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    if let Some(version) = request.version.as_deref()
        && validate_safe_version(version).is_err()
    {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    let state_dir = daemon.state_dir().to_path_buf();
    let persisted = match daemon.store.read_sql(read_persisted_state).await {
        Ok(st) => st,
        Err(_) => {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(issue(
                IssueCode::GateBlocked,
            )));
        }
    };
    if let Err(rej) = check_expected_revision(request.meta.as_ref(), persisted.revision) {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(rej));
    }

    let active_cancelled = cancel_active_stage(&state_dir, request.version.as_deref()).await;

    if let Some(requested) = request.version.as_deref() {
        let matches_state = active_cancelled.as_deref() == Some(requested)
            || persisted
                .staged
                .as_ref()
                .is_some_and(|c| c.version == requested)
            || persisted
                .available
                .as_ref()
                .is_some_and(|c| c.version == requested);
        if !matches_state {
            return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(not_found()));
        }
    }

    // Remove any matching staged directory and desktop handoff file.
    let mut versions_to_clean: Vec<String> = Vec::new();
    if let Some(v) = request.version.as_ref() {
        versions_to_clean.push(v.clone());
    } else {
        if let Some(v) = active_cancelled {
            versions_to_clean.push(v);
        }
        if let Some(c) = persisted.staged.as_ref() {
            versions_to_clean.push(c.version.clone());
        }
        if let Some(c) = persisted.available.as_ref() {
            versions_to_clean.push(c.version.clone());
        }
    }
    versions_to_clean.sort();
    versions_to_clean.dedup();
    for version in &versions_to_clean {
        let _ = remove_staged_version(&state_dir, version);
    }

    let handoff_path = desktop_handoff_path(&state_dir);
    if handoff_path.exists() {
        let remove = match request.version.as_deref() {
            None => true,
            Some(ver) => std::fs::read(&handoff_path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<DesktopHandoffRecord>(&raw).ok())
                .is_some_and(|rec| rec.version == ver),
        };
        if remove {
            let _ = std::fs::remove_file(&handoff_path);
        }
    }

    AdmittedUpdateOp(AdmittedUpdateOpKind::CancelCompleted {
        state_dir,
        cancelled_version: request.version.clone(),
    })
}

pub(crate) fn cancel_update(
    tx: &mut Tx,
    request: &v1::CancelUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::CancelCompleted {
            state_dir,
            cancelled_version,
        } => {
            match cancelled_version.as_deref() {
                None => {
                    state.available = None;
                    state.staged = None;
                }
                Some(ver) => {
                    if state.available.as_ref().is_some_and(|c| c.version == ver) {
                        state.available = None;
                    }
                    if state.staged.as_ref().is_some_and(|c| c.version == ver) {
                        state.staged = None;
                    }
                }
            }
            state.phase = v1::UpdatePhase::Idle as i32;
            state.progress = None;
            state.active_update_id = None;
            state.pending_target = None;
            state.last_error = None;
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_error(&state_dir);
            let id = cancelled_version.as_deref().unwrap_or("active");
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, id, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

pub(crate) async fn admit_set_update_policy(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::SetUpdatePolicyRequest,
) -> AdmittedUpdateOp {
    if is_replayed_request(daemon, actor, request.meta.as_ref()).await {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Replay);
    }
    let Some(policy) = request.policy.as_ref() else {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    };
    let channel = match policy.channel {
        None => v1::UpdateChannel::Stable as i32,
        Some(raw) => match v1::UpdateChannel::try_from(raw) {
            Ok(ch) => ch as i32,
            Err(_) => return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid())),
        },
    };
    if policy.drain_grace_secs > MAX_DRAIN_GRACE_SECS {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }
    let state_dir = daemon.state_dir().to_path_buf();
    let overrides = effective_overrides(&state_dir);
    if let Some(url) = policy.manifest_url.as_deref()
        && validate_update_url(url, overrides.allow_http_loopback).is_err()
    {
        return AdmittedUpdateOp(AdmittedUpdateOpKind::Rejected(invalid()));
    }

    AdmittedUpdateOp(AdmittedUpdateOpKind::PolicyUpdated {
        state_dir,
        policy: PersistedPolicy {
            auto_check: policy.auto_check,
            auto_stage: policy.auto_stage,
            channel,
            drain_grace_secs: policy.drain_grace_secs,
            manifest_url: policy.manifest_url.clone(),
        },
    })
}

pub(crate) fn set_update_policy(
    tx: &mut Tx,
    request: &v1::SetUpdatePolicyRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::PolicyUpdated { state_dir, policy } => {
            state.policy = policy;
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_error(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "policy", state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

fn recheck_candidate_policy(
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "akort-updater-control-{label}-{}",
                uuid::Uuid::now_v7()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &TempDir) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
        )
        .expect("open daemon")
    }

    fn cmd_meta(actor: &Actor, target: v1::Target) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(target),
            expected_revision: 0,
            device_id: actor.device.clone(),
        })
    }

    #[tokio::test]
    async fn updater_rpcs_are_wired_and_fail_closed_without_stubs() {
        let dir = TempDir::new("wired");
        let daemon = open(&dir);
        let owner = Actor::owner();
        let target = v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            ..Default::default()
        };
        assert!(PENDING_RPCS.is_empty());

        let status = daemon
            .read_update_status(
                &owner,
                v1::GetUpdateStatusRequest {
                    target: Some(target.clone()),
                },
            )
            .await
            .expect("owner GetUpdateStatus");
        assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
        assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));

        let meta = || cmd_meta(&owner, target.clone());
        // CheckForUpdate fails closed on unprovisioned release key (GateBlocked, never Unsupported).
        let check = daemon
            .submit(
                &owner,
                v1::CheckForUpdateRequest {
                    meta: meta(),
                    manifest_url: None,
                },
            )
            .await
            .expect("CheckForUpdate receipt");
        assert_eq!(check.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert_eq!(
            check.issue.and_then(|i| i.code),
            Some(v1::IssueCode::GateBlocked as i32)
        );

        // SetUpdatePolicy rejects non-HTTPS manifest URLs and accepts valid HTTPS policy.
        let bad_policy = daemon
            .submit(
                &owner,
                v1::SetUpdatePolicyRequest {
                    meta: meta(),
                    policy: Some(v1::UpdatePolicy {
                        manifest_url: Some("http://insecure.example/manifest.json".into()),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect("bad policy receipt");
        assert_eq!(
            bad_policy.issue.and_then(|i| i.code),
            Some(v1::IssueCode::InvalidArgument as i32)
        );

        let good_policy = daemon
            .submit(
                &owner,
                v1::SetUpdatePolicyRequest {
                    meta: meta(),
                    policy: Some(v1::UpdatePolicy {
                        auto_check: true,
                        auto_stage: false,
                        channel: Some(v1::UpdateChannel::Stable as i32),
                        drain_grace_secs: 90,
                        manifest_url: Some(
                            "https://releases.akort.dev/release-manifest.json".into(),
                        ),
                    }),
                },
            )
            .await
            .expect("good policy receipt");
        assert_eq!(good_policy.phase, Some(v1::ReceiptPhase::Completed as i32));

        let cancel = daemon
            .submit(
                &owner,
                v1::CancelUpdateRequest {
                    meta: meta(),
                    version: None,
                },
            )
            .await
            .expect("CancelUpdate receipt");
        assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));

        daemon.shutdown();
    }
}
