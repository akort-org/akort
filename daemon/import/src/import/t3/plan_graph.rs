// SPDX-License-Identifier: AGPL-3.0-only
//! Pure shaping of a raw plan into importable nodes, edges and findings.
#![allow(dead_code)]

use super::plan::RawPlan;
use crate::import::umcode::AgentSlot;

pub(super) struct ShapedPlan;

pub(super) fn shape_plan(
    raw: RawPlan,
    done_agent: &dyn Fn(&str) -> Option<AgentSlot>,
    limit: usize,
) -> ShapedPlan {
    let _ = (raw, done_agent, limit);
    unimplemented!("shape_plan")
}
