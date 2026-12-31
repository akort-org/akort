//! Parent questions, escalation and end-of-agent request hooks.

use akort_daemon_kernel::redact::redact_bearers;
use akort_proto::v1;
use akort_proto::v1::owner_request::Body;
use akort_proto::v1::request_answer::Answer;
use akort_proto::v1::{AgentState, IssueCode};
use rusqlite::params;

use super::completion::rule::parent_of;
use super::control::{Caller, MAX_ANCESTRY_DEPTH, caller, sql_err};
use super::start_gate::ended;
use super::{
    blockers, bump, mission_of_agent, refresh_mission, revision, set_agent_state, truncate_utf8,
    waves,
};
use crate::authz::{CanonicalRole, canonical_agent_mission, is_same_or_descendant};
use crate::clock::ts;
use crate::error::{Rejection, conflict_with, invalid, issue, not_found};
use crate::state::{DaemonState, agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx};

const MAX_QUESTION_BYTES: usize = 8 * 1024;
/// How much of each withdrawn request its agent is reminded of.
const MAX_WITHDRAWN_EXCERPT_BYTES: usize = 1024;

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

fn route_ref(tx: &Tx, addressee: &Addressee) -> v1::Ref {
    match addressee {
        Addressee::Agent(id) => tx.make_ref("agents", id, 1),
        Addressee::Owner => tx.make_ref("environments", tx.env, 1),
    }
}

/// Who answers for `below`: its nearest ancestor that is not stopped, stopping or failed, else the Owner.
fn next_addressee(state: &DaemonState, below: &str) -> Addressee {
    let mut cursor = parent_of(state, below);
    for _ in 0..MAX_ANCESTRY_DEPTH {
        let Some(id) = cursor else {
            return Addressee::Owner;
        };
        if can_answer(state, &id) {
            return Addressee::Agent(id);
        }
        cursor = parent_of(state, &id);
    }
    tracing::error!(agent_id = %below, "the agent tree has a cycle; the Owner is asked instead");
    Addressee::Owner
}

/// A `Done` agent can: the question brings it back.
fn can_answer(state: &DaemonState, agent_id: &str) -> bool {
    let (Some(agent), Some(meta)) = (
        state.get::<v1::Agent>(agent_id),
        state.internal.agents.get(agent_id),
    ) else {
        return false;
    };
    let gone = matches!(
        agent_state(agent),
        Some(AgentState::Stopped | AgentState::Failed)
    );
    !gone && !meta.explicit_stop
}

