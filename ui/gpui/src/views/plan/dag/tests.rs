//! Edge routing stays clear of cards.

use std::collections::BTreeMap;

use akort_client::shadow::atlas::{
    ENV_LOCAL, NODE_FALLBACK_MARKER, NODE_LOCATION_STREAM, NODE_MAP_VIEW, NODE_MOBILE_BUNDLE,
    NODE_POSITION_EVENT, NODE_REFRESH_INTERVAL, NODE_ROUTE_REPLAY,
};

use crate::perf::{CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN};
use crate::v1;
use crate::views::plan::camera::plan_fit_camera;
use crate::views::plan::dag::{PlanDagLayout, layout_plan_dag_from_snapshot};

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

pub(in crate::views::plan) fn assert_dag_edges_clear_intervening_cards(dag: &PlanDagLayout) {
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

#[test]
fn dag_edges_never_pass_behind_intervening_cards() {
    // Verify both the real 6-edge Atlas graph and a skip-layer graph spanning col 0 -> col 2.
    let mut nodes = BTreeMap::new();
    for (id, title) in [
        (NODE_POSITION_EVENT, "Position event"),
        (NODE_REFRESH_INTERVAL, "Refresh interval"),
        (NODE_MAP_VIEW, "Map view"),
        (NODE_LOCATION_STREAM, "Location stream"),
        (NODE_FALLBACK_MARKER, "Fallback marker"),
        (NODE_MOBILE_BUNDLE, "Mobile bundle"),
        (NODE_ROUTE_REPLAY, "Route replay"),
    ] {
        nodes.insert(
            id.to_owned(),
            v1::PlanNode {
                id: id.to_owned(),
                title: Some(title.to_owned()),
                ..Default::default()
            },
        );
    }
    let mut edges = BTreeMap::new();
    for (idx, (from, to)) in [
        (NODE_POSITION_EVENT, NODE_MAP_VIEW),
        (NODE_POSITION_EVENT, NODE_LOCATION_STREAM),
        (NODE_REFRESH_INTERVAL, NODE_LOCATION_STREAM),
        (NODE_LOCATION_STREAM, NODE_FALLBACK_MARKER),
        (NODE_MAP_VIEW, NODE_ROUTE_REPLAY),
        (NODE_MAP_VIEW, NODE_MOBILE_BUNDLE),
        (NODE_REFRESH_INTERVAL, NODE_FALLBACK_MARKER),
    ]
    .into_iter()
    .enumerate()
    {
        let eid = format!("edge-{idx:02}");
        edges.insert(
            eid.clone(),
            v1::Edge {
                r#ref: Some(v1::Ref {
                    kind: "edge".to_owned(),
                    id: eid,
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                prerequisite_id: from.to_owned(),
                dependent_id: to.to_owned(),
                required_output: String::new(),
            },
        );
    }

    let dag = layout_plan_dag_from_snapshot(&nodes, &edges);
    assert_eq!(dag.nodes.len(), 7);
    assert_eq!(dag.edges.len(), 7);
    assert_dag_edges_clear_intervening_cards(&dag);

    // Spreading rows into a tall viewport keeps every routed edge clear and the world tight.
    let mut tall = dag.clone();
    tall.spread_rows(784.0, 760.0);
    assert!(tall.world.h > dag.world.h && tall.world.w == dag.world.w);
    assert_dag_edges_clear_intervening_cards(&tall);
    for node in &tall.nodes {
        assert!(node.rect.y >= tall.world.y - 0.5);
        assert!(node.rect.bottom() <= tall.world.bottom() + 0.5);
    }

    // Fitting the world rect cleanly handles narrow viewports without 820px horizontal clipping.
    let narrow_cam = plan_fit_camera(dag.world, 520.0, 420.0);
    assert!(narrow_cam.zoom >= CAMERA_ZOOM_MIN && narrow_cam.zoom <= CAMERA_ZOOM_MAX);
    for card in &dag.nodes {
        let (sx, sy) = narrow_cam.world_to_screen((card.rect.x, card.rect.y));
        assert!(sx >= 0.0 && sx + card.rect.w * narrow_cam.zoom <= 520.5);
        assert!(sy >= 0.0 && sy + card.rect.h * narrow_cam.zoom <= 420.5);
    }
}
