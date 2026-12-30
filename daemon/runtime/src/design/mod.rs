// SPDX-License-Identifier: AGPL-3.0-only
//! The preview bridge, beside the design modules of the workspace crate.

pub mod akd_bridge;
pub mod preview;

pub(crate) use akort_daemon_workspace::design::{binary, engine};

pub(crate) mod gate {
    pub(crate) use crate::adopt_command::{AdmittedAdopt, adopt_agent_command};
    pub(crate) use crate::bound::design_gate::{admit_adopt_agent, admit_attach_design};
    pub(crate) use akort_daemon_workspace::design::gate::*;
}
