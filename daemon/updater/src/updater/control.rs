// SPDX-License-Identifier: AGPL-3.0-only
//! Owner-only `UpdateService` control handlers, durable state persistence in SQLite `meta`,
//! post-commit intent dispatch, candidate-identity background auto-staging, cryptographically
//! verified desktop handoff claims, and daemon activation handoff to `updater::activate`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use crate::error::{DaemonError, Rejection, invalid, issue, not_found, revision_conflict};
use crate::file_lock::HeldFileLock;
use crate::storage::{self, Accepted, DATABASE_FILE, Decision, Tx};
use crate::updater::activate::{self, ActivationPlan};
use crate::updater::manifest::{
    MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, RELEASE_SIGNING_PUBLIC_KEY_B64URL,
    ReleaseManifest, TargetArtifact, VerifiedManifest, current_target, parse_verifying_key,
    validate_safe_version, validate_update_url, verify_manifest_with,
};
use crate::updater::stage::{
    DEFAULT_CHUNK_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, MAX_METADATA_BYTES, StagePolicy, StageProgress,
    UPDATES_DIR_NAME, atomic_write_secure_file, ensure_secure_dir, fsync_dir,
    read_file_bounded_nofollow_sync, reject_if_symlink, verify_staged_update_sync,
};

/// All `UpdateService` RPCs are implemented; none remain pending.
pub const PENDING_RPCS: &[&str] = &[];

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
            guard.pending_dispatches.values().cloned().collect()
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

/// Reads and cryptographically verifies the pending desktop-only update handoff record
/// against the release verifying key and installed desktop version floor, recovering from the
/// committed SQLite intent if a prior publication or claim was interrupted.
pub async fn read_desktop_handoff_with(
    state_dir: &Path,
    options: &DesktopHandoffVerifyOptions<'_>,
) -> Result<Option<DesktopHandoffRecord>, DaemonError> {
    wait_for_post_commit(state_dir).await;
    let state_dir = state_dir.to_path_buf();
    let opts = OwnedVerifyOptions::from(options);
    run_blocking("desktop handoff read", move || {
        let db_path = state_dir.join(DATABASE_FILE);
        if !handoff_state_exists(&state_dir, &db_path)? {
            return Ok(None);
        }
        let (expected_id, raw) = {
            let _lock = acquire_desktop_handoff_lock(&state_dir)?;
            let ReconciledHandoff::Pending(expected_id) =
                recover_pending_desktop_handoff_locked(&state_dir, &db_path)?
            else {
                return Ok(None);
            };
            let path = desktop_handoff_path(&state_dir);
            reject_if_symlink(&path)?;
            (
                expected_id,
                read_file_bounded_nofollow_sync(&path, MAX_METADATA_BYTES)?,
            )
        };
        // Archive verification runs unlocked so it never stalls other handoff readers.
        let record = parse_expected_handoff(&raw, &expected_id)?;
        verify_desktop_handoff_record_sync(&state_dir, &record, &opts.borrow())?;
        Ok(Some(record))
    })
    .await
}

/// Convenience wrapper for [`read_desktop_handoff_with`] using the embedded key / runtime overrides.
pub async fn read_desktop_handoff(
    state_dir: &Path,
) -> Result<Option<DesktopHandoffRecord>, DaemonError> {
    let opts = default_verify_options(state_dir)?;
    read_desktop_handoff_with(state_dir, &opts.borrow()).await
}

/// Exclusively claims and cryptographically verifies the pending desktop-only handoff. The claim
/// stays flocked until [`DesktopHandoffClaim::complete`] records it consumed after the swap; a
/// claim dropped by a crashed supervisor is swept and the same `update_id` is re-offered.
pub async fn claim_desktop_handoff_with(
    state_dir: &Path,
    options: &DesktopHandoffVerifyOptions<'_>,
) -> Result<Option<DesktopHandoffClaim>, DaemonError> {
    wait_for_post_commit(state_dir).await;
    let state_dir = state_dir.to_path_buf();
    let opts = OwnedVerifyOptions::from(options);
    run_blocking("desktop handoff claim", move || {
        let updates_dir = state_dir.join(UPDATES_DIR_NAME);
        let db_path = state_dir.join(DATABASE_FILE);
        if !handoff_state_exists(&state_dir, &db_path)? {
            return Ok(None);
        }
        // Renaming into a flocked claim gives this consumer exclusive ownership while it verifies unlocked.
        let (expected_id, claim, raw) = {
            let _lock = acquire_desktop_handoff_lock(&state_dir)?;
            let ReconciledHandoff::Pending(expected_id) =
                recover_pending_desktop_handoff_locked(&state_dir, &db_path)?
            else {
                return Ok(None);
            };
            let handoff_path = desktop_handoff_path(&state_dir);
            reject_if_symlink(&handoff_path)?;
            let claim_path = updates_dir.join(format!(
                "{DESKTOP_HANDOFF_CLAIM_PREFIX}{}",
                uuid::Uuid::now_v7()
            ));
            std::fs::rename(&handoff_path, &claim_path)?;
            fsync_dir(&updates_dir)?;
            let claim = HandoffClaim::hold(claim_path)?;
            let raw = claim.read_bounded();
            (expected_id, claim, raw)
        };

        let verified = raw.and_then(|raw| {
            let record = parse_expected_handoff(&raw, &expected_id)?;
            verify_desktop_handoff_record_sync(&state_dir, &record, &opts.borrow())?;
            Ok(record)
        });
        match verified {
            Ok(record) => Ok(Some(DesktopHandoffClaim {
                record,
                claim,
                state_dir,
            })),
            Err(err) => {
                // No consumed id is recorded, so recovery re-materializes the committed handoff.
                let _lock = acquire_desktop_handoff_lock(&state_dir)?;
                claim.release_locked(&updates_dir)?;
                Err(err)
            }
        }
    })
    .await
}

/// Convenience wrapper for [`claim_desktop_handoff_with`] using the embedded key / runtime overrides.
pub async fn claim_desktop_handoff(
    state_dir: &Path,
) -> Result<Option<DesktopHandoffClaim>, DaemonError> {
    let opts = default_verify_options(state_dir)?;
    claim_desktop_handoff_with(state_dir, &opts.borrow()).await
}

