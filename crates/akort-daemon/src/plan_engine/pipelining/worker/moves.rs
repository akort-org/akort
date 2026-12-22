//! Journals a move, lets git perform it, and closes the journal by where the branch really is.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use tonic::Status;

use super::super::git::{GitError, RepoGit, needs};
use super::super::{Move, NeedsReconcile, ReconcileReason, locate, store};
use super::claim::{self, Claim};
use super::settle::{self, Settlement};
use super::{StopAt, write};
use crate::daemon::AkortDaemon;
use crate::error::Rejection;
use crate::storage::Tx;

/// Where the journaled branch was found.
#[derive(Debug)]
enum Landing {
    Moved,
    /// Still at the old tip, with the reason if that is not simply a run that never got to git.
    Unmoved(Option<NeedsReconcile>),
    Interrupted {
        found: Option<String>,
        record: NeedsReconcile,
    },
}

enum Ready {
    Go,
    /// The branch or its worktree is not where the journal says; git must not run.
    Not(Option<NeedsReconcile>),
}

const DIRTY: &str = "the lane's worktree has uncommitted or untracked files; commit them, or after an interrupted move run git restore --staged --worktree :/, then rerun reconcile_upstream";

async fn branch_tip(git: &RepoGit, record: &Move) -> Result<Option<String>, GitError> {
    git.commit(&format!("refs/heads/{}", record.branch)).await
}

/// What in the journaled worktree forbids the move, if it still is a worktree of the bound repository at all.
async fn obstacle(git: &RepoGit, record: &Move) -> Result<Option<NeedsReconcile>, GitError> {
    let worktree = Path::new(&record.worktree_path);
    if !git.owns(worktree).await? {
        return Ok(Some(locate::foreign(worktree)));
    }
    let paths = git.dirty(worktree).await?;
    Ok((!paths.is_empty()).then(|| needs(ReconcileReason::WorktreeDirty, DIRTY, paths)))
}

async fn ready(git: &RepoGit, record: &Move) -> Result<Ready, GitError> {
    // A reset to an older ancestor would still fast-forward, so only the exact old tip may move.
    if let Some(head) = git.head(Path::new(&record.worktree_path)).await?
        && (head.branch.as_ref(), head.tip.as_ref())
            != (Some(&record.branch), Some(&record.old_tip))
    {
        return Ok(Ready::Not(None));
    }
    Ok(match obstacle(git, record).await? {
        None => Ready::Go,
        refusal => Ready::Not(refusal),
    })
}

/// Runs the fast-forward if the lane is still as journaled; returns why it was refused.
async fn advance(git: &RepoGit, record: &Move) -> Option<NeedsReconcile> {
    let worktree = Path::new(&record.worktree_path);
    let done = match ready(git, record).await {
        Ok(Ready::Go) => git.fast_forward(worktree, &record.new_tip).await,
        Ok(Ready::Not(refusal)) => return refusal,
        Err(error) => Err(error),
    };
    done.map_or_else(|error| Some(error.into()), |moved| moved.refusal())
}

fn interrupted(record: &Move, found: Option<String>, unreadable: Option<GitError>) -> Landing {
    let (branch, old, new) = (&record.branch, &record.old_tip, &record.new_tip);
    let at = match (&found, &unreadable) {
        (Some(found), _) => format!("is at {found}"),
        (None, None) => "is gone".to_owned(),
        (None, Some(error)) => format!("cannot be read: {}", error.stderr),
    };
    let detail = format!(
        "a move of branch {branch:?} from {old} to {new} was interrupted and the branch now {at}; check the lane, then rerun reconcile_upstream"
    );
    Landing::Interrupted {
        found,
        record: needs(ReconcileReason::MoveInterrupted, &detail, Vec::new()),
    }
}

async fn land(git: &RepoGit, record: &Move, refusal: Option<NeedsReconcile>) -> Landing {
    match branch_tip(git, record).await {
        Ok(Some(tip)) if tip == record.new_tip => Landing::Moved,
        Ok(Some(tip)) if tip == record.old_tip => Landing::Unmoved(refusal),
        Ok(found) => interrupted(record, found, None),
        Err(error) => interrupted(record, None, Some(error)),
    }
}

