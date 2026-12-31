//! Who may touch a download, the saved state of it, or the files of a version: one answer for everybody.

use std::path::Path;

use akort_proto::v1;
use rusqlite::Connection;

use super::staged_files::is_same_folder;
use super::{
    CancelledDownload, CandidateIdentity, DownloadBy, ManualDownload, PersistedUpdateState,
    StageAttempt, is_install_pending, read_stage_attempt, runtime_for,
};
use crate::error::DaemonError;

/// Who asks.
pub(super) enum Party<'a> {
    Check,
    /// A background download.
    Attempt(&'a StageAttempt),
    Manual(&'a ManualDownload, &'a CandidateIdentity),
    /// A check, a manual download or an Install that relies on complete files of this candidate.
    Reader(&'a CandidateIdentity),
    /// A cancel of one version, or of everything.
    Cancel(Option<&'a str>),
    /// What follows a committed cancel.
    Cleanup(&'a CancelledDownload),
}

/// What it wants to touch.
pub(super) enum Subject<'a> {
    /// The saved phase, candidates and attempt; for a download also its own files.
    State(&'a Owners<'a>),
    /// One download: the saved attempt, a manual one, or the holder of the slot.
    Download(Download<'a>),
    /// Every file of this version.
    Folder(&'a str, &'a Owners<'a>),
}

/// One download, as far as it is known where the question is asked.
#[derive(Default)]
pub(super) struct Download<'a> {
    pub(super) version: &'a str,
    pub(super) identity: Option<&'a CandidateIdentity>,
    pub(super) attempt_id: Option<&'a str>,
    pub(super) holder_id: Option<u64>,
}

impl<'a> Download<'a> {
    pub(super) fn of_attempt(attempt: &'a StageAttempt) -> Self {
        Self {
            version: &attempt.candidate.version,
            identity: Some(&attempt.candidate),
            attempt_id: Some(&attempt.attempt_id),
            holder_id: None,
        }
    }

    pub(super) fn of_holder(id: u64, by: &'a DownloadBy, identity: &'a CandidateIdentity) -> Self {
        Self {
            version: &identity.version,
            identity: Some(identity),
            attempt_id: by.attempt_id(),
            holder_id: Some(id),
        }
    }
}

/// Everything that can own something, as the transaction that asks sees it.
pub(super) struct Owners<'a> {
    state: &'a PersistedUpdateState,
    pub(super) attempt: Option<StageAttempt>,
    is_attempt_live: bool,
    /// The version whose files the holder of the slot may write, from its begin transaction on.
    written: Option<String>,
}

impl<'a> Owners<'a> {
    /// Call it in the transaction that uses the answer: attempts and begins are written in host transactions too.
    pub(super) fn read(
        sql: &Connection,
        state_dir: &Path,
        state: &'a PersistedUpdateState,
    ) -> Result<Self, DaemonError> {
        let attempt = read_stage_attempt(sql)?;
        let rt = runtime_for(state_dir);
        let inner = rt.inner.lock();
        let holder = inner
            .active_stage
            .as_ref()
            .filter(|holder| holder.has_begun);
        Ok(Self {
            state,
            is_attempt_live: attempt.as_ref().is_some_and(|a| inner.is_live(a)),
            attempt,
            written: holder.map(|holder| holder.identity.version.clone()),
        })
    }

    fn refer_to(&self, version: &str) -> bool {
        let state = self.state;
        let candidates = [&state.available, &state.staged].into_iter().flatten();
        let handoff = state.pending_desktop_handoff.as_ref();
        let activation = state.pending_daemon_activation.as_ref();
        candidates
            .map(|candidate| &candidate.version)
            .chain(self.attempt.as_ref().map(|a| &a.candidate.version))
            .chain(handoff.map(|handoff| &handoff.version))
            .chain(activation.map(|activation| &activation.version))
            .chain(&self.written)
            .any(|owned| is_same_folder(owned, version))
    }

    /// Whether the candidate of a manual download is still wanted: it is saved, or was until its own repair began.
    fn name(&self, party: &Party<'_>, identity: &CandidateIdentity) -> bool {
        let saved = [&self.state.available, &self.state.staged];
        let mut saved = saved.into_iter().flatten();
        if saved
            .clone()
            .any(|candidate| candidate.identity() == *identity)
        {
            return true;
        }
        let is_superseded = saved.any(|c| is_same_folder(&c.version, &identity.version));
        matches!(party, Party::Manual(download, _) if download.keeps_reference()) && !is_superseded
    }
}

/// Why something may not be touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A pending Install owns the state and its files.
    Install,
    /// It belongs to somebody else, or to nobody any more.
    NotOwner,
}

/// Whether `party` may touch `subject`. Ask in the host transaction, or under the runtime's lock, that uses the answer.
///
/// | Party | Subject | May touch it |
/// | --- | --- | --- |
/// | check | state | unless an Install is pending or a live attempt runs; `Staging` without an attempt counts as one |
/// | background download | state, own files | while its attempt is saved, in phase `Staging`, epoch and candidate unchanged |
/// | manual download | state, own files | unless it was cancelled or an Install is pending, while its candidate is saved or was the `staged` it repairs |
/// | manual download | a saved attempt | only one for its own candidate; another one keeps its phase |
/// | check, manual download, Install | complete files | unless another candidate of that version has the slot |
/// | cancel | a download | of the version it names, or any if it names none |
/// | cleanup | a download | only the attempt or the holder that its own cancel ended |
/// | cleanup | a folder | while no candidate, attempt, Install or begun holder of the slot is of that version |
///
/// Every other pair is refused. An Install owns state and files from its commit until its outcome is saved.
pub(super) fn may_touch(party: &Party<'_>, subject: &Subject<'_>) -> Result<(), Refusal> {
    let is_owner = match (party, subject) {
        (Party::Check | Party::Manual(..), Subject::State(owners))
            if is_install_pending(owners.state) && !party.is_cancelled() =>
        {
            return Err(Refusal::Install);
        }
        (Party::Check, Subject::State(owners)) => {
            let is_abandoned = owners.attempt.is_some() && !owners.is_attempt_live;
            owners.state.phase != v1::UpdatePhase::Staging as i32 || is_abandoned
        }
        (Party::Attempt(attempt), Subject::State(owners)) => {
            let state = owners.state;
            let available = state.available.as_ref();
            owners.attempt.as_ref() == Some(*attempt)
                && state.phase == v1::UpdatePhase::Staging as i32
                && state.cancel_epoch == attempt.cancel_epoch
                && available.is_some_and(|a| a.identity() == attempt.candidate)
        }
        (Party::Manual(_, identity), Subject::State(owners)) => {
            !party.is_cancelled() && owners.name(party, identity)
        }
        (Party::Manual(_, identity), Subject::Download(other)) => other.identity == Some(*identity),
        (Party::Reader(identity), Subject::Download(other)) => {
            other.identity == Some(*identity) || !is_same_folder(other.version, &identity.version)
        }
        (Party::Cancel(requested), Subject::Download(download)) => {
            requested.is_none_or(|requested| requested == download.version)
        }
        (Party::Cleanup(cancelled), Subject::Download(download)) => {
            let is_same_attempt = cancelled.attempt_id.as_deref() == download.attempt_id;
            download.holder_id.is_some() && cancelled.holder_id == download.holder_id
                || download.attempt_id.is_some() && is_same_attempt
        }
        (Party::Cleanup(_), Subject::Folder(version, owners)) => !owners.refer_to(version),
        _ => false,
    };
    is_owner.then_some(()).ok_or(Refusal::NotOwner)
}

impl Party<'_> {
    fn is_cancelled(&self) -> bool {
        matches!(self, Party::Manual(download, _) if download.is_cancelled())
    }
}
