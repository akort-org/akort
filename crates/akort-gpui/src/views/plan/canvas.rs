//! The plan graph canvas and its footer.

mod cards;
mod drag;
mod edges;
mod footer;
mod frame;
mod stage;

use gpui::{AnyElement, Context, IntoElement, ParentElement, Styled, div};

use self::cards::{with_node_cards, with_phase_labels};
use self::edges::{render_edge_layer, render_edge_legend};
use self::footer::render_canvas_footer;
use self::frame::{StageGeometry, resolve_canvas_frame};
use self::stage::render_canvas_stage;
use super::camera::{
    ensure_plan_window_closed_observer, plan_canvas_viewport, plan_surface_for_layout,
};
use super::controls::render_plan_camera_controls;
use super::dag::PlanDagLayout;
use super::summary::PlanSummaryStrip;
use crate::layout::LayoutRects;
use crate::session::DesktopSession;

pub(super) fn render_canvas(
    session: &DesktopSession,
    mission_id: &str,
    layout: &LayoutRects,
    dag: &PlanDagLayout,
    summary: &PlanSummaryStrip,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    ensure_plan_window_closed_observer(cx);
    let (vp_w, vp_h, canvas_origin) = plan_canvas_viewport(layout);
    let surface = plan_surface_for_layout(layout);
    let geometry = StageGeometry {
        world: dag.world,
        vp_w,
        vp_h,
        canvas_origin,
    };
    let frame = resolve_canvas_frame(session, mission_id, surface, geometry, cx);
    let camera = frame.camera;

    let edge_layer = render_edge_layer(session, dag, &frame, surface, cx);
    let mut graph_layer = render_canvas_stage(&frame, geometry, cx).child(edge_layer);
    graph_layer = with_phase_labels(graph_layer, dag, summary, camera, geometry, bump);
    graph_layer = with_node_cards(graph_layer, session, dag, &frame, geometry, bump, cx);

    let legend = render_edge_legend(bump);
    let zoom_controls = render_plan_camera_controls(dag.world, vp_w, vp_h, camera, bump, cx);
    graph_layer = graph_layer.child(legend).child(zoom_controls);

    let footer = render_canvas_footer(session, summary, bump, cx);

    div()
        .flex()
        .flex_col()
        .size_full()
        .child(graph_layer)
        .child(footer)
        .into_any_element()
}

#[cfg(test)]
mod tests;
