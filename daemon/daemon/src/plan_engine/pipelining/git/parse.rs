//! Reads git output and maps failures to reconcile records.

use std::path::PathBuf;

use super::exec::fail;
use super::{FastForward, GitError, WorktreeEntry};
use crate::plan_engine::pipelining::{
    MAX_DETAIL_BYTES, MAX_PATHS, NeedsReconcile, ReconcileReason,
};
use crate::plan_engine::shape::truncate_utf8;

/// The first release with `merge-tree --merge-base` and `check-attr --source`.
const MIN_GIT: (u32, u32) = (2, 40);
const MIN_GIT_OP: &str = "minimum version";
const OWN_REFS: &str = "refs/akort/";
pub(super) const DIRTY: &str = "akortd: the worktree has uncommitted or untracked files; commit or move them, then rerun reconcile_upstream";
pub(super) const COLLISION: &str =
    "akortd: untracked or ignored files are in the way; move them, then rerun reconcile_upstream";

pub(super) const FOREIGN: &str = "akortd: the worktree's path now holds another repository; put the lane's worktree back or correct it with edit_node, then rerun reconcile_upstream";

/// Builds the record with `detail` and `paths` cut to their limits and an exact `paths_total`.
pub(in crate::plan_engine::pipelining) fn needs(
    reason: ReconcileReason,
    detail: &str,
    mut paths: Vec<String>,
) -> NeedsReconcile {
    let paths_total = paths.len() as u64;
    paths.truncate(MAX_PATHS);
    NeedsReconcile {
        reason,
        detail: truncate_utf8(detail, MAX_DETAIL_BYTES).to_owned(),
        paths,
        paths_total,
        bumped_contracts: Vec::new(),
    }
}

impl From<GitError> for NeedsReconcile {
    fn from(error: GitError) -> Self {
        if error.op == MIN_GIT_OP {
            return needs(ReconcileReason::GitUnsupported, &error.stderr, Vec::new());
        }
        let exit = error
            .code
            .map_or_else(|| "no exit code".to_owned(), |code| format!("exit {code}"));
        let detail = format!("git {} failed ({exit}): {}", error.op, error.stderr);
        needs(ReconcileReason::GitFailed, &detail, Vec::new())
    }
}

impl FastForward {
    /// The record of a refused move; `None` when the worktree moved or had already left.
    pub(in crate::plan_engine::pipelining) fn refusal(&self) -> Option<NeedsReconcile> {
        let Self::Refused { paths, stderr } = self else {
            return None;
        };
        let says = |starts: &[&str]| {
            stderr
                .lines()
                .any(|line| starts.iter().any(|start| line.starts_with(start)))
        };
        let reason = if says(&[
            COLLISION,
            "error: The following untracked working tree files would be",
            "error: Updating the following directories would lose untracked files",
        ]) {
            ReconcileReason::WorktreeCollision
        } else if says(&[DIRTY, "error: Your local changes to the following files"]) {
            ReconcileReason::WorktreeDirty
        } else if says(&[FOREIGN]) {
            ReconcileReason::WorktreeUnresolved
        } else {
            ReconcileReason::GitFailed
        };
        Some(needs(reason, stderr, paths.clone()))
    }
}

pub(super) fn text(op: &'static str, bytes: &[u8]) -> Result<String, GitError> {
    std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| {
        let lossy = String::from_utf8_lossy(bytes);
        fail(op, None, format!("not valid UTF-8: {lossy}"))
    })
}

/// The non-empty NUL-terminated fields of `bytes`.
pub(super) fn fields(op: &'static str, bytes: &[u8]) -> Result<Vec<String>, GitError> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| text(op, field))
        .collect()
}

/// Rejects a revision that is missing or that git would read as an option.
pub(super) fn check_revs(op: &'static str, revs: &[&str]) -> Result<(), GitError> {
    match revs
        .iter()
        .find(|rev| rev.is_empty() || rev.starts_with('-'))
    {
        Some(rev) => Err(fail(op, None, format!("not a revision: {rev:?}"))),
        None => Ok(()),
    }
}

/// Only refs the daemon owns may be written or deleted.
pub(super) fn check_own_ref(op: &'static str, name: &str) -> Result<(), GitError> {
    if name.starts_with(OWN_REFS) {
        Ok(())
    } else {
        Err(fail(op, None, format!("{name:?} is not under {OWN_REFS}")))
    }
}

pub(super) fn require_minimum(version: &str) -> Result<(), GitError> {
    let version = version.trim();
    let mut parts = version
        .strip_prefix("git version ")
        .unwrap_or_default()
        .split('.')
        .map(|part| part.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) if (major, minor) >= MIN_GIT => Ok(()),
        _ => {
            let (major, minor) = MIN_GIT;
            let detail = format!(
                "speculative pipelining needs git {major}.{minor}.0 or later, found {version:?}"
            );
            Err(fail(MIN_GIT_OP, None, detail))
        }
    }
}

/// On a file/directory conflict git lists the file as `<path>~<side>`; this returns the real path.
pub(super) fn conflict_path<'a>(listed: &'a str, sides: [&str; 2]) -> &'a str {
    let is_counter = |rest: &str| {
        rest.strip_prefix('_')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|digit| digit.is_ascii_digit()))
    };
    for side in sides {
        if let Some((path, rest)) = listed.rsplit_once(&format!("~{side}"))
            && (rest.is_empty() || is_counter(rest))
        {
            return path;
        }
    }
    listed
}

pub(in crate::plan_engine::pipelining) fn short_branch(name: &str) -> &str {
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

/// Reads `worktree list --porcelain -z`.
pub(super) fn worktree_entries(
    op: &'static str,
    bytes: &[u8],
) -> Result<Vec<WorktreeEntry>, GitError> {
    let mut entries = Vec::new();
    let (mut path, mut head, mut branch) = (None, None, None);
    for field in bytes.split(|byte| *byte == 0) {
        let field = text(op, field)?;
        if field.is_empty() {
            let record = (path.take(), head.take(), branch.take());
            // A bare repository is listed without a HEAD and has no worktree to report.
            if let (Some(path), Some(head), branch) = record {
                entries.push(WorktreeEntry { path, head, branch });
            }
        } else if let Some(value) = field.strip_prefix("worktree ") {
            path = Some(PathBuf::from(value));
        } else if let Some(value) = field.strip_prefix("HEAD ") {
            head = Some(value.to_owned());
        } else if let Some(value) = field.strip_prefix("branch ") {
            branch = Some(short_branch(value).to_owned());
        }
    }
    Ok(entries)
}
