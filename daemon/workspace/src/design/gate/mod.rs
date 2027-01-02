// SPDX-License-Identifier: AGPL-3.0-only
//! The `DesignGate` admission check shared by `RunReady`, `AdoptAgent` and MCP `Implement`.

mod agent_attach;
mod check;
mod cleanup;
mod commands;
mod decide;
mod folders;
mod implement;
mod list;
mod native;
mod pass;
mod read;
mod revocation;
mod roots;
mod scope;
mod snapshot;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use akort_proto::v1::event::Change;
use rusqlite::params;

use self::revocation::read_waiver_revocation;
use crate::error::{Rejection, invalid, issue, not_found};
use crate::state::{DaemonState, DesignBinding, DesignDecision, NodeMeta};
use crate::storage::Tx;

pub use self::agent_attach::{design_gate_hint, roots_in_use};
pub use self::check::{
    check_design_gate, check_design_gate_for_adopt, check_design_gate_for_grant, design_gate_open,
    verify_design_gate,
};
pub use self::cleanup::cleanup_compacted_node_meta;
pub use self::commands::{
    AdmittedDesignAttachment, DesignSource, VerifiedDesign, approve_design_command, attach_design,
    attach_design_command, command_node_and_mission, design_capture_blocked, revise_design_command,
    waive_design_gate_command,
};
pub use self::decide::{approve_design, revise_design, waive_design_gate};
pub use self::implement::check_design_gate_for_implement;
pub use self::list::{UncheckedGateList, list_design_gates};
#[doc(hidden)]
pub use self::native::NativeBindingMeta;
pub use self::pass::{WitnessCheck, WitnessPass};
pub use self::read::{
    UncheckedDesignGate, canonical_design_gate_target, design_gate_read_scope, get_design_gate,
};
pub use self::roots::record_workspace_roots;
pub use self::scope::{UI_GLOBS, is_ui_path, is_ui_scope, scope_covers};
pub use crate::authz::agent_may_attach;

pub(crate) fn bound<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a DesignBinding> {
    state
        .internal
        .node_design_adoption
        .get(node_id)
        .and_then(|entry| entry.design_bound.as_ref())
}

/// The rejection carries only a code, so the log keeps the cause.
fn sql_failed(error: rusqlite::Error) -> Rejection {
    tracing::warn!(code = "design_ledger", %error, "design gate query failed");
    issue(IssueCode::Unsupported)
}

fn sql_revision(revision: u64) -> Result<i64, Rejection> {
    i64::try_from(revision).map_err(|_| invalid())
}

fn gate_state(decision: DesignDecision) -> &'static str {
    match decision {
        DesignDecision::Pending => "pending",
        DesignDecision::Approved => "approved",
        DesignDecision::Revise => "revise",
        DesignDecision::Waived => "waived",
    }
}

fn node_meta(tx: &Tx, node_id: &str) -> Result<(v1::PlanNode, NodeMeta), Rejection> {
    let node = tx
        .get::<v1::PlanNode>(node_id)
        .cloned()
        .ok_or_else(not_found)?;
    let meta = tx
        .internal_ref()
        .nodes
        .get(node_id)
        .cloned()
        .ok_or_else(not_found)?;
    Ok((node, meta))
}

fn next_revision(tx: &Tx, mission_id: &str, node_id: &str) -> Result<u64, Rejection> {
    let latest: Option<i64> = tx
        .sql
        .query_row(
            "SELECT MAX(revision) FROM design_approvals WHERE plan_id = ?1 AND node_id = ?2",
            params![mission_id, node_id],
            |row| row.get(0),
        )
        .map_err(sql_failed)?;
    let sql_max = u64::try_from(latest.unwrap_or(0)).map_err(|_| issue(IssueCode::Unsupported))?;
    let rev_max = read_waiver_revocation(tx.sql, mission_id, node_id)
        .map_err(sql_failed)?
        .map_or(0, |revocation| revocation.revision);
    Ok(sql_max.max(rev_max) + 1)
}

/// The one place that changes a binding, and the only one that announces it.
fn bind(tx: &mut Tx, node_id: &str, binding: DesignBinding) {
    let changed = tx.make_ref("design_gates", node_id, binding.revision);
    tx.internal()
        .node_design_adoption
        .entry(node_id.to_owned())
        .or_default()
        .design_bound = Some(binding);
    tx.emit(Change::Invalidated(changed));
}
