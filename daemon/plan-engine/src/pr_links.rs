use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::params;

use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::ledger::{bump, expect_revision, required, revision, target};
use crate::mission::{
    ARCHIVED_PR_PREFIX, archive_history, delete_pending_pr_outbox, landing_prefix,
    live_landing_intents, merge_queue_state, pr_target, restore_history,
};
use crate::state::ref_id;
use crate::storage::{Accepted, Decision, Tx};

/// `plan_engine::link_pr`, then restores the history this lane's earlier link left behind; another lane's history stays archived.
#[doc(hidden)]
pub fn link_pr(tx: &mut Tx, request: &v1::LinkPrRequest) -> Decision {
    let mut accepted = crate::plan_engine::link_pr(tx, request)?;
    let pr_id = ref_id(&accepted.result);
    if pr_id.starts_with(ARCHIVED_PR_PREFIX) {
        return Err(invalid());
    }
    let lane_id = required(target(&request.meta)?.node_id.as_ref())?;
    if restore_history(tx, &pr_id, &lane_id) == 0 {
        return Ok(accepted);
    }
    let open = tx
        .rows::<v1::ReviewThread>()
        .values()
        .filter(|thread| thread.pr_id == pr_id && !thread.resolved)
        .count() as u64;
    if let Some(mut pr) = tx.get::<v1::PullRequest>(&pr_id).cloned() {
        pr.unresolved_count = open;
        accepted.revision = bump(&mut pr.r#ref);
        accepted.result = pr.r#ref.clone();
        tx.put(pr);
    }
    Ok(accepted)
}

/// Detaches a PR from its lane; its review threads and guide are archived for a relink to that lane; its checks are dropped for the next sync to re-observe. Refused once a merge is queued, in flight or settled.
#[doc(hidden)]
pub fn unlink_pr(tx: &mut Tx, request: &v1::UnlinkPrRequest) -> Decision {
    let mut pr = pr_target(tx, &request.meta)?;
    expect_revision(&request.meta, revision(&pr.r#ref))?;
    if matches!(
        merge_queue_state(&pr),
        Some(
            v1::MergeQueueState::Queued
                | v1::MergeQueueState::Merging
                | v1::MergeQueueState::Merged
        )
    ) || !live_landing_intents(tx, &pr, None)?.is_empty()
    {
        return Err(issue(IssueCode::GateBlocked));
    }
    let pr_id = ref_id(&pr.r#ref);
    crate::plan_engine::pr_order::on_unlinked(tx, &pr.lane_id, &pr_id)?;
    if pr.watched {
        let unwatch = v1::WatchPrRequest {
            meta: request.meta.clone(),
            enabled: false,
        };
        crate::plan_engine::watch_pr(tx, &unwatch)?;
    }
    let checks: Vec<String> = tx
        .rows::<v1::PrCheck>()
        .iter()
        .filter(|(_, check)| check.pr_id == pr_id)
        .map(|(key, _)| key.clone())
        .collect();
    for key in checks {
        tx.remove::<v1::PrCheck>(&key);
    }
    crate::pr_sync::clear_pr_files(tx, &pr_id)?;
    delete_pending_pr_outbox(tx, &pr_id, None)?;
    archive_history(tx, &pr_id, &pr.lane_id);
    tx.remove::<v1::PullRequest>(&pr_id);
    let rev = bump(&mut pr.r#ref);
    Ok(Accepted::completed(rev, pr.r#ref))
}

/// Reverses an approval or a merge that has not started: cancels the unclaimed landing intent and leaves the PR visibly withdrawn.
#[doc(hidden)]
pub fn withdraw_merge(tx: &mut Tx, request: &v1::WithdrawMergeRequest) -> Decision {
    let mut pr = pr_target(tx, &request.meta)?;
    expect_revision(&request.meta, revision(&pr.r#ref))?;
    if request.head_sha.is_empty() {
        return Err(invalid());
    }
    if request.head_sha != pr.head_sha {
        return Err(revision_conflict(revision(&pr.r#ref))
            .with_winner(pr.r#ref.clone().unwrap_or_default()));
    }
    let state = merge_queue_state(&pr);
    match state {
        Some(v1::MergeQueueState::Merged | v1::MergeQueueState::Failed) => {
            return Err(issue(IssueCode::GateBlocked));
        }
        Some(v1::MergeQueueState::Withdrawn) => {
            return Ok(Accepted::completed(revision(&pr.r#ref), pr.r#ref));
        }
        _ => {}
    }
    let intents = live_landing_intents(tx, &pr, Some(&request.head_sha))?;
    if intents.iter().any(|(_, state)| state != "pending") {
        return Err(issue(IssueCode::GateBlocked));
    }
    let stage_prefix = format!("{}:", landing_prefix(&pr, Some(&request.head_sha)));
    let dispatched = tx
        .rows::<v1::LandingStage>()
        .range(stage_prefix.clone()..)
        .take_while(|(id, _)| id.starts_with(&stage_prefix))
        .any(|(_, stage)| {
            stage.lane_id == pr.lane_id
                && stage.state.is_some_and(|s| {
                    s == v1::LandingStageState::Running as i32
                        || s == v1::LandingStageState::Succeeded as i32
                })
        });
    if dispatched {
        return Err(issue(IssueCode::GateBlocked));
    }
    let queued = matches!(
        state,
        Some(v1::MergeQueueState::Queued | v1::MergeQueueState::Merging)
    );
    if state == Some(v1::MergeQueueState::Merging) && intents.is_empty() {
        return Err(issue(IssueCode::GateBlocked));
    }
    if !queued && intents.is_empty() && pr.approved_head_sha.is_none() {
        return Err(not_found());
    }
    for (key, _) in &intents {
        tx.sql
            .execute(
                "DELETE FROM outbox WHERE intent_key = ?1 AND state = 'pending'",
                params![key],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
    }
    let pending_stages: Vec<String> = tx
        .rows::<v1::LandingStage>()
        .range(stage_prefix.clone()..)
        .take_while(|(id, _)| id.starts_with(&stage_prefix))
        .filter(|(_, stage)| {
            stage.state == Some(v1::LandingStageState::Pending as i32)
                && stage.lane_id == pr.lane_id
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in pending_stages {
        tx.remove::<v1::LandingStage>(&id);
    }
    delete_pending_pr_outbox(
        tx,
        &ref_id(&pr.r#ref),
        Some(crate::pr_sync::OUTBOX_KIND_FORGE_APPROVE),
    )?;
    pr.approved_head_sha = None;
    if queued || !intents.is_empty() {
        pr.queue_state = Some(v1::MergeQueueState::Withdrawn as i32);
    }
    let rev = bump(&mut pr.r#ref);
    let result = pr.r#ref.clone();
    tx.put(pr);
    Ok(Accepted::completed(rev, result))
}
