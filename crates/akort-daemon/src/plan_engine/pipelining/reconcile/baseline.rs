//! The lane's verification baseline with every settled upstream change merged in.

use std::collections::BTreeSet;

use super::super::git::{GitError, Merge, RepoGit, needs};
use super::super::{NeedsReconcile, ReconcileBaseline, ReconcileReason};
use super::Facts;
use super::upstream::{holds, later_base};

const NO_SAFE_BASE: &str = "baseline merge base";
/// Constant, like the identity and date, so equal inputs give an equal commit.
const MESSAGE: &str = "akort: verification baseline";

/// `dep` indexes `Facts::deps`; `None` when the baseline to start from could not be built.
pub(super) struct Failure {
    pub dep: Option<usize>,
    pub record: NeedsReconcile,
}

impl Failure {
    fn new(dep: Option<usize>, error: GitError) -> Self {
        let record = if error.op == NO_SAFE_BASE {
            needs(ReconcileReason::NoSafeBase, &error.stderr, Vec::new())
        } else {
            error.into()
        };
        Self { dep, record }
    }
}

/// Merges `other` into `old`; a conflicting path keeps git's marked tree and is recorded.
async fn combine(
    git: &RepoGit,
    old: ReconcileBaseline,
    base: Option<&str>,
    other: &str,
) -> Result<ReconcileBaseline, GitError> {
    let (tree, paths) = match git.merge_tree(base, &old.sha, other).await? {
        Merge::Clean { tree } => (tree, Vec::new()),
        Merge::Conflict { tree, paths } => (tree, paths),
    };
    let conflicts: BTreeSet<String> = old.conflicts.into_iter().chain(paths).collect();
    Ok(ReconcileBaseline {
        sha: git
            .commit_tree(&tree, &[&old.sha, other], MESSAGE, true)
            .await?,
        conflicts: conflicts.into_iter().collect(),
    })
}

/// Applies one settled upstream's C1 -> F1 change to `old`.
pub(in crate::plan_engine::pipelining) async fn absorb(
    git: &RepoGit,
    old: ReconcileBaseline,
    base_sha: &str,
    final_sha: &str,
) -> Result<ReconcileBaseline, GitError> {
    let at_final = |old: ReconcileBaseline| ReconcileBaseline {
        sha: final_sha.to_owned(),
        conflicts: old.conflicts,
    };
    let started_at_base = old.sha == base_sha;
    if started_at_base && git.commit(base_sha).await?.is_none() {
        return Ok(at_final(old));
    }
    if git.contains(final_sha, &old.sha).await? {
        return Ok(old);
    }
    if started_at_base || git.contains(&old.sha, final_sha).await? {
        return Ok(at_final(old));
    }
    let bases = git.merge_bases(&old.sha, final_sha).await?;
    // Looser than the branch merge: a merge in the lane never changes `old`, so refusing C1 here would block for good.
    let base = if let Some(later) = later_base(git, &bases, base_sha).await? {
        later
    } else if holds(git, base_sha, &old.sha).await? {
        base_sha
    } else if let [only] = bases.as_slice() {
        only
    } else {
        return Err(GitError {
            op: NO_SAFE_BASE,
            code: None,
            stderr: format!(
                "the lane's verification baseline {} cannot absorb {final_sha}: it lacks {base_sha} and shares {} merge bases with that commit instead of one; adopt the lane again at a commit that contains {final_sha}, then rerun reconcile_upstream",
                old.sha,
                bases.len()
            ),
        });
    };
    combine(git, old, Some(base), final_sha).await
}

/// The baseline in force before this run; for a plain lane the merge of its C1s, on which it was launched.
async fn in_force(facts: &Facts, git: &RepoGit) -> Result<Option<ReconcileBaseline>, GitError> {
    if let Some(stored) = &facts.baseline {
        return Ok(Some(stored.clone()));
    }
    let at = |sha: &String| ReconcileBaseline {
        sha: sha.clone(),
        conflicts: Vec::new(),
    };
    if let Some(adopted_at) = &facts.adopted_at {
        return Ok(Some(at(adopted_at)));
    }
    let mut launch: Option<ReconcileBaseline> = None;
    for base_sha in facts.deps.iter().map(|dep| &dep.dep.base_sha) {
        launch = Some(match launch {
            None => at(base_sha),
            Some(old) if git.contains(base_sha, &old.sha).await? => old,
            Some(old) if git.contains(&old.sha, base_sha).await? => ReconcileBaseline {
                sha: base_sha.clone(),
                ..old
            },
            Some(old) => combine(git, old, None, base_sha).await?,
        });
    }
    Ok(launch)
}

/// Absorbs every settled dep in order; `None` when that changes nothing.
pub(super) async fn follow(
    facts: &Facts,
    settled: &[bool],
    git: &RepoGit,
) -> Result<Option<ReconcileBaseline>, Failure> {
    if !settled.contains(&true) {
        return Ok(None);
    }
    let before = in_force(facts, git)
        .await
        .map_err(|error| Failure::new(None, error))?;
    let Some(before) = before else {
        return Ok(None);
    };
    let mut baseline = before.clone();
    for (index, dep) in facts.deps.iter().enumerate() {
        if let (true, Some(final_sha)) = (settled[index], &dep.dep.final_sha) {
            baseline = absorb(git, baseline, &dep.dep.base_sha, final_sha)
                .await
                .map_err(|error| Failure::new(Some(index), error))?;
        }
    }
    Ok((baseline != before).then_some(baseline))
}
