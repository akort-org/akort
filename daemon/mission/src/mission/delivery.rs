use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, SendDeliveryMode};
use prost::Message;

use super::citations::{
    decode_queued_attachments, encode_queued_attachments, format_turn_payload,
    from_queued_citations, next_ordinal, put_owner_item, read_queued_item_body,
    to_queued_citations, validate_send_request_in_tx,
};
use super::{
    AgentOutboxPayload, ENVELOPE_DRAFT, ENVELOPE_DRAFT_META, ENVELOPE_DRAFT_PREVIEW,
    ENVELOPE_FRESH_CONTEXT, ENVELOPE_PROMOTED_ITEM, MAX_QUEUE_PREVIEW, OUTBOX_KIND_SEND,
    OUTBOX_KIND_STEER, close_unsettled_sends, encode_intent, mission_of_agent, pause_phase,
    refresh_mission, repin_after_stop, require_current_turn, revision, send_intent_key,
    set_agent_state, steer_intent_key, target, thread_agent, truncate_utf8, try_pin_migrated_route,
    unsettled_send_or_restart, with_envelope,
};
use crate::clock::ts;
use crate::error::{Rejection, invalid, issue};
use crate::state::{QueuedSendMeta, agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx};

fn read_sealed_text(tx: &Tx, msg: &v1::Ref, tgt: &v1::Target) -> Result<String, Rejection> {
    let bytes = crate::staging::read_sealed(tx, msg, v1::StagePurpose::MessageBody, tgt)?;
    String::from_utf8(bytes).map_err(|_| invalid())
}

