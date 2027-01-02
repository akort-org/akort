use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, SendDeliveryMode};
use prost::Message;

use super::attachments::resolve_attachments;
use super::auto_pin::{SendRoute, ensure_send_route, has_spawn_route, missing_reason, no_route};
use super::checkout;
use super::citations::{
    UNREADABLE_ATTACHMENT_REASON, decode_queued_attachments, encode_queued_attachments,
    format_turn_payload, from_queued_citations, next_ordinal, put_owner_item, to_queued_citations,
    validate_send_request_in_tx,
};
use super::completion::Cause;
use super::queueing::{
    claim_item, put_item, read_queued, read_sealed_text, reopen_for_message, send_meta,
};
use super::start_gate::{Start, StartWait, fenced, start_waits, waits_for_wave};
use super::{
    AgentOutboxPayload, ENVELOPE_DRAFT, ENVELOPE_DRAFT_META, ENVELOPE_DRAFT_PREVIEW,
    ENVELOPE_FRESH_CONTEXT, ENVELOPE_PROMOTED_ITEM, MAX_QUEUE_PREVIEW, OUTBOX_KIND_SEND,
    OUTBOX_KIND_STEER, close_unsettled_sends, encode_intent, expect_revision, meta,
    mission_of_agent, refresh_mission, repin_after_stop, require_current_turn, revision,
    send_intent_key, set_agent_state, steer_intent_key, target, thread_agent, truncate_utf8,
    unsettled_send_or_restart, with_envelope,
};
use super::{owner_words, person_work};
use crate::clock::ts;
use crate::error::{Rejection, invalid, issue, not_found, revision_conflict};
use crate::scheduler::{self, credential};
use crate::state::{QueuedSendMeta, agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx};

mod waiter;

