//! Agent control RPCs (stages, parent questions, escalation, runtime permissions) and stage nudges.

use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, PermissionScope, RuntimeMode};
use rusqlite::params;
use sha2::Digest;

use super::waves::enqueue_system_wake;
use super::{
    bump, enum_field, mission_of_agent, refresh_mission, required, revision, set_agent_state,
    target,
};
use crate::authz::{
    CanonicalRole, canonical_agent_mission, canonical_node_mission, is_same_or_descendant,
    node_in_subtree,
};
use crate::clock::ts;
use crate::error::{
    Rejection, conflict_with, gate_blocked, invalid, issue, not_found, revision_conflict,
};
use crate::plan_engine::pr_order::PrUnknown;
use crate::plan_engine::review_gates::{bound_pr, current_pr_unknown};
use crate::state::{DaemonState, ScopedMode, agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx};

const MAX_ANCESTRY_DEPTH: usize = 10_000;

/// `Blocker.reason_code` of an unmet required stage check.
pub const STAGE_CHECK_UNMET: &str = "stage_check_unmet";

/// Who a command acts as: an operator (owner or device) or a live agent with its parsed role.
enum Caller {
    Operator,
    Agent {
        id: String,
        role: Option<CanonicalRole>,
    },
}

fn caller(tx: &Tx) -> Caller {
    match tx.get::<v1::Agent>(tx.actor) {
        Some(agent) => Caller::Agent {
            id: tx.actor.to_owned(),
            role: CanonicalRole::parse(&agent.role_key),
        },
        None => Caller::Operator,
    }
}

