// SPDX-License-Identifier: AGPL-3.0-only
//! Writes the todos, plan and pull request lanes of an imported tree.
#![allow(dead_code)]

use akort_proto::v1;

use super::tree::Placed;
use crate::import::umcode::{LoadedPr, LoadedTree};
use crate::storage::Tx;

pub(super) fn put_work(
    tx: &mut Tx,
    at: &Placed,
    tree: &LoadedTree,
    prs: &[&LoadedPr],
    created: &mut Vec<v1::Ref>,
) {
    let _ = (tx, at, tree, prs, created);
    unimplemented!("put_work")
}
