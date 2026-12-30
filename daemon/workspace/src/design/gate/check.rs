// SPDX-License-Identifier: AGPL-3.0-only
//! Gate verdict from state and its confirmation against SQL.

use akort_proto::v1;
use akort_proto::v1::PlanNodeKind;
use rusqlite::{OptionalExtension, params};

use super::native::{NativeAttachment, Runner, check_native_source};
use super::pass::{WitnessCheck, WitnessPass};
use super::revocation::read_waiver_revocation;
use super::scope::{in_ui_scope, is_ui_scope};
use super::{bound, gate_state, sql_failed};
use crate::error::{Rejection, gate_blocked};
use crate::state::{DaemonState, DesignBinding, DesignDecision};
use crate::storage::Tx;

fn binding_open(binding: &DesignBinding, node: &v1::PlanNode) -> bool {
    binding_open_at(binding, node.structural_revision)
}

fn binding_open_at(binding: &DesignBinding, revision: u64) -> bool {
    binding.node_revision == revision
        && match binding.decision {
            DesignDecision::Approved => binding.content_digest.is_some(),
            DesignDecision::Waived => true,
            DesignDecision::Pending | DesignDecision::Revise => false,
        }
}

fn is_hotfix(node: &v1::PlanNode) -> bool {
    node.kind == Some(PlanNodeKind::Hotfix as i32)
}

/// The gate verdict from state alone; `extra_paths` adds paths beyond the node's own locks (adopt's dirty files).
pub fn design_gate_open(state: &DaemonState, node: &v1::PlanNode, extra_paths: &[String]) -> bool {
    if is_hotfix(node) {
        return true;
    }
    bound(state, &node.id).is_some_and(|binding| binding_open(binding, node))
        || !in_ui_scope(state, node, extra_paths)
}

/// `GrantFiles` on a RUNNING lane: UI-expanding `new_scopes` need an approval or waiver bound to `resulting_revision`; only a hotfix skips it.
pub fn check_design_gate_for_grant(
    tx: &Tx,
    node: &v1::PlanNode,
    new_scopes: &[String],
    resulting_revision: u64,
) -> Result<(), Rejection> {
    let running = tx
        .internal_ref()
        .nodes
        .get(&node.id)
        .is_some_and(|meta| meta.running);
    if !running || is_hotfix(node) || !new_scopes.iter().any(|scope| is_ui_scope(scope)) {
        return Ok(());
    }
    let open = bound(tx.state(), &node.id)
        .is_some_and(|binding| binding_open_at(binding, resulting_revision));
    if !open {
        return Err(gate_blocked(
            tx.make_ref("design_gate", &node.id, node.revision),
            1,
        ));
    }
    let check = confirm_binding(tx, node, None, &mut WitnessPass::default())?;
    require_unchanged(tx, node, check)
}

/// Admission check for every way into implementation, for a request that checks one node.
pub fn check_design_gate(
    tx: &Tx,
    node: &v1::PlanNode,
    extra_paths: &[String],
) -> Result<(), Rejection> {
    let check = verify_design_gate(tx, node, extra_paths, &mut WitnessPass::default())?;
    require_unchanged(tx, node, check)
}

/// [`check_design_gate`] for `agent_id`, who takes `node` over and does not own it yet.
pub fn check_design_gate_for_adopt(
    tx: &Tx,
    node: &v1::PlanNode,
    agent_id: &str,
    extra_paths: &[String],
) -> Result<(), Rejection> {
    let runner = Runner::Agent(agent_id);
    check_design_gate_as(tx, node, runner, extra_paths, &mut WitnessPass::default())
}

pub(super) fn check_design_gate_as(
    tx: &Tx,
    node: &v1::PlanNode,
    runner: Runner<'_>,
    extra_paths: &[String],
    pass: &mut WitnessPass,
) -> Result<(), Rejection> {
    let check = verify_as(tx, node, Some(runner), extra_paths, pass)?;
    require_unchanged(tx, node, check)
}

fn require_unchanged(tx: &Tx, node: &v1::PlanNode, check: WitnessCheck) -> Result<(), Rejection> {
    if check.opens_gate(&node.id) {
        Ok(())
    } else {
        Err(gate_blocked(
            tx.make_ref("design_gate", &node.id, node.revision),
            1,
        ))
    }
}

/// `GATE_BLOCKED` when the ledger closes the gate; otherwise what the design files say, and only `Unchanged` opens it.
pub fn verify_design_gate(
    tx: &Tx,
    node: &v1::PlanNode,
    extra_paths: &[String],
    pass: &mut WitnessPass,
) -> Result<WitnessCheck, Rejection> {
    verify_as(tx, node, None, extra_paths, pass)
}

/// Without a `runner` it is the node's owner, or its mission while it has none.
fn verify_as(
    tx: &Tx,
    node: &v1::PlanNode,
    runner: Option<Runner<'_>>,
    extra_paths: &[String],
    pass: &mut WitnessPass,
) -> Result<WitnessCheck, Rejection> {
    let blocked = || gate_blocked(tx.make_ref("design_gate", &node.id, node.revision), 1);
    if !design_gate_open(tx.state(), node, extra_paths) {
        return Err(blocked());
    }
    if is_hotfix(node) {
        return Ok(WitnessCheck::Unchanged);
    }
    confirm_binding(tx, node, runner, pass)
}

/// Confirms the mirrored binding against revocation state, the latest `design_approvals` row and, last, the design files.
fn confirm_binding(
    tx: &Tx,
    node: &v1::PlanNode,
    runner: Option<Runner<'_>>,
    pass: &mut WitnessPass,
) -> Result<WitnessCheck, Rejection> {
    let blocked = || gate_blocked(tx.make_ref("design_gate", &node.id, node.revision), 1);
    let Some(meta) = tx.internal_ref().nodes.get(&node.id) else {
        return Err(blocked());
    };
    let Some(binding) = bound(tx.state(), &node.id) else {
        return Ok(WitnessCheck::Unchanged);
    };
    if let Some(revocation) =
        read_waiver_revocation(tx.sql, &meta.mission_id, &node.id).map_err(sql_failed)?
        && revocation.revision >= binding.revision
    {
        return Err(blocked());
    }
    type ConfirmRow = (i64, String, Option<String>, Option<String>, Option<String>);
    let row: Option<ConfirmRow> = tx
        .sql
        .query_row(
            "SELECT revision, gate_state, artifact_kind, artifact_ref, content_digest FROM design_approvals
             WHERE plan_id = ?1 AND node_id = ?2 ORDER BY revision DESC LIMIT 1",
            params![meta.mission_id, node.id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(sql_failed)?;
    let Some((revision, state, artifact_kind, artifact_ref, digest)) = row else {
        return Err(blocked());
    };
    let confirmed = u64::try_from(revision).ok() == Some(binding.revision)
        && state == gate_state(binding.decision)
        && digest == binding.content_digest;
    if !confirmed {
        return Err(blocked());
    }
    check_native_source(
        tx,
        &NativeAttachment {
            plan_id: &meta.mission_id,
            node_id: &node.id,
            runner: runner.unwrap_or_else(|| Runner::of_node(node, &meta.mission_id)),
            revision: binding.revision,
            artifact_kind: artifact_kind.as_deref(),
            artifact_ref: artifact_ref.as_deref(),
            expected_digest: digest.as_deref(),
        },
        pass,
    )
}
