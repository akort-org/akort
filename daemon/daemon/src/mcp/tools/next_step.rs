//! Deterministic `next_step` rail computed from Plan/Stage state (doc 07 "handholding" items 3-4).

use akort_proto::v1;
use serde_json::{Value, json};

use super::handlers::action_permitted;
use crate::authz::{self, ActorKind, BuiltInTool, CanonicalRole};
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::advisories::LeadDelegationNudge;
use crate::mcp::catalog::{McpTool, NextStep, SLICE_CAP_MAX_FILES, action_survives, tool_access};
use crate::mcp::preamble::{DocHint, DocKind};
use crate::plan_engine;
use crate::state::{DaemonState, ref_id};

const MAX_HINT_BYTES: usize = 280;
const MAX_LISTED_IDS: usize = 5;

pub(crate) async fn next_step_for(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool: Option<McpTool>,
    outcome: Result<&Value, &McpError>,
) -> Result<NextStep, McpError> {
    let policy = CallerPolicy::load(daemon, actor).await?;
    let view = policy.view();
    Ok(daemon.read(|state| rail(state, &view, tool, outcome)))
}

/// The agent caller's ledger-resolved class and `UpdateRole` allowlist, shared by every rail recommendation.
struct CallerPolicy<'a> {
    agent_id: &'a str,
    mission_id: &'a str,
    role: CanonicalRole,
    allow: Option<Vec<String>>,
}

impl<'a> CallerPolicy<'a> {
    async fn load(daemon: &AkortDaemon, actor: &'a Actor) -> Result<Self, McpError> {
        let ActorKind::Agent {
            agent_id,
            role_key,
            mission_id,
            ..
        } = &actor.kind
        else {
            return Err(McpError::PermissionDenied(
                "next_step is computed for agent actors only".into(),
            ));
        };
        let key = role_key.clone();
        let (role, allow) = daemon
            .query_ledger(move |conn| {
                Ok((
                    authz::effective_role_class(conn, &key),
                    authz::role_allowlist(conn, &key),
                ))
            })
            .await?;
        let role = role.ok_or_else(|| {
            McpError::PermissionDenied(format!("unknown agent role {role_key:?}"))
        })?;
        Ok(Self {
            agent_id,
            mission_id,
            role,
            allow,
        })
    }

    fn view(&self) -> RailView<'_> {
        RailView {
            agent_id: self.agent_id,
            role: self.role,
            allow: self.allow.as_deref(),
            mission_id: self.mission_id,
        }
    }
}

pub(crate) struct RailView<'a> {
    pub agent_id: &'a str,
    pub role: CanonicalRole,
    /// The caller's `UpdateRole` allowlist; recommendations it narrows away are dropped.
    pub allow: Option<&'a [String]>,
    pub mission_id: &'a str,
}

impl RailView<'_> {
    /// The caller's effective capability: role ∩ `UpdateRole` allowlist, the same intersection every read path applies.
    fn can(&self, cap: BuiltInTool) -> bool {
        authz::capability_allowed(self.role, self.allow, cap)
    }

    /// The tool is mounted for the caller's role and its single capability survives the allowlist.
    fn has(&self, tool: McpTool) -> bool {
        tool_access(self.role, tool).is_some() && action_survives(self.role, self.allow, tool, None)
    }

    /// The tool and its `action` pass the caller's access and allowlist, so the call cannot be denied by policy.
    fn permits(&self, tool: McpTool, args: Option<&Value>) -> bool {
        let action = args
            .and_then(|args| args.get("action"))
            .and_then(Value::as_str);
        tool_access(self.role, tool).is_some_and(|access| action_permitted(tool, access, action))
            && action_survives(self.role, self.allow, tool, action)
    }

    fn step(&self, hint: String, tool: Option<McpTool>, args: Option<Value>) -> NextStep {
        let tool = tool.filter(|t| self.permits(*t, args.as_ref()));
        NextStep {
            hint: clip(hint),
            recommended_tool: tool.map(|t| t.name().to_owned()),
            recommended_args: tool.and(args),
        }
    }
}

/// The typed rejection code of a call: a structured `McpError` or a `phase:"rejected"` payload.
pub(crate) fn rejection_code(outcome: Result<&Value, &McpError>) -> Option<v1::IssueCode> {
    match outcome {
        Err(err) => err.issue_code(),
        Ok(payload) if payload.get("phase").and_then(Value::as_str) == Some("rejected") => payload
            .pointer("/issue/code")
            .and_then(Value::as_str)
            .and_then(v1::IssueCode::from_str_name),
        Ok(_) => None,
    }
}

pub(crate) fn rail(
    state: &DaemonState,
    view: &RailView<'_>,
    tool: Option<McpTool>,
    outcome: Result<&Value, &McpError>,
) -> NextStep {
    if let Ok(payload) = outcome
        && (tool == Some(McpTool::LaneComplete)
            || tool == Some(McpTool::PlanManage)
                && payload.get("phase").and_then(Value::as_str) == Some("rejected"))
        && let Some(step) = payload
            .get("next_step")
            .cloned()
            .and_then(|v| serde_json::from_value::<NextStep>(v).ok())
    {
        return view.step(
            step.hint,
            step.recommended_tool
                .as_deref()
                .and_then(McpTool::from_name),
            step.recommended_args,
        );
    }
    if let Some(code) = rejection_code(outcome)
        && let Some(step) = rejection_step(state, view, code, outcome.ok())
    {
        return step;
    }
    if let Err(err) = outcome
        && let Some(step) = error_step(state, view, tool, err)
    {
        return step;
    }
    if let Ok(payload) = outcome
        && payload.pointer("/result/kind").and_then(Value::as_str)
            == Some(crate::mission::control::STAGE_CHECK_UNMET)
        && let Some((check_id, name, rev)) = open_stage_check(state, view.agent_id)
    {
        return view.step(
            format!(
                "ACTION REQUIRED (nudge — lane NOT closed yet): spawned children run after this turn; clear '{name}' now via akort.stage_update(check_id, expected_revision, waive_reason) and immediately retry akort.lane_complete(mark_done)."
            ),
            Some(McpTool::StageUpdate),
            Some(json!({ "check_id": check_id, "expected_revision": rev })),
        );
    }
    let step = state_step(state, view);
    match outcome {
        Err(err) if step.recommended_tool.is_none() => view.step(
            format!("{}: re-read state before retrying", err.code()),
            Some(McpTool::PlanManage),
            Some(json!({ "action": "list_nodes", "mission_id": view.mission_id })),
        ),
        _ => step,
    }
}

