use akort_proto::v1;
use akort_proto::v1::AgentState;
#[cfg(any(test, feature = "test-support"))]
use akort_proto::v1::IssueCode;
#[cfg(any(test, feature = "test-support"))]
use prost::Message;

#[cfg(any(test, feature = "test-support"))]
use super::dispatch_governance::dispatch_endpoint_fingerprint;
use super::pending_route::parked_switch_card;
#[cfg(any(test, feature = "test-support"))]
use crate::capacity::{InFlight, now_ms};
#[cfg(any(test, feature = "test-support"))]
use crate::error::issue;
#[cfg(any(test, feature = "test-support"))]
use crate::mission::mission_of_agent;
#[cfg(any(test, feature = "test-support"))]
use crate::mission::start_gate::{Start, start_waits};
use crate::routing::governance;
#[cfg(any(test, feature = "test-support"))]
use crate::routing::governance::{ApprovalRequester, ChainEntry, DispatchKind, GovernanceInput};
#[cfg(any(test, feature = "test-support"))]
use crate::spawn_admission::governance_rejection;
use crate::state::agent_state;
use crate::storage::Tx;

fn harness_label(tx: &Tx, harness_key: &str) -> String {
    tx.get::<v1::Harness>(harness_key)
        .map(|harness| harness.label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| harness_key.to_owned())
}

pub(super) fn account_label(tx: &Tx, account_key: &str) -> String {
    tx.get::<v1::Account>(account_key)
        .map(|account| account.label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| account_key.to_owned())
}

/// Why no agent of the account's harness can run on it, whatever else changes.
pub(super) fn unsupported_binding_reason(tx: &Tx, account_key: &str, kind: &str) -> String {
    let label = account_label(tx, account_key);
    let harness_key = tx
        .get::<v1::Account>(account_key)
        .map_or("", |account| account.harness_key.as_str());
    let harness = harness_label(tx, harness_key);
    format!(
        "account {label} is reached through {kind}, which {harness} agents cannot use yet. Choose another account for this agent."
    )
}

/// Why an approved route waits for its account, and the owner action that retries it at once.
pub(super) fn account_wait_reason(
    tx: &Tx,
    account_key: &str,
    model: &str,
    reason: &governance::RejectReason,
) -> String {
    use governance::RejectReason as R;
    let label = account_label(tx, account_key);
    let state = match reason {
        R::HardCap => "has no quota left",
        R::AccountIneligible => "is disabled, busy or rate limited",
        R::EndpointChanged => "has no usable endpoint",
        R::AccountNotRegistered | R::FallbackOnly => "is not available",
        R::UnsupportedBinding { kind, .. } => {
            return unsupported_binding_reason(tx, account_key, kind);
        }
    };
    format!(
        "account {label} {state}. When it is available again, choose {model} on {label} for this agent to start it."
    )
}

/// The recorded decision on the agent's parked route, `None` while its card is open or no card holds it.
pub(crate) fn parked_decision(
    tx: &Tx,
    agent_id: &str,
) -> Result<Option<bool>, crate::error::Rejection> {
    Ok(parked_switch_card(tx, agent_id)?.and_then(|(_, decision)| decision))
}

/// The agents that wait for `account_key`: with a parked route on it, Queued on their pin, or with queued messages
/// and no pin at all.
pub(crate) fn waiting_on_account(tx: &Tx, account_key: &str) -> Vec<String> {
    let parked = tx.internal_ref().agents.iter().filter(|(_, meta)| {
        let pending = meta.pending_route.as_ref();
        pending.is_some_and(|pending| pending.account_key.as_deref() == Some(account_key))
    });
    let queued = tx.rows::<v1::Pin>().iter().filter(|(agent_id, pin)| {
        let agent = tx.get::<v1::Agent>(agent_id);
        pin.account_key == account_key && agent.and_then(agent_state) == Some(AgentState::Queued)
    });
    let unpinned = crate::mission::delivery::agents_with_waiting_items(tx)
        .into_iter()
        .filter(|agent_id| tx.get::<v1::Pin>(agent_id).is_none());
    let parked = parked.map(|(agent_id, _)| agent_id.clone());
    let waiting: std::collections::BTreeSet<String> = parked
        .chain(queued.map(|(agent_id, _)| agent_id.clone()))
        .chain(unpinned)
        .collect();
    waiting.into_iter().collect()
}

/// Test support: the agent's approved route is held although its account would take it now.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn held_route_fits(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    let agents = &tx.internal_ref().agents;
    let pending = agents.get(agent_id).and_then(|m| m.pending_route.as_ref());
    let (Some(pending), Some(agent)) = (pending, tx.get::<v1::Agent>(agent_id)) else {
        return Ok(false);
    };
    if parked_decision(tx, agent_id)? != Some(true)
        || start_waits(tx, agent_id, Start::Route)?.is_some()
    {
        return Ok(false);
    }
    let route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let account_key = pending.account_key.as_deref().unwrap_or_default();
    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    let fingerprint = dispatch_endpoint_fingerprint(tx.state(), &route, account_key);
    let input = GovernanceInput {
        kind: DispatchKind::SetAgentRoute,
        requester: ApprovalRequester {
            mission_id: &mission_id,
            agent_id,
        },
        role: &agent.role_key,
        route: &route,
        adapter_key: &route.harness_key,
        dispatch_account_key: account_key,
        endpoint_fingerprint: fingerprint.as_deref(),
        chain_entry: ChainEntry::Standard,
        standard_primary_model: None,
    };
    let in_flight = InFlight::read(tx, agent_id)?;
    let live = governance::DaemonLiveState {
        state: tx.state(),
        in_flight: &in_flight,
        now_ms: now_ms(tx),
    };
    governance::would_admit(tx.sql, &input, &live).map_err(governance_rejection)
}