/// The revision rises with every new addressee, so each one is told once.
fn notice_key(request: &v1::OwnerRequest) -> String {
    let id = ref_id(&request.r#ref);
    format!("request:{id}:{}", revision(&request.r#ref))
}

fn reminder_key(request: &v1::OwnerRequest) -> String {
    let id = ref_id(&request.r#ref);
    format!("request_reminder:{id}:{}", revision(&request.r#ref))
}

/// The exact call with which `addressee` answers.
fn answer_call(state: &DaemonState, addressee: &str, request_id: &str) -> String {
    let role = state
        .get::<v1::Agent>(addressee)
        .and_then(|agent| CanonicalRole::parse(&agent.role_key));
    let tool = match role {
        Some(CanonicalRole::Root) => "akort.escalate",
        _ => "akort.ask_parent",
    };
    format!(r#"{tool}(action="answer", request_id="{request_id}", text="<your answer>")"#)
}

/// What the request asks, in the words its owner card uses.
fn asked(request: &v1::OwnerRequest) -> &str {
    match &request.body {
        Some(Body::Escalation(body)) => &body.question,
        Some(Body::Decision(body)) => &body.question,
        Some(Body::Grant(body)) => &body.reason,
        Some(Body::Approval(body)) => &body.summary,
        Some(Body::FailedCi(body)) => &body.check_name,
        Some(Body::BrowserOrigin(body)) => &body.target_origin,
        Some(Body::ActionPrompt(body)) => &body.title,
        Some(Body::ModelApproval(_)) | None => "",
    }
}

/// Wakes the agent the request is addressed to; the Owner sees the card instead.
fn tell_addressee(tx: &mut Tx, request: &v1::OwnerRequest) -> Result<(), Rejection> {
    let Addressee::Agent(addressee) = addressee_of(request) else {
        return Ok(());
    };
    let id = ref_id(&request.r#ref);
    let source = &request.source_id;
    let title = request.source_agent_title.as_deref().unwrap_or(source);
    let context = match &request.body {
        Some(Body::Escalation(body)) => body.context_ref.as_ref(),
        _ => None,
    };
    let context = context
        .map(|context| format!("\n\nContext: {} {}", context.kind, context.id))
        .unwrap_or_default();
    let text = format!(
        "{title} (agent {source}) asks you in request {id} and waits for your answer:\n\n{}{context}\n\nAnswer with {}.",
        asked(request),
        answer_call(tx.state(), &addressee, &id),
    );
    waves::enqueue_system_wake(tx, &addressee, &notice_key(request), text, None)
}

/// Takes back what the addressee was not told yet; a notice some Send already carries stays with it.
pub(super) fn retract_notices(tx: &mut Tx, request: &v1::OwnerRequest) {
    let Addressee::Agent(addressee) = addressee_of(request) else {
        return;
    };
    for key in [notice_key(request), reminder_key(request)] {
        let agents = &tx.internal_ref().agents;
        let waiting = agents.get(&addressee).is_some_and(|meta| {
            let mut wakes = meta.system_inbox.iter();
            wakes.any(|wake| wake.key == key && wake.claimed_by.is_none())
        });
        if waiting {
            waves::withdraw_system_wake(tx, &addressee, &key);
        }
    }
}

/// Addresses an open request to `next` and wakes it. The caller refreshes the mission.
fn route_to(
    tx: &mut Tx,
    mut request: v1::OwnerRequest,
    next: &Addressee,
) -> Result<Option<v1::Ref>, Rejection> {
    retract_notices(tx, &request);
    request.route_ref = Some(route_ref(tx, next));
    bump(&mut request.r#ref);
    tx.put(request.clone());
    let source = tx.get::<v1::Agent>(&request.source_id);
    if matches!(next, Addressee::Owner) && source.and_then(agent_state) == Some(AgentState::Waiting)
    {
        set_agent_state(tx, &request.source_id, AgentState::NeedsYou)?;
    }
    tell_addressee(tx, &request)?;
    Ok(request.r#ref)
}

/// `AskParent`: an `OwnerRequest` addressed to the caller's nearest live ancestor; never consumes a wave wake.
pub fn ask_parent(tx: &mut Tx, request: &v1::AskParentRequest) -> Decision {
    let agent_id = tx.actor.to_owned();
    let agent = tx
        .get::<v1::Agent>(&agent_id)
        .cloned()
        .ok_or_else(|| issue(IssueCode::PermissionDenied))?;
    if request.question.trim().is_empty() || request.question.len() > MAX_QUESTION_BYTES {
        return Err(invalid().with_reason("Ask a question of 1 byte to 8 KiB."));
    }
    let open_ask = tx.rows::<v1::OwnerRequest>().values().find(|open| {
        open.source_id == agent_id
            && open.resolution.is_none()
            && matches!(open.body, Some(Body::Escalation(_)))
    });
    if let Some(open) = open_ask {
        return Err(conflict_with(
            IssueCode::RevisionConflict,
            open.r#ref.clone().unwrap_or_default(),
        ));
    }
    let addressee = next_addressee(tx.state(), &agent_id);
    let mission_id = mission_of_agent(tx.state(), &agent_id);
    let id = tx.next_id("request");
    let owner_request = v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", &id, 1)),
        source_id: agent_id.clone(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        route_ref: Some(route_ref(tx, &addressee)),
        blocking: true,
        created_at: Some(ts(tx.now)),
        body: Some(Body::Escalation(v1::EscalationBody {
            from_agent_id: agent_id.clone(),
            question: redact_bearers(&request.question).into_owned(),
            context_ref: request.context_ref.clone(),
        })),
        resolution: None,
        source_mission_id: mission_id.clone(),
        source_mission_title: None,
        source_agent_title: Some(agent.title.clone()),
        source_agent_role: Some(agent.role_key.clone()),
    };
    tx.put(owner_request.clone());
    let waiting = match addressee {
        Addressee::Agent(_) => AgentState::Waiting,
        Addressee::Owner => AgentState::NeedsYou,
    };
    set_agent_state(tx, &agent_id, waiting)?;
    tell_addressee(tx, &owner_request)?;
    if let Some(mission_id) = mission_id {
        refresh_mission(tx, &mission_id);
    }
    Ok(Accepted::completed(1, owner_request.r#ref))
}

/// `Escalate`: re-targets an open request to the next live ancestor above its addressee, or to the Owner.
pub fn escalate(tx: &mut Tx, request: &v1::EscalateRequest) -> Decision {
    let owner_request = tx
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
    let Addressee::Agent(addressed) = current else {
        return Err(issue(IssueCode::GateBlocked));
    };
    let result = raise(tx, owner_request, &addressed)?;
    Ok(Accepted::completed(revision(&result), result))
}

/// Moves a request that `addressed` does not answer one step up.
fn raise(
    tx: &mut Tx,
    request: v1::OwnerRequest,
    addressed: &str,
) -> Result<Option<v1::Ref>, Rejection> {
    let next = next_addressee(tx.state(), addressed);
    let mission_id = mission_of_agent(tx.state(), &request.source_id);
    let moved = route_to(tx, request, &next)?;
    if let Some(mission_id) = mission_id {
        refresh_mission(tx, &mission_id);
    }
    Ok(moved)
}

fn open_requests_to(tx: &Tx, agent_id: &str) -> Vec<v1::OwnerRequest> {
    let requests = tx.rows::<v1::OwnerRequest>().values();
    requests
        .filter(|request| {
            request.resolution.is_none()
                && matches!(addressee_of(request), Addressee::Agent(id) if id == agent_id)
        })
        .cloned()
        .collect()
}

/// Moves open requests addressed to a failed or stopped agent to its next live ancestor or the Owner, and wakes that one.
/// The caller refreshes the mission.
pub fn reroute_from(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    if can_answer(tx.state(), agent_id) {
        return Ok(());
    }
    for request in open_requests_to(tx, agent_id) {
        let source = &request.source_id;
        let asker = tx.get::<v1::Agent>(source);
        let meta = tx.internal_ref().agents.get(source);
        // An asker that is itself ending withdraws its own requests.
        if asker
            .zip(meta)
            .is_some_and(|(agent, meta)| ended(agent, meta))
        {
            continue;
        }
        let next = next_addressee(tx.state(), agent_id);
        route_to(tx, request, &next)?;
    }
    Ok(())
}

/// Closes the open requests of an ending agent, except model cards, whose decision outlives a stop. Nothing wakes or
/// reopens it: a stopped or failed one finds what was withdrawn in its inbox when it is brought back.
pub fn withdraw_requests(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let requests = tx.rows::<v1::OwnerRequest>().values();
    let open: Vec<v1::OwnerRequest> = requests
        .filter(|request| {
            request.source_id == agent_id
                && request.resolution.is_none()
                && !matches!(request.body, Some(Body::ModelApproval(_)))
        })
        .cloned()
        .collect();
    let mut told = Vec::new();
    for mut request in open {
        if !blockers::answered_in_turn(&request) {
            let excerpt = truncate_utf8(asked(&request), MAX_WITHDRAWN_EXCERPT_BYTES);
            told.push((ref_id(&request.r#ref), redact_bearers(excerpt).into_owned()));
        }
        let answer = match &request.body {
            Some(Body::Approval(_) | Body::BrowserOrigin(_)) => {
                Answer::Approval(v1::ApprovalDecision::Deny as i32)
            }
            _ => Answer::CustomRef(v1::Ref {
                kind: "withdrawn".to_owned(),
                id: "asker_ended".to_owned(),
                ..Default::default()
            }),
        };
        let answer = v1::RequestAnswer {
            answer: Some(answer),
        };
        blockers::resolve(tx, &mut request, answer);
    }
    let Some((first, _)) = told.first() else {
        return Ok(());
    };
    // A notice would reopen a finished agent, and an open request keeps an agent from finishing.
    if tx.get::<v1::Agent>(agent_id).and_then(agent_state) == Some(AgentState::Done) {
        tracing::warn!(%agent_id, requests = told.len(), "a finished agent still had open requests; withdrawn untold");
        return Ok(());
    }
    let key = format!("requests_withdrawn:{first}");
    let mut text = String::from(
        "These requests of yours were withdrawn unanswered when you were stopped or failed. Ask again if you still need an answer.",
    );
    for (id, excerpt) in &told {
        text.push_str(&format!("\n- {id}: {excerpt}"));
    }
    waves::push_system_notice(tx, agent_id, &key, text, None).map(drop)
}

/// After a turn of `agent_id`: a question it was told of and left unanswered brings one reminder, then goes a step up.
pub fn remind_unanswered(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    if !can_answer(tx.state(), agent_id) {
        return Ok(());
    }
    for request in open_requests_to(tx, agent_id) {
        let keys = [notice_key(&request), reminder_key(&request)];
        // The turn that just ended never saw what still waits here.
        if keys.iter().any(|key| waves::inbox_holds(tx, agent_id, key)) {
            continue;
        }
        let id = ref_id(&request.r#ref);
        if !note_reminder(tx, agent_id, &request)? {
            tracing::info!(%agent_id, request_id = %id, "a question stayed unanswered after its reminder; it goes up");
            raise(tx, request, agent_id)?;
            continue;
        }
        let text = format!(
            "Request {id} from agent {} still waits for your answer:\n\n{}\n\nAnswer with {}. If your next turn ends without an answer, the question goes to the next level.",
            request.source_id,
            asked(&request),
            answer_call(tx.state(), agent_id, &id),
        );
        waves::enqueue_system_wake(tx, agent_id, &keys[1], text, None)?;
    }
    Ok(())
}

/// Records the one reminder an addressee gets per routing; `false` when it already had it.
fn note_reminder(tx: &Tx, agent_id: &str, request: &v1::OwnerRequest) -> Result<bool, Rejection> {
    let stage = format!("request:{}", ref_id(&request.r#ref));
    let routing = format!("route:{}", revision(&request.r#ref));
    let inserted = tx.sql.execute(
        "INSERT INTO stage_nudges (agent_id, stage_id, turn_id, nudge_count)
         VALUES (?1, ?2, ?3, 1) ON CONFLICT (agent_id, stage_id, turn_id) DO NOTHING",
        params![agent_id, stage, routing],
    );
    Ok(inserted.map_err(sql_err)? == 1)
}

#[cfg(test)]
mod tests;
