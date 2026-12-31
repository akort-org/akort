//! The install folder's bundle journal: the forward swap of all five binaries, and settling an interrupted one.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::faults::{ActivationFaultPoint, FaultAction, Faults, NO_FAULTS, StepError, checkpoint};
use super::install_fence::InstallFence;
use super::lock::{ActivationPlan, CommitDecision, owner_commit_decision};
use super::staging::{StagedKind, copy_new_synced, is_staged_name};
use super::{fsync_dir, read_optional, remove_if_exists, replace_file_durably};
use crate::error::DaemonError;
use crate::storage::sha256_file_hex;

/// Names a bundle swap that has not settled; `install.sh` refuses to run while it exists.
pub const INSTALL_JOURNAL_FILE: &str = ".akort-install.json";
const INSTALL_JOURNAL_TMP_FILE: &str = ".akort-install.json.tmp";
const INSTALL_JOURNAL_SCHEMA_VERSION: u32 = 1;

/// Every binary a release carries, in the order an update renames them: `akortd` last.
#[cfg(not(windows))]
pub const BUNDLE_BINARIES: [&str; 5] = [
    "akort-mcp-bridge",
    "akort-browser-host",
    "akort-desktop",
    "akort-shim",
    super::DAEMON_BINARY_NAME,
];
#[cfg(windows)]
pub const BUNDLE_BINARIES: [&str; 5] = [
    "akort-mcp-bridge.exe",
    "akort-browser-host.exe",
    "akort-desktop.exe",
    "akort-shim.exe",
    super::DAEMON_BINARY_NAME,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleMember {
    pub name: String,
    /// The staged new binary: a file name in the install folder, never a path.
    pub candidate: String,
    pub candidate_sha256: String,
    /// The saved old binary: a file name in the install folder, never a path.
    pub prev: String,
    /// `None`: this binary was not installed before.
    #[serde(deserialize_with = "Option::deserialize")]
    pub prev_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundlePhase {
    /// No installed file was touched.
    Staged,
    Swapping,
    Restoring,
    /// All five installed files are on one side; only staged files are left to delete.
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleJournal {
    pub schema_version: u32,
    pub update_id: String,
    /// The state folder whose marker decides this update.
    pub state_dir: PathBuf,
    pub from_version: String,
    pub to_version: String,
    pub phase: BundlePhase,
    pub members: Vec<BundleMember>,
}

impl BundleJournal {
    pub(super) fn staged(
        plan: &ActivationPlan,
        members: Vec<BundleMember>,
    ) -> Result<Self, DaemonError> {
        Ok(Self {
            schema_version: INSTALL_JOURNAL_SCHEMA_VERSION,
            update_id: plan.update_id.clone(),
            state_dir: std::fs::canonicalize(&plan.state_dir)?,
            from_version: plan.from_version.clone(),
            to_version: plan.version.clone(),
            phase: BundlePhase::Staged,
            members,
        })
    }

    fn defect(&self) -> Option<String> {
        if self.schema_version != INSTALL_JOURNAL_SCHEMA_VERSION {
            return Some(format!(
                "schema {} is not {INSTALL_JOURNAL_SCHEMA_VERSION}",
                self.schema_version
            ));
        }
        if self.update_id.is_empty() || !self.state_dir.is_absolute() {
            return Some("it does not name its update and state folder".into());
        }
        if !self.members.iter().map(|m| &m.name).eq(BUNDLE_BINARIES) {
            return Some("it does not list exactly the five Akort binaries".into());
        }
        self.members.iter().find_map(|member| {
            let digests = [Some(&member.candidate_sha256), member.prev_sha256.as_ref()];
            let staged = is_staged_name(&member.candidate, &member.name, StagedKind::Candidate)
                && is_staged_name(&member.prev, &member.name, StagedKind::Prev);
            let hashed = digests
                .into_iter()
                .flatten()
                .all(|sha| sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()));
            (!staged || !hashed).then(|| format!("its entry for {} is not valid", member.name))
        })
    }
}

/// Whether anything sits at the journal's name; a folder that is gone has none.
pub(super) fn journal_exists(dir: &Path) -> Result<bool, DaemonError> {
    match std::fs::symlink_metadata(dir.join(INSTALL_JOURNAL_FILE)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Reads and validates the journal of an install folder; an unknown schema or a name that is a path is refused.
pub fn read_install_journal(dir: &Path) -> Result<Option<BundleJournal>, DaemonError> {
    let path = dir.join(INSTALL_JOURNAL_FILE);
    let refused = |reason: String| {
        DaemonError::QuarantineRejected(format!("{} is unusable: {reason}", path.display()))
    };
    let Some(raw) = read_optional(&path)? else {
        return Ok(None);
    };
    let journal: BundleJournal =
        serde_json::from_slice(&raw).map_err(|error| refused(error.to_string()))?;
    match journal.defect() {
        Some(defect) => Err(refused(defect)),
        None => Ok(Some(journal)),
    }
}

/// Writes the journal durably; the caller holds the update lock, so the fixed temporary name has one writer.
pub(super) fn write_install_journal(
    dir: &Path,
    journal: &BundleJournal,
) -> Result<(), DaemonError> {
    use std::io::Write;
    let tmp = dir.join(INSTALL_JOURNAL_TMP_FILE);
    let written = (|| -> Result<(), DaemonError> {
        remove_if_exists(&tmp)?;
        let mut file = super::staging::create_private_new(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(journal)?)?;
        file.sync_all()?;
        drop(file);
        replace_file_durably(&tmp, &dir.join(INSTALL_JOURNAL_FILE))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Refuses unless every candidate still has the digest it was staged with.
pub(super) fn verify_candidates(dir: &Path, journal: &BundleJournal) -> Result<(), DaemonError> {
    for member in &journal.members {
        let path = dir.join(&member.candidate);
        if installed_file(&path)? != Installed::File(member.candidate_sha256.clone()) {
            return Err(DaemonError::QuarantineRejected(format!(
                "{} changed after it was staged",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Renames the five candidates into place, syncing the folder after each.
pub(super) fn rename_candidates(
    dir: &Path,
    journal: &BundleJournal,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    for (index, member) in journal.members.iter().enumerate() {
        replace_file_durably(&dir.join(&member.candidate), &dir.join(&member.name))?;
        checkpoint(faults, ActivationFaultPoint::AfterMemberSwap(index))?;
    }
    Ok(())
}

/// Brings an interrupted bundle to one side as `decision` says and deletes its staged files and its journal.
///
/// Needs both install locks exclusively. The phase comes from the journal on disk, so running it again continues.
pub fn settle_bundle(fence: &InstallFence, decision: CommitDecision) -> Result<(), DaemonError> {
    settle_bundle_probed(fence, decision, NO_FAULTS).map_err(DaemonError::from)
}

/// [`settle_bundle`] with a fault probe, for tests that crash it at a named point.
#[doc(hidden)]
pub fn settle_bundle_with_faults(
    fence: &InstallFence,
    decision: CommitDecision,
    faults: &(dyn Fn(ActivationFaultPoint) -> FaultAction + Sync),
) -> Result<(), DaemonError> {
    settle_bundle_probed(fence, decision, faults).map_err(DaemonError::from)
}

pub(super) fn settle_bundle_probed(
    fence: &InstallFence,
    decision: CommitDecision,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    if !fence.holds_exclusive() {
        return Err(StepError::Failed(DaemonError::Invalid(
            "settling an update needs the install folder's locks".into(),
        )));
    }
    let dir = fence.dir();
    let Some(mut journal) = read_install_journal(dir)? else {
        return Ok(());
    };
    match (journal.phase, decision) {
        (BundlePhase::Staged | BundlePhase::Done, _) => {}
        (BundlePhase::Swapping, CommitDecision::Committed) => {
            require_candidates_installed(dir, &journal)?;
            finish_journal(dir, &mut journal, faults)?;
        }
        (BundlePhase::Swapping | BundlePhase::Restoring, CommitDecision::NotCommitted) => {
            restore_members(dir, &mut journal, faults)?;
            finish_journal(dir, &mut journal, faults)?;
        }
        (BundlePhase::Restoring, CommitDecision::Committed) => {
            return Err(StepError::Failed(DaemonError::QuarantineRejected(format!(
                "update {} is committed, but {} says it is being rolled back",
                journal.update_id,
                dir.join(INSTALL_JOURNAL_FILE).display()
            ))));
        }
    }
    remove_staged_files(dir, &journal, faults)
}

/// Settles whatever update the folder's journal names, by the marker of the state folder that owns it.
pub(super) fn settle_interrupted(fence: &InstallFence) -> Result<(), DaemonError> {
    let Some(journal) = read_install_journal(fence.dir())? else {
        return Ok(());
    };
    let owner = owner_commit_decision(&journal.state_dir, &journal.update_id)?;
    tracing::warn!(
        code = "install_update_settled",
        dir = %fence.dir().display(),
        update_id = %journal.update_id,
        phase = ?journal.phase,
        decision = ?owner.decision,
        "settling an interrupted update of the installed binaries"
    );
    settle_bundle(fence, owner.decision)
}

fn finish_journal(
    dir: &Path,
    journal: &mut BundleJournal,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    checkpoint(faults, ActivationFaultPoint::BeforeDone)?;
    journal.phase = BundlePhase::Done;
    write_install_journal(dir, journal)?;
    checkpoint(faults, ActivationFaultPoint::AfterDone)
}

/// The copy a rollback renames into place, named after the saved binary so that settling again replaces it.
fn restore_copy(member: &BundleMember) -> String {
    format!("{}{}", member.prev, super::staging::RESTORE_SUFFIX)
}

fn remove_staged_files(
    dir: &Path,
    journal: &BundleJournal,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    for member in &journal.members {
        remove_if_exists(&dir.join(&member.candidate))?;
        remove_if_exists(&dir.join(&member.prev))?;
        remove_if_exists(&dir.join(restore_copy(member)))?;
    }
    fsync_dir(dir)?;
    checkpoint(faults, ActivationFaultPoint::BeforeJournalDelete)?;
    remove_if_exists(&dir.join(INSTALL_JOURNAL_FILE))?;
    fsync_dir(dir)?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Installed {
    Missing,
    File(String),
    NotAFile,
}

fn installed_file(path: &Path) -> Result<Installed, DaemonError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Installed::File(sha256_file_hex(path)?)),
        Ok(_) => Ok(Installed::NotAFile),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Installed::Missing),
        Err(error) => Err(error.into()),
    }
}

fn changed_by_someone_else(dir: &Path, member: &BundleMember) -> DaemonError {
    DaemonError::QuarantineRejected(format!(
        "{} is neither the version before the interrupted update nor the one after it; reinstall Akort",
        dir.join(&member.name).display()
    ))
}

fn require_candidates_installed(dir: &Path, journal: &BundleJournal) -> Result<(), DaemonError> {
    for member in &journal.members {
        let expected = Installed::File(member.candidate_sha256.clone());
        if installed_file(&dir.join(&member.name))? != expected {
            return Err(changed_by_someone_else(dir, member));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restore {
    Keep,
    PutBack,
    Remove,
}

fn restore_of(dir: &Path, member: &BundleMember) -> Result<Restore, DaemonError> {
    let installed = installed_file(&dir.join(&member.name))?;
    match (installed, &member.prev_sha256) {
        (Installed::File(sha), Some(prev)) if sha == *prev => Ok(Restore::Keep),
        (Installed::Missing, None) => Ok(Restore::Keep),
        (Installed::Missing, Some(_)) => Ok(Restore::PutBack),
        (Installed::File(sha), Some(_)) if sha == member.candidate_sha256 => Ok(Restore::PutBack),
        (Installed::File(sha), None) if sha == member.candidate_sha256 => Ok(Restore::Remove),
        _ => Err(changed_by_someone_else(dir, member)),
    }
}

/// Puts the old binaries back, deciding each member by its installed digest; refuses before it touches any of them.
fn restore_members(
    dir: &Path,
    journal: &mut BundleJournal,
    faults: Faults<'_>,
) -> Result<(), StepError> {
    let restores = journal
        .members
        .iter()
        .map(|member| restore_of(dir, member))
        .collect::<Result<Vec<_>, _>>()?;
    if journal.phase != BundlePhase::Restoring {
        journal.phase = BundlePhase::Restoring;
        write_install_journal(dir, journal)?;
    }
    for (index, (member, restore)) in journal.members.iter().zip(restores).enumerate() {
        match restore {
            Restore::Keep => continue,
            Restore::PutBack => put_back(dir, member)?,
            Restore::Remove => {
                remove_if_exists(&dir.join(&member.name))?;
                fsync_dir(dir)?;
            }
        }
        checkpoint(faults, ActivationFaultPoint::AfterMemberRestore(index))?;
    }
    for member in &journal.members {
        if restore_of(dir, member)? != Restore::Keep {
            return Err(changed_by_someone_else(dir, member).into());
        }
    }
    Ok(())
}

/// Copies the saved binary, checks the copy, and renames it into place; `prev` stays until the journal is `Done`.
fn put_back(dir: &Path, member: &BundleMember) -> Result<(), DaemonError> {
    let prev = dir.join(&member.prev);
    let copy = dir.join(restore_copy(member));
    remove_if_exists(&copy)?;
    if installed_file(&prev)? == Installed::Missing {
        return Err(DaemonError::QuarantineRejected(format!(
            "{} is missing before {} was restored",
            prev.display(),
            member.name
        )));
    }
    copy_new_synced(&prev, &copy)?;
    if Some(sha256_file_hex(&copy)?) != member.prev_sha256 {
        remove_if_exists(&copy)?;
        return Err(DaemonError::QuarantineRejected(format!(
            "{} is not the binary this update saved",
            prev.display()
        )));
    }
    replace_file_durably(&copy, &dir.join(&member.name))
}
