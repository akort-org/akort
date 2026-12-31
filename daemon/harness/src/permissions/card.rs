//! The owner's card for one ask: an `OwnerRequest` whose `provider_request_ref` holds what a restart must not lose.

use akort_daemon_kernel::redact::redact_bearers;
use akort_proto::v1;
use akort_proto::v1::owner_request::Body;
use akort_proto::v1::request_answer::Answer;
use akort_proto::v1::{AgentState, ApprovalDecision, IssueCode};
use akort_providers::permission::{AskKey, OutstandingAsk, PermissionAsk, ToolEffect, Verdict};
use serde::{Deserialize, Serialize};

use super::preview;
use crate::clock::ts;
use crate::error::{Rejection, issue};
use crate::mission;
use crate::mission::blockers::{Notice, close_request};
use crate::pool::TurnAttempt;
use crate::state::{ActiveAttempt, AttemptKey, DaemonState, ref_id};
use crate::storage::Tx;

const OWNER_DENIED: &str = "the owner did not allow this";
/// `CustomRef.kind` of an answer in the owner's own words.
const OWN_WORDS: &str = "custom_answer";

/// The owner's decision is not repeated here: it is the request's resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CardRef {
    agent_id: String,
    session_gen: i64,
    intent_key: String,
    turn_id: String,
    turn_generation: u64,
    ask: String,
    stream_seq: Option<u64>,
    /// Generations are counted per session, so the memory of an approval needs the session's identity too.
    session: AttemptKey,
    tool: String,
    /// The ask ended before its reply was sent.
    withdrawn: bool,
    /// The provider confirmed that it has the reply.
    delivered: bool,
}

/// How an ask ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Withdrawn,
    Delivered,
}

impl CardRef {
    fn new(ask: &PermissionAsk, session: AttemptKey) -> Self {
        let key = &ask.key;
        Self {
            agent_id: key.agent_id.clone(),
            session_gen: key.session_gen,
            intent_key: key.attempt.intent_key.clone(),
            turn_id: key.attempt.turn_id.clone(),
            turn_generation: key.attempt.turn_generation,
            ask: key.provider_request_ref.clone(),
            stream_seq: ask.stream_seq,
            session,
            tool: redact_bearers(&ask.tool).into_owned(),
            withdrawn: false,
            delivered: false,
        }
    }

    fn key(&self) -> AskKey {
        AskKey {
            agent_id: self.agent_id.clone(),
            session_gen: self.session_gen,
            attempt: TurnAttempt {
                intent_key: self.intent_key.clone(),
                turn_id: self.turn_id.clone(),
                turn_generation: self.turn_generation,
            },
            provider_request_ref: self.ask.clone(),
        }
    }

    /// Nothing more will be sent for this ask.
    pub(super) fn is_over(&self) -> bool {
        self.withdrawn || self.delivered
    }

    fn encode(&self) -> Result<String, Rejection> {
        serde_json::to_string(self).map_err(|error| {
            tracing::error!(code = "permission_card_unencodable", agent_id = %self.agent_id, %error, "a permission card cannot be stored");
            issue(IssueCode::Unsupported)
        })
    }
}

pub(super) fn is_attempt(active: &ActiveAttempt, key: &AskKey) -> bool {
    active.session_gen == key.session_gen
        && active.intent_key == key.attempt.intent_key
        && active.turn_id == key.attempt.turn_id
        && active.turn_generation == key.attempt.turn_generation
}

/// The stored part of a permission card; `None` for every other request.
pub(super) fn read(request: &v1::OwnerRequest) -> Option<CardRef> {
    let Some(Body::Approval(body)) = &request.body else {
        return None;
    };
    let raw = body.provider_request_ref.as_deref();
    let raw = raw.filter(|raw| !raw.is_empty())?;
    serde_json::from_str(raw)
        .inspect_err(|error| {
            tracing::warn!(code = "permission_card_unreadable", request_id = %ref_id(&request.r#ref), %error, "a permission card cannot be read; skipped");
        })
        .ok()
}

fn cards<'a>(
    state: &'a DaemonState,
    agent_id: Option<&'a str>,
) -> impl Iterator<Item = (&'a v1::OwnerRequest, CardRef)> {
    state
        .rows::<v1::OwnerRequest>()
        .values()
        .filter(move |request| agent_id.is_none_or(|agent_id| request.source_id == agent_id))
        .filter_map(|request| Some((request, read(request)?)))
}

pub(super) fn find<'a>(
    state: &'a DaemonState,
    key: &'a AskKey,
) -> Option<(&'a v1::OwnerRequest, CardRef)> {
    cards(state, Some(&key.agent_id)).find(|(_, card)| card.key() == *key)
}

