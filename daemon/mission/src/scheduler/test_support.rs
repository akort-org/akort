use akort_proto::v1::{self, ContextPolicy, RouteEventKind, RouteExecutionMode};

use crate::error::Rejection;
use crate::state::{DaemonState, PendingRouteSwitch};
use crate::storage::Tx;

#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn apply_manual_route_switch(
    tx: &mut Tx,
    agent_id: &str,
    target_route: v1::RouteTarget,
    account_key: &str,
    context_policy: ContextPolicy,
    mode: RouteExecutionMode,
    existing_pin: Option<&v1::Pin>,
    reason: &str,
) -> Result<v1::Pin, Rejection> {
    super::apply_manual_route_switch(
        tx,
        agent_id,
        target_route,
        account_key,
        context_policy,
        mode,
        existing_pin,
        reason,
    )
}

#[doc(hidden)]
pub fn pin_initial_route(
    tx: &mut Tx,
    agent_id: &str,
    route: &v1::RouteTarget,
) -> Result<v1::Pin, Rejection> {
    super::pin_initial_route(tx, agent_id, route)
}

#[doc(hidden)]
pub fn release_pin(
    tx: &mut Tx,
    agent_id: &str,
    kind: RouteEventKind,
    reason: &str,
) -> Result<(), Rejection> {
    super::release_pin(tx, agent_id, kind, reason)
}

#[doc(hidden)]
pub fn mission_active_agent_count(state: &DaemonState, mission_id: &str) -> u64 {
    super::mission_active_agent_count(state, mission_id)
}

#[doc(hidden)]
pub fn parked_route_for_approval(
    tx: &Tx,
    agent_id: &str,
    approval_id: &str,
    approved: bool,
) -> Option<PendingRouteSwitch> {
    super::parked_route_for_approval(tx, agent_id, approval_id, approved)
        .expect("readable parked route")
}

#[doc(hidden)]
pub fn on_route_landed(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    super::on_route_landed(tx, agent_id)
}
