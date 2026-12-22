//! The lane's verification baseline with every settled upstream change merged in, for the supported histories only.

use std::collections::BTreeSet;

use super::super::git::{GitError, Merge, RepoGit, needs};
use super::super::{BaselineChange, NeedsReconcile, ReconcileBaseline, ReconcileReason};
use super::Facts;
use super::upstream::{base_from, holds, holds_final, rewound};

/// Constant, like the identity and date, so equal inputs give an equal commit.
const MESSAGE: &str = "akort: verification baseline";

/// `dep` indexes `Facts::deps`; `None` when the baseline to start from could not be built.
pub(super) struct Failure {
    pub dep: Option<usize>,
    pub record: NeedsReconcile,
}

/// Why there is no computed baseline.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::plan_engine::pipelining) enum Unbuilt {
    /// The history is none of the supported ones; running again does not change that.
    Unsupported(String),
    Git(GitError),
}

impl From<GitError> for Unbuilt {
    fn from(error: GitError) -> Self {
        Self::Git(error)
    }
}

fn unsupported<T>(why: String) -> Result<T, Unbuilt> {
    Err(Unbuilt::Unsupported(why))
}

/// Merges `other` into `old`; a conflicting path keeps git's marked tree and is recorded.
async fn combine(
    git: &RepoGit,
    old: ReconcileBaseline,
    base: &str,
    other: &str,
) -> Result<ReconcileBaseline, Unbuilt> {
    let (tree, paths) = match git.merge_tree(base, &old.sha, other).await? {
        Merge::Clean { tree } => (tree, Vec::new()),
        Merge::Conflict {
            generated: true, ..
        } => {
            return unsupported(format!(
                "a file and a directory have the same name in {} and {other}",
                old.sha
            ));
        }
        Merge::Conflict { tree, paths, .. } => (tree, paths),
    };
    let conflicts: BTreeSet<String> = old.conflicts.into_iter().chain(paths).collect();
    Ok(ReconcileBaseline {
        sha: git
            .commit_tree(&tree, &[&old.sha, other], MESSAGE, true)
            .await?,
        conflicts: conflicts.into_iter().collect(),
    })
}

async fn require(git: &RepoGit, shas: &[&str]) -> Result<(), Unbuilt> {
    for sha in shas {
        if git.commit(sha).await?.is_none() {
            return unsupported(format!("the bound repository lacks {sha}"));
        }
    }
    Ok(())
}

/// The one natural merge base of `a` and `b`.
async fn only_base(git: &RepoGit, a: &str, b: &str) -> Result<String, Unbuilt> {
    let mut bases = git.merge_bases(a, b).await?;
    match (bases.pop(), bases.len()) {
        (Some(only), 0) => Ok(only),
        (None, _) => unsupported(format!("{a} and {b} share no history")),
        (Some(_), more) => unsupported(format!("{a} and {b} have {} merge bases", more + 1)),
    }
}

/// Applies one settled upstream's C1 -> F1 change to `old`.
pub(in crate::plan_engine::pipelining) async fn absorb(
    git: &RepoGit,
    old: ReconcileBaseline,
    base_sha: &str,
    final_sha: &str,
) -> Result<ReconcileBaseline, Unbuilt> {
    require(git, &[&old.sha, base_sha, final_sha]).await?;
    if holds_final(git, base_sha, final_sha, &old.sha).await? {
        return Ok(old);
    }
    if rewound(git, base_sha, final_sha).await? {
        return unsupported(format!("{final_sha} is older than the mark {base_sha}"));
    }
    let natural = only_base(git, &old.sha, final_sha).await?;
    let base = if !holds(git, base_sha, &old.sha).await? {
        Some(natural)
    } else {
        base_from(git, natural, base_sha).await?
    };
    match base {
        None => unsupported(format!(
            "{} and {final_sha} share no base comparable with {base_sha}",
            old.sha
        )),
        Some(base) if base == old.sha => Ok(ReconcileBaseline {
            sha: final_sha.to_owned(),
            conflicts: old.conflicts,
        }),
        Some(base) => combine(git, old, &base, final_sha).await,
    }
}

/// The baseline in force before this run; for a plain lane the merge of its C1s, on which it was launched.
async fn in_force(facts: &Facts, git: &RepoGit) -> Result<Option<ReconcileBaseline>, Unbuilt> {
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
            Some(old) => {
                require(git, &[&old.sha, base_sha]).await?;
                let base = only_base(git, &old.sha, base_sha).await?;
                if base == *base_sha {
                    old
                } else if base == old.sha {
                    ReconcileBaseline {
                        sha: base_sha.clone(),
                        ..old
                    }
                } else {
                    combine(git, old, &base, base_sha).await?
                }
            }
        });
    }
    Ok(launch)
}

/// The baseline in force and the one with every settled dep absorbed; an error names the dep it stopped at.
async fn advance(
    facts: &Facts,
    settled: &[bool],
    git: &RepoGit,
) -> Result<Option<BaselineChange>, (Option<usize>, Unbuilt)> {
    let before = in_force(facts, git).await.map_err(|error| (None, error))?;
    let Some(before) = before else {
        return Ok(None);
    };
    let mut baseline = before.clone();
    for (index, dep) in facts.deps.iter().enumerate() {
        if let (true, Some(final_sha)) = (settled[index], &dep.dep.final_sha) {
            baseline = absorb(git, baseline, &dep.dep.base_sha, final_sha)
                .await
                .map_err(|error| (Some(index), error))?;
        }
    }
    // Stored even if it equals the lane's start, so that "none stored" means none could be computed.
    let settled_elsewhere =
        facts.deps.iter().zip(settled).any(|(dep, settled)| {
            *settled && dep.dep.final_sha.as_ref() != Some(&dep.dep.base_sha)
        });
    let changed = baseline != before || settled_elsewhere;
    let stored = facts.baseline.as_ref() == Some(&baseline);
    Ok((changed && !stored).then_some(BaselineChange::Set(baseline)))
}

/// What the settled deps make of the lane's baseline; `None` when nothing changes.
pub(super) async fn follow(
    facts: &Facts,
    settled: &[bool],
    git: &RepoGit,
) -> Result<Option<BaselineChange>, Failure> {
    if !settled.contains(&true) {
        return Ok(None);
    }
    let (dep, why) = match advance(facts, settled, git).await {
        Ok(change) => return Ok(change),
        Err((dep, Unbuilt::Git(error))) => {
            let record = error.into();
            return Err(Failure { dep, record });
        }
        Err((dep, Unbuilt::Unsupported(why))) => (dep, why),
    };
    if facts.adopted_at.is_none() {
        tracing::warn!(
            node_id = %facts.node_id,
            why,
            "lane settles without a computed verification baseline; lane_verify needs an explicit baseline_ref"
        );
        return Ok(facts.baseline.is_some().then_some(BaselineChange::Drop));
    }
    let named = dep.and_then(|dep| facts.deps[dep].dep.final_sha.as_deref());
    let detail = format!(
        r#"no verification baseline can be computed: {why}. The lane's adoption enforces one, so end it with plan_manage edit_node(patch_ref={{kind:"owner", id:"<another agent>"}}) (it may be changed back), rerun reconcile_upstream, then lane_verify with baseline_ref {}"#,
        named.unwrap_or("naming the upstream's final commit")
    );
    let record = needs(ReconcileReason::NoSafeBase, &detail, Vec::new());
    Err(Failure { dep, record })
}
