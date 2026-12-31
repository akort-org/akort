use akort_daemon_kernel::session::SessionKey;
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::waves;
use crate::error::issue;
use crate::ledger::revision;
use crate::scheduler;
use crate::state::ref_id;
use crate::storage::Tx;

/// Stop released the pin: a restart re-pins on the policy primary, else the last route the agent was moved to.
pub(super) fn repin_after_stop(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    if tx.get::<v1::Pin>(agent_id).is_some() {
        return Ok(());
    }
    let meta = tx.internal_ref().agents.get(agent_id);
    if meta.is_some_and(|meta| meta.spawn_route.is_some()) {
        tracing::debug!(%agent_id, "not re-pinned: the spawn's own route decision is still open");
        return Ok(());
    }
    if let Some(account) = scheduler::credential::held_account(tx, agent_id) {
        tracing::info!(%agent_id, %account, "not re-pinned: the credential hold decides the agent's route");
        return Ok(());
    }
    let Some(route) = repin_route(tx, agent_id) else {
        return Ok(());
    };
    scheduler::pin_initial_route(tx, agent_id, &route).map(drop)
}

/// The route `repin_after_stop` installs; `None` for an agent that never had one.
pub(super) fn repin_route(tx: &Tx, agent_id: &str) -> Option<v1::RouteTarget> {
    let last_route = || {
        tx.rows::<v1::RouteEvent>()
            .values()
            .filter(|event| event.agent_id == agent_id && event.to_route.is_some())
            .max_by_key(|event| {
                (
                    event.pin_generation,
                    revision(&event.r#ref),
                    ref_id(&event.r#ref),
                )
            })
            .and_then(|event| event.to_route.clone())
    };
    scheduler::policy_primary(tx.state(), agent_id).or_else(last_route)
}

/// Whether `agent_id` is an Owner-resumed agent still without its re-pin; the first installed pin retires the marker.
pub(super) fn awaiting_repin(tx: &mut Tx, agent_id: &str) -> bool {
    let pinned = tx.get::<v1::Pin>(agent_id).is_some();
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return false;
    };
    if pinned {
        meta.awaiting_repin = false;
    }
    meta.awaiting_repin
}

/// True while any session of `agent_id`, on any route or account, is in `recovery_hold`: its turn may still run,
/// so only the Owner's ResumeAgent may let new work start.
pub(crate) fn agent_session_held(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    crate::harness::session_store::agent_has_session_recovery_hold(tx, agent_id)
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// True while `agent_id`'s claims must stay pending: a durable `AgentMeta.hold` of any reason, or a session `recovery_hold`.
pub(crate) fn agent_dispatch_held(
    tx: &Tx,
    agent_id: &str,
) -> Result<bool, crate::error::Rejection> {
    crate::harness::session_store::agent_has_recovery_hold(tx, agent_id)
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// What the runner's recovery transition did for an agent's held sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldRecovery {
    /// No session of the agent is held any more.
    Released,
    /// Exit, effects or a retire marker could not be proven; the agent stays held.
    StillHeld { reason: String },
}

/// Whether the Owner's request for `hold_id` still authorizes acting on `key`: the request is recorded, `key` is in
/// `recovery_hold` as exactly that instance, and no Stop or Pause came since. Read in the tx that acts on it.
pub fn owner_recovery_authorized(
    tx: &Tx,
    key: &SessionKey,
    hold_id: u64,
) -> Result<bool, crate::error::Rejection> {
    use crate::harness::session_store::{HandleState, load, session_hold_id};
    let requested = tx
        .internal_ref()
        .agents
        .get(&key.agent_id)
        .is_some_and(|meta| {
            meta.owner_recovery
                .iter()
                .any(|request| request.hold_id == hold_id)
        });
    if !requested
        || session_hold_id(tx, key) != Some(hold_id)
        || !waves::wake_deliverable(tx, &key.agent_id)
    {
        return Ok(false);
    }
    let held = load(tx.sql, key).map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(held.is_some_and(|handle| handle.state == HandleState::RecoveryHold))
}

/// Claims the still-authorized request for `hold_id` for one recovery pass at a fresh epoch, superseding any earlier
/// pass's claim; `None` when nothing authorizes acting on `key`.
#[doc(hidden)]
pub fn claim_owner_recovery(
    tx: &mut Tx,
    key: &SessionKey,
    hold_id: u64,
) -> Result<Option<u64>, crate::error::Rejection> {
    if !owner_recovery_authorized(tx, key, hold_id)? {
        return Ok(None);
    }
    let Some(meta) = tx.internal().agents.get_mut(&key.agent_id) else {
        return Ok(None);
    };
    let epoch = crate::harness::session_store::mint_hold_id(meta);
    let request = meta
        .owner_recovery
        .iter_mut()
        .find(|request| request.hold_id == hold_id);
    Ok(request.map(|request| {
        request.claim = epoch;
        epoch
    }))
}

/// Whether the pass that claimed `hold_id`'s request at `epoch` may still act; a Stop or Pause dropped the request,
/// and a later pass re-claimed it at another epoch.
#[doc(hidden)]
pub fn owner_recovery_claimed(
    tx: &Tx,
    key: &SessionKey,
    hold_id: u64,
    epoch: u64,
) -> Result<bool, crate::error::Rejection> {
    let claimed = tx
        .internal_ref()
        .agents
        .get(&key.agent_id)
        .is_some_and(|meta| {
            meta.owner_recovery
                .iter()
                .any(|request| request.hold_id == hold_id && request.claim == epoch)
        });
    Ok(claimed && owner_recovery_authorized(tx, key, hold_id)?)
}

/// Stop and Pause supersede every Owner recovery request of `agent_id`: a later recovery needs a fresh Owner decision.
pub(super) fn drop_owner_recovery(tx: &mut Tx, agent_id: &str) {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.owner_recovery.clear();
    }
}

/// The held session instances of `agent_id` the Owner asked to recover, each with its hold id; none for a Stopped,
/// stopping or paused agent. A sample only: the releasing tx re-reads it through [`owner_recovery_authorized`].
pub fn owner_recovery_sessions(
    tx: &Tx,
    agent_id: &str,
) -> Result<Vec<(SessionKey, u64)>, crate::error::Rejection> {
    let held = crate::harness::session_store::list_for_agent(tx.sql, agent_id)
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let mut sessions = Vec::new();
    for handle in held {
        let Some(hold_id) = crate::harness::session_store::session_hold_id(tx, &handle.key) else {
            continue;
        };
        if owner_recovery_authorized(tx, &handle.key, hold_id)? {
            sessions.push((handle.key, hold_id));
        }
    }
    Ok(sessions)
}

/// Agents with at least one Owner-requested held session right now; requests whose hold instance is gone are dropped.
#[doc(hidden)]
pub fn owner_recovery_targets(tx: &mut Tx) -> Result<Vec<String>, crate::error::Rejection> {
    let orphaned = |meta: &crate::state::AgentMeta| {
        meta.owner_recovery.iter().any(|request| {
            !meta
                .session_holds
                .values()
                .any(|hold_id| *hold_id == request.hold_id)
        })
    };
    let (targets, stale): (Vec<String>, Vec<String>) = {
        let agents = &tx.internal_ref().agents;
        (
            agents
                .iter()
                .filter(|(_, meta)| !meta.owner_recovery.is_empty())
                .map(|(id, _)| id.clone())
                .collect(),
            agents
                .iter()
                .filter(|(_, meta)| orphaned(meta))
                .map(|(id, _)| id.clone())
                .collect(),
        )
    };
    for agent_id in stale {
        if let Some(meta) = tx.internal().agents.get_mut(&agent_id) {
            let holds: Vec<u64> = meta.session_holds.values().copied().collect();
            meta.owner_recovery
                .retain(|request| holds.contains(&request.hold_id));
        }
    }
    let mut live = Vec::new();
    for agent_id in targets {
        if !owner_recovery_sessions(tx, &agent_id)?.is_empty() {
            live.push(agent_id);
        }
    }
    Ok(live)
}
