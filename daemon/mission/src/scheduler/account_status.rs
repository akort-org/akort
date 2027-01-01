use akort_proto::v1;
use akort_proto::v1::{AccountDrainPolicy, AccountLifecycleStatus as Status, IssueCode};

use super::forced_drain;
use super::pin::{complete_pending_disconnect, in_flight_reservations, turn_safe};
use super::reconnect;
use super::reconnect::ReconnectEvidence;
use crate::capacity::account_health_admits;
use crate::error::{invalid, issue, not_found};
use crate::mission::{blockers, bump, enum_field, revision};
use crate::state::account_status;
use crate::storage::{Accepted, Decision, Tx};

fn ensure_pins_turn_safe(tx: &Tx, pins: &[String]) -> Result<(), crate::error::Rejection> {
    let mut uncertain = 0u64;
    let mut first_uncertain = None;
    for agent_id in pins {
        if !turn_safe(tx, agent_id)? {
            uncertain += 1;
            if first_uncertain.is_none() {
                first_uncertain = tx.get::<v1::Agent>(agent_id).and_then(|a| a.r#ref.clone());
            }
        }
    }
    if uncertain > 0 {
        let mut rejection = issue(IssueCode::OwnershipUncertain).with_count(uncertain);
        if let Some(winner) = first_uncertain {
            rejection = rejection.with_winner(winner);
        }
        return Err(rejection);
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
    // Whatever is asked for now replaces a forced drain that still waits; `forced_drain::start` records a new one.
    if let Some(meta) = tx.internal().accounts.get_mut(&entity) {
        meta.drain_request = None;
    }
    let pins = forced_drain::pinned_to(tx, &entity);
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
                ensure_pins_turn_safe(tx, &pins)?;
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = None;
                let rev = bump(&mut account.r#ref);
                let result = account.r#ref.clone();
                tx.put(account);
                let reason = format!("force_drain:{}", tx.request_id.unwrap_or_default());
                let waiting = forced_drain::start(tx, &entity, pins, reason)?;
                let accepted = Accepted::completed(rev, result);
                return Ok(forced_drain::report_waiting(accepted, waiting));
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
                ensure_pins_turn_safe(tx, &pins)?;
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = Some(Status::AccountStatusDisconnected as i32);
                let rev = bump(&mut account.r#ref);
                tx.put(account);
                let reason = format!("force_disconnect:{}", tx.request_id.unwrap_or_default());
                let waiting = forced_drain::start(tx, &entity, pins, reason)?;
                complete_pending_disconnect(tx, &entity)?;
                let final_rev = tx
                    .get::<v1::Account>(&entity)
                    .map(|a| revision(&a.r#ref))
                    .unwrap_or(rev);
                let result = tx.get::<v1::Account>(&entity).and_then(|a| a.r#ref.clone());
                let accepted = Accepted::completed(final_rev, result);
                return Ok(forced_drain::report_waiting(accepted, waiting));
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
