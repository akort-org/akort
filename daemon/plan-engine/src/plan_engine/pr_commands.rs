use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::params;

use super::nodes::live_node;
use super::pr_order;
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::ledger::node_target;
use crate::mission::watchers::insert_cursor;
use crate::mission::{
    bump, completion, mission_of_agent, refresh_mission, required, revision, set_agent_state,
    target,
};
use crate::staging::{STAGED_BATCH_KIND, read_sealed};
use crate::state::ref_id;
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub fn retry_landing(tx: &mut Tx, request: &v1::RetryLandingRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let stage_ref = request.stage_receipt.clone().ok_or_else(invalid)?;
    let mut stage = tx
        .get::<v1::LandingStage>(&stage_ref.id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != stage.lane_id)
    {
        return Err(invalid());
    }
    if tgt
        .entity_id
        .as_deref()
        .is_some_and(|eid| !eid.is_empty() && eid != stage_ref.id && eid != stage.lane_id)
    {
        return Err(invalid());
    }
    let state = stage
        .state
        .and_then(|raw| v1::LandingStageState::try_from(raw).ok());
    if !matches!(
        state,
        Some(v1::LandingStageState::Failed | v1::LandingStageState::Ambiguous)
    ) {
        return Err(issue(IssueCode::GateBlocked));
    }
    stage.state = Some(v1::LandingStageState::Pending as i32);
    let rev = bump(&mut stage.r#ref);
    tx.enqueue(
        format!("{}#retry{rev}", stage_ref.id),
        "retry_landing",
        ("plan_nodes", &stage.lane_id),
        Vec::new(),
    );
    tx.wake_outbox();
    let result = stage.r#ref.clone();
    tx.put(stage);
    Ok(Accepted::intent(rev, result))
}

pub(crate) fn link_pr(tx: &mut Tx, request: &v1::LinkPrRequest) -> Decision {
    let lane_id = node_target(&request.meta)?;
    live_node(tx, &lane_id)?;
    if request.repo_id.is_empty() || request.number == 0 {
        return Err(invalid());
    }
    let id = format!("pr-{}-{}", request.repo_id, request.number);
    if let Some(existing) = tx.get::<v1::PullRequest>(&id)
        && existing.lane_id != lane_id
    {
        return Err(crate::error::conflict_with(
            IssueCode::RevisionConflict,
            existing.r#ref.clone().unwrap_or_default(),
        ));
    }
    pr_order::on_linked(tx, &lane_id, &id)?;
    let linked = tx.get::<v1::PullRequest>(&id).cloned();
    let mut pr = linked.unwrap_or_else(|| v1::PullRequest {
        r#ref: Some(tx.make_ref("prs", &id, 0)),
        forge_key: "github".to_owned(),
        repo_id: request.repo_id.clone(),
        number: request.number,
        lane_id: lane_id.clone(),
        queue_state: Some(v1::MergeQueueState::NotQueued as i32),
        ..Default::default()
    });
    pr.gate_ref = Some(tx.make_ref("lane_blockers", &lane_id, 0));
    let rev = bump(&mut pr.r#ref);
    let result = pr.r#ref.clone();
    tx.put(pr);
    Ok(Accepted::completed(rev, result))
}

const NOTHING_WATCHED_REASON: &str = "No pull request is watched any more.";

#[doc(hidden)]
pub fn watch_pr(tx: &mut Tx, request: &v1::WatchPrRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let pr_id = required(tgt.entity_id.as_ref())?;
    let mut pr = tx
        .get::<v1::PullRequest>(&pr_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != pr.lane_id)
    {
        return Err(invalid());
    }
    pr.watched = request.enabled;
    let rev = bump(&mut pr.r#ref);
    let result = pr.r#ref.clone();
    tx.put(pr);
    let any_watched = tx.rows::<v1::PullRequest>().values().any(|p| p.watched);
    if let Some(mut watcher) = tx.get::<v1::Watcher>("watcher-prs").cloned()
        && watcher.enabled != any_watched
    {
        let internal = tx.internal();
        internal.removed_watcher_missions.remove("watcher-prs");
        internal.removed_watcher_targets.remove("watcher-prs");
        watcher.enabled = any_watched;
        let agent_id = watcher.root_id.clone();
        bump(&mut watcher.r#ref);
        if any_watched {
            let rule_id = ref_id(&watcher.rule_ref);
            insert_cursor(tx, "watcher-prs", &rule_id, watcher.generation)?;
        }
        tx.put(watcher);
        if any_watched {
            set_agent_state(tx, &agent_id, v1::AgentState::Waiting)?;
        } else {
            let reason = Some(NOTHING_WATCHED_REASON.to_owned());
            completion::finish(tx, &agent_id, v1::AgentState::Stopped, reason)?;
        }
        if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    Ok(Accepted::completed(rev, result))
}

#[doc(hidden)]
pub fn approve_pr(tx: &mut Tx, request: &v1::ApprovePrRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let pr_id = required(tgt.entity_id.as_ref())?;
    let mut pr = tx
        .get::<v1::PullRequest>(&pr_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != pr.lane_id)
    {
        return Err(invalid());
    }
    if request.head_sha.is_empty() {
        return Err(invalid());
    }
    if request.head_sha != pr.head_sha {
        return Err(revision_conflict(revision(&pr.r#ref))
            .with_winner(pr.r#ref.clone().unwrap_or_default()));
    }
    pr.approved_head_sha = Some(request.head_sha.clone());
    let rev = bump(&mut pr.r#ref);
    let result = pr.r#ref.clone();
    tx.put(pr);
    let payload = serde_json::to_vec(&crate::pr_sync::ForgeApprovePayload {
        pr_id: pr_id.clone(),
        head_sha: request.head_sha.clone(),
    })
    .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.enqueue(
        format!("forge:approve:{pr_id}:{}:{rev}", request.head_sha),
        crate::pr_sync::OUTBOX_KIND_FORGE_APPROVE,
        ("prs", &pr_id),
        payload,
    );
    tx.wake_outbox();
    Ok(Accepted::completed(rev, result))
}

fn resolve_review_thread_and_pr(
    tx: &Tx,
    thread_id: &str,
    tgt: &v1::Target,
) -> Result<(v1::ReviewThread, v1::PullRequest), crate::error::Rejection> {
    if thread_id.is_empty() {
        return Err(invalid());
    }
    let thread = tx
        .get::<v1::ReviewThread>(thread_id)
        .cloned()
        .ok_or_else(not_found)?;
    let pr = tx
        .get::<v1::PullRequest>(&thread.pr_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .entity_id
        .as_deref()
        .is_some_and(|eid| !eid.is_empty() && eid != thread_id && eid != thread.pr_id)
    {
        return Err(invalid());
    }
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != pr.lane_id)
    {
        return Err(invalid());
    }
    if let Some(target_mission) = tgt.mission_id.as_deref().filter(|m| !m.is_empty()) {
        let pr_mission = tx
            .internal_ref()
            .nodes
            .get(&pr.lane_id)
            .map(|m| m.mission_id.as_str())
            .filter(|m| !m.is_empty());
        if pr_mission != Some(target_mission) {
            return Err(invalid());
        }
    }
    Ok((thread, pr))
}

const MAX_PR_REPLY_BYTES: usize = 64 * 1024;

#[doc(hidden)]
pub fn reply(tx: &mut Tx, request: &v1::ReplyRequest) -> Decision {
    let consumer = target(&request.meta)?.clone();
    let msg_ref = request.message_ref.as_ref().ok_or_else(invalid)?;
    if msg_ref.id.is_empty() {
        return Err(invalid());
    }
    let body = if msg_ref.kind == STAGED_BATCH_KIND {
        let bytes = read_sealed(tx, msg_ref, v1::StagePurpose::MessageBody, &consumer)?;
        if bytes.len() > MAX_PR_REPLY_BYTES {
            return Err(invalid());
        }
        String::from_utf8(bytes).map_err(|_| invalid())?
    } else {
        if !msg_ref.environment_id.is_empty() && msg_ref.environment_id != tx.env {
            return Err(invalid());
        }
        let prefix = format!("{}/", msg_ref.id);
        let mut chunks: Vec<&v1::Chunk> = tx
            .rows::<v1::Chunk>()
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(_, chunk)| chunk)
            .collect();
        let artifact_kind = matches!(msg_ref.kind.as_str(), "artifact" | "artifacts");
        if let Some(mission) = crate::authz::canonical_agent_mission(tx.state(), tx.actor)
            && (artifact_kind || !chunks.is_empty())
        {
            let readable = tx.get::<v1::Artifact>(&msg_ref.id).is_some_and(|artifact| {
                crate::authz::artifact_readable_by_mission(
                    tx.state(),
                    Some(tx.transcripts()),
                    mission,
                    tx.actor,
                    artifact,
                )
            });
            if !readable {
                return Err(issue(IssueCode::PermissionDenied));
            }
        }
        if chunks.is_empty() {
            if msg_ref.id.len() > MAX_PR_REPLY_BYTES {
                return Err(invalid());
            }
            msg_ref.id.clone()
        } else {
            chunks.sort_by_key(|chunk| chunk.ordinal);
            let total = chunks
                .iter()
                .try_fold(0usize, |acc, chunk| acc.checked_add(chunk.data.len()))
                .filter(|total| *total <= MAX_PR_REPLY_BYTES)
                .ok_or_else(invalid)?;
            let mut bytes = Vec::with_capacity(total);
            for chunk in &chunks {
                bytes.extend_from_slice(&chunk.data);
            }
            String::from_utf8(bytes).map_err(|_| invalid())?
        }
    };
    let (mut thread, pr) = resolve_review_thread_and_pr(tx, &request.thread_id, &consumer)?;
    if request.head_sha != pr.head_sha {
        return Err(issue(IssueCode::StaleTurn));
    }
    thread.comment_count += 1;
    let rev = bump(&mut thread.r#ref);
    let result = thread.r#ref.clone();
    let payload = serde_json::to_vec(&crate::pr_sync::ForgeReplyPayload {
        pr_id: thread.pr_id.clone(),
        thread_id: request.thread_id.clone(),
        head_sha: request.head_sha.clone(),
        body,
    })
    .map_err(|_| issue(IssueCode::Unsupported))?;
    let pr_id = thread.pr_id.clone();
    tx.put(thread);
    tx.enqueue(
        format!("forge:reply:{}:{rev}", request.thread_id),
        crate::pr_sync::OUTBOX_KIND_FORGE_REPLY,
        ("prs", &pr_id),
        payload,
    );
    tx.wake_outbox();
    Ok(Accepted::completed(rev, result))
}

#[doc(hidden)]
pub fn resolve_thread(tx: &mut Tx, request: &v1::ResolveThreadRequest) -> Decision {
    let consumer = target(&request.meta)?;
    let (mut thread, mut pr) = resolve_review_thread_and_pr(tx, &request.thread_id, consumer)?;
    let was_resolved = thread.resolved;
    let pr_id = thread.pr_id.clone();
    thread.resolved = request.resolved;
    let rev = bump(&mut thread.r#ref);
    let result = thread.r#ref.clone();
    tx.put(thread);
    if was_resolved != request.resolved {
        pr.unresolved_count = if request.resolved {
            pr.unresolved_count.saturating_sub(1)
        } else {
            pr.unresolved_count + 1
        };
        bump(&mut pr.r#ref);
        tx.put(pr);
    }
    let payload = serde_json::to_vec(&crate::pr_sync::ForgeResolvePayload {
        pr_id: pr_id.clone(),
        thread_id: request.thread_id.clone(),
        resolved: request.resolved,
    })
    .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.enqueue(
        format!(
            "forge:resolve:{}:{}:{rev}",
            request.thread_id, request.resolved
        ),
        crate::pr_sync::OUTBOX_KIND_FORGE_RESOLVE,
        ("prs", &pr_id),
        payload,
    );
    tx.wake_outbox();
    Ok(Accepted::completed(rev, result))
}

/// Every unfinished outbox intent (verify, land, retry, effect, ...) targeting one of the nodes.
pub(super) fn pending_lane_intents(
    sql: &rusqlite::Connection,
    node_ids: &[String],
) -> Result<u64, crate::error::Rejection> {
    let mut stmt = sql
        .prepare_cached(
            "SELECT COUNT(*) FROM outbox WHERE target_kind = 'plan_nodes' AND target_id = ?1 AND state != 'done'",
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let mut count = 0u64;
    for node_id in node_ids {
        let found: i64 = stmt
            .query_row(params![node_id], |row| row.get(0))
            .map_err(|_| issue(IssueCode::Unsupported))?;
        count += found as u64;
    }
    Ok(count)
}