fn sql_err(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

fn stage_mission<'a>(state: &'a DaemonState, stage: &'a v1::Stage) -> Option<&'a str> {
    let owner = stage.owner.as_ref()?;
    match owner.kind.as_str() {
        "agents" => canonical_agent_mission(state, &owner.id),
        "plan_nodes" => canonical_node_mission(state, &owner.id),
        "missions" => Some(owner.id.as_str()),
        _ => None,
    }
}

/// The caller owns the stage (or a lane it supervises), or is Root of the stage's mission.
fn may_update_stage(state: &DaemonState, caller: &Caller, stage: &v1::Stage) -> bool {
    let Caller::Agent { id, role } = caller else {
        return true;
    };
    let Some(owner) = stage.owner.as_ref() else {
        return false;
    };
    let mission = stage_mission(state, stage);
    if mission.is_none() || canonical_agent_mission(state, id) != mission {
        return false;
    }
    if *role == Some(CanonicalRole::Root) {
        return true;
    }
    match owner.kind.as_str() {
        "agents" => is_same_or_descendant(state, id, &owner.id),
        "plan_nodes" => node_in_subtree(state, id, &owner.id),
        "missions" => true,
        _ => false,
    }
}

fn may_waive(caller: &Caller) -> bool {
    match caller {
        Caller::Operator => true,
        Caller::Agent { role, .. } => {
            role.is_some_and(|r| r == CanonicalRole::Root || r.is_subtree_coordinator())
        }
    }
}

fn kind_matches(expected: &str, actual: &str) -> bool {
    expected.trim_end_matches('s') == actual.trim_end_matches('s')
}

/// Binds evidence to `(check_id, lane_id, head_sha, expected_kind)`.
pub(crate) fn bind_evidence(
    tx: &Tx,
    check: &v1::StageCheck,
    stage: &v1::Stage,
    evidence: &v1::Ref,
) -> Result<(), Rejection> {
    if evidence.id.is_empty()
        || (!evidence.environment_id.is_empty() && evidence.environment_id != tx.env)
    {
        return Err(invalid());
    }
    if check.expected_kind != "verification" {
        return (kind_matches(&check.expected_kind, &evidence.kind)
            && evidence_in_scope(tx.state(), stage, &evidence.kind, &evidence.id))
        .then_some(())
        .ok_or_else(invalid);
    }
    let lane_id = stage
        .owner
        .as_ref()
        .filter(|owner| owner.kind == "plan_nodes")
        .map(|owner| owner.id.as_str())
        .ok_or_else(invalid)?;
    let node = tx.get::<v1::PlanNode>(lane_id).ok_or_else(not_found)?;
    let attestation = tx
        .internal_ref()
        .nodes
        .get(lane_id)
        .and_then(|meta| meta.attestation.as_ref())
        .ok_or_else(|| issue(IssueCode::GateBlocked))?;
    if evidence.kind != "attestations" {
        return Err(invalid());
    }
    if attestation.attempt_id.is_empty()
        || evidence.id != attestation.attempt_id
        || attestation.evidence_revision != node.evidence_revision
    {
        return Err(issue(IssueCode::StaleTurn));
    }
    let head = bound_pr(tx.state(), lane_id)
        .map_err(|PrUnknown| current_pr_unknown(tx, lane_id))?
        .map_or(attestation.head_sha.as_str(), |pr| pr.head_sha.as_str());
    if head != attestation.head_sha {
        return Err(issue(IssueCode::StaleTurn));
    }
    if attestation.passed != Some(true) {
        return Err(issue(IssueCode::GateBlocked));
    }
    Ok(())
}

/// A lane inside the stage's scope: the stage's own lane, a lane its owner agent supervises, or any lane of its mission.
fn lane_in_scope(state: &DaemonState, stage: &v1::Stage, lane_id: &str) -> bool {
    let (Some(owner), Some(mission)) = (stage.owner.as_ref(), stage_mission(state, stage)) else {
        return false;
    };
    if canonical_node_mission(state, lane_id) != Some(mission) {
        return false;
    }
    match owner.kind.as_str() {
        "plan_nodes" => owner.id == lane_id,
        "agents" => node_in_subtree(state, &owner.id, lane_id),
        "missions" => true,
        _ => false,
    }
}

/// Non-verification evidence must be a live row tied to the stage's scope, per kind:
/// plan node, finding, PR and PR check by lane; contract by publisher lane and mission;
/// artifact only by being linked from an in-scope lane's attestation, finding or contract
/// (authorship alone never binds it). Every other kind is rejected.
fn evidence_in_scope(state: &DaemonState, stage: &v1::Stage, kind: &str, id: &str) -> bool {
    let lane = |lane_id: &str| lane_in_scope(state, stage, lane_id);
    match kind {
        "plan_nodes" => state.get::<v1::PlanNode>(id).is_some() && lane(id),
        "findings" => state
            .get::<v1::Finding>(id)
            .is_some_and(|finding| lane(&finding.lane_id)),
        "prs" => state
            .get::<v1::PullRequest>(id)
            .is_some_and(|pr| lane(&pr.lane_id)),
        "pr_checks" => state
            .get::<v1::PrCheck>(id)
            .and_then(|check| state.get::<v1::PullRequest>(&check.pr_id))
            .is_some_and(|pr| lane(&pr.lane_id)),
        "contracts" => state.get::<v1::Contract>(id).is_some_and(|contract| {
            stage_mission(state, stage) == Some(contract.mission_id.as_str())
                && lane(&contract.publisher_node_id)
        }),
        "artifacts" => {
            state.get::<v1::Artifact>(id).is_some() && artifact_linked_to_scope(state, stage, id)
        }
        _ => false,
    }
}

fn artifact_linked_to_scope(state: &DaemonState, stage: &v1::Stage, artifact_id: &str) -> bool {
    let is_it = |reference: &Option<v1::Ref>| {
        reference
            .as_ref()
            .is_some_and(|r| r.kind == "artifacts" && r.id == artifact_id)
    };
    let attested = state.internal.nodes.iter().any(|(lane_id, meta)| {
        meta.attestation
            .as_ref()
            .and_then(|attestation| attestation.artifact_ref.as_deref())
            == Some(artifact_id)
            && lane_in_scope(state, stage, lane_id)
    });
    attested
        || state.rows::<v1::Finding>().values().any(|finding| {
            is_it(&finding.evidence_ref) && lane_in_scope(state, stage, &finding.lane_id)
        })
        || state.rows::<v1::Contract>().values().any(|contract| {
            is_it(&contract.signature_ref)
                && stage_mission(state, stage) == Some(contract.mission_id.as_str())
                && lane_in_scope(state, stage, &contract.publisher_node_id)
        })
}

/// Recomputes `Stage.{satisfied, required}` from its checks; writes only on change.
fn sync_stage_counts(tx: &mut Tx, stage_id: &str) {
    let Some(mut stage) = tx.get::<v1::Stage>(stage_id).cloned() else {
        return;
    };
    let required = tx
        .rows::<v1::StageCheck>()
        .values()
        .filter(|check| check.stage_id == stage_id && check.required);
    let (mut total, mut satisfied) = (0u64, 0u64);
    for check in required {
        total += 1;
        satisfied += u64::from(check.satisfied);
    }
    if stage.satisfied != satisfied || stage.required != total {
        stage.satisfied = satisfied;
        stage.required = total;
        bump(&mut stage.r#ref);
        tx.put(stage);
    }
}

/// `UpdateStage`: records evidence for, or waives, one stage check.
pub fn update_stage(tx: &mut Tx, request: &v1::UpdateStageRequest) -> Decision {
    let mut check = tx
        .get::<v1::StageCheck>(&request.check_id)
        .cloned()
        .ok_or_else(not_found)?;
    let stage = tx
        .get::<v1::Stage>(&check.stage_id)
        .cloned()
        .ok_or_else(not_found)?;
    // MCP callers rarely know the check revision, so 0 means unconditional.
    let expected = super::meta(&request.meta)?.expected_revision;
    if expected != 0 && expected != revision(&check.r#ref) {
        return Err(revision_conflict(revision(&check.r#ref)));
    }
    let caller = caller(tx);
    if !may_update_stage(tx.state(), &caller, &stage) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    match request.waive_reason.as_deref() {
        Some(reason) => {
            let reason = reason.trim();
            if reason.is_empty() || request.evidence_ref.is_some() {
                return Err(invalid());
            }
            if !may_waive(&caller) {
                return Err(issue(IssueCode::PermissionDenied));
            }
            check.waiver = Some(v1::StageWaiver {
                actor_id: tx.actor.to_owned(),
                reason: reason.to_owned(),
                waived_at: Some(ts(tx.now)),
            });
            check.evidence_ref = None;
        }
        None => {
            let evidence = request.evidence_ref.clone().ok_or_else(invalid)?;
            bind_evidence(tx, &check, &stage, &evidence)?;
            check.evidence_ref = Some(evidence);
            check.waiver = None;
        }
    }
    check.satisfied = true;
    check.verified_by = Some(tx.actor.to_owned());
    let rev = bump(&mut check.r#ref);
    let result = check.r#ref.clone();
    let stage_id = check.stage_id.clone();
    tx.put(check);
    sync_stage_counts(tx, &stage_id);
    Ok(Accepted::completed(rev, result))
}

/// Where an `OwnerRequest` is addressed: encoded in `route_ref` as an `agents` ref, else the Owner.
enum Addressee {
    Agent(String),
    Owner,
}

fn addressee_of(request: &v1::OwnerRequest) -> Addressee {
    match &request.route_ref {
        Some(route) if route.kind == "agents" && !route.id.is_empty() => {
            Addressee::Agent(route.id.clone())
        }
        _ => Addressee::Owner,
    }
}

/// `escalate` can only re-target a request still addressed to an agent; the Owner is the top.
pub fn escalatable(request: &v1::OwnerRequest) -> bool {
    request.resolution.is_none() && matches!(addressee_of(request), Addressee::Agent(_))
}

fn parent_of(state: &DaemonState, agent_id: &str) -> Option<String> {
    state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.parent_id.clone())
        .filter(|parent| !parent.is_empty() && state.get::<v1::Agent>(parent).is_some())
}

fn route_ref(tx: &Tx, addressee: &Addressee) -> v1::Ref {
    match addressee {
        Addressee::Agent(id) => tx.make_ref("agents", id, 1),
        Addressee::Owner => tx.make_ref("environments", tx.env, 1),
    }
}

/// `AskParent`: an `OwnerRequest` addressed to the caller's parent; never consumes a wave wake.
pub fn ask_parent(tx: &mut Tx, request: &v1::AskParentRequest) -> Decision {
    let agent_id = tx.actor.to_owned();
    let agent = tx
        .get::<v1::Agent>(&agent_id)
        .cloned()
        .ok_or_else(|| issue(IssueCode::PermissionDenied))?;
    let open_ask = tx.rows::<v1::OwnerRequest>().values().find(|open| {
        open.source_id == agent_id
            && open.resolution.is_none()
            && matches!(open.body, Some(v1::owner_request::Body::Escalation(_)))
    });
    if let Some(open) = open_ask {
        return Err(conflict_with(
            IssueCode::RevisionConflict,
            open.r#ref.clone().unwrap_or_default(),
        ));
    }
    let addressee = parent_of(tx.state(), &agent_id).map_or(Addressee::Owner, Addressee::Agent);
    let mission_id = mission_of_agent(tx.state(), &agent_id);
    let id = tx.next_id("request");
    let owner_request = v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", &id, 1)),
        source_id: agent_id.clone(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        route_ref: Some(route_ref(tx, &addressee)),
        blocking: true,
        created_at: Some(ts(tx.now)),
        body: Some(v1::owner_request::Body::Escalation(v1::EscalationBody {
            from_agent_id: agent_id.clone(),
            question: format!("{} needs input from its parent.", agent.title),
            context_ref: request.context_ref.clone(),
        })),
        resolution: None,
        source_mission_id: mission_id.clone(),
        source_mission_title: None,
        source_agent_title: Some(agent.title.clone()),
        source_agent_role: Some(agent.role_key.clone()),
    };
    let result = owner_request.r#ref.clone();
    tx.put(owner_request);
    let waiting = match addressee {
        Addressee::Agent(_) => AgentState::Waiting,
        Addressee::Owner => AgentState::NeedsYou,
    };
    set_agent_state(tx, &agent_id, waiting)?;
    if let Some(mission_id) = mission_id {
        refresh_mission(tx, &mission_id);
    }
    Ok(Accepted::completed(1, result))
}

/// `Escalate`: re-targets an open request to the addressee's parent, or to the Owner.
pub fn escalate(tx: &mut Tx, request: &v1::EscalateRequest) -> Decision {
    let mut owner_request = tx
        .get::<v1::OwnerRequest>(&request.request_id)
        .cloned()
        .ok_or_else(not_found)?;
    if owner_request.resolution.is_some() {
        let winner = owner_request.r#ref.clone().unwrap_or_default();
        return Err(conflict_with(IssueCode::RevisionConflict, winner));
    }
    let current = addressee_of(&owner_request);
    if let Caller::Agent { id, .. } = caller(tx) {
        let state = tx.state();
        let in_mission = canonical_agent_mission(state, &id)
            == canonical_agent_mission(state, &owner_request.source_id);
        let involved = id == owner_request.source_id
            || matches!(&current, Addressee::Agent(addressed) if *addressed == id)
            || is_same_or_descendant(state, &id, &owner_request.source_id);
        if !in_mission || !involved {
            return Err(issue(IssueCode::PermissionDenied));
        }
    }
    let next = match &current {
        Addressee::Agent(addressed) => {
            parent_of(tx.state(), addressed).map_or(Addressee::Owner, Addressee::Agent)
        }
        Addressee::Owner => return Err(issue(IssueCode::GateBlocked)),
    };
    owner_request.route_ref = Some(route_ref(tx, &next));
    let rev = bump(&mut owner_request.r#ref);
    let result = owner_request.r#ref.clone();
    let source = owner_request.source_id.clone();
    tx.put(owner_request);
    if matches!(next, Addressee::Owner)
        && tx
            .get::<v1::Agent>(&source)
            .is_some_and(|agent| agent_state(agent) == Some(AgentState::Waiting))
    {
        set_agent_state(tx, &source, AgentState::NeedsYou)?;
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &source) {
        refresh_mission(tx, &mission_id);
    }
    Ok(Accepted::completed(rev, result))
}

/// `SetPermissions`: writes the runtime mode at AGENT, SUBTREE or MISSION scope.
pub fn set_permissions(tx: &mut Tx, request: &v1::SetPermissionsRequest) -> Decision {
    let scope: PermissionScope = enum_field("scope", request.scope)?;
    let mode: RuntimeMode = enum_field("mode", request.mode)?;
    let target = target(&request.meta)?;
    match scope {
        PermissionScope::Mission => {
            let mission_id = required(target.mission_id.as_ref())?;
            let mission = tx.get::<v1::Mission>(&mission_id).ok_or_else(not_found)?;
            let result = mission.r#ref.clone();
            tx.internal()
                .missions
                .get_mut(&mission_id)
                .ok_or_else(not_found)?
                .runtime_mode = Some(mode as i32);
            Ok(Accepted::completed(revision(&result), result))
        }
        PermissionScope::Agent | PermissionScope::Subtree => {
            let agent_id = required(target.entity_id.as_ref())?;
            let agent = tx.get::<v1::Agent>(&agent_id).ok_or_else(not_found)?;
            let result = agent.r#ref.clone();
            tx.internal()
                .agents
                .get_mut(&agent_id)
                .ok_or_else(not_found)?
                .runtime_mode = Some(ScopedMode {
                mode: mode as i32,
                scope: scope as i32,
            });
            Ok(Accepted::completed(revision(&result), result))
        }
    }
}

/// Own AGENT override → nearest ancestor SUBTREE → mission; `None` when no mode was ever set explicitly.
pub fn effective_runtime_mode(state: &DaemonState, agent_id: &str) -> Option<RuntimeMode> {
    let mut cursor = Some(agent_id);
    for _ in 0..MAX_ANCESTRY_DEPTH {
        let Some(id) = cursor else {
            break;
        };
        let scoped = state
            .internal
            .agents
            .get(id)
            .and_then(|meta| meta.runtime_mode);
        if let Some(scoped) = scoped
            && (id == agent_id || scoped.scope == PermissionScope::Subtree as i32)
        {
            return Some(
                RuntimeMode::try_from(scoped.mode).unwrap_or(RuntimeMode::ApprovalRequired),
            );
        }
        cursor = state
            .tables
            .agents
            .get(id)
            .and_then(|agent| agent.parent_id.as_deref())
            .filter(|parent| !parent.is_empty());
    }
    canonical_agent_mission(state, agent_id)
        .and_then(|mission_id| state.internal.missions.get(mission_id))
        .and_then(|mission| mission.runtime_mode)
        .map(|raw| RuntimeMode::try_from(raw).unwrap_or(RuntimeMode::ApprovalRequired))
}

/// Mission-scope `InteractionMode` persisted at `CreateMission` for `agent_id`'s mission.
pub fn mission_interaction_mode(
    state: &DaemonState,
    agent_id: &str,
) -> Option<v1::InteractionMode> {
    canonical_agent_mission(state, agent_id)
        .and_then(|mission_id| state.internal.missions.get(mission_id))
        .and_then(|mission| mission.interaction_mode)
        .and_then(|raw| v1::InteractionMode::try_from(raw).ok())
}

fn owns_stage(state: &DaemonState, agent_id: &str, stage: &v1::Stage) -> bool {
    let Some(owner) = stage.owner.as_ref() else {
        return false;
    };
    match owner.kind.as_str() {
        "agents" => owner.id == agent_id,
        "plan_nodes" => state
            .get::<v1::PlanNode>(&owner.id)
            .is_some_and(|node| node.owner == agent_id),
        _ => false,
    }
}

/// The one stage-selection rule: the `Agent.stage_ref` stage tree when it resolves, else stages the agent owns.
pub fn applicable_stages(state: &DaemonState, agent_id: &str) -> BTreeSet<String> {
    let stages = state.rows::<v1::Stage>();
    let root = state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.stage_ref.as_ref())
        .filter(|stage_ref| stages.contains_key(&stage_ref.id));
    let Some(root) = root else {
        return stages
            .iter()
            .filter(|(_, stage)| owns_stage(state, agent_id, stage))
            .map(|(id, _)| id.clone())
            .collect();
    };
    let mut tree = BTreeSet::from([root.id.clone()]);
    loop {
        let children: Vec<String> = stages
            .iter()
            .filter(|(id, stage)| {
                !tree.contains(*id)
                    && stage
                        .parent_stage
                        .as_ref()
                        .is_some_and(|parent| tree.contains(&parent.id))
            })
            .map(|(id, _)| id.clone())
            .collect();
        if children.is_empty() {
            return tree;
        }
        tree.extend(children);
    }
}

/// Required checks of the agent's applicable stages that are neither satisfied nor waived, in key order.
fn unmet_checks<'a>(state: &'a DaemonState, agent_id: &str) -> Vec<&'a v1::StageCheck> {
    let applicable = applicable_stages(state, agent_id);
    if applicable.is_empty() {
        return Vec::new();
    }
    state
        .rows::<v1::StageCheck>()
        .values()
        .filter(|check| check.required && !check.satisfied && check.waiver.is_none())
        .filter(|check| applicable.contains(&check.stage_id))
        .collect()
}

/// Applicable stages of `agent_id` that still have a required check neither satisfied nor waived.
pub fn unmet_required_stages(state: &DaemonState, agent_id: &str) -> Vec<String> {
    let stages: BTreeSet<&str> = unmet_checks(state, agent_id)
        .into_iter()
        .map(|check| check.stage_id.as_str())
        .collect();
    stages.into_iter().map(str::to_owned).collect()
}

/// One `stage_check_unmet` blocker per unmet required check; the read gate and `completion_gate` both derive from this.
pub fn stage_blockers(state: &DaemonState, env: &str, agent_id: &str) -> Vec<v1::Blocker> {
    let reference = |kind: &str, id: &str, revision: u64| v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: env.to_owned(),
    };
    unmet_checks(state, agent_id)
        .into_iter()
        .map(|check| {
            let check_id = ref_id(&check.r#ref);
            v1::Blocker {
                r#ref: Some(reference(
                    "blockers",
                    &format!("{agent_id}:{STAGE_CHECK_UNMET}:{check_id}"),
                    0,
                )),
                blocked: Some(reference("agents", agent_id, 0)),
                blocking: Some(reference("stage_checks", &check_id, revision(&check.r#ref))),
                reason_code: STAGE_CHECK_UNMET.to_owned(),
            }
        })
        .collect()
}

/// What one evaluation of the agent's required stage checks did.
enum StageGate {
    Met,
    Nudged,
    Spent(String),
}

/// Hash of one stage's unmet required checks at their revisions: the blocker state a nudge is for.
fn blocker_state(state: &DaemonState, agent_id: &str, stage_id: &str) -> String {
    let mut checks: Vec<(String, u64)> = unmet_checks(state, agent_id)
        .into_iter()
        .filter(|check| check.stage_id == stage_id)
        .map(|check| (ref_id(&check.r#ref), revision(&check.r#ref)))
        .collect();
    checks.sort();
    let mut hasher = sha2::Sha256::new();
    for (id, rev) in checks {
        hasher.update(format!("{id}@{rev}\0").as_bytes());
    }
    format!("blockers:{}", &hex::encode(hasher.finalize())[..16])
}

/// Writes one nudge per stage and unmet blocker state, in the caller's tx; an unchanged state never re-nudges.
fn evaluate_stages(tx: &mut Tx, agent_id: &str) -> Result<StageGate, Rejection> {
    let unmet = unmet_required_stages(tx.state(), agent_id);
    let Some(first_unmet) = unmet.first().cloned() else {
        return Ok(StageGate::Met);
    };
    if tx.get::<v1::Agent>(agent_id).is_none() {
        return Ok(StageGate::Spent(first_unmet));
    }
    let mut fresh = Vec::new();
    for stage_id in unmet {
        let state_key = blocker_state(tx.state(), agent_id, &stage_id);
        // The `turn_id` column holds the blocker-state key, so later turns of an unchanged state stay spent.
        let inserted = tx
            .sql
            .execute(
                "INSERT INTO stage_nudges (agent_id, stage_id, turn_id, nudge_count)
                 VALUES (?1, ?2, ?3, 1) ON CONFLICT (agent_id, stage_id, turn_id) DO NOTHING",
                params![agent_id, stage_id, state_key],
            )
            .map_err(sql_err)?;
        if inserted == 1 {
            fresh.push((stage_id, state_key));
        }
    }
    let Some((first, first_state)) = fresh.first().cloned() else {
        return Ok(StageGate::Spent(first_unmet));
    };
    let stages: Vec<&str> = fresh.iter().map(|(id, _)| id.as_str()).collect();
    let text = format!(
        "Required stage checks are still unmet in: {}. Satisfy them with stage_update, or ask \
         your coordinator to waive them, before finishing.",
        stages.join(", ")
    );
    let intent_key = format!("stage_nudge:{agent_id}:{first_state}:{first}");
    enqueue_system_wake(tx, agent_id, &intent_key, text, None)?;
    Ok(StageGate::Nudged)
}

/// `turn_boundary` hook: evaluates required stage checks after the settle write.
pub fn on_turn_end(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    evaluate_stages(tx, agent_id).map(|_| ())
}

/// Enqueues the one-per-stage/turn nudge for unmet required checks; true when a new nudge was written.
pub fn nudge_unmet(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    Ok(matches!(evaluate_stages(tx, agent_id)?, StageGate::Nudged))
}

/// The completion gate for MarkDone: the one place that decides whether required stage checks block completion.
///
/// `Ok(false)`: nothing unmet, complete. `Ok(true)`: the first incomplete attempt committed its nudge,
/// so the caller returns an `Ok` non-completion receipt. `Err(GateBlocked)`: still unmet after the nudge.
pub fn completion_gate(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    let unmet = stage_blockers(tx.state(), tx.env, agent_id).len() as u64;
    if unmet == 0 {
        return Ok(false);
    }
    match evaluate_stages(tx, agent_id)? {
        StageGate::Met => Ok(false),
        StageGate::Nudged => Ok(true),
        StageGate::Spent(stage_id) => Err(gate_blocked(tx.make_ref("stages", &stage_id, 1), unmet)),
    }
}

/// Marks satisfied stage checks bound to `node_id` unsatisfied after its evidence changed.
pub fn reopen_checks_for(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    let stage_ids: BTreeSet<String> = tx
        .rows::<v1::Stage>()
        .iter()
        .filter(|(_, stage)| {
            stage
                .owner
                .as_ref()
                .is_some_and(|owner| owner.kind == "plan_nodes" && owner.id == node_id)
        })
        .map(|(id, _)| id.clone())
        .collect();
    if stage_ids.is_empty() {
        return Ok(());
    }
    let bound: Vec<v1::StageCheck> = tx
        .rows::<v1::StageCheck>()
        .values()
        .filter(|check| {
            check.expected_kind == "verification"
                && check.satisfied
                && check.waiver.is_none()
                && stage_ids.contains(&check.stage_id)
        })
        .cloned()
        .collect();
    for mut check in bound {
        check.satisfied = false;
        check.evidence_ref = None;
        check.verified_by = None;
        bump(&mut check.r#ref);
        tx.put(check);
    }
    for stage_id in &stage_ids {
        sync_stage_counts(tx, stage_id);
    }
    Ok(())
}
