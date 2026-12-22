//! The off-lock half of a run: plan, keep the baseline alive, and check that the lane held still.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use sha2::{Digest as _, Sha256};
use tonic::Status;

use super::super::git::{GitError, Head, Held, RepoGit, needs};
use super::super::locate;
use super::super::reconcile::{self, Facts, Outcome};
use super::super::{BaselineChange, Move, NeedsReconcile, ReconcileReason};
use super::claim::Claim;
use super::settle::Settlement;
use crate::daemon::AkortDaemon;

const BASELINE_REFS: &str = "refs/akort/baseline/";

/// A plan that has touched no ref yet.
pub(super) struct Draft {
    /// `None` when the run ended before a repository was opened.
    git: Option<RepoGit>,
    outcome: Outcome,
    observations: BTreeMap<String, super::super::BumpObservation>,
}

pub(super) enum Next {
    Replan(String),
    /// With what an explicit call has to be told.
    Settle(Settlement, Option<String>),
    Move {
        git: RepoGit,
        record: Move,
    },
}

/// Why the lane is no longer as it was planned on; its tip is the last thing read, right before the caller relies on it.
async fn moved_on(
    git: &RepoGit,
    facts: &Facts,
    planned: Option<&String>,
    acknowledges: bool,
) -> Option<String> {
    let lane = match (locate::resolve(git, facts.locator.as_ref()).await, planned) {
        (Ok(lane), _) => lane,
        // Unreadable before and after: the plan is about that.
        (Err(_), None) => return None,
        (Err(lost), Some(_)) => {
            let detail = lost.detail;
            return Some(format!(
                "the lane's branch could not be read again: {detail}"
            ));
        }
    };
    let at = Head {
        branch: Some(lane.branch.clone()),
        tip: planned.cloned(),
    };
    let held = match &lane.worktree {
        // An acknowledgement speaks for a commit, not for later edits.
        Some(worktree) if acknowledges => git.held(worktree, &at, None).await,
        _ if at.tip.as_ref() == Some(&lane.tip) => Ok(Held::Still),
        _ => Ok(Held::Left),
    };
    match held {
        Ok(Held::Still) => None,
        Ok(Held::Left) => Some(format!(
            "the lane's branch left {} while it was being planned",
            planned.map_or("an unreadable tip", String::as_str)
        )),
        Ok(Held::Foreign) => Some("another repository took the lane's worktree".to_owned()),
        Ok(Held::InTheWay { why, .. }) => Some(why.to_owned()),
        Err(error) => Some(NeedsReconcile::from(error).detail),
    }
}

/// A run that ended before anything was read from the lane.
fn ended(outcome: Outcome) -> Draft {
    Draft {
        git: None,
        outcome,
        observations: BTreeMap::new(),
    }
}

/// Plans the run; it only adds unreachable objects, so shutdown may cut it short.
pub(super) async fn draft(daemon: &AkortDaemon, facts: &Facts) -> Result<Draft, Status> {
    let mut shutdown = daemon.shutdown_receiver();
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|stopped| *stopped) => Err(Status::unavailable("akortd is shutting down")),
        draft = plan(facts) => Ok(draft),
    }
}

async fn plan(facts: &Facts) -> Draft {
    if let Some(outcome) = reconcile::preflight(facts) {
        return ended(outcome);
    }
    // `preflight` refuses a lane without a repository, and an empty path cannot be opened.
    let repo_root = facts.repo.as_ref().map(|repo| repo.repo_root.as_path());
    let git = match RepoGit::open(repo_root.unwrap_or(Path::new(""))).await {
        Ok(git) => git,
        Err(error) => return ended(reconcile::refuse(facts, &error.into())),
    };
    let outcome = reconcile::reconcile(facts, &git).await;
    match reconcile::new_observations(facts, &outcome, &git).await {
        Ok(observations) => Draft {
            git: Some(git),
            outcome,
            observations,
        },
        Err(error) => ended(reconcile::refuse(facts, &error.into())),
    }
}

