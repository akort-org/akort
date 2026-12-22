//! `lane_complete` actions `mark_code_ready` and `reconcile_upstream`, and the speculative lane payloads.

mod hints;

use std::time::Duration;

use super::*;
use crate::mcp::catalog::NextStep;
use crate::plan_engine::grants::{overlapping_locks, unreleased_planned_paths};
use crate::plan_engine::pipelining::command::{
    BRANCH_MOVED, BRANCH_UNRESOLVED, COMMIT_MISSING, GIT_FAILED, MarkCodeReadyRequest,
    RECONCILE_RESULT, ReconcileUpstreamRequest,
};
use crate::plan_engine::pipelining::gate::live_bumps;
use crate::plan_engine::pipelining::{
    ContractBump, NeedsReconcile, ReconcileBaseline, ReconcileReason, ReconcileState,
    SpeculativeDep, Upstream, intent_note, wait_intent,
};
use crate::staging::STAGED_BATCH_KIND;

const WAIT_LIMIT: Duration = Duration::from_secs(20);
const LANE_ARGS: [&str; 4] = [
    "action",
    "node_id",
    "expected_revision",
    "client_request_id",
];

pub(super) async fn mark_code_ready(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &[&LANE_ARGS[..], &["head_sha", "branch"]].concat())?;
    let node_id = req_str(args, "node_id")?;
    let head_sha = req_str(args, "head_sha")?;
    akort_proto::validate_git_sha("head_sha", head_sha)
        .map_err(|error| McpError::InvalidArgument(error.to_string()))?;
    let request = MarkCodeReadyRequest {
        meta: lane_meta(daemon, actor, args, node_id, request_id)?,
        head_sha: head_sha.to_owned(),
        branch: opt_str(args, "branch")?.map(str::to_owned),
    };
    let receipt = daemon.submit(actor, request).await?;
    let (mut payload, is_error) = receipt_to_json(&receipt);
    let refused = receipt.issue.as_ref().and_then(|i| i.blockers.as_ref());
    if let Some(hint) = refused.and_then(|blocker| mark_refusal(&blocker.kind, node_id)) {
        payload["next_step"] = step(hint, None);
    }
    attach_lane(daemon, node_id, Some(head_sha), is_error, &mut payload);
    Ok((payload, is_error))
}

pub(super) async fn reconcile_upstream(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reconcile_within(daemon, actor, args, request_id, WAIT_LIMIT).await
}

/// The intent is durable before the wait starts, so giving up on the wait strands nothing.
async fn reconcile_within(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
    limit: Duration,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &LANE_ARGS)?;
    let node_id = req_str(args, "node_id")?;
    let request = ReconcileUpstreamRequest {
        meta: lane_meta(daemon, actor, args, node_id, request_id)?,
    };
    let receipt = daemon.submit(actor, request).await?;
    let (mut payload, is_error) = receipt_to_json(&receipt);
    let is_intent = |result: &&v1::Ref| result.kind == RECONCILE_RESULT;
    let Some(intent) = receipt.result.as_ref().filter(is_intent) else {
        attach_lane(daemon, node_id, None, is_error, &mut payload);
        return Ok((payload, is_error));
    };
    let finished = wait_intent(daemon, &intent.id, limit).await;
    if let Err(status) = &finished {
        tracing::warn!(node = %node_id, intent = %intent.id, error = %status,
            "cannot tell whether the reconcile finished; reporting it as running");
        payload["wait_error"] = json!(status.message());
    }
    let running = !finished.unwrap_or(false);
    attach_lane(daemon, node_id, None, running, &mut payload);
    payload["reconcile"] = if running {
        json!("running")
    } else {
        payload["pipelining"]["reconcile_state"].clone()
    };
    if !running {
        match intent_note(daemon, &intent.id).await {
            Ok(None) => {}
            Ok(Some(note)) => payload["note"] = json!(note),
            Err(status) => {
                tracing::warn!(node = %node_id, intent = %intent.id, error = %status,
                    "the reconcile finished, but its note cannot be read");
                payload["note_error"] = json!(status.message());
            }
        }
    }
    if running {
        // A replay is recognized by the whole request, so nothing the caller sent may be dropped.
        let mut args = Value::Object(args.clone());
        args["client_request_id"] = json!(request_id);
        let hint = format!(
            "the reconcile of lane {node_id} is still running: repeat this call with the same client_request_id for its result"
        );
        payload["next_step"] = step(hints::clip(hint), Some((McpTool::LaneComplete, args)));
    }
    Ok((payload, is_error))
}

fn lane_meta(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    node_id: &str,
    request_id: &str,
) -> Result<Option<v1::CommandMeta>, McpError> {
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, None, Some(node_id), None, None, None);
    Ok(build_meta(request_id, actor, target, expected_revision))
}

