// SPDX-License-Identifier: AGPL-3.0-only
//! Writes the child agents of an imported tree.
#![allow(dead_code)]

use akort_proto::v1;

use crate::error::Rejection;
use crate::import::umcode::LoadedTree;
use crate::storage::Tx;

/// Ids of the rows a tree hangs on; `child_ids` follows `LoadedTree::agents`.
pub(super) struct Placed {
    pub mission_id: String,
    pub root_id: String,
    pub child_ids: Vec<String>,
}

pub(super) fn put_agents(
    tx: &mut Tx,
    at: &Placed,
    tree: &LoadedTree,
    created: &mut Vec<v1::Ref>,
) -> Result<(), Rejection> {
    let _ = (tx, at, tree, created);
    unimplemented!("put_agents")
}
