//! What tests of the plan and its window need of the canvas and the graph.

use akort_client::StoreSnapshot;
use gpui::{App, FocusHandle, WindowId};

use super::camera::PlanCanvasRegistry;
use super::dag::{PlanDagLayout, layout_plan_dag_from_snapshot};
use akort_ui_kit::perf::Camera;

/// The canvas of one window.
#[doc(hidden)]
pub struct Canvas {
    #[doc(hidden)]
    pub camera: Camera,
    #[doc(hidden)]
    pub camera_custom: bool,
    #[doc(hidden)]
    pub space_held: bool,
    #[doc(hidden)]
    pub focus: Option<FocusHandle>,
}

#[doc(hidden)]
pub fn canvas(window_id: WindowId, cx: &mut App) -> Canvas {
    let slot = cx
        .default_global::<PlanCanvasRegistry>()
        .slot_mut(window_id);
    Canvas {
        camera: slot.camera,
        camera_custom: slot.camera_custom,
        space_held: slot.space_held,
        focus: slot.focus_handle.clone(),
    }
}

/// Lays the snapshot's plan out, checks its edges, and returns how many nodes and edges it has.
#[doc(hidden)]
pub fn check_snapshot_layout(snapshot: &StoreSnapshot) -> (usize, usize) {
    let dag = layout_plan_dag_from_snapshot(&snapshot.plan_nodes, &snapshot.plan_edges);
    assert_dag_edges_clear_intervening_cards(&dag);
    (dag.nodes.len(), dag.edges.len())
}

fn eval_cubic(curve: [(f32, f32); 4], t: f32) -> (f32, f32) {
    let u = 1.0 - t;
    let x = u * u * u * curve[0].0
        + 3.0 * u * u * t * curve[1].0
        + 3.0 * u * t * t * curve[2].0
        + t * t * t * curve[3].0;
    let y = u * u * u * curve[0].1
        + 3.0 * u * u * t * curve[1].1
        + 3.0 * u * t * t * curve[2].1
        + t * t * t * curve[3].1;
    (x, y)
}

pub(super) fn assert_dag_edges_clear_intervening_cards(dag: &PlanDagLayout) {
    for edge in &dag.edges {
        assert!(!edge.segments.is_empty(), "edge has no segments");
        for &seg in &edge.segments {
            assert!(
                seg[3].0 >= seg[0].0,
                "edge {} -> {} must flow left-to-right without U-loops: {seg:?}",
                edge.prerequisite_id,
                edge.dependent_id
            );
            for step in 1..40 {
                let t = step as f32 / 40.0;
                let (px_x, px_y) = eval_cubic(seg, t);
                for card in &dag.nodes {
                    if card.id == edge.prerequisite_id || card.id == edge.dependent_id {
                        continue;
                    }
                    let hits = px_x >= card.rect.x - 2.0
                        && px_x <= card.rect.right() + 2.0
                        && px_y >= card.rect.y - 2.0
                        && px_y <= card.rect.bottom() + 2.0;
                    assert!(
                        !hits,
                        "edge {} -> {} at t={t:.2} ({px_x:.1},{px_y:.1}) intersects {} ({:?})",
                        edge.prerequisite_id, edge.dependent_id, card.id, card.rect
                    );
                }
            }
        }
    }
}