/// Adds the lane's pipelining state and, unless the call is unsettled, what the lane needs next.
fn attach_lane(
    daemon: &AkortDaemon,
    node_id: &str,
    marked_tip: Option<&str>,
    unsettled: bool,
    payload: &mut Value,
) {
    daemon.read(|state| {
        if let Some(lane) = node_json(state, node_id) {
            payload["pipelining"] = lane;
        }
        if unsettled {
            return;
        }
        if let Some((hint, args)) = lane_step(state, node_id) {
            payload["next_step"] = step(hint, Some((McpTool::LaneComplete, args)));
        } else if let Some((hint, args)) = hints::verification(state, node_id, marked_tip) {
            let call = args.map(|args| (McpTool::LaneVerify, args));
            payload["next_step"] = step(hint, call);
        }
    });
}

fn step(hint: String, call: Option<(McpTool, Value)>) -> Value {
    let (tool, args) = call.unzip();
    json!(NextStep {
        hint,
        recommended_tool: tool.map(|tool| tool.name().to_owned()),
        recommended_args: args,
    })
}

fn rerun_args(node_id: &str) -> Value {
    json!({ "action": "reconcile_upstream", "node_id": node_id })
}

fn mark_refusal(kind: &str, node_id: &str) -> Option<String> {
    let hint = match kind {
        COMMIT_MISSING => format!(
            "{kind}: head_sha is no commit of the repository bound to {node_id}'s project; commit or fetch it there, or bind the repository, then retry"
        ),
        BRANCH_MOVED => format!(
            "{kind}: the branch of {node_id} is not at head_sha; pass the branch's current tip as head_sha, then retry"
        ),
        BRANCH_UNRESOLVED => format!(
            "{kind}: no single local branch of {node_id} is at head_sha; pass branch=<local branch whose tip is head_sha>, then retry"
        ),
        GIT_FAILED => format!(
            "{kind}: git could not read the repository bound to {node_id}'s project; akortd's log has git's error; fix it, then retry"
        ),
        "plan_nodes" => format!("node {node_id} is already done; it needs no code-ready mark"),
        _ => return None,
    };
    Some(hints::clip(hint))
}

fn state_label(state: &ReconcileState) -> &'static str {
    match state {
        ReconcileState::None => "none",
        ReconcileState::Clean => "clean",
        ReconcileState::NeedsReconcile(_) => "needs_reconcile",
        ReconcileState::Reconciled { .. } => "reconciled",
    }
}

fn node_state_label(state: &DaemonState, node_id: &str) -> &'static str {
    let projected = state.internal.pipelining.node_state(node_id);
    projected.map_or("none", state_label)
}

/// The baseline the verifier picks for a speculative or adopted lane when the caller names none.
pub(super) fn verify_baseline(state: &DaemonState, node_id: &str) -> Option<ReconcileBaseline> {
    let stored = state.internal.pipelining.baselines.get(node_id);
    let sha = plan_engine::verify::default_baseline(state, node_id)?;
    Some(ReconcileBaseline {
        sha,
        conflicts: stored.map_or_else(Vec::new, |baseline| baseline.conflicts.clone()),
    })
}

/// `None` for a node with no mark and no rows, so existing payloads keep their exact shape.
pub(super) fn node_json(state: &DaemonState, node_id: &str) -> Option<Value> {
    let pipelining = &state.internal.pipelining;
    let mark = pipelining.mark(node_id);
    let rows = pipelining.upstreams.get(node_id);
    if mark.is_none() && rows.is_none_or(|rows| rows.is_empty()) {
        return None;
    }
    let upstreams: Vec<Value> = rows
        .into_iter()
        .flatten()
        .map(|(id, upstream)| match upstream {
            Upstream::AfterDone => json!({ "prerequisite_id": id, "disposition": "after_done" }),
            Upstream::Speculative(dep) => dep_json(state, node_id, id, dep),
        })
        .collect();
    Some(json!({
        "code_ready": mark.map(|mark| json!({
            "sha": mark.sha, "branch": mark.branch, "final_sha": mark.final_sha,
        })),
        "reconcile_state": node_state_label(state, node_id),
        "move_in_progress": pipelining.moves.contains_key(node_id),
        "verify_baseline": verify_baseline(state, node_id),
        "upstreams": upstreams,
    }))
}

