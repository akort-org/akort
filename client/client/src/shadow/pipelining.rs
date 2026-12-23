//! Speculative pipelining over the Atlas plan: one finished upstream and the two lanes stacked on it.

use super::atlas::{NODE_LOCATION_STREAM, NODE_MAP_VIEW, NODE_POSITION_EVENT};
use super::commands::blocked;
use super::lists::{node_in_project, target, window_project_id, with_project_scope};
use super::world::{Row, World};
use super::{Committed, Shared, check_revision};
use crate::{ClientError, v1};

type R<T> = Result<T, ClientError>;

const MARKED_SHA: &str = "4d8e1f7a2b6c9035e1d4a7f8c2b5069e3f1a7d84";
const FINAL_SHA: &str = "9f1c2e0b7a45d3869c0e2f1b8d7a6453c9e0f2a1";
const MAP_VIEW_SHA: &str = "b21a4dc05e7f3926a8b1c4d7e0f39652a7c8b1d0";
const LANE_TIP_SHA: &str = "7e02c94b5af813d6c0b97e4f2a6d5138fb0c9e71";
const LOCATION_STREAM_SHA: &str = "c5307be9d1f24a86b0e7c3592d8f61a4e9b07c35";
const CONFLICTS: [&str; 2] = ["src/location/position.rs", "src/location/stream.rs"];

/// Kind of the result ref of an accepted `reconcile_upstream`, as in the daemon.
const RECONCILE_RESULT: &str = "plan_reconciles";

fn dependent(node_id: &str, upstream: v1::NodeUpstream) -> v1::NodePipelining {
    v1::NodePipelining {
        node_id: node_id.to_owned(),
        state: upstream.state,
        upstreams: vec![upstream],
        ..Default::default()
    }
}

fn on_position_event(state: v1::ReconcileStateKind) -> v1::NodeUpstream {
    v1::NodeUpstream {
        prerequisite_id: NODE_POSITION_EVENT.to_owned(),
        speculative: true,
        base_sha: MARKED_SHA.to_owned(),
        final_sha: Some(FINAL_SHA.to_owned()),
        state: Some(state as i32),
        ..Default::default()
    }
}

pub(super) fn seed(world: &mut World) {
    let code_ready = v1::NodePipelining {
        node_id: NODE_POSITION_EVENT.to_owned(),
        code_ready: true,
        code_ready_sha: MARKED_SHA.to_owned(),
        code_ready_branch: Some("position-event".to_owned()),
        final_sha: Some(FINAL_SHA.to_owned()),
        state: Some(v1::ReconcileStateKind::None as i32),
        ..Default::default()
    };
    let reconciled = v1::NodeUpstream {
        reconciled_sha: Some(MAP_VIEW_SHA.to_owned()),
        ..on_position_event(v1::ReconcileStateKind::Reconciled)
    };
    // As the daemon joins them: an open bump names the reason and the conflict keeps its paths.
    let conflicted = v1::NodeUpstream {
        reason: "contract_bumped".to_owned(),
        detail: format!(
            "contract C1 PositionEvent v1->v2: adapt the lane and commit on top of {LANE_TIP_SHA} (git commit --allow-empty if it is compatible), then rerun reconcile_upstream; also the lane conflicts with {FINAL_SHA}, the final commit of {NODE_POSITION_EVENT}; in its worktree run git merge {FINAL_SHA}, resolve only the conflicting paths, commit, then rerun reconcile_upstream"
        ),
        paths: CONFLICTS.map(str::to_owned).to_vec(),
        paths_total: CONFLICTS.len() as u64,
        bumped_contracts: vec![v1::ContractBump {
            name: "C1 PositionEvent".to_owned(),
            consumed: 1,
            published: 2,
        }],
        ..on_position_event(v1::ReconcileStateKind::NeedsReconcile)
    };
    for row in [
        code_ready,
        dependent(NODE_MAP_VIEW, reconciled),
        dependent(NODE_LOCATION_STREAM, conflicted),
    ] {
        world.pipelining.insert(row.node_id.clone(), row);
    }
}

impl Shared {
    pub(crate) fn list_node_pipelining(
        &self,
        req: v1::ListNodePipeliningRequest,
    ) -> R<v1::ListNodePipeliningResponse> {
        let w = self.world.lock();
        let mission_id = target(&req.window).mission_id.unwrap_or_default();
        let project_id = window_project_id(&req.window);
        let rows = w
            .pipelining
            .values()
            .filter(|row| {
                w.nodes
                    .get(&row.node_id)
                    .is_some_and(|node| mission_id.is_empty() || node.mission_id == mission_id)
                    && node_in_project(&w, &row.node_id, project_id)
            })
            .map(|row| Row::new(row.node_id.clone(), row.node_id.clone(), row.clone()))
            .collect();
        let scope = with_project_scope(format!("node_pipelining|{mission_id}"), project_id);
        let paged = w.page(&scope, req.window.as_ref(), rows)?;
        Ok(v1::ListNodePipeliningResponse {
            rows: paged.rows,
            page: Some(paged.page),
            at: Some(paged.at),
        })
    }

    /// Settles at once what the daemon's worker would settle after the receipt.
    pub(crate) fn reconcile_upstream(&self, req: v1::ReconcileUpstreamRequest) -> R<v1::Receipt> {
        self.command("reconcile_upstream", &req, req.meta.as_ref(), |w, ctx| {
            let node_id = w.node_target(ctx)?;
            let node = &w.nodes[&node_id];
            let revision = node.node.revision;
            if node.done {
                return Err(blocked(w, "plan_nodes", &node_id, 1));
            }
            if ctx.expected_revision != 0 {
                check_revision(ctx.expected_revision, revision)?;
            }
            let owes = |row: &v1::NodePipelining| row.upstreams.iter().any(|up| up.speculative);
            if !w.pipelining.get(&node_id).is_some_and(owes) {
                return Ok(Committed::completed(w.r("plan_nodes", &node_id, revision)));
            }
            let key = w.next_id("reconcile");
            if let Some(row) = w.pipelining.get_mut(&node_id) {
                settle(row);
            }
            w.emit_node(&node_id);
            Ok(Committed {
                phase: v1::ReceiptPhase::Accepted,
                revision,
                result: Some(w.r(RECONCILE_RESULT, &format!("reconcile:{node_id}:{key}"), 0)),
            })
        })
    }
}

fn settle(row: &mut v1::NodePipelining) {
    let owed = Some(v1::ReconcileStateKind::NeedsReconcile as i32);
    let settled = Some(v1::ReconcileStateKind::Reconciled as i32);
    for upstream in row.upstreams.iter_mut().filter(|up| up.state == owed) {
        *upstream = v1::NodeUpstream {
            state: settled,
            reconciled_sha: Some(LOCATION_STREAM_SHA.to_owned()),
            reason: String::new(),
            detail: String::new(),
            paths: Vec::new(),
            paths_total: 0,
            bumped_contracts: Vec::new(),
            ..upstream.clone()
        };
    }
    if row.state == owed {
        row.state = settled;
    }
}
