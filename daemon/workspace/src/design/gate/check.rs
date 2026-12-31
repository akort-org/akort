// SPDX-License-Identifier: AGPL-3.0-only
//! Gate verdict from state and its confirmation against SQL.

use akort_proto::v1;
use akort_proto::v1::{DesignGateBlock, PlanNodeKind};

use super::folders::FolderView;
use super::native::{NativeAttachment, NativeBindingMeta, Runner, SourceClaim, source_claim};
use super::pass::{WitnessCheck, WitnessPass};
use super::read::GateRecord;
use super::scope::{in_ui_scope, is_ui_scope};
use super::{bound, gate_state, sql_failed};
use crate::error::{Rejection, gate_blocked};
use crate::state::{DaemonState, DesignBinding, DesignDecision};
use crate::storage::Tx;

pub(super) fn binding_open(binding: &DesignBinding, node: &v1::PlanNode) -> bool {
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

pub(super) fn is_hotfix(node: &v1::PlanNode) -> bool {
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
    let verdict = recorded_verdict(&GateLedger::of(tx), node, None).map_err(sql_failed)?;
    let check = check_files(tx, node, verdict, &mut WitnessPass::default())?;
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

fn verify_as(
    tx: &Tx,
    node: &v1::PlanNode,
    runner: Option<Runner<'_>>,
    extra_paths: &[String],
    pass: &mut WitnessPass,
) -> Result<WitnessCheck, Rejection> {
    let required = in_ui_scope(tx.state(), node, extra_paths);
    let verdict =
        ledger_verdict(&GateLedger::of(tx), node, runner, required).map_err(sql_failed)?;
    check_files(tx, node, verdict, pass)
}

fn check_files(
    tx: &Tx,
    node: &v1::PlanNode,
    verdict: LedgerVerdict,
    pass: &mut WitnessPass,
) -> Result<WitnessCheck, Rejection> {
    match verdict {
        LedgerVerdict::Open => Ok(WitnessCheck::Unchanged),
        LedgerVerdict::Closed(_) => Err(gate_blocked(
            tx.make_ref("design_gate", &node.id, node.revision),
            1,
        )),
        LedgerVerdict::NeedsFiles(source) => Ok(pass.check(&source.root, &source.witness)),
    }
}

pub(super) enum LedgerVerdict {
    Open,
    Closed(DesignGateBlock),
    /// Everything but the files themselves has been checked.
    NeedsFiles(NativeBindingMeta),
}

/// Where a verdict reads; what is `None` is read for the step, and only if the projection alone does not settle it.
pub(super) struct GateLedger<'a> {
    pub(super) state: &'a DaemonState,
    pub(super) sql: &'a rusqlite::Connection,
    pub(super) record: Option<&'a GateRecord>,
    pub(super) folders: Option<&'a FolderView>,
}

impl<'a> GateLedger<'a> {
    fn of(tx: &'a Tx<'_>) -> Self {
        Self {
            state: tx.state(),
            sql: tx.sql,
            record: None,
            folders: None,
        }
    }
}

/// The verdict of admission and of the gate list; `required`: the step's effective write scope holds UI files. Without a `runner` it is the node's owner, or its mission while it has none.
pub(super) fn ledger_verdict(
    ledger: &GateLedger<'_>,
    node: &v1::PlanNode,
    runner: Option<Runner<'_>>,
    required: bool,
) -> Result<LedgerVerdict, rusqlite::Error> {
    if is_hotfix(node) {
        return Ok(LedgerVerdict::Open);
    }
    design_verdict(ledger, node, runner, required)
}

/// [`ledger_verdict`] without the exception for hotfixes, which is also what a shown decision rests on.
pub(super) fn design_verdict(
    ledger: &GateLedger<'_>,
    node: &v1::PlanNode,
    runner: Option<Runner<'_>>,
    required: bool,
) -> Result<LedgerVerdict, rusqlite::Error> {
    let binding = bound(ledger.state, &node.id);
    if required && !binding.is_some_and(|binding| binding_open(binding, node)) {
        return Ok(LedgerVerdict::Closed(closing_block(binding, node)));
    }
    recorded_verdict(ledger, node, runner)
}

/// Why a required step whose binding is not open may not start.
fn closing_block(binding: Option<&DesignBinding>, node: &v1::PlanNode) -> DesignGateBlock {
    let Some(binding) = binding else {
        return DesignGateBlock::NoDesign;
    };
    match binding.decision {
        DesignDecision::Revise if binding.content_digest.is_none() => DesignGateBlock::NoDesign,
        DesignDecision::Revise => DesignGateBlock::ChangesRequested,
        _ if binding.node_revision != node.structural_revision => DesignGateBlock::StepChanged,
        DesignDecision::Pending => DesignGateBlock::AwaitingReview,
        DesignDecision::Approved | DesignDecision::Waived => record_mismatch(node),
    }
}

fn record_mismatch(node: &v1::PlanNode) -> DesignGateBlock {
    tracing::warn!(
        code = "design_gate_record_mismatch",
        node_id = %node.id,
        "design gate stays closed: the stored decision is not the one in memory"
    );
    DesignGateBlock::RecordMismatch
}

/// Confirms what is bound against the revocation, the latest `design_approvals` row and, last, the design's source.
fn recorded_verdict(
    ledger: &GateLedger<'_>,
    node: &v1::PlanNode,
    runner: Option<Runner<'_>>,
) -> Result<LedgerVerdict, rusqlite::Error> {
    let mismatch = || Ok(LedgerVerdict::Closed(record_mismatch(node)));
    let Some(meta) = ledger.state.internal.nodes.get(&node.id) else {
        return mismatch();
    };
    let Some(binding) = bound(ledger.state, &node.id) else {
        return Ok(LedgerVerdict::Open);
    };
    let read;
    let record = match ledger.record {
        Some(record) => record,
        None => {
            read = GateRecord::read(ledger.sql, &meta.mission_id, &node.id)?;
            &read
        }
    };
    if let Some(revocation) = &record.revocation
        && revocation.revision >= binding.revision
    {
        let is_bound = revocation.revision == binding.revision
            && binding.decision == DesignDecision::Revise
            && binding.content_digest.is_none();
        if is_bound {
            return Ok(LedgerVerdict::Closed(DesignGateBlock::NoDesign));
        }
        return mismatch();
    }
    let latest = record.latest.as_ref().filter(|latest| {
        latest.revision == binding.revision
            && latest.gate_state == gate_state(binding.decision)
            && latest.content_digest == binding.content_digest
    });
    let Some(latest) = latest else {
        return mismatch();
    };
    let attachment = NativeAttachment {
        plan_id: &meta.mission_id,
        node_id: &node.id,
        runner: runner.unwrap_or_else(|| Runner::of_node(node, &meta.mission_id)),
        revision: latest.revision,
        artifact_kind: latest.artifact_kind.as_deref(),
        artifact_ref: latest.artifact_ref.as_deref(),
        expected_digest: latest.content_digest.as_deref(),
    };
    let claim = source_claim(ledger.state, ledger.sql, &attachment, ledger.folders)?;
    Ok(match claim {
        SourceClaim::NoFiles => LedgerVerdict::Open,
        SourceClaim::Broken => LedgerVerdict::Closed(DesignGateBlock::FilesChanged),
        SourceClaim::Unchecked(source) => LedgerVerdict::NeedsFiles(source),
    })
}
