//! The fault seam: tests fail or crash an activation at named points through `ActivationRuntimeHooks::fault`.

use crate::error::DaemonError;

/// Where a test may interrupt an activation. Member indexes follow `BUNDLE_BINARIES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivationFaultPoint {
    /// Step 1 is done: both install locks are held and nothing is staged.
    AfterFence,
    /// Step 2 is done: candidates and saved binaries exist, the journal does not.
    AfterStage,
    /// Step 3 is done: the journal reads `Staged`, the state folder has no marker yet.
    AfterJournal,
    /// The first marker was renamed into place; `Fail` stands for its folder sync failing.
    FirstMarkerSync,
    /// Right before a left-over first marker is deleted; `Fail` stands for the deletion failing.
    MarkerDelete,
    /// A left-over first marker is deleted; `Fail` stands for the folder sync after it failing.
    MarkerDeleteSync,
    BeforeDrain,
    AfterDrain,
    AfterRelease,
    AfterSnapshot,
    /// The journal reads `Swapping` and no binary was renamed.
    AfterSwapping,
    /// The candidate of this member was renamed into place.
    AfterMemberSwap(usize),
    /// All five candidates are in place.
    AfterSwap,
    AfterPreflight,
    /// The commit marker was renamed into place; `Fail` stands for its folder sync failing.
    CommitMarkerSync,
    /// `commit_decision` read the marker and is about to write it back; `Fail` leaves it undecided.
    CommitDecisionWrite,
    AfterCommit,
    /// Settling put this member back, or removed it when it was not installed before.
    AfterMemberRestore(usize),
    /// Every installed binary is verified and the journal does not read `Done` yet.
    BeforeDone,
    /// The journal reads `Done` and the staged files still exist.
    AfterDone,
    /// The staged files are deleted and the journal still exists.
    BeforeJournalDelete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultAction {
    Continue,
    /// Fails the activation here, taking the path a real failure at this point takes.
    Fail(String),
    /// Stops as if the process died: no cleanup, the OS locks are released and every file stays.
    Crash,
}

/// Answers what happens at a point; the engine passes `ActivationRuntimeHooks::fault`.
pub(super) type Faults<'a> = &'a (dyn Fn(ActivationFaultPoint) -> FaultAction + Sync);

pub(super) const NO_FAULTS: Faults<'static> = &|_| FaultAction::Continue;

pub(super) enum StepError {
    Failed(DaemonError),
    Crashed(ActivationFaultPoint),
}

impl From<DaemonError> for StepError {
    fn from(error: DaemonError) -> Self {
        Self::Failed(error)
    }
}

impl From<StepError> for DaemonError {
    fn from(error: StepError) -> Self {
        match error {
            StepError::Failed(error) => error,
            StepError::Crashed(point) => {
                Self::Invalid(format!("activation stopped as if crashed at {point:?}"))
            }
        }
    }
}

pub(super) fn checkpoint(faults: Faults<'_>, point: ActivationFaultPoint) -> Result<(), StepError> {
    match faults(point) {
        FaultAction::Continue => Ok(()),
        FaultAction::Fail(reason) => Err(StepError::Failed(DaemonError::Invalid(format!(
            "injected activation fault at {point:?}: {reason}"
        )))),
        FaultAction::Crash => Err(StepError::Crashed(point)),
    }
}
