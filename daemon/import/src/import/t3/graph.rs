// SPDX-License-Identifier: AGPL-3.0-only
//! Pure agent tree building, capping and budget allocation.
#![allow(dead_code)]

use super::raw::{KeptAgent, RawGroup};

/// The agents of one top-level thread, parents first, with the counters of dropped rows.
pub(super) struct Forest;

pub(super) fn build(top: &str, group_root: &str, group: &RawGroup) -> Forest {
    let _ = (top, group_root, group);
    unimplemented!("build")
}

pub(super) fn cap(forest: &Forest, limit: usize) -> Vec<KeptAgent> {
    let _ = (forest, limit);
    unimplemented!("cap")
}

pub(super) fn allocate(demand: &[u32], budget: u32) -> Vec<u32> {
    let _ = (demand, budget);
    unimplemented!("allocate")
}
