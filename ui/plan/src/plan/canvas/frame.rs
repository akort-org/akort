//! Focus, camera and drag state resolved for one canvas frame.

use std::time::Instant;

use gpui::{App, Context, Entity, FocusHandle, Window, WindowId};

use crate::plan::camera::{PlanCanvasRegistry, PlanDragState, PlanSurfaceId, plan_fit_camera};
use akort_ui_kit::layout::Rect;
use akort_ui_kit::perf::{CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN, Camera};
use akort_ui_session::session::DesktopSession;

#[derive(Debug, Clone, Copy)]
pub(super) struct StageGeometry {
    pub(super) world: Rect,
    pub(super) vp_w: f32,
    pub(super) vp_h: f32,
    pub(super) canvas_origin: (f32, f32),
}

pub(super) struct CanvasFrame {
    pub(super) mission_id: String,
    pub(super) focus: FocusHandle,
    pub(super) camera: Camera,
    pub(super) space_held: bool,
    pub(super) dragging: bool,
}

pub(super) fn resolve_canvas_frame(
    session: &DesktopSession,
    mission_id: &str,
    surface: PlanSurfaceId,
    geometry: StageGeometry,
    cx: &mut Context<DesktopSession>,
) -> CanvasFrame {
    let open_windows: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();

    let (window_id, has_focus_handle) = {
        let reg = cx.default_global::<PlanCanvasRegistry>();
        let win_id = reg.resolve_window_id(surface, session, &open_windows);
        let has_handle = reg.slot_mut(win_id).focus_handle.is_some();
        (win_id, has_handle)
    };
    let created_focus = (!has_focus_handle).then(|| cx.focus_handle());
    let reduce_motion = cx.reduce_motion();

    let reg = cx.default_global::<PlanCanvasRegistry>();
    let slot = reg.slot_mut(window_id);
    if let Some(handle) = created_focus {
        slot.focus_handle.get_or_insert(handle);
    }
    let focus = slot
        .focus_handle
        .clone()
        .expect("plan canvas focus handle initialized");
    // A pop-out keeps its mission, so a switch in the main window leaves its camera alone.
    let switched = surface == PlanSurfaceId::MainWindow
        && slot.last_mission_switch_seq != session.mission_switch_seq;
    let mission_changed = slot.last_mission_id != mission_id || switched;
    if mission_changed {
        slot.reset_for_mission_change();
        slot.last_mission_id = mission_id.to_owned();
        slot.last_mission_switch_seq = session.mission_switch_seq;
    }
    let camera = if let Some(tween) = slot.camera_tween {
        if reduce_motion {
            slot.camera_tween = None;
            tween.to
        } else {
            let (sampled, done) = tween.sample(Instant::now());
            if done {
                slot.camera_tween = None;
            }
            sampled
        }
    } else if slot.camera_custom {
        Camera {
            pan: slot.camera.pan,
            zoom: slot.camera.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX),
        }
    } else {
        plan_fit_camera(geometry.world, geometry.vp_w, geometry.vp_h)
    };
    CanvasFrame {
        mission_id: mission_id.to_owned(),
        focus,
        camera,
        space_held: slot.space_held,
        dragging: matches!(slot.drag, PlanDragState::Canvas { .. }),
    }
}

pub(super) fn sync_canvas_window(
    surface: PlanSurfaceId,
    canvas_focus: &FocusHandle,
    session: &Entity<DesktopSession>,
    window: &mut Window,
    cx: &mut App,
) {
    let actual_win_id = window.window_handle().window_id();
    let need_observers = {
        let reg = cx.default_global::<PlanCanvasRegistry>();
        reg.bind_surface(surface, actual_win_id);
        let slot = reg.slot_mut(actual_win_id);
        slot.focus_handle
            .get_or_insert_with(|| canvas_focus.clone());
        if slot.space_held && !canvas_focus.is_focused(window) {
            slot.clear_for_blur();
        }
        if slot.camera_tween.is_none()
            && let Some((final_cam, custom_after)) = slot.pending_camera_commit.take()
        {
            slot.camera = final_cam;
            slot.camera_custom = custom_after;
        }
        slot.window_observers.is_empty()
    };
    if need_observers {
        let blur_handle = canvas_focus.clone();
        let observers = session.update(cx, |_, cx| {
            let act = cx.observe_window_activation(window, move |_, window, cx| {
                if !window.is_window_active() {
                    let win_id = window.window_handle().window_id();
                    if cx
                        .default_global::<PlanCanvasRegistry>()
                        .slot_mut(win_id)
                        .clear_for_blur()
                    {
                        window.refresh();
                    }
                }
            });
            let blur = cx.on_blur(&blur_handle, window, move |_, window, cx| {
                let win_id = window.window_handle().window_id();
                if cx
                    .default_global::<PlanCanvasRegistry>()
                    .slot_mut(win_id)
                    .clear_for_blur()
                {
                    window.refresh();
                }
            });
            vec![act, blur]
        });
        cx.default_global::<PlanCanvasRegistry>()
            .slot_mut(actual_win_id)
            .window_observers = observers;
    }
    let tween_active = cx
        .default_global::<PlanCanvasRegistry>()
        .slot_mut(actual_win_id)
        .camera_tween
        .is_some();
    if tween_active && !cx.reduce_motion() {
        window.request_animation_frame();
    }
}
