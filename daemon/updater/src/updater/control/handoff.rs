//! Verified desktop handoff reading, claiming, completion, and reconciliation.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{
    DESKTOP_HANDOFF_CLAIM_PREFIX, DESKTOP_HANDOFF_CONSUMED_FILE, DESKTOP_HANDOFF_FAILED_FILE,
    DESKTOP_HANDOFF_FILE, DESKTOP_HANDOFF_LOCK_FILE, DesktopHandoffRecord,
    DesktopHandoffVerifyOptions, HANDOFF_LOCK_LIMIT, MAX_CONSUMED_HANDOFF_IDS, current_target_for,
    current_version_for, desktop_handoff_path, effective_overrides, read_committed_state_from_path,
    runtime_for, verify_desktop_handoff_record_sync, wait_for_prior_commands,
};
use crate::error::DaemonError;
use crate::file_lock::HeldFileLock;
use crate::storage::DATABASE_FILE;
use crate::updater::manifest::RELEASE_SIGNING_PUBLIC_KEY_B64URL;
use crate::updater::stage::{
    MAX_METADATA_BYTES, UPDATES_DIR_NAME, atomic_write_secure_file, ensure_secure_dir, fsync_dir,
    read_file_bounded_nofollow_sync, reject_if_symlink,
};

/// Reads and cryptographically verifies the pending desktop-only update handoff record
/// against the release verifying key and installed desktop version floor, recovering from the
/// committed SQLite intent if a prior publication or claim was interrupted.
pub async fn read_desktop_handoff_with(
    state_dir: &Path,
    options: &DesktopHandoffVerifyOptions<'_>,
) -> Result<Option<DesktopHandoffRecord>, DaemonError> {
    wait_for_prior_commands(state_dir).await;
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
    wait_for_prior_commands(state_dir).await;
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
    wait_for_prior_commands(state_dir).await;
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
pub(super) fn parse_expected_handoff(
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

/// The handoff lock for post-commit work of the daemon, which no desktop may hold up for longer than a limit.
#[doc(hidden)]
pub fn acquire_desktop_handoff_lock_for_daemon(
    state_dir: &Path,
) -> Result<HeldFileLock, DaemonError> {
    acquire_desktop_handoff_lock_within(state_dir, HANDOFF_LOCK_LIMIT)
}

pub(super) fn acquire_desktop_handoff_lock_within(
    state_dir: &Path,
    limit: Duration,
) -> Result<HeldFileLock, DaemonError> {
    let deadline = std::time::Instant::now() + limit;
    let mut file = open_desktop_handoff_lock_file(state_dir)?;
    loop {
        file = match HeldFileLock::try_exclusive(file)? {
            Ok(lock) => return Ok(lock),
            Err(busy) => busy,
        };
        if std::time::Instant::now() >= deadline {
            return Err(DaemonError::Invalid(format!(
                "the desktop handoff lock is still held after {limit:?}"
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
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

pub(super) fn read_consumed_handoff_ids_locked(
    state_dir: &Path,
) -> Result<Vec<String>, DaemonError> {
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
pub(super) struct HandoffClaim {
    pub(super) path: PathBuf,
    pub(super) lock: Option<HeldFileLock>,
}

impl HandoffClaim {
    /// Locks a claim just renamed under the handoff lock, so no recovery can see it unlocked first.
    pub(super) fn hold(path: PathBuf) -> Result<Self, DaemonError> {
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
pub(super) fn sweep_handoff_claims_locked(
    updates_dir: &Path,
) -> Result<Vec<Option<String>>, DaemonError> {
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
pub(super) struct DesktopHandoffFailure {
    pub(super) update_id: String,
    pub(super) error: String,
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
