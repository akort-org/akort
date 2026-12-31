use akort_proto::v1;
use akort_proto::v1::{AgentState, ContextPolicy, HandoffReason, IssueCode, RouteEventKind};
use prost::Message;
use rusqlite::{OptionalExtension, params};

use super::parked_route::turn_settled;
use super::pin::{emit_handoff_transcript, install_pin};
use super::policy::refuse_remote_inference;
use crate::error::issue;
use crate::harness::session_store::turn_fence;
use crate::mission::start_gate::{Start, has_open_request, start_waits};
use crate::mission::{
    bump, continue_pending_sends, mission_of_agent, refresh_mission, set_agent_state,
};
use crate::state::{HoldReason, PendingRouteSwitch, agent_state, ref_id};
use crate::storage::Tx;

fn pending_route_target(tx: &Tx, agent_id: &str, pending: &PendingRouteSwitch) -> v1::Target {
    if !pending.target_bytes.is_empty()
        && let Ok(decoded) = v1::Target::decode(pending.target_bytes.as_slice())
    {
        return decoded;
    }
    v1::Target {
        environment_id: tx.env.to_owned(),
        entity_id: Some(agent_id.to_owned()),
        ..Default::default()
    }
}

/// The device whose receipt the switch settles; `None` for a switch no command asked for.
pub(super) fn pending_route_device(
    pending: &PendingRouteSwitch,
) -> Result<Option<String>, crate::error::Rejection> {
    if pending.command_id.is_empty() || pending.actor.is_empty() {
        return Ok(None);
    }
    if pending.device_id.is_empty() {
        tracing::error!(command_id = %pending.command_id, actor = %pending.actor, "pending route names no device; its receipt cannot be settled");
        return Err(issue(IssueCode::InvalidArgument));
    }
    Ok(Some(pending.device_id.clone()))
}

pub(super) fn settle_pending_route_completed(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    next: &v1::Pin,
) -> Result<(), crate::error::Rejection> {
    let Some(device_id) = pending_route_device(&pending)? else {
        return Ok(());
    };
    let target = pending_route_target(tx, agent_id, &pending);
    tx.settle_receipt(
        pending.actor,
        device_id,
        v1::Receipt {
            client_request_id: pending.command_id,
            target: Some(target),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: next.generation,
            result: next.r#ref.clone(),
            ..Default::default()
        },
    );
    Ok(())
}

pub(super) fn settle_pending_route_rejected(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    code: IssueCode,
    current_revision: u64,
    winner: Option<v1::Ref>,
) -> Result<(), crate::error::Rejection> {
    settle_pending_route_blocked(tx, agent_id, pending, code, current_revision, winner, None)
}

