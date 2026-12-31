// SPDX-License-Identifier: AGPL-3.0-only
//! The steps of a mission that need or have a design, each with what admission says about it.

use std::borrow::Cow;

use akort_daemon_kernel::paging::{ReadCut, fill, resolve_window, window_filter};
use akort_proto::v1;
use rusqlite::Connection;
use tonic::Status;

use super::bound;
use super::check::{
    GateLedger, LedgerVerdict, binding_open, design_verdict, is_hotfix, ledger_verdict,
};
use super::folders::{FolderView, Parts};
use super::native::{NativeBindingMeta, Runner};
use super::pass::{WitnessCheck, WitnessPass};
use super::read::{GateRecord, recorded_gate, without_opening};
use super::scope::{declared_files, name_ui_scope, ui_locks_by_holder};
use crate::error::DaemonError;
use crate::state::{DaemonState, DesignBinding};

#[cfg(test)]
mod tests;

const MAX_GATES_PER_PAGE: u32 = 100;

/// A step that is not done and that is required or has a binding.
pub(super) struct ListedStep<'a> {
    node: &'a v1::PlanNode,
    /// Never empty if the step is required.
    ui_scopes: Vec<&'a str>,
    binding: Option<&'a DesignBinding>,
}

impl ListedStep<'_> {
    fn is_required(&self) -> bool {
        !self.ui_scopes.is_empty()
    }
}

/// The design files a row still depends on.
struct RowFiles {
    source: NativeBindingMeta,
    /// False for a hotfix, which starts whatever its files say.
    can_block: bool,
}

/// One page of gates as the ledger has them; open ones still depend on their design files.
#[must_use]
pub struct UncheckedGateList {
    rows: Vec<(v1::DesignGateRow, Option<RowFiles>)>,
    page: v1::PageInfo,
    at: v1::Cursor,
}

impl UncheckedGateList {
    /// Hashes design files with one [`WitnessPass`], so call it on a blocking thread and without a lock on the projection.
    pub fn verify(self) -> v1::ListDesignGatesResponse {
        let mut pass = WitnessPass::default();
        let mut unverified = Vec::new();
        let mut rows = Vec::with_capacity(self.rows.len());
        for (mut row, files) in self.rows {
            if let Some(files) = files {
                match pass.check(&files.source.root, &files.source.witness) {
                    WitnessCheck::Unchanged => {}
                    WitnessCheck::Changed => {
                        if files.can_block {
                            row.block = Some(v1::DesignGateBlock::FilesChanged as i32);
                        }
                        row.gate = row.gate.map(without_opening);
                    }
                    WitnessCheck::OverBudget => {
                        row.unverified = true;
                        let target = row.gate.as_ref().and_then(|gate| gate.target.as_ref());
                        unverified.push(target.map_or("", v1::Target::node_id).to_owned());
                    }
                }
            }
            rows.push(row);
        }
        if !unverified.is_empty() {
            tracing::warn!(
                code = "design_gates_unverified",
                nodes = ?unverified,
                "design gates listed without a look at their files: the page has no budget left"
            );
        }
        v1::ListDesignGatesResponse {
            rows,
            page: Some(self.page),
            at: Some(self.at),
        }
    }
}

/// Reads the ledger only; [`UncheckedGateList::verify`] looks at the design files. The page token holds only while no verdict of the mission can have changed.
pub fn list_design_gates(
    state: &DaemonState,
    sql: &Connection,
    cut: &ReadCut,
    mission_id: &str,
    window: Option<&v1::Window>,
) -> Result<UncheckedGateList, Status> {
    let steps = listed_steps(state, mission_id);
    let runners = steps
        .iter()
        .filter(|step| step.binding.is_some())
        .map(|step| Runner::of_node(step.node, mission_id));
    let folders =
        FolderView::for_list(state, sql, mission_id, runners).map_err(DaemonError::from)?;
    let revision = gates_revision(&steps, &folders);
    let window = capped(window);
    let window = window.as_ref();
    let scope = format!("design_gates:{mission_id}:{revision:016x}");
    let request = resolve_window(cut, window, &scope)?;

    let filter = window_filter(window);
    let mut matching: Vec<&ListedStep<'_>> = steps
        .iter()
        .filter(|step| step.node.id.contains(filter))
        .collect();
    if request.backward() {
        matching.reverse();
    }
    let total = matching.len() as u64;
    let is_ahead = |id: &str| match request.after() {
        None => true,
        Some(last) if request.backward() => id < last,
        Some(last) => id > last,
    };
    let ahead = matching
        .into_iter()
        .filter(|step| is_ahead(&step.node.id))
        .map(|step| (step.node.id.clone(), step));
    let mut files = Vec::new();
    let (rows, page) = fill(cut, &request, Some(total), ahead, |step| {
        let (row, row_files) = judge(state, sql, &cut.env, mission_id, &folders, step)?;
        files.push(row_files);
        Ok(Cow::Owned(row))
    })?;
    Ok(UncheckedGateList {
        // `fill` may have loaded one row more than fits; the zip leaves its files out.
        rows: rows.into_iter().zip(files).collect(),
        page,
        at: cut.cursor(),
    })
}

