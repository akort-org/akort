use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};
use prost::Message;

use super::agent_state::{agent_target, refresh_mission, set_agent_state};
use super::citations;
use super::close_sends::close_unsettled_sends;
use super::completion::{self, Cause};
use super::envelope::{ENVELOPE_ROTATION, encode_intent, with_envelope};
use super::intents::{AgentOutboxPayload, RestartRotation, restart_intent_key};
use super::owner_recovery::repin_after_stop;
use super::person_work;
use crate::clock::ts;
use crate::error::{issue, not_found};
use crate::handoff::refuse_open_request;
use crate::ledger::{enum_field, mission_of_agent, pause_phase};
use crate::outbox::OUTBOX_KIND_RESTART_AGENT;
use crate::scheduler::credential;
use crate::storage::{Accepted, Decision, Tx};

const NOT_STARTED_REASON: &str = "it has not started yet; resume it instead";

#[doc(hidden)]
pub fn restart_agent(tx: &mut Tx, request: &v1::RestartAgentRequest) -> Decision {
    let agent_id = agent_target(&request.meta)?;
    // Unknown agent wins over a bad policy, as before the restart_in_tx split.
    tx.get::<v1::Agent>(&agent_id).ok_or_else(not_found)?;
    let policy: v1::ContextPolicy = enum_field("context_policy", request.context_policy)?;
    let mission_id = mission_of_agent(tx.state(), &agent_id);
    let accepted = restart_in_tx(
        tx,
        agent_id,
        policy,
        None,
        request.meta.as_ref(),
        Cause::Message,
    )?;
    if let Some(mission_id) = mission_id.filter(|m| !m.is_empty()) {
        person_work::stamp(tx, &mission_id)?;
    }
    Ok(accepted)
}

pub(crate) fn restart_in_tx(
    tx: &mut Tx,
    agent_id: String,
    policy: v1::ContextPolicy,
    rotation: Option<RestartRotation>,
    meta: Option<&v1::CommandMeta>,
    cause: Cause,
) -> Decision {
    restart_seeded_in_tx(tx, agent_id, policy, rotation, meta, None, cause)
}

pub(crate) fn restart_seeded_in_tx(
    tx: &mut Tx,
    agent_id: String,
    policy: v1::ContextPolicy,
    rotation: Option<RestartRotation>,
    meta: Option<&v1::CommandMeta>,
    seed: Option<crate::handoff::RestartSeed>,
    cause: Cause,
) -> Decision {
    let agent = tx
        .get::<v1::Agent>(&agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let mission_id = mission_of_agent(tx.state(), &agent_id).unwrap_or_default();
    if tx
        .get::<v1::Mission>(&mission_id)
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live)
    {
        return Err(issue(IssueCode::GateBlocked));
    }
    let unstarted = tx.internal_ref().agents.get(&agent_id);
    if unstarted.is_some_and(|meta| meta.spawn_route.is_some()) {
        return Err(issue(IssueCode::GateBlocked).with_reason(NOT_STARTED_REASON));
    }
    refuse_open_request(tx, &agent_id)?;
    let leaves_hold = credential::restart_leaves_hold(tx, &agent_id)?;
    if !completion::reopen(tx, &agent_id, cause)? {
        return Err(issue(IssueCode::GateBlocked)
            .with_reason("The agent has failed. Send it a message to start it again."));
    }
    close_unsettled_sends(tx, &agent_id, "restart")?;
    repin_after_stop(tx, &agent_id)?;
    let ordinal = citations::next_ordinal(tx, &agent.thread_id)?;
    let turn_id = tx.next_id(&format!("turn-{agent_id}"));
    let marker_id = tx.next_id("marker");
    let item_id = tx.next_id("transcript");
    let policy_label = match policy {
        v1::ContextPolicy::Keep => "keep",
        v1::ContextPolicy::Compact => "compact",
        v1::ContextPolicy::Fresh => "fresh",
    };
    let turn_generation = {
        let meta = tx.internal().agents.entry(agent_id.clone()).or_default();
        meta.explicit_stop = false;
        meta.recovery_paused = false;
        meta.turn_generation += 1;
        meta.turn_id = turn_id.clone();
        meta.turn_settled = false;
        meta.turn_generation
    };
    let thread_id = agent.thread_id.clone();
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &item_id, 1)),
        thread_id: agent.thread_id,
        turn_id: turn_id.clone(),
        wave_id: agent.wave_id.unwrap_or_default(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id,
            label: format!("restarted:{policy_label}"),
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    });
    if leaves_hold {
        credential::leave_hold(tx, &agent_id)?;
    }
    let rev = set_agent_state(tx, &agent_id, AgentState::Running)?.unwrap_or_default();
    if !mission_id.is_empty() {
        refresh_mission(tx, &mission_id);
    }
    let result = tx.get::<v1::Agent>(&agent_id).and_then(|a| a.r#ref.clone());
    let command_id = tx
        .request_id
        .map(str::to_owned)
        .unwrap_or_else(|| tx.next_id("restart"));
    let target_bytes = meta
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
        .or_else(|| meta.map(|m| m.device_id.clone()))
        .unwrap_or_default();
    let intent_key = restart_intent_key(&agent_id, &actor, &device_id, &command_id);
    let payload = AgentOutboxPayload::RestartAgent {
        agent_id: agent_id.clone(),
        thread_id,
        turn_id,
        turn_generation,
        context_policy: policy as i32,
        command_id: command_id.clone(),
        actor,
        device_id,
        target_bytes,
        result_ref_bytes,
        revision: rev,
    };
    let mut payload_bytes = encode_intent(tx, &agent_id, &payload)?;
    if let Some(rotation) = &rotation {
        payload_bytes = with_envelope(&payload_bytes, ENVELOPE_ROTATION, rotation)?;
    }
    let seed = match (policy, &rotation) {
        (v1::ContextPolicy::Compact, None) => {
            seed.or_else(|| crate::handoff::owner_seed(tx, &agent_id, &intent_key))
        }
        _ => None,
    };
    if let Some(seed) = &seed {
        payload_bytes = with_envelope(&payload_bytes, "seed", seed)?;
    }
    tx.enqueue(
        intent_key,
        OUTBOX_KIND_RESTART_AGENT,
        ("agents", &agent_id),
        payload_bytes,
    );
    Ok(Accepted::intent(rev, result))
}

#[cfg(test)]
mod tests;
