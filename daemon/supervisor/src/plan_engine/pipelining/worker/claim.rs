//! The outbox row of one run, and the facts it was claimed on.

use akort_daemon_kernel::mesh::interlock;
use akort_proto::v1;
use rusqlite::{OptionalExtension as _, params};

use super::super::reconcile::{DepFacts, Facts};
use super::super::{
    ExplicitRequest, Intent, IntentClaim, RECONCILE_DONE, RECONCILE_KIND, RepoBinding, gate, locate,
};
use super::settle;
pub(crate) use crate::bound::reconcile_wait::Answered;
use crate::error::{Rejection, issue};
use crate::plan_engine::{current_adoption, current_pr, has_live_adoption_with_stamp, live_node};
use crate::state::DaemonState;
use crate::storage::{Tx, blob_payload};

/// Runs of one row before it is given up, so a lane that never holds still cannot loop.
pub(super) const MAX_CLAIMS: u64 = 8;

/// Everything a plan is based on; a later transaction acts on it only while it is still equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub facts: Facts,
    /// `(owner_epoch, owner_environment_id)` of the mission.
    owner: (u64, String),
}

#[derive(Debug)]
pub(super) struct Claim {
    pub intent: IntentClaim,
    pub seen: Snapshot,
}

impl Claim {
    pub(super) fn node_id(&self) -> &str {
        &self.seen.facts.node_id
    }
}

pub(super) fn sql_error(error: rusqlite::Error) -> Rejection {
    tracing::error!(%error, "reconcile ledger statement failed");
    issue(v1::IssueCode::Unsupported)
}

/// Why there is nothing left to reconcile for the node.
pub(super) fn retired(state: &DaemonState, node_id: &str) -> Option<&'static str> {
    let meta = state.internal.nodes.get(node_id);
    let (Some(meta), Some(_)) = (meta, state.get::<v1::PlanNode>(node_id)) else {
        return Some("the node is gone");
    };
    if meta.done {
        return Some("the node is done");
    }
    if state.internal.pipelining.deps_of(node_id).next().is_none() {
        return Some("the node has no speculative upstream");
    }
    if current_pr(state, node_id).is_err() {
        return Some("the order of the node's linked PRs is corrupt");
    }
    state
        .get::<v1::Mission>(&meta.mission_id)
        .is_some_and(|mission| mission.archived)
        .then_some("the mission is archived")
}

/// Reads the node's facts as they are in this transaction.
pub(super) fn gather(
    tx: &Tx,
    node_id: &str,
    explicit: Option<ExplicitRequest>,
) -> Result<Snapshot, Rejection> {
    let state = tx.state();
    let node = live_node(tx, node_id)?;
    let mission_id = state
        .internal
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.clone())
        .unwrap_or_default();
    let owner = state
        .internal
        .missions
        .get(&mission_id)
        .map(|meta| (meta.owner_epoch, meta.owner_environment_id.clone()))
        .unwrap_or_default();
    let dispatched = match interlock::dispatch_active(tx, &mission_id, Some(node_id)) {
        Ok(()) => false,
        Err(held) if held.code() == Some(v1::IssueCode::OwnershipUncertain) => true,
        Err(failed) => return Err(failed),
    };
    let adopted = has_live_adoption_with_stamp(state, tx.sql(), &mission_id, node_id)?;
    let pipelining = &state.internal.pipelining;
    let deps = pipelining.deps_of(node_id).map(|(id, dep)| DepFacts {
        prerequisite_id: id.to_owned(),
        dep: dep.clone(),
        current_mark: pipelining.mark(id).map(|mark| mark.sha.clone()),
        bumps: gate::live_bumps(state, node_id, dep),
    });
    let facts = Facts {
        node_id: node_id.to_owned(),
        explicit,
        remote: dispatched || !(owner.1.is_empty() || owner.1 == tx.env),
        repo: RepoBinding::current(tx, node_id)?,
        locator: locate::locator(state, &node)?,
        evidence_head: gate::evidence_head(state, &node)?.map(str::to_owned),
        adopted_at: current_adoption(state, node_id)
            .filter(|_| adopted)
            .and_then(|record| record.adopted_at_sha.clone()),
        baseline: pipelining.baselines.get(node_id).cloned(),
        deps: deps.collect(),
    };
    Ok(Snapshot { facts, owner })
}

