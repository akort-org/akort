//! The focusable canvas stage with its zoom, scroll and key handlers.

use gpui::{
    Context, CursorStyle, Div, InteractiveElement, KeyDownEvent, KeyUpEvent, PinchEvent,
    ScrollEvent, Stateful, Styled, div, prelude::FluentBuilder as _, px,
};

use super::drag::with_drag_handlers;
use super::frame::{CanvasFrame, StageGeometry};
use crate::plan::PLAN_ZOOM_STEP;
use crate::plan::camera::{
    PlanCanvasRegistry, move_plan_camera, plan_fit_camera, plan_zoom_at, start_plan_camera_tween,
};
use akort_ui_kit::perf::{apply_damped_zoom, apply_pan_delta, apply_pinch_zoom};
use akort_ui_kit::shortcuts::{ZoomIn, ZoomOut, ZoomReset};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

pub(super) fn render_canvas_stage(
    frame: &CanvasFrame,
    geometry: StageGeometry,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let StageGeometry {
        world,
        vp_w,
        vp_h,
        canvas_origin,
    } = geometry;
    let center = (vp_w * 0.5, vp_h * 0.5);

    let stage = div()
        .id("plan-canvas-stage")
        .track_focus(&frame.focus)
        .relative()
        .flex_1()
        .w_full()
        .bg(theme::BG)
        .overflow_hidden()
        .when(frame.dragging, |el| el.cursor(CursorStyle::ClosedHand))
        .when(!frame.dragging && frame.space_held, |el| {
            el.cursor(CursorStyle::OpenHand)
        })
        .on_action(cx.listener(move |_, _: &ZoomReset, window, cx| {
            let to = plan_fit_camera(world, vp_w, vp_h);
            start_plan_camera_tween(window, world, vp_w, vp_h, to, false, cx);
        }))
        .on_action(cx.listener(move |_, _: &ZoomIn, window, cx| {
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                plan_zoom_at(cam, center, cam.zoom * PLAN_ZOOM_STEP);
            });
        }))
        .on_action(cx.listener(move |_, _: &ZoomOut, window, cx| {
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                plan_zoom_at(cam, center, cam.zoom / PLAN_ZOOM_STEP);
            });
        }))
        .on_key_down(cx.listener(|_, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key.as_str() == "space"
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.platform
                && !event.keystroke.modifiers.alt
            {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if !slot.space_held {
                    slot.space_held = true;
                    window.refresh();
                }
            }
        }))
        .on_key_up(cx.listener(|_, event: &KeyUpEvent, window, cx| {
            if event.keystroke.key.as_str() == "space" {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if slot.space_held {
                    slot.space_held = false;
                    window.refresh();
                }
            }
        }))
        .on_scroll(cx.listener(move |_, event: &ScrollEvent, window, cx| {
            let delta = event.delta.pixel_delta(px(24.0));
            let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
            let local_cursor = (
                f32::from(event.position.x) - canvas_origin.0,
                f32::from(event.position.y) - canvas_origin.1,
            );
            let zoom_mod = event.modifiers.control || event.modifiers.platform;
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                if zoom_mod {
                    if dy.abs() > f32::EPSILON {
                        apply_damped_zoom(cam, local_cursor, -dy);
                    }
                } else {
                    apply_pan_delta(cam, dx, dy);
                }
            });
        }))
        .on_pinch(cx.listener(move |_, event: &PinchEvent, window, cx| {
            if event.delta.abs() <= f32::EPSILON {
                return;
            }
            let local_cursor = (
                f32::from(event.position.x) - canvas_origin.0,
                f32::from(event.position.y) - canvas_origin.1,
            );
            move_plan_camera(window, world, vp_w, vp_h, cx, |cam| {
                apply_pinch_zoom(cam, local_cursor, event.delta);
            });
        }));
    with_drag_handlers(stage, &frame.focus, geometry, cx)
}
