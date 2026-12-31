use akort_daemon_authz::mcp::catalog::SLICE_CAP_MAX_FILES;
use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, RouteEventKind, RouteExecutionMode};

use super::accounts::route_accounts;
use super::dispatch_governance::{emit_model_approval_request, evaluate_dispatch_governance};
use super::pending_route::{parked_dispatch_pending, store_pending_route};
use super::pin::install_pin;
use super::policy::{policy_id, policy_routes, resolve_policy, validate_route};
use super::provider_report::outage_threshold_secs;
use super::review_family::{cross_family_ok, cross_family_wait, review_author};
use super::review_slot::{bind_review_slot, resolve_review, reuse_reviewer};
use super::spawn_task::{agent_target, deliver_task, spawn_task};
use crate::authz::CanonicalRole;
use crate::capacity::InFlight;
use crate::error::{invalid, issue, not_found};
use crate::harness::ROLE_CONFIG_META_PREFIX;
use crate::mission::{bump, mission_of_agent, pause_phase, refresh_mission, target};
use crate::routing::governance::{self, ChainEntry, DispatchKind, GovernanceDecision};
use crate::spawn_admission::{
    admit_route_ref, advertised_pools_for_spawn, reject_reason_rejection,
};
use crate::state::{AgentMeta, DaemonState};
use crate::storage::{Accepted, Decision, Tx, read_meta};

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
    let mut parent = tx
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
    if let Some((binding, Some(reviewer_id))) = review.clone() {
        let warm_cross_family = tx
            .get::<v1::Pin>(&reviewer_id)
            .and_then(|pin| pin.route.as_ref())
            .is_none_or(|route| cross_family_ok(tx.state(), author.as_deref(), route).is_ok());
        if warm_cross_family {
            return reuse_reviewer(tx, &reviewer_id, binding, task)
                .map(|accepted| (accepted, mission_id));
        }
    }
    let active_in_mission = mission_active_agent_count(tx.state(), &mission_id);
    if active_in_mission >= MAX_ACTIVE_AGENTS_PER_MISSION {
        return Err(issue(IssueCode::GateBlocked).with_count(active_in_mission));
    }
    let review_binding = review.map(|(binding, _)| binding);
    let mut family_blocked: Option<crate::error::Rejection> = None;
    let mut cross_family = |state: &DaemonState, route: &v1::RouteTarget| {
        cross_family_ok(state, author.as_deref(), route)
            .map_err(|rejection| family_blocked.get_or_insert(rejection).clone())
            .is_ok()
    };
    let policy = resolve_policy(tx.state(), &mission_id, &request.role_key, &pool_hint);
    let exec_env = tx.env.to_owned();
    let in_flight = InFlight::read(tx, "")?;
    let mut chosen: Option<(u64, bool, v1::RouteTarget, String)> = None;
    if let Some(policy) = &policy {
        let active = tx
            .internal_ref()
            .policy_active_ordinal
            .get(&policy_id(policy))
            .copied()
            .unwrap_or(0);
        let mut earlier_unavailable = false;
        for candidate in policy_routes(tx.state(), policy) {
            if candidate.ordinal < active || validate_route(&candidate.route, &exec_env).is_err() {
                continue;
            }
            let triggered = candidate.trigger.on_macro_quota
                || outage_threshold_secs(policy, &candidate.trigger).is_some();
            let switch_allowed = candidate.ordinal == 0 || candidate.ordinal == active || triggered;
            // F533: a configured trigger alone is not a failover; an earlier entry must have had no account.
            let failover_eligible = candidate.ordinal > 0
                && (candidate.ordinal == active || (triggered && earlier_unavailable));
            if !switch_allowed {
                continue;
            }
            if !cross_family(tx.state(), &candidate.route) {
                earlier_unavailable = true;
                continue;
            }
            let ranked = route_accounts(tx, &in_flight, &candidate.route, None, None)?;
            earlier_unavailable |= ranked.is_empty();
            if let Some(account) = ranked.first() {
                chosen = Some((
                    candidate.ordinal,
                    failover_eligible,
                    candidate.route.clone(),
                    account.clone(),
                ));
                break;
            }
        }
    } else if !pool_hint.is_empty() {
        let pool = tx
            .get::<v1::Pool>(&pool_hint)
            .cloned()
            .ok_or_else(not_found)?;
        let model_key = tx
            .rows::<v1::Model>()
            .values()
            .find(|m| m.harness_key == pool.harness_key)
            .map(|m| m.model_key.clone())
            .unwrap_or_default();
        let route = v1::RouteTarget {
            environment_id: exec_env.clone(),
            harness_key: pool.harness_key.clone(),
            model_key,
            pool_key: pool_hint.clone(),
            effort_key: None,
            execution_mode: Some(RouteExecutionMode::LocalExecution as i32),
        };
        if cross_family(tx.state(), &route)
            && let Some(account) = route_accounts(tx, &in_flight, &route, None, None)?
                .into_iter()
                .next()
        {
            chosen = Some((0, false, route, account));
        }
    } else if let Some(parent_route) = tx
        .get::<v1::Pin>(&request.parent_id)
        .and_then(|pin| pin.route.clone())
    {
        validate_route(&parent_route, &exec_env)?;
        if cross_family(tx.state(), &parent_route)
            && let Some(account) = route_accounts(tx, &in_flight, &parent_route, None, None)?
                .into_iter()
                .next()
        {
            chosen = Some((0, false, parent_route, account));
        }
    } else {
        return Err(invalid());
    }
    if chosen.is_none()
        && let Some(rejection) =
            family_blocked.or_else(|| cross_family_wait(tx.state(), author.as_deref()))
    {
        return Err(rejection);
    }

    let agent_id = tx.next_id("agent");
    let primary_model = policy
        .as_ref()
        .and_then(|policy| policy.primary.as_ref())
        .map(|route| route.model_key.as_str());
    let dispatch_kind = if policy.is_some() {
        DispatchKind::FreshLaunch
    } else if !pool_hint.is_empty() {
        DispatchKind::CallerPool
    } else {
        DispatchKind::InheritedParent
    };
    let mut needs_owner: Option<(String, governance::ApprovalTuple)> = None;
    if let Some((ordinal, failover_eligible, route, account)) = &chosen {
        let chain_entry = if *ordinal == 0 {
            ChainEntry::Standard
        } else {
            ChainEntry::FallbackOnly {
                failover_eligible: *failover_eligible,
            }
        };
        match evaluate_dispatch_governance(
            tx,
            dispatch_kind,
            &mission_id,
            &agent_id,
            &request.role_key,
            route,
            account,
            chain_entry,
            primary_model,
            false,
        )? {
            GovernanceDecision::Admit { .. } => {}
            GovernanceDecision::Reject(reason) => return Err(reject_reason_rejection(reason)),
            GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            } => {
                needs_owner = Some((approval_id, tuple));
            }
        }
    }
    let state = if needs_owner.is_some() {
        AgentState::NeedsYou
    } else if chosen.is_some() {
        AgentState::Running
    } else {
        AgentState::Queued
    };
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
        execution_environment_id: exec_env,
    };
    let result = agent.r#ref.clone();
    let child_target = agent_target(tx.env, &agent_id, &agent.thread_id);
    tx.internal().agent_ordinal += 1;
    let ordinal = tx.internal_ref().agent_ordinal;
    tx.internal().agents.insert(
        agent_id.clone(),
        AgentMeta {
            mission_id: mission_id.clone(),
            turn_id: format!("turn-{agent_id}-1"),
            policy_id: policy.as_ref().map(policy_id),
            route_ordinal: chosen.as_ref().map(|c| c.0).unwrap_or_default(),
            ordinal,
            turn_settled: chosen.is_none() || needs_owner.is_some(),
            owned_files: request.owned_files.clone(),
            ..Default::default()
        },
    );
    tx.put(agent);
    if let Some(w) = &request.wave_id {
        crate::mission::waves::on_member_spawned(tx, w, &agent_id)?;
    }
    let round = review_binding.as_ref().map_or(1, |binding| binding.round);
    if let Some(binding) = review_binding {
        bind_review_slot(tx, &agent_id, binding)?;
    }
    parent.child_count += 1;
    bump(&mut parent.r#ref);
    tx.put(parent);
    if let Some((approval_id, tuple)) = needs_owner {
        if let Some((_, _, route, account)) = &chosen {
            store_pending_route(tx, &agent_id, parked_dispatch_pending(route, account, 0))?;
        }
        emit_model_approval_request(
            tx,
            &agent_id,
            &mission_id,
            &request.role_key,
            &approval_id,
            &tuple,
            primary_model.unwrap_or_default(),
        );
        deliver_task(tx, &agent_id, &child_target, round, task)?;
    } else {
        if let Some((_, _, route, account)) = chosen {
            install_pin(
                tx,
                &agent_id,
                route,
                &account,
                RouteEventKind::Pinned,
                None,
                "launch",
            )?;
        }
        deliver_task(tx, &agent_id, &child_target, round, task)?;
    }
    refresh_mission(tx, &mission_id);
    Ok((Accepted::intent(1, result), mission_id))
}
