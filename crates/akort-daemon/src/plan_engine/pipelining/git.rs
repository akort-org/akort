//! Pinned git invocations of the reconciler against the bound repository.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::plan_engine::verify::TempHome;

pub(super) struct RepoGit {
    repo_root: PathBuf,
    home: TempHome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitError {
    pub op: &'static str,
    pub code: Option<i32>,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Merge {
    Clean {
        tree: String,
    },
    /// `paths` lists every conflicting path.
    Conflict {
        tree: String,
        paths: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FastForward {
    Moved,
    Refused { paths: Vec<String>, stderr: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorktreeEntry {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
}

fn stub<T>() -> Result<T, GitError> {
    Err(GitError {
        op: "stub",
        code: None,
        stderr: String::new(),
    })
}

impl RepoGit {
    /// Refuses git below the minimum version.
    pub(super) async fn open(_repo_root: &Path) -> Result<Self, GitError> {
        stub()
    }

    pub(super) async fn commit(&self, _rev: &str) -> Result<Option<String>, GitError> {
        stub()
    }

    pub(super) async fn contains(
        &self,
        _ancestor: &str,
        _descendant: &str,
    ) -> Result<bool, GitError> {
        stub()
    }

    pub(super) async fn merge_bases(&self, _a: &str, _b: &str) -> Result<Vec<String>, GitError> {
        stub()
    }

    pub(super) async fn merge_tree(
        &self,
        _base: Option<&str>,
        _a: &str,
        _b: &str,
    ) -> Result<Merge, GitError> {
        stub()
    }

    pub(super) async fn commit_tree(
        &self,
        _tree: &str,
        _parents: &[&str],
        _message: &str,
        _fixed_date: bool,
    ) -> Result<String, GitError> {
        stub()
    }

    pub(super) async fn worktrees(&self) -> Result<Vec<WorktreeEntry>, GitError> {
        stub()
    }

    pub(super) async fn head_branch(&self, _worktree: &Path) -> Result<Option<String>, GitError> {
        stub()
    }

    pub(super) async fn dirty(&self, _worktree: &Path) -> Result<Vec<String>, GitError> {
        stub()
    }

    pub(super) async fn filtered_paths(
        &self,
        _worktree: &Path,
        _from: &str,
        _to: &str,
    ) -> Result<Vec<String>, GitError> {
        stub()
    }

    pub(super) async fn fast_forward(
        &self,
        _worktree: &Path,
        _to: &str,
    ) -> Result<FastForward, GitError> {
        stub()
    }

    pub(super) async fn keep_ref(&self, _name: &str, _sha: &str) -> Result<(), GitError> {
        stub()
    }

    pub(super) async fn prune_refs(
        &self,
        _prefix: &str,
        _keep: &BTreeSet<String>,
    ) -> Result<(), GitError> {
        stub()
    }
}
