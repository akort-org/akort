use akort_daemon_routing::families;
use akort_proto::v1;
use akort_proto::v1::{
    AccountLifecycleStatus as Status, CacheImpact, ContextPolicy, ErrorClass, HandoffReason,
    IssueCode, RouteEventKind,
};
use rusqlite::params;

use super::accounts::pin_count;
use super::pending_route::{awaits_dispatch_approval, settle_pending_route_rejected};
use crate::clock::ts;
use crate::error::{issue, not_found};
use crate::mission::{blockers, bump};
use crate::state::account_status;
use crate::storage::Tx;

#[allow(clippy::too_many_arguments)]
fn new_route_event(
    tx: &mut Tx,
    agent_id: &str,
    generation: u64,
    kind: RouteEventKind,
    from: Option<&v1::Pin>,
    to: Option<(&v1::RouteTarget, &str)>,
    cause: Option<ErrorClass>,
    reason: &str,
) {
    let id = tx.next_id("route-event");
    let event = v1::RouteEvent {
        r#ref: Some(tx.make_ref("route_events", &id, 1)),
        agent_id: agent_id.to_owned(),
        pin_generation: generation,
        kind: Some(kind as i32),
        from_route: from.and_then(|pin| pin.route.clone()),
        to_route: to.map(|(route, _)| route.clone()),
        from_account_key: from.map(|pin| pin.account_key.clone()).unwrap_or_default(),
        to_account_key: to
            .map(|(_, account)| account.to_owned())
            .unwrap_or_default(),
        cause: cause.map(|class| class as i32),
        reason_code: reason.to_owned(),
        occurred_at: Some(ts(tx.now)),
    };
    tx.put(event);
}

pub(crate) fn emit_handoff_transcript(
    tx: &mut Tx,
    agent_id: &str,
    from_pin: Option<&v1::Pin>,
    to_pin: &v1::Pin,
    reason: HandoffReason,
    context_policy: ContextPolicy,
) -> Result<(), crate::error::Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let failover = matches!(reason, HandoffReason::Quota | HandoffReason::Outage);
    let committed = crate::handoff::commit_switch(tx, from_pin, to_pin, context_policy, failover)?;
    let from_route = from_pin.and_then(|pin| pin.route.as_ref());
    let to_route = to_pin.route.as_ref();
    let same_harness_and_model = match (from_route, to_route) {
        (Some(a), Some(b)) => a.harness_key == b.harness_key && a.model_key == b.model_key,
        _ => false,
    };
    let same_account = from_pin.is_some_and(|pin| pin.account_key == to_pin.account_key);
    let cache_impact = match context_policy {
        ContextPolicy::Fresh => CacheImpact::Cold,
        _ if !same_harness_and_model => CacheImpact::Cold,
        ContextPolicy::Keep if same_account => CacheImpact::Warm,
        _ => CacheImpact::Partial,
    };
    let max_ordinal = tx
        .transcripts()
        .max_ordinal(&agent.thread_id)
        .map_err(crate::transcript::unreadable)?;
    let turn_id = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    let id = tx.next_id("transcript");
    let item = v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &id, 1)),
        thread_id: agent.thread_id,
        turn_id,
        wave_id: agent.wave_id.unwrap_or_default(),
        ordinal: max_ordinal + 1,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Handoff(v1::HandoffNotice {
            from_route: from_pin.and_then(|pin| pin.route.clone()),
            to_route: to_pin.route.clone(),
            reason: Some(reason as i32),
            summary_stats: None,
            cache_impact: Some(cache_impact as i32),
            from_account_key: from_pin
                .map(|pin| pin.account_key.clone())
                .unwrap_or_default(),
            to_account_key: to_pin.account_key.clone(),
            context_policy: Some(context_policy as i32),
            pin_generation: to_pin.generation,
            artifact_ref: committed.artifact_ref,
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    };
    tx.put(item);
    Ok(())
}

