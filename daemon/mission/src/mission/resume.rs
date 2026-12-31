use akort_daemon_kernel::session::SessionKey;
use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};
use rusqlite::params;

use super::agent_state::{agent_target, refresh_mission, set_agent_state};
use super::close_sends::{
    close_held_sends, close_unstarted_unreadable_restarts, has_held_sends,
    has_unstarted_unreadable_restarts,
};
use super::envelope::{ENVELOPE_ORIGIN, envelope, with_envelope};
use super::owner_recovery::{agent_session_held, repin_after_stop};
use super::person_work;
use super::{citations, waves};
use crate::clock::ts;
use crate::error::{issue, not_found};
use crate::harness::session_store::{TurnFence, turn_fence};
use crate::ledger::{mission_of_agent, pause_phase, revision};
use crate::outbox::OUTBOX_KIND_SEND;
use crate::scheduler::{self, credential};
use crate::state::{HoldReason, agent_state};
use crate::storage::{Accepted, Decision, Tx, blob_payload};

#[doc(hidden)]
pub fn resume_agent(tx: &mut Tx, request: &v1::ResumeAgentRequest) -> Decision {
    let agent_id = agent_target(&request.meta)?;
    let agent = tx
        .get::<v1::Agent>(&agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let state = agent_state(&agent);
    let stopped = state == Some(AgentState::Stopped);
    let owner = !person_work::from_agent(tx);
    let mut hold = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .and_then(|meta| meta.hold.clone());
    // A credential hold leaves its agent in NeedsYou, or Queued; the other holds never do.
    let credential_held = credential::held_account(tx, &agent_id).is_some();
    let live = match state {
        Some(AgentState::Running | AgentState::Waiting) => true,
        Some(AgentState::NeedsYou | AgentState::Queued) => credential_held,
        _ => false,
    };
    let held = hold.is_some() || agent_session_held(tx, &agent_id)?;
    if !stopped
        && !(live && held)
        && !has_held_sends(tx, &agent_id)?
        && !has_unstarted_unreadable_restarts(tx, &agent_id)?
    {
        return Err(issue(IssueCode::GateBlocked));
    }
    // Releasing a hold and asking for a session's recovery are the Owner's alone; a delegated agent may only resume.
    if !stopped && !owner {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let mission_id = mission_of_agent(tx.state(), &agent_id).unwrap_or_default();
    if tx
        .get::<v1::Mission>(&mission_id)
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live)
    {
        return Err(issue(IssueCode::GateBlocked));
    }
    if stopped {
        let before = turn_fence(tx, &agent_id);
        // A spawn that never got its account has no turn to continue; `on_turn_settled` below retries its route.
        let waits_for_spawn_route = tx
            .internal_ref()
            .agents
            .get(&agent_id)
            .is_some_and(|meta| meta.spawn_route.is_some());
        if waits_for_spawn_route {
            set_agent_state(tx, &agent_id, AgentState::Queued)?;
        } else {
            set_agent_state(tx, &agent_id, AgentState::Running)?;
            scheduler::continue_turn(tx, &agent_id);
        }
        // The Owner's escape never hangs on route capacity: an unadmitted re-pin leaves the agent unpinned, and dispatch waits.
        let refused = repin_after_stop(tx, &agent_id).err();
        if let Some(rejection) = &refused {
            tracing::warn!(%agent_id, ?rejection, "resumed without a route pin; dispatch waits for one");
        }
        if let Some(meta) = tx.internal().agents.get_mut(&agent_id) {
            meta.awaiting_repin = refused.is_some();
            meta.explicit_stop = false;
            meta.recovery_paused = false;
            // Stop ended the old turn; nothing runs in the continued one until a Send or wake starts the next.
            meta.turn_settled = true;
        }
        continue_pending_sends(tx, &agent_id, before)?;
    }
    // Before anything below can start work, and for a delegated parent too: the agent moves or the resume is refused.
    if credential_held && let Some(hold) = hold.take() {
        if owner {
            close_held_sends(tx, &agent_id)?;
            close_unstarted_unreadable_restarts(tx, &agent_id)?;
        }
        release_hold(tx, &agent_id, hold)?;
    }
    if stopped {
        waves::on_parent_resumed(tx, &agent_id)?;
        waves::on_turn_settled(tx, &agent_id)?;
    }
    if owner {
        close_held_sends(tx, &agent_id)?;
        close_unstarted_unreadable_restarts(tx, &agent_id)?;
        if let Some(hold) = hold {
            release_hold(tx, &agent_id, hold)?;
        }
        request_session_recovery(tx, &agent_id)?;
        waves::continue_on_route(tx, &agent_id)?;
    }
    refresh_mission(tx, &mission_id);
    if !mission_id.is_empty() {
        person_work::stamp(tx, &mission_id)?;
    }
    // Read last: any step above may have moved the agent on.
    let resumed = tx.get::<v1::Agent>(&agent_id).ok_or_else(not_found)?;
    Ok(Accepted::intent(
        revision(&resumed.r#ref),
        resumed.r#ref.clone(),
    ))
}

/// The one continuation of queued work across a fence change (Owner resume, its re-pin, a first pin install), in that
/// change's tx: every pending Send minted at `from` moves to the live fence, its origin and the turn it will start together.
pub(crate) fn continue_pending_sends(
    tx: &mut Tx,
    agent_id: &str,
    from: TurnFence,
) -> Result<(), crate::error::Rejection> {
    let to = turn_fence(tx, agent_id);
    if from == to {
        return Ok(());
    }
    let rows: Vec<(String, Option<Vec<u8>>)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, payload FROM outbox
                 WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state = 'pending'",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map(params![OUTBOX_KIND_SEND, agent_id], |row| {
                Ok((row.get(0)?, blob_payload(row, 1)?))
            })
            .map_err(|_| issue(IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    // The Send starts the turn after the live one; a stale generation would have its terminal discarded as superseded.
    let starts = to.turn_gen + 1;
    // An unreadable row keeps its bytes for the drain to hold; restamping never decides its fate.
    let readable = rows
        .into_iter()
        .filter_map(|(intent_key, payload)| Some((intent_key, payload?)));
    for (intent_key, payload) in readable {
        if envelope::<TurnFence>(&payload, ENVELOPE_ORIGIN) != Some(from) {
            continue;
        }
        let mut value: serde_json::Value =
            serde_json::from_slice(&payload).map_err(|_| issue(IssueCode::Unsupported))?;
        if let Some(object) = value.as_object_mut() {
            object.insert("turn_generation".into(), starts.into());
        }
        let payload = serde_json::to_vec(&value).map_err(|_| issue(IssueCode::Unsupported))?;
        let restamped = with_envelope(&payload, ENVELOPE_ORIGIN, &to)?;
        tx.sql
            .execute(
                "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1 AND state = 'pending'",
                params![intent_key, restamped],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
    }
    Ok(())
}

/// Records one Owner request per held session instance of the agent, on `AgentMeta` by hold id, and wakes the worker.
/// A held session without a hold id is refused: no request could name it.
fn request_session_recovery(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    use crate::harness::session_store::{HandleState, hold_slot, list_for_agent};
    let held = list_for_agent(tx.sql, agent_id).map_err(|_| issue(IssueCode::Unsupported))?;
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return Ok(());
    };
    let mut requested = false;
    for handle in held
        .iter()
        .filter(|handle| handle.state == HandleState::RecoveryHold)
    {
        let slot = hold_slot(&handle.key);
        let Some(hold_id) = meta.session_holds.get(&slot).copied() else {
            tracing::error!(%agent_id, key = ?handle.key, "held session has no hold id; its recovery is refused");
            return Err(issue(IssueCode::OwnershipUncertain));
        };
        if !meta
            .owner_recovery
            .iter()
            .any(|request| request.hold_id == hold_id)
        {
            meta.owner_recovery
                .push(crate::state::OwnerRecovery { hold_id, claim: 0 });
        }
        requested = true;
    }
    if requested {
        tx.wake_outbox();
    }
    Ok(())
}

/// The Owner-facing account of a cold recovery, recorded in the tx that released `key`'s hold.
#[doc(hidden)]
pub fn report_cold_recovery(tx: &mut Tx, key: &SessionKey) -> Result<(), crate::error::Rejection> {
    let account = key.account_key.chars().take(128).collect::<String>();
    let text = format!(
        "[system] The Owner resumed you after your session on account `{account}` was held for recovery. \
         Its runtime was proven stopped and its native context was discarded; this turn continues in a fresh \
         session from the transcript. Continue from the last step the transcript shows as completed."
    );
    let hold_key = format!("owner-recovered:{}", key.account_key);
    waves::enqueue_system_wake(tx, &key.agent_id, &hold_key, text, None)?;
    if let Some(agent) = tx.get::<v1::Agent>(&key.agent_id).cloned() {
        let ordinal = citations::next_ordinal(tx, &agent.thread_id)?;
        let turn_id = tx
            .internal_ref()
            .agents
            .get(&key.agent_id)
            .map(|meta| meta.turn_id.clone())
            .unwrap_or_default();
        let (item_id, marker_id) = (tx.next_id("transcript"), tx.next_id("marker"));
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", &item_id, 1)),
            thread_id: agent.thread_id,
            turn_id,
            wave_id: agent.wave_id.unwrap_or_default(),
            ordinal,
            occurred_at: Some(ts(tx.now)),
            body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
                marker_id,
                label: format!("{OWNER_RECOVERED_COLD}:{account}"),
            })),
            attachments: Vec::new(),
            citations: Vec::new(),
        });
    }
    Ok(())
}

