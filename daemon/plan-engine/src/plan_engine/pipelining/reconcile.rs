//! Decides how a lane absorbs its final upstreams; pure facts and git reads, no state writes.

mod baseline;
mod bumps;
mod upstream;

use super::git::{RepoGit, needs};
use super::locate::{self, Lane};
use super::{
    Basis, ContractBump, DepUpdate, ExplicitRequest, Locator, NeedsReconcile, Plan, Proof,
    ReconcileBaseline, ReconcileReason, ReconcileState, RepoBinding, SpeculativeDep,
};
#[cfg(test)]
pub(super) use baseline::{Unbuilt, absorb};
use bumps::Bump;
#[doc(hidden)]
pub use bumps::new_observations;
use upstream::{Standing, held_upstream, judge, rewind_record};

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct DepFacts {
    pub prerequisite_id: String,
    pub dep: SpeculativeDep,
    pub current_mark: Option<String>,
    pub bumps: Vec<ContractBump>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct Facts {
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

impl DepFacts {
    /// Whether a run at `tip` has nothing left to record: no bump, and what upstream gave so far proven there.
    #[doc(hidden)]
    pub fn fulfilled_at(&self, tip: &str) -> bool {
        let dep = &self.dep;
        self.bumps.is_empty()
            && dep.proof.as_ref().is_some_and(|proof| {
                let proven = Some(&proof.upstream_sha);
                let owed = match &dep.final_sha {
                    Some(_) => proven == dep.final_sha.as_ref(),
                    None => proven == Some(&dep.base_sha) || proven == self.current_mark.as_ref(),
                };
                proof.tip == tip && owed
            })
            && match dep.final_sha {
                Some(_) => dep.state.settled(),
                None => dep.state == ReconcileState::None,
            }
    }
}

impl Facts {
    fn basis(&self, dep: &DepFacts) -> Basis {
        Basis {
            locator: self.locator.clone(),
            base_sha: dep.dep.base_sha.clone(),
            final_sha: dep.dep.final_sha.clone(),
            adopted_at: self.adopted_at.clone(),
            baseline: self.baseline.clone(),
        }
    }

    /// Whether `plan` was made on these inputs; marks and bumps are not among them.
    #[doc(hidden)]
    pub fn still_support(&self, plan: &Plan) -> bool {
        plan.updates.len() == self.deps.len()
            && self.deps.iter().zip(&plan.updates).all(|(dep, update)| {
                update.prerequisite_id == dep.prerequisite_id && update.basis == self.basis(dep)
            })
    }
}

/// `tip` is where the lane ends up; `move_from` is set when git still has to move it there.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct Outcome {
    /// The lane's branch tip this was planned on; `None` when it could not be read.
    pub branch_tip: Option<String>,
    pub tip: Option<String>,
    pub move_from: Option<Lane>,
    pub plan: Plan,
    /// What an explicit call has to be told: the lane had left the tip it named.
    pub note: Option<String>,
}

/// The outcome of a run that cannot start, before any repository is opened.
#[doc(hidden)]
pub fn preflight(facts: &Facts) -> Option<Outcome> {
    let (reason, detail) = if facts.remote {
        (
            ReconcileReason::RemoteWorktree,
            "the lane runs on another host; rerun reconcile_upstream after its dispatch settles",
        )
    } else if facts.repo.is_none() {
        (
            ReconcileReason::WorktreeUnresolved,
            "the lane's project has no bound repository; bind one, then rerun reconcile_upstream",
        )
    } else {
        return None;
    };
    Some(refuse(facts, &needs(reason, detail, Vec::new())))
}

/// Records `record` on every dep and moves nothing.
#[doc(hidden)]
pub fn refuse(facts: &Facts, record: &NeedsReconcile) -> Outcome {
    let updates = facts.deps.iter().map(|dep| DepUpdate {
        prerequisite_id: dep.prerequisite_id.clone(),
        basis: facts.basis(dep),
        state: ReconcileState::NeedsReconcile(NeedsReconcile {
            bumped_contracts: dep.bumps.clone(),
            ..record.clone()
        }),
        proof: dep.dep.proof.clone(),
        acknowledged: None,
    });
    Outcome {
        branch_tip: None,
        tip: None,
        move_from: None,
        plan: Plan {
            updates: updates.collect(),
            baseline: None,
        },
        note: None,
    }
}

/// The commit the lane is judged at: the evidence head while it still suffices, else the branch tip.
async fn start_tip(
    facts: &Facts,
    lane: &Result<Lane, NeedsReconcile>,
    git: &RepoGit,
) -> Result<String, NeedsReconcile> {
    let head = match &facts.evidence_head {
        Some(head) => git.commit(head).await?,
        None => None,
    };
    let about_the_branch =
        facts.explicit.is_some() || facts.deps.iter().any(|dep| !dep.bumps.is_empty());
    if let (false, Some(head)) = (about_the_branch, &head) {
        let mut suffices = true;
        for dep in &facts.deps {
            suffices = suffices && held_upstream(git, dep, head).await?.is_some();
        }
        if suffices {
            return Ok(head.clone());
        }
    }
    match (lane, head) {
        (Ok(lane), _) => Ok(lane.tip.clone()),
        (Err(lost), Some(head)) => {
            tracing::warn!(
                node_id = %facts.node_id,
                evidence_head = %head,
                reason = ?lost.reason,
                detail = %lost.detail,
                "lane branch not found; reconciling against its evidence head"
            );
            Ok(head)
        }
        (Err(lost), None) => Err(lost.clone()),
    }
}

/// Whether the lane's worktree can be moved from `from` to `to`.
async fn check_movable(
    lane: &Result<Lane, NeedsReconcile>,
    from: &str,
    to: &str,
    git: &RepoGit,
) -> Result<(), NeedsReconcile> {
    let lane = lane.as_ref().map_err(Clone::clone)?;
    let Some(worktree) = &lane.worktree else {
        let detail = format!(
            "branch {:?} is not checked out in any worktree, so it cannot be moved; git switch to it in the lane's worktree, then rerun reconcile_upstream",
            lane.branch
        );
        return Err(needs(
            ReconcileReason::WorktreeUnresolved,
            &detail,
            Vec::new(),
        ));
    };
    let dirty = git.dirty(worktree).await?;
    if !dirty.is_empty() {
        let detail = "the lane's worktree has uncommitted or untracked files; commit or move them, then rerun reconcile_upstream";
        return Err(needs(ReconcileReason::WorktreeDirty, detail, dirty));
    }
    let filtered = git.filtered_paths(worktree, from, to).await?;
    if !filtered.is_empty() {
        let detail = "upstream changes files with a content filter, which akortd does not run; git merge the upstream in the lane, then rerun reconcile_upstream";
        return Err(needs(ReconcileReason::ContentFilter, detail, filtered));
    }
    Ok(())
}

/// Set when an explicit call named another tip than the branch has now; it then settles and acknowledges nothing.
fn overtaken(facts: &Facts, branch_tip: Option<&String>) -> Option<String> {
    let request = facts.explicit.as_ref()?;
    if request.tip.as_ref() == branch_tip {
        return None;
    }
    let shown = |tip: Option<&String>| tip.map_or("an unreadable tip", String::as_str).to_owned();
    let (named, found) = (shown(request.tip.as_ref()), shown(branch_tip));
    tracing::warn!(node_id = %facts.node_id, named, found, "the lane moved after reconcile_upstream was called; nothing is settled");
    Some(format!(
        "the call was overtaken and settled nothing: it saw the lane at {named}, now it is at {found}"
    ))
}

/// Every failure becomes a `NeedsReconcile`.
#[doc(hidden)]
pub async fn reconcile(facts: &Facts, git: &RepoGit) -> Outcome {
    if let Some(refused) = preflight(facts) {
        return refused;
    }
    let lane = locate::resolve(git, facts.locator.as_ref()).await;
    let branch_tip = lane.as_ref().ok().map(|lane| lane.tip.clone());
    let start = match start_tip(facts, &lane, git).await {
        Ok(start) => start,
        Err(record) => {
            return Outcome {
                note: overtaken(facts, branch_tip.as_ref()),
                branch_tip,
                ..refuse(facts, &record)
            };
        }
    };
    let note = overtaken(facts, branch_tip.as_ref());
    let mut merged = start.clone();
    let (mut bumps, mut standings) = (Vec::new(), Vec::new());
    for dep in &facts.deps {
        bumps.push(bumps::check(facts, dep, &lane, git).await);
        // A bumped dep reports the same mismatch with its bumps; one already settled here has nothing to lose or gain.
        let current = !dep.bumps.is_empty() || dep.fulfilled_at(&start);
        let standing = match &note {
            Some(note) if !current => {
                let detail = format!("{note}; check the lane, then rerun reconcile_upstream");
                let reason = ReconcileReason::MoveInterrupted;
                Err(needs(reason, &detail, Vec::new()))
            }
            _ => judge(git, facts, dep, &start, &mut merged).await,
        };
        standings.push(standing.unwrap_or_else(Standing::Blocked));
    }
    if merged != start {
        for (dep, standing) in facts.deps.iter().zip(&mut standings) {
            if let (Standing::Holds(_), Some(final_sha)) = (&*standing, &dep.dep.final_sha) {
                match held_upstream(git, dep, &merged).await {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let record = rewind_record(git, facts, dep, final_sha).await;
                        *standing = Standing::Blocked(record.unwrap_or_else(Into::into));
                    }
                    Err(error) => *standing = Standing::Blocked(error.into()),
                }
            }
        }
    }
    let bumped = bumps.iter().any(|bump| matches!(bump, Bump::Open(_)));
    let free = |standings: &[Standing]| {
        !bumped && merged != start && !standings.iter().any(Standing::is_blocked)
    };
    if free(&standings)
        && let Err(record) = check_movable(&lane, &start, &merged, git).await
    {
        for standing in &mut standings {
            if matches!(standing, Standing::Merged) {
                *standing = Standing::Blocked(record.clone());
            }
        }
    }
    // Each failed pass blocks at least one settled dep, so this ends.
    let (moves, settled, baseline) = loop {
        let moves = free(&standings);
        let settled: Vec<bool> = facts
            .deps
            .iter()
            .zip(&standings)
            .zip(&bumps)
            .map(|((dep, standing), bump)| {
                let contained = match standing {
                    Standing::Holds(_) => true,
                    Standing::Merged => moves,
                    Standing::Blocked(_) => false,
                };
                contained && dep.dep.final_sha.is_some() && !matches!(bump, Bump::Open(_))
            })
            .collect();
        match baseline::follow(facts, &settled, git).await {
            Ok(baseline) => break (moves, settled, baseline),
            Err(failure) => {
                for (index, standing) in standings.iter_mut().enumerate() {
                    if settled[index] && failure.dep.is_none_or(|dep| dep == index) {
                        *standing = Standing::Blocked(failure.record.clone());
                    }
                }
            }
        }
    };
    let tip = if moves { merged } else { start };
    let updates = facts
        .deps
        .iter()
        .zip(standings)
        .zip(bumps)
        .zip(settled)
        .map(|(((dep, standing), bump), settled)| {
            let basis = facts.basis(dep);
            update(dep, basis, standing, bump, settled, moves, &tip)
        })
        .collect();
    Outcome {
        branch_tip,
        move_from: lane.ok().filter(|_| moves),
        plan: Plan { updates, baseline },
        tip: Some(tip),
        note,
    }
}

