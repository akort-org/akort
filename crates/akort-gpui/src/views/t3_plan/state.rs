//! Per-window UI state for the T3 Plan views (DAG, Tree, Findings) and the Node Inspector.
//!
//! One [`T3PlanWindowSlot`] lives per window inside the [`T3PlanUiRegistry`] GPUI global, so the
//! main window and any pop-out keep independent selection, filters and cameras. The slot holds
//! no T3 data, only view state; the plan itself is always read from the shared
//! `HistoryWorkspace`.
//!
//! Interface contract (shared with `dag.rs` and `mod.rs`):
//! * `mod.rs` calls [`resolve_window_id`] then [`begin_frame`] once per render and builds a
//!   [`PlanViewCtx`] from the returned [`T3PlanUiSnapshot`].
//! * `dag.rs` writes the painted canvas rectangle to [`T3PlanWindowSlot::stage_bounds`] and the
//!   current layout world to [`T3PlanWindowSlot::last_world`] from its canvas prepaint, installs
//!   the blur observers (see [`install_window_observers`]), reads the camera through
//!   [`effective_camera`], and consumes [`T3PlanWindowSlot::pending_focus_node`] to centre a node.
//! * `RootView` forwards zoom/escape through [`zoom_in`], [`zoom_out`], [`zoom_reset`],
//!   [`clear_selection_for_escape`] and [`focus_node_in_dag`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    App, Bounds, ClickEvent, Context, FocusHandle, Global, MouseButton, Pixels, Subscription,
    Window, WindowId,
};

use super::graph::{
    DependencyHighlight, FilteredPlan, PlanEdgeKind, PlanFilter, PlanNodeKind, PlanNodeStatus,
    T3PlanDagLayout, layout_history_plan_dag,
};
use crate::layout::{LayoutRects, Rect};
use crate::local_history::{HistoryPlan, HistoryWorkspace};
use crate::perf::{Camera, CameraTween};
use crate::session::DesktopSession;
use crate::views::t3_panels::ThreadNavigation;

pub const T3_ZOOM_MIN: f32 = 0.10;
pub const T3_ZOOM_MAX: f32 = 2.0;
pub const T3_FIT_PADDING: f32 = 28.0;
pub const T3_PLAN_ZOOM_STEP: f32 = 1.25;

/// The three sub-views of the Plan panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum T3PlanSubView {
    #[default]
    Dag,
    Tree,
    Findings,
}

impl T3PlanSubView {
    pub const ALL: [Self; 3] = [Self::Dag, Self::Tree, Self::Findings];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Dag => "DAG",
            Self::Tree => "Tree",
            Self::Findings => "Findings",
        }
    }
}

/// In-flight pointer drag on the DAG stage.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum T3PlanDragState {
    #[default]
    None,
    Canvas {
        button: MouseButton,
        start_mouse: (f32, f32),
        start_camera: Camera,
    },
    /// Dragging the viewport rectangle on the minimap.
    Minimap,
}

/// A camera whose viewport centre sits on `center` (world coordinates) at `zoom`.
pub fn centered_camera(center: (f32, f32), viewport: (f32, f32), zoom: f32) -> Camera {
    Camera {
        pan: (
            center.0 - viewport.0 / (2.0 * zoom),
            center.1 - viewport.1 / (2.0 * zoom),
        ),
        zoom,
    }
}

/// Centres `rect` in a `vp_w` x `vp_h` stage at `zoom` (used by "Focus in DAG").
pub fn center_camera_on_rect(rect: Rect, zoom: f32, vp_w: f32, vp_h: f32) -> Camera {
    centered_camera(
        (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5),
        (vp_w, vp_h),
        zoom.clamp(T3_ZOOM_MIN, T3_ZOOM_MAX),
    )
}

/// Fit `world` into the stage with [`T3_FIT_PADDING`]; never enlarges beyond 100%.
pub fn fit_camera(world: Rect, vp_w: f32, vp_h: f32) -> Camera {
    if world.w <= 0.0 || world.h <= 0.0 || vp_w <= 0.0 || vp_h <= 0.0 {
        return Camera::default();
    }
    let avail_w = (vp_w - 2.0 * T3_FIT_PADDING).max(1.0);
    let avail_h = (vp_h - 2.0 * T3_FIT_PADDING).max(1.0);
    let zoom = (avail_w / world.w)
        .min(avail_h / world.h)
        .clamp(T3_ZOOM_MIN, 1.0);
    center_camera_on_rect(world, zoom, vp_w, vp_h)
}

pub fn initial_camera(world: Rect, vp_w: f32, vp_h: f32) -> Camera {
    let fit = fit_camera(world, vp_w, vp_h);
    if fit.zoom >= 0.85 {
        fit
    } else {
        Camera {
            pan: (
                world.x - T3_FIT_PADDING / 0.90,
                world.y - T3_FIT_PADDING / 0.90,
            ),
            zoom: 0.90,
        }
    }
}

/// Zooms around a stage-local anchor, clamped to the Plan zoom range.
pub fn zoom_at(camera: &mut Camera, anchor: (f32, f32), target_zoom: f32) {
    camera.zoom_at(anchor, target_zoom.clamp(T3_ZOOM_MIN, T3_ZOOM_MAX));
}

