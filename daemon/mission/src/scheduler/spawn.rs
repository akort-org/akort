use akort_daemon_authz::mcp::catalog::SLICE_CAP_MAX_FILES;
use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, RouteEventKind};

use super::pin::install_pin;
use super::review_family::{cross_family_ok, review_author};
use super::review_slot::{bind_review_slot, resolve_review, reuse_reviewer};
use super::spawn_task::{agent_target, deliver_task, spawn_task};
use crate::authz::CanonicalRole;
use crate::capacity::InFlight;
use crate::error::{Rejection, invalid, issue, not_found};
use crate::harness::ROLE_CONFIG_META_PREFIX;
use crate::mission::checkout_policy::{self, Assignment, NewAgent};
use crate::mission::{
    bump, mission_of_agent, pause_phase, refresh_mission, set_agent_state, target,
};
use crate::routing::governance::{ApprovalTuple, GovernanceDecision};
use crate::spawn_admission::{
    admit_route_ref, advertised_pools_for_spawn, reject_reason_rejection,
};
use crate::state::{AgentMeta, DaemonState, SpawnRoute, agent_state};
use crate::storage::{Accepted, Decision, Tx, read_meta};

mod route_choice;
mod waiting_route;

use route_choice::{
    ChosenRoute, Outcome, SpawnSource, choose_spawn_route, govern, park_on_model_card,
};
pub(super) use waiting_route::{RouteSource, lacks_account, route_source};
pub(crate) use waiting_route::{missing_spawn_route, route_waiting_spawn};

/// `akort.implement` slice cap: 1..=4 owned files; larger work goes to `akort.fanout` or split lanes.
pub fn implement_slice_fits(owned_files: usize) -> bool {
    (1..=SLICE_CAP_MAX_FILES).contains(&owned_files)
}

/// Maximum concurrent non-terminal (`running`, `waiting`, `needs_you`, `queued`) agents in one mission.
/// Terminal (`done`, `failed`, `stopped`) agents release their slot; reusing a warm review slot does not consume one.
pub const MAX_ACTIVE_AGENTS_PER_MISSION: u64 = 64;

pub(crate) fn mission_active_agent_count(state: &DaemonState, mission_id: &str) -> u64 {
    let counts = state.agent_counts(mission_id);
    counts.running + counts.waiting + counts.needs_you + counts.queued
}

/// `delegate_custom` children: non-canonical keys only (else INVALID_ARGUMENT), with a `role.config.*` row (else NOT_FOUND).
pub(crate) fn require_configured_custom_role(
    sql: &rusqlite::Connection,
    role_key: &str,
) -> Result<(), crate::error::Rejection> {
    if role_key.is_empty() || CanonicalRole::parse(role_key).is_some() {
        return Err(invalid());
    }
    read_meta(sql, &format!("{ROLE_CONFIG_META_PREFIX}{role_key}"))
        .map_err(|_| issue(IssueCode::Unsupported))?
        .map(|_| ())
        .ok_or_else(not_found)
}

/// Whether a spawn must pass the sibling `DesignGate`: implement always, fanout when UI-scoped or unlisted.
pub(crate) fn spawn_triggers_design_gate(request: &v1::SpawnRequest) -> bool {
    match request
        .action
        .and_then(|raw| v1::SpawnAction::try_from(raw).ok())
    {
        Some(v1::SpawnAction::Implement) => true,
        Some(v1::SpawnAction::Fanout) => {
            request.owned_files.is_empty()
                || request
                    .owned_files
                    .iter()
                    .any(|path| crate::design::gate::is_ui_scope(path))
        }
        _ => false,
    }
}

#[doc(hidden)]
pub fn spawn(tx: &mut Tx, request: &v1::SpawnRequest) -> Decision {
    let (accepted, mission_id) = spawn_in_tx(tx, request)?;
    crate::mission::person_work::stamp(tx, &mission_id)?;
    Ok(accepted)
}

