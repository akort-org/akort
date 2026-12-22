//! Finds the branch, tip and worktree of a lane in the bound repository.
#![allow(dead_code)]

use std::path::PathBuf;

use akort_proto::v1;

use super::git::RepoGit;
use super::{NeedsReconcile, ReconcileReason};
use crate::error::Rejection;
use crate::state::DaemonState;
use crate::storage::Tx;

/// The project's repository as bound right now; every off-lock git fact carries the one it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoBinding {
    pub project_id: String,
    pub repo_root: PathBuf,
}

impl RepoBinding {
    pub(crate) fn current(_tx: &Tx, _node_id: &str) -> Result<Option<Self>, Rejection> {
        Ok(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Locator {
    Worktree(PathBuf),
    Branch(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Lane {
    pub branch: String,
    pub tip: String,
    pub worktree: Option<PathBuf>,
}

pub(super) fn locator(_state: &DaemonState, _node: &v1::PlanNode) -> Option<Locator> {
    None
}

pub(super) async fn resolve(
    _git: &RepoGit,
    _locator: Option<&Locator>,
) -> Result<Lane, NeedsReconcile> {
    Err(NeedsReconcile {
        reason: ReconcileReason::WorktreeUnresolved,
        detail: "lane lookup is not implemented".to_owned(),
        paths: Vec::new(),
        paths_total: 0,
        bumped_contracts: Vec::new(),
    })
}