/// A verified desktop handoff held exclusively by one supervisor until it swaps the binary.
#[derive(Debug)]
pub struct DesktopHandoffClaim {
    record: DesktopHandoffRecord,
    claim: HandoffClaim,
    state_dir: PathBuf,
}

impl DesktopHandoffClaim {
    pub fn record(&self) -> &DesktopHandoffRecord {
        &self.record
    }

    /// Records the handoff consumed once the swap is durable, so it is never offered again.
    pub async fn complete(self) -> Result<DesktopHandoffRecord, DaemonError> {
        run_blocking("desktop handoff complete", move || {
            let _lock = acquire_desktop_handoff_lock(&self.state_dir)?;
            record_consumed_handoff_id_locked(&self.state_dir, &self.record.update_id)?;
            self.claim
                .release_locked(&self.state_dir.join(UPDATES_DIR_NAME))?;
            Ok(self.record)
        })
        .await
    }

    /// Releases the claim without consuming it, so recovery re-offers the same handoff at once.
    pub async fn abort(self) -> Result<(), DaemonError> {
        run_blocking("desktop handoff abort", move || {
            let _lock = acquire_desktop_handoff_lock(&self.state_dir)?;
            self.claim
                .release_locked(&self.state_dir.join(UPDATES_DIR_NAME))
        })
        .await
    }

    /// Records a non-transient swap failure the daemon settles to `UpdatePhase::Failed`; never re-offered.
    pub async fn fail(self, error: &str) -> Result<(), DaemonError> {
        let failure = DesktopHandoffFailure {
            update_id: self.record.update_id.clone(),
            error: error.to_owned(),
        };
        run_blocking("desktop handoff fail", move || {
            let updates_dir = self.state_dir.join(UPDATES_DIR_NAME);
            let _lock = acquire_desktop_handoff_lock(&self.state_dir)?;
            atomic_write_secure_file(
                &updates_dir.join(DESKTOP_HANDOFF_FAILED_FILE),
                &serde_json::to_vec(&failure)?,
            )?;
            self.claim.release_locked(&updates_dir)
        })
        .await
    }
}

/// Recovers a desktop that swapped to `installed_version` but crashed before completing its claim:
/// records the committed pending handoff consumed and returns its `update_id`.
pub async fn complete_desktop_handoff_if_installed(
    state_dir: &Path,
    installed_version: &str,
) -> Result<Option<String>, DaemonError> {
    wait_for_post_commit(state_dir).await;
    let state_dir = state_dir.to_path_buf();
    let installed_version = installed_version.to_owned();
    run_blocking("desktop handoff install recovery", move || {
        let updates_dir = state_dir.join(UPDATES_DIR_NAME);
        let db_path = state_dir.join(DATABASE_FILE);
        if !handoff_state_exists(&state_dir, &db_path)? {
            return Ok(None);
        }
        let _lock = acquire_desktop_handoff_lock(&state_dir)?;
        let ReconciledHandoff::Pending(expected_id) =
            recover_pending_desktop_handoff_locked(&state_dir, &db_path)?
        else {
            return Ok(None);
        };
        let installed = read_committed_state_from_path(&db_path)?
            .pending_desktop_handoff
            .is_some_and(|h| h.update_id == expected_id && h.version == installed_version);
        if !installed {
            return Ok(None);
        }
        record_consumed_handoff_id_locked(&state_dir, &expected_id)?;
        remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE)?;
        Ok(Some(expected_id))
    })
    .await
}

async fn run_blocking<R: Send + 'static>(
    what: &'static str,
    op: impl FnOnce() -> Result<R, DaemonError> + Send + 'static,
) -> Result<R, DaemonError> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|err| DaemonError::Invalid(format!("{what} task failed: {err}")))?
}

/// Whether there is any updater state to reconcile; never creates `updates/` for a fresh install.
fn handoff_state_exists(state_dir: &Path, db_path: &Path) -> Result<bool, DaemonError> {
    let updates_dir = state_dir.join(UPDATES_DIR_NAME);
    if !updates_dir.exists() && !db_path.exists() {
        return Ok(false);
    }
    reject_if_symlink(&updates_dir)?;
    Ok(true)
}

struct OwnedVerifyOptions {
    public_key_b64url: String,
    current_desktop_version: String,
    current_schema_version: u32,
    target: String,
    allow_http_loopback: bool,
}

impl OwnedVerifyOptions {
    fn borrow(&self) -> DesktopHandoffVerifyOptions<'_> {
        DesktopHandoffVerifyOptions {
            public_key_b64url: &self.public_key_b64url,
            current_desktop_version: &self.current_desktop_version,
            current_schema_version: self.current_schema_version,
            target: &self.target,
            allow_http_loopback: self.allow_http_loopback,
        }
    }
}

impl From<&DesktopHandoffVerifyOptions<'_>> for OwnedVerifyOptions {
    fn from(options: &DesktopHandoffVerifyOptions<'_>) -> Self {
        Self {
            public_key_b64url: options.public_key_b64url.to_owned(),
            current_desktop_version: options.current_desktop_version.to_owned(),
            current_schema_version: options.current_schema_version,
            target: options.target.to_owned(),
            allow_http_loopback: options.allow_http_loopback,
        }
    }
}

fn default_verify_options(state_dir: &Path) -> Result<OwnedVerifyOptions, DaemonError> {
    let overrides = effective_overrides(state_dir);
    Ok(OwnedVerifyOptions {
        public_key_b64url: overrides
            .public_key_b64url
            .clone()
            .unwrap_or_else(|| RELEASE_SIGNING_PUBLIC_KEY_B64URL.to_owned()),
        current_desktop_version: current_version_for(&overrides).to_owned(),
        current_schema_version: 1,
        target: current_target_for(&overrides)?,
        allow_http_loopback: overrides.allow_http_loopback,
    })
}

