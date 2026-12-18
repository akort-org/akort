//! Desktop side of `akortd`'s desktop-only update handoff (`crates/akort-daemon/src/updater/control.rs`):
//! claim the verified record, swap the UI binary with zero daemon disruption, then report consumed or failed.

pub mod extract;
pub mod fsutil;
pub mod json;
pub mod semver;
pub mod sha256;
pub mod swap;

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use akort_client::v1;

use fsutil::{
    atomic_write, create_private_new, fsync_dir, open_regular_nofollow, read_bounded,
    reject_if_symlink, unique_suffix,
};
use json::{DesktopHandoffFailure, DesktopHandoffRecord};
use semver::SemVer;

pub const UPDATES_DIR: &str = "updates";
pub const ARTIFACT_FILE: &str = "artifact.bin";
pub const HANDOFF_FILE: &str = "desktop-handoff.json";
pub const HANDOFF_LOCK_FILE: &str = ".desktop-handoff.lock";
pub const CONSUMED_FILE: &str = ".desktop-handoff.consumed";
pub const CLAIM_PREFIX: &str = ".desktop-handoff.claim.";
pub const FAILED_FILE: &str = ".desktop-handoff.failed";
pub const HANDOFF_SCHEMA_VERSION: u32 = 1;
const MAX_CONSUMED_IDS: usize = 64;
const MAX_METADATA_BYTES: u64 = 512 * 1024;

pub const CURRENT_DESKTOP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The staged candidate `akortd` reports over authenticated local IPC; the handoff record must match it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedCandidate {
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub target: String,
    pub sha256: String,
    pub size_bytes: u64,
}

