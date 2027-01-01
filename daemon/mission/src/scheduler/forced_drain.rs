//! A forced drain: everyone pinned to the account moves to another one, or stops when nobody takes them. An agent that
//! is still bound to its pin moves later: until then the account keeps the request and finishes that work, and every
//! end of a claim or attempt wakes the outbox worker, whose next pass calls [`continue_forced_drains`].

use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus as Status, AgentState, IssueCode, RouteEventKind};

use super::accounts::pin_count;
use super::credential;
use super::pin::{complete_pending_disconnect, release_pin, turn_safe};
use super::rollover::rollover;
use super::unbound::unbound_from_pin;
use crate::error::{DaemonError, Rejection, issue};
use crate::harness::session_store::turn_fence;
use crate::mission::{completion, continue_pending_sends, mission_of_agent, refresh_mission};
use crate::state::{account_status, agent_state};
use crate::storage::{Accepted, Tx};

const NO_ACCOUNT_REASON: &str = "no account can run it";

pub(super) fn pinned_to(tx: &Tx, account: &str) -> Vec<String> {
    let pins = tx.rows::<v1::Pin>().values();
    pins.filter(|pin| pin.account_key == account)
        .map(|pin| pin.agent_id.clone())
        .collect()
}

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

/// Starts the drain of an account that is Draining already. Agents that are still bound keep it waiting, and the
/// command says how many; a turn that has not ended is the caller's to refuse.
pub(super) fn start(
    tx: &mut Tx,
    account: &str,
    pins: Vec<String>,
    reason: String,
) -> Result<u64, Rejection> {
    let waiting = migrate_all(tx, pins, &reason)?;
    if waiting > 0 {
        let meta = tx.internal().accounts.entry(account.to_owned());
        meta.or_default().drain_request = Some(reason);
    }
    Ok(waiting)
}

/// Names the agents a drain still waits for on the receipt of its command.
pub(super) fn report_waiting(accepted: Accepted, waiting: u64) -> Accepted {
    if waiting == 0 {
        return accepted;
    }
    let reason = format!(
        "{waiting} agent(s) still finish a delivery or a restart on this account. Each moves to another account when that ends."
    );
    let left = issue(IssueCode::GateBlocked).with_count(waiting);
    accepted.with_issue(left.with_reason(&reason).into_issue())
}

/// Moves everyone that may leave its pin; answers how many still may not.
fn migrate_all(tx: &mut Tx, pins: Vec<String>, reason: &str) -> Result<u64, Rejection> {
    let mut waiting = 0;
    for agent_id in pins {
        // A finished agent only loses its pin: it has ended already, and its next message finds a new route.
        if finished(tx, &agent_id) {
            release_pin(tx, &agent_id, RouteEventKind::Stopped, reason)?;
            continue;
        }
        if let Err(bound) = unbound_from_pin(tx, &agent_id)? {
            tracing::info!(code = "forced_migration_waits", %agent_id, ?bound, %reason, "the agent moves when its work on the drained account ends");
            waiting += 1;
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
    Ok(waiting)
}

/// Goes on with every forced drain that waits for an agent, before anything new is claimed. An agent whose turn is
/// still open, or whose ownership is not reconciled, waits for a later pass.
#[doc(hidden)]
pub fn continue_forced_drains(tx: &mut Tx) -> Result<(), Rejection> {
    let accounts = tx.internal_ref().accounts.iter();
    let drains: Vec<(String, String)> = accounts
        .filter_map(|(id, meta)| Some((id.clone(), meta.drain_request.clone()?)))
        .collect();
    for (account, reason) in drains {
        let status = tx.get::<v1::Account>(&account).and_then(account_status);
        if status == Some(Status::AccountStatusDraining) {
            let mut ready = Vec::new();
            for agent_id in pinned_to(tx, &account) {
                if finished(tx, &agent_id) || turn_safe(tx, &agent_id)? {
                    ready.push(agent_id);
                }
            }
            migrate_all(tx, ready, &reason)?;
            if pin_count(tx.state(), &account) > 0 {
                continue;
            }
            tracing::info!(code = "forced_drain_completed", account_id = %account, %reason, "nobody is pinned to the drained account any more");
            complete_pending_disconnect(tx, &account)?;
        }
        if let Some(meta) = tx.internal().accounts.get_mut(&account) {
            meta.drain_request = None;
        }
    }
    Ok(())
}
