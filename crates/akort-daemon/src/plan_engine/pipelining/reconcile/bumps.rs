//! Contract bumps: what holds a lane back, and when a lead has acknowledged it.

use std::collections::BTreeMap;

use super::super::git::{GitError, RepoGit, needs};
use super::super::locate::Lane;
use super::super::{
    BumpObservation, ContractBump, NeedsReconcile, ReconcileReason, ReconcileState,
};
use super::{DepFacts, Facts, Outcome};

const SHOWN: usize = 3;

pub(super) enum Bump {
    Clear,
    /// The dep's whole new `consumed_contracts`.
    Acknowledged(BTreeMap<String, u64>),
    /// Forbids any move of the lane.
    Open(NeedsReconcile),
}

fn show(bumps: &[ContractBump]) -> String {
    if bumps.is_empty() {
        return "no bump".to_owned();
    }
    let mut shown: Vec<String> = bumps
        .iter()
        .take(SHOWN)
        .map(|bump| format!("{} v{}->v{}", bump.name, bump.consumed, bump.published))
        .collect();
    if bumps.len() > SHOWN {
        shown.push(format!("{} more", bumps.len() - SHOWN));
    }
    shown.join(", ")
}

/// The stored observation of these exact bumps, or a new one at `tip`.
async fn observation(
    git: &RepoGit,
    dep: &DepFacts,
    tip: &str,
) -> Result<BumpObservation, GitError> {
    if let Some(stored) = &dep.dep.bump
        && stored.bumps == dep.bumps
    {
        if git.commit(&stored.observed_tip).await?.is_some() {
            return Ok(stored.clone());
        }
        tracing::warn!(
            prerequisite_id = %dep.prerequisite_id,
            observed_tip = %stored.observed_tip,
            tip,
            "the tip at which a contract bump was first seen is gone; observing it again"
        );
    }
    Ok(BumpObservation {
        bumps: dep.bumps.clone(),
        observed_tip: tip.to_owned(),
    })
}

/// Why the live bumps of `dep` are not acknowledged; `None` when this run acknowledges them.
async fn objection(
    facts: &Facts,
    dep: &DepFacts,
    lane: &Lane,
    git: &RepoGit,
) -> Result<Option<NeedsReconcile>, GitError> {
    let open = |detail: String, paths| {
        let record = needs(ReconcileReason::ContractBumped, &detail, paths);
        Ok(Some(record))
    };
    let (live, tip) = (show(&dep.bumps), &lane.tip);
    let observed = observation(git, dep, tip).await?.observed_tip;
    let adapt = format!(
        "contract {live}: adapt the lane and commit on top of {observed} (git commit --allow-empty if it is compatible), then rerun reconcile_upstream"
    );
    let Some(request) = &facts.explicit else {
        return open(adapt, Vec::new());
    };
    let seen = request
        .bumps
        .get(&dep.prerequisite_id)
        .map_or(&[][..], Vec::as_slice);
    if seen != dep.bumps || request.tip.as_ref() != Some(tip) {
        let seen_tip = request.tip.as_deref().unwrap_or("an unreadable tip");
        let seen = show(seen);
        tracing::warn!(
            node_id = %facts.node_id,
            prerequisite_id = %dep.prerequisite_id,
            seen_tip,
            tip,
            seen,
            live,
            "reconcile_upstream was overtaken; no contract bump acknowledged"
        );
        let detail = format!(
            "the call was overtaken and acknowledged nothing: it saw {seen_tip} with {seen}, now the lane is at {tip} with {live}; check the lane, then rerun reconcile_upstream"
        );
        return open(detail, Vec::new());
    }
    if observed == *tip {
        return open(adapt, Vec::new());
    }
    if !git.contains(&observed, tip).await? {
        let detail = format!(
            "contract {live}: lane commit {tip} does not descend from {observed}, where the bump was first seen; git merge -s ours {observed} restores that, then rerun reconcile_upstream"
        );
        return open(detail, Vec::new());
    }
    if let Some(worktree) = &lane.worktree {
        let dirty = git.dirty(worktree).await?;
        if !dirty.is_empty() {
            let detail = format!(
                "contract {live}: not acknowledged while the lane's worktree has uncommitted or untracked files; commit or move them, then rerun reconcile_upstream"
            );
            return open(detail, dirty);
        }
    }
    Ok(None)
}

pub(super) async fn check(
    facts: &Facts,
    dep: &DepFacts,
    lane: &Result<Lane, NeedsReconcile>,
    git: &RepoGit,
) -> Bump {
    if dep.bumps.is_empty() {
        return Bump::Clear;
    }
    let objection = match lane {
        Ok(lane) => objection(facts, dep, lane, git).await,
        Err(lost) => Ok(Some(lost.clone())),
    };
    match objection.unwrap_or_else(|error| Some(error.into())) {
        Some(record) => Bump::Open(NeedsReconcile {
            bumped_contracts: dep.bumps.clone(),
            ..record
        }),
        None => {
            let mut versions = dep.dep.consumed_contracts.clone();
            let taken = dep.bumps.iter().map(|b| (b.name.clone(), b.published));
            versions.extend(taken);
            Bump::Acknowledged(versions)
        }
    }
}

/// The record of an open bump on a dep that is blocked as well; the block's paths win.
pub(super) fn join(open: NeedsReconcile, blocked: NeedsReconcile) -> NeedsReconcile {
    let detail = format!("{}; also {}", open.detail, blocked.detail);
    let (paths, paths_total) = if blocked.paths.is_empty() {
        (open.paths, open.paths_total)
    } else {
        (blocked.paths, blocked.paths_total)
    };
    NeedsReconcile {
        paths,
        paths_total,
        bumped_contracts: open.bumped_contracts,
        ..needs(open.reason, &detail, Vec::new())
    }
}

/// The observations a settle of `outcome` has to store, by prerequisite id; empty when none changes.
pub(in crate::plan_engine::pipelining) async fn new_observations(
    facts: &Facts,
    outcome: &Outcome,
    git: &RepoGit,
) -> Result<BTreeMap<String, BumpObservation>, GitError> {
    let mut changed = BTreeMap::new();
    let Some(tip) = &outcome.tip else {
        return Ok(changed);
    };
    for (dep, update) in facts.deps.iter().zip(&outcome.plan.updates) {
        // Any other reason means the branch was not read, so `tip` is not where the bump was seen.
        if !matches!(&update.state, ReconcileState::NeedsReconcile(record) if record.reason == ReconcileReason::ContractBumped)
        {
            continue;
        }
        let seen = observation(git, dep, tip).await?;
        if dep.dep.bump.as_ref() != Some(&seen) {
            changed.insert(dep.prerequisite_id.clone(), seen);
        }
    }
    Ok(changed)
}
