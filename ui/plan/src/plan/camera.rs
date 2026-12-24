//! Per-window plan canvas state and camera moves.

use std::collections::HashMap;
use std::time::Instant;

use gpui::{App, FocusHandle, Global, MouseButton, Subscription, Window, WindowId};

use super::summary::PLAN_SUMMARY_STRIP_H;
use super::{PLAN_FIT_BOTTOM, PLAN_FIT_PADDING, PLAN_FOOTER_H};
use akort_ui_kit::layout::{LayoutRects, Rect};
use akort_ui_kit::perf::{CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN, Camera, CameraTween, fit_camera_rect};
use akort_ui_session::session::{DesktopSession, PopoutSurface, WindowSlot};

#[derive(Debug, Clone, Copy, Default)]
pub(super) enum PlanDragState {
    #[default]
    None,
    Canvas {
        button: MouseButton,
        start_mouse: (f32, f32),
        start_camera: Camera,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PlanSurfaceId {
    MainWindow,
    Popout,
}

#[derive(Default)]
pub(super) struct PlanWindowSlot {
    pub(super) camera: Camera,
    pub(super) camera_custom: bool,
    pub(super) camera_tween: Option<CameraTween>,
    pub(super) pending_camera_commit: Option<(Camera, bool)>,
    pub(super) drag: PlanDragState,
    pub(super) focus_handle: Option<FocusHandle>,
    pub(super) space_held: bool,
    pub(super) window_observers: Vec<Subscription>,
    pub(super) last_mission_id: String,
    pub(super) last_mission_switch_seq: u64,
}

impl PlanWindowSlot {
    pub(super) fn reset_for_mission_change(&mut self) {
        self.camera = Camera::default();
        self.camera_custom = false;
        self.camera_tween = None;
        self.pending_camera_commit = None;
        self.drag = PlanDragState::None;
        self.space_held = false;
    }

    pub(super) fn clear_for_blur(&mut self) -> bool {
        let changed = self.space_held || !matches!(self.drag, PlanDragState::None);
        self.space_held = false;
        self.drag = PlanDragState::None;
        changed
    }
}

#[derive(Default)]
pub(super) struct PlanCanvasRegistry {
    windows: HashMap<WindowId, PlanWindowSlot>,
    surface_to_window: HashMap<PlanSurfaceId, WindowId>,
    window_closed_registered: bool,
}

impl Global for PlanCanvasRegistry {}

impl PlanCanvasRegistry {
    pub(super) fn slot_mut(&mut self, window_id: WindowId) -> &mut PlanWindowSlot {
        self.windows.entry(window_id).or_default()
    }

    pub(super) fn bind_surface(&mut self, surface: PlanSurfaceId, actual_id: WindowId) {
        if let Some(prev_id) = self.surface_to_window.insert(surface, actual_id)
            && prev_id != actual_id
            && let Some(prev_slot) = self.windows.remove(&prev_id)
        {
            let keep_existing = self.windows.get(&actual_id).is_some_and(|existing| {
                existing.camera_custom
                    || existing.focus_handle.is_some()
                    || existing.camera_tween.is_some()
            });
            if !keep_existing {
                self.windows.insert(actual_id, prev_slot);
            }
        }
    }

    fn remove_window(&mut self, window_id: WindowId) {
        self.windows.remove(&window_id);
        self.surface_to_window.retain(|_, id| *id != window_id);
    }

    pub(super) fn resolve_window_id(
        &mut self,
        surface: PlanSurfaceId,
        session: &DesktopSession,
        open_windows: &[WindowId],
    ) -> WindowId {
        if let Some(&bound) = self.surface_to_window.get(&surface)
            && (open_windows.is_empty() || open_windows.contains(&bound))
        {
            return bound;
        }
        match surface {
            PlanSurfaceId::MainWindow => {
                if let Some(main_id) = session.main_window_id {
                    self.bind_surface(surface, main_id);
                    return main_id;
                }
                let fallback = WindowId::from(0);
                self.surface_to_window.insert(surface, fallback);
                fallback
            }
            PlanSurfaceId::Popout => {
                for (key, slot) in &session.window_registry {
                    if key.surface == PopoutSurface::Plan
                        && let WindowSlot::Open(handle) = slot
                    {
                        let id = handle.window_id();
                        self.bind_surface(surface, id);
                        return id;
                    }
                }
                let fallback = WindowId::from(1u64 << 62);
                self.surface_to_window.insert(surface, fallback);
                fallback
            }
        }
    }
}

pub(super) fn ensure_plan_window_closed_observer(cx: &mut App) {
    let need = {
        let reg = cx.default_global::<PlanCanvasRegistry>();
        if reg.window_closed_registered {
            false
        } else {
            reg.window_closed_registered = true;
            true
        }
    };
    if need {
        cx.on_window_closed(|cx, window_id| {
            if cx.has_global::<PlanCanvasRegistry>() {
                cx.global_mut::<PlanCanvasRegistry>()
                    .remove_window(window_id);
            }
        })
        .detach();
    }
}

pub(super) fn plan_surface_for_layout(layout: &LayoutRects) -> PlanSurfaceId {
    if layout.coordinator.w <= 0.0 && layout.status.h <= 0.0 {
        PlanSurfaceId::Popout
    } else {
        PlanSurfaceId::MainWindow
    }
}

pub(super) fn plan_fit_camera(world: Rect, viewport_w: f32, viewport_h: f32) -> Camera {
    if world.w <= 0.0 || world.h <= 0.0 || viewport_w <= 0.0 || viewport_h <= 0.0 {
        return Camera::default();
    }
    fit_camera_rect(
        world.x,
        world.y,
        world.right(),
        world.bottom(),
        viewport_w,
        (viewport_h - PLAN_FIT_BOTTOM).max(1.0),
        PLAN_FIT_PADDING,
    )
}

pub(super) fn plan_effective_camera(
    slot: &PlanWindowSlot,
    world: Rect,
    vp_w: f32,
    vp_h: f32,
) -> Camera {
    if let Some(tween) = slot.camera_tween {
        return tween.sample(Instant::now()).0;
    }
    if slot.camera_custom {
        Camera {
            pan: slot.camera.pan,
            zoom: slot.camera.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX),
        }
    } else {
        plan_fit_camera(world, vp_w, vp_h)
    }
}

pub(super) fn move_plan_camera(
    window: &mut Window,
    world: Rect,
    vp_w: f32,
    vp_h: f32,
    cx: &mut App,
    f: impl FnOnce(&mut Camera),
) {
    let win_id = window.window_handle().window_id();
    let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
    let mut cam = plan_effective_camera(slot, world, vp_w, vp_h);
    slot.camera_tween = None;
    slot.pending_camera_commit = None;
    f(&mut cam);
    cam.zoom = cam.zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX);
    slot.camera = cam;
    slot.camera_custom = true;
    window.refresh();
}