fn rejection_step(
    state: &DaemonState,
    view: &RailView<'_>,
    code: v1::IssueCode,
    payload: Option<&Value>,
) -> Option<NextStep> {
    let blockers = |field: &str| {
        payload
            .and_then(|p| p.pointer(&format!("/issue/blockers/{field}")))
            .and_then(Value::as_str)
    };
    let next_call = payload
        .and_then(|p| p.get("next_call"))
        .and_then(Value::as_str)
        .and_then(McpTool::from_name);
    let next_args = payload.and_then(|p| p.get("args")).cloned();
    match code {
        v1::IssueCode::SliceTooLarge => {
            let remaining = payload
                .and_then(|p| p.get("remaining_files"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let hint = if remaining > 0 {
                format!(
                    "SLICE_TOO_LARGE: call the first <= {SLICE_CAP_MAX_FILES}-file slice now, then slice the {remaining} remaining files"
                )
            } else {
                format!(
                    "SLICE_TOO_LARGE: split owned_files into slices of <= {SLICE_CAP_MAX_FILES} files and call akort.implement once per slice"
                )
            };
            Some(view.step(
                hint,
                Some(next_call.unwrap_or(McpTool::Implement)),
                next_args,
            ))
        }
        v1::IssueCode::PlanUnreviewed if view.has(McpTool::RequestSpecReview) => Some(view.step(
            "PLAN_UNREVIEWED: request a spec review before launching".into(),
            Some(McpTool::RequestSpecReview),
            Some(json!({ "plan_id": view.mission_id })),
        )),
        v1::IssueCode::PlanUnreviewed => Some(view.step(
            "PLAN_UNREVIEWED: ask your parent to get the plan reviewed".into(),
            Some(McpTool::AskParent),
            None,
        )),
        v1::IssueCode::GateBlocked
            if blockers("kind")
                == Some(plan_engine::review_gates::WAITING_ON_CROSS_FAMILY_QUOTA) =>
        {
            let block = v1::Ref {
                kind: plan_engine::review_gates::WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
                id: blockers("id").unwrap_or_default().to_owned(),
                ..Default::default()
            };
            let request_id = escalatable_request(state, view, Some(&block));
            let action = if request_id.is_some() {
                "escalate"
            } else {
                "wait for reviewer quota, then retry"
            };
            Some(escalate_step(
                view,
                format!(
                    "waiting_on_cross_family_quota: no reviewer route outside the author's model family has quota; {action}"
                ),
                request_id,
            ))
        }
        v1::IssueCode::GateBlocked
            if blockers("kind") == Some(plan_engine::review_gates::USE_LAND_LANE) =>
        {
            let node_id = blockers("id").unwrap_or_default();
            if let Some(step) = pipelining_step(state, view, node_id) {
                return Some(step);
            }
            // The PR head is plan data: without `plan_read` it stays out of the arguments.
            let head_sha = view
                .can(BuiltInTool::PlanRead)
                .then(|| plan_engine::lane_pr(state, node_id))
                .flatten()
                .map(|pr| pr.head_sha.clone())
                .filter(|sha| !sha.is_empty());
            let args = head_sha.map(|head_sha| {
                json!({ "action": "land_lane", "node_id": node_id, "head_sha": head_sha })
            });
            Some(view.step(
                format!(
                    "use_land_lane: node {node_id} completes through land_lane once its PR merges"
                ),
                Some(McpTool::LaneComplete),
                args,
            ))
        }
        v1::IssueCode::GateBlocked => {
            // Only a rejection that names the PR gap gets its hint; a `lane_blockers` ref carries no reason codes.
            let node_id = blockers("id").unwrap_or_default();
            match blockers("kind") {
                Some(NO_LINKED_PR) => Some(view.step(
                    format!("no_linked_pr: node {node_id} has no linked PR; link its PR before land_lane"),
                    None,
                    None,
                )),
                Some(plan_engine::review_gates::CI_EVIDENCE_MISSING) => Some(view.step(
                    "ci_evidence_missing: no CI observed at head; wait for checks or set requires_pr=false".into(),
                    None,
                    None,
                )),
                Some(plan_engine::review_gates::CURRENT_PR_UNKNOWN) => {
                    Some(view.step(current_pr_unknown_hint(node_id), None, None))
                }
                Some(LOCAL_TIP_MOVED) => Some(view.step(
                    format!("local_tip_moved: the branch of {node_id} is not at its attested head; verify and approve the tip, or reset the branch to the evidence"),
                    None,
                    None,
                )),
                Some(LOCAL_TIP_UNRESOLVED) => Some(view.step(
                    format!("local_tip_unresolved: no local branch tip for {node_id}; bind its worktree with plan_manage(edit_node), or recreate the branch"),
                    None,
                    None,
                )),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Only the owner links PRs, so the hint names no call.
pub(super) fn current_pr_unknown_hint(node_id: &str) -> String {
    format!(
        "current_pr_unknown: node {node_id} has several linked PRs and no record of the last one; ask the owner to link the PR that lands it again"
    )
}

const NO_LINKED_PR: &str = "no_linked_pr";
const LOCAL_TIP_MOVED: &str = "local_tip_moved";
const LOCAL_TIP_UNRESOLVED: &str = "local_tip_unresolved";

fn error_step(
    state: &DaemonState,
    view: &RailView<'_>,
    tool: Option<McpTool>,
    err: &McpError,
) -> Option<NextStep> {
    let name = tool.map_or("this tool", McpTool::name);
    match err {
        McpError::InvalidArgument(_) => Some(view.step(
            format!("INVALID_ARGUMENT: fix the arguments per the {name} schema and retry"),
            None,
            None,
        )),
        McpError::PermissionDenied(_) => {
            let hint =
                format!("PERMISSION_DENIED: {name} is outside your role surface; ask instead");
            if view.has(McpTool::AskParent) {
                return Some(view.step(hint, Some(McpTool::AskParent), None));
            }
            Some(escalate_step(
                view,
                hint,
                escalatable_request(state, view, None),
            ))
        }
        _ => None,
    }
}

/// The caller's own request `escalate` can still re-target; with a `block`, only one raised about that block.
fn escalatable_request(
    state: &DaemonState,
    view: &RailView<'_>,
    block: Option<&v1::Ref>,
) -> Option<String> {
    if !view.has(McpTool::Escalate) {
        return None;
    }
    let tied = |request: &v1::OwnerRequest| {
        block.is_none_or(|block| match &request.body {
            Some(v1::owner_request::Body::Escalation(body)) => body
                .context_ref
                .as_ref()
                .is_some_and(|context| context.kind == block.kind && context.id == block.id),
            _ => false,
        })
    };
    state
        .rows::<v1::OwnerRequest>()
        .iter()
        .find(|(_, r)| {
            r.source_id == view.agent_id && crate::mission::control::escalatable(r) && tied(r)
        })
        .map(|(id, _)| id.clone())
}

/// `escalate` re-targets an existing request, so it is recommended only with an escalatable one.
fn escalate_step(view: &RailView<'_>, hint: String, request_id: Option<String>) -> NextStep {
    match request_id {
        Some(request_id) => view.step(
            hint,
            Some(McpTool::Escalate),
            Some(json!({ "request_id": request_id })),
        ),
        None => view.step(hint, None, None),
    }
}

fn state_step(state: &DaemonState, view: &RailView<'_>) -> NextStep {
    // Lane, finding and SHA data are plan reads: without `plan_read` none of it may reach a hint or an argument.
    let lanes = if view.can(BuiltInTool::PlanRead) {
        scoped_lanes(state, view)
    } else {
        Vec::new()
    };
    let coordinates = view.can(BuiltInTool::FindingTriage);

    if coordinates {
        let mut untriaged: Vec<String> = lanes
            .iter()
            .flat_map(|lane| plan_engine::untriaged(state, &lane.id))
            .map(|finding| ref_id(&finding.r#ref))
            .collect();
        untriaged.sort();
        if !untriaged.is_empty() {
            // `triage` needs a disposition and the row's revision, so it stays a hint.
            return view.step(
                format!("triage untriaged findings: {}", id_list(&untriaged)),
                None,
                None,
            );
        }
    }

    if let Some((check_id, name, _rev)) = open_stage_check(state, view.agent_id) {
        return view.step(
            format!("stage check '{name}' is unsatisfied; attach evidence or waive it"),
            Some(McpTool::StageUpdate),
            Some(json!({ "check_id": check_id })),
        );
    }

    for lane in &lanes {
        let Some(meta) = state.internal.nodes.get(&lane.id) else {
            continue;
        };
        if meta.done {
            continue;
        }
        if let Some(step) = pipelining_step(state, view, &lane.id) {
            return step;
        }
        let attested = meta
            .attestation
            .as_ref()
            .filter(|att| att.passed == Some(true))
            .filter(|_| !plan_engine::pipelining::gate::refuses_evidence(state, &lane.id));
        let mine = lane.owner == view.agent_id;
        match attested {
            None if mine || (coordinates && owner_finished(state, lane)) => {
                return reconciled_step(state, view, &lane.id)
                    .unwrap_or_else(|| verify_step(view, &lane.id));
            }
            None => {}
            Some(att) if !approved_at(lane, &att.head_sha) => {
                if view.has(McpTool::RequestReview) {
                    return view.step(
                        format!(
                            "lane {} verified at {}; request review",
                            lane.id, att.head_sha
                        ),
                        Some(McpTool::RequestReview),
                        Some(json!({ "lane_id": lane.id, "head_sha": att.head_sha })),
                    );
                }
                if mine {
                    return view.step(
                        format!("lane {} verified; report it ready for review", lane.id),
                        None,
                        None,
                    );
                }
            }
            Some(att) if view.has(McpTool::LaneComplete) => {
                return view.step(
                    format!("lane {} approved at {}; mark it done", lane.id, att.head_sha),
                    Some(McpTool::LaneComplete),
                    Some(json!({ "action": "mark_done", "node_id": lane.id, "head_sha": att.head_sha })),
                );
            }
            Some(_) => {}
        }
    }

    if view.can(BuiltInTool::PlanEdit) {
        let mut ready: Vec<String> = lanes
            .iter()
            .filter(|lane| plan_engine::node_launchable(state, view.mission_id, lane))
            .map(|lane| lane.id.clone())
            .collect();
        ready.sort();
        if let Some(first) = ready.first() {
            return view.step(
                format!("ready plan_node_ids: {}", id_list(&ready)),
                Some(McpTool::PlanManage),
                Some(json!({
                    "action": "run_ready",
                    "mission_id": view.mission_id,
                    "selection_ref": { "kind": "plan_nodes", "id": first },
                })),
            );
        }
    }

    view.step("no pending plan obligations".into(), None, None)
}

/// What the lane owes its upstreams; it outranks verification, review and landing.
fn pipelining_step(state: &DaemonState, view: &RailView<'_>, lane_id: &str) -> Option<NextStep> {
    if !view.can(BuiltInTool::PlanRead) {
        return None;
    }
    let (hint, args) = super::pipelining::lane_step(state, lane_id)?;
    Some(view.step(hint, Some(McpTool::LaneComplete), Some(args)))
}

/// The verification of a lane the reconciler settled, at the commit it settled on.
fn reconciled_step(state: &DaemonState, view: &RailView<'_>, lane_id: &str) -> Option<NextStep> {
    let can_verify = view.permits(McpTool::LaneVerify, Some(&json!({ "action": "verify" })));
    if !can_verify || !view.can(BuiltInTool::PlanRead) {
        return None;
    }
    let (hint, args) = super::pipelining::verification_step(state, lane_id)?;
    let tool = args.is_some().then_some(McpTool::LaneVerify);
    Some(view.step(hint, tool, args))
}

fn verify_step(view: &RailView<'_>, lane_id: &str) -> NextStep {
    let can_verify = view.permits(McpTool::LaneVerify, Some(&json!({ "action": "verify" })));
    if view.has(McpTool::RunTests) && can_verify {
        view.step(
            format!(
                "lane {lane_id} has no passing verification; call akort.lane_verify(action=\"verify\", node_id=\"{lane_id}\") or akort.run_tests with commands[] and targets [{lane_id}]"
            ),
            None,
            None,
        )
    } else if view.has(McpTool::RunTests) {
        view.step(
            format!(
                "lane {lane_id} has no passing verification; call akort.run_tests with commands[] and targets [{lane_id}]"
            ),
            None,
            None,
        )
    } else {
        // `verify` needs a baseline_ref the rail cannot know, so it stays a hint.
        view.step(
            format!(
                "lane {lane_id} has no passing verification; call akort.lane_verify with baseline_ref"
            ),
            None,
            None,
        )
    }
}

fn scoped_lanes<'a>(state: &'a DaemonState, view: &RailView<'_>) -> Vec<&'a v1::PlanNode> {
    let subtree = matches!(
        view.role,
        CanonicalRole::SubCoordinator | CanonicalRole::Lead
    );
    state
        .tables
        .plan_nodes
        .values()
        .filter(|node| {
            authz::canonical_node_mission(state, &node.id) == Some(view.mission_id)
                && (view.role == CanonicalRole::Root
                    || node.owner == view.agent_id
                    || (subtree
                        && !node.owner.is_empty()
                        && authz::is_same_or_descendant(state, view.agent_id, &node.owner)))
        })
        .collect()
}

fn agent_state(state: &DaemonState, agent_id: &str) -> Option<v1::AgentState> {
    crate::state::agent_state(state.get::<v1::Agent>(agent_id)?)
}

fn owner_finished(state: &DaemonState, lane: &v1::PlanNode) -> bool {
    !lane.owner.is_empty() && agent_state(state, &lane.owner) == Some(v1::AgentState::Done)
}

fn approved_at(lane: &v1::PlanNode, head_sha: &str) -> bool {
    lane.verdict == Some(v1::Verdict::Approve as i32)
        && lane.reviewed_sha.as_deref() == Some(head_sha)
}

fn open_stage_check(state: &DaemonState, agent_id: &str) -> Option<(String, String, u64)> {
    let stage_ids: Vec<String> = state
        .tables
        .stages
        .values()
        .filter(|stage| {
            stage
                .owner
                .as_ref()
                .is_some_and(|owner| owner.id == agent_id)
        })
        .map(|stage| ref_id(&stage.r#ref))
        .collect();
    state
        .tables
        .stage_checks
        .values()
        .filter(|check| {
            stage_ids.contains(&check.stage_id)
                && check.required
                && !check.satisfied
                && check.waiver.is_none()
        })
        .min_by(|a, b| (&a.stage_id, a.ordinal).cmp(&(&b.stage_id, b.ordinal)))
        .map(|check| {
            (
                ref_id(&check.r#ref),
                check.name.clone(),
                crate::mission::revision(&check.r#ref),
            )
        })
}

fn id_list(ids: &[String]) -> String {
    let shown = ids
        .iter()
        .take(MAX_LISTED_IDS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    match ids.len().saturating_sub(MAX_LISTED_IDS) {
        0 => shown,
        more => format!("{shown} (+{more} more)"),
    }
}

fn clip(mut hint: String) -> String {
    if hint.len() > MAX_HINT_BYTES {
        let mut end = MAX_HINT_BYTES;
        while !hint.is_char_boundary(end) {
            end -= 1;
        }
        hint.truncate(end);
    }
    hint
}

/// Surfaces a pending `lead_delegation_nudge` ahead of the state rail; its `akort.implement` fallback obeys the caller's policy.
pub(crate) async fn with_nudge(
    daemon: &AkortDaemon,
    actor: &Actor,
    step: NextStep,
    nudge: &LeadDelegationNudge,
) -> NextStep {
    let implement_permitted = CallerPolicy::load(daemon, actor)
        .await
        .is_ok_and(|policy| policy.view().permits(McpTool::Implement, None));
    let recommended_tool = step
        .recommended_tool
        .clone()
        .or_else(|| implement_permitted.then(|| McpTool::Implement.name().to_owned()));
    NextStep {
        hint: clip(format!("{} | {}", nudge.hint(), step.hint)),
        recommended_args: step
            .recommended_args
            .filter(|_| step.recommended_tool.is_some()),
        recommended_tool,
    }
}

/// Names matching `kind = invariant` docs on the rail so workers never miss mandatory invariants.
pub(crate) fn with_invariant_docs(step: NextStep, hints: &[DocHint]) -> NextStep {
    let mut ids: Vec<String> = hints
        .iter()
        .filter(|hint| hint.kind == DocKind::Invariant)
        .map(|hint| hint.id.clone())
        .collect();
    if ids.is_empty() {
        return step;
    }
    ids.sort();
    ids.dedup();
    NextStep {
        hint: clip(format!(
            "{} | kind=invariant docs: {}",
            step.hint,
            id_list(&ids)
        )),
        ..step
    }
}

/// Seam for the `next_step` lane: compute the deterministic rail attached to every `akort.*` response.
pub async fn compute_next_step(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool: McpTool,
    outcome: Result<&serde_json::Value, &McpError>,
) -> Result<NextStep, McpError> {
    crate::mcp::tools::next_step::next_step_for(daemon, actor, Some(tool), outcome).await
}

#[cfg(test)]
mod tests {
    mod pipelining;

    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};
    use crate::mcp::advisories::DirectWorkThreshold;
    use crate::state::{Attestation, NodeMeta};
    use crate::storage::Tx;

    const LEAD: &str = "agent-ns-lead";
    const WORKER: &str = "agent-ns-worker";

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open() -> (TempDir, Arc<AkortDaemon>) {
        let dir =
            TempDir(std::env::temp_dir().join(format!("akort-next-step-{}", uuid::Uuid::now_v7())));
        std::fs::create_dir_all(&dir.0).expect("temp dir");
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        (dir, daemon)
    }

    fn agent(id: &str, parent: &str, role: &str, state: v1::AgentState) -> v1::Agent {
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agents".into(),
                id: id.into(),
                revision: 1,
                environment_id: String::new(),
            }),
            parent_id: Some(parent.into()),
            thread_id: format!("thread-{id}"),
            role_key: role.into(),
            state: Some(state as i32),
            ..Default::default()
        }
    }

    fn lane(id: &str, owner: &str) -> v1::PlanNode {
        v1::PlanNode {
            id: id.into(),
            revision: 1,
            owner: owner.into(),
            ..Default::default()
        }
    }

    async fn seed(
        daemon: &AkortDaemon,
        worker_state: v1::AgentState,
        lanes: Vec<(v1::PlanNode, NodeMeta)>,
    ) {
        daemon
            .host(move |tx| {
                for a in [
                    agent(
                        LEAD,
                        ids::AGENT_COORDINATOR,
                        "lead",
                        v1::AgentState::Running,
                    ),
                    agent(WORKER, LEAD, "implementer", worker_state),
                ] {
                    let id = ref_id(&a.r#ref);
                    tx.internal().agents.entry(id).or_default().mission_id =
                        ids::MISSION_LIVE.into();
                    tx.put(a);
                }
                for (node, meta) in lanes {
                    tx.internal().nodes.insert(node.id.clone(), meta);
                    tx.put(node);
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
    }

    fn meta(done: bool, running: bool, attestation: Option<&str>) -> NodeMeta {
        NodeMeta {
            mission_id: ids::MISSION_LIVE.into(),
            done,
            running,
            attestation: attestation.map(|sha| Attestation {
                head_sha: sha.into(),
                passed: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn view(agent_id: &str, role: CanonicalRole) -> RailView<'_> {
        RailView {
            agent_id,
            role,
            allow: None,
            mission_id: ids::MISSION_LIVE,
        }
    }

    fn rail_for(
        daemon: &AkortDaemon,
        agent_id: &str,
        role: CanonicalRole,
        err: Option<&McpError>,
    ) -> NextStep {
        daemon.read(|state| {
            rail(
                state,
                &view(agent_id, role),
                Some(McpTool::StageUpdate),
                err.map_or(Ok(&json!({})), Err),
            )
        })
    }

    fn rail_payload(
        daemon: &AkortDaemon,
        agent_id: &str,
        role: CanonicalRole,
        payload: &Value,
    ) -> NextStep {
        daemon.read(|state| {
            rail(
                state,
                &view(agent_id, role),
                Some(McpTool::Implement),
                Ok(payload),
            )
        })
    }

    #[tokio::test]
    async fn rail_walks_verify_then_review_then_complete_for_a_lane() {
        let (_dir, daemon) = open();
        seed(
            &daemon,
            v1::AgentState::Running,
            vec![(lane("lane-ns-a", WORKER), meta(false, true, None))],
        )
        .await;

        let worker = rail_for(&daemon, WORKER, CanonicalRole::Implementer, None);
        assert_eq!(
            worker.recommended_tool, None,
            "run_tests needs commands the rail cannot supply"
        );
        assert_eq!(worker.recommended_args, None);
        assert!(
            worker.hint.contains("akort.run_tests with commands[]")
                && worker.hint.contains("lane-ns-a"),
            "{worker:?}"
        );
        let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert_ne!(
            lead.recommended_tool.as_deref(),
            Some("akort.run_tests"),
            "worker still running: {lead:?}"
        );

        daemon
            .host(|tx| {
                tx.internal()
                    .nodes
                    .get_mut("lane-ns-a")
                    .unwrap()
                    .attestation = meta(false, true, Some("sha1")).attestation;
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert_eq!(
            lead.recommended_tool.as_deref(),
            Some("akort.request_review")
        );
        assert_eq!(
            lead.recommended_args,
            Some(json!({ "lane_id": "lane-ns-a", "head_sha": "sha1" }))
        );

        daemon
            .host(|tx| {
                let mut node = tx.get::<v1::PlanNode>("lane-ns-a").cloned().unwrap();
                node.verdict = Some(v1::Verdict::Approve as i32);
                node.reviewed_sha = Some("sha1".into());
                tx.put(node);
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert_eq!(
            lead.recommended_tool.as_deref(),
            Some("akort.lane_complete")
        );
        assert_eq!(
            rail_for(&daemon, LEAD, CanonicalRole::Lead, None),
            lead,
            "byte-stable"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn rail_names_untriaged_findings_and_ready_nodes_for_coordinators() {
        let (_dir, daemon) = open();
        seed(
            &daemon,
            v1::AgentState::Queued,
            vec![
                (lane("lane-ns-b", WORKER), meta(false, false, None)),
                (lane("lane-ns-c", WORKER), meta(false, false, None)),
            ],
        )
        .await;
        let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert_eq!(lead.hint, "ready plan_node_ids: lane-ns-b, lane-ns-c");
        assert_eq!(
            lead.recommended_args,
            Some(json!({
                "action": "run_ready",
                "mission_id": ids::MISSION_LIVE,
                "selection_ref": { "kind": "plan_nodes", "id": "lane-ns-b" },
            }))
        );
        let worker = rail_for(&daemon, WORKER, CanonicalRole::Implementer, None);
        assert!(!worker.hint.contains("ready plan_node_ids"), "{worker:?}");

        daemon
            .host(|tx| {
                tx.put(v1::Finding {
                    r#ref: Some(tx.make_ref("findings", "finding-ns-1", 1)),
                    lane_id: "lane-ns-c".into(),
                    kind: Some(v1::FollowUpKind::default() as i32),
                    summary: "x".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert_eq!(lead.hint, "triage untriaged findings: finding-ns-1");
        assert_eq!(lead.recommended_tool, None, "triage needs a disposition");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn rail_recovers_typed_rejections_and_generic_errors() {
        let (_dir, daemon) = open();
        seed(&daemon, v1::AgentState::Running, vec![]).await;
        let slice = McpError::from_issue(&v1::Issue {
            code: Some(v1::IssueCode::SliceTooLarge as i32),
            ..Default::default()
        });
        let step = rail_for(&daemon, LEAD, CanonicalRole::Lead, Some(&slice));
        assert!(step.hint.starts_with("SLICE_TOO_LARGE"));
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.implement"));

        let mentions =
            McpError::GateBlocked("PLAN_UNREVIEWED: free text is not a typed code".into());
        assert_eq!(rejection_code(Err(&mentions)), None);
        let unreviewed = McpError::from(tonic::Status::failed_precondition(
            v1::IssueCode::PlanUnreviewed.as_str_name(),
        ));
        assert_eq!(
            rejection_code(Err(&unreviewed)),
            Some(v1::IssueCode::PlanUnreviewed)
        );
        let step = rail_for(&daemon, LEAD, CanonicalRole::Lead, Some(&unreviewed));
        assert_eq!(
            step.recommended_tool.as_deref(),
            Some("akort.request_spec_review")
        );
        assert_eq!(
            step.recommended_args,
            Some(json!({ "plan_id": ids::MISSION_LIVE }))
        );
        let step = rail_for(
            &daemon,
            WORKER,
            CanonicalRole::Implementer,
            Some(&unreviewed),
        );
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.ask_parent"));
        assert!(step.hint.starts_with("PLAN_UNREVIEWED"), "{}", step.hint);

        let files: Vec<String> = (0..6).map(|i| format!("src/f{i}.rs")).collect();
        let args = json!({ "parent_id": LEAD, "task": "t" });
        let rejected = super::super::actions::check_slice(args.as_object().unwrap(), &files)
            .expect("check")
            .expect("typed rejection payload");
        assert_eq!(
            rejection_code(Ok(&rejected)),
            Some(v1::IssueCode::SliceTooLarge)
        );
        let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &rejected);
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.implement"));
        assert_eq!(step.recommended_args, Some(rejected["args"].clone()));
        assert!(step.hint.contains("2 remaining files"), "{}", step.hint);
        assert_eq!(rejection_code(Ok(&json!({ "phase": "completed" }))), None);

        let denied = McpError::PermissionDenied("nope".into());
        let step = rail_for(&daemon, WORKER, CanonicalRole::Implementer, Some(&denied));
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.ask_parent"));

        let blocked = McpError::GateBlocked("lane gate".into());
        let step = rail_for(&daemon, WORKER, CanonicalRole::Implementer, Some(&blocked));
        assert_eq!(step.hint, "GATE_BLOCKED: re-read state before retrying");
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.plan_manage"));
        daemon.shutdown();
    }

    fn gate_blocked_payload(kind: &str, id: &str) -> Value {
        json!({
            "phase": "rejected",
            "issue": {
                "code": v1::IssueCode::GateBlocked.as_str_name(),
                "blockers": { "kind": kind, "id": id },
            },
        })
    }

    async fn put_request(
        daemon: &AkortDaemon,
        id: &str,
        context: v1::Ref,
        route: v1::Ref,
        resolved: bool,
    ) {
        let request = v1::OwnerRequest {
            r#ref: Some(v1::Ref {
                kind: "requests".into(),
                id: id.into(),
                revision: 1,
                ..Default::default()
            }),
            source_id: LEAD.into(),
            route_ref: Some(route),
            body: Some(v1::owner_request::Body::Escalation(v1::EscalationBody {
                from_agent_id: LEAD.into(),
                question: "quota".into(),
                context_ref: Some(context),
            })),
            resolution: resolved.then(v1::RequestResolution::default),
            ..Default::default()
        };
        daemon
            .host(move |tx| {
                tx.put(request);
                Ok(())
            })
            .await
            .expect("host")
            .expect("put request");
    }

    #[tokio::test]
    async fn rail_escalates_a_cross_family_quota_wait() {
        let (_dir, daemon) = open();
        seed(&daemon, v1::AgentState::Running, vec![]).await;
        let payload = gate_blocked_payload(
            plan_engine::review_gates::WAITING_ON_CROSS_FAMILY_QUOTA,
            "agent-author",
        );
        let waits = |daemon: &AkortDaemon| {
            let step = rail_payload(daemon, LEAD, CanonicalRole::Lead, &payload);
            assert!(
                step.hint.starts_with("waiting_on_cross_family_quota")
                    && step.hint.ends_with("wait for reviewer quota, then retry"),
                "{}",
                step.hint
            );
            assert_eq!(step.recommended_tool, None, "{step:?}");
            assert_eq!(step.recommended_args, None);
        };
        waits(&daemon);
        let block = |id: &str| v1::Ref {
            kind: plan_engine::review_gates::WAITING_ON_CROSS_FAMILY_QUOTA.into(),
            id: id.into(),
            ..Default::default()
        };
        let parent = v1::Ref {
            kind: "agents".into(),
            id: ids::AGENT_COORDINATOR.into(),
            ..Default::default()
        };
        let owner = v1::Ref {
            kind: "environments".into(),
            id: "env".into(),
            ..Default::default()
        };
        put_request(
            &daemon,
            "req-unrelated",
            block("agent-other"),
            parent.clone(),
            false,
        )
        .await;
        put_request(&daemon, "req-owner", block("agent-author"), owner, false).await;
        put_request(
            &daemon,
            "req-closed",
            block("agent-author"),
            parent.clone(),
            true,
        )
        .await;
        waits(&daemon);
        put_request(&daemon, "req-tied", block("agent-author"), parent, false).await;
        let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &payload);
        assert!(step.hint.ends_with("; escalate"), "{}", step.hint);
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.escalate"));
        assert_eq!(
            step.recommended_args,
            Some(json!({ "request_id": "req-tied" }))
        );
        let other = gate_blocked_payload("not_a_known_blocker", "agent-author");
        let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &other);
        assert!(!step.hint.contains("escalate"), "{}", step.hint);
        daemon.shutdown();
    }

    #[tokio::test]
    async fn rail_routes_use_land_lane_to_land_lane() {
        let (_dir, daemon) = open();
        seed(
            &daemon,
            v1::AgentState::Running,
            vec![(lane("lane-ns-pr", WORKER), meta(false, true, None))],
        )
        .await;
        daemon
            .host(|tx| {
                tx.put(v1::PullRequest {
                    r#ref: Some(tx.make_ref("prs", "pr-ns-1", 1)),
                    lane_id: "lane-ns-pr".into(),
                    head_sha: "sha-pr-1".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        let payload = gate_blocked_payload(plan_engine::review_gates::USE_LAND_LANE, "lane-ns-pr");
        let step = rail_payload(&daemon, LEAD, CanonicalRole::Lead, &payload);
        assert!(step.hint.starts_with("use_land_lane"), "{}", step.hint);
        assert!(step.hint.contains("lane-ns-pr"), "{}", step.hint);
        assert_eq!(
            step.recommended_tool.as_deref(),
            Some("akort.lane_complete")
        );
        assert_eq!(
            step.recommended_args,
            Some(json!({ "action": "land_lane", "node_id": "lane-ns-pr", "head_sha": "sha-pr-1" }))
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn rail_names_the_pr_gap_only_when_the_rejection_names_it() {
        let (_dir, daemon) = open();
        let mut pr_lane = lane("lane-ns-pr", WORKER);
        pr_lane.requires_pr = Some(true);
        let mut plain = lane("lane-ns-plain", WORKER);
        plain.requires_pr = Some(false);
        seed(
            &daemon,
            v1::AgentState::Running,
            vec![
                (pr_lane, meta(false, true, None)),
                (plain, meta(false, true, None)),
            ],
        )
        .await;
        let ci =
            "ci_evidence_missing: no CI observed at head; wait for checks or set requires_pr=false";
        let step = |payload: &Value| rail_payload(&daemon, LEAD, CanonicalRole::Lead, payload);

        let direct = step(&gate_blocked_payload("no_linked_pr", "lane-ns-pr"));
        assert!(direct.hint.starts_with("no_linked_pr"), "{}", direct.hint);
        assert_eq!(direct.recommended_tool, None);
        let direct = step(&gate_blocked_payload("ci_evidence_missing", "lane-ns-pr"));
        assert_eq!(direct.hint, ci);
        assert_eq!(direct.recommended_tool, None);

        // A `lane_blockers` ref carries no reason codes (a compaction rejected for findings looks the same), so
        // the rail never infers a PR or CI gap from plan state, whatever that state is.
        let gate = gate_blocked_payload("lane_blockers", "lane-ns-pr");
        let silent = |gate: &Value| {
            let hint = step(gate).hint;
            assert!(
                !hint.starts_with("ci_evidence_missing") && !hint.starts_with("no_linked_pr"),
                "{hint}"
            );
        };
        silent(&gate);
        daemon
            .host(|tx| {
                tx.put(v1::PullRequest {
                    r#ref: Some(tx.make_ref("prs", "pr-ns-1", 1)),
                    lane_id: "lane-ns-pr".into(),
                    head_sha: "sha-pr-1".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        silent(&gate);
        silent(&gate_blocked_payload("lane_blockers", "lane-ns-plain"));
        daemon.shutdown();
    }

    #[test]
    fn rail_permits_served_wave3c_actions_by_role() {
        let root = view(LEAD, CanonicalRole::Root);
        assert!(root.permits(
            McpTool::PlanManage,
            Some(&json!({ "action": "review_delta" }))
        ));
        let worker = view(WORKER, CanonicalRole::Implementer);
        assert!(worker.has(McpTool::AskParent));
        assert!(worker.permits(McpTool::StageUpdate, None));
        assert!(!worker.permits(
            McpTool::PlanManage,
            Some(&json!({ "action": "review_delta" }))
        ));
    }

    async fn lead_rail(daemon: &AkortDaemon) -> String {
        let lead = Actor::agent("tok-lead", LEAD, "lead", ids::MISSION_LIVE, 1, 0);
        let step = next_step_for(daemon, &lead, None, Ok(&json!({})))
            .await
            .expect("next_step");
        serde_json::to_string(&step).expect("serialize")
    }

    #[tokio::test]
    async fn rail_without_plan_read_emits_no_lane_finding_or_sha() {
        let (_dir, daemon) = open();
        seed(
            &daemon,
            v1::AgentState::Done,
            vec![(
                lane("lane-ns-verified", WORKER),
                meta(false, false, Some("sha-secret-1")),
            )],
        )
        .await;
        let narrowed = json!({
            "allowed_builtin_tools": BuiltInTool::ALL
                .iter()
                .filter(|cap| **cap != BuiltInTool::PlanRead)
                .map(|cap| cap.name())
                .collect::<Vec<_>>()
        })
        .to_string();
        let forbidden = ["lane-ns", "finding-ns", "sha-secret"];

        let open_view = lead_rail(&daemon).await;
        assert!(open_view.contains("lane-ns-verified"), "{open_view}");
        assert!(open_view.contains("sha-secret-1"), "{open_view}");
        daemon
            .host(|tx| {
                tx.put(v1::Finding {
                    r#ref: Some(tx.make_ref("findings", "finding-ns-1", 1)),
                    lane_id: "lane-ns-verified".into(),
                    kind: Some(v1::FollowUpKind::default() as i32),
                    summary: "x".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        let open_view = lead_rail(&daemon).await;
        assert!(open_view.contains("finding-ns-1"), "{open_view}");

        daemon
            .host(move |tx| {
                crate::storage::set_meta(
                    tx.sql,
                    &format!("{}lead", crate::harness::ROLE_CONFIG_META_PREFIX),
                    &narrowed,
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("narrow lead");
        let blind = lead_rail(&daemon).await;
        for needle in forbidden {
            assert!(!blind.contains(needle), "{needle} leaked: {blind}");
        }
        daemon.shutdown();
    }

    type Phase = (&'static str, fn(&mut Tx));

    fn role_agent(role: CanonicalRole) -> String {
        match role {
            CanonicalRole::Root => ids::AGENT_COORDINATOR.into(),
            other => format!("agent-rt-{}", other.as_str()),
        }
    }

    /// A recommendation that dispatch rejects as invalid (including a missing required argument), unsupported or denied is a rail defect.
    fn rail_defect(outcome: &Result<Value, McpError>) -> Option<String> {
        match outcome {
            Err(err)
                if matches!(
                    err.code(),
                    "INVALID_ARGUMENT" | "PERMISSION_DENIED" | "UNSUPPORTED"
                ) =>
            {
                Some(err.to_string())
            }
            Ok(payload) if super::super::handlers::payload_is_error(payload) => {
                match payload.pointer("/issue/code").and_then(Value::as_str) {
                    Some(
                        "ISSUE_CODE_INVALID_ARGUMENT"
                        | "ISSUE_CODE_PERMISSION_DENIED"
                        | "ISSUE_CODE_UNSUPPORTED",
                    ) => Some(payload.to_string()),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    #[tokio::test]
    async fn every_recommended_call_round_trips_through_dispatch_for_every_role() {
        use super::super::handlers::dispatch_mcp_tool;
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};

        let (_dir, daemon) = open();
        let idle = "agent-rt-idle";
        daemon
            .host(move |tx| {
                for role in CanonicalRole::ALL {
                    let id = role_agent(role);
                    let parent = match role {
                        CanonicalRole::Root => None,
                        CanonicalRole::SubCoordinator | CanonicalRole::Lead => {
                            Some(ids::AGENT_COORDINATOR.to_owned())
                        }
                        _ => Some(role_agent(CanonicalRole::Lead)),
                    };
                    if role != CanonicalRole::Root {
                        let mut row = agent(
                            &id,
                            parent.as_deref().unwrap_or_default(),
                            role.as_str(),
                            v1::AgentState::Running,
                        );
                        row.parent_id = parent;
                        tx.internal()
                            .agents
                            .entry(id.clone())
                            .or_default()
                            .mission_id = ids::MISSION_LIVE.into();
                        tx.put(row);
                    }
                    super::super::test_support::install_pin(tx, &id);
                    let lane_id = format!("lane-rt-{}", role.as_str());
                    tx.internal()
                        .nodes
                        .insert(lane_id.clone(), meta(false, true, None));
                    tx.put(lane(&lane_id, &id));
                }
                let row = agent(
                    idle,
                    &role_agent(CanonicalRole::Lead),
                    "implementer",
                    v1::AgentState::Queued,
                );
                tx.internal()
                    .agents
                    .entry(idle.into())
                    .or_default()
                    .mission_id = ids::MISSION_LIVE.into();
                tx.put(row);
                super::super::test_support::install_pin(tx, idle);
                tx.internal()
                    .nodes
                    .insert("lane-rt-idle".into(), meta(false, false, None));
                tx.put(lane("lane-rt-idle", idle));
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed roles");

        let authority = McpTokenAuthority::new().expect("authority");
        let mut actors = Vec::new();
        for role in CanonicalRole::ALL {
            let id = role_agent(role);
            let minted = authority
                .mint_agent_token(
                    &daemon,
                    MintTokenSpec {
                        agent_id: id.clone(),
                        role_key: role.as_str().into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch: 1,
                        pin_generation: daemon.read(|state| {
                            state.get::<v1::Pin>(&id).map_or(0, |pin| pin.generation)
                        }),
                    },
                )
                .await
                .expect("mint");
            actors.push((
                role,
                id,
                authority
                    .verify_agent_token(&daemon, minted.bearer())
                    .await
                    .expect("verify"),
            ));
        }

        let phases: [Phase; 5] = [
            ("unverified lanes", |_| {}),
            ("verified lanes", |tx| {
                tx.internal().nodes.for_each_mut(|_, node| {
                    node.attestation = meta(false, true, Some("sha1")).attestation;
                });
            }),
            ("approved lanes", |tx| {
                for id in tx.internal().nodes.keys().cloned().collect::<Vec<_>>() {
                    if let Some(mut node) = tx.get::<v1::PlanNode>(&id).cloned() {
                        node.verdict = Some(v1::Verdict::Approve as i32);
                        node.reviewed_sha = Some("sha1".into());
                        tx.put(node);
                    }
                }
            }),
            ("ready node", |tx| {
                tx.internal().nodes.for_each_mut(|id, node| {
                    node.done = id != "lane-rt-idle";
                    if id == "lane-rt-idle" {
                        // Unattested and idle, so coordinators reach `run_ready` rather than `mark_done`.
                        node.attestation = None;
                    }
                });
            }),
            ("untriaged finding", |tx| {
                tx.put(v1::Finding {
                    r#ref: Some(tx.make_ref("findings", "finding-rt-1", 1)),
                    lane_id: "lane-rt-idle".into(),
                    kind: Some(v1::FollowUpKind::default() as i32),
                    summary: "x".into(),
                    ..Default::default()
                });
            }),
        ];

        let files: Vec<String> = (0..6).map(|i| format!("src/f{i}.rs")).collect();
        let errors = [
            McpError::InvalidArgument("x".into()),
            McpError::PermissionDenied("x".into()),
            McpError::GateBlocked("x".into()),
            McpError::from(tonic::Status::failed_precondition(
                v1::IssueCode::PlanUnreviewed.as_str_name(),
            )),
        ];

        let narrowed = super::super::RoleSurface {
            allowed_builtin_tools: Some(vec!["plan_read".to_owned()]),
            custom_roles: Vec::new(),
        };
        let mut views: Vec<(CanonicalRole, &str, Option<&[String]>)> = actors
            .iter()
            .map(|(role, id, _)| (*role, id.as_str(), None))
            .collect();
        let lead_id = role_agent(CanonicalRole::Lead);
        views.push((
            CanonicalRole::Lead,
            &lead_id,
            narrowed.allowed_builtin_tools.as_deref(),
        ));

        let mut emitted = 0;
        let mut narrowed_emitted = 0;
        let mut ran_ready = 0;
        let mut seen = std::collections::BTreeSet::new();
        for (label, apply) in phases {
            daemon
                .host(move |tx| {
                    apply(tx);
                    Ok(())
                })
                .await
                .expect("host")
                .expect("apply phase");
            let mut steps = Vec::new();
            for &(role, id, allow) in &views {
                let rail_view = RailView {
                    allow,
                    ..view(id, role)
                };
                let role = (role, allow.is_some());
                daemon.read(|state| {
                    steps.push((role, rail(state, &rail_view, None, Ok(&json!({})))));
                    for err in &errors {
                        steps.push((
                            role,
                            rail(state, &rail_view, Some(McpTool::Implement), Err(err)),
                        ));
                    }
                    let slice_rejection = super::super::actions::check_slice(
                        json!({ "parent_id": id, "task": "t" }).as_object().unwrap(),
                        &files,
                    )
                    .expect("check")
                    .expect("typed rejection payload");
                    steps.push((
                        role,
                        rail(
                            state,
                            &rail_view,
                            Some(McpTool::Implement),
                            Ok(&slice_rejection),
                        ),
                    ));
                });
            }
            for ((role, is_narrowed), step) in steps {
                let Some(name) = step.recommended_tool.as_deref() else {
                    continue;
                };
                let tool = McpTool::from_name(name).expect("recommended tool exists");
                let args = step.recommended_args.clone().unwrap_or_else(|| json!({}));
                let key = (
                    role.as_str(),
                    is_narrowed,
                    label,
                    name.to_owned(),
                    args.to_string(),
                );
                if !seen.insert(key) {
                    continue;
                }
                let (_, _, actor) = actors.iter().find(|(r, ..)| *r == role).unwrap();
                let access = if is_narrowed {
                    let action = args.get("action").and_then(Value::as_str);
                    super::super::authorize_call(Some((role, &narrowed)), tool, action)
                        .unwrap_or_else(|err| {
                            panic!(
                                "{label}: narrowed lead recommended denied {name} {args}: {err:?}"
                            )
                        })
                } else {
                    tool_access(role, tool).expect("rail recommends only visible tools")
                };
                let outcome = dispatch_mcp_tool(&daemon, actor, tool, access, &args).await;
                assert_eq!(
                    rail_defect(&outcome),
                    None,
                    "{label}: {} recommended {name} {args}: {outcome:?}",
                    role.as_str()
                );
                if args.get("action").and_then(Value::as_str) == Some("run_ready") {
                    let payload = outcome.as_ref().expect("run_ready dispatches");
                    assert!(
                        !super::super::handlers::payload_is_error(payload),
                        "{label}: {} run_ready {args}: {payload}",
                        role.as_str()
                    );
                    ran_ready += 1;
                }
                emitted += 1;
                narrowed_emitted += usize::from(is_narrowed);
            }
        }
        assert!(emitted > 20, "the rail exercised too few calls: {emitted}");
        assert!(ran_ready > 0, "no coordinator was steered to run_ready");
        assert!(narrowed_emitted > 0, "the narrowed lead was never steered");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn nudge_and_invariant_docs_decorate_the_rail_compactly() {
        let (_dir, daemon) = open();
        let lead = Actor::agent("tok-lead", LEAD, "lead", ids::MISSION_LIVE, 1, 0);
        let base = NextStep {
            hint: "no pending plan obligations".into(),
            ..Default::default()
        };
        let nudge = LeadDelegationNudge {
            agent_id: LEAD.into(),
            threshold: DirectWorkThreshold::FileEdits,
        };
        let step = with_nudge(&daemon, &lead, base.clone(), &nudge).await;
        assert!(step.hint.starts_with("lead_delegation_nudge:"));
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.implement"));
        assert!(step.hint.len() <= MAX_HINT_BYTES);

        let narrowed = json!({ "allowed_builtin_tools": ["plan_read"] }).to_string();
        daemon
            .host(move |tx| {
                crate::storage::set_meta(
                    tx.sql,
                    &format!("{}lead", crate::harness::ROLE_CONFIG_META_PREFIX),
                    &narrowed,
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("narrow lead");
        let gated = with_nudge(&daemon, &lead, base.clone(), &nudge).await;
        assert!(gated.hint.starts_with("lead_delegation_nudge:"));
        assert_eq!(
            gated.recommended_tool, None,
            "narrowed lead cannot implement"
        );
        daemon.shutdown();

        let hints = [
            DocHint {
                id: "doc-b".into(),
                summary: "bg".into(),
                kind: DocKind::Background,
            },
            DocHint {
                id: "doc-inv".into(),
                summary: "never block".into(),
                kind: DocKind::Invariant,
            },
        ];
        let step = with_invariant_docs(base.clone(), &hints);
        assert_eq!(
            step.hint,
            "no pending plan obligations | kind=invariant docs: doc-inv"
        );
        assert_eq!(with_invariant_docs(base.clone(), &hints[..1]), base);
    }

    #[tokio::test]
    async fn open_stage_check_outranks_unverified_owned_lane() {
        let (_dir, daemon) = open();
        seed(
            &daemon,
            v1::AgentState::Running,
            vec![(lane("lane-ns-owned", LEAD), meta(false, true, None))],
        )
        .await;
        daemon
            .host(|tx| {
                tx.put(v1::Stage {
                    r#ref: Some(tx.make_ref("stages", "stage-ns-1", 1)),
                    owner: Some(tx.make_ref("agents", LEAD, 1)),
                    ordinal: 0,
                    name: "Pre-delegate".into(),
                    ..Default::default()
                });
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", "check-ns-1", 1)),
                    stage_id: "stage-ns-1".into(),
                    ordinal: 0,
                    name: "stage_gate".into(),
                    expected_kind: "artifact".into(),
                    required: true,
                    satisfied: false,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();

        let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert_eq!(lead.recommended_tool.as_deref(), Some("akort.stage_update"));
        assert_eq!(
            lead.recommended_args,
            Some(json!({ "check_id": "check-ns-1" }))
        );

        daemon
            .host(|tx| {
                let mut check = tx.get::<v1::StageCheck>("check-ns-1").cloned().unwrap();
                check.satisfied = true;
                tx.put(check);
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
        assert!(
            lead.hint.contains("lane-ns-owned") && lead.hint.contains("akort.run_tests"),
            "{lead:?}"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn stage_check_unmet_nudge_directs_stage_update_and_mark_done_retry() {
        let (_dir, daemon) = open();
        seed(
            &daemon,
            v1::AgentState::Running,
            vec![(lane("lane-ns-nudge", LEAD), meta(false, true, None))],
        )
        .await;
        daemon
            .host(|tx| {
                tx.put(v1::Stage {
                    r#ref: Some(tx.make_ref("stages", "stage-ns-n", 1)),
                    owner: Some(tx.make_ref("agents", LEAD, 1)),
                    ordinal: 0,
                    name: "Complete".into(),
                    ..Default::default()
                });
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", "check-ns-n", 4)),
                    stage_id: "stage-ns-n".into(),
                    ordinal: 0,
                    name: "Lane completion ready".into(),
                    expected_kind: "artifact".into(),
                    required: true,
                    satisfied: false,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();

        let nudge_payload = json!({
            "phase": "completed",
            "result": { "kind": crate::mission::control::STAGE_CHECK_UNMET, "id": "lane-ns-nudge" },
        });
        let view = RailView {
            agent_id: LEAD,
            role: CanonicalRole::Lead,
            allow: None,
            mission_id: ids::MISSION_LIVE,
        };
        let step = daemon.read(|state| {
            rail(
                state,
                &view,
                Some(McpTool::LaneComplete),
                Ok(&nudge_payload),
            )
        });
        assert!(step.hint.contains("ACTION REQUIRED (nudge"), "{step:?}");
        assert!(
            step.hint.contains("retry akort.lane_complete(mark_done)"),
            "{step:?}"
        );
        assert_eq!(step.recommended_tool.as_deref(), Some("akort.stage_update"));
        assert_eq!(
            step.recommended_args,
            Some(json!({ "check_id": "check-ns-n", "expected_revision": 4 }))
        );
        daemon.shutdown();
    }
}
