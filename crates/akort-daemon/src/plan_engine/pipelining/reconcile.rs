//! Decides how a lane absorbs its final upstreams; pure facts and git reads, no state writes.
#![allow(dead_code)]

use super::git::{GitError, RepoGit};
use super::locate::Lane;
use super::{
    ContractBump, ExplicitRequest, Locator, Plan, ReconcileBaseline, RepoBinding, SpeculativeDep,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DepFacts {
    pub prerequisite_id: String,
    pub dep: SpeculativeDep,
    pub current_mark: Option<String>,
    pub bumps: Vec<ContractBump>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Facts {
    pub node_id: String,
    pub explicit: Option<ExplicitRequest>,
    pub remote: bool,
    pub repo: Option<RepoBinding>,
    pub locator: Option<Locator>,
    pub evidence_head: Option<String>,
    /// Set for a live adoption only.
    pub adopted_at: Option<String>,
    /// As stored.
    pub baseline: Option<ReconcileBaseline>,
    /// In `prerequisite_id` order.
    pub deps: Vec<DepFacts>,
}

/// `tip` is where the lane ends up; `move_from` is set when git still has to move it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Outcome {
    pub tip: Option<String>,
    pub move_from: Option<Lane>,
    pub plan: Plan,
}

/// Every failure becomes a `NeedsReconcile`.
pub(super) async fn reconcile(_facts: &Facts, _git: &RepoGit) -> Outcome {
    Outcome {
        tip: None,
        move_from: None,
        plan: Plan {
            updates: Vec::new(),
            baseline: None,
        },
    }
}

pub(super) async fn absorb(
    _git: &RepoGit,
    _old: ReconcileBaseline,
    _base_sha: &str,
    _final_sha: &str,
) -> Result<ReconcileBaseline, GitError> {
    Err(GitError {
        op: "stub",
        code: None,
        stderr: String::new(),
    })
}
