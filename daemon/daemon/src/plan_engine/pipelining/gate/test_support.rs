//! Commits of a lane and tips read, or not read, on its branch.

use std::path::PathBuf;

use crate::plan_engine::pipelining::command::TipAdmission;
use crate::plan_engine::pipelining::{Locator, NeedsReconcile, ReconcileReason, RepoBinding};

pub(crate) fn repo() -> RepoBinding {
    RepoBinding {
        project_id: "project".to_owned(),
        repo_root: PathBuf::from("/repo"),
    }
}

pub(crate) fn admitted(tip: &str) -> TipAdmission {
    TipAdmission::Tip {
        repo: repo(),
        locator: Locator::Branch("lane".to_owned()),
        tip: tip.to_owned(),
    }
}

/// A read that failed after it was given `repo` and `locator`.
pub(crate) fn failed_read(repo: Option<RepoBinding>, locator: Option<Locator>) -> TipAdmission {
    TipAdmission::Unresolved {
        repo,
        locator,
        needs: needs(),
    }
}

pub(crate) fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

pub(crate) fn head() -> String {
    sha('2')
}

pub(crate) fn other() -> String {
    sha('9')
}

pub(crate) fn needs() -> NeedsReconcile {
    NeedsReconcile {
        reason: ReconcileReason::Conflict,
        detail: "both edited".to_owned(),
        paths: Vec::new(),
        paths_total: 0,
        bumped_contracts: Vec::new(),
    }
}
