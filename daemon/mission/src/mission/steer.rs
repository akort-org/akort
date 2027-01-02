use akort_proto::v1;
use akort_proto::v1::IssueCode;
use prost::Message;

use super::completion::Cause;
use super::envelope::{
    ENVELOPE_DRAFT, ENVELOPE_DRAFT_META, ENVELOPE_DRAFT_PREVIEW, ENVELOPE_FRESH_CONTEXT,
    encode_intent, with_envelope,
};
use super::intents::{AgentOutboxPayload, steer_intent_key};
use super::queue_edit::require_current_turn;
use super::start_gate::Start;
use super::threads::{
    MAX_INLINE_EXCERPT, MAX_QUEUE_PREVIEW, non_empty, thread_agent, truncate_utf8,
};
use super::{checkout, citations, owner_words, person_work, queueing};
use crate::clock::ts;
use crate::error::{invalid, issue, not_found};
use crate::ledger::{enum_field, mission_of_agent, target};
use crate::outbox::OUTBOX_KIND_STEER;
use crate::state::ref_id;
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub fn steer(tx: &mut Tx, request: &v1::SteerRequest) -> Decision {
    let (agent, stored_target) = thread_agent(tx, target(&request.meta)?)?;
    let agent_id = ref_id(&agent.r#ref);
    let current_turn = require_current_turn(tx, &agent, &request.turn_id)?;
    let method: v1::SteerMethod = enum_field("method", request.method)?;
    let promote_id = non_empty(&request.promote_item_id).map(str::to_owned);
    let (full_text, source_ref, promoted_item_id) = match (request.message_ref.clone(), promote_id)
    {
        (Some(_), Some(_)) | (None, None) => return Err(invalid()),
        (None, Some(item_id)) => {
            let item = tx
                .get::<v1::QueueItem>(&item_id)
                .cloned()
                .filter(|queued| queued.thread_id == agent.thread_id)
                .ok_or_else(not_found)?;
            if item.claim_id.is_some() {
                return Err(issue(IssueCode::StaleTurn));
            }
            let text = queueing::read_queued(tx, &agent, &item_id)?;
            (text, item.message_ref, Some(item_id))
        }
        (Some(msg_ref), None) => {
            let body_bytes = crate::staging::read_sealed(
                tx,
                &msg_ref,
                v1::StagePurpose::MessageBody,
                &stored_target,
            )?;
            let text = String::from_utf8(body_bytes).map_err(|_| invalid())?;
            (text, Some(msg_ref), None)
        }
    };
    let queued_meta = promoted_item_id
        .as_deref()
        .map(|item_id| queueing::send_meta(tx, item_id))
        .transpose()?;
    if queued_meta.as_ref().is_some_and(|meta| meta.fresh_context)
        && method == v1::SteerMethod::SendNow
    {
        return Err(invalid());
    }
    let citations = queued_meta
        .as_ref()
        .map(|meta| citations::from_queued_citations(&meta.citations))
        .unwrap_or_default();
    let attachments = queued_meta
        .as_ref()
        .zip(promoted_item_id.as_deref())
        .map(|(meta, item_id)| citations::decode_queued_attachments(item_id, &meta.attachments))
        .transpose()?
        .unwrap_or_default();
    let fresh_context = queued_meta.as_ref().is_some_and(|meta| meta.fresh_context);
    let command_id = tx
        .request_id
        .map(str::to_owned)
        .unwrap_or_else(|| tx.next_id("steer"));
    // SafeRestart bumps the generation only once the runner proved the old attempt settled.
    let turn_generation = tx
        .internal()
        .agents
        .entry(agent_id.clone())
        .or_default()
        .turn_generation;
    let draft = match &promoted_item_id {
        None => source_ref.clone(),
        Some(_) => None,
    };
    let (text, continuation_ref) = if full_text.len() > MAX_INLINE_EXCERPT {
        (
            truncate_utf8(&full_text, MAX_INLINE_EXCERPT).to_owned(),
            source_ref,
        )
    } else {
        (full_text.clone(), None)
    };
    let ordinal = citations::next_ordinal(tx, &agent.thread_id)?;
    let encoded_attachments = citations::encode_queued_attachments(&attachments);
    let draft_meta = draft.is_some().then(|| crate::state::QueuedSendMeta {
        citations: citations::to_queued_citations(&citations),
        fresh_context,
        attachments: encoded_attachments.clone(),
    });
    let draft_preview = draft
        .is_some()
        .then(|| truncate_utf8(&full_text, MAX_QUEUE_PREVIEW).to_owned());
    let id = tx.next_id("transcript");
    let formatted_payload = citations::format_turn_payload(&full_text, &citations);
    let item = v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &id, 1)),
        thread_id: agent.thread_id.clone(),
        turn_id: current_turn.clone(),
        wave_id: agent.wave_id.clone().unwrap_or_default(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: tx.actor.to_owned(),
            text,
            continuation_ref,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
            author_label: Some("Owner".to_owned()),
        })),
        attachments,
        citations,
    };
    let result = item.r#ref.clone();
    let target_bytes = request
        .meta
        .as_ref()
        .and_then(|m| m.target.as_ref())
        .map(Message::encode_to_vec)
        .unwrap_or_default();
    let result_ref_bytes = result
        .as_ref()
        .map(Message::encode_to_vec)
        .unwrap_or_default();
    let actor = tx.actor.to_owned();
    let device_id = (!tx.device.is_empty())
        .then(|| tx.device.to_owned())
        .or_else(|| request.meta.as_ref().map(|m| m.device_id.clone()))
        .unwrap_or_default();
    let intent_key = steer_intent_key(&agent_id, &actor, &device_id, &command_id);
    let payload = AgentOutboxPayload::Steer {
        agent_id: agent_id.clone(),
        thread_id: agent.thread_id,
        turn_id: current_turn,
        turn_generation,
        method: method as i32,
        payload_text: formatted_payload,
        attachments: encoded_attachments,
        promoted_item_id: promoted_item_id.clone(),
        command_id: command_id.clone(),
        actor,
        device_id,
        target_bytes,
        result_ref_bytes,
        revision: turn_generation,
    };
    let mut payload_bytes = encode_intent(tx, &agent_id, &payload)?;
    if let Some(draft) = &draft {
        payload_bytes = with_envelope(&payload_bytes, ENVELOPE_DRAFT, &draft.encode_to_vec())?;
    }
    if let Some(meta) = &draft_meta {
        payload_bytes = with_envelope(&payload_bytes, ENVELOPE_DRAFT_META, meta)?;
    }
    if let Some(preview) = &draft_preview {
        payload_bytes = with_envelope(&payload_bytes, ENVELOPE_DRAFT_PREVIEW, preview)?;
    }
    if fresh_context {
        payload_bytes = with_envelope(&payload_bytes, ENVELOPE_FRESH_CONTEXT, &true)?;
    }
    // Persist the promoted payload in the durable outbox and claim the queue item until runtime ack.
    tx.enqueue(
        intent_key,
        OUTBOX_KIND_STEER,
        ("agents", &agent_id),
        payload_bytes,
    );
    if let Some(item_id) = promoted_item_id {
        queueing::claim_item(tx, &agent_id, &item_id, command_id, Start::JoinTurn)?;
    }
    if method == v1::SteerMethod::SafeRestart {
        checkout::ask_again(tx, &agent_id, Cause::Message);
    }
    tx.put(item);
    if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id).filter(|m| !m.is_empty()) {
        if let Some(own_message) = &draft {
            owner_words::record(tx, &mission_id, Some(&own_message.id), &full_text)?;
        }
        person_work::stamp(tx, &mission_id)?;
    }
    Ok(Accepted::intent(turn_generation, result))
}
