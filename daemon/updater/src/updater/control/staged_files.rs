//! Which candidate the files of a version belong to, and what in the saved state still refers to them.

use std::path::{Path, PathBuf};

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::claim::InPlace;
use super::ownership::{Download, Owners, Party, Refusal, Subject, may_touch};
use super::runtime::mark_begun;
use super::{
    CancelledDownload, CandidateIdentity, ManualDownload, PersistedCandidate, PersistedProgress,
    PersistedUpdateState, check_expected_revision, is_install_pending, read_persisted_state,
    record_runtime_error, runtime_for, settle_dropped_desktop_receipt,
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
            let download = Download::of_holder(holder.id, &holder.by, &holder.identity);
            may_touch(&Party::Reader(identity), &Subject::Download(download)).is_err()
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

/// Refuses a manual download that may not touch the state or its files any more; an Install is a reason the user sees.
pub(super) fn permit_manual(
    state_dir: &Path,
    owners: &Owners<'_>,
    revision: u64,
    download: &ManualDownload,
    identity: &CandidateIdentity,
) -> Result<(), Rejection> {
    const INSTALL: &str =
        "another update is being installed; try this download again once that has finished";
    match may_touch(&Party::Manual(download, identity), &Subject::State(owners)) {
        Ok(()) => Ok(()),
        Err(Refusal::Install) => Err(refuse_visibly(state_dir, revision, INSTALL)),
        Err(Refusal::NotOwner) => Err(not_found()),
    }
}

/// Gives the reason to whoever sent the command, and to every reader of the status until the state changes.
fn refuse_visibly(state_dir: &Path, revision: u64, reason: &str) -> Rejection {
    record_runtime_error(state_dir, revision, reason);
    issue(IssueCode::GateBlocked).with_reason(reason)
}

/// Settles a `Staging` that no task will end: `Staged` if the files are there, else `Available`; this is no failure.
pub(super) fn settle_interrupted_stage(state_dir: &Path, state: &mut PersistedUpdateState) {
    let Some(available) = state.available.clone() else {
        state.claim(v1::UpdatePhase::Idle, None, None, None);
        return;
    };
    if let Some(in_place) = InPlace::of(state_dir, &available) {
        state.claim_staged(in_place);
        return;
    }
    let progress =
        resumable_bytes(state_dir, &available).map(|downloaded_bytes| PersistedProgress {
            downloaded_bytes,
            total_bytes: available.size_bytes,
        });
    let version = Some(available.version.as_str());
    state.claim(v1::UpdatePhase::Available, version, progress, None);
}

/// How much of an interrupted download the next one can resume.
fn resumable_bytes(state_dir: &Path, candidate: &PersistedCandidate) -> Option<u64> {
    let part = version_dir(state_dir, &candidate.version).and_then(|dir| {
        if !is_part_of(&dir, &candidate.sha256) {
            return Ok(None);
        }
        Ok(Some(std::fs::symlink_metadata(
            dir.join(PARTIAL_FILE_NAME),
        )?))
    });
    let part = match part {
        Ok(part) => part?,
        Err(DaemonError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(version = %candidate.version, %error, "an interrupted download is unreadable; it counts as not begun");
            return None;
        }
    };
    let len = part.len();
    (part.file_type().is_file() && len > 0 && len <= candidate.size_bytes).then_some(len)
}

/// Settles any saved `Staging` and any `staged` without its files when a daemon opens; no download can be running then.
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
    // An active Install names itself, and its end saves the new format; without this its outcome would be lost.
    if state.claim.is_none() && state.active_update_id.is_none() {
        return replace_old_state(tx, state);
    }
    let is_interrupted = state.phase == v1::UpdatePhase::Staging as i32;
    if is_interrupted {
        settle_interrupted_stage(state_dir, &mut state);
    }
    // An interrupted repair has removed the files of the very candidate that is saved as staged.
    let staged = state.staged.as_ref().map(PersistedCandidate::identity);
    let lost = staged.filter(|staged| !staged_files_are(state_dir, staged));
    let is_lost = !is_install_pending(&state)
        && lost.is_some_and(|staged| let_go_of_replaced(&mut state, &staged, false));
    if is_lost {
        state.settle_claim(state_dir);
        tracing::warn!("the files of a staged update are gone; it has to be downloaded again");
    }
    if !is_interrupted && !is_lost {
        return Ok(());
    }
    state.revision += 1;
    store_update_state(tx, &state)
}