fn spawn_in_tx(
    tx: &mut Tx,
    request: &v1::SpawnRequest,
) -> Result<(Accepted, String), crate::error::Rejection> {
    let target = target(&request.meta)?.clone();
    if request.action == Some(v1::SpawnAction::Implement as i32)
        && !implement_slice_fits(request.owned_files.len())
    {
        return Err(issue(IssueCode::SliceTooLarge).with_count(request.owned_files.len() as u64));
    }
    if request.action == Some(v1::SpawnAction::DelegateCustom as i32) {
        require_configured_custom_role(tx.sql, &request.role_key)?;
    }
    let task = spawn_task(tx, request, &target)?;
    let parent = tx
        .get::<v1::Agent>(&request.parent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let parent_mission = mission_of_agent(tx.state(), &request.parent_id).ok_or_else(not_found)?;
    let mission_id = match target.mission_id.as_deref().filter(|id| !id.is_empty()) {
        Some(explicit) => {
            if tx.get::<v1::Mission>(explicit).is_none() {
                return Err(not_found());
            }
            if explicit != parent_mission {
                return Err(invalid());
            }
            explicit.to_owned()
        }
        None => parent_mission,
    };
    let mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    if pause_phase(&mission) != v1::PausePhase::Live || mission.archived {
        return Err(issue(IssueCode::GateBlocked));
    }
    let owner = tx
        .internal_ref()
        .missions
        .get(&mission_id)
        .map(|meta| meta.owner_environment_id.clone())
        .unwrap_or_else(|| tx.env.to_owned());
    if owner != tx.env {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    refuse_ended_parent(tx, &parent, &request.parent_id)?;
    if request.role_key.is_empty() {
        return Err(invalid());
    }
    let stages = request
        .stages_ref
        .clone()
        .filter(|r| !r.id.is_empty())
        .or_else(|| parent.stage_ref.clone())
        .unwrap_or_else(|| tx.make_ref("stages", "guided", 1));
    crate::mission::waves::validate_placement(tx, request)?;
    if spawn_triggers_design_gate(request) {
        crate::design::gate::check_design_gate_for_implement(tx, &mission_id, request)?;
    }
    let is_agent = tx.get::<v1::Agent>(tx.actor).is_some()
        || tx.device == crate::authz::agent_device_id(tx.actor);
    let pool_hint = if is_agent {
        let advertised = advertised_pools_for_spawn(
            tx.state(),
            true,
            &mission_id,
            &request.role_key,
            &request.parent_id,
        );
        admit_route_ref(request.route_ref.as_ref(), &advertised)?;
        String::new()
    } else {
        if let Some(route_ref) = request.route_ref.as_ref()
            && (!matches!(route_ref.kind.as_str(), "pool" | "pools")
                || route_ref.id.is_empty()
                || route_ref.id.trim() != route_ref.id)
        {
            return Err(invalid());
        }
        request
            .route_ref
            .as_ref()
            .filter(|r| matches!(r.kind.as_str(), "pool" | "pools"))
            .map(|r| r.id.clone())
            .unwrap_or_default()
    };
    let review = resolve_review(tx, request, &mission_id)?;
    let task = match &review {
        Some((binding, _)) => task.with_review_binding(binding)?,
        None => task,
    };
    let author = review
        .as_ref()
        .and_then(|(binding, _)| review_author(tx.state(), binding, &request.parent_id));
    let assigned = assign_checkout(tx, request, &mission_id)?;
    if let Some((binding, Some(reviewer_id))) = review.clone() {
        let warm_cross_family = tx
            .get::<v1::Pin>(&reviewer_id)
            .and_then(|pin| pin.route.as_ref())
            .is_none_or(|route| cross_family_ok(tx.state(), author.as_deref(), route).is_ok());
        let same_folder = assigned.is_folder_of(tx.state(), &reviewer_id);
        if !same_folder {
            tracing::info!(code = "reviewer_folder_changed", %reviewer_id, lane_id = %request.lane_id, ?assigned, "a new reviewer starts, because the warm one works in another folder");
        }
        if warm_cross_family && same_folder {
            return reuse_reviewer(tx, &reviewer_id, binding, task)
                .map(|accepted| (accepted, mission_id));
        }
    }
    let active_in_mission = mission_active_agent_count(tx.state(), &mission_id);
    if active_in_mission >= MAX_ACTIVE_AGENTS_PER_MISSION {
        return Err(issue(IssueCode::GateBlocked).with_count(active_in_mission));
    }
    let review_binding = review.map(|(binding, _)| binding);
    let source = SpawnSource {
        mission_id: mission_id.clone(),
        role_key: request.role_key.clone(),
        parent_id: request.parent_id.clone(),
        pool_hint,
        author,
        exec_env: tx.env.to_owned(),
    };
    let in_flight = InFlight::read(tx, "")?;
    let choice = choose_spawn_route(tx, &in_flight, &source)?;
    let chosen = match &choice.outcome {
        Outcome::Route(chosen) => Some(chosen),
        Outcome::NoAccount => None,
        Outcome::FamilyWait(rejection) => return Err(rejection.clone()),
    };

    let agent_id = tx.next_id("agent");
    let start = match chosen {
        None => FirstRoute::Waits,
        Some(chosen) => match govern(tx, &agent_id, &source, &choice, chosen)? {
            GovernanceDecision::Admit { .. } => FirstRoute::Pin(chosen),
            GovernanceDecision::Reject(reason) => return Err(reject_reason_rejection(reason)),
            GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            } => FirstRoute::AsksOwner(chosen, approval_id, tuple),
        },
    };
    let state = match start {
        FirstRoute::Pin(_) => AgentState::Waiting,
        FirstRoute::AsksOwner(..) => AgentState::NeedsYou,
        FirstRoute::Waits => AgentState::Queued,
    };
    let spawn_route = matches!(start, FirstRoute::Waits).then(|| SpawnRoute {
        pool_hint: Some(source.pool_hint.clone()).filter(|hint| !hint.is_empty()),
    });
    let agent = v1::Agent {
        r#ref: Some(tx.make_ref("agents", &agent_id, 1)),
        parent_id: Some(request.parent_id.clone()),
        thread_id: format!("thread-{agent_id}"),
        title: request.role_key.clone(),
        role_key: request.role_key.clone(),
        state: Some(state as i32),
        overlay: None,
        pin_ref: None,
        stage_ref: Some(stages),
        child_count: 0,
        wave_id: request.wave_id.clone(),
        execution_environment_id: source.exec_env.clone(),
    };
    let result = agent.r#ref.clone();
    let child_target = agent_target(tx.env, &agent_id, &agent.thread_id);
    tx.internal().agent_ordinal += 1;
    let ordinal = tx.internal_ref().agent_ordinal;
    let (checkout, checkout_from) = assigned.stored();
    tx.internal().agents.insert(
        agent_id.clone(),
        AgentMeta {
            mission_id: mission_id.clone(),
            turn_id: format!("turn-{agent_id}-1"),
            policy_id: choice.policy_id(),
            route_ordinal: chosen.map(|chosen| chosen.ordinal).unwrap_or_default(),
            ordinal,
            turn_settled: true,
            owned_files: request.owned_files.clone(),
            spawn_route,
            checkout,
            checkout_from,
            ..Default::default()
        },
    );
    assigned.request(tx);
    tx.put(agent);
    if let Some(w) = &request.wave_id {
        crate::mission::waves::on_member_spawned(tx, w, &agent_id)?;
    }
    let round = review_binding.as_ref().map_or(1, |binding| binding.round);
    if let Some(binding) = review_binding {
        bind_review_slot(tx, &agent_id, binding)?;
    }
    // Read again: the wave this child filled may have fired and brought its parent back.
    if let Some(mut parent) = tx.get::<v1::Agent>(&request.parent_id).cloned() {
        parent.child_count += 1;
        bump(&mut parent.r#ref);
        tx.put(parent);
    }
    match start {
        FirstRoute::Pin(chosen) => {
            install_pin(
                tx,
                &agent_id,
                chosen.route.clone(),
                &chosen.account_key,
                RouteEventKind::Pinned,
                None,
                "launch",
            )?;
            deliver_task(tx, &agent_id, &child_target, round, task)?;
            if crate::mission::delivery::start_queued_work(tx, &agent_id)? {
                set_agent_state(tx, &agent_id, AgentState::Running)?;
            }
        }
        FirstRoute::AsksOwner(chosen, approval_id, tuple) => {
            park_on_model_card(
                tx,
                &agent_id,
                &source,
                &choice,
                chosen,
                &approval_id,
                &tuple,
            )?;
            deliver_task(tx, &agent_id, &child_target, round, task)?;
        }
        FirstRoute::Waits => deliver_task(tx, &agent_id, &child_target, round, task)?,
    }
    refresh_mission(tx, &mission_id);
    Ok((Accepted::intent(1, result), mission_id))
}

/// What the spawn's route decision lets the child do first.
enum FirstRoute<'a> {
    Pin(&'a ChosenRoute),
    AsksOwner(&'a ChosenRoute, String, ApprovalTuple),
    /// No account is free: the child keeps its `spawn_route`.
    Waits,
}

/// An ended or stopping parent would never hear from its child.
fn refuse_ended_parent(tx: &Tx, parent: &v1::Agent, parent_id: &str) -> Result<(), Rejection> {
    let stopping = tx
        .internal_ref()
        .agents
        .get(parent_id)
        .is_some_and(|meta| meta.explicit_stop);
    let why = match agent_state(parent) {
        Some(AgentState::Failed) => {
            "the parent agent has failed. Send it a message or restart it before it starts other agents."
        }
        Some(AgentState::Stopped) => {
            "the parent agent is stopped. Resume it before it starts other agents."
        }
        _ if stopping => "the parent agent is being stopped, so it cannot start other agents.",
        _ => return Ok(()),
    };
    Err(issue(IssueCode::GateBlocked).with_reason(why))
}

fn assign_checkout(
    tx: &Tx,
    request: &v1::SpawnRequest,
    mission_id: &str,
) -> Result<Assignment, Rejection> {
    // The `lane_id` of a spec review names a plan.
    let has_lane = request.action != Some(v1::SpawnAction::RequestSpecReview as i32);
    checkout_policy::assign(
        tx,
        &NewAgent {
            mission_id,
            parent_id: Some(&request.parent_id),
            role_key: &request.role_key,
            lane_id: Some(request.lane_id.as_str()).filter(|id| has_lane && !id.is_empty()),
            worktree_path: Some(request.worktree_path.as_str()).filter(|path| !path.is_empty()),
        },
    )
}

#[cfg(test)]
mod checkout_tests;