pub(super) fn start_plan_camera_tween(
    window: &mut Window,
    world: Rect,
    vp_w: f32,
    vp_h: f32,
    to: Camera,
    custom_after: bool,
    cx: &mut App,
) {
    let win_id = window.window_handle().window_id();
    let reduce = cx.reduce_motion();
    let slot = cx.default_global::<PlanCanvasRegistry>().slot_mut(win_id);
    let from = plan_effective_camera(slot, world, vp_w, vp_h);
    let already_close = (from.pan.0 - to.pan.0).abs() < 0.5
        && (from.pan.1 - to.pan.1).abs() < 0.5
        && (from.zoom - to.zoom).abs() < 1e-4;
    if reduce || already_close {
        slot.camera_tween = None;
        slot.pending_camera_commit = None;
        slot.camera = to;
        slot.camera_custom = custom_after;
        window.refresh();
        return;
    }
    slot.camera_tween = Some(CameraTween::new(from, to, Instant::now()));
    slot.pending_camera_commit = Some((to, custom_after));
    window.refresh();
}

pub(super) fn plan_zoom_at(cam: &mut Camera, anchor: (f32, f32), target_zoom: f32) {
    cam.zoom_at(anchor, target_zoom.clamp(CAMERA_ZOOM_MIN, CAMERA_ZOOM_MAX));
}

pub fn plan_canvas_viewport(layout: &LayoutRects) -> (f32, f32, (f32, f32)) {
    let vp_w = layout.panel_body.w.max(1.0);
    let vp_h = (layout.panel_body.h - PLAN_SUMMARY_STRIP_H - PLAN_FOOTER_H).max(1.0);
    let canvas_origin = (
        layout.panel_body.x,
        layout.panel_body.y + PLAN_SUMMARY_STRIP_H,
    );
    (vp_w, vp_h, canvas_origin)
}
