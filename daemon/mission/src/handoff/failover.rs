//! A failover onto a session the agent left behind: only its sealed bearer is too old, and the delivery that follows
//! relaunches it with a new one. No restart is staged, so the message that waits for the failover is never closed.

use akort_proto::v1;
use akort_proto::v1::{ContextPolicy, IssueCode};

use super::{
    Route, Source, gate, holds_stale_bearer, in_paused_mission, restart_open, unsupported,
};
use crate::error::{Rejection, issue};
use crate::harness::session_store::turn_open_on;
use crate::storage::Tx;

/// Whether the failover `from → to` lands on another warm session that only its bearer makes unusable.
pub(super) fn relaunches_target(
    tx: &Tx,
    agent_id: &str,
    from: Route,
    to: Route,
    policy: ContextPolicy,
) -> Result<bool, Rejection> {
    let key = to.session_key(agent_id);
    Ok(policy != ContextPolicy::Fresh
        && key != from.session_key(agent_id)
        && holds_stale_bearer(tx, &key)?)
}

/// [`gate`] for a failover from the pin `from`. A target the next delivery relaunches may have messages waiting for it;
/// an open restart, a pause, or a turn that may still run on that session refuses it.
pub fn failover_gate(
    tx: &Tx,
    from: &v1::Pin,
    route: &v1::RouteTarget,
    account_key: &str,
    policy: ContextPolicy,
) -> Result<(), Rejection> {
    let agent_id = from.agent_id.as_str();
    let to = Route::new(route, account_key);
    if !relaunches_target(tx, agent_id, Route::of_pin(from), to, policy)? {
        let source = Some(Source::Installed(from));
        return gate(tx, agent_id, source, route, account_key, policy, false);
    }
    let busy = turn_open_on(tx, &to.session_key(agent_id)).map_err(|error| {
        tracing::error!(%agent_id, account_id = %account_key, %error, "a failover target's open turn cannot be read");
        unsupported()
    })?;
    if busy || restart_open(tx, agent_id)? {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    match in_paused_mission(tx, agent_id) {
        true => Err(issue(IssueCode::GateBlocked)),
        false => Ok(()),
    }
}