/// The camera a frame should paint with right now (tween, then custom, then auto-fit).
pub fn effective_camera(slot: &T3PlanWindowSlot, world: Rect, vp_w: f32, vp_h: f32) -> Camera {
    slot.effective_camera(world, (vp_w, vp_h), Instant::now())
}

/// Applies an immediate camera edit (wheel, pan, step zoom) and marks the camera custom.
pub fn move_camera(
    window: &mut Window,
    world: Rect,
    vp_w: f32,
    vp_h: f32,
    cx: &mut App,
    f: impl FnOnce(&mut Camera),
) {
    let window_id = window.window_handle().window_id();
    update_slot(cx, window_id, |slot| {
        let mut camera = slot.effective_camera(world, (vp_w, vp_h), Instant::now());
        slot.camera_tween = None;
        slot.pending_camera_commit = None;
        f(&mut camera);
        camera.zoom = camera.zoom.clamp(T3_ZOOM_MIN, T3_ZOOM_MAX);
        slot.camera = camera;
        slot.camera_custom = true;
    });
    window.refresh();
}

/// Animates to `to` (instantly when motion is reduced) and records whether the result is custom.
pub fn start_camera_tween(
    window: &mut Window,
    world: Rect,
    vp_w: f32,
    vp_h: f32,
    to: Camera,
    custom_after: bool,
    cx: &mut App,
) {
    let window_id = window.window_handle().window_id();
    let reduce = cx.reduce_motion();
    update_slot(cx, window_id, |slot| {
        slot.last_world = world;
        slot.animate_to(to, custom_after, reduce, (vp_w, vp_h), Instant::now());
    });
    window.refresh();
}

/// All view state for one window. Defaults match the contract: DAG sub-view, Hide done on.
#[derive(PartialEq, Eq)]
struct DagCacheKey {
    plan_id: String,
    visible_nodes: Vec<(String, PlanNodeStatus, i64)>,
    visible_edges: Vec<(String, String, bool, PlanEdgeKind)>,
}

pub struct T3PlanWindowSlot {
    pub sub_view: T3PlanSubView,
    pub hide_done: bool,
    pub status_filter: Option<PlanNodeStatus>,
    pub kind_filter: Option<PlanNodeKind>,
    pub search_query: String,
    pub selected_plan_id: Option<String>,
    pub selected_node_id: Option<String>,
    pub collapsed_tree_nodes: HashSet<String>,
    pub camera: Camera,
    pub camera_custom: bool,
    pub camera_tween: Option<CameraTween>,
    pub pending_camera_commit: Option<(Camera, bool)>,
    pub drag: T3PlanDragState,
    pub focus_handle: Option<FocusHandle>,
    pub space_held: bool,
    /// Actual painted stage rectangle, captured during canvas prepaint (window coordinates).
    pub stage_bounds: Option<Bounds<Pixels>>,
    pub window_observers: Vec<Subscription>,
    pub last_thread_id: String,
    pub last_plan_key: String,
    /// World rectangle of the laid-out visible plan, written by `dag.rs`.
    pub last_world: Rect,
    /// Node the next DAG layout should centre on at 100% zoom.
    pub pending_focus_node: Option<String>,
    dag_cache: Option<(DagCacheKey, Arc<T3PlanDagLayout>)>,
}

impl Default for T3PlanWindowSlot {
    fn default() -> Self {
        Self {
            sub_view: T3PlanSubView::Dag,
            hide_done: true,
            status_filter: None,
            kind_filter: None,
            search_query: String::new(),
            selected_plan_id: None,
            selected_node_id: None,
            collapsed_tree_nodes: HashSet::new(),
            camera: Camera::default(),
            camera_custom: false,
            camera_tween: None,
            pending_camera_commit: None,
            drag: T3PlanDragState::None,
            focus_handle: None,
            space_held: false,
            stage_bounds: None,
            window_observers: Vec::new(),
            last_thread_id: String::new(),
            last_plan_key: String::new(),
            last_world: Rect::default(),
            pending_focus_node: None,
            dag_cache: None,
        }
    }
}

impl T3PlanWindowSlot {
    pub fn dag_layout(&mut self, filtered: &FilteredPlan<'_>) -> Arc<T3PlanDagLayout> {
        let plan = filtered.plan;
        let key = DagCacheKey {
            plan_id: plan.id.clone(),
            visible_nodes: filtered
                .visible_nodes
                .iter()
                .map(|n| (n.id.clone(), filtered.effective_statuses[&n.id], n.sort_key))
                .collect(),
            visible_edges: filtered
                .visible_edges
                .iter()
                .map(|e| {
                    (
                        e.prerequisite_id.clone(),
                        e.dependent_id.clone(),
                        e.transitive,
                        e.kind,
                    )
                })
                .collect(),
        };
        if let Some((cached_key, layout)) = &self.dag_cache
            && cached_key == &key
        {
            return Arc::clone(layout);
        }
        let layout = Arc::new(layout_history_plan_dag(filtered));
        self.dag_cache = Some((key, Arc::clone(&layout)));
        layout
    }
    /// The filter the graph layer should apply for the current toggles.
    pub fn filter(&self) -> PlanFilter {
        PlanFilter {
            hide_done: self.hide_done,
            status: self.status_filter,
            kind: self.kind_filter,
            query: self.search_query.clone(),
        }
    }