fn update(
    dep: &DepFacts,
    basis: Basis,
    standing: Standing,
    bump: Bump,
    settled: bool,
    moves: bool,
    tip: &str,
) -> DepUpdate {
    let final_sha = dep.dep.final_sha.as_ref();
    let proven = match &standing {
        Standing::Holds(upstream) => Some(upstream),
        Standing::Merged if moves => final_sha,
        Standing::Merged | Standing::Blocked(_) => None,
    };
    let proof = match (proven, &standing) {
        (Some(upstream), _) => Some(Proof {
            upstream_sha: upstream.clone(),
            tip: tip.to_owned(),
        }),
        // The lane lost this upstream, so an older proof must not settle it when P finishes.
        (None, Standing::Blocked(record))
            if record.reason == ReconcileReason::UpstreamNotContained =>
        {
            None
        }
        (None, _) => dep.dep.proof.clone(),
    };
    let (acknowledged, open) = match bump {
        Bump::Clear => (None, None),
        Bump::Acknowledged(observation) => (Some(observation), None),
        Bump::Open(record) => (None, Some(record)),
    };
    let state = match (open, standing) {
        (Some(open), Standing::Blocked(record)) => {
            ReconcileState::NeedsReconcile(bumps::join(open, record))
        }
        (Some(record), _) | (None, Standing::Blocked(record)) => {
            ReconcileState::NeedsReconcile(record)
        }
        (None, _) if !settled => ReconcileState::None,
        (None, _) if final_sha == Some(&dep.dep.base_sha) => ReconcileState::Clean,
        (None, _) => ReconcileState::Reconciled {
            reconciled_sha: tip.to_owned(),
        },
    };
    DepUpdate {
        prerequisite_id: dep.prerequisite_id.clone(),
        basis,
        state,
        proof,
        acknowledged,
    }
}

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;
