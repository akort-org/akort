//! Landing side: blockers for unsettled obligations, and the head a completion binds to.
#![allow(dead_code)]

use akort_proto::v1;

use super::{ContractBump, SpeculativeDep, command};
use crate::error::Rejection;
use crate::state::DaemonState;
use crate::storage::Tx;

pub(crate) fn has_obligations(_state: &DaemonState, _node_id: &str) -> bool {
    false
}

pub(crate) fn needs_local_tip(_state: &DaemonState, _node: &v1::PlanNode) -> bool {
    false
}

pub(crate) fn evidence_head<'a>(_state: &'a DaemonState, _node: &v1::PlanNode) -> Option<&'a str> {
    None
}

pub(crate) fn live_bumps(
    _state: &DaemonState,
    _node_id: &str,
    _dep: &SpeculativeDep,
) -> Vec<ContractBump> {
    Vec::new()
}

pub fn blockers(_state: &DaemonState, _env: &str, _node_id: &str) -> Vec<v1::Blocker> {
    Vec::new()
}

pub(crate) fn completion_head(
    _tx: &Tx,
    _node: &v1::PlanNode,
    _tip: &command::TipAdmission,
) -> Result<Option<String>, Rejection> {
    Ok(None)
}
