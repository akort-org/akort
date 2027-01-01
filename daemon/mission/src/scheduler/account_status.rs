use akort_proto::v1;
use akort_proto::v1::{
    AccountDrainPolicy, AccountLifecycleStatus as Status, AgentState, IssueCode, RouteEventKind,
};

use super::credential;
use super::pin::{complete_pending_disconnect, in_flight_reservations, release_pin, turn_safe};
use super::reconnect;
use super::reconnect::ReconnectEvidence;
use super::rollover::rollover;
use super::unbound::unbound_from_pin;
use crate::capacity::account_health_admits;
use crate::error::{DaemonError, Rejection, invalid, issue, not_found};
use crate::harness::session_store::turn_fence;
use crate::mission::{
    blockers, bump, completion, continue_pending_sends, enum_field, mission_of_agent,
    refresh_mission, revision,
};
use crate::state::{account_status, agent_state};
use crate::storage::{Accepted, Decision, Tx};

/// Refuses a forced move while any of `pins` has a turn open or work bound to its pin; nothing has been written yet.
fn ensure_pins_movable(tx: &Tx, pins: &[String]) -> Result<(), Rejection> {
    let mut busy = 0u64;
    let mut first = None;
    for agent_id in pins {
        let why = match (turn_safe(tx, agent_id)?, unbound_from_pin(tx, agent_id)?) {
            (false, _) => "has a turn that is not over",
            (true, Err(bound)) => bound.reason(),
            (true, Ok(_)) => continue,
        };
        busy += 1;
        first.get_or_insert((agent_id, why));
    }
    let Some((agent_id, why)) = first else {
        return Ok(());
    };
    let reason = format!(
        "{busy} agent(s) on this account are busy; agent {agent_id} {why}. Nothing was changed. Try again when they are done."
    );
    let refusal = issue(IssueCode::OwnershipUncertain).with_count(busy);
    let refusal = refusal.with_reason(&reason);
    let agent = tx.get::<v1::Agent>(agent_id);
    Err(match agent.and_then(|agent| agent.r#ref.clone()) {
        Some(winner) => refusal.with_winner(winner),
        None => refusal,
    })
}

const NO_ACCOUNT_REASON: &str = "no account can run it";

fn unmovable(agent_id: &str, error: &DaemonError) -> Rejection {
    tracing::error!(%agent_id, %error, "a forced migration failed");
    issue(IssueCode::Unsupported)
}

fn finished(tx: &Tx, agent_id: &str) -> bool {
    let state = tx.get::<v1::Agent>(agent_id).and_then(agent_state);
    matches!(state, Some(AgentState::Done | AgentState::Failed))
}

/// Moves the agent with its pending Sends, and ends a hold for the login of the account it leaves.
fn migrate(tx: &mut Tx, agent_id: &str, reason: &str) -> Result<bool, Rejection> {
    let from = turn_fence(tx, agent_id);
    if rollover(tx, agent_id, None, reason)?.is_none() {
        return Ok(false);
    }
    continue_pending_sends(tx, agent_id, from)?;
    credential::retry_held(tx, agent_id)?;
    Ok(true)
}