/// Parses a handoff and binds it to the committed `update_id` reconciliation just confirmed.
fn parse_expected_handoff(
    raw: &[u8],
    expected_id: &str,
) -> Result<DesktopHandoffRecord, DaemonError> {
    let record: DesktopHandoffRecord = serde_json::from_slice(raw).map_err(|err| {
        DaemonError::QuarantineRejected(format!("corrupt desktop handoff record: {err}"))
    })?;
    if record.update_id != expected_id {
        return Err(DaemonError::QuarantineRejected(format!(
            "desktop handoff {} does not match committed update {expected_id}",
            record.update_id
        )));
    }
    Ok(record)
}

#[doc(hidden)]
pub fn acquire_desktop_handoff_lock(state_dir: &Path) -> Result<HeldFileLock, DaemonError> {
    Ok(HeldFileLock::exclusive(open_desktop_handoff_lock_file(
        state_dir,
    )?)?)
}

/// The handoff lock if it is free right now; `None` while another reader or claimer holds it.
#[doc(hidden)]
pub fn try_acquire_desktop_handoff_lock(
    state_dir: &Path,
) -> Result<Option<HeldFileLock>, DaemonError> {
    Ok(HeldFileLock::try_exclusive(open_desktop_handoff_lock_file(state_dir)?)?.ok())
}