/// Closes the journal and settles what the landing means; `claim` is absent when no run of this process made it.
fn close(
    tx: &mut Tx,
    node_id: &str,
    record: Move,
    landing: Landing,
    claim: Option<&Claim>,
) -> Result<(), Rejection> {
    if tx.internal_ref().pipelining.moves.get(node_id) != Some(&record) {
        tracing::warn!(%node_id, "the journaled move was removed before it was settled");
        return claim.map_or(Ok(()), |claim| {
            claim::release(tx, claim, "the journaled move was removed")
        });
    }
    store::close_move(tx, node_id)?;
    let finished = tx
        .internal_ref()
        .nodes
        .get(node_id)
        .is_none_or(|meta| meta.done);
    if finished {
        tracing::error!(%node_id, ?landing, "a node finished while its worktree move was open");
        return claim.map_or(Ok(()), |claim| claim::finish(tx, claim));
    }
    let explicit = claim.and_then(|claim| claim.seen.facts.explicit.clone());
    let now = claim::gather(tx, node_id, explicit)?;
    let facts = &now.facts;
    let same_repo = facts
        .repo
        .as_ref()
        .is_some_and(|repo| repo.repo_root == Path::new(&record.repo_root));
    let mut again = None;
    let settlement = match landing {
        // Only what git did to the old checkout still counts, not what was planned for it.
        landing if !same_repo || !facts.still_support(&record.plan) => {
            tracing::warn!(%node_id, same_repo, ?landing, "the journaled plan no longer fits the lane; planning again");
            again = Some("the lane's recorded state changed during the move");
            let tip = match landing {
                Landing::Moved => Some(record.new_tip),
                Landing::Interrupted { found, .. } => Some(found.unwrap_or(record.new_tip)),
                Landing::Unmoved(_) => None,
            };
            tip.map(Settlement::evidence_only)
        }
        Landing::Moved => {
            if claim.is_some_and(|claim| claim.seen != now) {
                again = Some("the lane's recorded state changed during the move");
            }
            Some(Settlement {
                tip: Some(record.new_tip),
                moved: true,
                plan: record.plan,
                observations: BTreeMap::new(),
            })
        }
        Landing::Unmoved(None) => {
            again = Some("the lane was not as planned when git was about to move it");
            None
        }
        Landing::Unmoved(Some(refusal)) => Some(Settlement::refusal(facts, &refusal)),
        Landing::Interrupted { found, record: why } => Some(Settlement {
            tip: Some(found.unwrap_or(record.new_tip)),
            moved: true,
            ..Settlement::refusal(facts, &why)
        }),
    };
    if let Some(settlement) = settlement {
        settle::apply(tx, facts, settlement)?;
    }
    match (claim, again) {
        (Some(claim), Some(why)) => claim::release(tx, claim, why),
        (Some(claim), None) => claim::finish(tx, claim),
        (None, _) => claim::ensure_queued(tx, node_id),
    }
}

/// Journals `record`, moves the worktree and settles; nothing is written if the claim was overtaken.
pub(super) async fn run(
    daemon: &AkortDaemon,
    claim: &Arc<Claim>,
    git: &RepoGit,
    record: Move,
    stop: StopAt,
) -> Result<(), Status> {
    let (held, entry) = (claim.clone(), record.clone());
    let journaled = write(daemon, move |tx| {
        if let Some(why) = claim::overtaken(tx, &held)? {
            claim::release(tx, &held, why)?;
            return Ok(false);
        }
        store::open_move(tx, held.node_id(), entry)?;
        Ok(true)
    })
    .await?;
    if !journaled || stop == StopAt::Journaled {
        return Ok(());
    }
    let refusal = advance(git, &record).await;
    if stop == StopAt::RefMoved {
        return Ok(());
    }
    land_and_close(daemon, claim, git, record, refusal).await
}

/// Ends the move of a live run after git was done with it.
pub(super) async fn land_and_close(
    daemon: &AkortDaemon,
    claim: &Arc<Claim>,
    git: &RepoGit,
    record: Move,
    refusal: Option<NeedsReconcile>,
) -> Result<(), Status> {
    if let Some(refusal) = &refusal {
        tracing::warn!(node_id = claim.node_id(), reason = ?refusal.reason, detail = %refusal.detail, "git did not move the lane");
    }
    let landing = land(git, &record, refusal).await;
    let claim = claim.clone();
    write(daemon, move |tx| {
        close(tx, claim.node_id(), record, landing, Some(&claim))
    })
    .await
}

/// Resolves a move whose run died, and queues a run on fresh facts.
pub(super) async fn resolve_open(
    daemon: &AkortDaemon,
    node_id: &str,
    record: Move,
) -> Result<(), Status> {
    let landing = match RepoGit::open(Path::new(&record.repo_root)).await {
        Ok(git) => {
            let refusal = obstacle(&git, &record).await.unwrap_or_else(|error| {
                tracing::warn!(%node_id, detail = %error.stderr, "worktree of an interrupted move not readable");
                None
            });
            land(&git, &record, refusal).await
        }
        Err(error) => interrupted(&record, None, Some(error)),
    };
    tracing::warn!(%node_id, old_tip = %record.old_tip, new_tip = %record.new_tip, ?landing, "resolving an interrupted worktree move");
    let node_id = node_id.to_owned();
    write(daemon, move |tx| close(tx, &node_id, record, landing, None)).await
}