    /// Drop any custom camera so the next frame re-fits the plan.
    pub fn reset_camera(&mut self) {
        self.camera = Camera::default();
        self.camera_custom = false;
        self.camera_tween = None;
        self.pending_camera_commit = None;
        self.drag = T3PlanDragState::None;
    }

    /// Visibility changed (Hide done, status, kind or search): re-fit the camera.
    fn on_visibility_changed(&mut self) {
        self.reset_camera();
    }

    /// Resets view state when the thread or plan changes. Returns `true` when a reset happened.
    pub fn sync_context(&mut self, thread_id: &str, plan_key: &str) -> bool {
        let thread_changed = self.last_thread_id != thread_id;
        let plan_changed = self.last_plan_key != plan_key;
        if !thread_changed && !plan_changed {
            return false;
        }
        if thread_changed {
            self.sub_view = T3PlanSubView::Dag;
            self.hide_done = true;
            self.status_filter = None;
            self.kind_filter = None;
            self.search_query.clear();
        }
        self.selected_node_id = None;
        self.collapsed_tree_nodes.clear();
        self.pending_focus_node = None;
        self.dag_cache = None;
        self.last_world = Rect::default();
        self.reset_camera();
        self.last_thread_id = thread_id.to_owned();
        self.last_plan_key = plan_key.to_owned();
        true
    }

    pub fn set_sub_view(&mut self, view: T3PlanSubView) {
        self.sub_view = view;
        self.clear_for_blur();
    }

    pub fn select_plan(&mut self, plan_id: &str) {
        self.selected_plan_id = Some(plan_id.to_owned());
    }

    pub fn select_node(&mut self, node_id: Option<String>) {
        self.selected_node_id = node_id;
    }

    pub fn set_hide_done(&mut self, hide_done: bool) {
        if self.hide_done != hide_done {
            self.hide_done = hide_done;
            self.on_visibility_changed();
        }
    }

    /// Clicking a status counter filters to it; picking `Done` also reveals done nodes.
    pub fn toggle_status_filter(&mut self, status: PlanNodeStatus) {
        if self.status_filter == Some(status) {
            self.status_filter = None;
        } else {
            self.status_filter = Some(status);
            if status == PlanNodeStatus::Done {
                self.hide_done = false;
            }
        }
        self.on_visibility_changed();
    }

    pub fn toggle_kind_filter(&mut self, kind: PlanNodeKind) {
        self.kind_filter = if self.kind_filter == Some(kind) {
            None
        } else {
            Some(kind)
        };
        self.on_visibility_changed();
    }

    /// Back to the defaults: Hide done on, no status/kind/search filter.
    pub fn reset_filters(&mut self) {
        self.hide_done = true;
        self.status_filter = None;
        self.kind_filter = None;
        self.search_query.clear();
        self.on_visibility_changed();
    }

    /// Show everything: used by "Show N done nodes" and when jumping to a hidden node.
    pub fn show_all(&mut self) {
        self.hide_done = false;
        self.status_filter = None;
        self.kind_filter = None;
        self.search_query.clear();
        self.on_visibility_changed();
    }

    pub fn toggle_collapsed(&mut self, node_id: &str) {
        if !self.collapsed_tree_nodes.remove(node_id) {
            self.collapsed_tree_nodes.insert(node_id.to_owned());
        }
    }

    pub fn expand_all(&mut self) {
        self.collapsed_tree_nodes.clear();
    }

    pub fn collapse_all<I: IntoIterator<Item = String>>(&mut self, parent_ids: I) {
        self.collapsed_tree_nodes = parent_ids.into_iter().collect();
    }

    /// Jumps to `node_id` in the DAG. A node hidden by the current filters unhides everything so
    /// the camera has a card to centre on.
    pub fn jump_to_node(&mut self, node_id: &str, currently_visible: bool) {
        if !currently_visible {
            self.show_all();
        }
        self.sub_view = T3PlanSubView::Dag;
        self.selected_node_id = Some(node_id.to_owned());
        self.pending_focus_node = Some(node_id.to_owned());
    }

    /// Clears blur-sensitive input state. Returns `true` when something changed.
    pub fn clear_for_blur(&mut self) -> bool {
        let changed = self.space_held || !matches!(self.drag, T3PlanDragState::None);
        self.space_held = false;
        self.drag = T3PlanDragState::None;
        changed
    }

    /// Stage size in logical pixels, when a frame has been painted.
    pub fn viewport(&self) -> Option<(f32, f32)> {
        let bounds = self.stage_bounds?;
        let size = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        (size.0 > 0.0 && size.1 > 0.0).then_some(size)
    }