fn dep_json(state: &DaemonState, node_id: &str, id: &str, dep: &SpeculativeDep) -> Value {
    let needs = needs_of(dep);
    json!({
        "prerequisite_id": id,
        "disposition": "speculative",
        "base_sha": dep.base_sha,
        "final_sha": dep.final_sha,
        "consumed_contracts": dep.consumed_contracts,
        "proof": dep.proof,
        "state": state_label(&dep.state),
        "reason": needs.map(|needs| needs.reason),
        "detail": needs.map(|needs| &needs.detail),
        "paths": needs.map_or(&[][..], |needs| &needs.paths),
        "paths_total": needs.map_or(0, |needs| needs.paths_total),
        "bumped_contracts": bumps_of(state, node_id, dep),
        "observed_tip": dep.bump.as_ref().map(|bump| &bump.observed_tip),
        "reconciled_sha": reconciled_sha(dep),
    })
}

fn reconciled_sha(dep: &SpeculativeDep) -> Option<&String> {
    match &dep.state {
        ReconcileState::Reconciled { reconciled_sha } => Some(reconciled_sha),
        _ => None,
    }
}

fn needs_of(dep: &SpeculativeDep) -> Option<&NeedsReconcile> {
    match &dep.state {
        ReconcileState::NeedsReconcile(needs) => Some(needs),
        _ => None,
    }
}

/// The live bumps, else the ones a run recorded.
fn bumps_of(state: &DaemonState, node_id: &str, dep: &SpeculativeDep) -> Vec<ContractBump> {
    let live = live_bumps(state, node_id, dep);
    match needs_of(dep) {
        Some(needs) if live.is_empty() => needs.bumped_contracts.clone(),
        _ => live,
    }
}

/// Launched lanes of the mission and the commit each has to start from.
pub(super) fn speculative_lanes(
    state: &DaemonState,
    mission_id: &str,
    selected: Option<&str>,
) -> Vec<Value> {
    let pipelining = &state.internal.pipelining;
    let mut lanes = Vec::new();
    for node_id in pipelining.upstreams.keys() {
        let meta = state.internal.nodes.get(node_id);
        let launched = meta.is_some_and(|m| m.mission_id == mission_id && m.running && !m.done);
        if !launched || selected.is_some_and(|selected| selected != node_id) {
            continue;
        }
        for (prerequisite_id, dep) in pipelining.deps_of(node_id) {
            let branch = pipelining
                .mark(prerequisite_id)
                .and_then(|mark| mark.branch.as_deref());
            lanes.push(json!({
                "node_id": node_id,
                "prerequisite_id": prerequisite_id,
                "base_sha": dep.base_sha,
                "branch": branch,
                "contracts": dep.consumed_contracts,
                "locks_pending": locks_pending(state, node_id, prerequisite_id),
            }));
        }
    }
    lanes
}

/// Planned paths of `node_id` that the prerequisite still holds.
fn locks_pending(state: &DaemonState, node_id: &str, prerequisite_id: &str) -> Vec<String> {
    let planned = unreleased_planned_paths(state, node_id);
    let (repo_id, mut paths) = planned.unwrap_or_default();
    paths.retain(|path| {
        let locks = overlapping_locks(state, &repo_id, path);
        locks.iter().any(|l| l.holder_lane_id == prerequisite_id)
    });
    paths
}

/// Tells the caller of an accepted `run_ready` where its speculative lanes start; adds nothing when there are none.
pub(super) fn attach_speculative_lanes(
    daemon: &AkortDaemon,
    actor: &Actor,
    mission_id: Option<&str>,
    selection: Option<&v1::Ref>,
    payload: &mut Value,
) {
    let Some(mission_id) = mission_id else { return };
    let named = selection.filter(|selection| selection.kind != STAGED_BATCH_KIND);
    let selected = named.map(|selection| selection.id.as_str());
    let lanes = daemon.read(|state| {
        let mut lanes = speculative_lanes(state, mission_id, selected);
        if let ActorKind::Agent { agent_id, .. } = &actor.kind {
            lanes.retain(|lane| {
                let node_id = lane["node_id"].as_str().unwrap_or_default();
                authz::coordinator_scopes_node(state, agent_id, mission_id, node_id)
            });
        }
        lanes
    });
    if !lanes.is_empty() {
        payload["speculative_lanes"] = json!(lanes);
    }
}

/// `(hint, args)` while rerunning the reconcile is what the lane needs; a settled lane follows the ordinary rail.
pub(super) fn lane_step(state: &DaemonState, node_id: &str) -> Option<(String, Value)> {
    hints::owed(state, node_id).map(|hint| (hint, rerun_args(node_id)))
}

/// `(hint, args)` for verifying a lane the reconciler settled; `None` without a settled upstream or with evidence.
pub(super) fn verification_step(
    state: &DaemonState,
    node_id: &str,
) -> Option<(String, Option<Value>)> {
    hints::verification(state, node_id, None)
}

#[cfg(test)]
#[path = "pipelining_tests.rs"]
mod tests;

#[cfg(test)]
mod dispatch_tests;