fn ids<'a>(cards: impl Iterator<Item = (&'a v1::OwnerRequest, CardRef)>) -> Vec<(String, AskKey)> {
    cards
        .filter(|(_, card)| !card.is_over())
        .map(|(request, card)| (ref_id(&request.r#ref), card.key()))
        .collect()
}

/// Every card, open or answered, whose reply is still owed.
pub(super) fn undelivered(state: &DaemonState) -> Vec<(String, AskKey)> {
    ids(cards(state, None))
}

pub(super) fn undelivered_of(state: &DaemonState, agent_id: &str) -> Vec<(String, AskKey)> {
    ids(cards(state, Some(agent_id)))
}

/// The cards of the session's current attempt whose reply is still owed.
pub(super) fn outstanding(
    state: &DaemonState,
    agent_id: &str,
    session_gen: i64,
) -> Vec<OutstandingAsk> {
    let meta = state.internal.agents.get(agent_id);
    let active = meta.and_then(|meta| meta.active_attempt.as_ref());
    let Some(active) = active.filter(|active| active.session_gen == session_gen) else {
        return Vec::new();
    };
    cards(state, Some(agent_id))
        .filter(|(_, card)| !card.is_over() && is_attempt(active, &card.key()))
        .map(|(request, card)| OutstandingAsk {
            key: card.key(),
            stream_seq: card.stream_seq,
            decision: decision(request, &card),
        })
        .collect()
}

fn answer_of(request: &v1::OwnerRequest) -> Option<Option<&Answer>> {
    let resolution = request.resolution.as_ref()?;
    let answer = resolution.answer.as_ref();
    Some(answer.and_then(|answer| answer.answer.as_ref()))
}

fn approval(answer: Option<&Answer>) -> Option<ApprovalDecision> {
    match answer {
        Some(Answer::Approval(raw)) => ApprovalDecision::try_from(*raw).ok(),
        _ => None,
    }
}

/// What became of the ask; `None` while the owner has not answered.
pub(super) fn decision(request: &v1::OwnerRequest, card: &CardRef) -> Option<Verdict> {
    if card.withdrawn {
        return Some(Verdict::Withdrawn);
    }
    let answer = answer_of(request)?;
    if let Some(ApprovalDecision::AllowOnce | ApprovalDecision::AllowScope) = approval(answer) {
        return Some(Verdict::Allow);
    }
    let reason = match answer {
        // Words are no approval, but the agent should get them.
        Some(Answer::CustomRef(words)) if words.kind == OWN_WORDS => words.id.clone(),
        _ => OWNER_DENIED.to_owned(),
    };
    Some(Verdict::Deny { reason })
}

/// Whether the owner allowed `tool` for the rest of this session on an earlier card.
pub(super) fn scope_allowed(
    state: &DaemonState,
    key: &AskKey,
    session: &AttemptKey,
    tool: &str,
) -> bool {
    let tool = redact_bearers(tool);
    cards(state, Some(&key.agent_id)).any(|(request, card)| {
        card.session_gen == key.session_gen
            && card.session == *session
            && card.tool == tool
            && approval(answer_of(request).flatten()) == Some(ApprovalDecision::AllowScope)
    })
}

/// Writes the card and parks the agent on it.
pub(super) fn open(
    tx: &mut Tx,
    ask: &PermissionAsk,
    session: AttemptKey,
) -> Result<String, Rejection> {
    let agent_id = &ask.key.agent_id;
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(crate::error::not_found)?;
    let mission_id = mission::mission_of_agent(tx.state(), agent_id);
    let mission_title = mission_id
        .as_deref()
        .and_then(|id| tx.get::<v1::Mission>(id))
        .map(|mission| mission.title.clone());
    let shown = preview::of_input(ask);
    let (kind, command_preview, payload_preview) = match ask.effect {
        ToolEffect::Execute => (v1::ApprovalKind::Command, Some(shown), None),
        _ => (v1::ApprovalKind::Tool, None, Some(shown)),
    };
    let body = v1::ApprovalBody {
        kind: Some(kind as i32),
        summary: format!("Allow {}?", preview::tool_name(&ask.tool)),
        detail_ref: None,
        command_preview,
        payload_preview,
        provider_request_ref: Some(CardRef::new(ask, session).encode()?),
    };
    let id = tx.next_id("permission");
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", &id, 1)),
        source_id: agent_id.clone(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        // Addressed to the environment, so that no agent can answer it.
        route_ref: Some(tx.make_ref("environments", tx.env, 1)),
        blocking: true,
        created_at: Some(ts(tx.now)),
        body: Some(Body::Approval(body)),
        resolution: None,
        source_mission_id: mission_id.clone(),
        source_mission_title: mission_title,
        source_agent_title: Some(agent.title),
        source_agent_role: Some(agent.role_key),
    });
    mission::set_agent_state(tx, agent_id, AgentState::NeedsYou)?;
    if let Some(mission_id) = mission_id {
        mission::refresh_mission(tx, &mission_id);
    }
    Ok(id)
}

/// Records how the ask ended and closes a card the owner has not answered; a card that is over stays as it is.
pub(super) fn end(tx: &mut Tx, request_id: &str, end: End) -> Result<(), Rejection> {
    let Some(mut request) = tx.get::<v1::OwnerRequest>(request_id).cloned() else {
        return Ok(());
    };
    let Some(mut card) = read(&request).filter(|card| !card.is_over()) else {
        return Ok(());
    };
    let unanswered = request.resolution.is_none();
    match end {
        End::Withdrawn => card.withdrawn = true,
        End::Delivered => {
            card.delivered = true;
            if unanswered {
                tracing::warn!(code = "permission_delivered_unanswered", agent_id = %card.agent_id, request_id, "the provider has a reply to an ask the owner never answered; its card closes");
                card.withdrawn = true;
            }
        }
    }
    if let Some(Body::Approval(body)) = &mut request.body {
        body.provider_request_ref = Some(card.encode()?);
    }
    if !unanswered {
        mission::bump(&mut request.r#ref);
        tx.put(request);
        return Ok(());
    }
    let denied = v1::RequestAnswer {
        answer: Some(Answer::Approval(ApprovalDecision::Deny as i32)),
    };
    let notice = Notice {
        key: format!("permission_withdrawn:{request_id}"),
        text: format!("Permission request {request_id} was withdrawn: its call is over."),
    };
    close_request(tx, request, denied, notice).map(drop)
}