    /// The single camera source of truth: tween, then custom, then auto-fit.
    pub fn effective_camera(&self, world: Rect, viewport: (f32, f32), now: Instant) -> Camera {
        if let Some(tween) = self.camera_tween {
            return tween.sample(now).0;
        }
        if self.camera_custom {
            return Camera {
                pan: self.camera.pan,
                zoom: self.camera.zoom.clamp(T3_ZOOM_MIN, T3_ZOOM_MAX),
            };
        }
        initial_camera(world, viewport.0, viewport.1)
    }

    /// Moves to `to`, tweening unless motion is reduced or the camera is already there.
    pub fn animate_to(
        &mut self,
        to: Camera,
        custom_after: bool,
        reduce_motion: bool,
        viewport: (f32, f32),
        now: Instant,
    ) {
        let from = self.effective_camera(self.last_world, viewport, now);
        let already_close = (from.pan.0 - to.pan.0).abs() < 0.5
            && (from.pan.1 - to.pan.1).abs() < 0.5
            && (from.zoom - to.zoom).abs() < 1e-4;
        if reduce_motion || already_close {
            self.camera_tween = None;
            self.pending_camera_commit = None;
            self.camera = to;
            self.camera_custom = custom_after;
            return;
        }
        self.camera_tween = Some(CameraTween::new(from, to, now));
        self.pending_camera_commit = Some((to, custom_after));
    }

    /// Zoom around the stage centre by `factor` (immediate, like wheel zoom). Needs a painted frame.
    pub fn zoom_step(&mut self, factor: f32, now: Instant) -> bool {
        let Some(viewport) = self.viewport() else {
            return false;
        };
        let mut camera = self.effective_camera(self.last_world, viewport, now);
        let anchor = (viewport.0 * 0.5, viewport.1 * 0.5);
        camera.zoom_at(
            anchor,
            (camera.zoom * factor).clamp(T3_ZOOM_MIN, T3_ZOOM_MAX),
        );
        self.camera_tween = None;
        self.pending_camera_commit = None;
        self.camera = camera;
        self.camera_custom = true;
        true
    }

    /// Animates back to the auto-fit camera.
    pub fn fit(&mut self, reduce_motion: bool, now: Instant) -> bool {
        let Some(viewport) = self.viewport() else {
            self.reset_camera();
            return true;
        };
        let to = fit_camera(self.last_world, viewport.0, viewport.1);
        self.animate_to(to, true, reduce_motion, viewport, now);
        true
    }
}

/// Window-keyed slots, installed as a GPUI global.
#[derive(Default)]
pub struct T3PlanUiRegistry {
    windows: HashMap<WindowId, T3PlanWindowSlot>,
    window_closed_registered: bool,
}

impl Global for T3PlanUiRegistry {}

impl T3PlanUiRegistry {
    pub fn slot_mut(&mut self, window_id: WindowId) -> &mut T3PlanWindowSlot {
        self.windows.entry(window_id).or_default()
    }

    pub fn remove_window(&mut self, window_id: WindowId) {
        self.windows.remove(&window_id);
    }
}

/// Registers the one-time cleanup that frees a window's slot (and its observers) on close.
pub fn ensure_window_closed_observer(cx: &mut App) {
    let need = {
        let registry = cx.default_global::<T3PlanUiRegistry>();
        if registry.window_closed_registered {
            false
        } else {
            registry.window_closed_registered = true;
            true
        }
    };
    if need {
        cx.on_window_closed(|cx, window_id| {
            if cx.has_global::<T3PlanUiRegistry>() {
                cx.global_mut::<T3PlanUiRegistry>().remove_window(window_id);
            }
        })
        .detach();
    }
}

/// Runs `f` on the window's slot, creating it on first use.
pub fn update_slot<R>(
    cx: &mut App,
    window_id: WindowId,
    f: impl FnOnce(&mut T3PlanWindowSlot) -> R,
) -> R {
    f(cx.default_global::<T3PlanUiRegistry>().slot_mut(window_id))
}

/// The registry key for the window that renders the Plan panel.
pub fn resolve_window_id(session: &DesktopSession, cx: &App) -> WindowId {
    session
        .main_window_id
        .or_else(|| cx.windows().first().map(|handle| handle.window_id()))
        .unwrap_or_else(|| WindowId::from(0))
}

/// A cloned, render-time copy of the slot toggles (cheap: filters plus one small set).
#[derive(Debug, Clone)]
pub struct T3PlanUiSnapshot {
    pub sub_view: T3PlanSubView,
    pub hide_done: bool,
    pub status_filter: Option<PlanNodeStatus>,
    pub kind_filter: Option<PlanNodeKind>,
    pub search_query: String,
    pub selected_plan_id: Option<String>,
    pub selected_node_id: Option<String>,
    pub collapsed: HashSet<String>,
}

impl T3PlanUiSnapshot {
    pub fn filter(&self) -> PlanFilter {
        PlanFilter {
            hide_done: self.hide_done,
            status: self.status_filter,
            kind: self.kind_filter,
            query: self.search_query.clone(),
        }
    }
}

/// Picks the plan to show: the selected one when it still exists, else the first (active) one.
pub fn resolve_plan<'a>(
    plans: &'a [HistoryPlan],
    selected: Option<&str>,
) -> Option<&'a HistoryPlan> {
    selected
        .and_then(|id| plans.iter().find(|plan| plan.id == id))
        .or_else(|| plans.first())
}

