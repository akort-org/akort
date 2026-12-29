// SPDX-License-Identifier: AGPL-3.0-only
//! Reads the active fork plan of a root thread.
#![allow(dead_code)]

use super::fork_db::ForkShape;
use super::reader::{ReadError, Reader};

/// Plan rows as stored: nodes, edges, decisions and findings.
pub(super) struct RawPlan;

pub(super) fn read_plan(
    fork: &Reader<'_>,
    shape: &ForkShape,
    top: &str,
) -> Result<Option<RawPlan>, ReadError> {
    let _ = (fork, shape, top);
    unimplemented!("read_plan")
}