/// Transcript marker of an Owner recovery that discarded a held session's native context.
pub const OWNER_RECOVERED_COLD: &str = "owner_recovered:native_context_discarded";

/// The Owner's release of `hold`, each reason with its own attestation. The hold is gone on success; a credential hold nothing lifts is refused.
fn release_hold(
    tx: &mut Tx,
    agent_id: &str,
    hold: crate::state::AgentHold,
) -> Result<(), crate::error::Rejection> {
    if !matches!(hold.reason, HoldReason::Credential { .. })
        && let Some(meta) = tx.internal().agents.get_mut(agent_id)
    {
        meta.hold = None;
    }
    match hold.reason {
        HoldReason::Outage { class, .. } => {
            scheduler::clear_overlay(tx, agent_id);
            let class = v1::ErrorClass::try_from(class)
                .map(|class| class.as_str_name())
                .unwrap_or("UNKNOWN");
            let text = format!(
                "[system] Your previous turn was interrupted by {class} at {since}. \
                 The Owner resumed you. The interrupted turn's output may be incomplete. \
                 Continue the task from the last step the transcript shows as completed; do not repeat actions that already succeeded.",
                since = chrono::DateTime::from_timestamp_millis(hold.since_ms)
                    .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                    .unwrap_or_default(),
            );
            let key = format!("outage-resumed:{}", hold.since_ms);
            waves::enqueue_system_wake(tx, agent_id, &key, text, None)
        }
        HoldReason::SettleFailed {
            attempt,
            usage,
            truncated_bytes,
            truncated_rows,
        } => {
            crate::turns::record_usage_in_tx(tx, agent_id, &usage)?;
            if let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() {
                let ordinal = citations::next_ordinal(tx, &agent.thread_id)?;
                let (item_id, marker_id) = (tx.next_id("transcript"), tx.next_id("marker"));
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &item_id, 1)),
                    thread_id: agent.thread_id,
                    turn_id: attempt.turn_id.clone(),
                    wave_id: agent.wave_id.unwrap_or_default(),
                    ordinal,
                    occurred_at: Some(ts(tx.now)),
                    body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
                        marker_id,
                        label: format!(
                            "settle_failed:truncated {truncated_bytes} bytes, {truncated_rows} rows"
                        ),
                    })),
                    attachments: Vec::new(),
                    citations: Vec::new(),
                });
            }
            crate::turns::clear_attempt_in_tx(tx, agent_id, |active| {
                active.intent_key == attempt.intent_key
            });
            if let Some(meta) = tx.internal().agents.get_mut(agent_id)
                && meta.turn_id == attempt.turn_id
                && meta.turn_generation == attempt.turn_generation
            {
                meta.turn_settled = true;
            }
            if tx
                .get::<v1::Agent>(agent_id)
                .is_some_and(|agent| agent_state(agent) == Some(AgentState::Running))
            {
                set_agent_state(tx, agent_id, AgentState::Waiting)?;
            }
            waves::on_turn_settled(tx, agent_id)
        }
        HoldReason::Credential { .. } => match credential::retry_held(tx, agent_id)? {
            credential::HeldRetry::Moved | credential::HeldRetry::NotHeld => Ok(()),
            credential::HeldRetry::NobodyAdmits { account } => {
                Err(credential::nobody_admits(tx, &account))
            }
            credential::HeldRetry::Fenced => Err(issue(IssueCode::GateBlocked)
                .with_reason("The agent is still stopping. Resume it after it has stopped.")),
        },
    }
}