/// Syncs the slot with the current thread and plan list, then snapshots it for rendering.
///
/// Resets selection, collapse state and camera when the thread or plan changes, repairs a stale
/// plan selection, and drops a node selection that no longer exists in the plan.
pub fn begin_frame(
    cx: &mut App,
    window_id: WindowId,
    thread_id: &str,
    plans: &[HistoryPlan],
) -> T3PlanUiSnapshot {
    ensure_window_closed_observer(cx);
    update_slot(cx, window_id, |slot| {
        let plan = resolve_plan(plans, slot.selected_plan_id.as_deref());
        slot.selected_plan_id = plan.map(|plan| plan.id.clone());
        let plan_key = plan.map_or_else(String::new, |plan| plan.id.clone());
        slot.sync_context(thread_id, &plan_key);
        if let (Some(plan), Some(selected)) = (plan, slot.selected_node_id.as_deref())
            && !plan.nodes.iter().any(|node| node.id == selected)
        {
            slot.selected_node_id = None;
        }
        let filter = slot.filter();
        T3PlanUiSnapshot {
            sub_view: slot.sub_view,
            hide_done: filter.hide_done,
            status_filter: filter.status,
            kind_filter: filter.kind,
            search_query: filter.query,
            selected_plan_id: slot.selected_plan_id.clone(),
            selected_node_id: slot.selected_node_id.clone(),
            collapsed: slot.collapsed_tree_nodes.clone(),
        }
    })
}

/// Builds a click/mouse listener that mutates the window slot, stops propagation (so nested
/// clickables never also fire their parent) and re-renders.
pub fn on_slot<E: 'static>(
    cx: &mut Context<DesktopSession>,
    window_id: WindowId,
    f: impl Fn(&mut T3PlanWindowSlot) + 'static,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    cx.listener(move |_, _: &E, window, cx| {
        cx.stop_propagation();
        update_slot(cx, window_id, &f);
        window.refresh();
        cx.notify();
    })
}

/// Click listener that opens a thread through the shared navigation callback. Stops propagation
/// so a row or card behind the button is not also selected.
pub fn on_open_thread(
    on_navigate: &ThreadNavigation,
    thread_id: String,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let navigate = on_navigate.clone();
    move |_, _, cx| {
        cx.stop_propagation();
        navigate(thread_id.clone(), cx);
    }
}
/// Everything a Plan sub-view needs to render, assembled once per frame by `mod.rs`.
pub struct PlanViewCtx<'a> {
    pub workspace: &'a HistoryWorkspace,
    pub plan: &'a HistoryPlan,
    pub filtered: &'a FilteredPlan<'a>,
    pub highlight: &'a DependencyHighlight,
    pub ui: &'a T3PlanUiSnapshot,
    pub layout: &'a LayoutRects,
    pub bump: f32,
    pub on_navigate: &'a ThreadNavigation,
    pub window_id: WindowId,
}

impl PlanViewCtx<'_> {
    /// Whether a node is currently drawn (not hidden by Hide done or a filter).
    pub fn is_visible(&self, node_id: &str) -> bool {
        self.filtered.visible_ids.contains(node_id)
    }
}

// --- helpers for `RootView` -------------------------------------------------------------------

fn current_window_id(window: &Window) -> WindowId {
    window.window_handle().window_id()
}

/// Zoom in around the stage centre. Returns `true` when the DAG consumed the shortcut.
pub fn zoom_in(window: &mut Window, cx: &mut App) -> bool {
    zoom_by(window, cx, T3_PLAN_ZOOM_STEP)
}

/// Zoom out around the stage centre. Returns `true` when the DAG consumed the shortcut.
pub fn zoom_out(window: &mut Window, cx: &mut App) -> bool {
    zoom_by(window, cx, 1.0 / T3_PLAN_ZOOM_STEP)
}

fn zoom_by(window: &mut Window, cx: &mut App, factor: f32) -> bool {
    let window_id = current_window_id(window);
    let changed = update_slot(cx, window_id, |slot| {
        slot.sub_view == T3PlanSubView::Dag && slot.zoom_step(factor, Instant::now())
    });
    if changed {
        window.refresh();
    }
    changed
}

/// `ZoomReset` fits the plan to the stage. Returns `true` when the DAG consumed the shortcut.
pub fn zoom_reset(window: &mut Window, cx: &mut App) -> bool {
    let window_id = current_window_id(window);
    let reduce = cx.reduce_motion();
    let changed = update_slot(cx, window_id, |slot| {
        slot.sub_view == T3PlanSubView::Dag && slot.fit(reduce, Instant::now())
    });
    if changed {
        window.refresh();
    }
    changed
}

