//! What the saved phase says, and about which version: phase, progress and error are only ever saved together.

use std::path::Path;

use akort_proto::v1;
use serde::{Deserialize, Serialize};

use super::staged_files::staged_files_are;
use super::{PersistedCandidate, PersistedProgress, PersistedUpdateState};

/// The version the saved phase, progress and error are about, and how earlier updates of saved versions ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct PhaseClaim {
    /// `None` for `Idle`, which is about no version, and for an update nobody can name any more.
    pub(super) version: Option<String>,
    /// At most one for each saved candidate; it stays when the phase moves on to another version.
    ended: Vec<EndedVersion>,
}

/// An update of `version` that failed or was rolled back, until something else is done with that version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EndedVersion {
    version: String,
    phase: i32,
    error: Option<String>,
}

/// Proof that the complete files of this candidate are in place; nothing else can save `Staged`.
pub(super) struct InPlace(PersistedCandidate);

impl InPlace {
    /// Asks [`staged_files_are`], so call it in the transaction that saves the phase; it does not hash.
    pub(super) fn of(state_dir: &Path, candidate: &PersistedCandidate) -> Option<Self> {
        staged_files_are(state_dir, &candidate.identity()).then(|| Self(candidate.clone()))
    }
}

impl PersistedUpdateState {
    /// Saves any phase but `Staged` with everything that belongs to it, for the candidates as they are saved now.
    #[doc(hidden)]
    pub fn claim(
        &mut self,
        phase: v1::UpdatePhase,
        version: Option<&str>,
        progress: Option<PersistedProgress>,
        error: Option<String>,
    ) {
        debug_assert_ne!(
            phase,
            v1::UpdatePhase::Staged,
            "only files in place are staged"
        );
        self.set_claim(phase, version, progress, error);
    }

    /// Saves the candidate whose files are in place as `Staged`.
    pub(super) fn claim_staged(&mut self, InPlace(candidate): InPlace) {
        let progress = PersistedProgress {
            downloaded_bytes: candidate.size_bytes,
            total_bytes: candidate.size_bytes,
        };
        let version = candidate.version.clone();
        self.staged = Some(candidate);
        self.set_claim(
            v1::UpdatePhase::Staged,
            Some(&version),
            Some(progress),
            None,
        );
    }

    fn set_claim(
        &mut self,
        phase: v1::UpdatePhase,
        version: Option<&str>,
        progress: Option<PersistedProgress>,
        error: Option<String>,
    ) {
        let mut claim = self.claim.take().unwrap_or_default();
        let is_end = matches!(phase, v1::UpdatePhase::Failed | v1::UpdatePhase::RolledBack);
        claim.ended.retain(|ended| {
            Some(ended.version.as_str()) != version && self.saves_version(&ended.version)
        });
        if let Some(version) = version.filter(|_| is_end) {
            claim.ended.push(EndedVersion {
                version: version.to_owned(),
                phase: phase as i32,
                error: error.clone(),
            });
        }
        claim.version = version.map(str::to_owned);
        self.claim = Some(claim);
        self.phase = phase as i32;
        self.progress = progress;
        self.last_error = error;
    }

    /// Forgets how an earlier update of `version` ended, for a new download of it that leaves the phase to another one.
    pub(super) fn forget_end(&mut self, version: &str) {
        if let Some(claim) = &mut self.claim {
            claim.ended.retain(|ended| ended.version != version);
        }
    }

    fn saves_version(&self, version: &str) -> bool {
        let saved = [&self.available, &self.staged];
        saved.into_iter().flatten().any(|c| c.version == version)
    }

    fn end_of(&self, version: &str) -> Option<(v1::UpdatePhase, Option<String>)> {
        let mut ended = self.claim.iter().flat_map(|claim| &claim.ended);
        let ended = ended.find(|ended| ended.version == version)?;
        let phase = v1::UpdatePhase::try_from(ended.phase).ok()?;
        Some((phase, ended.error.clone()))
    }

    /// Settles the phase after a saved candidate was removed. It stays while it is still true of a saved version;
    /// otherwise what is left speaks for itself: complete files, then an available candidate, then how its update ended.
    pub(super) fn settle_claim(&mut self, state_dir: &Path) {
        if self.phase == v1::UpdatePhase::Idle as i32 {
            return;
        }
        let is_staged = self.phase == v1::UpdatePhase::Staged as i32;
        let version = self.claim.as_ref().and_then(|claim| claim.version.clone());
        if !is_staged && version.is_some_and(|version| self.saves_version(&version)) {
            return;
        }
        let is_ended = |c: &PersistedCandidate| self.end_of(&c.version).is_some();
        if let Some(staged) = self.staged.clone().filter(|staged| !is_ended(staged)) {
            if let Some(in_place) = InPlace::of(state_dir, &staged) {
                self.claim_staged(in_place);
                return;
            }
            self.staged = None;
            self.available.get_or_insert(staged);
        }
        let Some(left) = self.available.as_ref().or(self.staged.as_ref()) else {
            self.claim(v1::UpdatePhase::Idle, None, None, None);
            return;
        };
        let version = left.version.clone();
        let (phase, error) = self
            .end_of(&version)
            .unwrap_or((v1::UpdatePhase::Available, None));
        self.claim(phase, Some(&version), None, error);
    }
}
