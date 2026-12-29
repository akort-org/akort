// SPDX-License-Identifier: AGPL-3.0-only
//! MCP servers and preferences from Umcode JSON settings, imported only when proven plain.
#![allow(dead_code)]

use crate::import::snapshots::{MigrationPlan, MigrationProject};

pub(super) fn read_settings(
    bytes: Vec<u8>,
    is_settings: bool,
    projects: &[MigrationProject],
    plan: &mut MigrationPlan,
) {
    let _ = (bytes, is_settings, projects, plan);
    unimplemented!("read_settings")
}
