//! The one projection of a node's pipelining state, behind the MCP payload and `ListNodePipelining`.

use std::collections::BTreeSet;

use akort_proto::v1;
use serde_json::{Value, json};

use super::gate::live_bumps;
use super::{
    CodeReady, ContractBump, NeedsReconcile, ReconcileReason, ReconcileState, SpeculativeDep,
    Upstream,
};
use crate::state::DaemonState;

#[doc(hidden)]
pub struct NodeView<'a> {
    pub node_id: &'a str,
    pub mark: Option<&'a CodeReady>,
    /// `None` without a speculative upstream.
    pub state: Option<&'a ReconcileState>,
    pub move_in_progress: bool,
    pub upstreams: Vec<UpstreamView<'a>>,
}

#[doc(hidden)]
pub struct UpstreamView<'a> {
    pub prerequisite_id: &'a str,
    /// `None` for a prerequisite that was done before the launch.
    pub speculative: Option<DepView<'a>>,
}

#[doc(hidden)]
pub struct DepView<'a> {
    pub dep: &'a SpeculativeDep,
    pub needs: Option<&'a NeedsReconcile>,
    pub bumps: Vec<ContractBump>,
    pub reconciled_sha: Option<&'a String>,
}

/// `None` for a node with neither a mark nor upstream rows.
#[doc(hidden)]
pub fn node_view<'a>(state: &'a DaemonState, node_id: &'a str) -> Option<NodeView<'a>> {
    let pipelining = &state.internal.pipelining;
    let mark = pipelining.mark(node_id);
    let rows = pipelining.upstreams.get(node_id);
    if mark.is_none() && rows.is_none_or(|rows| rows.is_empty()) {
        return None;
    }
    let upstreams = rows.into_iter().flatten().map(|(id, upstream)| {
        let speculative = match upstream {
            Upstream::AfterDone => None,
            Upstream::Speculative(dep) => Some(DepView {
                dep,
                needs: needs_of(dep),
                bumps: bumps_of(state, node_id, dep),
                reconciled_sha: reconciled_sha(dep),
            }),
        };
        UpstreamView {
            prerequisite_id: id,
            speculative,
        }
    });
    Some(NodeView {
        node_id,
        mark,
        state: pipelining.node_state(node_id),
        move_in_progress: pipelining.moves.contains_key(node_id),
        upstreams: upstreams.collect(),
    })
}

#[doc(hidden)]
pub fn reconciled_sha(dep: &SpeculativeDep) -> Option<&String> {
    match &dep.state {
        ReconcileState::Reconciled { reconciled_sha } => Some(reconciled_sha),
        _ => None,
    }
}

#[doc(hidden)]
pub fn needs_of(dep: &SpeculativeDep) -> Option<&NeedsReconcile> {
    match &dep.state {
        ReconcileState::NeedsReconcile(needs) => Some(needs),
        _ => None,
    }
}

/// The live bumps, else the ones a run recorded.
#[doc(hidden)]
pub fn bumps_of(state: &DaemonState, node_id: &str, dep: &SpeculativeDep) -> Vec<ContractBump> {
    let live = live_bumps(state, node_id, dep);
    match needs_of(dep) {
        Some(needs) if live.is_empty() => needs.bumped_contracts.clone(),
        _ => live,
    }
}

impl NodeView<'_> {
    /// `queued`: the nodes with an unfinished reconcile intent.
    #[doc(hidden)]
    pub fn into_proto(self, queued: &BTreeSet<String>) -> v1::NodePipelining {
        v1::NodePipelining {
            node_id: self.node_id.to_owned(),
            code_ready: self.mark.is_some(),
            code_ready_sha: self.mark.map_or_else(String::new, |mark| mark.sha.clone()),
            code_ready_branch: self.mark.and_then(|mark| mark.branch.clone()),
            final_sha: self.mark.and_then(|mark| mark.final_sha.clone()),
            state: Some(state_kind(self.state) as i32),
            reconcile_running: self.move_in_progress || queued.contains(self.node_id),
            upstreams: self
                .upstreams
                .into_iter()
                .map(UpstreamView::into_proto)
                .collect(),
        }
    }
}

impl UpstreamView<'_> {
    fn into_proto(self) -> v1::NodeUpstream {
        let prerequisite_id = self.prerequisite_id.to_owned();
        let Some(DepView {
            dep,
            needs,
            bumps,
            reconciled_sha,
        }) = self.speculative
        else {
            return v1::NodeUpstream {
                prerequisite_id,
                state: Some(state_kind(None) as i32),
                ..Default::default()
            };
        };
        let bumps = bumps.into_iter().map(|bump| v1::ContractBump {
            name: bump.name,
            consumed: bump.consumed,
            published: bump.published,
        });
        v1::NodeUpstream {
            prerequisite_id,
            speculative: true,
            base_sha: dep.base_sha.clone(),
            final_sha: dep.final_sha.clone(),
            state: Some(state_kind(Some(&dep.state)) as i32),
            reconciled_sha: reconciled_sha.cloned(),
            reason: needs.map_or_else(String::new, |needs| reason_name(needs.reason)),
            detail: needs.map_or_else(String::new, |needs| needs.detail.clone()),
            paths: needs.map_or_else(Vec::new, |needs| needs.paths.clone()),
            paths_total: needs.map_or(0, |needs| needs.paths_total),
            bumped_contracts: bumps.collect(),
        }
    }
}

fn state_kind(state: Option<&ReconcileState>) -> v1::ReconcileStateKind {
    match state {
        None | Some(ReconcileState::None) => v1::ReconcileStateKind::None,
        Some(ReconcileState::Clean) => v1::ReconcileStateKind::Clean,
        Some(ReconcileState::NeedsReconcile(_)) => v1::ReconcileStateKind::NeedsReconcile,
        Some(ReconcileState::Reconciled { .. }) => v1::ReconcileStateKind::Reconciled,
    }
}

/// The serde name, so that both surfaces spell a reason alike.
fn reason_name(reason: ReconcileReason) -> String {
    match json!(reason) {
        Value::String(name) => name,
        other => unreachable!("a unit variant serializes to its name, not {other}"),
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