pub(super) fn settle_pending_route_blocked(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    code: IssueCode,
    current_revision: u64,
    winner: Option<v1::Ref>,
    blockers: Option<v1::Ref>,
) -> Result<(), crate::error::Rejection> {
    let Some(device_id) = pending_route_device(&pending)? else {
        return Ok(());
    };
    let target = pending_route_target(tx, agent_id, &pending);
    tx.settle_receipt(
        pending.actor,
        device_id,
        v1::Receipt {
            client_request_id: pending.command_id,
            target: Some(target),
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            revision: current_revision,
            issue: Some(v1::Issue {
                code: Some(code as i32),
                current_revision: (code == IssueCode::RevisionConflict).then_some(current_revision),
                winner,
                blocker_count: blockers.as_ref().map(|_| 1),
                blockers,
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    Ok(())
}

pub(super) fn apply_manual_route_switch(
    tx: &mut Tx,
    agent_id: &str,
    target_route: v1::RouteTarget,
    account_key: &str,
    context_policy: ContextPolicy,
    existing_pin: Option<&v1::Pin>,
    reason: &str,
) -> Result<v1::Pin, crate::error::Rejection> {
    refuse_remote_inference(&target_route)?;
    if let Some(lease) = existing_pin.and_then(|pin| pin.inference_slot_lease_id.clone()) {
        crate::remote::enqueue_slot_release(tx, agent_id, &lease);
    }
    let from = turn_fence(tx, agent_id);
    let next = install_pin(
        tx,
        agent_id,
        target_route,
        account_key,
        RouteEventKind::ManualSwitch,
        None,
        reason,
    )?;
    emit_handoff_transcript(
        tx,
        agent_id,
        existing_pin,
        &next,
        HandoffReason::Manual,
        context_policy,
    )?;
    supersede_pending_route(tx, agent_id, &next)?;
    // The Send an outage kept pending would be retired as stale when its hold ends.
    if in_outage(tx, agent_id) {
        continue_pending_sends(tx, agent_id, from)?;
    }
    // A switch without a restart leaves the hold on the old account's rejected login standing.
    super::credential::retry_held(tx, agent_id)?;
    Ok(next)
}

fn in_outage(tx: &Tx, agent_id: &str) -> bool {
    let meta = tx.internal_ref().agents.get(agent_id);
    meta.and_then(|meta| meta.hold.as_ref())
        .is_some_and(|hold| matches!(hold.reason, HoldReason::Outage { .. }))
}

/// A committed manual route decision overrides a queued next-turn one and any pending failback.
pub(super) fn supersede_pending_route(
    tx: &mut Tx,
    agent_id: &str,
    pin: &v1::Pin,
) -> Result<(), crate::error::Rejection> {
    let superseded = tx.internal().agents.get_mut(agent_id).and_then(|meta| {
        meta.failback_pending = false;
        meta.pending_route.take()
    });
    if let Some(pending) = superseded {
        settle_pending_route_rejected(
            tx,
            agent_id,
            pending,
            IssueCode::RevisionConflict,
            pin.generation,
            pin.r#ref.clone(),
        )?;
    }
    Ok(())
}

/// F554: a pending switch carrying the `SetAgentRoute` request's own receipt identity, settled when it resolves.
pub(super) fn set_route_pending(
    tx: &Tx,
    request: &v1::SetAgentRouteRequest,
    target_route: &v1::RouteTarget,
    account_key: Option<String>,
    context_policy: ContextPolicy,
    requested_generation: u64,
) -> PendingRouteSwitch {
    let meta = request.meta.as_ref();
    PendingRouteSwitch {
        route_bytes: target_route.encode_to_vec(),
        account_key,
        context_policy: context_policy as i32,
        requested_generation,
        command_id: tx
            .request_id
            .map(str::to_owned)
            .or_else(|| meta.map(|m| m.client_request_id.clone()))
            .unwrap_or_default(),
        actor: tx.actor.to_owned(),
        device_id: (!tx.device.is_empty())
            .then(|| tx.device.to_owned())
            .or_else(|| meta.map(|m| m.device_id.clone()))
            .unwrap_or_default(),
        target_bytes: meta
            .and_then(|m| m.target.as_ref())
            .map(Message::encode_to_vec)
            .unwrap_or_default(),
    }
}

/// A spawn or reviewer reuse parked on an owner card; it has no `SetAgentRoute` receipt to settle.
pub(super) fn parked_dispatch_pending(
    target_route: &v1::RouteTarget,
    account_key: &str,
    requested_generation: u64,
) -> PendingRouteSwitch {
    PendingRouteSwitch {
        route_bytes: target_route.encode_to_vec(),
        account_key: Some(account_key.to_owned()),
        context_policy: ContextPolicy::Keep as i32,
        requested_generation,
        command_id: String::new(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
    }
}

/// The route of a parked spawn or reviewer reuse, not a requested switch: a switch leaves the admitted pin to run queued work.
pub(crate) fn awaits_dispatch_approval(pending: &PendingRouteSwitch) -> bool {
    pending.command_id.is_empty()
}

/// The agent has a parked spawn or reviewer reuse.
pub(super) fn has_parked_dispatch(tx: &Tx, agent_id: &str) -> bool {
    let agents = &tx.internal_ref().agents;
    let pending = agents.get(agent_id).and_then(|m| m.pending_route.as_ref());
    pending.is_some_and(awaits_dispatch_approval)
}

pub(crate) fn has_pending_route(tx: &Tx, agent_id: &str) -> bool {
    let agents = &tx.internal_ref().agents;
    agents
        .get(agent_id)
        .is_some_and(|meta| meta.pending_route.is_some())
}

/// The agent's pending route follows an owner card, unlike a switch that only waits for its turn to end.
pub(crate) fn has_carded_route(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    Ok(parked_switch_card(tx, agent_id)?.is_some())
}

/// Puts a parked dispatch back after a turn end that could not decide it; only the owner or an admitted route releases it.
pub(super) fn keep_parked(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
) -> Result<(), crate::error::Rejection> {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.pending_route = Some(pending);
    }
    set_agent_state(tx, agent_id, AgentState::NeedsYou)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(())
}

/// `OwnerRequest.route_ref` kind binding a model-approval card to the parked switch it was raised for (id = `command_id`).
pub(super) const PARKED_SWITCH_REF_KIND: &str = "parked_switch";

/// Unbinds every model card of `agent_id` from the parked switch, except `keep`; unbound cards address the Owner.
pub(super) fn unbind_parked_switch_cards(tx: &mut Tx, agent_id: &str, keep: Option<&str>) {
    let bound: Vec<v1::OwnerRequest> = tx
        .rows::<v1::OwnerRequest>()
        .values()
        .filter(|request| {
            request.source_id == agent_id
                && request
                    .route_ref
                    .as_ref()
                    .is_some_and(|r| r.kind == PARKED_SWITCH_REF_KIND)
                && keep.is_none_or(|keep| ref_id(&request.r#ref) != keep)
        })
        .cloned()
        .collect();
    for mut request in bound {
        request.route_ref = Some(tx.make_ref("environments", tx.env, 1));
        bump(&mut request.r#ref);
        tx.put(request);
    }
}

pub(super) fn ledger_state(
    sql: &rusqlite::Connection,
    approval_id: &str,
) -> Result<Option<String>, crate::error::Rejection> {
    sql.prepare_cached("SELECT state FROM model_approval_bindings WHERE approval_id = ?1")
        .and_then(|mut statement| {
            statement
                .query_row(params![approval_id], |row| row.get(0))
                .optional()
        })
        .map_err(|error| {
            tracing::error!(%approval_id, %error, "model approval state cannot be read");
            issue(IssueCode::Unsupported)
        })
}

/// The model card the agent's parked route was raised for, with its recorded decision (`None` while still open).
pub(crate) fn parked_switch_card(
    tx: &Tx,
    agent_id: &str,
) -> Result<Option<(String, Option<bool>)>, crate::error::Rejection> {
    let agents = &tx.internal_ref().agents;
    let Some(pending) = agents.get(agent_id).and_then(|m| m.pending_route.as_ref()) else {
        return Ok(None);
    };
    let card = tx.rows::<v1::OwnerRequest>().values().find(|request| {
        request.source_id == agent_id
            && matches!(
                request.body,
                Some(v1::owner_request::Body::ModelApproval(_))
            )
            && request
                .route_ref
                .as_ref()
                .is_some_and(|r| r.kind == PARKED_SWITCH_REF_KIND && r.id == pending.command_id)
    });
    let Some(card) = card else {
        return Ok(None);
    };
    let card_id = ref_id(&card.r#ref);
    if card.resolution.is_none() {
        return Ok(Some((card_id, None)));
    }
    // F572: a closed card counts only with its decision in the approval ledger.
    let decision = match ledger_state(tx.sql, &card_id)?.as_deref() {
        Some("approved" | "used") => Some(true),
        Some("denied") => Some(false),
        _ => None,
    };
    Ok(Some((card_id, decision)))
}

pub(super) fn store_pending_route(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
) -> Result<(), crate::error::Rejection> {
    // Replacing a pinned agent's parked dispatch would let its queued work run on the route still awaiting approval.
    if !awaits_dispatch_approval(&pending)
        && tx.get::<v1::Pin>(agent_id).is_some()
        && has_parked_dispatch(tx, agent_id)
        && let Some(wait) = start_waits(tx, agent_id, Start::NextTurn)?
    {
        return Err(wait.refusal());
    }
    unbind_parked_switch_cards(tx, agent_id, None);
    let replaced = tx
        .internal()
        .agents
        .entry(agent_id.to_owned())
        .or_default()
        .pending_route
        .replace(pending);
    if let Some(previous) = replaced {
        let generation = tx.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation);
        let winner = tx
            .get::<v1::Pin>(agent_id)
            .and_then(|pin| pin.r#ref.clone());
        settle_pending_route_rejected(
            tx,
            agent_id,
            previous,
            IssueCode::RevisionConflict,
            generation,
            winner,
        )?;
    }
    Ok(())
}

/// A route landed on an idle agent, or the owner kept the one it has: a parked spawn's own task starts before anything
/// the Owner queued behind it, otherwise the queue's next item does. The caller has finished its own writes.
pub(crate) fn on_route_landed(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    let queued = tx
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| match agent_state(agent) {
            Some(AgentState::Queued) => true,
            // A route the owner picked in place of one that was held: nothing asks for a decision any more.
            Some(AgentState::NeedsYou) => !has_open_request(tx, agent_id),
            _ => false,
        });
    if queued && turn_settled(tx, agent_id) {
        set_agent_state(tx, agent_id, AgentState::Waiting)?;
    }
    crate::mission::waves::continue_on_route(tx, agent_id)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    tx.wake_outbox();
    Ok(())
}

pub(super) fn deny_fallback_state(
    tx: &mut Tx,
    agent_id: &str,
) -> Result<(), crate::error::Rejection> {
    let has_pin = tx.get::<v1::Pin>(agent_id).is_some();
    if has_pin {
        let settled = tx
            .internal_ref()
            .agents
            .get(agent_id)
            .is_none_or(|meta| meta.turn_settled);
        let state = if settled {
            AgentState::Waiting
        } else {
            AgentState::Running
        };
        set_agent_state(tx, agent_id, state)?;
    } else {
        set_agent_state(tx, agent_id, AgentState::Queued)?;
    }
    Ok(())
}
