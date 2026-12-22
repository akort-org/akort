//! Whether a lane holds an upstream, and the merge that would bring it in.

use super::super::git::{GitError, Merge, RepoGit, needs};
use super::super::{NeedsReconcile, ReconcileReason};
use super::{DepFacts, Facts};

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

/// Whether upstream finished at a commit older than its mark, so that holding F1 proves nothing about C1's changes.
pub(super) async fn rewound(
    git: &RepoGit,
    base_sha: &str,
    final_sha: &str,
) -> Result<bool, GitError> {
    Ok(final_sha != base_sha
        && git.commit(base_sha).await?.is_some()
        && holds(git, final_sha, base_sha).await?)
}

/// Whether `tip` holds upstream as it finished: F1, and after a rewind no longer C1.
pub(super) async fn holds_final(
    git: &RepoGit,
    base_sha: &str,
    final_sha: &str,
    tip: &str,
) -> Result<bool, GitError> {
    Ok(holds(git, final_sha, tip).await?
        && !(rewound(git, base_sha, final_sha).await? && holds(git, base_sha, tip).await?))
}

/// Whether `old` holds the mark of a rewound upstream that `tip` has dropped, so `tip` can never descend from `old`.
pub(super) async fn dropped_since(
    git: &RepoGit,
    deps: &[DepFacts],
    old: &str,
    tip: &str,
) -> Result<bool, GitError> {
    for dep in deps.iter().map(|dep| &dep.dep) {
        if let Some(final_sha) = &dep.final_sha
            && rewound(git, &dep.base_sha, final_sha).await?
            && holds(git, &dep.base_sha, old).await?
            && !holds(git, &dep.base_sha, tip).await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The commit of `dep` that `tip` must contain and does.
pub(super) async fn held_upstream<'a>(
    git: &RepoGit,
    dep: &'a DepFacts,
    tip: &str,
) -> Result<Option<&'a str>, GitError> {
    let base_sha = &dep.dep.base_sha;
    if let Some(final_sha) = &dep.dep.final_sha {
        let held = holds_final(git, base_sha, final_sha, tip).await?;
        return Ok(held.then_some(final_sha));
    }
    for upstream in [Some(base_sha), dep.current_mark.as_ref()]
        .into_iter()
        .flatten()
    {
        if holds(git, upstream, tip).await? {
            return Ok(Some(upstream));
        }
    }
    Ok(None)
}

/// The base for merging F1 into a commit that holds C1, given their one natural base: that base if it is C1 or later, C1 if upstream was amended.
pub(super) async fn base_from(
    git: &RepoGit,
    natural: String,
    base_sha: &str,
) -> Result<Option<String>, GitError> {
    if holds(git, base_sha, &natural).await? {
        return Ok(Some(natural));
    }
    let amended = holds(git, &natural, base_sha).await?;
    Ok(amended.then(|| base_sha.to_owned()))
}

/// The base for merging F1 into the lane, if their history is supported.
async fn branch_base(
    git: &RepoGit,
    base_sha: &str,
    final_sha: &str,
    lane: &str,
) -> Result<Option<String>, GitError> {
    let mut bases = git.merge_bases(final_sha, lane).await?;
    match (bases.pop(), bases.len()) {
        (Some(only), 0) if holds(git, base_sha, lane).await? => {
            base_from(git, only, base_sha).await
        }
        _ => Ok(None),
    }
}

/// Why the lane does not hold a rewound upstream; a merge of F1 would change nothing.
pub(super) async fn rewind_record(
    git: &RepoGit,
    facts: &Facts,
    dep: &DepFacts,
    final_sha: &str,
) -> Result<NeedsReconcile, GitError> {
    let (upstream_id, base_sha) = (&dep.prerequisite_id, &dep.dep.base_sha);
    let record = |detail: &str| needs(ReconcileReason::NoSafeBase, detail, Vec::new());
    for other in &facts.deps {
        if let Some(other_final) = &other.dep.final_sha
            && holds(git, base_sha, other_final).await?
        {
            return Ok(record(&format!(
                "{} finished at {other_final}, which still contains {base_sha}; {upstream_id} withdrew that mark by finishing at {final_sha}. No commit can hold both and a rebase does not help: replan these dependencies",
                other.prerequisite_id
            )));
        }
    }
    Ok(record(&format!(
        "{upstream_id} finished at {final_sha}, before its mark {base_sha}, so the lane must drop what came after: in its worktree run git rebase --onto {final_sha} {base_sha} (a git merge changes nothing), then rerun reconcile_upstream"
    )))
}

/// Judges `dep` at `start`; a clean merge advances `merged`, the tip all planned merges build on.
pub(super) async fn judge(
    git: &RepoGit,
    facts: &Facts,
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
    if rewound(git, base_sha, final_sha).await? {
        return Err(rewind_record(git, facts, dep, final_sha).await?);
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
    match git.merge_tree(&base, merged, final_sha).await? {
        Merge::Conflict { paths, .. } => {
            let detail = format!(
                "the lane conflicts with {final_sha}, the final commit of {upstream_id}; in its worktree run git merge {final_sha}, resolve only the conflicting paths, commit, then rerun reconcile_upstream"
            );
            blocked(ReconcileReason::Conflict, detail, paths)
        }
        Merge::Clean { tree } => {
            let message = format!(
                "akort: reconcile {} onto {upstream_id}@{final_sha}",
                facts.node_id
            );
            let parents = [merged.as_str(), final_sha];
            *merged = git.commit_tree(&tree, &parents, &message, false).await?;
            Ok(Standing::Merged)
        }
    }
}
