use akort_proto::v1;

use super::pending_route::{PARKED_SWITCH_REF_KIND, unbind_parked_switch_cards};
use crate::capacity::{InFlight, now_ms};
use crate::clock::ts;
use crate::routing::governance::{
    self, ApprovalRequester, ChainEntry, DispatchKind, GovernanceDecision, GovernanceInput,
};
use crate::spawn_admission::governance_rejection;
use crate::state::DaemonState;
use crate::storage::Tx;

pub(super) fn dispatch_endpoint_fingerprint(
    state: &DaemonState,
    route: &v1::RouteTarget,
    account_key: &str,
) -> Option<String> {
    if route.harness_key != governance::LOCAL_V1_ADAPTER {
        return None;
    }
    state
        .internal
        .accounts
        .get(account_key)
        .and_then(|meta| meta.endpoint.as_ref())
        .map(governance::endpoint_fingerprint)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_dispatch_governance(
    tx: &mut Tx,
    kind: DispatchKind,
    mission_id: &str,
    requester_agent_id: &str,
    role_key: &str,
    route: &v1::RouteTarget,
    account_key: &str,
    chain_entry: ChainEntry,
    standard_primary_model: Option<&str>,
    existing_pin: bool,
) -> Result<GovernanceDecision, crate::error::Rejection> {
    let now = now_ms(tx);
    let fingerprint = dispatch_endpoint_fingerprint(tx.state(), route, account_key);
    let input = GovernanceInput {
        kind,
        requester: ApprovalRequester {
            mission_id,
            agent_id: requester_agent_id,
        },
        role: role_key,
        route,
        adapter_key: &route.harness_key,
        dispatch_account_key: account_key,
        endpoint_fingerprint: fingerprint.as_deref(),
        chain_entry,
        standard_primary_model,
    };
    if existing_pin {
        let live = governance::DispatchLiveState {
            state: tx.state(),
            now_ms: now,
        };
        governance::evaluate(tx.sql, &input, &live, now).map_err(governance_rejection)
    } else {
        let in_flight = InFlight::read(tx, requester_agent_id)?;
        let live = governance::DaemonLiveState {
            state: tx.state(),
            in_flight: &in_flight,
            now_ms: now,
        };
        governance::evaluate(tx.sql, &input, &live, now).map_err(governance_rejection)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_model_approval_request(
    tx: &mut Tx,
    agent_id: &str,
    mission_id: &str,
    role_key: &str,
    approval_id: &str,
    tuple: &governance::ApprovalTuple,
    primary_model: &str,
) {
    let binding = v1::ModelApprovalBinding {
        route_spec: tuple.route_spec().to_owned(),
        selected_model: tuple.selected_model().to_owned(),
        reasoning_effort: tuple.reasoning_effort().to_owned(),
        account_id: tuple.account_id().to_owned(),
        account_generation: tuple.account_generation(),
        policy_revision: tuple.policy_revision(),
        role_key: role_key.to_owned(),
    };
    unbind_parked_switch_cards(tx, agent_id, Some(approval_id));
    // F571: the card owns the switch parked with it, so only its own decision ever applies that switch.
    let route_ref = match tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.pending_route.as_ref())
    {
        Some(pending) => tx.make_ref(PARKED_SWITCH_REF_KIND, &pending.command_id, 1),
        None => tx.make_ref("environments", tx.env, 1),
    };
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", approval_id, 1)),
        source_id: agent_id.to_owned(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        route_ref: Some(route_ref),
        blocking: true,
        created_at: Some(ts(tx.now)),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: role_key.to_owned(),
                primary_model: primary_model.to_owned(),
                binding: Some(binding),
            },
        )),
        resolution: None,
        source_mission_id: Some(mission_id.to_owned()),
        source_mission_title: None,
        source_agent_title: None,
        source_agent_role: Some(role_key.to_owned()),
    });
}