impl From<&v1::UpdateCandidate> for StagedCandidate {
    fn from(c: &v1::UpdateCandidate) -> Self {
        Self {
            version: c.version.clone(),
            source_sha: c.source_sha.clone(),
            min_schema_version: c.min_schema_version,
            target: c.target.clone(),
            sha256: c.sha256.clone(),
            size_bytes: c.size_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffPlan {
    Idle,
    /// This process already runs the staged version: a prior swap crashed before reporting consumed.
    RecoverInstalled {
        update_id: String,
    },
    Apply {
        update_id: String,
        staged: StagedCandidate,
    },
}

/// Reads `akortd`'s intent: only a desktop-only apply in `Applying` with a staged candidate is ours.
pub fn plan(status: &v1::UpdateStatus, current_version: &str) -> HandoffPlan {
    let applying_desktop = status.phase == Some(v1::UpdatePhase::Applying as i32)
        && status.pending_target == Some(v1::UpdateApplyTarget::DesktopOnly as i32);
    let (Some(update_id), Some(staged)) =
        (status.active_update_id.as_ref(), status.staged.as_ref())
    else {
        return HandoffPlan::Idle;
    };
    if !applying_desktop || update_id.is_empty() {
        return HandoffPlan::Idle;
    }
    if staged.version == current_version {
        return HandoffPlan::RecoverInstalled {
            update_id: update_id.clone(),
        };
    }
    HandoffPlan::Apply {
        update_id: update_id.clone(),
        staged: StagedCandidate::from(staged),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// No unclaimed handoff file exists right now (not materialized yet, or another supervisor holds it).
    NotPending,
    Swapped {
        version: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffError {
    /// Nothing was recorded; the claim (if any) was released so `akortd` re-offers the same handoff.
    Transient(String),
    /// `.desktop-handoff.failed` was written; `akortd` settles the update `Failed`.
    Failed(String),
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(e) => write!(f, "desktop update deferred: {e}"),
            Self::Failed(e) => write!(f, "desktop update failed: {e}"),
        }
    }
}

pub struct ApplyContext<'a> {
    pub state_dir: &'a Path,
    pub install_path: &'a Path,
    pub current_version: &'a str,
}

fn updates_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(UPDATES_DIR)
}

/// `updates/` if it exists as a real directory; never created by the desktop.
fn existing_updates_dir(state_dir: &Path) -> Result<Option<PathBuf>, String> {
    let dir = updates_dir(state_dir);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(Some(dir)),
        Ok(_) => Err(format!("{} is not a directory", dir.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot inspect {}: {err}", dir.display())),
    }
}

/// The handoff lock `akortd` serializes every handoff file change under.
fn acquire_handoff_lock(updates: &Path) -> Result<std::fs::File, String> {
    let path = updates.join(HANDOFF_LOCK_FILE);
    reject_if_symlink(&path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
    Ok(file)
}

fn record_consumed_locked(updates: &Path, update_id: &str) -> Result<(), String> {
    let path = updates.join(CONSUMED_FILE);
    let mut ids = match open_regular_nofollow(&path) {
        Ok(file) => json::parse_string_list(
            &read_bounded(file, MAX_METADATA_BYTES).map_err(|e| e.to_string())?,
        )?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    if !ids.iter().any(|id| id == update_id) {
        ids.push(update_id.to_owned());
        let excess = ids.len().saturating_sub(MAX_CONSUMED_IDS);
        ids.drain(..excess);
    }
    atomic_write(&path, json::string_list_to_json(&ids).as_bytes())
}

fn remove_locked(updates: &Path, name: &str) -> Result<(), String> {
    let path = updates.join(name);
    reject_if_symlink(&path)?;
    match std::fs::remove_file(&path) {
        Ok(()) => fsync_dir(updates).map_err(|e| e.to_string()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot remove {}: {err}", path.display())),
    }
}

/// Whether some other process holds a live claim; their flock is the liveness signal.
fn live_claim_exists(updates: &Path) -> Result<bool, String> {
    let entries = std::fs::read_dir(updates).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(CLAIM_PREFIX))
        {
            continue;
        }
        let Ok(file) = open_regular_nofollow(&entry.path()) else {
            continue;
        };
        match file.try_lock_shared() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(true),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.to_string()),
        }
    }
    Ok(false)
}

/// A claim renamed out of `desktop-handoff.json` and flocked; dropping it without completing lets `akortd` re-offer it.
struct ClaimGuard {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl ClaimGuard {
    fn hold(path: PathBuf) -> Result<Self, String> {
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| e.to_string())
            .and_then(|file| match file.try_lock() {
                Ok(()) => Ok(file),
                Err(e) => Err(format!(
                    "a fresh desktop handoff claim is already locked: {e}"
                )),
            });
        match held {
            Ok(file) => Ok(Self {
                path,
                file: Some(file),
            }),
            Err(err) => {
                let _ = std::fs::remove_file(&path);
                Err(err)
            }
        }
    }

    /// Reads through the locked handle, which Windows byte-range locks require.
    fn read(&self) -> Result<Vec<u8>, String> {
        let file = self
            .file
            .as_ref()
            .ok_or("desktop handoff claim was released")?;
        read_bounded(file, MAX_METADATA_BYTES).map_err(|e| format!("desktop handoff record: {e}"))
    }

    fn release_locked(mut self, updates: &Path) -> Result<(), String> {
        drop(self.file.take());
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }
        fsync_dir(updates).map_err(|e| e.to_string())
    }
}

/// Recovers a swap that crashed before reporting: records `update_id` consumed and drops the handoff file.
/// Returns `false` when there is nothing to recover or another supervisor holds a live claim.
pub fn recover_installed_handoff(state_dir: &Path, update_id: &str) -> Result<bool, String> {
    let Some(updates) = existing_updates_dir(state_dir)? else {
        return Ok(false);
    };
    let _lock = acquire_handoff_lock(&updates)?;
    if live_claim_exists(&updates)? {
        return Ok(false);
    }
    record_consumed_locked(&updates, update_id)?;
    remove_locked(&updates, HANDOFF_FILE)?;
    Ok(true)
}

/// Claims, verifies, extracts and swaps the desktop binary for the handoff `akortd` authenticated as `update_id`.
pub fn apply_desktop_handoff(
    ctx: &ApplyContext<'_>,
    update_id: &str,
    staged: &StagedCandidate,
) -> Result<ApplyOutcome, HandoffError> {
    let transient = HandoffError::Transient;
    let Some(updates) = existing_updates_dir(ctx.state_dir).map_err(transient)? else {
        return Ok(ApplyOutcome::NotPending);
    };
    let (claim, raw) = {
        let _lock = acquire_handoff_lock(&updates).map_err(transient)?;
        let handoff = updates.join(HANDOFF_FILE);
        reject_if_symlink(&handoff).map_err(transient)?;
        if !handoff.exists() {
            return Ok(ApplyOutcome::NotPending);
        }
        let claim_path = updates.join(format!("{CLAIM_PREFIX}{}", unique_suffix()));
        std::fs::rename(&handoff, &claim_path)
            .map_err(|e| transient(format!("cannot claim {}: {e}", handoff.display())))?;
        fsync_dir(&updates).map_err(|e| transient(e.to_string()))?;
        let claim = ClaimGuard::hold(claim_path).map_err(transient)?;
        let raw = claim.read();
        (claim, raw)
    };
    let record = match raw.and_then(|raw| {
        DesktopHandoffRecord::parse(&raw)
            .map_err(|e| format!("corrupt desktop handoff record: {e}"))
    }) {
        Ok(record) => record,
        Err(error) => return Err(fail_claim(&updates, claim, update_id, &error)),
    };
    if record.update_id != update_id {
        // A stale publish for another update; `akortd` republishes the committed one on its next reconciliation.
        return Err(abort_claim(
            &updates,
            claim,
            format!(
                "desktop handoff {} does not match the applying update {update_id}",
                record.update_id
            ),
        ));
    }
    let swapped = verify_record(ctx, &record, staged)
        .and_then(|()| install_verified(ctx, &updates, &record))
        .map(|()| record);
    match swapped {
        Ok(record) => {
            if let Err(err) = complete_claim(&updates, claim, &record.update_id) {
                // The new binary recovers it at startup (`RecoverInstalled`) once `akortd` re-offers it.
                tracing::warn!(error = %err, "desktop swapped but could not record the handoff consumed");
            }
            Ok(ApplyOutcome::Swapped {
                version: record.version,
            })
        }
        Err(error) => Err(fail_claim(&updates, claim, update_id, &error)),
    }
}

fn complete_claim(updates: &Path, claim: ClaimGuard, update_id: &str) -> Result<(), String> {
    let _lock = acquire_handoff_lock(updates)?;
    record_consumed_locked(updates, update_id)?;
    claim.release_locked(updates)
}

fn abort_claim(updates: &Path, claim: ClaimGuard, error: String) -> HandoffError {
    match acquire_handoff_lock(updates).and_then(|_lock| claim.release_locked(updates)) {
        Ok(()) => HandoffError::Transient(error),
        Err(release_err) => HandoffError::Transient(format!(
            "{error} (and the stale claim could not be released: {release_err})"
        )),
    }
}

fn fail_claim(updates: &Path, claim: ClaimGuard, update_id: &str, error: &str) -> HandoffError {
    let failure = DesktopHandoffFailure {
        update_id: update_id.to_owned(),
        error: error.to_owned(),
    };
    let recorded = acquire_handoff_lock(updates).and_then(|_lock| {
        atomic_write(&updates.join(FAILED_FILE), failure.to_json().as_bytes())?;
        claim.release_locked(updates)
    });
    match recorded {
        Ok(()) => HandoffError::Failed(error.to_owned()),
        Err(record_err) => HandoffError::Transient(format!(
            "{error} (and the failure could not be recorded: {record_err})"
        )),
    }
}

/// Binds the claimed record to `akortd`'s authenticated intent and to the staged artifact's layout.
fn verify_record(
    ctx: &ApplyContext<'_>,
    record: &DesktopHandoffRecord,
    staged: &StagedCandidate,
) -> Result<(), String> {
    if record.schema_version != HANDOFF_SCHEMA_VERSION || record.daemon_disruption {
        return Err("invalid desktop handoff record schema or disruption flag".into());
    }
    let claimed = StagedCandidate {
        version: record.version.clone(),
        source_sha: record.source_sha.clone(),
        min_schema_version: record.min_schema_version,
        target: record.target.clone(),
        sha256: record.sha256.clone(),
        size_bytes: record.size_bytes,
    };
    if claimed != *staged {
        return Err("desktop handoff record diverges from the staged candidate".into());
    }
    let is_hex = record.sha256.len() == 64
        && record
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !is_hex {
        return Err("desktop handoff digest is not lowercase SHA-256 hex".into());
    }
    let next = SemVer::parse(&record.version)?;
    let current = SemVer::parse(ctx.current_version)?;
    if next <= current {
        return Err(format!(
            "desktop handoff {} is not newer than the installed {}",
            record.version, ctx.current_version
        ));
    }
    check_artifact_path(ctx.state_dir, record)
}

/// The record's path must be exactly `$STATE_DIR/updates/<version>/artifact.bin`, with no symlinks on the way.
fn check_artifact_path(state_dir: &Path, record: &DesktopHandoffRecord) -> Result<(), String> {
    let claimed = &record.artifact_path;
    let plain = claimed.is_absolute()
        && claimed
            .components()
            .all(|c| !matches!(c, Component::ParentDir | Component::CurDir));
    let mut tail = claimed.iter().rev();
    let shaped = tail.next() == Some(ARTIFACT_FILE.as_ref())
        && tail.next() == Some(record.version.as_ref())
        && tail.next() == Some(UPDATES_DIR.as_ref());
    if !plain || !shaped {
        return Err(format!(
            "desktop handoff artifact {} is outside the staged layout",
            claimed.display()
        ));
    }
    let expected = artifact_path(state_dir, &record.version);
    if *claimed != expected {
        let claimed_root = claimed
            .ancestors()
            .nth(3)
            .map(std::fs::canonicalize)
            .transpose()
            .map_err(|e| format!("cannot resolve {}: {e}", claimed.display()))?;
        let ours = std::fs::canonicalize(state_dir)
            .map_err(|e| format!("cannot resolve {}: {e}", state_dir.display()))?;
        if claimed_root.as_deref() != Some(ours.as_path()) {
            return Err(format!(
                "desktop handoff artifact {} is not inside {}",
                claimed.display(),
                state_dir.display()
            ));
        }
    }
    for path in [
        updates_dir(state_dir),
        updates_dir(state_dir).join(&record.version),
        expected,
    ] {
        reject_if_symlink(&path)?;
    }
    Ok(())
}

fn artifact_path(state_dir: &Path, version: &str) -> PathBuf {
    updates_dir(state_dir).join(version).join(ARTIFACT_FILE)
}

/// Copies the artifact into a private file while hashing it, so extraction reads exactly the verified bytes.
fn install_verified(
    ctx: &ApplyContext<'_>,
    updates: &Path,
    record: &DesktopHandoffRecord,
) -> Result<(), String> {
    let private = updates.join(format!(".desktop-artifact.{}", unique_suffix()));
    let staged_binary = swap::staging_path(ctx.install_path)?;
    let result = (|| {
        let digest = copy_hashed(
            &artifact_path(ctx.state_dir, &record.version),
            &private,
            record.size_bytes,
        )?;
        if digest != record.sha256 {
            return Err("desktop handoff artifact fails its SHA-256 check".to_owned());
        }
        extract::extract_desktop_binary(&private, &staged_binary)?;
        swap::replace_desktop_binary(&staged_binary, ctx.install_path)
    })();
    let _ = std::fs::remove_file(&private);
    if result.is_err() {
        let _ = std::fs::remove_file(&staged_binary);
    }
    result
}

fn copy_hashed(from: &Path, to: &Path, expected_len: u64) -> Result<String, String> {
    let src = open_regular_nofollow(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let len = src.metadata().map_err(|e| e.to_string())?.len();
    if len != expected_len {
        return Err(format!(
            "desktop handoff artifact is {len} bytes, expected {expected_len}"
        ));
    }
    let mut out = create_private_new(to).map_err(|e| e.to_string())?;
    let mut hasher = sha256::Sha256::default();
    let mut reader = std::io::Read::take(src, expected_len + 1);
    let mut buf = vec![0u8; 64 * 1024];
    let mut copied = 0u64;
    loop {
        let n = std::io::Read::read(&mut reader, &mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        copied += n as u64;
    }
    if copied != expected_len {
        return Err("desktop handoff artifact changed size while it was read".into());
    }
    out.sync_all().map_err(|e| e.to_string())?;
    Ok(hasher.finish_hex())
}

/// Starts the swapped binary with this process's arguments, detached so it outlives us; `akortd` is untouched.
pub fn relaunch_desktop(install_path: &Path) -> std::io::Result<()> {
    let mut command = std::process::Command::new(install_path);
    command
        .args(std::env::args_os().skip(1))
        .stdin(std::process::Stdio::null());
    crate::supervisor::detach(&mut command);
    command.spawn().map(drop)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::extract::fixtures::{NEW_BINARY, TarEntry, gzip, tar};
    use super::*;

    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("akort-desktop-{label}-{}", unique_suffix()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const OLD_BINARY: &[u8] = b"\x7fELFold-desktop";
    const NEXT: &str = "9.9.9";

    struct Fixture {
        _root: TempDir,
        state_dir: PathBuf,
        install: PathBuf,
        record: DesktopHandoffRecord,
    }

    impl Fixture {
        fn new(label: &str, artifact: &[u8]) -> Self {
            let root = TempDir::new(label);
            let state_dir = root.path().join("state");
            let version_dir = state_dir.join(UPDATES_DIR).join(NEXT);
            std::fs::create_dir_all(&version_dir).unwrap();
            let artifact_path = version_dir.join(ARTIFACT_FILE);
            std::fs::write(&artifact_path, artifact).unwrap();
            let bin = root.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let install = bin.join(extract::DESKTOP_BINARY_NAME);
            std::fs::write(&install, OLD_BINARY).unwrap();
            let record = DesktopHandoffRecord {
                schema_version: 1,
                update_id: "upd-1".into(),
                version: NEXT.into(),
                source_sha: "abc123".into(),
                min_schema_version: 1,
                target: "x86_64-unknown-linux-gnu".into(),
                sha256: sha256::sha256_bytes(artifact),
                size_bytes: artifact.len() as u64,
                artifact_path,
                requested_at_ms: 1,
                daemon_disruption: false,
                signed_manifest_json: "{}".into(),
            };
            let fixture = Self {
                _root: root,
                state_dir,
                install,
                record,
            };
            fixture.publish(&fixture.record);
            fixture
        }

        fn publish(&self, record: &DesktopHandoffRecord) {
            std::fs::write(self.updates().join(HANDOFF_FILE), record.to_json()).unwrap();
        }

        fn updates(&self) -> PathBuf {
            self.state_dir.join(UPDATES_DIR)
        }

        fn staged(&self) -> StagedCandidate {
            let r = &self.record;
            StagedCandidate {
                version: r.version.clone(),
                source_sha: r.source_sha.clone(),
                min_schema_version: r.min_schema_version,
                target: r.target.clone(),
                sha256: r.sha256.clone(),
                size_bytes: r.size_bytes,
            }
        }

        fn apply_with(&self, staged: &StagedCandidate) -> Result<ApplyOutcome, HandoffError> {
            let ctx = ApplyContext {
                state_dir: &self.state_dir,
                install_path: &self.install,
                current_version: "1.0.0",
            };
            apply_desktop_handoff(&ctx, "upd-1", staged)
        }

        fn apply(&self) -> Result<ApplyOutcome, HandoffError> {
            self.apply_with(&self.staged())
        }

        fn consumed(&self) -> Option<Vec<String>> {
            std::fs::read(self.updates().join(CONSUMED_FILE))
                .ok()
                .map(|raw| json::parse_string_list(&raw).unwrap())
        }

        fn failure(&self) -> Option<DesktopHandoffFailure> {
            std::fs::read(self.updates().join(FAILED_FILE))
                .ok()
                .map(|raw| DesktopHandoffFailure::parse(&raw).unwrap())
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.updates())
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn assert_failed_closed(&self) {
            assert_eq!(
                std::fs::read(&self.install).unwrap(),
                OLD_BINARY,
                "binary untouched"
            );
            assert_eq!(self.consumed(), None, "never consumed");
            assert_eq!(
                self.failure().map(|f| f.update_id).as_deref(),
                Some("upd-1")
            );
            assert!(
                !self
                    .names()
                    .iter()
                    .any(|n| n.starts_with(CLAIM_PREFIX) || n == HANDOFF_FILE)
            );
            assert!(
                !self
                    .names()
                    .iter()
                    .any(|n| n.starts_with(".desktop-artifact."))
            );
        }
    }

    fn status(
        phase: v1::UpdatePhase,
        target: v1::UpdateApplyTarget,
        version: &str,
    ) -> v1::UpdateStatus {
        v1::UpdateStatus {
            phase: Some(phase as i32),
            pending_target: Some(target as i32),
            active_update_id: Some("upd-1".into()),
            staged: Some(v1::UpdateCandidate {
                version: version.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn plan_requires_desktop_only_applying_intent() {
        use v1::{UpdateApplyTarget as T, UpdatePhase as P};
        assert!(matches!(
            plan(&status(P::Applying, T::DesktopOnly, NEXT), "1.0.0"),
            HandoffPlan::Apply { ref update_id, .. } if update_id == "upd-1"
        ));
        assert_eq!(
            plan(&status(P::Applying, T::DesktopOnly, "1.0.0"), "1.0.0"),
            HandoffPlan::RecoverInstalled {
                update_id: "upd-1".into()
            }
        );
        assert_eq!(
            plan(&status(P::Applying, T::Daemon, NEXT), "1.0.0"),
            HandoffPlan::Idle
        );
        assert_eq!(
            plan(&status(P::Staged, T::DesktopOnly, NEXT), "1.0.0"),
            HandoffPlan::Idle
        );
        let mut no_id = status(P::Applying, T::DesktopOnly, NEXT);
        no_id.active_update_id = None;
        assert_eq!(plan(&no_id, "1.0.0"), HandoffPlan::Idle);
        let mut no_target = status(P::Applying, T::DesktopOnly, NEXT);
        no_target.pending_target = None;
        assert_eq!(plan(&no_target, "1.0.0"), HandoffPlan::Idle);
    }

    #[test]
    fn verified_apply_swaps_then_records_consumed() {
        let f = Fixture::new("apply-ok", NEW_BINARY);
        assert_eq!(
            f.apply(),
            Ok(ApplyOutcome::Swapped {
                version: NEXT.into()
            })
        );
        assert_eq!(std::fs::read(&f.install).unwrap(), NEW_BINARY);
        assert_eq!(f.consumed(), Some(vec!["upd-1".to_owned()]));
        assert_eq!(f.failure(), None);
        assert_eq!(f.names(), vec![CONSUMED_FILE, HANDOFF_LOCK_FILE, NEXT]);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "tar.gz extraction shells out to gzip, which Windows lacks by default"
    )]
    fn tar_gz_artifact_is_extracted_and_swapped() {
        let archive = gzip(&tar(&[TarEntry {
            name: &format!("akort/{}", extract::DESKTOP_BINARY_NAME),
            typeflag: b'0',
            data: NEW_BINARY,
        }]));
        let f = Fixture::new("apply-tar", &archive);
        assert!(matches!(f.apply(), Ok(ApplyOutcome::Swapped { .. })));
        assert_eq!(std::fs::read(&f.install).unwrap(), NEW_BINARY);
    }

    #[test]
    fn consumed_list_is_appended_and_capped() {
        let f = Fixture::new("apply-cap", NEW_BINARY);
        let old: Vec<String> = (0..70).map(|i| format!("old-{i}")).collect();
        std::fs::write(
            f.updates().join(CONSUMED_FILE),
            json::string_list_to_json(&old),
        )
        .unwrap();
        f.apply().unwrap();
        let ids = f.consumed().unwrap();
        assert_eq!(ids.len(), MAX_CONSUMED_IDS);
        assert_eq!(ids.last().map(String::as_str), Some("upd-1"));
        assert_eq!(ids.first().map(String::as_str), Some("old-7"));
    }

    #[test]
    fn nothing_pending_without_a_handoff_file() {
        let f = Fixture::new("apply-none", NEW_BINARY);
        std::fs::remove_file(f.updates().join(HANDOFF_FILE)).unwrap();
        assert_eq!(f.apply(), Ok(ApplyOutcome::NotPending));
        let fresh = TempDir::new("apply-fresh");
        let ctx = ApplyContext {
            state_dir: fresh.path(),
            install_path: &f.install,
            current_version: "1.0.0",
        };
        assert_eq!(
            apply_desktop_handoff(&ctx, "upd-1", &f.staged()),
            Ok(ApplyOutcome::NotPending)
        );
        assert!(
            !fresh.path().join(UPDATES_DIR).exists(),
            "never creates updates/"
        );
    }

    #[test]
    fn tampered_artifact_fails_closed() {
        let f = Fixture::new("apply-tamper", NEW_BINARY);
        let mut bytes = NEW_BINARY.to_vec();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&f.record.artifact_path, &bytes).unwrap();
        assert!(matches!(f.apply(), Err(HandoffError::Failed(e)) if e.contains("SHA-256")));
        f.assert_failed_closed();
    }

    #[test]
    fn record_mismatches_fail_closed() {
        type Mutate = fn(&mut DesktopHandoffRecord);
        let cases: [(&str, Mutate); 8] = [
            ("schema", |r| r.schema_version = 2),
            ("disruption", |r| r.daemon_disruption = true),
            ("source sha", |r| r.source_sha = "evil".into()),
            ("target", |r| r.target = "aarch64-apple-darwin".into()),
            ("size", |r| r.size_bytes += 1),
            ("traversal", |r| {
                r.artifact_path = r
                    .artifact_path
                    .parent()
                    .unwrap()
                    .join("..")
                    .join(NEXT)
                    .join(ARTIFACT_FILE)
            }),
            ("outside", |r| {
                r.artifact_path = PathBuf::from("/tmp/updates/9.9.9/artifact.bin")
            }),
            ("relative", |r| {
                r.artifact_path = PathBuf::from("updates/9.9.9/artifact.bin")
            }),
        ];
        for (label, mutate) in cases {
            let f = Fixture::new("apply-mismatch", NEW_BINARY);
            let mut record = f.record.clone();
            mutate(&mut record);
            f.publish(&record);
            assert!(matches!(f.apply(), Err(HandoffError::Failed(_))), "{label}");
            f.assert_failed_closed();
        }
    }

    #[test]
    fn a_stale_handoff_for_another_update_aborts_without_failing() {
        let f = Fixture::new("apply-stale", NEW_BINARY);
        let mut stale = f.record.clone();
        stale.update_id = "upd-other".into();
        f.publish(&stale);
        assert!(matches!(f.apply(), Err(HandoffError::Transient(e)) if e.contains("upd-other")));
        assert_eq!(
            f.failure(),
            None,
            "the applying update is never marked failed"
        );
        assert_eq!(f.consumed(), None);
        assert_eq!(std::fs::read(&f.install).unwrap(), OLD_BINARY);
        assert!(
            !f.names()
                .iter()
                .any(|n| n.starts_with(CLAIM_PREFIX) || n == HANDOFF_FILE),
            "the stale record is dropped for akortd to republish"
        );

        f.publish(&f.record);
        assert!(matches!(f.apply(), Ok(ApplyOutcome::Swapped { .. })));
    }

    #[test]
    fn staged_candidate_divergence_and_downgrade_fail_closed() {
        let f = Fixture::new("apply-staged", NEW_BINARY);
        let mut staged = f.staged();
        staged.sha256 = "0".repeat(64);
        assert!(matches!(
            f.apply_with(&staged),
            Err(HandoffError::Failed(_))
        ));
        f.assert_failed_closed();

        let f = Fixture::new("apply-downgrade", NEW_BINARY);
        let ctx = ApplyContext {
            state_dir: &f.state_dir,
            install_path: &f.install,
            current_version: "10.0.0",
        };
        assert!(matches!(
            apply_desktop_handoff(&ctx, "upd-1", &f.staged()),
            Err(HandoffError::Failed(e)) if e.contains("not newer")
        ));
        f.assert_failed_closed();
    }

    #[test]
    fn corrupt_record_and_non_executable_artifact_fail_closed() {
        let f = Fixture::new("apply-corrupt", NEW_BINARY);
        std::fs::write(f.updates().join(HANDOFF_FILE), b"{not json").unwrap();
        assert!(matches!(f.apply(), Err(HandoffError::Failed(_))));
        f.assert_failed_closed();

        let f = Fixture::new("apply-script", b"#!/bin/sh\necho pwned\n");
        assert!(matches!(f.apply(), Err(HandoffError::Failed(_))));
        f.assert_failed_closed();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_artifact_or_handoff_fails_closed() {
        let f = Fixture::new("apply-link", NEW_BINARY);
        let real = f.state_dir.join("real.bin");
        std::fs::rename(&f.record.artifact_path, &real).unwrap();
        std::os::unix::fs::symlink(&real, &f.record.artifact_path).unwrap();
        assert!(matches!(f.apply(), Err(HandoffError::Failed(_))));
        f.assert_failed_closed();

        let f = Fixture::new("apply-link-record", NEW_BINARY);
        let elsewhere = f.state_dir.join("record.json");
        std::fs::rename(f.updates().join(HANDOFF_FILE), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, f.updates().join(HANDOFF_FILE)).unwrap();
        assert!(matches!(f.apply(), Err(HandoffError::Transient(_))));
        assert_eq!(std::fs::read(&f.install).unwrap(), OLD_BINARY);
        assert_eq!(f.consumed(), None);
    }

    #[test]
    fn a_dropped_claim_records_nothing_and_stays_recoverable() {
        let f = Fixture::new("apply-drop", NEW_BINARY);
        let updates = f.updates();
        {
            let _lock = acquire_handoff_lock(&updates).unwrap();
            let claim_path = updates.join(format!("{CLAIM_PREFIX}{}", unique_suffix()));
            std::fs::rename(updates.join(HANDOFF_FILE), &claim_path).unwrap();
            let claim = ClaimGuard::hold(claim_path).unwrap();
            assert!(live_claim_exists(&updates).unwrap(), "held claim is live");
            drop(_lock);
            drop(claim);
        }
        assert!(
            !live_claim_exists(&updates).unwrap(),
            "crashed claim releases its flock"
        );
        assert_eq!(f.consumed(), None);
        assert_eq!(f.failure(), None);
        assert_eq!(std::fs::read(&f.install).unwrap(), OLD_BINARY);
    }

    #[test]
    fn post_swap_crash_is_recovered_by_the_installed_version() {
        let f = Fixture::new("recover", NEW_BINARY);
        assert_eq!(recover_installed_handoff(&f.state_dir, "upd-1"), Ok(true));
        assert_eq!(f.consumed(), Some(vec!["upd-1".to_owned()]));
        assert!(!f.updates().join(HANDOFF_FILE).exists());
        assert_eq!(recover_installed_handoff(&f.state_dir, "upd-1"), Ok(true));
        assert_eq!(f.consumed(), Some(vec!["upd-1".to_owned()]), "idempotent");

        let fresh = TempDir::new("recover-fresh");
        assert_eq!(recover_installed_handoff(fresh.path(), "upd-1"), Ok(false));
    }

    #[test]
    fn recovery_defers_to_a_live_claim() {
        let f = Fixture::new("recover-live", NEW_BINARY);
        let updates = f.updates();
        let claim_path = updates.join(format!("{CLAIM_PREFIX}{}", unique_suffix()));
        std::fs::rename(updates.join(HANDOFF_FILE), &claim_path).unwrap();
        let claim = ClaimGuard::hold(claim_path).unwrap();
        assert_eq!(recover_installed_handoff(&f.state_dir, "upd-1"), Ok(false));
        assert_eq!(f.consumed(), None);
        drop(claim);
    }
}
