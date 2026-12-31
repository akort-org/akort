// SPDX-License-Identifier: AGPL-3.0-only
//! Which agents may attach a design, what a blocked agent does next, and the folders that designs still need.

use std::collections::BTreeSet;
use std::path::PathBuf;

use akort_daemon_kernel::fsutil::strip_windows_verbatim;
use akort_proto::v1;
use rusqlite::{OptionalExtension, params};

use super::native::read_native_binding;
use super::{sql_failed, sql_revision};
use crate::authz::{CanonicalRole, canonical_agent_mission, coordinator_scopes_node};
use crate::error::{Rejection, unsupported};
use crate::state::DaemonState;
use crate::storage::Tx;

#[cfg(test)]
mod tests;

/// Root: any live step of its mission. Sub-coordinator and Lead: their subtree. Implementer: a live step it owns.
pub fn agent_may_attach(
    state: &DaemonState,
    agent_id: &str,
    mission_id: &str,
    node: &v1::PlanNode,
) -> bool {
    let is_live = state
        .internal
        .nodes
        .get(&node.id)
        .is_some_and(|meta| meta.mission_id == mission_id && !meta.done);
    if !is_live || canonical_agent_mission(state, agent_id) != Some(mission_id) {
        return false;
    }
    let role = state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| CanonicalRole::parse(&agent.role_key));
    match role {
        Some(CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead) => {
            coordinator_scopes_node(state, agent_id, mission_id, &node.id)
        }
        Some(CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer) => {
            node.owner == agent_id
        }
        _ => false,
    }
}

/// The next step for an agent refused with blocker kind `design_gate`; `None` for other kinds.
pub fn design_gate_hint(blockers: &v1::Ref) -> Option<String> {
    (blockers.kind == "design_gate").then(|| {
        format!(
            "design_gate: {} needs a design that the owner has approved; attach one to the plan step with akort.attach_design, then wait for the owner's decision",
            blockers.id
        )
    })
}

/// Folders of the current designs on unfinished steps, which must not be removed. A folder that cannot be read is an error.
pub fn roots_in_use(tx: &Tx) -> Result<BTreeSet<PathBuf>, Rejection> {
    let internal = tx.internal_ref();
    let mut roots = BTreeSet::new();
    for (node_id, record) in &internal.node_design_adoption {
        // A skip, and an undone one without an earlier design, bind no design.
        let Some(binding) = record
            .design_bound
            .as_ref()
            .filter(|binding| binding.content_digest.is_some())
        else {
            continue;
        };
        let Some(meta) = internal.nodes.get(node_id).filter(|meta| !meta.done) else {
            continue;
        };
        let kind: Option<String> = tx
            .sql
            .query_row(
                "SELECT artifact_kind FROM design_approvals
                 WHERE plan_id = ?1 AND node_id = ?2 AND revision = ?3",
                params![meta.mission_id, node_id, sql_revision(binding.revision)?],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(sql_failed)?
            .flatten();
        match kind.as_deref() {
            Some("external_fig") => continue,
            Some("akort_design") => {}
            _ => return Err(root_unknown(node_id, "the ledger has no such design")),
        }
        let native = read_native_binding(tx.sql, &meta.mission_id, node_id, binding.revision)
            .map_err(sql_failed)?
            .ok_or_else(|| root_unknown(node_id, "its source is missing or unreadable"))?;
        roots.insert(strip_windows_verbatim(&native.root));
    }
    Ok(roots)
}

fn root_unknown(node_id: &str, reason: &str) -> Rejection {
    tracing::warn!(
        code = "design_root_unknown",
        node_id,
        reason,
        "cannot tell which folder the design of this step needs"
    );
    unsupported()
}
