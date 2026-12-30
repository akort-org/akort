//! Plan progress, phases and counts shown in the summary strip.

use akort_client::StoreSnapshot;

use super::dag::PlanDagLayout;
use crate::v1;
use akort_ui_kit::theme::AgentState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPhaseGroup {
    pub layer: usize,
    pub label: String,
    pub node_count: usize,
    pub done_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSummaryStrip {
    pub total_nodes: usize,
    pub completed_nodes: usize,
    pub progress_percent: u8,
    pub phase_count: usize,
    pub max_parallel_width: usize,
    pub open_findings: usize,
    pub untriaged_followups: usize,
    pub live_adoptions: usize,
    pub active_cross_read_grants: usize,
    pub design_gates_pending: usize,
    pub phase_groups: Vec<PlanPhaseGroup>,
}

fn plan_node_done(snapshot: &StoreSnapshot, node: &v1::PlanNode) -> bool {
    node.verdict == Some(v1::Verdict::Approve as i32)
        || snapshot
            .agents
            .get(&node.owner)
            .and_then(|agent| AgentState::from_wire(agent.state))
            == Some(AgentState::Done)
}

pub const PLAN_SUMMARY_STRIP_H: f32 = 28.0;

pub(super) fn compute_plan_summary_with_dag(
    snapshot: &StoreSnapshot,
    dag: &PlanDagLayout,
) -> PlanSummaryStrip {
    let phase_count = dag
        .nodes
        .iter()
        .map(|placed| placed.layer + 1)
        .max()
        .unwrap_or(0);
    let total_nodes = snapshot.plan_nodes.len();
    let completed_nodes = snapshot
        .plan_nodes
        .values()
        .filter(|node| plan_node_done(snapshot, node))
        .count();
    let progress_percent = if total_nodes == 0 {
        0
    } else {
        ((completed_nodes as f64 * 100.0) / total_nodes as f64).round() as u8
    };

    let mut buckets: Vec<Vec<&v1::PlanNode>> = vec![Vec::new(); phase_count];
    for placed in &dag.nodes {
        if let (Some(slot), Some(node)) = (
            buckets.get_mut(placed.layer),
            snapshot.plan_nodes.get(&placed.id),
        ) {
            slot.push(node);
        }
    }

    let mut phase_groups = Vec::with_capacity(phase_count);
    for (layer, layer_nodes) in buckets.into_iter().enumerate() {
        let node_count = layer_nodes.len();
        let done_count = layer_nodes
            .iter()
            .filter(|node| plan_node_done(snapshot, node))
            .count();
        let kinds: Vec<Option<v1::PlanNodeKind>> = layer_nodes
            .iter()
            .map(|node| node.kind.and_then(|k| v1::PlanNodeKind::try_from(k).ok()))
            .collect();
        let all_seam = !kinds.is_empty()
            && kinds
                .iter()
                .all(|kind| *kind == Some(v1::PlanNodeKind::Seam));
        let any_review = kinds.contains(&Some(v1::PlanNodeKind::Review));
        let any_lane = kinds.contains(&Some(v1::PlanNodeKind::Lane));
        let label = if all_seam {
            format!("Phase {} · Seams", layer + 1)
        } else if any_review && !any_lane {
            format!("Phase {} · Review", layer + 1)
        } else {
            format!("Phase {} · Lanes", layer + 1)
        };
        phase_groups.push(PlanPhaseGroup {
            layer,
            label,
            node_count,
            done_count,
        });
    }

    let max_parallel_width = phase_groups
        .iter()
        .map(|group| group.node_count)
        .max()
        .unwrap_or(0);
    let open_findings = snapshot
        .findings
        .values()
        .filter(|finding| finding.state != Some(v1::FindingState::Resolved as i32))
        .count();
    let untriaged_followups = snapshot
        .findings
        .values()
        .filter(|finding| {
            finding.disposition.is_none()
                && finding.state != Some(v1::FindingState::Resolved as i32)
        })
        .count();
    let live_adoptions = snapshot.live_plan_adoptions().len();
    let active_cross_read_grants = snapshot
        .thread_read_grants
        .values()
        .filter(|grant| grant.revoked_at.is_none())
        .count();
    let design_gates_pending = snapshot
        .design_gates
        .values()
        .filter(|gate| {
            gate.state == Some(v1::DesignGateState::Pending as i32)
                || gate.state == Some(v1::DesignGateState::Revise as i32)
        })
        .count();

    PlanSummaryStrip {
        total_nodes,
        completed_nodes,
        progress_percent,
        phase_count,
        max_parallel_width,
        open_findings,
        untriaged_followups,
        live_adoptions,
        active_cross_read_grants,
        design_gates_pending,
        phase_groups,
    }
}

pub(super) fn plan_revision(snapshot: &StoreSnapshot) -> u64 {
    snapshot
        .plan_nodes
        .values()
        .map(|node| node.structural_revision.max(node.revision))
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::dag::layout_plan_dag_from_snapshot;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn summarize(snapshot: &StoreSnapshot) -> PlanSummaryStrip {
        let dag = layout_plan_dag_from_snapshot(&snapshot.plan_nodes, &snapshot.plan_edges);
        compute_plan_summary_with_dag(snapshot, &dag)
    }

    #[test]
    fn compute_plan_summary_reports_progress_layers_and_wave4_counts() {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "seam-1".to_owned(),
            v1::PlanNode {
                id: "seam-1".to_owned(),
                kind: Some(v1::PlanNodeKind::Seam as i32),
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            },
        );
        nodes.insert(
            "lane-1".to_owned(),
            v1::PlanNode {
                id: "lane-1".to_owned(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: "agent-done".to_owned(),
                ..Default::default()
            },
        );
        nodes.insert(
            "review-1".to_owned(),
            v1::PlanNode {
                id: "review-1".to_owned(),
                kind: Some(v1::PlanNodeKind::Review as i32),
                ..Default::default()
            },
        );
        let edge = v1::Edge {
            prerequisite_id: "seam-1".to_owned(),
            dependent_id: "lane-1".to_owned(),
            ..Default::default()
        };
        let edge2 = v1::Edge {
            prerequisite_id: "lane-1".to_owned(),
            dependent_id: "review-1".to_owned(),
            ..Default::default()
        };
        let snapshot = StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            plan_edges: Arc::new(BTreeMap::from([
                ("e1".to_owned(), edge),
                ("e2".to_owned(), edge2),
            ])),
            agents: Arc::new(BTreeMap::from([(
                "agent-done".to_owned(),
                v1::Agent {
                    state: Some(v1::AgentState::Done as i32),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        let summary = summarize(&snapshot);
        assert_eq!(summary.total_nodes, 3);
        assert_eq!(summary.completed_nodes, 2);
        assert_eq!(summary.progress_percent, 67);
        assert_eq!(summary.phase_count, 3);
        assert_eq!(summary.max_parallel_width, 1);
        assert_eq!(summary.phase_groups[0].label, "Phase 1 · Seams");
        assert_eq!(summary.phase_groups[2].label, "Phase 3 · Review");
    }

    #[test]
    fn compute_plan_summary_counts_open_findings_and_grants() {
        let snapshot = StoreSnapshot {
            findings: Arc::new(BTreeMap::from([
                (
                    "f1".to_owned(),
                    v1::Finding {
                        state: Some(v1::FindingState::Open as i32),
                        disposition: None,
                        ..Default::default()
                    },
                ),
                (
                    "f2".to_owned(),
                    v1::Finding {
                        state: Some(v1::FindingState::Resolved as i32),
                        disposition: None,
                        ..Default::default()
                    },
                ),
            ])),
            design_gates: Arc::new(BTreeMap::from([
                (
                    "n1".to_owned(),
                    v1::DesignGate {
                        state: Some(v1::DesignGateState::Pending as i32),
                        ..Default::default()
                    },
                ),
                (
                    "n2".to_owned(),
                    v1::DesignGate {
                        state: Some(v1::DesignGateState::Approved as i32),
                        ..Default::default()
                    },
                ),
            ])),
            ..Default::default()
        };
        let summary = summarize(&snapshot);
        assert_eq!(summary.open_findings, 1);
        assert_eq!(summary.untriaged_followups, 1);
        assert_eq!(summary.design_gates_pending, 1);
    }

    #[test]
    fn compute_plan_summary_covers_wave4_states() {
        let nodes = BTreeMap::from([
            (
                "seam".to_owned(),
                v1::PlanNode {
                    id: "seam".to_owned(),
                    kind: Some(v1::PlanNodeKind::Seam as i32),
                    verdict: Some(v1::Verdict::Approve as i32),
                    ..Default::default()
                },
            ),
            (
                "lane-a".to_owned(),
                v1::PlanNode {
                    id: "lane-a".to_owned(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    owner: "agent-a".to_owned(),
                    requires_pr: Some(true),
                    evidence_revision: 3,
                    exclusive_resource: Some("ios-sim".to_owned()),
                    ..Default::default()
                },
            ),
            (
                "lane-b".to_owned(),
                v1::PlanNode {
                    id: "lane-b".to_owned(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    ..Default::default()
                },
            ),
            (
                "review".to_owned(),
                v1::PlanNode {
                    id: "review".to_owned(),
                    kind: Some(v1::PlanNodeKind::Review as i32),
                    ..Default::default()
                },
            ),
        ]);
        let edges = BTreeMap::from([
            (
                "e1".to_owned(),
                v1::Edge {
                    prerequisite_id: "seam".to_owned(),
                    dependent_id: "lane-a".to_owned(),
                    ..Default::default()
                },
            ),
            (
                "e2".to_owned(),
                v1::Edge {
                    prerequisite_id: "seam".to_owned(),
                    dependent_id: "lane-b".to_owned(),
                    ..Default::default()
                },
            ),
            (
                "e3".to_owned(),
                v1::Edge {
                    prerequisite_id: "lane-a".to_owned(),
                    dependent_id: "review".to_owned(),
                    ..Default::default()
                },
            ),
            (
                "e4".to_owned(),
                v1::Edge {
                    prerequisite_id: "lane-b".to_owned(),
                    dependent_id: "review".to_owned(),
                    ..Default::default()
                },
            ),
        ]);
        let snapshot = StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            plan_edges: Arc::new(edges),
            agents: Arc::new(BTreeMap::from([(
                "agent-a".to_owned(),
                v1::Agent {
                    thread_id: "thread-a".to_owned(),
                    state: Some(v1::AgentState::Done as i32),
                    ..Default::default()
                },
            )])),
            findings: Arc::new(BTreeMap::from([
                (
                    "f-open".to_owned(),
                    v1::Finding {
                        state: Some(v1::FindingState::Open as i32),
                        disposition: None,
                        ..Default::default()
                    },
                ),
                (
                    "f-triaged".to_owned(),
                    v1::Finding {
                        state: Some(v1::FindingState::Open as i32),
                        disposition: Some(v1::TriageDisposition::Deferred as i32),
                        ..Default::default()
                    },
                ),
                (
                    "f-resolved".to_owned(),
                    v1::Finding {
                        state: Some(v1::FindingState::Resolved as i32),
                        disposition: None,
                        ..Default::default()
                    },
                ),
            ])),
            plan_adoptions: Arc::new(BTreeMap::from([(
                "lane-a".to_owned(),
                v1::PlanAdoption {
                    agent_id: "agent-a".to_owned(),
                    node_id: "lane-a".to_owned(),
                    adopted_at_sha: "abcdef1234".to_owned(),
                    dirty_snapshot_ref: Some(v1::Ref {
                        kind: "snapshot".to_owned(),
                        id: "snap-1".to_owned(),
                        revision: 1,
                        environment_id: "env-local".to_owned(),
                    }),
                    ..Default::default()
                },
            )])),
            thread_read_grants: Arc::new(BTreeMap::from([
                (
                    "grant-active".to_owned(),
                    v1::ThreadReadGrant {
                        grantee_id: "agent-a".to_owned(),
                        thread_id: "thread-a".to_owned(),
                        ..Default::default()
                    },
                ),
                (
                    "grant-revoked".to_owned(),
                    v1::ThreadReadGrant {
                        grantee_id: "agent-a".to_owned(),
                        thread_id: "thread-other".to_owned(),
                        revoked_at: Some(Default::default()),
                        ..Default::default()
                    },
                ),
            ])),
            design_gates: Arc::new(BTreeMap::from([(
                "lane-a".to_owned(),
                v1::DesignGate {
                    state: Some(v1::DesignGateState::Pending as i32),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };

        let summary = summarize(&snapshot);
        assert_eq!(summary.total_nodes, 4);
        assert_eq!(summary.completed_nodes, 2);
        assert_eq!(summary.progress_percent, 50);
        assert_eq!(summary.phase_count, 3);
        assert_eq!(summary.max_parallel_width, 2);
        assert_eq!(summary.open_findings, 2);
        assert_eq!(summary.untriaged_followups, 1);
        assert_eq!(summary.live_adoptions, 1);
        assert_eq!(summary.active_cross_read_grants, 1);
        assert_eq!(summary.design_gates_pending, 1);
        assert_eq!(summary.phase_groups.len(), 3);
        assert_eq!(summary.phase_groups[0].label, "Phase 1 · Seams");
        assert_eq!(summary.phase_groups[1].node_count, 2);
        assert_eq!(summary.phase_groups[2].label, "Phase 3 · Review");
    }
}
