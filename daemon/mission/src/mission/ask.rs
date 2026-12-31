//! Parent questions, escalation and end-of-agent request hooks.

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::control::{Caller, caller};
use super::{bump, mission_of_agent, refresh_mission, set_agent_state};
use crate::authz::{canonical_agent_mission, is_same_or_descendant};
use crate::clock::ts;
use crate::error::{Rejection, conflict_with, issue, not_found};
use crate::state::{DaemonState, agent_state};
use crate::storage::{Accepted, Decision, Tx};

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

/// Moves open requests addressed to an ended agent to its next live ancestor or the Owner. No effect yet; lane N6 fills it.
pub fn reroute_from(_tx: &mut Tx, _agent_id: &str) -> Result<(), Rejection> {
    Ok(())
}

/// Closes the open requests of an ended agent. No effect yet; lane N6 fills it.
pub fn withdraw_requests(_tx: &mut Tx, _agent_id: &str) -> Result<(), Rejection> {
    Ok(())
}
