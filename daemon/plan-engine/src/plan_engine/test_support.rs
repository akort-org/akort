use akort_proto::v1;

use crate::error::Rejection;
use crate::state::DaemonState;
use crate::storage::{Decision, Tx};

#[doc(hidden)]
pub fn live_node(tx: &Tx, node_id: &str) -> Result<v1::PlanNode, Rejection> {
    super::live_node(tx, node_id)
}

#[doc(hidden)]
pub fn adopt_epoch_key(node_id: &str) -> String {
    super::adopt_epoch_key(node_id)
}

#[doc(hidden)]
pub fn mission_owner_stamp(state: &DaemonState, mission_id: &str) -> String {
    super::mission_owner_stamp(state, mission_id)
}

#[doc(hidden)]
pub fn clear_adoption_baseline(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    super::clear_adoption_baseline(tx, node_id)
}

#[doc(hidden)]
pub fn lock_key(repo_id: &str, path: &str) -> String {
    super::lock_key(repo_id, path)
}

#[doc(hidden)]
pub fn link_pr(tx: &mut Tx, request: &v1::LinkPrRequest) -> Decision {
    super::link_pr(tx, request)
}

#[doc(hidden)]
pub fn release_files(tx: &mut Tx, request: &v1::ReleaseFilesRequest) -> Decision {
    super::release_files(tx, request)
}

#[doc(hidden)]
pub fn contract_id(mission_id: &str, name: &str) -> String {
    super::contracts::contract_id(mission_id, name)
}

#[doc(hidden)]
pub fn enforced_baseline(tx: &Tx, lane_id: &str) -> Result<Option<String>, Rejection> {
    super::verify::enforced_baseline(tx, lane_id)
}