fn force_migrate_pins(
    tx: &mut Tx,
    pins: Vec<String>,
    reason: &str,
) -> Result<(), crate::error::Rejection> {
    for agent_id in pins {
        // A finished agent only loses its pin: it has ended already, and its next message finds a new route.
        if finished(tx, &agent_id) {
            release_pin(tx, &agent_id, RouteEventKind::Stopped, reason)?;
            continue;
        }
        // A refusal can come after the new pin was written; the savepoint takes that pin back.
        let moved = tx
            .savepoint(|tx| migrate(tx, &agent_id, reason).map_err(DaemonError::from))
            .map_err(|error| unmovable(&agent_id, &error))?;
        let moved = match moved {
            Ok(moved) => moved,
            Err(DaemonError::Rejected(refusal)) => {
                tracing::warn!(%agent_id, ?refusal, "a forced migration could not move the agent");
                false
            }
            Err(error) => return Err(unmovable(&agent_id, &error)),
        };
        if !moved {
            let why = Some(NO_ACCOUNT_REASON.to_owned());
            completion::finish(tx, &agent_id, AgentState::Stopped, why)?;
            release_pin(tx, &agent_id, RouteEventKind::Stopped, reason)?;
        }
        if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    Ok(())
}

#[doc(hidden)]
pub fn set_account_status(
    tx: &mut Tx,
    request: &v1::SetAccountStatusRequest,
    evidence: Option<ReconnectEvidence>,
) -> Decision {
    let wanted: Status = enum_field("status", request.status)?;
    let drain: AccountDrainPolicy = enum_field("drain_policy", request.drain_policy)?;
    let entity = request.account_id.clone();
    let mut account = tx
        .get::<v1::Account>(&entity)
        .cloned()
        .filter(|account| account.harness_key == request.harness_id)
        .ok_or_else(not_found)?;
    let current = account_status(&account).ok_or_else(invalid)?;
    if wanted == Status::AccountStatusActive && account.sign_in_required.is_some() {
        match current {
            Status::AccountStatusActive
            | Status::AccountStatusCooldown
            | Status::AccountStatusDisconnected => {
                return reconnect::activate_rejected(tx, &entity, account, current, evidence);
            }
            Status::AccountStatusDraining | Status::AccountStatusDisabled => {
                account = reconnect::lift_if_confirmed(tx, &entity, evidence.as_ref())?;
            }
        }
    }
    let pins: Vec<String> = tx
        .rows::<v1::Pin>()
        .values()
        .filter(|pin| pin.account_key == entity)
        .map(|pin| pin.agent_id.clone())
        .collect();
    let healthy = account_health_admits(&account);
    match (current, wanted) {
        (Status::AccountStatusDisconnected, Status::AccountStatusActive) => {
            return reconnect::reconnect(tx, &entity, account, evidence);
        }
        (Status::AccountStatusDisconnected, _) => return Err(issue(IssueCode::GateBlocked)),
        (
            Status::AccountStatusActive
            | Status::AccountStatusCooldown
            | Status::AccountStatusDraining,
            Status::AccountStatusDraining,
        ) => match drain {
            AccountDrainPolicy::AccountDrainKeepPins => {
                if current == Status::AccountStatusDraining {
                    return Err(issue(IssueCode::GateBlocked));
                }
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = None;
            }
            AccountDrainPolicy::AccountDrainForceMigratePins => {
                ensure_pins_movable(tx, &pins)?;
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = None;
                let rev = bump(&mut account.r#ref);
                let result = account.r#ref.clone();
                tx.put(account);
                let reason = format!("force_drain:{}", tx.request_id.unwrap_or_default());
                force_migrate_pins(tx, pins, &reason)?;
                return Ok(Accepted::completed(rev, result));
            }
        },
        (
            Status::AccountStatusDraining | Status::AccountStatusDisabled,
            Status::AccountStatusActive,
        ) => {
            if !healthy {
                return Err(issue(IssueCode::GateBlocked));
            }
            account.status = Some(Status::AccountStatusActive as i32);
            account.pending_status = None;
        }
        (_, Status::AccountStatusDisabled) => {
            let reservations = in_flight_reservations(tx, &entity);
            if !pins.is_empty() || reservations > 0 {
                return Err(
                    issue(IssueCode::GateBlocked).with_count(pins.len() as u64 + reservations)
                );
            }
            account.status = Some(Status::AccountStatusDisabled as i32);
            account.pending_status = None;
        }
        (_, Status::AccountStatusDisconnected) => match drain {
            AccountDrainPolicy::AccountDrainKeepPins => {
                if pins.is_empty() && in_flight_reservations(tx, &entity) == 0 {
                    account.status = Some(Status::AccountStatusDisconnected as i32);
                    account.pending_status = None;
                } else {
                    account.status = Some(Status::AccountStatusDraining as i32);
                    account.pending_status = Some(Status::AccountStatusDisconnected as i32);
                }
            }
            AccountDrainPolicy::AccountDrainForceMigratePins => {
                ensure_pins_movable(tx, &pins)?;
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = Some(Status::AccountStatusDisconnected as i32);
                let rev = bump(&mut account.r#ref);
                tx.put(account);
                let reason = format!("force_disconnect:{}", tx.request_id.unwrap_or_default());
                force_migrate_pins(tx, pins, &reason)?;
                complete_pending_disconnect(tx, &entity)?;
                let final_rev = tx
                    .get::<v1::Account>(&entity)
                    .map(|a| revision(&a.r#ref))
                    .unwrap_or(rev);
                let result = tx.get::<v1::Account>(&entity).and_then(|a| a.r#ref.clone());
                return Ok(Accepted::completed(final_rev, result));
            }
        },
        (_, Status::AccountStatusCooldown) | (_, _) => return Err(issue(IssueCode::GateBlocked)),
    }
    // A login that is still rejected gives nobody a place to run.
    let opened = wanted == Status::AccountStatusActive && account.sign_in_required.is_none();
    let rev = bump(&mut account.r#ref);
    let result = account.r#ref.clone();
    tx.put(account);
    if opened {
        blockers::account_freed(tx, &entity, None);
    }
    Ok(Accepted::completed(rev, result))
}