fn capped(window: Option<&v1::Window>) -> Option<v1::Window> {
    let mut window = window?.clone();
    if let Some(page) = &mut window.page {
        page.page_size = page.page_size.min(MAX_GATES_PER_PAGE);
    }
    Some(window)
}

/// In step ID order.
fn listed_steps<'a>(state: &'a DaemonState, mission_id: &str) -> Vec<ListedStep<'a>> {
    let is_open = |node_id: &str| {
        let meta = state.internal.nodes.get(node_id);
        meta.is_some_and(|meta| meta.mission_id == mission_id && !meta.done)
    };
    let mut ui_locks = ui_locks_by_holder(state, is_open);
    let node_ids = state.internal.nodes.node_ids_for_mission(mission_id);
    node_ids
        .filter(|node_id| is_open(node_id))
        .filter_map(|node_id| {
            let node = state.get::<v1::PlanNode>(node_id)?;
            let mut ui_scopes = ui_locks.remove(node.id.as_str()).unwrap_or_default();
            for file in declared_files(state, node) {
                name_ui_scope(&mut ui_scopes, file);
            }
            let step = ListedStep {
                node,
                ui_scopes,
                binding: bound(state, &node.id),
            };
            (step.is_required() || step.binding.is_some()).then_some(step)
        })
        .collect()
}

/// Changes whenever a verdict of this mission can change without a file on disk changing.
pub(super) fn gates_revision(steps: &[ListedStep<'_>], folders: &FolderView) -> u64 {
    let mut parts = Parts::default();
    parts.count(steps.len());
    for step in steps {
        parts.text(&step.node.id);
        parts.number(step.node.structural_revision);
        parts.flag(step.node.kind.is_some());
        parts.text(&step.node.kind.unwrap_or_default().to_string());
        parts.text(&step.node.owner);
        parts.flag(step.is_required());
        parts.flag(step.binding.is_some());
        if let Some(binding) = step.binding {
            let DesignBinding {
                revision,
                content_digest,
                decision,
                node_revision,
            } = binding;
            parts.number(*revision);
            parts.number(*node_revision);
            parts.text(super::gate_state(*decision));
            parts.optional(content_digest.as_deref());
        }
    }
    folders.add_to(&mut parts);
    parts.revision()
}

fn judge(
    state: &DaemonState,
    sql: &Connection,
    environment_id: &str,
    mission_id: &str,
    folders: &FolderView,
    step: &ListedStep<'_>,
) -> Result<(v1::DesignGateRow, Option<RowFiles>), DaemonError> {
    let node = step.node;
    let record = GateRecord::read(sql, mission_id, &node.id)?;
    let ledger = GateLedger {
        state,
        sql,
        record: Some(&record),
        folders: Some(folders),
    };
    let verdict = ledger_verdict(&ledger, node, None, step.is_required())?;
    let block = match &verdict {
        LedgerVerdict::Closed(block) => Some(*block as i32),
        LedgerVerdict::Open | LedgerVerdict::NeedsFiles(_) => None,
    };
    // A hotfix starts without its design, but what it shows of one must hold all the same.
    let is_hotfix = is_hotfix(node);
    let shown = if is_hotfix {
        design_verdict(&ledger, node, None, true)?
    } else {
        verdict
    };
    let target = v1::Target {
        environment_id: environment_id.to_owned(),
        mission_id: Some(mission_id.to_owned()),
        node_id: Some(node.id.clone()),
        entity_id: Some(node.id.clone()),
        ..Default::default()
    };
    let mut gate = recorded_gate(target, mission_id, &node.id, &record)?;
    let holds = step
        .binding
        .is_some_and(|binding| binding_open(binding, node))
        && !matches!(shown, LedgerVerdict::Closed(_));
    if !holds {
        gate = without_opening(gate);
    }
    let files = match shown {
        LedgerVerdict::NeedsFiles(source) => Some(RowFiles {
            source,
            can_block: !is_hotfix,
        }),
        LedgerVerdict::Open | LedgerVerdict::Closed(_) => None,
    };
    let row = v1::DesignGateRow {
        gate: Some(gate),
        required: step.is_required(),
        block,
        unverified: false,
        ui_scopes: step
            .ui_scopes
            .iter()
            .map(|&scope| scope.to_owned())
            .collect(),
        step_changed: step
            .binding
            .is_some_and(|binding| binding.node_revision != node.structural_revision),
    };
    Ok((row, files))
}
