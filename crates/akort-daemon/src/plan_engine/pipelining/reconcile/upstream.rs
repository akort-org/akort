//! Whether a lane holds an upstream, and the merge that would bring it in.

use super::super::git::{GitError, Merge, RepoGit, needs};
use super::super::{NeedsReconcile, ReconcileReason};
use super::DepFacts;

/// How one dep stands against the lane, before contract bumps are considered.
pub(super) enum Standing {
    /// The lane contains this upstream commit: F1, or C1 or the current mark while P is unfinished.
    Holds(String),
    /// Only the planned merge contains F1.
    Merged,
    Blocked(NeedsReconcile),
}

impl Standing {
    pub(super) const fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked(_))
    }
}

/// `RepoGit::contains`, except that a commit this repository lacks is contained in nothing.
pub(super) async fn holds(git: &RepoGit, ancestor: &str, tip: &str) -> Result<bool, GitError> {
    match git.contains(ancestor, tip).await {
        Err(error) => match git.commit(ancestor).await? {
            None => Ok(false),
            Some(_) => Err(error),
        },
        found => found,
    }
}

/// The commit of `dep` that `tip` must contain and does.
pub(super) async fn held_upstream<'a>(
    git: &RepoGit,
    dep: &'a DepFacts,
    tip: &str,
) -> Result<Option<&'a str>, GitError> {
    let accepted = match &dep.dep.final_sha {
        Some(final_sha) => [Some(final_sha), None],
        None => [Some(&dep.dep.base_sha), dep.current_mark.as_ref()],
    };
    for upstream in accepted.into_iter().flatten() {
        if holds(git, upstream, tip).await? {
            return Ok(Some(upstream));
        }
    }
    Ok(None)
}

/// The one merge base, when it is C1 or a descendant of C1.
pub(super) async fn later_base<'a>(
    git: &RepoGit,
    bases: &'a [String],
    base_sha: &str,
) -> Result<Option<&'a str>, GitError> {
    match bases {
        [only] if only == base_sha || holds(git, base_sha, only).await? => Ok(Some(only)),
        _ => Ok(None),
    }
}

/// The base that is proven safe for merging F1 into the lane, if there is one.
async fn branch_base(
    git: &RepoGit,
    base_sha: &str,
    final_sha: &str,
    lane: &str,
) -> Result<Option<String>, GitError> {
    let bases = git.merge_bases(final_sha, lane).await?;
    if let Some(later) = later_base(git, &bases, base_sha).await? {
        return Ok(Some(later.to_owned()));
    }
    let [only] = bases.as_slice() else {
        return Ok(None);
    };
    let safe = holds(git, base_sha, lane).await? && git.contains(only, base_sha).await?;
    Ok(safe.then(|| base_sha.to_owned()))
}

/// Judges `dep` at `start`; a clean merge advances `merged`, the tip all planned merges build on.
pub(super) async fn judge(
    git: &RepoGit,
    node_id: &str,
    dep: &DepFacts,
    start: &str,
    merged: &mut String,
) -> Result<Standing, NeedsReconcile> {
    if let Some(upstream) = held_upstream(git, dep, start).await? {
        return Ok(Standing::Holds(upstream.to_owned()));
    }
    let (upstream_id, base_sha) = (&dep.prerequisite_id, &dep.dep.base_sha);
    let blocked = |reason, detail: String, paths| Err(needs(reason, &detail, paths));
    let Some(final_sha) = &dep.dep.final_sha else {
        let wanted = dep.current_mark.as_ref().unwrap_or(base_sha);
        let detail = format!(
            "lane commit {start} contains neither {base_sha}, at which it was launched, nor the current mark of {upstream_id}; git merge {wanted} in the lane, commit, then rerun reconcile_upstream"
        );
        return blocked(ReconcileReason::UpstreamNotContained, detail, Vec::new());
    };
    if git.commit(final_sha).await?.is_none() {
        let detail = format!(
            "the bound repository lacks {final_sha}, the final commit of {upstream_id}; git fetch origin {final_sha}, then rerun reconcile_upstream"
        );
        return blocked(ReconcileReason::FinalShaUnavailable, detail, Vec::new());
    }
    if merged != start && git.contains(final_sha, merged).await? {
        return Ok(Standing::Merged);
    }
    let Some(base) = branch_base(git, base_sha, final_sha, merged).await? else {
        let detail = format!(
            "no safe merge base with {final_sha}, the final commit of {upstream_id}: git merge {final_sha} can silently bring back files upstream deleted; merge it in the lane, check git diff {final_sha} HEAD before committing further, then rerun reconcile_upstream"
        );
        return blocked(ReconcileReason::NoSafeBase, detail, Vec::new());
    };
    match git.merge_tree(Some(&base), merged, final_sha).await? {
        Merge::Conflict { paths, .. } => {
            let detail = format!(
                "the lane conflicts with {final_sha}, the final commit of {upstream_id}; in its worktree run git merge {final_sha}, resolve only the conflicting paths, commit, then rerun reconcile_upstream"
            );
            blocked(ReconcileReason::Conflict, detail, paths)
        }
        Merge::Clean { tree } => {
            let message = format!("akort: reconcile {node_id} onto {upstream_id}@{final_sha}");
            let parents = [merged.as_str(), final_sha];
            *merged = git.commit_tree(&tree, &parents, &message, false).await?;
            Ok(Standing::Merged)
        }
    }
}
