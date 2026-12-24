//! Phase labels and node cards placed on the canvas stage.

use gpui::{Context, Div, ParentElement, Stateful, Styled, div, px};

use super::frame::{CanvasFrame, StageGeometry};
use crate::plan::card::render_dag_card;
use crate::plan::dag::{PlacedPlanNode, PlanDagLayout};
use crate::plan::summary::PlanSummaryStrip;
use akort_ui_kit::components;
use akort_ui_kit::perf::{Camera, lod_for_zoom};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

pub(super) fn with_phase_labels(
    mut graph_layer: Stateful<Div>,
    dag: &PlanDagLayout,
    summary: &PlanSummaryStrip,
    camera: Camera,
    geometry: StageGeometry,
    bump: f32,
) -> Stateful<Div> {
    let StageGeometry { vp_w, vp_h, .. } = geometry;
    let bucket_count = summary.phase_groups.len();
    let mut by_phase: Vec<Vec<&PlacedPlanNode>> = vec![Vec::new(); bucket_count];
    for placed in &dag.nodes {
        if let Some(slot) = by_phase.get_mut(placed.layer) {
            slot.push(placed);
        }
    }
    for group in &summary.phase_groups {
        let Some(Some(top)) = by_phase.get(group.layer).map(|nodes| {
            nodes
                .iter()
                .copied()
                .min_by(|a, b| a.rect.y.total_cmp(&b.rect.y))
        }) else {
            continue;
        };
        let (sx, sy) = camera.world_to_screen((top.rect.x, top.rect.y));
        if sx + top.rect.w * camera.zoom < -120.0
            || sx > vp_w + 120.0
            || sy < 0.0
            || sy > vp_h + 120.0
        {
            continue;
        }
        graph_layer = graph_layer.child(
            div()
                .absolute()
                .left(px(sx))
                .top(px((sy - 22.0).max(4.0)))
                .child(
                    components::section_label(group.label.clone())
                        .text_size(theme::type_px(theme::size::SECTION, bump)),
                ),
        );
    }
    graph_layer
}

pub(super) fn with_node_cards(
    mut graph_layer: Stateful<Div>,
    session: &DesktopSession,
    dag: &PlanDagLayout,
    frame: &CanvasFrame,
    geometry: StageGeometry,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let StageGeometry { vp_w, vp_h, .. } = geometry;
    let camera = frame.camera;
    let mission_id = &frame.mission_id;
    let lod = lod_for_zoom(camera.zoom);
    for placed_node in &dag.nodes {
        if let Some(node) = session.snapshot.plan_nodes.get(&placed_node.id) {
            let (sx, sy) = camera.world_to_screen((placed_node.rect.x, placed_node.rect.y));
            let sw = placed_node.rect.w * camera.zoom;
            let sh = placed_node.rect.h * camera.zoom;
            if sx + sw < -120.0 || sx > vp_w + 120.0 || sy + sh < -120.0 || sy > vp_h + 120.0 {
                continue;
            }
            graph_layer = graph_layer.child(div().absolute().left(px(sx)).top(px(sy)).child(
                render_dag_card(session, mission_id, node, (sw, sh), lod, bump, cx),
            ));
        }
    }
    graph_layer
}