fn open_desktop_handoff_lock_file(state_dir: &Path) -> Result<std::fs::File, DaemonError> {
    let updates_dir = state_dir.join(UPDATES_DIR_NAME);
    ensure_secure_dir(&updates_dir)?;
    let lock_path = updates_dir.join(DESKTOP_HANDOFF_LOCK_FILE);
    reject_if_symlink(&lock_path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    Ok(opts.open(&lock_path)?)
}

/// Reads a JSON handoff marker; only a missing file is `None`, anything unreadable fails closed.
#[doc(hidden)]
pub fn read_handoff_marker_locked<T: serde::de::DeserializeOwned>(
    updates_dir: &Path,
    name: &str,
) -> Result<Option<T>, DaemonError> {
    match read_file_bounded_nofollow_sync(&updates_dir.join(name), MAX_METADATA_BYTES) {
        Ok(raw) => serde_json::from_slice(&raw).map(Some).map_err(|err| {
            DaemonError::QuarantineRejected(format!("corrupt desktop handoff marker {name}: {err}"))
        }),
        Err(DaemonError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[doc(hidden)]
pub fn remove_handoff_file_locked(updates_dir: &Path, name: &str) -> Result<(), DaemonError> {
    let path = updates_dir.join(name);
    reject_if_symlink(&path)?;
    match std::fs::remove_file(&path) {
        Ok(()) => fsync_dir(updates_dir),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn read_consumed_handoff_ids_locked(state_dir: &Path) -> Result<Vec<String>, DaemonError> {
    Ok(read_handoff_marker_locked(
        &state_dir.join(UPDATES_DIR_NAME),
        DESKTOP_HANDOFF_CONSUMED_FILE,
    )?
    .unwrap_or_default())
}

fn record_consumed_handoff_id_locked(state_dir: &Path, update_id: &str) -> Result<(), DaemonError> {
    let mut ids = read_consumed_handoff_ids_locked(state_dir)?;
    if !ids.iter().any(|existing| existing == update_id) {
        ids.push(update_id.to_owned());
        if ids.len() > MAX_CONSUMED_HANDOFF_IDS {
            let drain = ids.len() - MAX_CONSUMED_HANDOFF_IDS;
            ids.drain(..drain);
        }
    }
    let encoded = serde_json::to_vec(&ids)?;
    let path = state_dir
        .join(UPDATES_DIR_NAME)
        .join(DESKTOP_HANDOFF_CONSUMED_FILE);
    atomic_write_secure_file(&path, &encoded)
}

/// A claimed handoff file whose OS lock marks its consumer as alive while it verifies and swaps.
#[derive(Debug)]
struct HandoffClaim {
    path: PathBuf,
    lock: Option<HeldFileLock>,
}

impl HandoffClaim {
    /// Locks a claim just renamed under the handoff lock, so no recovery can see it unlocked first.
    fn hold(path: PathBuf) -> Result<Self, DaemonError> {
        let held = open_claim_file(&path).and_then(|file| {
            HeldFileLock::try_exclusive(file)?.map_err(|_| {
                DaemonError::Invalid("a fresh desktop handoff claim is already locked".into())
            })
        });
        match held {
            Ok(lock) => Ok(Self {
                path,
                lock: Some(lock),
            }),
            Err(err) => {
                let _ = std::fs::remove_file(&path);
                Err(err)
            }
        }
    }

    /// Reads through the locked handle, which Windows byte-range locks require.
    fn read_bounded(&self) -> Result<Vec<u8>, DaemonError> {
        use std::io::Read;
        let file: &std::fs::File = self
            .lock
            .as_ref()
            .ok_or_else(|| DaemonError::Invalid("desktop handoff claim was released".into()))?;
        let mut raw = Vec::new();
        file.take(MAX_METADATA_BYTES + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_METADATA_BYTES {
            return Err(DaemonError::QuarantineRejected(
                "desktop handoff record exceeds its size bound".into(),
            ));
        }
        Ok(raw)
    }

    /// Removes the claim; the caller holds the handoff lock so no recovery observes the gap.
    fn release_locked(mut self, updates_dir: &Path) -> Result<(), DaemonError> {
        drop(self.lock.take());
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        fsync_dir(updates_dir)
    }
}

fn open_claim_file(path: &Path) -> Result<std::fs::File, DaemonError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    Ok(opts.open(path)?)
}

/// Removes claims whose consumer died and returns the update ids of claims still held (`None` if unreadable).
fn sweep_handoff_claims_locked(updates_dir: &Path) -> Result<Vec<Option<String>>, DaemonError> {
    let entries = match std::fs::read_dir(updates_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut live = Vec::new();
    let mut removed = false;
    for entry in entries {
        let entry = entry?;
        let is_claim = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(DESKTOP_HANDOFF_CLAIM_PREFIX));
        if !is_claim {
            continue;
        }
        let path = entry.path();
        let file = match open_claim_file(&path) {
            Ok(file) => file,
            Err(DaemonError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if let Ok(lock) = HeldFileLock::try_exclusive(file)? {
            drop(lock);
            std::fs::remove_file(&path)?;
            removed = true;
            continue;
        }
        live.push(
            read_file_bounded_nofollow_sync(&path, MAX_METADATA_BYTES)
                .ok()
                .and_then(|raw| serde_json::from_slice::<DesktopHandoffRecord>(&raw).ok())
                .map(|record| record.update_id),
        );
    }
    if removed {
        fsync_dir(updates_dir)?;
    }
    Ok(live)
}

/// Whether `updates/` holds any handoff file, claim or failure marker that reconciliation must settle.
#[doc(hidden)]
pub fn handoff_artifacts_present(updates_dir: &Path) -> bool {
    std::fs::read_dir(updates_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name == DESKTOP_HANDOFF_FILE
                    || name == DESKTOP_HANDOFF_FAILED_FILE
                    || name.starts_with(DESKTOP_HANDOFF_CLAIM_PREFIX)
            })
        })
    })
}

/// Written by the desktop supervisor under the handoff lock when a swap fails non-transiently.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DesktopHandoffFailure {
    update_id: String,
    error: String,
}

/// Where the committed desktop handoff stands after reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum ReconciledHandoff {
    NoPending,
    /// A live supervisor claim holds the committed handoff.
    InFlight,
    /// The supervisor completed the swap; the daemon has not settled it yet.
    AlreadyConsumed(String),
    /// The supervisor reported a non-transient swap failure the daemon has not settled yet.
    Failed {
        update_id: String,
        error: String,
    },
    /// `desktop-handoff.json` is on disk for this committed `update_id`.
    Pending(String),
}

/// Reconciles `$STATE_DIR/updates/desktop-handoff.json` against the committed SQLite intent,
/// failing closed on any unreadable state, and clears the now-obsolete publish failure.
#[doc(hidden)]
pub fn recover_pending_desktop_handoff_locked(
    state_dir: &Path,
    db_path: &Path,
) -> Result<ReconciledHandoff, DaemonError> {
    let reconciled = reconcile_desktop_handoff_locked(state_dir, db_path)?;
    runtime_for(state_dir).inner.lock().handoff_publish_error = None;
    Ok(reconciled)
}

/// Sweeps dead claims, removes stale files when nothing is pending or the pending handoff was
/// consumed or failed, replaces superseded files, and materializes a missing handoff while leaving
/// a same-`update_id` file intact for tamper verification.
fn reconcile_desktop_handoff_locked(
    state_dir: &Path,
    db_path: &Path,
) -> Result<ReconciledHandoff, DaemonError> {
    let updates_dir = state_dir.join(UPDATES_DIR_NAME);
    let live_claims = sweep_handoff_claims_locked(&updates_dir)?;

    let committed = if db_path.is_file() {
        read_committed_state_from_path(db_path)?.pending_desktop_handoff
    } else {
        None
    };
    let Some(record) = committed else {
        remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE)?;
        remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FAILED_FILE)?;
        return Ok(ReconciledHandoff::NoPending);
    };

    let in_flight = live_claims
        .iter()
        .any(|claim| claim.as_deref().is_none_or(|id| id == record.update_id));
    if in_flight {
        return Ok(ReconciledHandoff::InFlight);
    }
    if read_consumed_handoff_ids_locked(state_dir)?.contains(&record.update_id) {
        remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE)?;
        return Ok(ReconciledHandoff::AlreadyConsumed(record.update_id));
    }
    match read_handoff_marker_locked::<DesktopHandoffFailure>(
        &updates_dir,
        DESKTOP_HANDOFF_FAILED_FILE,
    )? {
        Some(failure) if failure.update_id == record.update_id => {
            remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE)?;
            return Ok(ReconciledHandoff::Failed {
                update_id: failure.update_id,
                error: failure.error,
            });
        }
        Some(_) => remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FAILED_FILE)?,
        None => {}
    }

    let handoff_path = desktop_handoff_path(state_dir);
    reject_if_symlink(&handoff_path)?;
    let current = match read_file_bounded_nofollow_sync(&handoff_path, MAX_METADATA_BYTES) {
        // An unparseable same-path file is kept so verification rejects it rather than masking tamper.
        Ok(raw) => serde_json::from_slice::<DesktopHandoffRecord>(&raw)
            .map_or(true, |existing| existing.update_id == record.update_id),
        Err(DaemonError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    if !current {
        atomic_write_secure_file(&handoff_path, &serde_json::to_vec_pretty(&record)?)?;
    }
    Ok(ReconciledHandoff::Pending(record.update_id))
}

/// The `ApplyUpdate` receipt a desktop apply settles once the supervisor reports its outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc(hidden)]
pub struct PendingUpdateReceipt {
    actor: String,
    device_id: String,
    client_request_id: String,
    target_bytes: Vec<u8>,
}

fn pending_update_receipt(tx: &Tx, meta: Option<&v1::CommandMeta>) -> PendingUpdateReceipt {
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
fn settle_dropped_desktop_receipt(tx: &mut Tx, state: &mut PersistedUpdateState) {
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

fn verify_desktop_handoff_record_sync(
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

fn desktop_handoff_path(state_dir: &Path) -> PathBuf {
    state_dir.join(UPDATES_DIR_NAME).join(DESKTOP_HANDOFF_FILE)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[doc(hidden)]
pub struct CandidateIdentity {
    version: String,
    source_sha: String,
    min_schema_version: u32,
    target: String,
    sha256: String,
    size_bytes: u64,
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
    changelog: String,
    url: String,
    signed_manifest_json: String,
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
        }
    }
}

#[doc(hidden)]
pub struct ActiveStageHandle {
    id: u64,
    #[doc(hidden)]
    pub identity: CandidateIdentity,
    #[doc(hidden)]
    pub cancel_epoch: u64,
    #[doc(hidden)]
    pub progress_rx: watch::Receiver<StageProgress>,
    cancel_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct CompletedBackgroundStage {
    #[doc(hidden)]
    pub identity: CandidateIdentity,
    #[doc(hidden)]
    pub cancel_epoch: u64,
    #[doc(hidden)]
    pub outcome: Result<PersistedCandidate, String>,
}

#[derive(Default)]
#[doc(hidden)]
pub struct RuntimeInner {
    next_stage_id: u64,
    next_dispatch_id: u64,
    #[doc(hidden)]
    pub active_stage: Option<ActiveStageHandle>,
    #[doc(hidden)]
    pub completed_background: Option<CompletedBackgroundStage>,
    pending_dispatches: HashMap<u64, watch::Receiver<bool>>,
    dispatched_activations: HashSet<String>,
    auto_check_requests: HashSet<String>,
    #[doc(hidden)]
    pub last_error_overlay: Option<(u64, String)>,
    /// `(revision, update_id, message)` of a failed handoff publish, until reconciliation repairs it.
    #[doc(hidden)]
    pub handoff_publish_error: Option<(u64, String, String)>,
    overrides: Option<UpdaterRuntimeOverrides>,
}

#[doc(hidden)]
pub struct UpdaterRuntime {
    #[doc(hidden)]
    pub inner: Mutex<RuntimeInner>,
}

#[doc(hidden)]
pub struct ActiveStageGuard {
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

#[doc(hidden)]
pub struct PendingDispatchGuard {
    runtime: Arc<UpdaterRuntime>,
    id: u64,
    done_tx: watch::Sender<bool>,
}

impl Drop for PendingDispatchGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.runtime.inner.lock();
            guard.pending_dispatches.remove(&self.id);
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

#[doc(hidden)]
pub fn runtime_for(state_dir: &Path) -> Arc<UpdaterRuntime> {
    runtime_for_key(&runtime_key(state_dir))
}

#[doc(hidden)]
pub fn effective_overrides(state_dir: &Path) -> UpdaterRuntimeOverrides {
    runtime_for(state_dir)
        .inner
        .lock()
        .overrides
        .clone()
        .unwrap_or_default()
}

#[doc(hidden)]
pub fn record_runtime_error(state_dir: &Path, base_revision: u64, message: impl Into<String>) {
    runtime_for(state_dir).inner.lock().last_error_overlay = Some((base_revision, message.into()));
}

#[doc(hidden)]
pub fn clear_error_overlay(state_dir: &Path) {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    guard.last_error_overlay = None;
    guard.handoff_publish_error = None;
}

/// Keeps the publish error of a handoff that is still pending, so its retry stays visible.
fn clear_runtime_stage_state(state_dir: &Path, pending_handoff_id: Option<&str>) {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    guard.last_error_overlay = None;
    guard.completed_background = None;
    if guard
        .handoff_publish_error
        .as_ref()
        .is_none_or(|(_, id, _)| Some(id.as_str()) != pending_handoff_id)
    {
        guard.handoff_publish_error = None;
    }
}

/// Recorded while holding the handoff lock, so a reconciliation that repairs the handoff always clears it.
#[doc(hidden)]
pub fn record_handoff_publish_error(
    state_dir: &Path,
    committed_rev: u64,
    update_id: &str,
    message: String,
) {
    runtime_for(state_dir).inner.lock().handoff_publish_error =
        Some((committed_rev, update_id.to_owned(), message));
}

/// Publishes a committed desktop handoff unless it was already consumed or superseded, recording any failure under the lock.
#[doc(hidden)]
pub fn publish_desktop_handoff(
    state_dir: &Path,
    db_path: &Path,
    committed_rev: u64,
    record: &DesktopHandoffRecord,
) {
    let lock = match acquire_desktop_handoff_lock(state_dir) {
        Ok(lock) => lock,
        Err(err) => {
            record_handoff_publish_error(
                state_dir,
                committed_rev,
                &record.update_id,
                format!("desktop handoff publish failed (recoverable): {err}"),
            );
            return;
        }
    };
    // Re-checked under the lock so a slower publish can never overwrite a superseding handoff.
    let published = read_committed_state_from_path(db_path).and_then(|committed| {
        let still_pending = committed
            .pending_desktop_handoff
            .is_some_and(|h| h.update_id == record.update_id);
        if !still_pending
            || read_consumed_handoff_ids_locked(state_dir)?.contains(&record.update_id)
        {
            return Ok(());
        }
        atomic_write_secure_file(
            &desktop_handoff_path(state_dir),
            &serde_json::to_vec_pretty(record)?,
        )
    });
    if let Err(err) = published {
        record_handoff_publish_error(
            state_dir,
            committed_rev,
            &record.update_id,
            format!("desktop handoff publish failed (recoverable): {err}"),
        );
    }
    drop(lock);
}

#[doc(hidden)]
pub fn read_persisted_state(sql: &Connection) -> Result<PersistedUpdateState, DaemonError> {
    match storage::read_meta(sql, UPDATER_STATE_META_KEY)? {
        Some(raw) => serde_json::from_str(&raw).map_err(DaemonError::from),
        None => Ok(PersistedUpdateState::default()),
    }
}

#[doc(hidden)]
pub fn read_committed_state_from_path(db_path: &Path) -> Result<PersistedUpdateState, DaemonError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    read_persisted_state(&conn)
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
pub fn stage_policy_for(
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

#[doc(hidden)]
pub fn try_begin_stage(
    state_dir: &Path,
    identity: CandidateIdentity,
    cancel_epoch: u64,
) -> Result<StageLease, Option<watch::Receiver<bool>>> {
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    if let Some(existing) = guard.active_stage.as_ref() {
        if existing.identity == identity && existing.cancel_epoch == cancel_epoch {
            return Err(Some(existing.done_rx.clone()));
        }
        return Err(None);
    }
    guard.next_stage_id += 1;
    let id = guard.next_stage_id;
    let (progress_tx, progress_rx) = watch::channel(StageProgress {
        downloaded_bytes: 0,
        total_bytes: identity.size_bytes,
    });
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (done_tx, done_rx) = watch::channel(false);
    guard.active_stage = Some(ActiveStageHandle {
        id,
        identity,
        cancel_epoch,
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

#[doc(hidden)]
pub async fn cancel_active_stage(state_dir: &Path, target_version: Option<&str>) -> Option<String> {
    let active = {
        let rt = runtime_for(state_dir);
        let guard = rt.inner.lock();
        guard.active_stage.as_ref().and_then(|s| {
            if target_version.is_none_or(|v| v == s.identity.version) {
                Some((
                    s.identity.version.clone(),
                    s.cancel_tx.clone(),
                    s.done_rx.clone(),
                ))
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

/// Post-commit job dispatched strictly after `writer.command_checked` releases `store.state`'s
/// write lock (after `sql.commit()`) AND a read-only SQLite probe confirms the committed state.
#[doc(hidden)]
pub enum PostCommitJob {
    PublishDesktopHandoff {
        committed_rev: u64,
        record: DesktopHandoffRecord,
    },
    CleanupCancel {
        committed_rev: u64,
        target_version: Option<String>,
        versions_to_clean: Vec<String>,
    },
    StartBackgroundStage {
        committed_rev: u64,
        cancel_epoch: u64,
        verified: Box<VerifiedManifest>,
        candidate: PersistedCandidate,
        overrides: UpdaterRuntimeOverrides,
    },
}

#[doc(hidden)]
pub struct PostCommitArm {
    #[doc(hidden)]
    pub state_dir: PathBuf,
    #[doc(hidden)]
    pub tx: oneshot::Sender<(PostCommitJob, PendingDispatchGuard)>,
}

impl PostCommitArm {
    fn arm(self, job: PostCommitJob) {
        let rt = runtime_for(&self.state_dir);
        let (done_tx, done_rx) = watch::channel(false);
        let id = {
            let mut guard = rt.inner.lock();
            guard.next_dispatch_id += 1;
            let id = guard.next_dispatch_id;
            guard.pending_dispatches.insert(id, done_rx);
            id
        };
        let dispatch_guard = PendingDispatchGuard {
            runtime: rt,
            id,
            done_tx,
        };
        let _ = self.tx.send((job, dispatch_guard));
    }
}

#[doc(hidden)]
pub async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[doc(hidden)]
pub struct AdmittedUpdateOp(#[doc(hidden)] pub AdmittedUpdateOpKind);

#[doc(hidden)]
pub enum AdmittedUpdateOpKind {
    Replay,
    Rejected(Rejection),
    CheckUpToDate {
        state_dir: PathBuf,
    },
    CheckAvailable {
        state_dir: PathBuf,
        verified: Box<VerifiedManifest>,
        candidate: PersistedCandidate,
        overrides: UpdaterRuntimeOverrides,
        already_staged: bool,
        post_commit: PostCommitArm,
    },
    StageCompleted {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        size_bytes: u64,
        cancel_epoch: u64,
    },
    ApplyDesktopReady {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        artifact_path: PathBuf,
        post_commit: PostCommitArm,
    },
    ApplyDaemonReady {
        state_dir: PathBuf,
        candidate: PersistedCandidate,
        drain_mode: i32,
        grace_secs: u32,
    },
    CancelReady {
        state_dir: PathBuf,
        cancelled_version: Option<String>,
        post_commit: PostCommitArm,
    },
    PolicyUpdated {
        state_dir: PathBuf,
        policy: PersistedPolicy,
    },
}

#[doc(hidden)]
pub fn check_for_update(
    tx: &mut Tx,
    request: &v1::CheckForUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    let state_dir = match &admitted.0 {
        AdmittedUpdateOpKind::CheckUpToDate { state_dir }
        | AdmittedUpdateOpKind::CheckAvailable { state_dir, .. } => Some(state_dir.clone()),
        _ => None,
    };
    if let Some(state_dir) = state_dir {
        // The owner may have disabled auto-check, or an update started, while the manifest fetch was in flight.
        if is_auto_check_request(&state_dir, request.meta.as_ref()) && !auto_check_allowed(&state) {
            return Err(issue(IssueCode::GateBlocked));
        }
        if update_in_flight(&state) {
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());
            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            return Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "current", state.revision)),
            ));
        }
    }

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
            clear_error_overlay(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "current", state.revision)),
            ))
        }
        AdmittedUpdateOpKind::CheckAvailable {
            state_dir,
            verified,
            candidate,
            overrides,
            already_staged,
            post_commit,
        } => {
            let version = candidate.version.clone();
            let identity = candidate.identity();
            let cancel_epoch = state.cancel_epoch;

            // Preserve matching in-flight or already-completed background staging across repeated checks.
            let (same_stage_active, same_bg_completed) = {
                let rt = runtime_for(&state_dir);
                let guard = rt.inner.lock();
                let active = guard
                    .active_stage
                    .as_ref()
                    .is_some_and(|s| s.identity == identity && s.cancel_epoch == cancel_epoch);
                let completed = guard.completed_background.as_ref().is_some_and(|bg| {
                    bg.identity == identity && bg.cancel_epoch == cancel_epoch && bg.outcome.is_ok()
                });
                (active, completed)
            };

            state.available = Some(candidate.clone());
            state.last_error = None;
            state.last_checked_at_ms = Some(tx.now.timestamp_millis());

            let should_arm_background = if already_staged || same_bg_completed {
                state.phase = v1::UpdatePhase::Staged as i32;
                state.staged = Some(candidate.clone());
                state.progress = Some(PersistedProgress {
                    downloaded_bytes: candidate.size_bytes,
                    total_bytes: candidate.size_bytes,
                });
                false
            } else if same_stage_active {
                state.phase = v1::UpdatePhase::Staging as i32;
                false
            } else if state.policy.auto_stage {
                state.phase = v1::UpdatePhase::Staging as i32;
                state.progress = Some(PersistedProgress {
                    downloaded_bytes: 0,
                    total_bytes: candidate.size_bytes,
                });
                true
            } else {
                state.phase = v1::UpdatePhase::Available as i32;
                state.progress = None;
                false
            };

            state.revision += 1;
            write_persisted_state(tx.sql, &state)?;
            clear_error_overlay(&state_dir);

            if should_arm_background {
                post_commit.arm(PostCommitJob::StartBackgroundStage {
                    committed_rev: state.revision,
                    cancel_epoch,
                    verified,
                    candidate,
                    overrides,
                });
            }

            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, &version, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn stage_update(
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
            cancel_epoch,
        } => {
            let identity = candidate.identity();
            let still_live = state.cancel_epoch == cancel_epoch
                && (state
                    .available
                    .as_ref()
                    .is_some_and(|c| c.identity() == identity)
                    || state
                        .staged
                        .as_ref()
                        .is_some_and(|c| c.identity() == identity));
            if !still_live {
                return Err(not_found());
            }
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
            clear_error_overlay(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, &version, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn apply_update(
    tx: &mut Tx,
    request: &v1::ApplyUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::ApplyDesktopReady {
            state_dir,
            candidate,
            artifact_path,
            post_commit,
        } => {
            let version_matches = state
                .staged
                .as_ref()
                .is_some_and(|c| c.identity() == candidate.identity())
                || state
                    .available
                    .as_ref()
                    .is_some_and(|c| c.identity() == candidate.identity());
            if !version_matches {
                return Err(not_found());
            }
            refuse_if_daemon_activation_in_progress(&state_dir, &state)?;
            let update_id = format!("upd-{}", uuid::Uuid::now_v7());
            let record = DesktopHandoffRecord {
                schema_version: DESKTOP_HANDOFF_SCHEMA_VERSION,
                update_id: update_id.clone(),
                version: candidate.version.clone(),
                source_sha: candidate.source_sha.clone(),
                min_schema_version: candidate.min_schema_version,
                target: candidate.target.clone(),
                sha256: candidate.sha256.clone(),
                size_bytes: candidate.size_bytes,
                artifact_path,
                requested_at_ms: tx.now.timestamp_millis(),
                daemon_disruption: false,
                signed_manifest_json: candidate.signed_manifest_json.clone(),
            };
            state.staged = Some(candidate);
            state.phase = v1::UpdatePhase::Applying as i32;
            state.active_update_id = Some(update_id.clone());
            state.pending_target = Some(v1::UpdateApplyTarget::DesktopOnly as i32);
            state.pending_desktop_handoff = None;
            state.pending_daemon_activation = None;
            state.last_error = None;
            state.revision += 1;
            settle_dropped_desktop_receipt(tx, &mut state);
            state.pending_desktop_handoff = Some(record.clone());
            state.pending_desktop_receipt = Some(pending_update_receipt(tx, request.meta.as_ref()));
            write_persisted_state(tx.sql, &state)?;
            clear_error_overlay(&state_dir);

            post_commit.arm(PostCommitJob::PublishDesktopHandoff {
                committed_rev: state.revision,
                record,
            });
            Ok(Accepted::intent(
                state.revision,
                Some(update_ref(tx.env, &update_id, state.revision)),
            ))
        }
        AdmittedUpdateOpKind::ApplyDaemonReady {
            state_dir,
            candidate,
            drain_mode,
            grace_secs,
        } => {
            let version_matches = state
                .staged
                .as_ref()
                .is_some_and(|c| c.identity() == candidate.identity())
                || state
                    .available
                    .as_ref()
                    .is_some_and(|c| c.identity() == candidate.identity());
            if !version_matches {
                return Err(not_found());
            }
            refuse_if_daemon_activation_in_progress(&state_dir, &state)?;
            let update_id = format!("upd-{}", uuid::Uuid::now_v7());
            let pending = PendingDaemonActivation {
                update_id: update_id.clone(),
                version: candidate.version.clone(),
                source_sha: candidate.source_sha.clone(),
                min_schema_version: candidate.min_schema_version,
                target: candidate.target.clone(),
                sha256: candidate.sha256.clone(),
                size_bytes: candidate.size_bytes,
                drain_mode,
                grace_secs,
                requested_at_ms: tx.now.timestamp_millis(),
                signed_manifest_json: candidate.signed_manifest_json.clone(),
            };
            state.staged = Some(candidate);
            state.phase = v1::UpdatePhase::Draining as i32;
            state.active_update_id = Some(update_id.clone());
            state.pending_target = Some(v1::UpdateApplyTarget::Daemon as i32);
            state.pending_desktop_handoff = None;
            state.pending_daemon_activation = Some(pending);
            state.last_error = None;
            state.revision += 1;
            settle_dropped_desktop_receipt(tx, &mut state);
            write_persisted_state(tx.sql, &state)?;
            clear_error_overlay(&state_dir);
            Ok(Accepted::intent(
                state.revision,
                Some(update_ref(tx.env, &update_id, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn cancel_update(
    tx: &mut Tx,
    request: &v1::CancelUpdateRequest,
    admitted: AdmittedUpdateOp,
) -> Decision {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    check_expected_revision(request.meta.as_ref(), state.revision)?;

    match admitted.0 {
        AdmittedUpdateOpKind::Rejected(rej) => Err(rej),
        AdmittedUpdateOpKind::Replay => Err(revision_conflict(state.revision)),
        AdmittedUpdateOpKind::CancelReady {
            state_dir,
            cancelled_version,
            post_commit,
        } => {
            let active_version = {
                let rt = runtime_for(&state_dir);
                let guard = rt.inner.lock();
                guard
                    .active_stage
                    .as_ref()
                    .map(|s| s.identity.version.clone())
            };

            if let Some(requested) = cancelled_version.as_deref() {
                let matches_state = active_version.as_deref() == Some(requested)
                    || state
                        .staged
                        .as_ref()
                        .is_some_and(|c| c.version == requested)
                    || state
                        .available
                        .as_ref()
                        .is_some_and(|c| c.version == requested)
                    || state
                        .pending_desktop_handoff
                        .as_ref()
                        .is_some_and(|h| h.version == requested);
                if !matches_state {
                    return Err(not_found());
                }
            }

            let activation_version = state
                .pending_daemon_activation
                .as_ref()
                .map(|a| a.version.clone());
            let activation_active =
                activation_version.is_some() || state.phase == v1::UpdatePhase::Draining as i32;
            let clears_activation = activation_active
                && cancelled_version
                    .as_deref()
                    .is_none_or(|requested| activation_version.as_deref() == Some(requested));
            if clears_activation {
                refuse_if_daemon_activation_in_progress(&state_dir, &state)?;
            }
            // Cancelling another version must leave the active daemon update, its phase and its epoch intact.
            let keeps_activation = activation_active && !clears_activation;

            let mut versions_to_clean = Vec::new();
            match cancelled_version.as_deref() {
                None => {
                    if let Some(v) = active_version {
                        versions_to_clean.push(v);
                    }
                    if let Some(c) = state.available.take() {
                        versions_to_clean.push(c.version);
                    }
                    if let Some(c) = state.staged.take() {
                        versions_to_clean.push(c.version);
                    }
                    state.pending_desktop_handoff = None;
                    state.pending_daemon_activation = None;
                }
                Some(ver) => {
                    versions_to_clean.push(ver.to_owned());
                    if state.available.as_ref().is_some_and(|c| c.version == ver) {
                        state.available = None;
                    }
                    if state.staged.as_ref().is_some_and(|c| c.version == ver) {
                        state.staged = None;
                    }
                    if state
                        .pending_desktop_handoff
                        .as_ref()
                        .is_some_and(|h| h.version == ver)
                    {
                        state.pending_desktop_handoff = None;
                    }
                    if state
                        .pending_daemon_activation
                        .as_ref()
                        .is_some_and(|a| a.version == ver)
                    {
                        state.pending_daemon_activation = None;
                    }
                }
            }
            versions_to_clean.sort();
            versions_to_clean.dedup();

            // A surviving desktop handoff, like a surviving activation, keeps its update's phase, id and target.
            let keeps_desktop_handoff = state.pending_desktop_handoff.is_some();
            if !keeps_activation && !keeps_desktop_handoff {
                state.phase = v1::UpdatePhase::Idle as i32;
                state.progress = None;
                state.active_update_id = None;
                state.pending_target = None;
                state.last_error = None;
            }
            if !keeps_activation {
                state.cancel_epoch += 1;
            }
            state.revision += 1;
            settle_dropped_desktop_receipt(tx, &mut state);
            write_persisted_state(tx.sql, &state)?;
            clear_runtime_stage_state(
                &state_dir,
                state
                    .pending_desktop_handoff
                    .as_ref()
                    .map(|h| h.update_id.as_str()),
            );

            post_commit.arm(PostCommitJob::CleanupCancel {
                committed_rev: state.revision,
                target_version: cancelled_version.clone(),
                versions_to_clean,
            });

            let id = cancelled_version.as_deref().unwrap_or("active");
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, id, state.revision)),
            ))
        }
        _ => Err(invalid()),
    }
}

#[doc(hidden)]
pub fn set_update_policy(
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
            clear_error_overlay(&state_dir);
            Ok(Accepted::completed(
                state.revision,
                Some(update_ref(tx.env, "policy", state.revision)),
            ))
        }
        _ => Err(invalid()),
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

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests {
    use super::test_support::{
        TempDir, candidate, draining_state, handoff_record, plant_handoff, test_verify_options,
    };
    use super::*;

    #[test]
    fn an_updater_state_missing_any_field_is_refused() {
        let conn = Connection::open_in_memory().expect("db");
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .expect("meta");
        let store = |body: &serde_json::Value| {
            storage::set_meta(&conn, UPDATER_STATE_META_KEY, &body.to_string()).expect("set");
            read_persisted_state(&conn)
        };
        let state = PersistedUpdateState {
            available: Some(candidate("9.0.0")),
            ..draining_state("upd-1")
        };
        let written = serde_json::to_value(&state).expect("json");
        let read = store(&written).expect("a complete state reads");
        assert_eq!(serde_json::to_value(&read).expect("json"), written);
        for pointer in ["", "/policy", "/available"] {
            let object = written.pointer(pointer).and_then(|v| v.as_object());
            for key in object.expect("object").keys() {
                let mut body = written.clone();
                let object = body.pointer_mut(pointer).and_then(|v| v.as_object_mut());
                object.expect("object").remove(key);
                assert!(store(&body).is_err(), "without {pointer}/{key}");
            }
        }
    }

    #[test]
    fn a_cancel_that_committed_first_aborts_a_claimed_dispatch() {
        let state = draining_state("upd-1");
        assert!(activation_still_current(&state, "upd-1", 0));
        let cancelled = PersistedUpdateState {
            cancel_epoch: 1,
            ..draining_state("upd-1")
        };
        assert!(!activation_still_current(&cancelled, "upd-1", 0));
        let cleared = PersistedUpdateState {
            pending_daemon_activation: None,
            ..draining_state("upd-1")
        };
        assert!(!activation_still_current(&cleared, "upd-1", 0));
        assert!(!activation_still_current(&state, "upd-2", 0));
    }

    #[test]
    fn handoff_recovery_skips_live_claims_and_clears_dead_ones() {
        let dir = TempDir::new("claims");
        let updates = dir.0.join(UPDATES_DIR_NAME);
        std::fs::create_dir_all(&updates).expect("updates");
        let write_claim = |name: &str| {
            let path = updates.join(format!("{DESKTOP_HANDOFF_CLAIM_PREFIX}{name}"));
            std::fs::write(
                &path,
                serde_json::to_vec(&handoff_record("upd-1")).expect("json"),
            )
            .expect("claim");
            path
        };
        let live = HandoffClaim::hold(write_claim("live")).expect("hold");
        let dead = write_claim("dead");
        assert_eq!(
            sweep_handoff_claims_locked(&updates).expect("sweep"),
            [Some("upd-1".to_owned())]
        );
        assert!(live.path.exists(), "an in-flight claim is never stolen");
        assert!(!dead.exists(), "a crashed consumer's claim is recovered");
        drop(live.lock);
        assert!(
            sweep_handoff_claims_locked(&updates)
                .expect("sweep")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_missing_database_removes_a_stale_handoff() {
        let dir = TempDir::new("missing-db");
        let handoff = plant_handoff(&dir.0, "upd-m");
        assert!(
            read_desktop_handoff_with(&dir.0, &test_verify_options())
                .await
                .expect("read")
                .is_none()
        );
        assert!(!handoff.exists(), "no committed intent means no handoff");
        assert!(
            claim_desktop_handoff_with(&dir.0, &test_verify_options())
                .await
                .expect("claim")
                .is_none()
        );
    }

    #[test]
    fn a_handoff_for_another_update_is_rejected() {
        let raw = serde_json::to_vec(&handoff_record("upd-other")).expect("json");
        assert!(matches!(
            parse_expected_handoff(&raw, "upd-committed"),
            Err(DaemonError::QuarantineRejected(_))
        ));
        assert_eq!(
            parse_expected_handoff(&raw, "upd-other")
                .expect("matching id")
                .update_id,
            "upd-other"
        );
    }
}