/// Installs the agent's single active pin at a freshly allocated generation.
/// The only allocator: a generation is never reused, even after its pin was released.
#[doc(hidden)]
pub fn install_pin(
    tx: &mut Tx,
    agent_id: &str,
    route: v1::RouteTarget,
    account_key: &str,
    kind: RouteEventKind,
    cause: Option<ErrorClass>,
    reason: &str,
) -> Result<v1::Pin, crate::error::Rejection> {
    let generation = akort_daemon_authz::agent_tokens::next_pin_generation(tx, agent_id, 1)?;
    let previous = tx.get::<v1::Pin>(agent_id).cloned();
    let pin = v1::Pin {
        r#ref: Some(tx.make_ref("pins", agent_id, generation)),
        agent_id: agent_id.to_owned(),
        route: Some(route.clone()),
        account_key: account_key.to_owned(),
        generation,
        checkpoint_ref: previous.as_ref().and_then(|p| p.checkpoint_ref.clone()),
        inference_slot_lease_id: None,
    };
    tx.put(pin.clone());
    if previous.is_none() {
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.awaiting_repin = false;
        }
        crate::mission::continue_pending_sends(
            tx,
            agent_id,
            crate::harness::session_store::TurnFence {
                pin_gen: 0,
                ..crate::harness::session_store::turn_fence(tx, agent_id)
            },
        )?;
    }
    new_route_event(
        tx,
        agent_id,
        generation,
        kind,
        previous.as_ref(),
        Some((&route, account_key)),
        cause,
        reason,
    );
    if let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() {
        agent.pin_ref = pin.r#ref.clone();
        if agent.overlay.as_ref().is_some_and(|overlay| {
            overlay
                .error
                .as_ref()
                .is_some_and(|error| error.reason_code == families::WAITING_ON_CROSS_FAMILY_QUOTA)
        }) {
            agent.overlay = None;
        }
        bump(&mut agent.r#ref);
        tx.put(agent);
    }
    let auto_policy = crate::handoff::default_policy(
        previous.as_ref().map(crate::handoff::Route::of_pin),
        crate::handoff::Route::of_pin(&pin),
    );
    match kind {
        RouteEventKind::Rollover => {
            let handoff_reason = match cause {
                Some(ErrorClass::MacroQuotaExhausted) | None => HandoffReason::Quota,
                Some(_) => HandoffReason::Outage,
            };
            emit_handoff_transcript(
                tx,
                agent_id,
                previous.as_ref(),
                &pin,
                handoff_reason,
                auto_policy,
            )?;
        }
        RouteEventKind::Failback => {
            emit_handoff_transcript(
                tx,
                agent_id,
                previous.as_ref(),
                &pin,
                HandoffReason::Failback,
                auto_policy,
            )?;
        }
        _ => {}
    }
    if let Some(left) = previous.filter(|previous| previous.account_key != pin.account_key) {
        blockers::account_freed(tx, &left.account_key, Some(agent_id));
    }
    Ok(pin)
}

pub(crate) fn release_pin(
    tx: &mut Tx,
    agent_id: &str,
    kind: RouteEventKind,
    reason: &str,
) -> Result<(), crate::error::Rejection> {
    let Some(pin) = tx.remove::<v1::Pin>(agent_id) else {
        return Ok(());
    };
    if let Some(pending) = tx.internal().agents.get_mut(agent_id).and_then(|meta| {
        // A Stop decides no owner card: a resumed agent is still parked on it.
        meta.pending_route
            .take_if(|pending| !awaits_dispatch_approval(pending))
    }) {
        settle_pending_route_rejected(
            tx,
            agent_id,
            pending,
            IssueCode::GateBlocked,
            pin.generation,
            None,
        )?;
    }
    new_route_event(
        tx,
        agent_id,
        pin.generation,
        kind,
        Some(&pin),
        None,
        None,
        reason,
    );
    complete_pending_disconnect(tx, &pin.account_key)?;
    blockers::account_freed(tx, &pin.account_key, Some(agent_id));
    Ok(())
}

