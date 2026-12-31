//! Deterministic `next_step` rail computed from Plan/Stage state (doc 07 "handholding" items 3-4).

use akort_daemon_authz::authz::{self, ActorKind, BuiltInTool, CanonicalRole};
use akort_daemon_plan_engine::plan_engine;
use akort_proto::v1;
use serde_json::{Value, json};

use super::handlers::action_permitted;
#[cfg(test)]
use super::{RoleSurface, actions, authorize_call, handlers, test_support};
use crate::daemon::{Actor, AkortDaemon};
use crate::design::gate::design_gate_hint;
use crate::mcp::McpError;
use crate::mcp::advisories::LeadDelegationNudge;
use crate::mcp::catalog::{McpTool, NextStep, SLICE_CAP_MAX_FILES, action_survives, tool_access};
use crate::mcp::preamble::{DocHint, DocKind};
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
            == Some(akort_daemon_mission::mission::control::STAGE_CHECK_UNMET)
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
            Some(json!({
                "question": format!(
                    "Plan {} has no approved review, so my launch was refused. Can you get it reviewed?",
                    view.mission_id
                )
            })),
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
                .then(|| plan_engine::current_pr(state, node_id).ok().flatten())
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
            let block = v1::Ref {
                kind: blockers("kind").unwrap_or_default().to_owned(),
                id: node_id.to_owned(),
                ..Default::default()
            };
            // `attach_design` needs a path the rail cannot know, so it stays a hint.
            if let Some(hint) = design_gate_hint(&block) {
                return Some(view.step(hint, None, None));
            }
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
                let question = format!(
                    "{name} is outside my role. Can you do this step for me, or tell me how to go on without it?"
                );
                return Some(view.step(
                    hint,
                    Some(McpTool::AskParent),
                    Some(json!({ "question": question })),
                ));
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
            r.source_id == view.agent_id
                && akort_daemon_mission::mission::control::escalatable(r)
                && tied(r)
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
                akort_daemon_mission::mission::revision(&check.r#ref),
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
mod tests;