/// Escape closes the Node Inspector by clearing the selection. Returns `true` when it did.
pub fn clear_selection_for_escape(window: &mut Window, cx: &mut App) -> bool {
    let window_id = current_window_id(window);
    let cleared = update_slot(cx, window_id, |slot| slot.selected_node_id.take().is_some());
    if cleared {
        window.refresh();
    }
    cleared
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_history::{HistoryPlan, HistoryPlanEdge, HistoryPlanNode};
    use gpui::{point, px, size};

    #[test]
    fn dag_cache_reuses_and_invalidates_layout() {
        let mut plan = HistoryPlan {
            id: "plan".into(),
            nodes: vec![node("a")],
            ..Default::default()
        };
        let mut slot = T3PlanWindowSlot::default();
        let filter = PlanFilter::default();
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        let first = slot.dag_layout(&filtered);
        assert!(Arc::ptr_eq(&first, &slot.dag_layout(&filtered)));
        plan.revision += 1;
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        let revised = slot.dag_layout(&filtered);
        assert!(Arc::ptr_eq(&first, &revised));
        let filter = PlanFilter {
            hide_done: false,
            ..filter
        };
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        let changed_filter = slot.dag_layout(&filtered);
        assert!(Arc::ptr_eq(&revised, &changed_filter));
        plan.nodes.push(node("b"));
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        let added_node = slot.dag_layout(&filtered);
        assert!(!Arc::ptr_eq(&changed_filter, &added_node));
        plan.edges.push(HistoryPlanEdge {
            prerequisite_id: "a".into(),
            dependent_id: "b".into(),
        });
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        let added_edge = slot.dag_layout(&filtered);
        assert!(!Arc::ptr_eq(&added_node, &added_edge));
        plan.id = "other".into();
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        assert!(!Arc::ptr_eq(&added_edge, &slot.dag_layout(&filtered)));
        plan.nodes[0].status = "running".into();
        let filter = PlanFilter::default();
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        let running = slot.dag_layout(&filtered);
        assert!(running.nodes.iter().any(|n| n.id == "a"));
        let revision_and_counts = (plan.revision, plan.nodes.len(), plan.edges.len());
        plan.nodes[0].status = "done".into();
        assert_eq!(
            revision_and_counts,
            (plan.revision, plan.nodes.len(), plan.edges.len())
        );
        let filtered = super::super::graph::build_filtered_plan(&plan, &filter);
        let done = slot.dag_layout(&filtered);
        assert!(!Arc::ptr_eq(&running, &done));
        assert!(!done.nodes.iter().any(|n| n.id == "a"));
    }

    fn node(id: &str) -> HistoryPlanNode {
        HistoryPlanNode {
            id: id.into(),
            title: format!("Node {id}"),
            kind: "build".into(),
            status: "pending".into(),
            review_pending: false,
            sort_key: 0,
            revision: 1,
            thread_id: None,
            done_via: None,
            head_sha: None,
            owned_files: Vec::new(),
            produces: Vec::new(),
            consumes: Vec::new(),
            spec: None,
            notes: None,
        }
    }

    fn plan(id: &str, nodes: &[&str]) -> HistoryPlan {
        HistoryPlan {
            id: id.into(),
            title: format!("Plan {id}"),
            state: "active".into(),
            revision: 1,
            review_state: "none".into(),
            compacted_count: 0,
            truncated_nodes: false,
            nodes: nodes.iter().map(|id| node(id)).collect(),
            edges: Vec::new(),
            findings: Vec::new(),
            decisions: Vec::new(),
        }
    }

    fn painted(slot: &mut T3PlanWindowSlot, w: f32, h: f32) {
        slot.stage_bounds = Some(Bounds::new(point(px(10.0), px(40.0)), size(px(w), px(h))));
    }

    #[test]
    fn defaults_hide_done_and_open_on_the_dag() {
        let slot = T3PlanWindowSlot::default();
        assert_eq!(slot.sub_view, T3PlanSubView::Dag);
        assert!(slot.hide_done);
        assert!(!slot.filter().is_non_default());
        assert!(!slot.camera_custom && slot.camera_tween.is_none());
    }

    #[test]
    fn visibility_changes_refit_the_camera() {
        let mut slot = T3PlanWindowSlot {
            camera_custom: true,
            camera: Camera {
                pan: (9.0, 9.0),
                zoom: 0.5,
            },
            ..T3PlanWindowSlot::default()
        };
        slot.set_hide_done(false);
        assert!(!slot.camera_custom);
        assert_eq!(slot.camera, Camera::default());

        slot.camera_custom = true;
        slot.toggle_kind_filter(PlanNodeKind::Lane);
        assert!(!slot.camera_custom);
        assert_eq!(slot.kind_filter, Some(PlanNodeKind::Lane));
        slot.toggle_kind_filter(PlanNodeKind::Lane);
        assert_eq!(slot.kind_filter, None);

        slot.camera_custom = true;
        slot.search_query = "abc".into();
        slot.on_visibility_changed();
        assert!(!slot.camera_custom);
        assert!(slot.filter().is_non_default());
    }

    #[test]
    fn picking_the_done_front_reveals_done_nodes() {
        let mut slot = T3PlanWindowSlot::default();
        slot.toggle_status_filter(PlanNodeStatus::Done);
        assert_eq!(slot.status_filter, Some(PlanNodeStatus::Done));
        assert!(!slot.hide_done);
        assert!(!slot.filter().hide_done);
        slot.toggle_status_filter(PlanNodeStatus::Done);
        assert_eq!(slot.status_filter, None);

        slot.toggle_status_filter(PlanNodeStatus::Running);
        assert!(!slot.hide_done, "only the Done front touches Hide done");
        slot.reset_filters();
        assert!(slot.hide_done && slot.status_filter.is_none());
        assert!(!slot.filter().is_non_default());
    }

    #[test]
    fn thread_and_plan_changes_reset_selection_and_camera() {
        let mut slot = T3PlanWindowSlot::default();
        assert!(slot.sync_context("thread-a", "plan-1"));
        assert!(!slot.sync_context("thread-a", "plan-1"));

        slot.selected_node_id = Some("n1".into());
        slot.collapsed_tree_nodes.insert("n1".into());
        slot.camera_custom = true;
        slot.hide_done = false;
        assert!(slot.sync_context("thread-a", "plan-2"));
        assert!(slot.selected_node_id.is_none());
        assert!(slot.collapsed_tree_nodes.is_empty());
        assert!(!slot.camera_custom);
        assert!(
            !slot.hide_done,
            "a plan switch keeps the visibility toggles"
        );

        slot.sub_view = T3PlanSubView::Tree;
        assert!(slot.sync_context("thread-b", "plan-9"));
        assert!(slot.hide_done);
        assert_eq!(slot.sub_view, T3PlanSubView::Dag);
    }

    #[test]
    fn resolve_plan_prefers_selection_then_first() {
        let plans = vec![plan("a", &["x"]), plan("b", &["y"])];
        assert_eq!(resolve_plan(&plans, Some("b")).unwrap().id, "b");
        assert_eq!(resolve_plan(&plans, Some("gone")).unwrap().id, "a");
        assert_eq!(resolve_plan(&plans, None).unwrap().id, "a");
        assert!(resolve_plan(&[], Some("a")).is_none());
    }

    #[test]
    fn collapse_helpers_toggle_and_bulk_set() {
        let mut slot = T3PlanWindowSlot::default();
        slot.toggle_collapsed("a");
        assert!(slot.collapsed_tree_nodes.contains("a"));
        slot.toggle_collapsed("a");
        assert!(slot.collapsed_tree_nodes.is_empty());
        slot.collapse_all(["a".to_owned(), "b".to_owned()]);
        assert_eq!(slot.collapsed_tree_nodes.len(), 2);
        slot.expand_all();
        assert!(slot.collapsed_tree_nodes.is_empty());
    }

    #[test]
    fn jumping_to_a_hidden_node_unhides_and_requests_focus() {
        let mut slot = T3PlanWindowSlot {
            sub_view: T3PlanSubView::Findings,
            status_filter: Some(PlanNodeStatus::Running),
            ..T3PlanWindowSlot::default()
        };
        slot.jump_to_node("n7", false);
        assert_eq!(slot.sub_view, T3PlanSubView::Dag);
        assert!(!slot.hide_done && slot.status_filter.is_none());
        assert_eq!(slot.selected_node_id.as_deref(), Some("n7"));
        assert_eq!(slot.pending_focus_node.as_deref(), Some("n7"));

        let mut visible = T3PlanWindowSlot::default();
        visible.jump_to_node("n1", true);
        assert!(visible.hide_done, "a visible node leaves the filters alone");
    }

    #[test]
    fn fit_camera_contains_the_world_and_never_enlarges_past_100_percent() {
        let world = Rect::new(0.0, 0.0, 2000.0, 1000.0);
        let camera = fit_camera(world, 1000.0, 600.0);
        assert!(camera.zoom < 1.0 && camera.zoom >= T3_ZOOM_MIN);
        let tl = camera.world_to_screen((0.0, 0.0));
        let br = camera.world_to_screen((2000.0, 1000.0));
        assert!(tl.0 >= 0.0 && tl.1 >= 0.0 && br.0 <= 1000.0 && br.1 <= 600.0);

        let tiny = fit_camera(Rect::new(0.0, 0.0, 100.0, 50.0), 1000.0, 600.0);
        assert!((tiny.zoom - 1.0).abs() < 1e-6);
        assert_eq!(
            fit_camera(Rect::default(), 1000.0, 600.0),
            Camera::default()
        );
    }

    #[test]
    fn initial_camera_fits_small_world_and_anchors_large_world() {
        let small = Rect::new(25.0, 40.0, 200.0, 100.0);
        assert_eq!(
            initial_camera(small, 1000.0, 600.0),
            fit_camera(small, 1000.0, 600.0)
        );
        let large = Rect::new(25.0, 40.0, 4000.0, 3000.0);
        let initial = initial_camera(large, 1000.0, 600.0);
        assert_eq!(initial.zoom, 0.90);
        let top_left = initial.world_to_screen((large.x, large.y));
        assert!((top_left.0 - T3_FIT_PADDING).abs() < 1e-4);
        assert!((top_left.1 - T3_FIT_PADDING).abs() < 1e-4);
        assert!(fit_camera(large, 1000.0, 600.0).zoom < 0.85);
        let mut slot = T3PlanWindowSlot {
            last_world: large,
            ..Default::default()
        };
        painted(&mut slot, 1000.0, 600.0);
        assert!(slot.fit(true, Instant::now()));
        assert!(slot.camera_custom);
        assert_eq!(
            slot.effective_camera(large, (1000.0, 600.0), Instant::now()),
            fit_camera(large, 1000.0, 600.0)
        );
    }

    #[test]
    fn zoom_steps_clamp_and_anchor_the_stage_centre() {
        let mut slot = T3PlanWindowSlot::default();
        let now = Instant::now();
        assert!(!slot.zoom_step(1.25, now), "no painted frame yet");
        painted(&mut slot, 800.0, 600.0);
        // A small world fits at exactly 100%, so the first step lands on 125%.
        slot.last_world = Rect::new(0.0, 0.0, 400.0, 300.0);
        assert!(slot.zoom_step(1.25, now));
        assert!(slot.camera_custom);
        assert!((slot.camera.zoom - 1.25).abs() < 1e-5);
        let centre_world = slot.camera.screen_to_world((400.0, 300.0));
        assert!((centre_world.0 - 200.0).abs() < 1e-3 && (centre_world.1 - 150.0).abs() < 1e-3);
        for _ in 0..40 {
            slot.zoom_step(1.25, now);
        }
        assert!((slot.camera.zoom - T3_ZOOM_MAX).abs() < 1e-5);
        for _ in 0..80 {
            slot.zoom_step(0.8, now);
        }
        assert!((slot.camera.zoom - T3_ZOOM_MIN).abs() < 1e-5);
    }

    #[test]
    fn centring_a_rect_puts_it_under_the_stage_centre() {
        let rect = Rect::new(400.0, 200.0, 200.0, 100.0);
        let camera = center_camera_on_rect(rect, 1.0, 800.0, 600.0);
        let centre = camera.screen_to_world((400.0, 300.0));
        assert!((centre.0 - 500.0).abs() < 1e-3 && (centre.1 - 250.0).abs() < 1e-3);
        assert!((camera.zoom - 1.0).abs() < 1e-6);
        let clamped = center_camera_on_rect(rect, 99.0, 800.0, 600.0);
        assert!((clamped.zoom - T3_ZOOM_MAX).abs() < 1e-6);
    }

    #[test]
    fn free_zoom_helper_clamps_and_effective_camera_fits_by_default() {
        let mut camera = Camera::default();
        zoom_at(&mut camera, (100.0, 100.0), 50.0);
        assert!((camera.zoom - T3_ZOOM_MAX).abs() < 1e-6);
        zoom_at(&mut camera, (100.0, 100.0), 0.0001);
        assert!((camera.zoom - T3_ZOOM_MIN).abs() < 1e-6);
        let slot = T3PlanWindowSlot::default();
        let fitted = effective_camera(&slot, Rect::new(0.0, 0.0, 200.0, 100.0), 1000.0, 600.0);
        assert!((fitted.zoom - 1.0).abs() < 1e-6);
    }

    #[test]
    fn animated_moves_use_a_tween_unless_motion_is_reduced() {
        let now = Instant::now();
        let to = center_camera_on_rect(Rect::new(0.0, 0.0, 100.0, 100.0), 1.0, 800.0, 600.0);

        let mut slot = T3PlanWindowSlot {
            last_world: Rect::new(0.0, 0.0, 1600.0, 1200.0),
            ..T3PlanWindowSlot::default()
        };
        slot.animate_to(to, true, false, (800.0, 600.0), now);
        assert!(slot.camera_tween.is_some());
        assert_eq!(slot.pending_camera_commit, Some((to, true)));

        let mut reduced = T3PlanWindowSlot::default();
        reduced.animate_to(to, true, true, (800.0, 600.0), now);
        assert!(reduced.camera_tween.is_none());
        assert_eq!(reduced.camera, to);
        assert!(reduced.camera_custom);

        painted(&mut reduced, 800.0, 600.0);
        assert!(reduced.fit(true, now));
        assert!(reduced.camera_custom);
    }

    #[test]
    fn blur_clears_space_and_drag_only() {
        let mut slot = T3PlanWindowSlot::default();
        assert!(!slot.clear_for_blur());
        slot.space_held = true;
        slot.drag = T3PlanDragState::Canvas {
            button: MouseButton::Left,
            start_mouse: (1.0, 2.0),
            start_camera: Camera::default(),
        };
        slot.selected_node_id = Some("n1".into());
        assert!(slot.clear_for_blur());
        assert!(!slot.space_held && slot.drag == T3PlanDragState::None);
        assert_eq!(slot.selected_node_id.as_deref(), Some("n1"));
    }

    #[test]
    fn registry_creates_slots_lazily_and_forgets_closed_windows() {
        let mut registry = T3PlanUiRegistry::default();
        let window = WindowId::from(7);
        assert!(!registry.windows.contains_key(&window));
        registry.slot_mut(window).selected_node_id = Some("n1".into());
        assert!(registry.windows.contains_key(&window));
        registry.remove_window(window);
        assert!(!registry.windows.contains_key(&window));
        assert!(registry.slot_mut(window).selected_node_id.is_none());
    }
}
