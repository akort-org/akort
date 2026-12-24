//! Edge curves, dot grid and edge legend.

use gpui::{
    Bounds, Canvas, Context, Div, ParentElement, PathBuilder, Pixels, Styled, Window, canvas, div,
    fill, point, px, size,
};

use super::frame::{CanvasFrame, sync_canvas_window};
use crate::plan::PLAN_DOT_PITCH;
use crate::plan::camera::PlanSurfaceId;
use crate::plan::dag::PlanDagLayout;
use crate::plan::edge_status::{EdgeStatus, derive_edge_status};
use akort_ui_kit::components;
use akort_ui_kit::perf::Camera;
use akort_ui_kit::theme::{self, Token};
use akort_ui_session::session::DesktopSession;

type EdgeCurve = ([(f32, f32); 4], Token);

pub(super) fn render_edge_layer(
    session: &DesktopSession,
    dag: &PlanDagLayout,
    frame: &CanvasFrame,
    surface: PlanSurfaceId,
    cx: &mut Context<DesktopSession>,
) -> Canvas<()> {
    let camera = frame.camera;
    let mut edge_curves: Vec<EdgeCurve> = Vec::new();
    for edge in &dag.edges {
        let status = derive_edge_status(session, &edge.prerequisite_id, &edge.dependent_id);
        let color = status.color();
        for seg in &edge.segments {
            let p0 = camera.world_to_screen(seg[0]);
            let p1 = camera.world_to_screen(seg[1]);
            let p2 = camera.world_to_screen(seg[2]);
            let p3 = camera.world_to_screen(seg[3]);
            edge_curves.push(([p0, p1, p2, p3], color));
        }
    }

    let dot_camera = camera;
    let prepaint_session = cx.entity();
    let prepaint_focus = frame.focus.clone();
    canvas(
        move |_, window, cx| {
            sync_canvas_window(surface, &prepaint_focus, &prepaint_session, window, cx);
        },
        move |bounds, (), window, _| {
            paint_plan_dot_grid(bounds, dot_camera, window);
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            for ([p0, p1, p2, p3], color) in &edge_curves {
                let mut builder = PathBuilder::stroke(px(1.5));
                builder.move_to(point(px(ox + p0.0), px(oy + p0.1)));
                builder.cubic_bezier_to(
                    point(px(ox + p3.0), px(oy + p3.1)),
                    point(px(ox + p1.0), px(oy + p1.1)),
                    point(px(ox + p2.0), px(oy + p2.1)),
                );
                if let Ok(path) = builder.build() {
                    window.paint_path(path, *color);
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full()
}

fn paint_plan_dot_grid(bounds: Bounds<Pixels>, camera: Camera, window: &mut Window) {
    let step = (PLAN_DOT_PITCH * camera.zoom).max(PLAN_DOT_PITCH);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let ox = (-camera.pan.0 * camera.zoom).rem_euclid(step);
    let oy = (-camera.pan.1 * camera.zoom).rem_euclid(step);
    let dot_size = size(px(1.5), px(1.5));
    let mut y = oy;
    while y < h {
        let mut x = ox;
        while x < w {
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                    dot_size,
                ),
                theme::DOTS,
            ));
            x += step;
        }
        y += step;
    }
}

pub(super) fn render_edge_legend(bump: f32) -> Div {
    div()
        .absolute()
        .left(px(16.0))
        .bottom(px(14.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .h(px(28.0))
        .children(
            [EdgeStatus::Satisfied, EdgeStatus::Live, EdgeStatus::Waiting]
                .into_iter()
                .map(|status| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(div().w(px(12.0)).h(px(2.0)).bg(status.color()))
                        .child(components::text(
                            theme::size::TRAY_LABEL + bump,
                            theme::TERTIARY,
                            status.label(),
                        ))
                }),
        )
}