/// Replaces a state whose phase does not say which version it is about. Only the user's settings stay.
fn replace_old_state(tx: &mut Tx, old: PersistedUpdateState) -> Result<(), Rejection> {
    tracing::error!(
        phase = old.phase,
        "the saved updater state has an old format; it is replaced by an empty one, so check for updates again"
    );
    let mut state = PersistedUpdateState {
        revision: old.revision + 1,
        cancel_epoch: old.cancel_epoch + 1,
        policy: old.policy,
        last_checked_at_ms: old.last_checked_at_ms,
        pending_desktop_receipt: old.pending_desktop_receipt,
        ..Default::default()
    };
    settle_dropped_desktop_receipt(tx, &mut state);
    store_update_state(tx, &state)
}

/// Forgets a saved `staged` whose files a download of `identity` replaces; true when there was one.
/// With `is_intact` the files of `identity` itself are complete and stay. The caller settles the phase.
pub(super) fn let_go_of_replaced(
    state: &mut PersistedUpdateState,
    identity: &CandidateIdentity,
    is_intact: bool,
) -> bool {
    let replaced = state.staged.take_if(|staged| {
        is_same_folder(&staged.version, &identity.version)
            && !(is_intact && staged.identity() == *identity)
    });
    let Some(replaced) = replaced else {
        return false;
    };
    state.available.get_or_insert(replaced);
    true
}

/// Lets a manual download that has the slot touch its files; returns the revision it leaves, and whether this wrote it.
/// With `is_intact` it found its files complete and will not write.
#[doc(hidden)]
pub fn begin_manual_stage(
    tx: &mut Tx,
    state_dir: &Path,
    meta: Option<&v1::CommandMeta>,
    download: &ManualDownload,
    candidate: &PersistedCandidate,
    is_intact: bool,
) -> Result<(u64, bool), Rejection> {
    let mut state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    let identity = candidate.identity();
    let owners = Owners::read(tx.sql, state_dir, &state)
        .map_err(|error| refuse_unsaved("read who owns the update", error))?;
    permit_manual(state_dir, &owners, state.revision, download, &identity)?;
    check_expected_revision(meta, state.revision)?;
    mark_begun(state_dir, &identity);
    let had_staged = state
        .staged
        .as_ref()
        .is_some_and(|staged| staged.identity() == identity);
    if !let_go_of_replaced(&mut state, &identity, is_intact) {
        return Ok((state.revision, false));
    }
    if had_staged {
        download.keep_reference();
    }
    state.settle_claim(state_dir);
    state.revision += 1;
    store_update_state(tx, &state)?;
    Ok((state.revision, true))
}

/// Deletes the files of `versions` that nothing saved refers to; no owner can appear within this transaction.
#[doc(hidden)]
pub fn remove_unreferenced_versions(
    tx: &mut Tx,
    state_dir: &Path,
    cancelled: &CancelledDownload,
    versions: &[String],
) -> Result<(), Rejection> {
    let state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    let owners = Owners::read(tx.sql, state_dir, &state)
        .map_err(|error| refuse_unsaved("read who owns the update", error))?;
    let cleanup = Party::Cleanup(cancelled);
    for version in versions {
        if may_touch(&cleanup, &Subject::Folder(version, &owners)).is_err() {
            continue;
        }
        if let Err(error) = remove_staged_version(state_dir, version) {
            tracing::warn!(%version, %error, "the files of a cancelled update could not be removed");
        }
    }
    Ok(())
}