fn is_blocked(tx: &Tx, agent: &v1::Agent, agent_id: &str) -> Result<bool, Rejection> {
    let barrier = tx
        .rows::<v1::Wave>()
        .values()
        .any(|w| w.parent_id == agent_id && w.wake_receipt.is_none());
    let busy = match agent_state(agent) {
        Some(AgentState::Running | AgentState::NeedsYou | AgentState::Queued) => true,
        Some(AgentState::Waiting) => barrier,
        _ => false,
    };
    let backlog = tx
        .rows::<v1::QueueItem>()
        .values()
        .any(|i| i.thread_id == agent.thread_id && i.claim_id.is_none());
    Ok(busy || backlog || unsettled_send_or_restart(tx, agent_id)?)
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
    let marker_id = format!("{}{cmd_id}", akort_proto::CONTEXT_CLEARED_MARKER_PREFIX);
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
            label: akort_proto::CONTEXT_CLEARED_MARKER_LABEL.to_owned(),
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
    akort_proto::validate_clear_context_request(request).map_err(|_| invalid())?;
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
pub fn send_with_attachments(
    tx: &mut Tx,
    request: &v1::SendRequest,
    attachments: Vec<v1::Attachment>,
) -> Decision {
    let mode = validate_send_request_in_tx(request)?;
    let message = request.message_ref.clone().ok_or_else(invalid)?;
    let (agent, stored_target) = thread_agent(tx, target(&request.meta)?)?;
    let agent_id = ref_id(&agent.r#ref);
    match mode {
        None => {
            if is_blocked(tx, &agent, &agent_id)? {
                return Err(issue(IssueCode::GateBlocked));
            }
            let text = read_sealed_text(tx, &message, &stored_target)?;
            dispatch_send_body(
                tx,
                &agent,
                request,
                Some(message),
                text,
                attachments,
                None,
                true,
            )
        }
        Some(SendDeliveryMode::Auto) => {
            if is_blocked(tx, &agent, &agent_id)? {
                enqueue_queued_send(tx, &agent, &stored_target, request, message, attachments)
            } else {
                let text = read_sealed_text(tx, &message, &stored_target)?;
                dispatch_send_body(
                    tx,
                    &agent,
                    request,
                    Some(message),
                    text,
                    attachments,
                    None,
                    true,
                )
            }
        }
        Some(SendDeliveryMode::Queue) => {
            let mut accepted =
                enqueue_queued_send(tx, &agent, &stored_target, request, message, attachments)?;
            if promote_next_queued_send(tx, &agent_id, true)?
                && let Some(ref_id_str) = accepted.result.as_ref().map(|r| r.id.clone())
                && let Some(updated) = tx.get::<v1::QueueItem>(&ref_id_str)
            {
                accepted.revision = revision(&updated.r#ref);
                accepted.result = updated.r#ref.clone();
            }
            Ok(accepted)
        }
        Some(SendDeliveryMode::Steer) => {
            if request.fresh_context {
                return Err(invalid());
            }
            let is_running = agent_state(&agent) == Some(AgentState::Running);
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

fn enqueue_queued_send(
    tx: &mut Tx,
    agent: &v1::Agent,
    stored_target: &v1::Target,
    request: &v1::SendRequest,
    message: v1::Ref,
    attachments: Vec<v1::Attachment>,
) -> Decision {
    let full_text = read_sealed_text(tx, &message, stored_target)?;
    let text_preview = truncate_utf8(&full_text, MAX_QUEUE_PREVIEW).to_owned();
    let agent_id = ref_id(&agent.r#ref);
    let id = tx.next_id("queue");
    let item = v1::QueueItem {
        r#ref: Some(tx.make_ref("queue", &id, 1)),
        thread_id: agent.thread_id.clone(),
        order_key: format!("q{:012}", tx.internal_ref().sequence),
        message_ref: Some(message),
        origin_device: tx.device.to_owned(),
        held: false,
        claim_id: None,
        text_preview,
    };
    let result = item.r#ref.clone();
    tx.internal().queued_send_meta.insert(
        id,
        QueuedSendMeta {
            citations: to_queued_citations(&request.citations),
            fresh_context: request.fresh_context,
            attachments: encode_queued_attachments(&attachments),
            legacy_parked: false,
        },
    );
    tx.put(item);
    super::title::reserve_auto_title_in_tx(tx, &agent_id, result.as_ref(), &full_text);
    Ok(Accepted::completed(1, result))
}

#[allow(clippy::too_many_arguments)]
fn dispatch_send_body(
    tx: &mut Tx,
    agent: &v1::Agent,
    request: &v1::SendRequest,
    message: Option<v1::Ref>,
    full_text: String,
    attachments: Vec<v1::Attachment>,
    promoted_item_id: Option<String>,
    reserve_title: bool,
) -> Decision {
    let agent_id = ref_id(&agent.r#ref);
    if agent.pin_ref.is_none()
        && let Some(mig) =
            crate::harness::session_store::read_migrated_thread_meta(tx.sql(), &agent_id)
    {
        try_pin_migrated_route(
            tx,
            &agent_id,
            mig.source_provider.as_deref(),
            mig.source_model.as_deref(),
        );
    }
    crate::scheduler::launches::debit(tx, &agent_id);
    let cmd_id = if promoted_item_id.is_some() {
        format!("promote-{}", tx.next_id("send"))
    } else {
        tx.request_id
            .map(str::to_owned)
            .unwrap_or_else(|| tx.next_id("send"))
    };
    if request.fresh_context {
        apply_fresh_context_in_tx(tx, agent, &cmd_id)?;
    }
    let turn_id = format!("turn-{agent_id}-{}", next_ordinal(tx, &agent.thread_id)?);
    let payload_text = format_turn_payload(&full_text, &attachments, &request.citations);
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
    if reserve_title {
        super::title::reserve_auto_title_in_tx(tx, &agent_id, result.as_ref(), &full_text);
    }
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
    tx.enqueue(
        intent_key.clone(),
        OUTBOX_KIND_SEND,
        ("agents", &agent_id),
        bytes,
    );
    if let Some(item_id) = promoted_item_id
        && let Some(mut item) = tx.get::<v1::QueueItem>(&item_id).cloned()
    {
        let next_rev = revision(&item.r#ref) + 1;
        item.r#ref = Some(tx.make_ref("queue", &item_id, next_rev));
        item.claim_id = Some(intent_key);
        tx.put(item);
    }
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
    let active = matches!(state, Some(AgentState::Running | AgentState::NeedsYou)) || has_attempt;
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
        repin_after_stop(tx, &agent_id)?;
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
        None,
        true,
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
    // SafeRestart defers context clear until `begin_safe_restart_in_tx` owns the next turn.
    if request.fresh_context && method != v1::SteerMethod::SafeRestart {
        apply_fresh_context_in_tx(tx, agent, &cmd_id)?;
    }
    let turn_gen = tx
        .internal()
        .agents
        .entry(agent_id.clone())
        .or_default()
        .turn_generation;
    let payload_text = format_turn_payload(&full_text, &attachments, &request.citations);
    let draft_meta = QueuedSendMeta {
        citations: to_queued_citations(&request.citations),
        fresh_context: request.fresh_context,
        attachments: encode_queued_attachments(&attachments),
        legacy_parked: false,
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
    tx.enqueue(
        steer_intent_key(&agent_id, &actor, &device_id, &cmd_id),
        OUTBOX_KIND_STEER,
        ("agents", &agent_id),
        bytes,
    );
    Ok(Accepted::intent(turn_gen, result))
}

fn hold_unreadable_queued_item(
    tx: &mut Tx,
    agent: &v1::Agent,
    mut item: v1::QueueItem,
) -> Result<(), Rejection> {
    let item_id = ref_id(&item.r#ref);
    let next_rev = revision(&item.r#ref) + 1;
    item.r#ref = Some(tx.make_ref("queue", &item_id, next_rev));
    item.held = true;
    item.claim_id = None;
    tx.put(item);
    let agent_id = ref_id(&agent.r#ref);
    let turn_id = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .map(|m| m.turn_id.clone())
        .unwrap_or_default();
    let ordinal = next_ordinal(tx, &agent.thread_id)?;
    let transcript_id = tx.next_id("transcript");
    let marker_id = tx.next_id("marker");
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &transcript_id, 1)),
        thread_id: agent.thread_id.clone(),
        turn_id,
        wave_id: agent.wave_id.clone().unwrap_or_default(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id,
            label: format!("queue_promote_failed:unreadable_body:{item_id}"),
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    });
    Ok(())
}

pub(crate) fn promote_one_queued_item(
    tx: &mut Tx,
    agent: &v1::Agent,
    item: v1::QueueItem,
    strict_body: bool,
) -> Result<bool, Rejection> {
    let item_id = ref_id(&item.r#ref);
    let qmeta = tx
        .internal_ref()
        .queued_send_meta
        .get(&item_id)
        .cloned()
        .unwrap_or_default();
    let full_text = match read_queued_item_body(tx, agent, &item, strict_body) {
        Ok(text) => text,
        Err(_) => {
            hold_unreadable_queued_item(tx, agent, item)?;
            return Ok(false);
        }
    };
    let synthetic = v1::SendRequest {
        meta: None,
        message_ref: item.message_ref.clone(),
        citations: from_queued_citations(&qmeta.citations),
        delivery_mode: None,
        fresh_context: qmeta.fresh_context,
        expected_turn_id: None,
    };
    let attachments = decode_queued_attachments(&qmeta.attachments);
    dispatch_send_body(
        tx,
        agent,
        &synthetic,
        item.message_ref,
        full_text,
        attachments,
        Some(item_id),
        false,
    )?;
    Ok(true)
}

pub(crate) fn promote_next_queued_send(
    tx: &mut Tx,
    agent_id: &str,
    require_waiting: bool,
) -> Result<bool, Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(false);
    };
    let Some(meta) = tx.internal_ref().agents.get(agent_id).cloned() else {
        return Ok(false);
    };
    let state = agent_state(&agent);
    let terminal = matches!(
        state,
        Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
    );
    let idle_mismatch =
        require_waiting && (state != Some(AgentState::Waiting) || meta.active_attempt.is_some());
    let paused = mission_of_agent(tx.state(), agent_id)
        .and_then(|mid| tx.get::<v1::Mission>(&mid))
        .is_some_and(|m| pause_phase(m) != v1::PausePhase::Live);
    let barrier = tx
        .rows::<v1::Wave>()
        .values()
        .any(|w| w.parent_id == agent_id && w.wake_receipt.is_none());
    if idle_mismatch
        || !meta.turn_settled
        || meta.explicit_stop
        || terminal
        || paused
        || barrier
        || unsettled_send_or_restart(tx, agent_id)?
    {
        return Ok(false);
    }
    // Only auto-dispatch items enqueued via Send(Auto|Queue) so legacy QueueRequest tests stay unchanged.
    let mut candidates: Vec<v1::QueueItem> = tx
        .rows::<v1::QueueItem>()
        .values()
        .filter(|i| {
            i.thread_id == agent.thread_id
                && i.claim_id.is_none()
                && !i.held
                && tx
                    .internal_ref()
                    .queued_send_meta
                    .contains_key(&ref_id(&i.r#ref))
        })
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(false);
    }
    candidates.sort_by(|a, b| a.order_key.cmp(&b.order_key));
    for item in candidates {
        let strict = tx
            .internal_ref()
            .queued_send_meta
            .get(&ref_id(&item.r#ref))
            .is_none_or(|meta| !meta.legacy_parked);
        if promote_one_queued_item(tx, &agent, item, strict)? {
            return Ok(true);
        }
    }
    Ok(false)
}
