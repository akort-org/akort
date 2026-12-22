//! Launch side: which edges unlock, and what a launched lane owes to its `code_ready` prerequisites.
#![allow(dead_code)]

use std::collections::BTreeSet;

use akort_proto::v1;

use crate::error::Rejection;
use crate::state::DaemonState;
use crate::storage::Tx;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchKind {
    Launch,
    Late,
}

pub(crate) fn edge_unlocked(_state: &DaemonState, _edge: &v1::Edge) -> bool {
    false
}

pub(crate) fn record(_tx: &mut Tx, _node_id: &str, _kind: LaunchKind) -> Result<(), Rejection> {
    Ok(())
}

pub(crate) fn compaction_blockers(_state: &DaemonState, _ids: &BTreeSet<String>) -> u64 {
    0
}

pub(crate) fn on_compacted(_tx: &mut Tx, _ids: &BTreeSet<String>) -> Result<(), Rejection> {
    Ok(())
}
