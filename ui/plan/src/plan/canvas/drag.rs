//! Drag-to-pan handlers for the canvas stage.

use gpui::{
    Context, Div, FocusHandle, InteractiveElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Stateful,
};

use super::frame::StageGeometry;
use crate::plan::camera::{PlanCanvasRegistry, PlanDragState, plan_effective_camera};
use akort_ui_kit::perf::{CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN, Camera};
use akort_ui_session::session::DesktopSession;

pub(super) fn with_drag_handlers(
    stage: Stateful<Div>,
    canvas_focus: &FocusHandle,
    geometry: StageGeometry,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let StageGeometry {
        world, vp_w, vp_h, ..
    } = geometry;
    let capture_focus = canvas_focus.clone();
    let down_focus = canvas_focus.clone();

    stage
        .capture_any_mouse_down(cx.listener(move |_, event: &MouseDownEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            let space_down = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(win_id)
                .space_held;
            let pan_override = event.button == MouseButton::Middle
                || (event.button == MouseButton::Left && space_down);
            if !pan_override {
                return;
            }
            cx.stop_propagation();
            capture_focus.focus(window, cx);
            let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
            let start_camera = plan_effective_camera(slot, world, vp_w, vp_h);
            slot.camera_tween = None;
            slot.pending_camera_commit = None;
            slot.drag = PlanDragState::Canvas {
                button: event.button,
                start_mouse: (f32::from(event.position.x), f32::from(event.position.y)),
                start_camera,
            };
            window.refresh();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                down_focus.focus(window, cx);
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                let start_camera = plan_effective_camera(slot, world, vp_w, vp_h);
                slot.camera_tween = None;
                slot.pending_camera_commit = None;
                slot.drag = PlanDragState::Canvas {
                    button: MouseButton::Left,
                    start_mouse: (f32::from(event.position.x), f32::from(event.position.y)),
                    start_camera,
                };
                window.refresh();
            }),
        )
        .on_mouse_move(cx.listener(|_, event: &MouseMoveEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            let state = cx
                .default_global::<PlanCanvasRegistry>()
                .slot_mut(win_id)
                .drag;
            if let PlanDragState::Canvas {
                button,
                start_mouse,
                start_camera,
            } = state
            {
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if event.pressed_button != Some(button) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                    return;
                }
                let zoom = start_camera.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX);
                let dx = f32::from(event.position.x) - start_mouse.0;
                let dy = f32::from(event.position.y) - start_mouse.1;
                slot.camera = Camera {
                    pan: (
                        start_camera.pan.0 - dx / zoom,
                        start_camera.pan.1 - dy / zoom,
                    ),
                    zoom,
                };
                slot.camera_custom = true;
                window.refresh();
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
                if matches!(slot.drag, PlanDragState::Canvas { .. }) {
                    slot.drag = PlanDragState::None;
                    window.refresh();
                }
            }),
        )
}
