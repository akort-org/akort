use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::AgentState;
#[cfg(any(test, feature = "test-support"))]
use akort_proto::v1::IssueCode;
#[cfg(any(test, feature = "test-support"))]
use prost::Message;

use super::credential::held_account;
#[cfg(any(test, feature = "test-support"))]
use super::dispatch_governance::dispatch_endpoint_fingerprint;
use super::pending_route::parked_switch_card;
use super::spawn::{RouteSource, lacks_account, route_source};
#[cfg(any(test, feature = "test-support"))]
use crate::capacity::{InFlight, now_ms};
#[cfg(any(test, feature = "test-support"))]
use crate::error::issue;
#[cfg(any(test, feature = "test-support"))]
use crate::mission::mission_of_agent;
use crate::mission::start_gate::fenced;
#[cfg(any(test, feature = "test-support"))]
use crate::mission::start_gate::{Start, start_waits};
use crate::routing::governance;
#[cfg(any(test, feature = "test-support"))]
use crate::routing::governance::{ApprovalRequester, ChainEntry, DispatchKind, GovernanceInput};
#[cfg(any(test, feature = "test-support"))]
use crate::spawn_admission::governance_rejection;
use crate::state::{AgentMeta, agent_state};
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
/// and no pin at all. Those with an open spawn route or a credential hold wait for any account. Oldest first; an
/// agent behind the fence is left out, because no retry may change it.
pub(crate) fn waiting_on_account(tx: &Tx, account_key: &str) -> Vec<String> {
    let with_items = crate::mission::delivery::agents_with_waiting_items(tx);
    let waits = |agent_id: &str, meta: &AgentMeta| {
        let parked = meta.pending_route.as_ref();
        let state = tx.get::<v1::Agent>(agent_id).and_then(agent_state);
        let queued = state == Some(AgentState::Queued);
        let on_pin = match tx.get::<v1::Pin>(agent_id) {
            Some(pin) => queued && pin.account_key == account_key,
            None => with_items.contains(agent_id),
        };
        parked.is_some_and(|parked| parked.account_key.as_deref() == Some(account_key))
            || on_pin
            || meta.spawn_route.is_some()
            || held_account(tx, agent_id).is_some()
    };
    let agents = tx.internal_ref().agents.iter();
    let mut waiting: Vec<(u64, &String)> = agents
        .filter(|(agent_id, meta)| waits(agent_id, meta) && !fenced(tx, agent_id))
        .map(|(agent_id, meta)| (meta.ordinal, agent_id))
        .collect();
    waiting.sort();
    waiting.into_iter().map(|(_, id)| id.clone()).collect()
}

/// The route sources that had no free account for one waiting spawn; the ones behind it need not search again.
#[derive(Debug, Default)]
pub(crate) struct ExhaustedSources(BTreeSet<RouteSource>);

impl ExhaustedSources {
    /// Never true for an agent without a spawn route.
    pub(crate) fn covers(&self, tx: &Tx, agent_id: &str) -> bool {
        !self.0.is_empty()
            && route_source(tx, agent_id).is_some_and(|source| self.0.contains(&source))
    }

    /// Call after a retry of `agent_id`. A fence or a cross-family wait is the agent's own and exhausts nothing.
    pub(crate) fn note(&mut self, tx: &Tx, agent_id: &str) {
        let Some(source) = route_source(tx, agent_id) else {
            return;
        };
        match lacks_account(tx, agent_id) {
            Ok(true) => {
                self.0.insert(source);
            }
            Ok(false) => {}
            Err(error) => {
                tracing::error!(%agent_id, ?error, "a waiting spawn's route source cannot be judged")
            }
        }
    }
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