/// Claims the oldest pending row that still has work and retires, loudly, the ones that do not.
pub(super) fn next(tx: &mut Tx) -> Result<Option<Claim>, Rejection> {
    loop {
        let row = tx
            .sql()
            .query_row(
                "SELECT intent_key, target_id, payload, CAST(claim_generation AS INTEGER)
                 FROM outbox WHERE kind = ?1 AND state = 'pending'
                 ORDER BY created_cursor, rowid LIMIT 1",
                [RECONCILE_KIND],
                |row| {
                    let generation: i64 = row.get(3)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        blob_payload(row, 2)?,
                        generation.max(0) as u64,
                    ))
                },
            )
            .optional()
            .map_err(sql_error)?;
        let Some((key, node_id, payload, claims)) = row else {
            return Ok(None);
        };
        let mut unusable = retired(tx.state(), &node_id);
        let interrupted = tx.internal_ref().pipelining.moves.contains_key(&node_id);
        if unusable.is_none() && claims >= MAX_CLAIMS && !interrupted {
            settle::give_up(tx, &node_id, "it was interrupted every time")?;
            unusable = Some("it was claimed too often");
        }
        if let Some(why) = unusable {
            tracing::warn!(%key, %node_id, why, "reconcile intent retired without a run");
            let retire =
                "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state = 'pending'";
            tx.sql().execute(retire, [&key]).map_err(sql_error)?;
            tx.wake(RECONCILE_DONE);
            continue;
        }
        let intent = payload
            .and_then(|body| serde_json::from_slice::<Intent>(&body).ok())
            .unwrap_or_else(|| {
                tracing::warn!(%key, %node_id, "undecodable reconcile intent; running it as a background trigger that acknowledges nothing");
                Intent::default()
            });
        let generation = claims + 1;
        tx.sql()
            .execute(
                "UPDATE outbox SET state = 'claimed', claim_generation = ?2
                 WHERE intent_key = ?1 AND state = 'pending'",
                params![key, generation as i64],
            )
            .map_err(sql_error)?;
        let seen = gather(tx, &node_id, intent.explicit)?;
        let intent = IntentClaim { key, generation };
        return Ok(Some(Claim { intent, seen }));
    }
}

/// Why the plan made on `claim` may not be carried out any more; an error if the claim itself was lost.
pub(super) fn overtaken(tx: &Tx, claim: &Claim) -> Result<Option<&'static str>, Rejection> {
    let held: bool = tx
        .sql()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM outbox
             WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2)",
            params![claim.intent.key, claim.intent.generation as i64],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if !held {
        return Err(issue(v1::IssueCode::StaleTurn));
    }
    if let Some(why) = retired(tx.state(), claim.node_id()) {
        return Ok(Some(why));
    }
    let now = gather(tx, claim.node_id(), claim.seen.facts.explicit.clone())?;
    Ok((now != claim.seen).then_some("the lane's recorded state changed during the run"))
}

/// How a claimed row ends.
#[derive(Debug, Clone, Copy)]
pub(super) enum End {
    Done,
    /// Back in the queue for another run.
    Pending,
}

/// Whether `intent` was still claimed and has now ended; the commit wakes whoever that concerns.
pub(super) fn end(tx: &mut Tx, intent: &IntentClaim, end: End) -> Result<bool, Rejection> {
    let (state, woken) = match end {
        End::Done => ("done", RECONCILE_DONE),
        End::Pending => ("pending", RECONCILE_KIND),
    };
    let ended = tx
        .sql()
        .execute(
            "UPDATE outbox SET state = ?3
             WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
            params![intent.key, intent.generation as i64, state],
        )
        .map_err(sql_error)?;
    if ended == 1 {
        tx.wake(woken);
    }
    Ok(ended == 1)
}

fn end_held(tx: &mut Tx, claim: &Claim, how: End) -> Result<(), Rejection> {
    if end(tx, &claim.intent, how)? {
        Ok(())
    } else {
        Err(issue(v1::IssueCode::StaleTurn))
    }
}

pub(super) fn finish(tx: &mut Tx, claim: &Claim) -> Result<(), Rejection> {
    end_held(tx, claim, End::Done)
}

/// Leaves `note` for whoever waits for the claimed call.
pub(super) fn leave_note(tx: &Tx, claim: &Claim, note: String) -> Result<(), Rejection> {
    let answered = Answered {
        explicit: claim.seen.facts.explicit.clone(),
        note: Some(note),
    };
    let payload = serde_json::to_vec(&answered).expect("string-keyed answer always serializes");
    tx.sql()
        .execute(
            "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1",
            params![claim.intent.key, payload],
        )
        .map(drop)
        .map_err(sql_error)
}

/// Puts the row back for a run on fresh facts; the last allowed claim records the failure instead.
pub(super) fn release(tx: &mut Tx, claim: &Claim, why: &str) -> Result<(), Rejection> {
    let IntentClaim { key, generation } = &claim.intent;
    if *generation < MAX_CLAIMS {
        tracing::info!(%key, node_id = claim.node_id(), generation, why, "reconcile run overtaken; planning again");
        return end_held(tx, claim, End::Pending);
    }
    tracing::warn!(%key, node_id = claim.node_id(), generation, why, "reconcile intent given up");
    settle::give_up(tx, claim.node_id(), why)?;
    finish(tx, claim)
}

/// Only valid under the engine lock, where no run of this process holds a claim.
pub(super) fn requeue_stranded(tx: &mut Tx) -> Result<usize, Rejection> {
    let requeue = "UPDATE outbox SET state = 'pending' WHERE kind = ?1 AND state = 'claimed'";
    let requeued = tx
        .sql()
        .execute(requeue, [RECONCILE_KIND])
        .map_err(sql_error)?;
    if requeued > 0 {
        tx.wake(RECONCILE_KIND);
    }
    Ok(requeued)
}
