//! Which candidate the files of a version belong to, and what in the saved state still refers to them.

use std::path::{Path, PathBuf};

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::{
    CandidateIdentity, PersistedCandidate, PersistedProgress, PersistedUpdateState, StageAttempt,
    is_install_pending, read_persisted_state, read_stage_attempt, record_runtime_error,
    runtime_for,
};
use crate::error::{DaemonError, Rejection, issue, not_found};
use crate::storage::Tx;
use crate::updater::manifest::validate_safe_version;
use crate::updater::outcome::{refuse_unsaved, store_update_state};
use crate::updater::stage::{
    ARTIFACT_FILE_NAME, MAX_METADATA_BYTES, METADATA_FILE_NAME, PARTIAL_FILE_NAME, StagedUpdate,
    UPDATES_DIR_NAME, is_part_of, read_file_bounded_nofollow_sync, reject_if_symlink,
    remove_staged_version,
};

/// Whether two versions share a folder: also when they differ only in case, which some file systems ignore.
pub(super) fn is_same_folder(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn version_dir(state_dir: &Path, version: &str) -> Result<PathBuf, DaemonError> {
    validate_safe_version(version)?;
    let updates = state_dir.join(UPDATES_DIR_NAME);
    reject_if_symlink(&updates)?;
    let dir = updates.join(version);
    reject_if_symlink(&dir)?;
    Ok(dir)
}

/// Whether the complete, verified files of exactly this candidate are in place. Call it in the host transaction that
/// saves `Staged` or an Install; it does not hash, so whoever saw them earlier need not be right any more.
///
/// - Only the holder of the slot writes in a version's folder, after a transaction of its own. It removes `staged.json`
///   first and writes it last, after the hash matched, so a matching `staged.json` stands for a verified file.
/// - A download of another candidate of the same version makes this false, because it is about to replace the files.
/// - A download of another version does not. Every write and every removal is under `updates/<its own version>/`:
///   `stage_candidate` and `remove_staged_version` build that one path from a version without separators, the handoff
///   writes only files directly in `updates/`, an activation and a desktop swap only read the artifact, and no code
///   prunes old folders.
/// - An Install hashes the file again before it is used, so a damaged file system cannot get a wrong one installed.
#[doc(hidden)]
pub fn staged_files_are(state_dir: &Path, identity: &CandidateIdentity) -> bool {
    let is_being_replaced = {
        let rt = runtime_for(state_dir);
        let guard = rt.inner.lock();
        guard.active_stage.as_ref().is_some_and(|holder| {
            holder.identity != *identity
                && is_same_folder(&holder.identity.version, &identity.version)
        })
    };
    if is_being_replaced {
        return false;
    }
    match files_match(state_dir, identity) {
        Ok(matches) => matches,
        Err(DaemonError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(version = %identity.version, %error, "staged update files are unusable; they count as missing");
            false
        }
    }
}

fn files_match(state_dir: &Path, identity: &CandidateIdentity) -> Result<bool, DaemonError> {
    let dir = version_dir(state_dir, &identity.version)?;
    let metadata =
        read_file_bounded_nofollow_sync(&dir.join(METADATA_FILE_NAME), MAX_METADATA_BYTES)?;
    let staged: StagedUpdate = serde_json::from_slice(&metadata)?;
    if CandidateIdentity::from(&staged) != *identity {
        return Ok(false);
    }
    let artifact = std::fs::symlink_metadata(dir.join(ARTIFACT_FILE_NAME))?;
    Ok(artifact.file_type().is_file() && artifact.len() == identity.size_bytes)
}

/// The refusal of a command whose verified files were removed or replaced before it could be saved.
pub(super) fn files_changed(state_dir: &Path, revision: u64) -> Rejection {
    const REASON: &str =
        "the downloaded files of this update have changed; check for updates and try again";
    refuse_visibly(state_dir, revision, REASON)
}

/// Refuses a manual download while an Install is pending, whose files, phase and candidate it must leave alone.
pub(super) fn refuse_during_install(
    state_dir: &Path,
    state: &PersistedUpdateState,
) -> Result<(), Rejection> {
    const REASON: &str =
        "another update is being installed; try this download again once that has finished";
    if is_install_pending(state) {
        return Err(refuse_visibly(state_dir, state.revision, REASON));
    }
    Ok(())
}

/// Gives the reason to whoever sent the command, and to every reader of the status until the state changes.
fn refuse_visibly(state_dir: &Path, revision: u64, reason: &str) -> Rejection {
    record_runtime_error(state_dir, revision, reason);
    issue(IssueCode::GateBlocked).with_reason(reason)
}

/// Settles a `Staging` that no task will end: `Staged` if the files are there, else `Available`; this is no failure.
pub(super) fn settle_interrupted_stage(state_dir: &Path, state: &mut PersistedUpdateState) {
    let available = state.available.clone();
    let is_staged = available
        .as_ref()
        .is_some_and(|candidate| staged_files_are(state_dir, &candidate.identity()));
    let progress = |candidate: &PersistedCandidate, downloaded_bytes| PersistedProgress {
        downloaded_bytes,
        total_bytes: candidate.size_bytes,
    };
    if is_staged {
        state.phase = v1::UpdatePhase::Staged as i32;
        state.progress = available.as_ref().map(|c| progress(c, c.size_bytes));
        state.staged = available;
    } else {
        state.phase = v1::UpdatePhase::Available as i32;
        state.progress = available.as_ref().and_then(|candidate| {
            Some(progress(candidate, resumable_bytes(state_dir, candidate)?))
        });
    }
}

/// How much of an interrupted download the next one can resume.
fn resumable_bytes(state_dir: &Path, candidate: &PersistedCandidate) -> Option<u64> {
    let dir = version_dir(state_dir, &candidate.version).ok()?;
    if !is_part_of(&dir, &candidate.sha256) {
        return None;
    }
    let part = std::fs::symlink_metadata(dir.join(PARTIAL_FILE_NAME)).ok()?;
    let len = part.len();
    (part.file_type().is_file() && len > 0 && len <= candidate.size_bytes).then_some(len)
}

/// Settles any saved `Staging` when a daemon opens, for no download can be running then.
#[doc(hidden)]
pub fn settle_stage_at_boot(tx: &mut Tx, state_dir: &Path) -> Result<(), Rejection> {
    let mut state = match read_persisted_state(tx.sql) {
        Ok(state) => state,
        Err(DaemonError::Json(error)) => {
            tracing::error!(
                line = error.line(),
                column = error.column(),
                "the saved updater state does not decode; an interrupted download is not settled"
            );
            return Ok(());
        }
        Err(error) => return Err(refuse_unsaved("read the updater state at boot", error)),
    };
    if state.phase != v1::UpdatePhase::Staging as i32 {
        return Ok(());
    }
    settle_interrupted_stage(state_dir, &mut state);
    state.revision += 1;
    store_update_state(tx, &state)
}

/// Whether a download of `candidate` that began in `cancel_epoch` is still wanted.
#[doc(hidden)]
pub fn is_still_wanted(
    state: &PersistedUpdateState,
    identity: &CandidateIdentity,
    cancel_epoch: u64,
) -> bool {
    let saved = [&state.available, &state.staged];
    state.cancel_epoch == cancel_epoch
        && saved
            .into_iter()
            .flatten()
            .any(|candidate| candidate.identity() == *identity)
}

/// Forgets a saved `staged` whose files a download of `identity` replaces; true when there was one.
pub(super) fn let_go_of_replaced(
    state: &mut PersistedUpdateState,
    identity: &CandidateIdentity,
) -> bool {
    let is_replaced = state.staged.as_ref().is_some_and(|staged| {
        staged.identity() != *identity && is_same_folder(&staged.version, &identity.version)
    });
    if !is_replaced {
        return false;
    }
    state.staged = None;
    if state.phase == v1::UpdatePhase::Staged as i32 {
        state.phase = v1::UpdatePhase::Available as i32;
        state.progress = None;
    }
    true
}

/// Lets a manual download that has the slot touch its files, unless an Install is pending; returns the revision it leaves.
#[doc(hidden)]
pub fn begin_manual_stage(
    tx: &mut Tx,
    state_dir: &Path,
    candidate: &PersistedCandidate,
    cancel_epoch: u64,
) -> Result<u64, Rejection> {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    refuse_during_install(state_dir, &state)?;
    let identity = candidate.identity();
    if !is_still_wanted(&state, &identity, cancel_epoch) {
        return Err(not_found());
    }
    if let_go_of_replaced(&mut state, &identity) {
        state.revision += 1;
        store_update_state(tx, &state)?;
    }
    Ok(state.revision)
}

fn refers_to(state: &PersistedUpdateState, attempt: Option<&StageAttempt>, version: &str) -> bool {
    let candidates = [&state.available, &state.staged].into_iter().flatten();
    let handoff = state.pending_desktop_handoff.as_ref();
    let activation = state.pending_daemon_activation.as_ref();
    candidates
        .map(|candidate| &candidate.version)
        .chain(attempt.map(|attempt| &attempt.candidate.version))
        .chain(handoff.map(|handoff| &handoff.version))
        .chain(activation.map(|activation| &activation.version))
        .any(|saved| is_same_folder(saved, version))
}

/// Deletes the files of `versions` that nothing saved refers to; no reference can appear within this transaction.
#[doc(hidden)]
pub fn remove_unreferenced_versions(
    tx: &mut Tx,
    state_dir: &Path,
    versions: &[String],
) -> Result<(), Rejection> {
    let state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    let attempt = read_stage_attempt(tx.sql)
        .map_err(|error| refuse_unsaved("read the download attempt", error))?;
    for version in versions {
        if refers_to(&state, attempt.as_ref(), version) {
            continue;
        }
        if let Err(error) = remove_staged_version(state_dir, version) {
            tracing::warn!(%version, %error, "the files of a cancelled update could not be removed");
        }
    }
    Ok(())
}
