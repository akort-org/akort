use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::{DesignGateNeed, StoreSnapshot};

use super::badges::{PlanBadgeKind, is_node_design_blocked, node_wave4_badges_for_mission};
use super::dag::layout_plan_dag_from_snapshot;
use super::summary::compute_plan_summary_with_dag;
use crate::v1;

fn node(id: &str) -> v1::PlanNode {
    v1::PlanNode {
        id: id.to_owned(),
        title: Some(format!("Step {id}")),
        ..Default::default()
    }
}

fn gate(mission_id: &str, state: v1::DesignGateState) -> v1::DesignGate {
    v1::DesignGate {
        target: Some(v1::Target {
            mission_id: Some(mission_id.to_owned()),
            ..Default::default()
        }),
        state: Some(state as i32),
        ..Default::default()
    }
}

fn need(
    mission_id: &str,
    required: bool,
    block: Option<v1::DesignGateBlock>,
    unverified: bool,
) -> DesignGateNeed {
    DesignGateNeed {
        mission_id: mission_id.to_owned(),
        required,
        block,
        unverified,
        ui_scopes: Vec::new(),
        step_changed: false,
    }
}

fn badge_label(
    snapshot: &StoreSnapshot,
    mission_id: &str,
    node_id: &str,
    stale: bool,
) -> Option<String> {
    node_wave4_badges_for_mission(snapshot, mission_id, &node(node_id), stale)
        .into_iter()
        .find(|badge| badge.kind == PlanBadgeKind::DesignGate)
        .map(|badge| badge.label)
}

#[test]
fn badge_text_follows_block_then_gate_state_with_unverified_and_stale_suffixes() {
    let block_cases = [
        (v1::DesignGateBlock::NoDesign, "Needs a design"),
        (v1::DesignGateBlock::AwaitingReview, "Design to review"),
        (v1::DesignGateBlock::ChangesRequested, "Changes requested"),
        (v1::DesignGateBlock::StepChanged, "Step changed"),
        (v1::DesignGateBlock::FilesChanged, "Files changed"),
        (v1::DesignGateBlock::RecordMismatch, "Attach again"),
    ];
    for (block, expected) in block_cases {
        let snapshot = StoreSnapshot {
            design_gate_needs: Arc::new(BTreeMap::from([(
                "n1".to_owned(),
                need("m1", true, Some(block), false),
            )])),
            design_gates: Arc::new(BTreeMap::from([(
                "n1".to_owned(),
                gate("m1", v1::DesignGateState::Approved),
            )])),
            ..Default::default()
        };
        assert_eq!(
            badge_label(&snapshot, "m1", "n1", false).as_deref(),
            Some(expected)
        );
        assert!(is_node_design_blocked(&snapshot, "m1", "n1"));
        assert!(!is_node_design_blocked(&snapshot, "m2", "n1"));
        assert_eq!(badge_label(&snapshot, "m2", "n1", false), None);
    }

    let state_cases = [
        (v1::DesignGateState::Approved, "Design approved"),
        (v1::DesignGateState::Waived, "Review skipped"),
        (v1::DesignGateState::Pending, "Design to review, optional"),
        (v1::DesignGateState::Revise, "Changes requested, optional"),
    ];
    for (state, expected) in state_cases {
        let snapshot = StoreSnapshot {
            design_gate_needs: Arc::new(BTreeMap::from([(
                "n1".to_owned(),
                need("m1", false, None, false),
            )])),
            design_gates: Arc::new(BTreeMap::from([("n1".to_owned(), gate("m1", state))])),
            ..Default::default()
        };
        assert_eq!(
            badge_label(&snapshot, "m1", "n1", false).as_deref(),
            Some(expected)
        );
        assert!(!is_node_design_blocked(&snapshot, "m1", "n1"));
    }

    let unverified_snapshot = StoreSnapshot {
        design_gate_needs: Arc::new(BTreeMap::from([(
            "n1".to_owned(),
            need("m1", true, None, true),
        )])),
        design_gates: Arc::new(BTreeMap::from([(
            "n1".to_owned(),
            gate("m1", v1::DesignGateState::Approved),
        )])),
        ..Default::default()
    };
    assert_eq!(
        badge_label(&unverified_snapshot, "m1", "n1", false).as_deref(),
        Some("Design approved · files not checked")
    );
    assert_eq!(
        badge_label(&unverified_snapshot, "m1", "n1", true).as_deref(),
        Some("Design approved · files not checked · updating")
    );
}

#[test]
fn summary_and_block_check_count_only_waiting_steps_of_that_mission() {
    let snapshot = StoreSnapshot {
        design_gate_needs: Arc::new(BTreeMap::from([
            (
                "m1-blocked".to_owned(),
                need("m1", true, Some(v1::DesignGateBlock::NoDesign), false),
            ),
            ("m1-optional".to_owned(), need("m1", false, None, false)),
            (
                "m2-blocked".to_owned(),
                need("m2", true, Some(v1::DesignGateBlock::AwaitingReview), false),
            ),
        ])),
        design_gates: Arc::new(BTreeMap::from([
            (
                "m1-optional".to_owned(),
                gate("m1", v1::DesignGateState::Pending),
            ),
            (
                "m2-blocked".to_owned(),
                gate("m2", v1::DesignGateState::Pending),
            ),
        ])),
        ..Default::default()
    };
    let dag = layout_plan_dag_from_snapshot(&snapshot.plan_nodes, &snapshot.plan_edges);
    let summary_m1 = compute_plan_summary_with_dag(&snapshot, "m1", &dag);
    let summary_m2 = compute_plan_summary_with_dag(&snapshot, "m2", &dag);
    assert_eq!(summary_m1.design_gates_pending, 1);
    assert_eq!(summary_m2.design_gates_pending, 1);
    assert!(is_node_design_blocked(&snapshot, "m1", "m1-blocked"));
    assert!(!is_node_design_blocked(&snapshot, "m1", "m1-optional"));
    assert!(!is_node_design_blocked(&snapshot, "m1", "m2-blocked"));
}
