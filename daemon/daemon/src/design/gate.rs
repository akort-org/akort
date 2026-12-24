//! Design gate of the workspace crate, plus the admissions that need a daemon.

pub(crate) use crate::adopt_command::{AdmittedAdopt, adopt_agent_command};
pub(crate) use crate::bound::design_gate::{admit_adopt_agent, admit_attach_design};
pub(crate) use akort_daemon_workspace::design::gate::*;
pub use akort_daemon_workspace::design::gate::{
    DesignSource, UI_GLOBS, approve_design, attach_design, canonical_design_gate_target,
    check_design_gate, check_design_gate_for_grant, design_gate_open, design_gate_read_scope,
    get_design_gate, is_ui_path, is_ui_scope, revise_design, scope_covers, waive_design_gate,
};
