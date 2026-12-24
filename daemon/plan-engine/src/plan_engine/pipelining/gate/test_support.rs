//! Commits of a lane and tips read, or not read, on its branch.

use std::path::PathBuf;

use crate::plan_engine::pipelining::tip::TipAdmission;
use crate::plan_engine::pipelining::{Locator, NeedsReconcile, ReconcileReason, RepoBinding};

#[doc(hidden)]
pub fn repo() -> RepoBinding {
    RepoBinding {
        project_id: "project".to_owned(),
        repo_root: PathBuf::from("/repo"),
    }
}

#[doc(hidden)]
pub fn admitted(tip: &str) -> TipAdmission {
    TipAdmission::Tip {
        repo: repo(),
        locator: Locator::Branch("lane".to_owned()),
        tip: tip.to_owned(),
    }
}

/// A read that failed after it was given `repo` and `locator`.
#[doc(hidden)]
pub fn failed_read(repo: Option<RepoBinding>, locator: Option<Locator>) -> TipAdmission {
    TipAdmission::Unresolved {
        repo,
        locator,
        needs: needs(),
    }
}

#[doc(hidden)]
pub fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

#[doc(hidden)]
pub fn head() -> String {
    sha('2')
}

#[doc(hidden)]
pub fn other() -> String {
    sha('9')
}

#[doc(hidden)]
pub fn needs() -> NeedsReconcile {
    NeedsReconcile {
        reason: ReconcileReason::Conflict,
        detail: "both edited".to_owned(),
        paths: Vec::new(),
        paths_total: 0,
        bumped_contracts: Vec::new(),
    }
}
