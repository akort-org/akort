//! `lane_complete` actions `mark_code_ready` and `reconcile_upstream`, and the speculative lane payloads.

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
    SpeculativeDep, Upstream, wait_intent,
};
use crate::staging::STAGED_BATCH_KIND;

const WAIT_LIMIT: Duration = Duration::from_secs(20);
/// The rail cuts hints at this size, so they are built to fit.
const MAX_HINT_BYTES: usize = 280;
const MAX_LISTED: usize = 5;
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
    attach_lane(daemon, node_id, is_error, &mut payload);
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
        attach_lane(daemon, node_id, is_error, &mut payload);
        return Ok((payload, is_error));
    };
    let finished = wait_intent(daemon, &intent.id, limit).await;
    if let Err(status) = &finished {
        tracing::warn!(node = %node_id, intent = %intent.id, error = %status,
            "cannot tell whether the reconcile finished; reporting it as running");
        payload["wait_error"] = json!(status.message());
    }
    let running = !finished.unwrap_or(false);
    attach_lane(daemon, node_id, running, &mut payload);
    payload["reconcile"] = if running {
        json!("running")
    } else {
        payload["pipelining"]["reconcile_state"].clone()
    };
    if running {
        let mut args = rerun_args(node_id);
        args["client_request_id"] = json!(request_id);
        let hint = format!(
            "the reconcile of lane {node_id} is still running: repeat this call with the same client_request_id for its result"
        );
        payload["next_step"] = step(clip(hint), Some((McpTool::LaneComplete, args)));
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
fn attach_lane(daemon: &AkortDaemon, node_id: &str, unsettled: bool, payload: &mut Value) {
    daemon.read(|state| {
        if let Some(lane) = node_json(state, node_id) {
            payload["pipelining"] = lane;
        }
        let Some(need) = first_need(state, node_id).filter(|_| !unsettled) else {
            return;
        };
        let call = if need.rerun {
            (McpTool::LaneComplete, rerun_args(node_id))
        } else {
            let args = json!({ "action": "verify", "node_id": node_id });
            (McpTool::LaneVerify, args)
        };
        payload["next_step"] = step(need.hint, Some(call));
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
    Some(clip(hint))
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

/// The baseline a lane is verified against when the caller names none; `None` keeps the older defaults.
pub(super) fn verify_baseline(state: &DaemonState, node_id: &str) -> Option<ReconcileBaseline> {
    let pipelining = &state.internal.pipelining;
    if let Some(stored) = pipelining.baselines.get(node_id) {
        return Some(stored.clone());
    }
    let adopted = plan_engine::current_adoption(state, node_id)
        .and_then(|record| record.adopted_at_sha.as_deref())
        .filter(|sha| akort_proto::validate_git_sha("sha", sha).is_ok());
    let sha = adopted.or_else(|| {
        let mut deps = pipelining.deps_of(node_id);
        let (_, only) = deps.next()?;
        deps.next().is_none().then_some(only.base_sha.as_str())
    })?;
    Some(ReconcileBaseline {
        sha: sha.to_owned(),
        conflicts: Vec::new(),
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

struct Need {
    hint: String,
    /// Whether rerunning `reconcile_upstream` is what clears it.
    rerun: bool,
}

/// `(hint, args)` while rerunning the reconcile is what the lane needs; a settled lane follows the ordinary rail.
pub(super) fn lane_step(state: &DaemonState, node_id: &str) -> Option<(String, Value)> {
    first_need(state, node_id)
        .filter(|need| need.rerun)
        .map(|need| (need.hint, rerun_args(node_id)))
}

fn first_need(state: &DaemonState, node_id: &str) -> Option<Need> {
    let pipelining = &state.internal.pipelining;
    let deps: Vec<_> = pipelining.deps_of(node_id).collect();
    let meta = state.internal.nodes.get(node_id)?;
    if deps.is_empty() || meta.done {
        return None;
    }
    let rerun = |hint| Some(Need { hint, rerun: true });
    if pipelining.moves.contains_key(node_id) {
        return rerun(clip(format!(
            "lane {node_id} has an unfinished reconcile move: rerun to settle it"
        )));
    }
    let blocked = deps.iter().find_map(|(upstream, dep)| {
        let needs =
            needs_of(dep).filter(|needs| needs.reason != ReconcileReason::ContractBumped)?;
        Some(needs_hint(node_id, upstream, dep, needs))
    });
    let bumped = deps.iter().find_map(|(_, dep)| {
        let bumps = bumps_of(state, node_id, dep);
        let recorded = needs_of(dep).is_some();
        (recorded || !bumps.is_empty()).then(|| bump_hint(node_id, &bumps))
    });
    if let Some(hint) = blocked.or(bumped) {
        return rerun(hint);
    }
    let unsettled = deps
        .iter()
        .filter(|(_, dep)| !dep.state.settled())
        .max_by_key(|(_, dep)| dep.final_sha.is_some());
    if let Some((upstream, dep)) = unsettled {
        let final_sha = dep.final_sha.as_ref()?;
        return rerun(clip(format!(
            "{upstream} finished at {final_sha}: rerun to reconcile lane {node_id} with it"
        )));
    }
    let reconciled = deps.iter().find_map(|(_, dep)| {
        let moved_to = reconciled_sha(dep)?;
        Some(dep.proof.as_ref().map_or(moved_to, |proof| &proof.tip))
    });
    let tip = reconciled.filter(|_| meta.attestation.is_none())?;
    Some(Need {
        hint: clip(format!(
            "lane {node_id} reconciled at {tip}: push its branch if it has a PR, then lane_verify, then request_review"
        )),
        rerun: false,
    })
}

fn bump_hint(node_id: &str, bumps: &[ContractBump]) -> String {
    let named: Vec<String> = bumps
        .iter()
        .map(|bump| format!("{} v{}->v{}", bump.name, bump.consumed, bump.published))
        .collect();
    fit(&named, named.len() as u64, |named| {
        format!(
            "contract {named}: adapt lane {node_id} and commit (git commit --allow-empty if compatible), then rerun"
        )
    })
}

fn needs_hint(lane: &str, upstream: &str, dep: &SpeculativeDep, needs: &NeedsReconcile) -> String {
    use ReconcileReason as R;
    let sha = dep.final_sha.as_deref().unwrap_or(&dep.base_sha);
    let short = truncate_utf8(sha, 12);
    let render = |paths: &str| match needs.reason {
        R::Conflict => format!(
            "lane {lane} conflicts with {upstream} in {paths}: in its worktree run git merge {sha}, resolve only those paths, commit, then rerun"
        ),
        R::UpstreamNotContained => format!(
            "lane {lane} does not contain {upstream}@{short}: in its worktree run git merge {sha}, commit, then rerun"
        ),
        R::ContentFilter => format!(
            "a git content filter covers {paths}: in lane {lane}'s worktree run git merge {sha}, commit, then rerun"
        ),
        R::NoSafeBase => format!(
            "lane {lane}, {upstream}: no safe merge base. git merge {sha} can silently restore files upstream deleted; check git diff {short} HEAD, commit, rerun"
        ),
        R::FinalShaUnavailable => format!(
            "{upstream}'s final commit is not in the bound repository: run git fetch origin {sha}, then rerun for lane {lane}"
        ),
        R::WorktreeDirty => {
            format!("lane {lane}'s worktree is dirty: commit or move {paths}, then rerun")
        }
        R::WorktreeCollision => {
            format!("untracked or ignored files block lane {lane}: move {paths} away, then rerun")
        }
        R::WorktreeUnresolved => format!(
            "lane {lane} has no usable worktree: edit_node(patch_ref={{kind:\"worktree\", id:\"/absolute/path\"}}), then rerun"
        ),
        R::WorktreeDetached => format!(
            "lane {lane}'s worktree has a detached HEAD: git switch to the lane's branch, then rerun"
        ),
        R::RemoteWorktree => {
            format!("lane {lane} is dispatched to another host: rerun after the dispatch settles")
        }
        R::GitUnsupported => format!(
            "the git on akortd's host is too old to reconcile lane {lane}: upgrade it to 2.40.0 or later, then rerun"
        ),
        R::ContractBumped | R::MoveInterrupted | R::GitFailed => format!(
            "reconciling lane {lane} was interrupted or failed: rerun; if it fails again run git merge {sha} in its worktree, commit, rerun"
        ),
    };
    let named: Vec<String> = needs.paths.iter().map(|path| shown(path)).collect();
    fit(&named, needs.paths_total, render)
}

/// Quotes a path that would otherwise be misread in a comma-separated line.
fn shown(path: &str) -> String {
    let misread = |c: char| c.is_whitespace() || c.is_control() || c == ',';
    if path.contains(misread) {
        format!("{path:?}")
    } else {
        path.to_owned()
    }
}

/// Renders with as many whole names as fit; a name is never cut.
fn fit(names: &[String], total: u64, render: impl Fn(&str) -> String) -> String {
    for count in (1..=names.len().min(MAX_LISTED)).rev() {
        let mut list = names[..count].join(", ");
        let more = total.saturating_sub(count as u64);
        if more > 0 {
            list.push_str(&format!(" (+{more} more)"));
        }
        let hint = render(&list);
        if hint.len() <= MAX_HINT_BYTES {
            return hint;
        }
    }
    clip(render(&format!(
        "the {total} entries listed in pipelining.upstreams"
    )))
}

fn clip(hint: String) -> String {
    truncate_utf8(&hint, MAX_HINT_BYTES).to_owned()
}

#[cfg(test)]
#[path = "pipelining_tests.rs"]
mod tests;