/// Refuses a Send aimed at an owner epoch or agent revision that has passed; 0 is no fence.
fn check_send_fences(
    tx: &Tx,
    request: &v1::SendRequest,
    agent: &v1::Agent,
) -> Result<(), Rejection> {
    let given_epoch = target(&request.meta)?.owner_epoch;
    if given_epoch != 0 {
        let current = mission_of_agent(tx.state(), &ref_id(&agent.r#ref))
            .and_then(|mission_id| tx.internal_ref().missions.get(&mission_id))
            .map(|meta| meta.owner_epoch)
            .ok_or_else(|| {
                issue(IssueCode::OwnershipUncertain).with_reason(NO_OWNER_RECORD_REASON)
            })?;
        if given_epoch != current {
            return Err(revision_conflict(current));
        }
    }
    if meta(&request.meta)?.expected_revision != 0 {
        expect_revision(&request.meta, revision(&agent.r#ref))?;
    }
    Ok(())
}

const NO_OWNER_RECORD_REASON: &str =
    "The thread's mission has no owner record, so the message's owner epoch cannot be checked.";

fn is_blocked(tx: &Tx, agent: &v1::Agent, agent_id: &str) -> Result<bool, Rejection> {
    if credential::held_account(tx, agent_id).is_some() {
        return Ok(true);
    }
    let barrier = waits_for_wave(tx, agent_id);
    let busy = match agent_state(agent) {
        // Running alone proves nothing: a resumed agent is Running with its turn already closed.
        Some(AgentState::Running) => barrier || turn_open(tx, agent_id),
        Some(AgentState::NeedsYou | AgentState::Queued) => true,
        Some(AgentState::Waiting) => barrier,
        _ => false,
    };
    Ok(busy || has_waiting_items(tx, agent_id) || unsettled_send_or_restart(tx, agent_id)?)
}

/// The agent's current turn has not ended, whatever its state label says.
fn turn_open(tx: &Tx, agent_id: &str) -> bool {
    let agents = &tx.internal_ref().agents;
    agents
        .get(agent_id)
        .is_none_or(|meta| meta.active_attempt.is_some() || !meta.turn_settled)
}

fn encode_meta(
    tx: &Tx,
    req_meta: Option<&v1::CommandMeta>,
    res: &Option<v1::Ref>,
) -> (String, String, Vec<u8>, Vec<u8>) {
    let device = (!tx.device.is_empty())
        .then(|| tx.device.to_owned())
        .or_else(|| req_meta.map(|m| m.device_id.clone()))
        .unwrap_or_default();
    let target_bytes = req_meta
        .and_then(|m| m.target.as_ref())
        .map(Message::encode_to_vec)
        .unwrap_or_default();
    let result_bytes = res.as_ref().map(Message::encode_to_vec).unwrap_or_default();
    (tx.actor.to_owned(), device, target_bytes, result_bytes)
}

pub(crate) fn apply_fresh_context_in_tx(
    tx: &mut Tx,
    agent: &v1::Agent,
    cmd_id: &str,
) -> Result<v1::Ref, Rejection> {
    let agent_id = ref_id(&agent.r#ref);
    let ordinal = next_ordinal(tx, &agent.thread_id)?;
    let item_id = tx.next_id("transcript");
    let turn_id = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .map(|m| m.turn_id.clone())
        .unwrap_or_default();
    let marker_id = format!("{}{cmd_id}", akort_chat_ux::CONTEXT_CLEARED_MARKER_PREFIX);
    let marker_ref = tx.make_ref("transcript", &item_id, 1);
    tx.put(v1::TranscriptItem {
        r#ref: Some(marker_ref.clone()),
        thread_id: agent.thread_id.clone(),
        turn_id,
        wave_id: agent.wave_id.clone().unwrap_or_default(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id,
            label: akort_chat_ux::CONTEXT_CLEARED_MARKER_LABEL.to_owned(),
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    });
    let watermark = i64::try_from(ordinal).unwrap_or(i64::MAX);
    crate::handoff::write_fresh_watermark_for_agent(tx, &agent_id, watermark)?;
    let meta = tx.internal().agents.entry(agent_id).or_default();
    meta.pending_fresh_context = true;
    meta.fresh_context_watermark = Some(ordinal);
    Ok(marker_ref)
}

#[doc(hidden)]
pub fn clear_context(tx: &mut Tx, request: &v1::ClearContextRequest) -> Decision {
    akort_chat_ux::validate_clear_context_request(request).map_err(|_| invalid())?;
    let (agent, _) = thread_agent(tx, target(&request.meta)?)?;
    let agent_id = ref_id(&agent.r#ref);
    let active = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .is_some_and(|m| m.active_attempt.is_some());
    if agent_state(&agent) == Some(AgentState::Running)
        || active
        || unsettled_send_or_restart(tx, &agent_id)?
    {
        return Err(issue(IssueCode::GateBlocked));
    }
    let cmd_id = tx
        .request_id
        .map(str::to_owned)
        .unwrap_or_else(|| tx.next_id("clear"));
    Ok(Accepted::completed(
        1,
        Some(apply_fresh_context_in_tx(tx, &agent, &cmd_id)?),
    ))
}

#[doc(hidden)]
pub fn send(tx: &mut Tx, request: &v1::SendRequest) -> Decision {
    let accepted = send_in_tx(tx, request)?;
    let (agent, stored_target) = thread_agent(tx, target(&request.meta)?)?;
    let mission_id = mission_of_agent(tx.state(), &ref_id(&agent.r#ref));
    if let Some(mission_id) = mission_id.filter(|m| !m.is_empty()) {
        if owner_words::from_owner(tx) {
            let message = request.message_ref.as_ref().ok_or_else(invalid)?;
            let text = read_sealed_text(tx, message, &stored_target)?;
            owner_words::record(tx, &mission_id, Some(&message.id), &text)?;
            owner_words::record_comments(tx, &mission_id, &message.id, &request.citations)?;
        }
        person_work::stamp(tx, &mission_id)?;
    }
    Ok(accepted)
}

fn send_in_tx(tx: &mut Tx, request: &v1::SendRequest) -> Decision {
    let mode = validate_send_request_in_tx(request)?;
    let message = request.message_ref.clone().ok_or_else(invalid)?;
    let (agent, stored_target) = thread_agent(tx, target(&request.meta)?)?;
    check_send_fences(tx, request, &agent)?;
    let agent_id = ref_id(&agent.r#ref);
    if has_spawn_route(tx, &agent_id) {
        return waiter::send(tx, &agent, &stored_target, request, message, mode);
    }
    let attachments = resolve_attachments(tx, &request.attachment_refs)?;
    // A queued message is written before anything asks for a route: having none is a reason to wait, not to refuse it.
    // Auto queues only where it could not start at once anyway; to an idle agent it needs a route, like a plain Send.
    let queues = match mode {
        Some(SendDeliveryMode::Queue) => true,
        Some(SendDeliveryMode::Auto) => is_blocked(tx, &agent, &agent_id)?,
        // Nothing but a message starts a failed agent's queue again, so the queue must not refuse that message.
        None => agent_state(&agent) == Some(AgentState::Failed) && has_waiting_items(tx, &agent_id),
        _ => false,
    };
    if queues {
        let accepted =
            enqueue_queued_send(tx, &agent, &stored_target, request, message, attachments)?;
        return promote_into(tx, &agent_id, accepted);
    }
    // A Steer joins a turn that already runs; every other mode may start one, so it needs a route first.
    if mode != Some(SendDeliveryMode::Steer) {
        match route_unless_held(tx, &agent_id)? {
            SendRoute::Pinned | SendRoute::Pending => {}
            SendRoute::Installed => scheduler::on_route_landed(tx, &agent_id)?,
            SendRoute::Missing(reason) => return Err(no_route(&reason)),
        }
    }
    let agent = tx.get::<v1::Agent>(&agent_id).cloned().unwrap_or(agent);
    match mode {
        // The route that just landed may have started something else.
        Some(SendDeliveryMode::Auto) if is_blocked(tx, &agent, &agent_id)? => {
            let accepted =
                enqueue_queued_send(tx, &agent, &stored_target, request, message, attachments)?;
            promote_into(tx, &agent_id, accepted)
        }
        None | Some(SendDeliveryMode::Auto | SendDeliveryMode::Queue) => {
            if is_blocked(tx, &agent, &agent_id)? {
                let held = credential::held_account(tx, &agent_id);
                return Err(held.map_or_else(
                    || issue(IssueCode::GateBlocked),
                    |account| credential::nobody_admits(tx, account),
                ));
            }
            let text = read_sealed_text(tx, &message, &stored_target)?;
            dispatch_send_body(
                tx,
                &agent,
                request,
                Some(message),
                text,
                attachments,
                SendOrigin::Owner,
            )
        }
        Some(SendDeliveryMode::Steer) => {
            if request.fresh_context {
                return Err(invalid());
            }
            let is_running =
                agent_state(&agent) == Some(AgentState::Running) && turn_open(tx, &agent_id);
            if let Some(expected) = &request.expected_turn_id {
                require_current_turn(tx, &agent, expected)?;
                if !is_running {
                    return Err(issue(IssueCode::StaleTurn));
                }
            }
            let turn = tx
                .internal_ref()
                .agents
                .get(&agent_id)
                .map(|m| m.turn_id.clone())
                .unwrap_or_default();
            if !is_running || turn.is_empty() {
                return Err(issue(IssueCode::GateBlocked));
            }
            let text = read_sealed_text(tx, &message, &stored_target)?;
            enqueue_steer(
                tx,
                &agent,
                request,
                message,
                text,
                attachments,
                turn,
                v1::SteerMethod::SendNow,
            )
        }
        Some(SendDeliveryMode::Restart) => {
            dispatch_restart_send(tx, &agent, &stored_target, request, message, attachments)
        }
    }
}

/// [`ensure_send_route`], except that a credential hold decides its agent's route itself.
fn route_unless_held(tx: &mut Tx, agent_id: &str) -> Result<SendRoute, Rejection> {
    match credential::held_account(tx, agent_id) {
        Some(_) => Ok(SendRoute::Pending),
        None => ensure_send_route(tx, agent_id),
    }
}

/// Routes the agent for the owner, starts what may start, then refreshes `accepted`: the item just queued may have
/// moved. One that waits for a route says so on the receipt and in the thread.
fn promote_into(tx: &mut Tx, agent_id: &str, mut accepted: Accepted) -> Decision {
    match route_unless_held(tx, agent_id)? {
        SendRoute::Installed => scheduler::on_route_landed(tx, agent_id)?,
        SendRoute::Pinned | SendRoute::Pending | SendRoute::Missing(_) => {
            super::waves::wake_if_idle(tx, agent_id)?;
        }
    }
    if let Some(wait @ StartWait::NoRoute { .. }) = start_waits(tx, agent_id, Start::NextTurn)?
        && let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned()
        && !waiting_items(tx, &agent.thread_id).is_empty()
    {
        if waiting_items(tx, &agent.thread_id).len() == 1 {
            let marker_id = tx.next_id("marker");
            let turn_id = current_turn(tx, agent_id);
            let label = format!("Not delivered yet: {}", wait.reason());
            put_marker(tx, &agent, turn_id, marker_id, label)?;
        }
        accepted.issue = Some(wait.refusal().into_issue());
    }
    Ok(with_current_item(tx, accepted))
}

/// `accepted` with the queue item it names as that item is now: starting work may have claimed it.
fn with_current_item(tx: &Tx, mut accepted: Accepted) -> Accepted {
    if let Some(item_id) = accepted.result.as_ref().map(|r| r.id.clone())
        && let Some(updated) = tx.get::<v1::QueueItem>(&item_id)
    {
        accepted.revision = revision(&updated.r#ref);
        accepted.result = updated.r#ref.clone();
    }
    accepted
}

/// Finds a route for an agent that is about to get plan work, as a message to it would; the text says why there is none.
#[doc(hidden)]
pub fn route_for_work(tx: &mut Tx, agent_id: &str) -> Result<Option<String>, Rejection> {
    if has_spawn_route(tx, agent_id) {
        return Ok(None);
    }
    match route_unless_held(tx, agent_id)? {
        SendRoute::Pinned | SendRoute::Pending => Ok(None),
        SendRoute::Installed => scheduler::on_route_landed(tx, agent_id).map(|()| None),
        SendRoute::Missing(reason) => Ok(Some(reason)),
    }
}

fn enqueue_queued_send(
    tx: &mut Tx,
    agent: &v1::Agent,
    stored_target: &v1::Target,
    request: &v1::SendRequest,
    message: v1::Ref,
    attachments: Vec<v1::Attachment>,
) -> Decision {
    let full_text = read_sealed_text(tx, &message, stored_target)?;
    let send_meta = QueuedSendMeta {
        citations: to_queued_citations(&request.citations),
        fresh_context: request.fresh_context,
        attachments: encode_queued_attachments(&attachments),
    };
    let result = put_item(tx, agent, message, &full_text, send_meta)?;
    let agent_id = ref_id(&agent.r#ref);
    super::title::reserve_auto_title_in_tx(tx, &agent_id, result.as_ref(), &full_text);
    Ok(Accepted::completed(1, result))
}

/// Whose text a dispatched turn runs; only an `Owner` Send's client receipt follows the turn.
enum SendOrigin {
    Owner,
    Promoted(String),
    /// The goal of the CreateMission in this tx, which has already settled the title.
    Goal,
}

/// Runs a new mission's goal as its root agent's first owner turn. An error refuses the whole create.
pub(super) fn dispatch_goal(
    tx: &mut Tx,
    agent_id: &str,
    request: &v1::CreateMissionRequest,
    goal: &str,
) -> Result<(), Rejection> {
    if let Some(route) = &request.initial_route {
        scheduler::pin_initial_route(tx, agent_id, route)
            .map_err(|rejection| explain_blocked(tx, agent_id, rejection))?;
    } else if let SendRoute::Missing(reason) = ensure_send_route(tx, agent_id)? {
        return Err(no_route(&reason));
    }
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let send = v1::SendRequest {
        meta: request.meta.clone(),
        ..Default::default()
    };
    dispatch_send_body(
        tx,
        &agent,
        &send,
        None,
        goal.to_owned(),
        Vec::new(),
        SendOrigin::Goal,
    )
    .map(drop)
}

/// A route that admits no account is refused with the Owner-facing reason.
fn explain_blocked(tx: &Tx, agent_id: &str, rejection: Rejection) -> Rejection {
    match rejection.code() {
        Some(IssueCode::GateBlocked) => match missing_reason(tx, agent_id) {
            Ok(reason) => rejection.with_reason(reason),
            Err(unreadable) => unreadable,
        },
        _ => rejection,
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_send_body(
    tx: &mut Tx,
    agent: &v1::Agent,
    request: &v1::SendRequest,
    message: Option<v1::Ref>,
    full_text: String,
    attachments: Vec<v1::Attachment>,
    origin: SendOrigin,
) -> Decision {
    let agent_id = ref_id(&agent.r#ref);
    reopen_for_message(tx, &agent_id)?;
    let owner_id = |tx: &mut Tx| {
        tx.request_id
            .map(str::to_owned)
            .unwrap_or_else(|| tx.next_id("send"))
    };
    let cmd_id = match &origin {
        SendOrigin::Owner => owner_id(tx),
        SendOrigin::Promoted(_) => format!("promote-{}", tx.next_id("send")),
        SendOrigin::Goal => format!("create-{}", owner_id(tx)),
    };
    if request.fresh_context {
        apply_fresh_context_in_tx(tx, agent, &cmd_id)?;
    }
    let turn_id = format!("turn-{agent_id}-{}", next_ordinal(tx, &agent.thread_id)?);
    let payload_text = format_turn_payload(&full_text, &request.citations);
    let encoded_attachments = encode_queued_attachments(&attachments);
    let result = put_owner_item(
        tx,
        agent,
        turn_id.clone(),
        String::new(),
        &full_text,
        message,
        attachments,
        request.citations.clone(),
    )?;
    if matches!(origin, SendOrigin::Owner) {
        super::title::reserve_auto_title_in_tx(tx, &agent_id, result.as_ref(), &full_text);
    }
    let promoted_item_id = match origin {
        SendOrigin::Promoted(item_id) => Some(item_id),
        SendOrigin::Owner | SendOrigin::Goal => None,
    };
    let turn_gen = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .map(|m| m.turn_generation + 1)
        .unwrap_or(1);
    let (actor, device_id, target_bytes, result_ref_bytes) =
        encode_meta(tx, request.meta.as_ref(), &result);
    let intent_key = send_intent_key(&agent_id, &actor, &device_id, &cmd_id);
    let payload = AgentOutboxPayload::Send {
        agent_id: agent_id.clone(),
        thread_id: agent.thread_id.clone(),
        turn_id,
        turn_generation: turn_gen,
        payload_text,
        attachments: encoded_attachments,
        command_id: cmd_id.clone(),
        actor: actor.clone(),
        device_id: device_id.clone(),
        target_bytes,
        result_ref_bytes,
        revision: turn_gen,
    };
    let mut bytes = encode_intent(tx, &agent_id, &payload)?;
    if request.fresh_context {
        bytes = with_envelope(&bytes, ENVELOPE_FRESH_CONTEXT, &true)?;
    }
    if let Some(item_id) = &promoted_item_id {
        bytes = with_envelope(&bytes, ENVELOPE_PROMOTED_ITEM, item_id)?;
    }
    // Claimed before its own Send is staged, or that Send would be the open one the gate refuses.
    if let Some(item_id) = promoted_item_id {
        claim_item(tx, &agent_id, &item_id, intent_key.clone(), Start::NextTurn)?;
    }
    tx.enqueue(intent_key, OUTBOX_KIND_SEND, ("agents", &agent_id), bytes);
    Ok(Accepted::intent(turn_gen, result))
}

fn dispatch_restart_send(
    tx: &mut Tx,
    agent: &v1::Agent,
    stored_target: &v1::Target,
    request: &v1::SendRequest,
    message: v1::Ref,
    attachments: Vec<v1::Attachment>,
) -> Decision {
    let agent_id = ref_id(&agent.r#ref);
    if let Some(expected) = &request.expected_turn_id {
        require_current_turn(tx, agent, expected)?;
    }
    let full_text = read_sealed_text(tx, &message, stored_target)?;
    let (turn, has_attempt) = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .map(|m| (m.turn_id.clone(), m.active_attempt.is_some()))
        .unwrap_or_default();
    let state = agent_state(agent);
    let active = has_attempt
        || state == Some(AgentState::NeedsYou)
        || state == Some(AgentState::Running) && turn_open(tx, &agent_id);
    if active && !turn.is_empty() {
        return enqueue_steer(
            tx,
            agent,
            request,
            message,
            full_text,
            attachments,
            turn,
            v1::SteerMethod::SafeRestart,
        );
    }
    close_unsettled_sends(tx, &agent_id, "restart")?;
    if state == Some(AgentState::Stopped) {
        repin_after_stop(tx, &agent_id)
            .map_err(|rejection| explain_blocked(tx, &agent_id, rejection))?;
        if let Some(m) = tx.internal().agents.get_mut(&agent_id) {
            m.explicit_stop = false;
            m.recovery_paused = false;
        }
        set_agent_state(tx, &agent_id, AgentState::Waiting)?;
        if let Some(mid) = mission_of_agent(tx.state(), &agent_id) {
            refresh_mission(tx, &mid);
        }
    }
    let fresh = tx
        .get::<v1::Agent>(&agent_id)
        .cloned()
        .unwrap_or_else(|| agent.clone());
    dispatch_send_body(
        tx,
        &fresh,
        request,
        Some(message),
        full_text,
        attachments,
        SendOrigin::Owner,
    )
}

#[allow(clippy::too_many_arguments)]
fn enqueue_steer(
    tx: &mut Tx,
    agent: &v1::Agent,
    request: &v1::SendRequest,
    message: v1::Ref,
    full_text: String,
    attachments: Vec<v1::Attachment>,
    current_turn: String,
    method: v1::SteerMethod,
) -> Decision {
    let agent_id = ref_id(&agent.r#ref);
    let cmd_id = tx
        .request_id
        .map(str::to_owned)
        .unwrap_or_else(|| tx.next_id("steer"));
    // Only a SafeRestart may clear context, and only once `begin_safe_restart_in_tx` owns the next turn.
    if request.fresh_context && method != v1::SteerMethod::SafeRestart {
        return Err(invalid());
    }
    let turn_gen = tx
        .internal()
        .agents
        .entry(agent_id.clone())
        .or_default()
        .turn_generation;
    let payload_text = format_turn_payload(&full_text, &request.citations);
    let encoded_attachments = encode_queued_attachments(&attachments);
    let draft_meta = QueuedSendMeta {
        citations: to_queued_citations(&request.citations),
        fresh_context: request.fresh_context,
        attachments: encoded_attachments.clone(),
    };
    let draft_preview = truncate_utf8(&full_text, MAX_QUEUE_PREVIEW).to_owned();
    let result = put_owner_item(
        tx,
        agent,
        current_turn.clone(),
        agent.wave_id.clone().unwrap_or_default(),
        &full_text,
        Some(message.clone()),
        attachments,
        request.citations.clone(),
    )?;
    super::title::reserve_auto_title_in_tx(tx, &agent_id, result.as_ref(), &full_text);
    let (actor, device_id, target_bytes, result_ref_bytes) =
        encode_meta(tx, request.meta.as_ref(), &result);
    let payload = AgentOutboxPayload::Steer {
        agent_id: agent_id.clone(),
        thread_id: agent.thread_id.clone(),
        turn_id: current_turn,
        turn_generation: turn_gen,
        method: method as i32,
        payload_text,
        attachments: encoded_attachments,
        promoted_item_id: None,
        command_id: cmd_id.clone(),
        actor: actor.clone(),
        device_id: device_id.clone(),
        target_bytes,
        result_ref_bytes,
        revision: turn_gen,
    };
    let mut bytes = encode_intent(tx, &agent_id, &payload)?;
    bytes = with_envelope(&bytes, ENVELOPE_DRAFT, &message.encode_to_vec())?;
    bytes = with_envelope(&bytes, ENVELOPE_DRAFT_META, &draft_meta)?;
    bytes = with_envelope(&bytes, ENVELOPE_DRAFT_PREVIEW, &draft_preview)?;
    if request.fresh_context {
        bytes = with_envelope(&bytes, ENVELOPE_FRESH_CONTEXT, &true)?;
    }
    if method == v1::SteerMethod::SafeRestart {
        checkout::ask_again(tx, &agent_id, Cause::Message);
    }
    tx.enqueue(
        steer_intent_key(&agent_id, &actor, &device_id, &cmd_id),
        OUTBOX_KIND_STEER,
        ("agents", &agent_id),
        bytes,
    );
    Ok(Accepted::intent(turn_gen, result))
}

fn hold_queued_item(tx: &mut Tx, mut item: v1::QueueItem) {
    let item_id = ref_id(&item.r#ref);
    let next_rev = revision(&item.r#ref) + 1;
    item.r#ref = Some(tx.make_ref("queue", &item_id, next_rev));
    item.held = true;
    item.claim_id = None;
    tx.put(item);
}

fn hold_unreadable_queued_item(tx: &mut Tx, agent: &v1::Agent, item: v1::QueueItem, label: String) {
    hold_queued_item(tx, item);
    let marker_id = tx.next_id("marker");
    let turn_id = current_turn(tx, &ref_id(&agent.r#ref));
    mark_queue_held(tx, agent, turn_id, marker_id, label);
}

/// The hold itself already shows in the queue, so a marker that cannot be written must not undo it.
fn mark_queue_held(
    tx: &mut Tx,
    agent: &v1::Agent,
    turn_id: String,
    marker_id: String,
    label: String,
) {
    if let Err(rejection) = put_marker(tx, agent, turn_id, marker_id, label) {
        let thread_id = &agent.thread_id;
        tracing::warn!(%thread_id, ?rejection, "queued Send held without its marker");
    }
}

pub(crate) fn current_turn(tx: &Tx, agent_id: &str) -> String {
    tx.internal_ref()
        .agents
        .get(agent_id)
        .map(|m| m.turn_id.clone())
        .unwrap_or_default()
}

/// Why a Send never ran, in the words the Owner sees.
pub(super) fn undelivered_reason<'a>(failure: &'a v1::Issue, shown: Option<&'a str>) -> &'a str {
    let provider_reason = failure
        .provider
        .as_ref()
        .map(|provider| provider.reason_code.as_str())
        .filter(|reason| !reason.is_empty());
    match shown.or(provider_reason) {
        Some(reason) => truncate_utf8(reason, MAX_UNDELIVERED_REASON),
        None if failure.code == Some(IssueCode::StaleTurn as i32) => STALE_SEND_REASON,
        None => "the daemon gave no reason.",
    }
}

/// Tells the Owner, in the thread, that a Send they saw accepted never ran; `shown` replaces a reason in a provider's words.
pub(super) fn mark_undelivered(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: &str,
    intent_key: &str,
    failure: &v1::Issue,
    shown: Option<&str>,
) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let reason = undelivered_reason(failure, shown);
    put_marker(
        tx,
        &agent,
        turn_id.to_owned(),
        format!("undelivered:{intent_key}"),
        format!("Not delivered: {reason}"),
    )
}

/// Tells the Owner, in the thread, that a runtime which may still run holds the thread's messages back.
pub fn mark_held(tx: &mut Tx, agent_id: &str, reason: &str) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let marker_id = tx.next_id("marker");
    let turn_id = current_turn(tx, agent_id);
    let reason = truncate_utf8(reason, MAX_UNDELIVERED_REASON);
    put_marker(
        tx,
        &agent,
        turn_id,
        marker_id,
        format!(
            "Not delivered yet: {reason}. The agent may still be running. Stop it, resume it, then send again."
        ),
    )
}

/// Tells the Owner, in the thread, why a route they decided has not started and what starts it.
pub(super) fn mark_route_held(tx: &mut Tx, agent_id: &str, reason: &str) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let marker_id = tx.next_id("marker");
    let turn_id = current_turn(tx, agent_id);
    let label = format!("Route not started yet: {reason}");
    put_marker(tx, &agent, turn_id, marker_id, label)
}

/// Tells the Owner, in the thread, that a message's turn ended before the agent wrote anything.
pub fn mark_unanswered(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: &str,
    reason: &str,
) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let marker_id = tx.next_id("marker");
    let reason = truncate_utf8(reason, MAX_UNDELIVERED_REASON);
    put_marker(
        tx,
        &agent,
        turn_id.to_owned(),
        marker_id,
        format!("Not answered: {reason}"),
    )
}

const MAX_UNDELIVERED_REASON: usize = 512;
const STALE_SEND_REASON: &str =
    "The thread moved on to another turn or account before this message started. Send it again.";

/// Writes one marker row into the agent's thread.
pub(crate) fn put_marker(
    tx: &mut Tx,
    agent: &v1::Agent,
    turn_id: String,
    marker_id: String,
    label: String,
) -> Result<(), Rejection> {
    let ordinal = next_ordinal(tx, &agent.thread_id)?;
    let transcript_id = tx.next_id("transcript");
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &transcript_id, 1)),
        thread_id: agent.thread_id.clone(),
        turn_id,
        wave_id: agent.wave_id.clone().unwrap_or_default(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id,
            label,
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    });
    Ok(())
}

fn promote_one_queued_item(
    tx: &mut Tx,
    agent: &v1::Agent,
    item: v1::QueueItem,
) -> Result<bool, Rejection> {
    let item_id = ref_id(&item.r#ref);
    let qmeta = send_meta(tx, &item_id)?;
    let full_text = match read_queued(tx, agent, &item_id) {
        Ok(text) => text,
        Err(rejection) => {
            tracing::warn!(%item_id, ?rejection, "queued Send held: its body cannot be read");
            let label = format!("queue_promote_failed:unreadable_body:{item_id}");
            hold_unreadable_queued_item(tx, agent, item, label);
            return Ok(false);
        }
    };
    let Ok(attachments) = decode_queued_attachments(&item_id, &qmeta.attachments) else {
        let label = format!("Not delivered: {UNREADABLE_ATTACHMENT_REASON}");
        hold_unreadable_queued_item(tx, agent, item, label);
        return Ok(false);
    };
    let synthetic = v1::SendRequest {
        meta: None,
        message_ref: item.message_ref.clone(),
        citations: from_queued_citations(&qmeta.citations),
        delivery_mode: None,
        fresh_context: qmeta.fresh_context,
        expected_turn_id: None,
        attachment_refs: Vec::new(),
    };
    dispatch_send_body(
        tx,
        agent,
        &synthetic,
        item.message_ref,
        full_text,
        attachments,
        SendOrigin::Promoted(item_id),
    )?;
    Ok(true)
}

/// Unheld and unclaimed. A held item waits for a person and never delays a wake, another message or completion.
fn is_waiting(item: &v1::QueueItem) -> bool {
    item.claim_id.is_none() && !item.held
}

/// Whether the agent has a queued message that will still start by itself.
pub(crate) fn has_waiting_items(tx: &Tx, agent_id: &str) -> bool {
    tx.get::<v1::Agent>(agent_id).is_some_and(|agent| {
        let mut items = tx.rows::<v1::QueueItem>().values();
        items.any(|item| item.thread_id == agent.thread_id && is_waiting(item))
    })
}

/// The thread's unclaimed, unheld queue items in order.
fn waiting_items(tx: &Tx, thread_id: &str) -> Vec<v1::QueueItem> {
    let mut items: Vec<v1::QueueItem> = tx
        .rows::<v1::QueueItem>()
        .values()
        .filter(|item| item.thread_id == thread_id && is_waiting(item))
        .cloned()
        .collect();
    items.sort_by(|a, b| a.order_key.cmp(&b.order_key));
    items
}

/// Holds the messages of an agent that lost its route, until the owner releases them. Not for one that is queued with
/// no route from the start: that waits unheld, and only its own Send and account events look at it.
pub(super) fn hold_unroutable(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let items = waiting_items(tx, &agent.thread_id);
    // The scheduler routes a Queued agent, and a child that waits for its spawn's route, itself.
    if items.is_empty()
        || agent_state(&agent) == Some(AgentState::Queued)
        || has_spawn_route(tx, agent_id)
    {
        return Ok(());
    }
    let Some(wait @ StartWait::NoRoute { .. }) = start_waits(tx, agent_id, Start::NextTurn)? else {
        return Ok(());
    };
    tracing::warn!(%agent_id, ?wait, "queued Sends held: the agent has no route");
    for item in items {
        hold_queued_item(tx, item);
    }
    let marker_id = tx.next_id("marker");
    let turn_id = current_turn(tx, agent_id);
    let label = format!("Not delivered: {}", wait.reason());
    mark_queue_held(tx, &agent, turn_id, marker_id, label);
    Ok(())
}

/// Dispatches the first item whose body reads; the ones before it are held.
fn promote_first(
    tx: &mut Tx,
    agent: &v1::Agent,
    items: Vec<v1::QueueItem>,
) -> Result<bool, Rejection> {
    for item in items {
        if promote_one_queued_item(tx, agent, item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The agents with a message that could start: queued, unheld and unclaimed.
pub(crate) fn agents_with_waiting_items(tx: &Tx) -> std::collections::BTreeSet<String> {
    let items = tx.rows::<v1::QueueItem>().values();
    let agents = &tx.state().tables.agents;
    items
        .filter(|item| is_waiting(item))
        .filter_map(|item| agents.on_thread(&item.thread_id).map(str::to_owned))
        .collect()
}

/// Starts the agent's oldest queued message if the start gate lets it; `false` when nothing started. An error is
/// internal and fails the caller's transaction; everything else is a reason to wait.
pub(crate) fn start_queued_work(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    if fenced(tx, agent_id) {
        return Ok(false);
    }
    // Before the queue is read: a child without a task has no item, and still gets its account.
    if has_spawn_route(tx, agent_id) {
        return waiter::start(tx, agent_id).map(|outcome| outcome == waiter::Outcome::Started);
    }
    start_from_queue(tx, agent_id)
}

fn start_from_queue(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(false);
    };
    let candidates = waiting_items(tx, &agent.thread_id);
    if candidates.is_empty() {
        return Ok(false);
    }
    if let Some(wait) = start_waits(tx, agent_id, Start::NextTurn)? {
        tracing::debug!(%agent_id, ?wait, "queued work waits");
        return Ok(false);
    }
    match ensure_send_route(tx, agent_id)? {
        // A resumed agent's re-pin is pending; its Send waits for that pin in the outbox.
        SendRoute::Pinned | SendRoute::Installed | SendRoute::Pending => {}
        SendRoute::Missing(reason) => {
            tracing::error!(%agent_id, %reason, "the start gate admitted an agent without a route");
            return Err(issue(IssueCode::Unsupported));
        }
    }
    promote_first(tx, &agent, candidates)
}

#[cfg(test)]
mod tests;