/// Explicit account slots plus unresolved remote reservations recorded against this account.
pub(super) fn in_flight_reservations(tx: &Tx, account_key: &str) -> u64 {
    let explicit = tx
        .internal_ref()
        .accounts
        .get(account_key)
        .map(|meta| u64::from(meta.in_flight_reservations))
        .unwrap_or(0);
    let pending_remote = tx
        .internal_ref()
        .inference_reservations
        .values()
        .filter(|reservation| reservation.account_key == account_key)
        .count() as u64;
    explicit + pending_remote
}

#[doc(hidden)]
pub fn reserve_account_slot(
    tx: &mut Tx,
    account_key: &str,
) -> Result<u32, crate::error::Rejection> {
    let account = tx
        .get::<v1::Account>(account_key)
        .cloned()
        .ok_or_else(not_found)?;
    if account_status(&account) != Some(Status::AccountStatusActive) {
        return Err(issue(IssueCode::GateBlocked));
    }
    let meta = tx
        .internal()
        .accounts
        .entry(account_key.to_owned())
        .or_default();
    meta.in_flight_reservations += 1;
    Ok(meta.in_flight_reservations)
}

#[doc(hidden)]
pub fn release_account_reservation(
    tx: &mut Tx,
    account_key: &str,
) -> Result<u32, crate::error::Rejection> {
    let remaining = {
        let meta = tx
            .internal()
            .accounts
            .get_mut(account_key)
            .ok_or_else(not_found)?;
        meta.in_flight_reservations = meta.in_flight_reservations.saturating_sub(1);
        meta.in_flight_reservations
    };
    complete_pending_disconnect(tx, account_key)?;
    Ok(remaining)
}

#[doc(hidden)]
pub fn complete_pending_disconnect(
    tx: &mut Tx,
    account_key: &str,
) -> Result<(), crate::error::Rejection> {
    let Some(mut account) = tx.get::<v1::Account>(account_key).cloned() else {
        return Ok(());
    };
    let pending = account
        .pending_status
        .and_then(|raw| Status::try_from(raw).ok());
    if pending == Some(Status::AccountStatusDisconnected)
        && pin_count(tx.state(), account_key) == 0
        && in_flight_reservations(tx, account_key) == 0
    {
        account.status = Some(Status::AccountStatusDisconnected as i32);
        account.pending_status = None;
        bump(&mut account.r#ref);
        tx.put(account);
    }
    Ok(())
}

#[doc(hidden)]
pub fn turn_reconciled(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    if tx
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| agent.overlay.is_some())
    {
        return Ok(false);
    }
    let unsettled_effects: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM effect_ledger WHERE target_kind = 'agents' AND target_id = ?1 AND state = 'claimed'",
            params![agent_id],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if unsettled_effects > 0 {
        return Ok(false);
    }
    let reattach_prefix = format!("reattach:{agent_id}:");
    let pending_reattach: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'reattach' AND state != 'done' AND substr(intent_key, 1, length(?1)) = ?1",
            params![reattach_prefix],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if pending_reattach > 0 {
        return Ok(false);
    }
    let generation = tx.get::<v1::Pin>(agent_id).map(|pin| pin.generation);
    let pending_slot = tx
        .internal_ref()
        .inference_reservations
        .values()
        .any(|r| r.agent_id == agent_id && Some(r.pin_generation) == generation);
    Ok(!pending_slot)
}

/// Advances `turn_generation` on continuation while preserving `turn_id` for effect-ledger idempotency.
#[doc(hidden)]
pub fn continue_turn(tx: &mut Tx, agent_id: &str) {
    let fallback_turn = tx.internal_ref().agents.get(agent_id).and_then(|meta| {
        meta.turn_id
            .is_empty()
            .then(|| format!("turn-{agent_id}-1"))
    });
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        if let Some(turn_id) = fallback_turn {
            meta.turn_id = turn_id;
        }
        meta.turn_generation += 1;
        meta.turn_settled = false;
    }
}

/// A manual migration point: the turn ended affirmatively and nothing it started is still open.
pub(super) fn turn_safe(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    let settled = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.turn_settled);
    Ok(settled && turn_reconciled(tx, agent_id)?)
}