fn baseline_ref(node_id: &str) -> String {
    let digest = Sha256::digest(node_id.as_bytes());
    let short: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{BASELINE_REFS}{short}")
}

/// Points the lane's baseline ref at `sha` and deletes the refs of finished nodes.
async fn keep_baseline(
    daemon: &AkortDaemon,
    git: &RepoGit,
    node_id: &str,
    sha: &str,
) -> Result<(), GitError> {
    git.keep_ref(&baseline_ref(node_id), sha).await?;
    let mut keep: BTreeSet<String> = daemon.read(|s| {
        let pipelining = &s.internal.pipelining;
        let unfinished = |id: &&String| s.internal.nodes.get(*id).is_some_and(|meta| !meta.done);
        let named = pipelining.baselines.keys().chain(pipelining.moves.keys());
        named
            .filter(unfinished)
            .map(|id| baseline_ref(id))
            .collect()
    });
    keep.insert(baseline_ref(node_id));
    if let Err(error) = git.prune_refs(BASELINE_REFS, &keep).await {
        tracing::warn!(%node_id, detail = %error.stderr, "baseline refs of finished nodes not pruned");
    }
    Ok(())
}

fn journal_entry(claim: &Claim, outcome: Outcome) -> Result<Move, NeedsReconcile> {
    let lost = |what: &str| {
        let detail = format!("the planned move has no {what}; rerun reconcile_upstream");
        needs(ReconcileReason::WorktreeUnresolved, &detail, Vec::new())
    };
    let utf8 = |path: Option<&Path>, what| {
        let shown = path.and_then(|path| path.to_str()).map(str::to_owned);
        shown.ok_or_else(|| lost(what))
    };
    let facts = &claim.seen.facts;
    let lane = outcome.move_from.ok_or_else(|| lost("starting point"))?;
    Ok(Move {
        repo_root: utf8(
            facts.repo.as_ref().map(|repo| repo.repo_root.as_path()),
            "UTF-8 repository path",
        )?,
        worktree_path: utf8(lane.worktree.as_deref(), "UTF-8 worktree path")?,
        branch: lane.branch,
        old_tip: lane.tip,
        new_tip: outcome.tip.ok_or_else(|| lost("target commit"))?,
        plan: outcome.plan,
        intent: Some(claim.intent.clone()),
    })
}

impl Draft {
    #[cfg(test)]
    pub(super) fn after_status(&self, change: impl FnOnce() + Send + 'static) {
        self.git
            .as_ref()
            .expect("a repository")
            .after_status(change);
    }

    /// Decides what the plan leads to; one made on a tip the lane has left leads nowhere.
    pub(super) async fn confirm(self, daemon: &AkortDaemon, claim: &Claim) -> Next {
        let facts = &claim.seen.facts;
        let Self {
            git,
            mut outcome,
            mut observations,
        } = self;
        let note = outcome.note.take();
        if let Some(git) = git {
            let planned = outcome.branch_tip.clone();
            if let Some(BaselineChange::Set(baseline)) = &outcome.plan.baseline
                && let Err(error) = keep_baseline(daemon, &git, &facts.node_id, &baseline.sha).await
            {
                outcome = reconcile::refuse(facts, &error.into());
                observations.clear();
            }
            let mut updates = outcome.plan.updates.iter();
            // Git looks at the files again when it moves the lane, so only a settle in place needs it here.
            let acknowledges =
                outcome.move_from.is_none() && updates.any(|update| update.acknowledged.is_some());
            if let Some(why) = moved_on(&git, facts, planned.as_ref(), acknowledges).await {
                return Next::Replan(why);
            }
            if outcome.move_from.is_some() {
                match journal_entry(claim, outcome) {
                    Ok(record) => return Next::Move { git, record },
                    Err(record) => outcome = reconcile::refuse(facts, &record),
                }
            }
        }
        let settlement = Settlement {
            tip: outcome.tip,
            moved: false,
            plan: outcome.plan,
            observations,
        };
        Next::Settle(settlement, note)
    }
}
