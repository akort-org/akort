//! High-performance 120fps left-to-right Agent Tree: culled canvas, LOD cards, zero-reflow L4 tray, cached minimap and outline mode.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, BorderStyle, Bounds, ClickEvent, Context, CursorStyle, ElementId, Entity,
    FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, PathBuilder,
    PinchEvent, Pixels, Point, ScrollEvent, SharedString, StatefulInteractiveElement, Styled,
    Window, WindowId, canvas, div, fill, outline, point, prelude::FluentBuilder as _, px, size,
};
use parking_lot::Mutex;

use akort_client::shadow::atlas::{
    AGENT_ANDROID_TESTS, AGENT_CLIENT, AGENT_COORDINATOR, AGENT_EVENTS, AGENT_IOS_TESTS,
    AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, AGENT_OFFLINE_SUITE, AGENT_PR_WATCH, AGENT_QUALITY,
    AGENT_REPLAY_TESTS, AGENT_ROUTE_REPLAY,
};

mod card;
mod display;
pub mod hover;
mod outline;
mod overview;
mod toolbar;
mod tray;
pub use hover::{
    CLOSE_GRACE_MS, ENTER_DELAY_MS, EnterDelayToken, HoverTracker, HoverTrayState, OPEN_ANIM_MS,
    TRAY_HEIGHT_PX, ease_out_cubic,
};

use card::{
    CardFlags, card_radius, card_surface, deck_chip, render_standalone_card,
    render_unified_hover_card, state_or_reconnecting,
};
use display::{agent_display, machine_badge_label, wave_status_label};
use outline::render_outline;
use overview::{render_minimap, render_zoom_controls};
use toolbar::render_toolbar;
use tray::render_attached_tray;

use crate::components;
use crate::layout::{LayoutMode, LayoutRects, Rect};
use crate::perf::{
    CAMERA_ZOOM_MAX, CAMERA_ZOOM_MIN, Camera, CameraTween, Lod, MINIMAP_BUCKETS_MAX, MinimapCache,
    TreeLayout, TreeMetrics, TreeNodeInput, VisibleSet, apply_damped_zoom, apply_pan_delta,
    apply_pinch_zoom, cull, edge_curve, fit_camera_rect, layout_tree, lod_for_zoom, rect_outline,
};
use crate::session::{
    AgentAction, AgentTarget, DesktopSession, MenuAnchor, OperationalStopKind, is_watcher_paused,
    operational_stop_kind,
};
use crate::theme::{self, AgentState, Token};
use crate::v1;
use crate::views::popout::PopoutLocalState;
use crate::views::shortcuts::{self, ZoomIn, ZoomOut, ZoomReset};
use crate::views::{local, placed};

pub const DOT_PITCH: f32 = 20.0;
pub const TRAY_H: f32 = hover::TRAY_HEIGHT_PX;
pub const MORE_BUTTON_W: f32 = 22.0;
pub const TRAY_MIN_ZOOM: f32 = 0.6;
pub const TRAY_FULL_ZOOM: f32 = 1.0;
pub const DECK_OFFSETS: [f32; 2] = [4.0, 8.0];
pub const COMPACT_OUTLINE_WIDTH: f32 = 560.0;
const MINIMAP_MARGIN: f32 = 12.0;
const MINIMAP_PAD: f32 = 8.0;
const ZOOM_STEP: f32 = 1.25;
const ZOOM_MIN: f32 = CAMERA_ZOOM_MIN;
const ZOOM_MAX: f32 = CAMERA_ZOOM_MAX;
const MAX_VISIBLE_LAPTOP: usize = 8;
const MAX_VISIBLE_WIDE: usize = 12;
const FOLD_THRESHOLD: usize = 16;

static TREE_CACHE: LazyLock<Mutex<TreeCache>> = LazyLock::new(|| Mutex::new(TreeCache::default()));

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrayGeometry {
    pub rect: Rect,
    pub flipped_above: bool,
    pub compact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayActionKind {
    Open,
    Split,
    Todos,
    Focus,
    Logs,
    Pause,
    Resume,
    Kill,
    Stop,
    StopSubtree,
    More,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayAction {
    pub kind: TrayActionKind,
    pub label: &'static str,
    pub icon: Option<&'static str>,
    pub danger: bool,
    pub separator_before: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EdgeStyle {
    pub color: Token,
    pub width: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeNavDir {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TreeTopology {
    pub nodes: Vec<TreeNodeInput>,
    pub folded_deck_counts: HashMap<String, usize>,
    pub expanded_deck_ids: HashSet<String>,
    pub total_agents: usize,
}

/// Camera, selection and fold state owned by one tree surface; hover stays view-local in `TreeWindowRegistry`.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeViewState {
    pub zoom: f32,
    pub pan: (f32, f32),
    pub camera_custom: bool,
    pub outline_mode: bool,
    pub focused_subtree: Option<String>,
    pub expanded_decks: HashSet<String>,
    pub selected_agent_id: Option<String>,
}

impl Default for TreeViewState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: (0.0, 0.0),
            camera_custom: false,
            outline_mode: false,
            focused_subtree: None,
            expanded_decks: HashSet::new(),
            selected_agent_id: None,
        }
    }
}

impl TreeViewState {
    fn from_session(session: &DesktopSession) -> Self {
        Self {
            zoom: session.tree_zoom,
            pan: session.tree_pan,
            camera_custom: session.tree_camera_custom,
            outline_mode: session.tree_outline_mode,
            focused_subtree: session.tree_focused_subtree.clone(),
            expanded_decks: session.tree_expanded_decks.clone(),
            selected_agent_id: session.selected_agent_id.clone(),
        }
    }

    fn write_to_session(self, session: &mut DesktopSession) {
        session.tree_zoom = self.zoom;
        session.tree_pan = self.pan;
        session.tree_camera_custom = self.camera_custom;
        session.tree_outline_mode = self.outline_mode;
        session.tree_focused_subtree = self.focused_subtree;
        session.tree_expanded_decks = self.expanded_decks;
        session.selected_agent_id = self.selected_agent_id;
    }

    pub fn reset_camera(&mut self) {
        self.pan = (0.0, 0.0);
        self.zoom = 1.0;
        self.camera_custom = false;
    }
}

/// Which window's state a tree's handlers read and mutate; a pop-out never touches the main window's fields.
#[derive(Clone)]
pub enum TreeInteractionTarget {
    MainWindow,
    Popout(Entity<PopoutLocalState>),
}

impl TreeInteractionTarget {
    pub fn view(&self, session: &DesktopSession, cx: &App) -> TreeViewState {
        match self {
            Self::MainWindow => TreeViewState::from_session(session),
            Self::Popout(local) => local.read(cx).tree.clone(),
        }
    }

    pub fn mission_id(&self, session: &DesktopSession, cx: &App) -> String {
        match self {
            Self::MainWindow => session.active_mission_id.clone(),
            Self::Popout(local) => local.read(cx).mission_id.clone(),
        }
    }

    /// Applies `f` to this target's state and notifies only its owner when something changed.
    pub fn update(
        &self,
        session: &mut DesktopSession,
        cx: &mut Context<DesktopSession>,
        f: impl FnOnce(&mut TreeViewState),
    ) {
        match self {
            Self::MainWindow => {
                let before = TreeViewState::from_session(session);
                let mut next = before.clone();
                f(&mut next);
                if next != before {
                    if next.selected_agent_id != before.selected_agent_id
                        && session.context_menu.is_some()
                    {
                        let open_windows: Vec<WindowId> =
                            cx.windows().into_iter().map(|w| w.window_id()).collect();
                        let main_win_id = cx
                            .default_global::<hover::TreeWindowRegistry>()
                            .resolve_window_id(
                                hover::TreeSurfaceId::MainWindow,
                                session,
                                &open_windows,
                            );
                        if session
                            .context_menu
                            .as_ref()
                            .is_some_and(|menu| menu.matches_window(main_win_id, true))
                        {
                            session.context_menu = None;
                        }
                    }
                    next.write_to_session(session);
                    cx.notify();
                }
            }
            Self::Popout(local) => local.update(cx, |local, cx| {
                let before = local.tree.clone();
                f(&mut local.tree);
                if local.tree != before {
                    cx.notify();
                }
            }),
        }
    }

    fn is_popout(&self) -> bool {
        matches!(self, Self::Popout(_))
    }

    fn sync_cache(&self, cx: &mut App, sync: impl FnOnce(&mut TreeCache)) -> SyncedTreeCache {
        let read = |cache: &mut TreeCache| {
            sync(cache);
            (
                Arc::clone(&cache.layout),
                Arc::clone(&cache.folded_deck_counts),
                Arc::clone(&cache.expanded_deck_ids),
                Arc::clone(&cache.minimap),
            )
        };
        match self {
            Self::MainWindow => read(&mut TREE_CACHE.lock()),
            Self::Popout(local) => local.update(cx, |local, _| read(&mut local.cache)),
        }
    }
}

type SyncedTreeCache = (
    Arc<TreeLayout>,
    Arc<HashMap<String, usize>>,
    Arc<HashSet<String>>,
    Arc<MinimapCache>,
);

#[derive(Debug, Clone, PartialEq)]
struct TopologyKey {
    mission_id: String,
    focused_subtree: Option<String>,
    expanded_decks: Vec<String>,
    expand_all: bool,
    metrics: TreeMetrics,
    mode: LayoutMode,
    snapshot_revision: u64,
    topology_hash: u64,
}

#[derive(Debug)]
pub struct TreeCache {
    key: Option<TopologyKey>,
    pub topology_revision: u64,
    pub state_revision: u64,
    state_hash: u64,
    pub layout: Arc<TreeLayout>,
    pub folded_deck_counts: Arc<HashMap<String, usize>>,
    pub expanded_deck_ids: Arc<HashSet<String>>,
    pub total_agents: usize,
    pub minimap: Arc<MinimapCache>,
}

impl Default for TreeCache {
    fn default() -> Self {
        Self {
            key: None,
            topology_revision: 0,
            state_revision: 0,
            state_hash: 0,
            layout: Arc::new(layout_tree(&[], TreeMetrics::DEFAULT)),
            folded_deck_counts: Arc::new(HashMap::new()),
            expanded_deck_ids: Arc::new(HashSet::new()),
            total_agents: 0,
            minimap: Arc::new(MinimapCache::default()),
        }
    }
}

impl TreeCache {
    /// Syncs layout and minimap only when topology or agent states change; camera and hover are O(1) no-ops.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_from_snapshot(
        &mut self,
        mission_id: &str,
        root_id: &str,
        agents: &BTreeMap<String, v1::Agent>,
        snapshot_revision: u64,
        focused_subtree: Option<&str>,
        expanded_folded: bool,
        selected_id: Option<&str>,
        mode: LayoutMode,
        metrics: TreeMetrics,
    ) {
        self.sync_from_snapshot_with_decks(
            mission_id,
            root_id,
            agents,
            snapshot_revision,
            focused_subtree,
            &HashSet::new(),
            expanded_folded,
            selected_id,
            mode,
            metrics,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync_from_snapshot_with_decks(
        &mut self,
        mission_id: &str,
        root_id: &str,
        agents: &BTreeMap<String, v1::Agent>,
        snapshot_revision: u64,
        focused_subtree: Option<&str>,
        expanded_decks: &HashSet<String>,
        expand_all: bool,
        selected_id: Option<&str>,
        mode: LayoutMode,
        metrics: TreeMetrics,
    ) {
        let mut sorted_decks: Vec<String> = expanded_decks.iter().cloned().collect();
        sorted_decks.sort();
        if let Some(key) = &self.key
            && key.mission_id == mission_id
            && key.snapshot_revision == snapshot_revision
            && key.focused_subtree.as_deref() == focused_subtree
            && key.expanded_decks == sorted_decks
            && key.expand_all == expand_all
            && key.metrics == metrics
            && key.mode == mode
            && selected_id.is_none_or(|id| self.layout.card(id).is_some() || expand_all)
        {
            return;
        }

        let topo = build_topology_with_decks(
            agents,
            root_id,
            focused_subtree,
            expanded_decks,
            expand_all,
            selected_id,
            mode,
        );
        let topo_hash = hash_topology(&topo.nodes, &topo.folded_deck_counts, metrics);
        let state_hash = hash_states(&topo.nodes);
        let topology_changed = self.key.as_ref().is_none_or(|k| {
            k.topology_hash != topo_hash
                || k.metrics != metrics
                || k.expanded_decks != sorted_decks
                || k.expand_all != expand_all
                || k.focused_subtree.as_deref() != focused_subtree
                || k.mission_id != mission_id
        });
        let state_changed = self.state_hash != state_hash;

        if topology_changed {
            self.topology_revision += 1;
            if state_changed || self.state_revision == 0 {
                self.state_revision += 1;
            }
            self.layout = Arc::new(layout_tree(&topo.nodes, metrics));
            self.folded_deck_counts = Arc::new(topo.folded_deck_counts);
            self.expanded_deck_ids = Arc::new(topo.expanded_deck_ids);
            self.total_agents = topo.total_agents;
            self.state_hash = state_hash;
            Arc::make_mut(&mut self.minimap).sync(
                &self.layout,
                self.topology_revision,
                self.state_revision,
            );
        } else if state_changed {
            self.state_revision += 1;
            let layout_mut = Arc::make_mut(&mut self.layout);
            if layout_mut.cards.len() == topo.nodes.len()
                && layout_mut
                    .cards
                    .iter()
                    .zip(&topo.nodes)
                    .all(|(c, n)| c.id == n.id)
            {
                for (card, node) in layout_mut.cards.iter_mut().zip(&topo.nodes) {
                    card.state = node.state;
                }
            } else {
                let states: HashMap<&str, AgentState> = topo
                    .nodes
                    .iter()
                    .map(|n| (n.id.as_str(), n.state))
                    .collect();
                for card in &mut layout_mut.cards {
                    if let Some(&state) = states.get(card.id.as_str()) {
                        card.state = state;
                    }
                }
            }
            self.state_hash = state_hash;
            Arc::make_mut(&mut self.minimap).sync(
                &self.layout,
                self.topology_revision,
                self.state_revision,
            );
        }

        self.key = Some(TopologyKey {
            mission_id: mission_id.to_owned(),
            focused_subtree: focused_subtree.map(str::to_owned),
            expanded_decks: sorted_decks,
            expand_all,
            metrics,
            mode,
            snapshot_revision,
            topology_hash: topo_hash,
        });
    }
}

pub fn metrics_for_layout(layout: &LayoutRects) -> TreeMetrics {
    match layout.mode {
        LayoutMode::Portrait => TreeMetrics::PORTRAIT,
        LayoutMode::Wide => TreeMetrics::WIDE,
        LayoutMode::Laptop | LayoutMode::Expanded => TreeMetrics::DEFAULT,
    }
}

pub fn minimap_size(layout: &LayoutRects) -> (f32, f32) {
    match layout.mode {
        LayoutMode::Wide => (206.0, 150.0),
        LayoutMode::Portrait => (160.0, 100.0),
        LayoutMode::Laptop | LayoutMode::Expanded => (156.0, 116.0),
    }
}

pub fn minimap_rect(viewport: Rect, layout: &LayoutRects) -> Rect {
    let (w, h) = minimap_size(layout);
    Rect::new(
        (viewport.w - w - MINIMAP_MARGIN).max(MINIMAP_MARGIN),
        (viewport.h - h - MINIMAP_MARGIN).max(MINIMAP_MARGIN),
        w,
        h,
    )
}

/// Narrow panels default to the outline until the user picks Canvas.
pub fn use_outline_mode(outline_toggle: bool, canvas_chosen: bool, layout: &LayoutRects) -> bool {
    outline_toggle || (!canvas_chosen && layout.panel_body.w < COMPACT_OUTLINE_WIDTH)
}

pub fn board_inset(layout: &LayoutRects) -> (f32, f32) {
    match layout.mode {
        LayoutMode::Wide => (81.0, 32.0),
        LayoutMode::Portrait => (36.0, 28.0),
        LayoutMode::Laptop | LayoutMode::Expanded => (10.0, 24.0),
    }
}

pub fn camera_for_view(view: &TreeViewState, layout: &LayoutRects) -> Camera {
    let (ix, iy) = board_inset(layout);
    Camera {
        pan: (view.pan.0 - ix, view.pan.1 - iy),
        zoom: view.zoom.clamp(ZOOM_MIN, ZOOM_MAX),
    }
}

/// Fits and centres the whole graph, deck stacks included, inside the panel.
pub fn auto_fit_camera(world: Rect, layout: &LayoutRects) -> Camera {
    let with_decks = Rect::new(
        world.x,
        world.y,
        world.w + DECK_OFFSETS[1],
        world.h + DECK_OFFSETS[1],
    );
    // Padding yields before zoom drops under 1:1, which would squeeze the hover tray's gap.
    let padding = match layout.mode {
        LayoutMode::Wide => 48.0,
        LayoutMode::Portrait => 24.0,
        LayoutMode::Laptop | LayoutMode::Expanded => {
            ((layout.panel_body.w - with_decks.w) * 0.5 - 0.5).clamp(6.0, 16.0)
        }
    };
    fit_camera(
        with_decks,
        layout.panel_body.w,
        layout.panel_body.h,
        padding,
    )
}

/// Whether any part of the graph lies outside the viewport.
pub fn graph_exceeds_viewport(world: Rect, camera: &Camera, vp_w: f32, vp_h: f32) -> bool {
    let (x0, y0) = camera.world_to_screen((world.x, world.y));
    let (x1, y1) = camera.world_to_screen((world.right(), world.bottom()));
    x0 < -0.5 || y0 < -0.5 || x1 > vp_w + 0.5 || y1 > vp_h + 0.5
}

pub fn effective_camera(view: &TreeViewState, layout: &LayoutRects, world: Rect) -> Camera {
    let is_default_camera =
        !view.camera_custom && view.pan == (0.0, 0.0) && (view.zoom - 1.0).abs() < 1e-4;
    if is_default_camera {
        auto_fit_camera(world, layout)
    } else {
        camera_for_view(view, layout)
    }
}

pub fn write_camera(view: &mut TreeViewState, layout: &LayoutRects, camera: Camera) {
    let (ix, iy) = board_inset(layout);
    view.pan = (camera.pan.0 + ix, camera.pan.1 + iy);
    view.zoom = camera.zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    view.camera_custom = true;
}

pub fn camera_centering_rect(card: Rect, zoom: f32, viewport_w: f32, viewport_h: f32) -> Camera {
    let zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    let cx = card.x + card.w * 0.5;
    let cy = card.y + card.h * 0.5;
    Camera {
        pan: (
            cx - viewport_w / (2.0 * zoom),
            cy - viewport_h / (2.0 * zoom),
        ),
        zoom,
    }
}

fn zoom_camera_at(cam: &mut Camera, anchor: (f32, f32), target_zoom: f32) {
    let clamped = target_zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    cam.zoom_at(anchor, clamped);
}

fn clear_window_hover_for_interaction(window_id: WindowId, cx: &mut App) {
    let registry = cx.default_global::<hover::TreeWindowRegistry>();
    let slot = registry.slot_mut(window_id);
    slot.hover.clear_for_interaction();
    slot.frame_scheduled_gen = None;
    slot.menu_was_open_for_active = false;
}

fn cancel_window_hover_for_context_menu(window_id: WindowId, window: &mut Window, cx: &mut App) {
    let registry = cx.default_global::<hover::TreeWindowRegistry>();
    let slot = registry.slot_mut(window_id);
    slot.hover.cancel_for_context_menu();
    slot.frame_scheduled_gen = None;
    slot.menu_was_open_for_active = false;
    window.refresh();
}

fn cancel_camera_tween(window_id: WindowId, cx: &mut App) -> Option<Camera> {
    let registry = cx.default_global::<hover::TreeWindowRegistry>();
    let slot = registry.slot_mut(window_id);
    slot.pending_camera_commit = None;
    slot.camera_tween
        .take()
        .map(|tween| tween.sample(Instant::now()).0)
}

#[allow(clippy::too_many_arguments)]
fn start_camera_tween(
    target: &TreeInteractionTarget,
    session: &mut DesktopSession,
    layout: &LayoutRects,
    from: Camera,
    to: Camera,
    custom_after: bool,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    let window_id = window.window_handle().window_id();
    clear_window_hover_for_interaction(window_id, cx);
    let already_close = (from.pan.0 - to.pan.0).abs() < 0.5
        && (from.pan.1 - to.pan.1).abs() < 0.5
        && (from.zoom - to.zoom).abs() < 1e-4;
    if cx.reduce_motion() || already_close {
        let registry = cx.default_global::<hover::TreeWindowRegistry>();
        let slot = registry.slot_mut(window_id);
        slot.camera_tween = None;
        slot.pending_camera_commit = None;
        target.update(session, cx, |view| {
            if custom_after {
                write_camera(view, layout, to);
            } else {
                view.reset_camera();
            }
        });
        return;
    }
    let registry = cx.default_global::<hover::TreeWindowRegistry>();
    let slot = registry.slot_mut(window_id);
    slot.camera_tween = Some(CameraTween::new(from, to, Instant::now()));
    slot.pending_camera_commit = Some((to, custom_after));
    window.refresh();
}

/// Pans or zooms one target's camera from its current effective camera.
fn move_camera(
    target: &TreeInteractionTarget,
    session: &mut DesktopSession,
    layout: &LayoutRects,
    world: Rect,
    window_id: WindowId,
    cx: &mut Context<DesktopSession>,
    f: impl FnOnce(&mut Camera),
) {
    clear_window_hover_for_interaction(window_id, cx);
    let tween_cam = cancel_camera_tween(window_id, cx);
    target.update(session, cx, |view| {
        let mut cam = tween_cam.unwrap_or_else(|| effective_camera(view, layout, world));
        f(&mut cam);
        write_camera(view, layout, cam);
    });
}

pub fn fit_camera(world: Rect, viewport_w: f32, viewport_h: f32, padding: f32) -> Camera {
    if world.w <= 0.0 || world.h <= 0.0 || viewport_w <= 0.0 || viewport_h <= 0.0 {
        return Camera::default();
    }
    fit_camera_rect(
        world.x,
        world.y,
        world.right(),
        world.bottom(),
        viewport_w,
        viewport_h,
        padding,
    )
}

/// Computes the screen-space L4 tray rect attached to a projected card with 0px gap, flipping above at viewport bottom.
pub fn tray_geometry(card_screen: Rect, viewport_h: f32, zoom: f32) -> Option<TrayGeometry> {
    if zoom < TRAY_MIN_ZOOM {
        return None;
    }
    let y_below = card_screen.bottom();
    let (y, flipped_above) = if y_below + TRAY_H <= viewport_h {
        (y_below, false)
    } else {
        ((card_screen.y - TRAY_H).max(0.0), true)
    };
    let compact = zoom < TRAY_FULL_ZOOM || card_screen.w < 200.0;
    Some(TrayGeometry {
        rect: Rect::new(card_screen.x, y, card_screen.w, TRAY_H),
        flipped_above,
        compact,
    })
}

pub fn more_button_menu_anchor(layout: &LayoutRects, geom: TrayGeometry) -> MenuAnchor {
    let tray_pad_x = if geom.compact { 4.0 } else { 6.0 };
    let border_inset = 1.0;
    let button_left_x =
        layout.panel_body.x + geom.rect.right() - border_inset - tray_pad_x - MORE_BUTTON_W;
    let anchor_y = if geom.flipped_above {
        layout.panel_body.y + geom.rect.y - 4.0
    } else {
        layout.panel_body.y + geom.rect.bottom() + 4.0
    };
    MenuAnchor::new(button_left_x.round(), anchor_y.round())
}

pub fn tray_actions_for_stop_kind_and_watcher(
    stop_kind: OperationalStopKind,
    watcher_paused: bool,
) -> Vec<TrayAction> {
    let act = |kind, label, icon, danger, separator_before| TrayAction {
        kind,
        label,
        icon,
        danger,
        separator_before,
    };
    let stop_action = match stop_kind {
        OperationalStopKind::Watcher if watcher_paused => {
            act(TrayActionKind::Resume, "Resume", Some("play"), false, false)
        }
        OperationalStopKind::Watcher => {
            act(TrayActionKind::Pause, "Pause", Some("pause"), false, false)
        }
        OperationalStopKind::Subtree => act(
            TrayActionKind::StopSubtree,
            "Stop subtree",
            None,
            true,
            false,
        ),
        OperationalStopKind::SingleAgent => act(TrayActionKind::Stop, "Stop", None, true, false),
    };
    vec![
        act(TrayActionKind::Open, "Open", None, false, false),
        stop_action,
        act(TrayActionKind::More, "⋯", Some("ellipsis"), false, true),
    ]
}

pub fn tray_actions_for_stop_kind(stop_kind: OperationalStopKind) -> Vec<TrayAction> {
    tray_actions_for_stop_kind_and_watcher(stop_kind, false)
}

pub fn tray_actions_for_agent(agent: &v1::Agent) -> Vec<TrayAction> {
    tray_actions_for_stop_kind_and_watcher(
        operational_stop_kind(Some(agent)),
        is_watcher_paused(agent),
    )
}

pub fn tray_actions(role_key: &str, state: AgentState, _compact: bool) -> Vec<TrayAction> {
    let stop_kind = if role_key == "watcher" {
        OperationalStopKind::Watcher
    } else if role_key == "lead" || role_key == "coordinator" {
        OperationalStopKind::Subtree
    } else {
        OperationalStopKind::SingleAgent
    };
    let watcher_paused = stop_kind == OperationalStopKind::Watcher
        && matches!(state, AgentState::Queued | AgentState::Stopped);
    tray_actions_for_stop_kind_and_watcher(stop_kind, watcher_paused)
}

/// Edges stay neutral; only a running child colours its edge, and the active path thickens.
pub fn edge_style(child_state: AgentState, on_active_path: bool) -> EdgeStyle {
    EdgeStyle {
        color: if child_state == AgentState::Running {
            AgentState::Running.color()
        } else if on_active_path {
            theme::MUTED
        } else {
            theme::PATH
        },
        width: if on_active_path { 2.0 } else { 1.5 },
    }
}

/// Projects culled cards into viewport-local screen rects; depends strictly on layout and camera, never hover.
pub fn project_visible_cards(
    layout: &TreeLayout,
    visible: &VisibleSet,
    camera: &Camera,
) -> Vec<(usize, Rect)> {
    visible
        .cards
        .iter()
        .map(|&idx| {
            let r = layout.cards[idx].rect;
            let (sx, sy) = camera.world_to_screen((r.x, r.y));
            (idx, Rect::new(sx, sy, r.w * camera.zoom, r.h * camera.zoom))
        })
        .collect()
}

pub fn deck_backing_rects(card_screen: Rect, zoom: f32) -> [Rect; 2] {
    [
        Rect::new(
            card_screen.x + DECK_OFFSETS[1] * zoom,
            card_screen.y + DECK_OFFSETS[1] * zoom,
            card_screen.w,
            card_screen.h,
        ),
        Rect::new(
            card_screen.x + DECK_OFFSETS[0] * zoom,
            card_screen.y + DECK_OFFSETS[0] * zoom,
            card_screen.w,
            card_screen.h,
        ),
    ]
}

pub fn navigate_tree(
    layout: &TreeLayout,
    current_id: Option<&str>,
    dir: TreeNavDir,
    outline_mode: bool,
) -> Option<String> {
    if layout.cards.is_empty() {
        return None;
    }
    let Some(current_id) = current_id else {
        return Some(layout.cards[0].id.clone());
    };
    let Some(current_idx) = layout.cards.iter().position(|c| c.id == current_id) else {
        return Some(layout.cards[0].id.clone());
    };
    if outline_mode && matches!(dir, TreeNavDir::Up | TreeNavDir::Down) {
        let order = preorder_indices(layout);
        let pos = order.iter().position(|&i| i == current_idx)?;
        let next_pos = match dir {
            TreeNavDir::Up => pos.saturating_sub(1),
            TreeNavDir::Down => (pos + 1).min(order.len() - 1),
            _ => pos,
        };
        return Some(layout.cards[order[next_pos]].id.clone());
    }
    match dir {
        TreeNavDir::Left => layout.cards[current_idx]
            .parent
            .map(|p| layout.cards[p].id.clone())
            .or_else(|| Some(current_id.to_owned())),
        TreeNavDir::Right => {
            let mut children: Vec<usize> = layout
                .cards
                .iter()
                .enumerate()
                .filter(|(_, c)| c.parent == Some(current_idx))
                .map(|(i, _)| i)
                .collect();
            children.sort_by(|a, b| layout.cards[*a].rect.y.total_cmp(&layout.cards[*b].rect.y));
            children
                .first()
                .map(|&c| layout.cards[c].id.clone())
                .or_else(|| Some(current_id.to_owned()))
        }
        TreeNavDir::Up | TreeNavDir::Down => {
            let parent = layout.cards[current_idx].parent;
            let depth = layout.cards[current_idx].depth;
            let mut peers: Vec<usize> = layout
                .cards
                .iter()
                .enumerate()
                .filter(|(_, c)| c.parent == parent)
                .map(|(i, _)| i)
                .collect();
            if peers.len() <= 1 {
                peers = layout
                    .cards
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.depth == depth)
                    .map(|(i, _)| i)
                    .collect();
            }
            peers.sort_by(|a, b| layout.cards[*a].rect.y.total_cmp(&layout.cards[*b].rect.y));
            let pos = peers.iter().position(|&i| i == current_idx)?;
            let next_pos = match dir {
                TreeNavDir::Up => pos.saturating_sub(1),
                TreeNavDir::Down => (pos + 1).min(peers.len() - 1),
                _ => pos,
            };
            Some(layout.cards[peers[next_pos]].id.clone())
        }
    }
}

pub fn build_topology(
    agents: &BTreeMap<String, v1::Agent>,
    root_id: &str,
    focused_subtree: Option<&str>,
    expanded_folded: bool,
    selected_id: Option<&str>,
    mode: LayoutMode,
) -> TreeTopology {
    build_topology_with_decks(
        agents,
        root_id,
        focused_subtree,
        &HashSet::new(),
        expanded_folded,
        selected_id,
        mode,
    )
}

pub fn build_topology_with_decks(
    agents: &BTreeMap<String, v1::Agent>,
    root_id: &str,
    focused_subtree: Option<&str>,
    expanded_decks: &HashSet<String>,
    expand_all: bool,
    selected_id: Option<&str>,
    mode: LayoutMode,
) -> TreeTopology {
    let Some(effective_root) = focused_subtree
        .and_then(|id| agents.get_key_value(id).map(|(k, _)| k.as_str()))
        .or_else(|| agents.get_key_value(root_id).map(|(k, _)| k.as_str()))
    else {
        return TreeTopology {
            nodes: Vec::new(),
            folded_deck_counts: HashMap::new(),
            expanded_deck_ids: HashSet::new(),
            total_agents: 0,
        };
    };

    let mut children_map: HashMap<&str, Vec<&str>> = HashMap::new();
    for (id, agent) in agents {
        if let Some(parent) = agent.parent_id.as_deref()
            && agents.contains_key(parent)
        {
            children_map.entry(parent).or_default().push(id.as_str());
        }
    }
    for kids in children_map.values_mut() {
        kids.sort_by_key(|id| agent_sort_key(id, &agents[*id]));
    }

    let mut reachable: Vec<&str> = Vec::new();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(effective_root);
    visited.insert(effective_root);
    while let Some(id) = queue.pop_front() {
        reachable.push(id);
        if let Some(kids) = children_map.get(id) {
            for &kid in kids {
                if visited.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }

    let total_agents = reachable.len();
    let mut base_visible: HashSet<&str> = HashSet::new();
    let curated = (!expand_all && focused_subtree.is_none() && effective_root == AGENT_COORDINATOR)
        .then(|| curated_atlas_ids(mode))
        .filter(|ids| ids.iter().all(|id| visited.contains(id.as_str())));

    if let Some(ids) = curated {
        for id in &ids {
            if let Some((key, _)) = agents.get_key_value(id.as_str()) {
                insert_with_ancestors(agents, &visited, &mut base_visible, effective_root, key);
            }
        }
    } else if expand_all || total_agents <= FOLD_THRESHOLD {
        base_visible.extend(reachable.iter().copied());
    } else {
        let cap = match mode {
            LayoutMode::Wide => MAX_VISIBLE_WIDE,
            _ => MAX_VISIBLE_LAPTOP,
        };
        insert_with_ancestors(
            agents,
            &visited,
            &mut base_visible,
            effective_root,
            effective_root,
        );
        for &id in &reachable {
            let state = DesktopSession::agent_state(&agents[id]).unwrap_or(AgentState::Waiting);
            if matches!(state, AgentState::NeedsYou | AgentState::Failed) {
                insert_with_ancestors(agents, &visited, &mut base_visible, effective_root, id);
            }
        }
        for &id in &reachable {
            if base_visible.len() >= cap {
                break;
            }
            if id.starts_with("agent-w") {
                continue;
            }
            insert_with_ancestors(agents, &visited, &mut base_visible, effective_root, id);
        }
    }

    let base_host_members = fold_members_by_nearest_visible(agents, &reachable, &base_visible);
    let mut visible_ids = base_visible;
    let mut expanded_deck_ids = HashSet::new();
    if !expand_all {
        for deck_id in expanded_decks {
            if let Some(members) = base_host_members.get(deck_id.as_str())
                && !members.is_empty()
            {
                for &member in members {
                    visible_ids.insert(member);
                }
                expanded_deck_ids.insert(deck_id.clone());
            }
        }
    }
    if let Some(sel) = selected_id.and_then(|s| agents.get_key_value(s).map(|(k, _)| k.as_str())) {
        insert_with_ancestors(agents, &visited, &mut visible_ids, effective_root, sel);
    }

    let folded_deck_counts = fold_into_nearest_visible(agents, &reachable, &visible_ids);

    let mut nodes = Vec::with_capacity(visible_ids.len());
    for (order, &id) in reachable.iter().enumerate() {
        if !visible_ids.contains(id) {
            continue;
        }
        let agent = &agents[id];
        let parent_id = if id == effective_root {
            None
        } else {
            agent
                .parent_id
                .as_deref()
                .filter(|p| visible_ids.contains(p))
                .map(str::to_owned)
        };
        nodes.push(TreeNodeInput {
            id: id.to_owned(),
            parent_id,
            order: order as u64,
            state: DesktopSession::agent_state(agent).unwrap_or(AgentState::Waiting),
        });
    }

    TreeTopology {
        nodes,
        folded_deck_counts,
        expanded_deck_ids,
        total_agents,
    }
}

/// Agents the Atlas boards show; edges and states always come from each agent's own record.
fn curated_atlas_ids(mode: LayoutMode) -> Vec<String> {
    const DEFAULT_CURATED_IDS: [&str; 8] = [
        AGENT_COORDINATOR,
        AGENT_LOCATION_STREAM,
        AGENT_CLIENT,
        AGENT_PR_WATCH,
        AGENT_EVENTS,
        AGENT_MAP_VIEW,
        AGENT_REPLAY_TESTS,
        AGENT_ROUTE_REPLAY,
    ];
    const WIDE_EXTRA_IDS: [&str; 4] = [
        AGENT_QUALITY,
        AGENT_OFFLINE_SUITE,
        AGENT_ANDROID_TESTS,
        AGENT_IOS_TESTS,
    ];
    let mut ids: Vec<String> = DEFAULT_CURATED_IDS.map(str::to_owned).to_vec();
    if mode == LayoutMode::Wide {
        ids.extend(WIDE_EXTRA_IDS.map(str::to_owned));
    }
    ids
}

/// Groups every hidden agent under its nearest visible ancestor so per-deck toggle expands only that host's deck.
fn fold_members_by_nearest_visible<'a>(
    agents: &'a BTreeMap<String, v1::Agent>,
    reachable: &[&'a str],
    visible_ids: &HashSet<&'a str>,
) -> HashMap<&'a str, Vec<&'a str>> {
    let mut host_of: HashMap<&'a str, &'a str> = HashMap::new();
    let mut members: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
    for &id in reachable {
        if visible_ids.contains(id) {
            continue;
        }
        let Some(parent) = agents[id].parent_id.as_deref() else {
            continue;
        };
        let host = if visible_ids.contains(parent) {
            Some(parent)
        } else {
            host_of.get(parent).copied()
        };
        if let Some(host) = host {
            host_of.insert(id, host);
            members.entry(host).or_default().push(id);
        }
    }
    members
}

/// Attributes every hidden agent to its nearest visible ancestor so each deck counts only its own descendants.
fn fold_into_nearest_visible(
    agents: &BTreeMap<String, v1::Agent>,
    reachable: &[&str],
    visible_ids: &HashSet<&str>,
) -> HashMap<String, usize> {
    fold_members_by_nearest_visible(agents, reachable, visible_ids)
        .into_iter()
        .map(|(host, members)| (host.to_owned(), members.len()))
        .collect()
}

fn insert_with_ancestors<'a>(
    agents: &'a BTreeMap<String, v1::Agent>,
    visited: &HashSet<&'a str>,
    visible_ids: &mut HashSet<&'a str>,
    effective_root: &str,
    target: &'a str,
) {
    let mut cur = Some(target);
    while let Some(id) = cur {
        if !visited.contains(id) {
            break;
        }
        visible_ids.insert(id);
        if id == effective_root {
            break;
        }
        cur = agents.get(id).and_then(|a| a.parent_id.as_deref());
    }
}

fn agent_sort_key<'a>(id: &'a str, agent: &'a v1::Agent) -> (u8, u8, &'a str) {
    let generated_worker = u8::from(id.starts_with("agent-w"));
    let named_rank = match id {
        "agent-coordinator" => 0,
        "agent-location-stream" => 1,
        "agent-client" => 2,
        "agent-pr-watch" => 3,
        "agent-events" => 4,
        "agent-map-view" => 5,
        "agent-replay-tests" => 6,
        "agent-route-replay" => 7,
        "agent-quality" => 8,
        "agent-geo-fence" => 9,
        "agent-tile-cache" => 10,
        "agent-ping-schema" => 11,
        "agent-offline-suite" => 12,
        "agent-android-tests" => 13,
        "agent-ios-tests" => 14,
        _ => match DesktopSession::agent_state(agent).unwrap_or(AgentState::Waiting) {
            AgentState::NeedsYou | AgentState::Failed => 20,
            AgentState::Running => 21,
            AgentState::Waiting => 22,
            AgentState::Queued => 23,
            AgentState::Done => 24,
            AgentState::Stopped => 25,
        },
    };
    (generated_worker, named_rank, id)
}

fn hash_topology(
    nodes: &[TreeNodeInput],
    folded_counts: &HashMap<String, usize>,
    metrics: TreeMetrics,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    metrics.card_w.to_bits().hash(&mut h);
    metrics.card_h.to_bits().hash(&mut h);
    metrics.column_pitch.to_bits().hash(&mut h);
    metrics.sibling_pitch.to_bits().hash(&mut h);
    nodes.len().hash(&mut h);
    for n in nodes {
        n.id.hash(&mut h);
        n.parent_id.hash(&mut h);
        n.order.hash(&mut h);
    }
    let mut folded: Vec<(&String, &usize)> = folded_counts.iter().collect();
    folded.sort_by_key(|(k, _)| *k);
    folded.hash(&mut h);
    h.finish()
}

fn hash_states(nodes: &[TreeNodeInput]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for n in nodes {
        n.id.hash(&mut h);
        n.state.index().hash(&mut h);
    }
    h.finish()
}

fn preorder_indices(layout: &TreeLayout) -> Vec<usize> {
    let mut kids: Vec<Vec<usize>> = vec![Vec::new(); layout.cards.len()];
    let mut roots = Vec::new();
    for (idx, card) in layout.cards.iter().enumerate() {
        match card.parent {
            Some(p) => kids[p].push(idx),
            None => roots.push(idx),
        }
    }
    for list in &mut kids {
        list.sort_by(|a, b| layout.cards[*a].rect.y.total_cmp(&layout.cards[*b].rect.y));
    }
    roots.sort_by(|a, b| layout.cards[*a].rect.y.total_cmp(&layout.cards[*b].rect.y));
    let mut out = Vec::with_capacity(layout.cards.len());
    let mut stack: Vec<usize> = roots.into_iter().rev().collect();
    while let Some(idx) = stack.pop() {
        out.push(idx);
        for &child in kids[idx].iter().rev() {
            stack.push(child);
        }
    }
    out
}

fn active_ancestry(layout: &TreeLayout, target_id: Option<&str>) -> HashSet<usize> {
    let mut set = HashSet::new();
    let Some(target) = target_id.and_then(|id| layout.cards.iter().position(|c| c.id == id)) else {
        return set;
    };
    let mut cur = Some(target);
    while let Some(idx) = cur {
        set.insert(idx);
        cur = layout.cards[idx].parent;
    }
    set
}

/// Fills `layout.panel` for the main window (36px L1 toolbar + L0 canvas or keyboard-navigable outline).
pub fn render_tree(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_tree_for_target(session, layout, &TreeInteractionTarget::MainWindow, cx)
}

/// Shared tree surface whose camera, selection, hover and fold state belong to `target` alone.
pub fn render_tree_for_target(
    session: &DesktopSession,
    layout: &LayoutRects,
    target: &TreeInteractionTarget,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    hover::ensure_observers_installed(&cx.entity(), cx);
    let view = target.view(session, cx);
    let mission_id = target.mission_id(session, cx);
    let metrics = metrics_for_layout(layout);
    let root_id = session
        .snapshot
        .missions
        .get(&mission_id)
        .map(|m| m.root_id.clone())
        .unwrap_or_default();
    let (tree_layout, folded_counts, expanded_deck_ids, minimap_snapshot) =
        target.sync_cache(cx, |cache| {
            cache.sync_from_snapshot_with_decks(
                &mission_id,
                &root_id,
                &session.snapshot.agents,
                session.snapshot.revision,
                view.focused_subtree.as_deref(),
                &view.expanded_decks,
                false,
                view.selected_agent_id.as_deref(),
                layout.mode,
                metrics,
            );
        });

    let ctx = TreeCtx {
        target: target.clone(),
        view,
        mission_id,
        root_id,
    };
    let toolbar_rect = local(layout.panel_toolbar, layout.panel);
    let body_rect = local(layout.panel_body, layout.panel);

    let surface_id = hover::TreeSurfaceId::from_target(target);
    let open_windows: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();
    let (window_id, has_focus_handle) = {
        let registry = cx.default_global::<hover::TreeWindowRegistry>();
        let window_id = registry.resolve_window_id(surface_id, session, &open_windows);
        let has_handle = registry.slot_mut(window_id).focus_handle.is_some();
        (window_id, has_handle)
    };
    let created_focus = (!has_focus_handle).then(|| cx.focus_handle());
    let canvas_chosen = cx
        .default_global::<hover::TreeWindowRegistry>()
        .slot_mut(window_id)
        .canvas_chosen;
    let outline_active = use_outline_mode(ctx.view.outline_mode, canvas_chosen, layout);

    let (canvas_focus, hover_active_agent, hover_progress, space_held, canvas_dragging) = {
        let registry = cx.default_global::<hover::TreeWindowRegistry>();
        let slot = registry.slot_mut(window_id);
        if let Some(handle) = created_focus {
            slot.focus_handle.get_or_insert(handle);
        }
        let canvas_focus = slot
            .focus_handle
            .clone()
            .expect("tree canvas focus handle initialized");
        let mission_changed = slot.last_mission_id != ctx.mission_id
            || (!target.is_popout() && slot.last_mission_switch_seq != session.mission_switch_seq);
        if mission_changed {
            slot.reset_for_context_change();
            slot.last_mission_id = ctx.mission_id.clone();
            slot.last_mission_switch_seq = session.mission_switch_seq;
        }
        if outline_active {
            if slot.hover.active_agent.is_some() || slot.hover.is_animating() {
                slot.reset_hover_only();
            }
        } else {
            if !target.is_popout() && !slot.hover.interacted {
                let seeded = session
                    .capture_hover_agent
                    .as_deref()
                    .or(session.capture_menu_agent.as_deref());
                if let Some(id) = seeded
                    && (slot.hover.active_agent.as_deref() != Some(id) || slot.hover.progress < 1.0)
                {
                    slot.hover.seed_open(id);
                }
            }
            let is_main_window = !target.is_popout();
            let any_menu_open = session
                .context_menu
                .as_ref()
                .is_some_and(|menu| menu.matches_window(window_id, is_main_window));
            let active_id = slot.hover.active_agent.clone();
            let menu_open_for_active = active_id.as_deref().is_some_and(|id| {
                session.context_menu.as_ref().is_some_and(|menu| {
                    menu.agent_id == id && menu.matches_window(window_id, is_main_window)
                })
            });
            if any_menu_open {
                slot.hover.cancel_pending_enter();
                if !menu_open_for_active && slot.hover.active_agent.is_some() {
                    slot.hover.cancel_for_context_menu();
                    slot.frame_scheduled_gen = None;
                }
            }
            if slot.menu_was_open_for_active
                && !menu_open_for_active
                && slot.hover.interacted
                && !slot.hover.pointer_in_card
                && !slot.hover.pointer_in_tray
                && !slot.hover.is_animating()
                && slot.hover.pending_close_gen.is_none()
            {
                slot.hover.start_close(Instant::now());
            }
            slot.menu_was_open_for_active = menu_open_for_active;
        }
        (
            canvas_focus,
            slot.hover.active_agent.clone(),
            slot.hover.progress,
            slot.space_held,
            matches!(slot.drag, hover::DragState::Canvas { .. }),
        )
    };

    let scope_label = wave_status_label(session, &ctx.root_id);
    let toolbar = render_toolbar(
        session,
        &ctx,
        layout,
        outline_active,
        scope_label,
        tree_layout.world,
        cx,
    );
    let body = if outline_active {
        render_outline(
            session,
            &ctx,
            layout,
            &tree_layout,
            &folded_counts,
            &expanded_deck_ids,
            cx,
        )
    } else {
        render_canvas(
            session,
            &ctx,
            layout,
            body_rect,
            window_id,
            canvas_focus.clone(),
            space_held,
            canvas_dragging,
            hover_active_agent,
            hover_progress,
            &tree_layout,
            &folded_counts,
            &expanded_deck_ids,
            minimap_snapshot,
            cx,
        )
    };

    let nav_layout = Arc::clone(&tree_layout);
    let nav_target = ctx.target.clone();
    let nav_mission = ctx.mission_id.clone();
    let nav_is_popout = ctx.target.is_popout();
    let zoom_reset_target = ctx.target.clone();
    let zoom_in_target = ctx.target.clone();
    let zoom_out_target = ctx.target.clone();
    let zoom_layout = *layout;
    let zoom_world = tree_layout.world;
    let zoom_center = (body_rect.w * 0.5, body_rect.h * 0.5);

    div()
        .id("tree-panel-root")
        .track_focus(&canvas_focus)
        .relative()
        .size_full()
        .bg(theme::BG)
        .on_action(cx.listener(move |s, _: &ZoomReset, window, cx| {
            let from = current_tree_camera(
                &zoom_reset_target,
                s,
                &zoom_layout,
                zoom_world,
                window.window_handle().window_id(),
                cx,
            );
            let to = auto_fit_camera(zoom_world, &zoom_layout);
            start_camera_tween(
                &zoom_reset_target,
                s,
                &zoom_layout,
                from,
                to,
                false,
                window,
                cx,
            );
        }))
        .on_action(cx.listener(move |s, _: &ZoomIn, window, cx| {
            move_camera(
                &zoom_in_target,
                s,
                &zoom_layout,
                zoom_world,
                window.window_handle().window_id(),
                cx,
                |cam| zoom_camera_at(cam, zoom_center, cam.zoom * ZOOM_STEP),
            );
        }))
        .on_action(cx.listener(move |s, _: &ZoomOut, window, cx| {
            move_camera(
                &zoom_out_target,
                s,
                &zoom_layout,
                zoom_world,
                window.window_handle().window_id(),
                cx,
                |cam| zoom_camera_at(cam, zoom_center, cam.zoom / ZOOM_STEP),
            );
        }))
        .on_key_down(cx.listener(move |s, event: &KeyDownEvent, window, cx| {
            if s.context_menu.as_ref().is_some_and(|menu| {
                menu.matches_window(window.window_handle().window_id(), !nav_is_popout)
            }) {
                return;
            }
            if event.keystroke.key.as_str() == "space"
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.platform
                && !event.keystroke.modifiers.alt
            {
                let win_id = window.window_handle().window_id();
                let slot = cx
                    .default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id);
                if !slot.space_held {
                    slot.space_held = true;
                    window.refresh();
                }
                return;
            }
            let selected = nav_target.view(s, cx).selected_agent_id;
            let dir = match event.keystroke.key.as_str() {
                "up" => Some(TreeNavDir::Up),
                "down" => Some(TreeNavDir::Down),
                "left" => Some(TreeNavDir::Left),
                "right" => Some(TreeNavDir::Right),
                "enter" => {
                    if let Some(agent_id) = selected {
                        open_tree_agent_inline(
                            s,
                            &nav_target,
                            &nav_mission,
                            &agent_id,
                            window.window_handle().window_id(),
                            cx,
                        );
                    }
                    return;
                }
                _ => None,
            };
            if let Some(dir) = dir
                && let Some(next_id) =
                    navigate_tree(&nav_layout, selected.as_deref(), dir, outline_active)
            {
                nav_target.update(s, cx, |v| v.selected_agent_id = Some(next_id));
            }
        }))
        .on_key_up(cx.listener(move |_, event: &KeyUpEvent, window, cx| {
            if event.keystroke.key.as_str() == "space" {
                let win_id = window.window_handle().window_id();
                let slot = cx
                    .default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id);
                if slot.space_held {
                    slot.space_held = false;
                    window.refresh();
                }
            }
        }))
        .child(placed(toolbar_rect).child(toolbar))
        .child(placed(body_rect).child(body))
        .into_any_element()
}

fn current_tree_camera(
    target: &TreeInteractionTarget,
    session: &DesktopSession,
    layout: &LayoutRects,
    world: Rect,
    window_id: WindowId,
    cx: &mut App,
) -> Camera {
    if let Some(tween) = cx
        .default_global::<hover::TreeWindowRegistry>()
        .slot_mut(window_id)
        .camera_tween
    {
        return tween.sample(Instant::now()).0;
    }
    let view = target.view(session, cx);
    effective_camera(&view, layout, world)
}

/// Per-render inputs every tree handler needs: whose state it is and which mission it shows.
struct TreeCtx {
    target: TreeInteractionTarget,
    view: TreeViewState,
    mission_id: String,
    root_id: String,
}

fn resolve_tree_agent_target(
    session: &DesktopSession,
    mission_id: &str,
    agent_id: &str,
) -> Option<AgentTarget> {
    if let Some(mut target) = session.resolve_agent_target(agent_id) {
        if target.mission_id.is_empty() && !mission_id.is_empty() {
            target.mission_id = mission_id.to_owned();
        }
        return Some(target);
    }
    session.agent(agent_id).map(|agent| AgentTarget {
        mission_id: mission_id.to_owned(),
        agent_id: agent_id.to_owned(),
        thread_id: agent.thread_id.clone(),
    })
}

fn open_tree_agent_inline(
    session: &mut DesktopSession,
    target: &TreeInteractionTarget,
    mission_id: &str,
    agent_id: &str,
    window_id: WindowId,
    cx: &mut Context<DesktopSession>,
) {
    clear_window_hover_for_interaction(window_id, cx);
    target.update(session, cx, |v| {
        v.selected_agent_id = Some(agent_id.to_owned());
    });
    if let Some(agent_target) = resolve_tree_agent_target(session, mission_id, agent_id) {
        session.open_agent_inline(agent_target, cx);
    }
}

fn open_tree_context_menu(
    session: &mut DesktopSession,
    mission_id: &str,
    agent_id: &str,
    anchor: MenuAnchor,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) {
    if let Some(agent_target) = resolve_tree_agent_target(session, mission_id, agent_id) {
        session.open_context_menu_for_target_in_window(agent_target, anchor, window_id, cx);
    } else {
        session.open_context_menu_in_window(agent_id.to_owned(), anchor.as_tuple(), window_id, cx);
    }
}

fn toggle_tree_deck_for_target(
    session: &mut DesktopSession,
    target: &TreeInteractionTarget,
    deck_id: &str,
    window_id: WindowId,
    cx: &mut Context<DesktopSession>,
) {
    clear_window_hover_for_interaction(window_id, cx);
    let _ = cancel_camera_tween(window_id, cx);
    match target {
        TreeInteractionTarget::MainWindow => {
            session.tree_pan = (0.0, 0.0);
            session.tree_zoom = 1.0;
            session.tree_camera_custom = false;
            session.toggle_tree_deck(deck_id, cx);
        }
        TreeInteractionTarget::Popout(local) => local.update(cx, |local, cx| {
            if !local.tree.expanded_decks.remove(deck_id) {
                local.tree.expanded_decks.insert(deck_id.to_owned());
            }
            local.tree.reset_camera();
            cx.notify();
        }),
    }
}

fn collapse_all_decks_for_target(
    session: &mut DesktopSession,
    target: &TreeInteractionTarget,
    window_id: WindowId,
    cx: &mut Context<DesktopSession>,
) {
    clear_window_hover_for_interaction(window_id, cx);
    let _ = cancel_camera_tween(window_id, cx);
    match target {
        TreeInteractionTarget::MainWindow => {
            session.tree_pan = (0.0, 0.0);
            session.tree_zoom = 1.0;
            session.tree_camera_custom = false;
            session.collapse_all_tree_decks(cx);
        }
        TreeInteractionTarget::Popout(local) => local.update(cx, |local, cx| {
            if !local.tree.expanded_decks.is_empty() {
                local.tree.expanded_decks.clear();
                local.tree.reset_camera();
                cx.notify();
            }
        }),
    }
}

fn handle_surface_hover(
    session: &DesktopSession,
    target: &TreeInteractionTarget,
    agent_id: &str,
    is_card: bool,
    is_hovered: bool,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    let window_id = window.window_handle().window_id();
    let surface_id = hover::TreeSurfaceId::from_target(target);
    let is_main_window = !target.is_popout();
    let any_menu_open = session
        .context_menu
        .as_ref()
        .is_some_and(|menu| menu.matches_window(window_id, is_main_window));
    let menu_open_for_agent = session.context_menu.as_ref().is_some_and(|menu| {
        menu.agent_id == agent_id && menu.matches_window(window_id, is_main_window)
    });
    let reduce_motion = cx.reduce_motion();
    let now = Instant::now();

    let (enter_token, grace_token, should_animate, needs_refresh) = {
        let registry = cx.default_global::<hover::TreeWindowRegistry>();
        registry.bind_surface(surface_id, window_id);
        let slot = registry.slot_mut(window_id);
        let prev_active = slot.hover.active_agent.clone();
        let prev_progress = slot.hover.progress;
        let mut enter_token = None;
        let mut grace_token = None;

        if is_hovered {
            if is_card {
                if any_menu_open && !menu_open_for_agent {
                    slot.hover.cancel_pending_enter();
                } else {
                    enter_token = slot.hover.request_enter_card(agent_id, now);
                    if enter_token.is_none() {
                        slot.hover.snap_animation_if_reduced(reduce_motion);
                    }
                }
            } else {
                slot.hover.enter_tray(agent_id, now);
                slot.hover.snap_animation_if_reduced(reduce_motion);
            }
        } else if is_card {
            grace_token = slot.hover.leave_card(agent_id, menu_open_for_agent, now);
        } else {
            grace_token = slot.hover.leave_tray(agent_id, menu_open_for_agent, now);
        }

        let changed = slot.hover.active_agent != prev_active
            || (slot.hover.progress - prev_progress).abs() > 1e-4;
        (enter_token, grace_token, slot.hover.is_animating(), changed)
    };

    // Hover state stays view-local; refresh only this window without notifying DesktopSession.
    if needs_refresh {
        window.refresh();
    }

    if should_animate {
        let session_entity = cx.entity();
        hover::schedule_frame_if_animating(session_entity, target.clone(), window, window_id, cx);
    }

    if let Some(token) = enter_token {
        let target_for_timer = target.clone();
        cx.spawn_in(window, async move |weak_session, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(hover::ENTER_DELAY_MS))
                .await;
            let _ = cx.update(|window, cx| {
                let Some(session_entity) = weak_session.upgrade() else {
                    return;
                };
                let any_menu_open = session_entity
                    .read(cx)
                    .context_menu
                    .as_ref()
                    .is_some_and(|m| m.matches_window(window_id, !target_for_timer.is_popout()));
                let reduce_motion = cx.reduce_motion();
                let (fired, animating) = {
                    let registry = cx.default_global::<hover::TreeWindowRegistry>();
                    let slot = registry.slot_mut(window_id);
                    let fired = slot.hover.fire_enter_delay(
                        &token.agent_id,
                        token.generation,
                        any_menu_open,
                        Instant::now(),
                    );
                    if fired {
                        slot.hover.snap_animation_if_reduced(reduce_motion);
                    }
                    (fired, slot.hover.is_animating())
                };
                if fired {
                    window.refresh();
                    if animating {
                        hover::schedule_frame_if_animating(
                            session_entity,
                            target_for_timer.clone(),
                            window,
                            window_id,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    if let Some(token) = grace_token {
        let target_for_timer = target.clone();
        cx.spawn_in(window, async move |weak_session, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(hover::CLOSE_GRACE_MS))
                .await;
            let _ = cx.update(|window, cx| {
                let Some(session_entity) = weak_session.upgrade() else {
                    return;
                };
                let menu_open = session_entity
                    .read(cx)
                    .context_menu
                    .as_ref()
                    .is_some_and(|m| {
                        m.agent_id == token.agent_id
                            && m.matches_window(window_id, !target_for_timer.is_popout())
                    });
                let reduce_motion = cx.reduce_motion();
                let (fired, animating) = {
                    let registry = cx.default_global::<hover::TreeWindowRegistry>();
                    let slot = registry.slot_mut(window_id);
                    let fired = slot.hover.fire_grace_timer(
                        &token.agent_id,
                        token.generation,
                        menu_open,
                        Instant::now(),
                    );
                    if fired {
                        slot.hover.snap_animation_if_reduced(reduce_motion);
                    }
                    (fired, slot.hover.is_animating())
                };
                if fired {
                    window.refresh();
                    if animating {
                        hover::schedule_frame_if_animating(
                            session_entity,
                            target_for_timer.clone(),
                            window,
                            window_id,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }
}

fn state_icon(id: impl Into<ElementId>, state: AgentState, size_px: f32) -> AnyElement {
    if state == AgentState::Running {
        components::any(components::running_icon(id, size_px, state.color()))
    } else {
        components::any(components::icon(state.icon_name(), size_px, state.color()))
    }
}

struct ForegroundCard {
    agent_id: String,
    state: AgentState,
    screen_rect: Rect,
    attached_tray: Option<TrayGeometry>,
    selected: bool,
    folded: usize,
    expanded_deck: bool,
    progress: f32,
}

#[allow(clippy::too_many_arguments)]
fn render_canvas(
    session: &DesktopSession,
    ctx: &TreeCtx,
    layout: &LayoutRects,
    body_rect: Rect,
    window_id: WindowId,
    canvas_focus: FocusHandle,
    space_held: bool,
    canvas_dragging: bool,
    hover_active_agent: Option<String>,
    hover_progress: f32,
    tree_layout: &Arc<TreeLayout>,
    folded_counts: &HashMap<String, usize>,
    expanded_deck_ids: &HashSet<String>,
    minimap: Arc<MinimapCache>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let view = &ctx.view;
    let reduce_motion = cx.reduce_motion();
    let camera = {
        let registry = cx.default_global::<hover::TreeWindowRegistry>();
        let slot = registry.slot_mut(window_id);
        if let Some(tween) = slot.camera_tween {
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
        } else {
            effective_camera(view, layout, tree_layout.world)
        }
    };
    let visible = cull(tree_layout, &camera, body_rect.w, body_rect.h);
    let lod = lod_for_zoom(camera.zoom);
    let active_target = hover_active_agent
        .as_deref()
        .or(view.selected_agent_id.as_deref());
    let ancestry = active_ancestry(tree_layout, active_target);
    let projected = project_visible_cards(tree_layout, &visible, &camera);

    let bg_edges: Vec<([(f32, f32); 4], EdgeStyle)> = visible
        .edges
        .iter()
        .map(|&(p_idx, c_idx)| {
            let a = camera.world_to_screen(tree_layout.cards[p_idx].right_mid());
            let b = camera.world_to_screen(tree_layout.cards[c_idx].left_mid());
            let curve = edge_curve(a, b);
            let on_path = ancestry.contains(&p_idx) && ancestry.contains(&c_idx);
            let style = edge_style(tree_layout.cards[c_idx].state, on_path);
            (curve, style)
        })
        .collect();

    let dot_camera = camera;
    let prepaint_session = cx.entity();
    let prepaint_target = ctx.target.clone();
    let prepaint_tree_layout = Arc::clone(tree_layout);
    let prepaint_layout_rects = *layout;
    let prepaint_focus = canvas_focus.clone();
    let backdrop = canvas(
        move |bounds, window, cx| {
            let actual_win_id = window.window_handle().window_id();
            let surface = hover::TreeSurfaceId::from_target(&prepaint_target);
            let (need_observers, pending_commit, hover_animating) = {
                let registry = cx.default_global::<hover::TreeWindowRegistry>();
                registry.bind_surface(surface, actual_win_id);
                let slot = registry.slot_mut(actual_win_id);
                slot.focus_handle
                    .get_or_insert_with(|| prepaint_focus.clone());
                if slot.space_held && !prepaint_focus.is_focused(window) {
                    slot.clear_for_blur();
                }
                let commit = if slot.camera_tween.is_none() {
                    slot.pending_camera_commit.take()
                } else {
                    None
                };
                (
                    slot.window_observers.is_empty(),
                    commit,
                    slot.hover.is_animating(),
                )
            };

            if need_observers {
                let blur_handle = prepaint_focus.clone();
                let observers = prepaint_session.update(cx, |_, cx| {
                    let act = cx.observe_window_activation(window, move |_, window, cx| {
                        if !window.is_window_active() {
                            let win_id = window.window_handle().window_id();
                            if cx
                                .default_global::<hover::TreeWindowRegistry>()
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
                            .default_global::<hover::TreeWindowRegistry>()
                            .slot_mut(win_id)
                            .clear_for_blur()
                        {
                            window.refresh();
                        }
                    });
                    vec![act, blur]
                });
                cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(actual_win_id)
                    .window_observers = observers;
            }

            if let Some((final_cam, custom_after)) = pending_commit {
                prepaint_session.update(cx, |s, cx| {
                    prepaint_target.update(s, cx, |v| {
                        if custom_after {
                            write_camera(v, &prepaint_layout_rects, final_cam);
                        } else {
                            v.reset_camera();
                        }
                    });
                });
            }

            if !prepaint_target.is_popout() {
                let reveal_id = prepaint_session.update(cx, |s, _| s.take_pending_reveal_agent());
                if let Some(agent_id) = reveal_id {
                    if let Some(card) = prepaint_tree_layout.card(&agent_id) {
                        let vp_w = f32::from(bounds.size.width)
                            .max(prepaint_layout_rects.panel_body.w)
                            .max(1.0);
                        let vp_h = f32::from(bounds.size.height)
                            .max(prepaint_layout_rects.panel_body.h)
                            .max(1.0);
                        let target_zoom = dot_camera.zoom.clamp(0.85, ZOOM_MAX);
                        let target_cam = camera_centering_rect(card.rect, target_zoom, vp_w, vp_h);
                        let reduce = cx.reduce_motion();
                        if reduce {
                            {
                                let slot = cx
                                    .default_global::<hover::TreeWindowRegistry>()
                                    .slot_mut(actual_win_id);
                                slot.camera_tween = None;
                                slot.pending_camera_commit = None;
                            }
                            prepaint_session.update(cx, |s, cx| {
                                prepaint_target.update(s, cx, |v| {
                                    v.selected_agent_id = Some(agent_id);
                                    write_camera(v, &prepaint_layout_rects, target_cam);
                                });
                            });
                        } else {
                            {
                                let slot = cx
                                    .default_global::<hover::TreeWindowRegistry>()
                                    .slot_mut(actual_win_id);
                                slot.camera_tween =
                                    Some(CameraTween::new(dot_camera, target_cam, Instant::now()));
                                slot.pending_camera_commit = Some((target_cam, true));
                            }
                            prepaint_session.update(cx, |s, cx| {
                                prepaint_target.update(s, cx, |v| {
                                    v.selected_agent_id = Some(agent_id);
                                });
                            });
                        }
                    } else if prepaint_session
                        .read(cx)
                        .snapshot
                        .agents
                        .contains_key(&agent_id)
                    {
                        prepaint_session.update(cx, |s, cx| {
                            s.selected_agent_id = Some(agent_id.clone());
                            s.pending_reveal_agent = Some(agent_id);
                            cx.notify();
                        });
                    }
                }
            }

            let tween_active = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot_mut(actual_win_id)
                .camera_tween
                .is_some();
            if tween_active && !cx.reduce_motion() {
                window.request_animation_frame();
            }

            if hover_animating {
                hover::schedule_frame_if_animating(
                    prepaint_session.clone(),
                    prepaint_target.clone(),
                    window,
                    actual_win_id,
                    cx,
                );
            }
        },
        move |bounds, (), window, _| {
            paint_dot_grid(bounds, dot_camera, window);
            paint_edges(bounds, &bg_edges, window);
        },
    )
    .size_full();

    let panel_origin = (layout.panel_body.x, layout.panel_body.y);
    let mut card_layer = div().absolute().left(px(0.0)).top(px(0.0)).size_full();
    let mut foreground_card: Option<ForegroundCard> = None;
    for (idx, screen_rect) in projected {
        let card = &tree_layout.cards[idx];
        let folded = folded_counts.get(&card.id).copied().unwrap_or(0);
        let expanded_deck = expanded_deck_ids.contains(&card.id);
        if folded > 0 {
            for backing in deck_backing_rects(screen_rect, camera.zoom) {
                card_layer = card_layer.child(
                    placed(backing)
                        .rounded(px(card_radius(camera.zoom)))
                        .bg(theme::NAV)
                        .border_1()
                        .border_color(theme::CARD_EDGE),
                );
            }
        }
        let selected = view.selected_agent_id.as_deref() == Some(card.id.as_str());
        let is_active_hover = hover_active_agent.as_deref() == Some(card.id.as_str());
        let attached_tray = tray_geometry(screen_rect, body_rect.h, camera.zoom);

        if !ctx.target.is_popout()
            && session.capture_menu_agent.as_deref() == Some(card.id.as_str())
            && let Some(geom) = attached_tray
        {
            let anchor = more_button_menu_anchor(layout, geom);
            let seed_window_id = cx
                .windows()
                .into_iter()
                .map(|w| w.window_id())
                .find(|&id| id == window_id);
            let needs_seed = {
                let registry = cx.default_global::<hover::TreeWindowRegistry>();
                let slot = registry.slot_mut(window_id);
                if !slot.hover.interacted
                    && slot.seeded_menu_agent.as_deref() != Some(card.id.as_str())
                {
                    let menu_needs_anchor = match &session.context_menu {
                        None => true,
                        Some(m) => {
                            m.agent_id == card.id
                                && m.matches_window(window_id, true)
                                && (m.window_id != seed_window_id
                                    || (m.position.0 - anchor.x).abs() > 0.5
                                    || (m.position.1 - anchor.y).abs() > 0.5)
                        }
                    };
                    if menu_needs_anchor {
                        slot.seeded_menu_agent = Some(card.id.clone());
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if needs_seed {
                let session_weak = cx.weak_entity();
                let menu_agent_id = card.id.clone();
                let menu_mission = ctx.mission_id.clone();
                cx.defer(move |cx| {
                    session_weak
                        .update(cx, |s, cx| {
                            if let Some(target) =
                                resolve_tree_agent_target(s, &menu_mission, &menu_agent_id)
                            {
                                s.open_context_menu_for_target_in_window(
                                    target,
                                    anchor,
                                    seed_window_id,
                                    cx,
                                );
                            }
                        })
                        .ok();
                });
            }
        }

        if is_active_hover {
            foreground_card = Some(ForegroundCard {
                agent_id: card.id.clone(),
                state: card.state,
                screen_rect,
                attached_tray,
                selected,
                folded,
                expanded_deck,
                progress: hover_progress,
            });
            continue;
        }
        card_layer = card_layer.child(render_standalone_card(
            session,
            ctx,
            layout,
            &card.id,
            card.state,
            screen_rect,
            CardFlags {
                lod,
                zoom: camera.zoom,
                selected,
                hovered: false,
                folded_count: folded,
                expanded_deck,
            },
            cx,
        ));
    }

    let foreground_el = foreground_card.map(|fg| {
        let flags = CardFlags {
            lod,
            zoom: camera.zoom,
            selected: fg.selected,
            hovered: true,
            folded_count: fg.folded,
            expanded_deck: fg.expanded_deck,
        };
        if fg.progress > 0.0
            && let Some(geom) = fg.attached_tray
        {
            render_unified_hover_card(
                session,
                ctx,
                layout,
                &fg.agent_id,
                fg.state,
                fg.screen_rect,
                geom,
                fg.progress,
                flags,
                cx,
            )
        } else {
            render_standalone_card(
                session,
                ctx,
                layout,
                &fg.agent_id,
                fg.state,
                fg.screen_rect,
                flags,
                cx,
            )
        }
    });

    let show_minimap = body_rect.h >= 120.0
        && body_rect.w >= 260.0
        && graph_exceeds_viewport(tree_layout.world, &camera, body_rect.w, body_rect.h);
    let mm_rect = minimap_rect(body_rect, layout);
    let minimap_el =
        show_minimap.then(|| render_minimap(ctx, layout, body_rect, mm_rect, minimap, camera, cx));
    let zoom_controls = render_zoom_controls(ctx, layout, body_rect, tree_layout.world, camera, cx);

    let layout_scroll = *layout;
    let layout_pinch = *layout;
    let layout_capture = *layout;
    let layout_down = *layout;
    let layout_move = *layout;
    let world_scroll = tree_layout.world;
    let world_pinch = tree_layout.world;
    let world_capture = tree_layout.world;
    let world_down = tree_layout.world;
    let scroll_target = ctx.target.clone();
    let pinch_target = ctx.target.clone();
    let capture_target = ctx.target.clone();
    let down_target = ctx.target.clone();
    let move_target = ctx.target.clone();
    let capture_focus = canvas_focus.clone();
    let down_focus = canvas_focus;

    let mut stage = div()
        .id("tree-canvas-stage")
        .relative()
        .size_full()
        .overflow_hidden()
        .bg(theme::BG)
        .when(canvas_dragging, |el| el.cursor(CursorStyle::ClosedHand))
        .when(!canvas_dragging && space_held, |el| {
            el.cursor(CursorStyle::OpenHand)
        })
        .on_scroll(cx.listener(move |s, event: &ScrollEvent, window, cx| {
            let delta = event.delta.pixel_delta(px(24.0));
            let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
            let local_cursor = (
                f32::from(event.position.x) - panel_origin.0,
                f32::from(event.position.y) - panel_origin.1,
            );
            let zoom_mod = event.modifiers.control || event.modifiers.platform;
            move_camera(
                &scroll_target,
                s,
                &layout_scroll,
                world_scroll,
                window.window_handle().window_id(),
                cx,
                |cam| {
                    if zoom_mod {
                        if dy.abs() > f32::EPSILON {
                            apply_damped_zoom(cam, local_cursor, -dy);
                        }
                    } else {
                        apply_pan_delta(cam, dx, dy);
                    }
                },
            );
        }))
        .on_pinch(cx.listener(move |s, event: &PinchEvent, window, cx| {
            if event.delta.abs() <= f32::EPSILON {
                return;
            }
            let local_cursor = (
                f32::from(event.position.x) - panel_origin.0,
                f32::from(event.position.y) - panel_origin.1,
            );
            move_camera(
                &pinch_target,
                s,
                &layout_pinch,
                world_pinch,
                window.window_handle().window_id(),
                cx,
                |cam| apply_pinch_zoom(cam, local_cursor, event.delta),
            );
        }))
        .capture_any_mouse_down(cx.listener(move |s, event: &MouseDownEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            let space_down = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot_mut(win_id)
                .space_held;
            let pan_override = event.button == MouseButton::Middle
                || (event.button == MouseButton::Left && space_down);
            if !pan_override {
                return;
            }
            // Intercept Space+drag and middle-mouse drag before child cards so panning works over cards.
            cx.stop_propagation();
            capture_focus.focus(window, cx);
            clear_window_hover_for_interaction(win_id, cx);
            let start_camera = cancel_camera_tween(win_id, cx).unwrap_or_else(|| {
                let view = capture_target.view(s, cx);
                effective_camera(&view, &layout_capture, world_capture)
            });
            cx.default_global::<hover::TreeWindowRegistry>()
                .slot_mut(win_id)
                .drag = hover::DragState::Canvas {
                button: event.button,
                start_mouse: (f32::from(event.position.x), f32::from(event.position.y)),
                start_camera,
            };
            window.refresh();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |s, event: &MouseDownEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                down_focus.focus(window, cx);
                clear_window_hover_for_interaction(win_id, cx);
                let start_camera = cancel_camera_tween(win_id, cx).unwrap_or_else(|| {
                    let view = down_target.view(s, cx);
                    effective_camera(&view, &layout_down, world_down)
                });
                cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id)
                    .drag = hover::DragState::Canvas {
                    button: MouseButton::Left,
                    start_mouse: (f32::from(event.position.x), f32::from(event.position.y)),
                    start_camera,
                };
                window.refresh();
            }),
        )
        .on_mouse_move(cx.listener(move |s, event: &MouseMoveEvent, window, cx| {
            let win_id = window.window_handle().window_id();
            let state = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot_mut(win_id)
                .drag;
            if let hover::DragState::Canvas {
                button,
                start_mouse,
                start_camera,
            } = state
            {
                if event.pressed_button != Some(button) {
                    cx.default_global::<hover::TreeWindowRegistry>()
                        .slot_mut(win_id)
                        .drag = hover::DragState::None;
                    window.refresh();
                    return;
                }
                clear_window_hover_for_interaction(win_id, cx);
                let zoom = start_camera.zoom.clamp(ZOOM_MIN, ZOOM_MAX);
                let dx = f32::from(event.position.x) - start_mouse.0;
                let dy = f32::from(event.position.y) - start_mouse.1;
                let cam = Camera {
                    pan: (
                        start_camera.pan.0 - dx / zoom,
                        start_camera.pan.1 - dy / zoom,
                    ),
                    zoom,
                };
                move_target.update(s, cx, |v| {
                    write_camera(v, &layout_move, cam);
                });
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx
                    .default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id);
                if matches!(slot.drag, hover::DragState::Canvas { .. }) {
                    slot.drag = hover::DragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx
                    .default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id);
                if matches!(slot.drag, hover::DragState::Canvas { .. }) {
                    slot.drag = hover::DragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx
                    .default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id);
                if matches!(slot.drag, hover::DragState::Canvas { .. }) {
                    slot.drag = hover::DragState::None;
                    window.refresh();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Middle,
            cx.listener(|_, _: &MouseUpEvent, window, cx| {
                let win_id = window.window_handle().window_id();
                let slot = cx
                    .default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(win_id);
                if matches!(slot.drag, hover::DragState::Canvas { .. }) {
                    slot.drag = hover::DragState::None;
                    window.refresh();
                }
            }),
        )
        .child(backdrop)
        .child(card_layer);

    if let Some(fg) = foreground_el {
        stage = stage.child(fg);
    }

    stage = stage.child(zoom_controls);
    if let Some(minimap_el) = minimap_el {
        stage = stage.child(minimap_el);
    }

    stage.into_any_element()
}

pub(crate) fn paint_dot_grid(bounds: Bounds<Pixels>, camera: Camera, window: &mut Window) {
    let step = (DOT_PITCH * camera.zoom).max(DOT_PITCH);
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

fn paint_edges(
    bounds: Bounds<Pixels>,
    edges: &[([(f32, f32); 4], EdgeStyle)],
    window: &mut Window,
) {
    if edges.is_empty() {
        return;
    }
    let mut buckets: Vec<(Token, f32, PathBuilder)> = Vec::with_capacity(4);
    let origin = bounds.origin;
    let to_pt = |p: (f32, f32)| point(origin.x + px(p.0), origin.y + px(p.1));

    for &(curve, style) in edges {
        let builder = if let Some(entry) = buckets
            .iter_mut()
            .find(|(c, w, _)| *c == style.color && (*w - style.width).abs() < 0.01)
        {
            &mut entry.2
        } else {
            buckets.push((
                style.color,
                style.width,
                PathBuilder::stroke(px(style.width)),
            ));
            &mut buckets.last_mut().expect("just pushed").2
        };
        builder.move_to(to_pt(curve[0]));
        builder.cubic_bezier_to(to_pt(curve[3]), to_pt(curve[1]), to_pt(curve[2]));
    }

    for (color, _, builder) in buckets {
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::compute_layout_with_split;

    #[test]
    fn hover_tray_has_exactly_three_everyday_actions_per_role() {
        let worker = tray_actions("worker", AgentState::Running, false);
        assert_eq!(
            worker.iter().map(|a| a.kind).collect::<Vec<_>>(),
            vec![
                TrayActionKind::Open,
                TrayActionKind::Stop,
                TrayActionKind::More,
            ]
        );
        assert_eq!(worker[0].label, "Open");
        assert_eq!(worker[1].label, "Stop");
        assert!(worker[1].danger);
        assert!(worker[2].separator_before);

        let lead = tray_actions("lead", AgentState::Running, true);
        assert_eq!(
            lead.iter().map(|a| a.kind).collect::<Vec<_>>(),
            vec![
                TrayActionKind::Open,
                TrayActionKind::StopSubtree,
                TrayActionKind::More,
            ]
        );
        assert_eq!(lead[1].label, "Stop subtree");
        assert!(lead[1].danger);

        let watcher = tray_actions("watcher", AgentState::Waiting, false);
        assert_eq!(
            watcher.iter().map(|a| a.kind).collect::<Vec<_>>(),
            vec![
                TrayActionKind::Open,
                TrayActionKind::Pause,
                TrayActionKind::More,
            ]
        );
        assert_eq!(watcher[1].label, "Pause");
        assert_eq!(watcher[1].icon, Some("pause"));
        assert!(!watcher[1].danger);

        let paused_watcher = tray_actions("watcher", AgentState::Stopped, false);
        assert_eq!(
            paused_watcher.iter().map(|a| a.kind).collect::<Vec<_>>(),
            vec![
                TrayActionKind::Open,
                TrayActionKind::Resume,
                TrayActionKind::More,
            ]
        );
        assert_eq!(paused_watcher[1].label, "Resume");
        assert_eq!(paused_watcher[1].icon, Some("play"));
        assert!(!paused_watcher[1].danger);

        let queued_watcher = v1::Agent {
            role_key: "watcher".to_owned(),
            state: Some(v1::AgentState::Queued as i32),
            ..Default::default()
        };
        let queued_actions = tray_actions_for_agent(&queued_watcher);
        assert_eq!(queued_actions[1].kind, TrayActionKind::Resume);
        assert_eq!(queued_actions[1].label, "Resume");
        assert_eq!(queued_actions[1].icon, Some("play"));
        assert!(!queued_actions[1].danger);

        let active_watcher = v1::Agent {
            role_key: "watcher".to_owned(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        };
        let active_actions = tray_actions_for_agent(&active_watcher);
        assert_eq!(active_actions[1].kind, TrayActionKind::Pause);
        assert_eq!(active_actions[1].label, "Pause");
        assert_eq!(active_actions[1].icon, Some("pause"));

        let parent_worker = v1::Agent {
            role_key: "worker".to_owned(),
            child_count: 2,
            ..Default::default()
        };
        let parent_actions =
            tray_actions_for_stop_kind(operational_stop_kind(Some(&parent_worker)));
        assert_eq!(parent_actions[1].kind, TrayActionKind::StopSubtree);
    }

    #[test]
    fn tray_height_is_30px_and_more_anchor_aligns_below_ellipsis() {
        assert_eq!(TRAY_H, 30.0);
        let layout = compute_layout_with_split(
            1440.0,
            900.0,
            false,
            false,
            crate::layout::PORTRAIT_TOP_FRACTION,
        );
        let card = Rect::new(367.0, 345.0, 156.0, 100.0);
        let geom = tray_geometry(card, layout.panel_body.h, 1.0).expect("tray fits below");
        assert!(!geom.flipped_above);
        assert_eq!(geom.rect, Rect::new(367.0, 445.0, 156.0, 30.0));
        let anchor = more_button_menu_anchor(&layout, geom);
        assert_eq!(
            anchor,
            MenuAnchor::new(
                (layout.panel_body.x + 523.0 - 1.0 - 4.0 - MORE_BUTTON_W).round(),
                (layout.panel_body.y + 475.0 + 4.0).round(),
            )
        );

        let low_card = Rect::new(367.0, layout.panel_body.h - 110.0, 156.0, 100.0);
        let flipped = tray_geometry(low_card, layout.panel_body.h, 1.0).expect("tray flips above");
        assert!(flipped.flipped_above);
        let flipped_anchor = more_button_menu_anchor(&layout, flipped);
        assert_eq!(
            flipped_anchor.y,
            (layout.panel_body.y + flipped.rect.y - 4.0).round()
        );
    }

    #[test]
    fn portrait_autofit_tracks_resized_panel_while_custom_camera_persists() {
        let world = Rect::new(0.0, 0.0, 1288.0, 452.0);
        let tall = compute_layout_with_split(1080.0, 1920.0, false, false, 0.55);
        let short = compute_layout_with_split(1080.0, 1920.0, false, false, 0.30);
        let mut view = TreeViewState::default();
        let cam_tall = effective_camera(&view, &tall, world);
        let cam_short = effective_camera(&view, &short, world);
        assert_ne!(cam_tall, cam_short);

        let mut custom = cam_tall;
        custom.zoom_at((300.0, 200.0), custom.zoom * 1.25);
        write_camera(&mut view, &tall, custom);
        assert!(view.camera_custom);
        let after_return = effective_camera(&view, &tall, world);
        assert!((after_return.zoom - custom.zoom).abs() < 1e-4);
        assert!((after_return.pan.0 - custom.pan.0).abs() < 1e-3);
        assert!((after_return.pan.1 - custom.pan.1).abs() < 1e-3);
    }

    #[gpui::test]
    fn other_window_context_menu_never_freezes_hover_or_blocks_tree_keys(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::ENV_LOCAL;
        use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
        use gpui::{AppContext as _, VisualContext as _, size};

        use crate::RootView;
        use crate::session::{WindowKey, bootstrap_store};
        use crate::views::popout::PopoutView;
        use crate::views::shortcuts::register_keybindings;

        let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            DesktopSession::new(rt, store, shadow, "shadow", mission_id.clone(), false, cx)
        });

        let (_root, main_vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut main_vcx = main_vcx.clone();
        main_vcx.simulate_resize(size(px(1440.0), px(900.0)));
        main_vcx.run_until_parked();
        let main_win_id = main_vcx.window_handle().window_id();

        let (_popout, popout_vcx) = cx.add_window_view(|window, cx| {
            PopoutView::new(session.clone(), WindowKey::tree(mission_id), window, cx)
        });
        let mut popout_vcx = popout_vcx.clone();
        popout_vcx.simulate_resize(size(px(1100.0), px(820.0)));
        popout_vcx.run_until_parked();
        let popout_win_id = popout_vcx.window_handle().window_id();

        // Context menu opened in pop-out must not freeze hover keepalive in the main window.
        session.update(&mut popout_vcx, |s, cx| {
            s.open_context_menu_in_window(
                AGENT_MAP_VIEW.to_owned(),
                (260.0, 220.0),
                Some(popout_win_id),
                cx,
            );
        });
        let session_notify_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notify_counter = Arc::clone(&session_notify_count);
        let _observe_session = main_vcx.update(|_, cx| {
            cx.observe(&session, move |_, _| {
                notify_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        });
        main_vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_surface_hover(
                    s,
                    &TreeInteractionTarget::MainWindow,
                    AGENT_MAP_VIEW,
                    true,
                    true,
                    window,
                    cx,
                );
            });
        });
        // Hover enter delay (120ms) keeps tray closed until the timer elapses.
        main_vcx.update(|_, cx| {
            let slot = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot(main_win_id)
                .expect("main window hover slot");
            assert_eq!(slot.hover.active_agent(), None);
            assert_eq!(
                slot.hover.pending_enter_agent.as_deref(),
                Some(AGENT_MAP_VIEW)
            );
        });
        main_vcx
            .executor()
            .advance_clock(Duration::from_millis(hover::ENTER_DELAY_MS + 10));
        main_vcx.run_until_parked();
        main_vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                handle_surface_hover(
                    s,
                    &TreeInteractionTarget::MainWindow,
                    AGENT_MAP_VIEW,
                    true,
                    false,
                    window,
                    cx,
                );
            });
        });
        main_vcx.update(|_, cx| {
            let slot = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot(main_win_id)
                .expect("main window hover slot");
            assert_eq!(slot.hover.active_agent(), Some(AGENT_MAP_VIEW));
            assert!(
                slot.hover.pending_close_gen.is_some(),
                "pop-out context menu must not suppress main window hover close grace"
            );
        });
        // Zero cross-window invalidation: hovering never notifies DesktopSession.
        assert_eq!(
            session_notify_count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "hovering a tree card must not invalidate DesktopSession or sibling windows"
        );

        // Main-window tree selection change must not clobber the pop-out's open context menu.
        main_vcx.update(|_, cx| {
            session.update(cx, |s, cx| {
                TreeInteractionTarget::MainWindow.update(s, cx, |v| {
                    v.selected_agent_id = Some(AGENT_PR_WATCH.to_owned());
                });
            });
        });
        session.read_with(&main_vcx, |s, _| {
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
            assert_eq!(
                s.context_menu.as_ref().and_then(|m| m.window_id),
                Some(popout_win_id),
                "main window selection update must not close pop-out context menu"
            );
        });
    }

    #[test]
    fn fit_camera_bounds_canonical_metrics_and_batch_copy() {
        let layout_laptop = compute_layout_with_split(
            1440.0,
            900.0,
            false,
            false,
            crate::layout::PORTRAIT_TOP_FRACTION,
        );
        let layout_wide = compute_layout_with_split(
            2560.0,
            1440.0,
            false,
            false,
            crate::layout::PORTRAIT_TOP_FRACTION,
        );
        assert_eq!(metrics_for_layout(&layout_laptop), TreeMetrics::DEFAULT);
        assert_eq!(metrics_for_layout(&layout_wide), TreeMetrics::WIDE);

        let small_fit = fit_camera(Rect::new(0.0, 0.0, 300.0, 150.0), 1200.0, 800.0, 24.0);
        assert_eq!(small_fit.zoom, CAMERA_ZOOM_MAX);
        let huge_fit = fit_camera(Rect::new(0.0, 0.0, 50_000.0, 30_000.0), 800.0, 600.0, 24.0);
        assert_eq!(huge_fit.zoom, CAMERA_ZOOM_MIN);
    }

    #[test]
    fn per_deck_toggle_expands_and_refolds_without_affecting_sibling_decks() {
        let mut agents = BTreeMap::new();
        let mut add = |id: &str, parent: Option<&str>, state: v1::AgentState| {
            agents.insert(
                id.to_owned(),
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agent".to_owned(),
                        id: id.to_owned(),
                        revision: 1,
                        environment_id: "env-local".to_owned(),
                    }),
                    parent_id: parent.map(str::to_owned),
                    thread_id: format!("thread-{id}"),
                    title: id.to_owned(),
                    role_key: "worker".to_owned(),
                    state: Some(state as i32),
                    ..Default::default()
                },
            );
        };
        add(AGENT_COORDINATOR, None, v1::AgentState::Waiting);
        add(
            AGENT_LOCATION_STREAM,
            Some(AGENT_COORDINATOR),
            v1::AgentState::NeedsYou,
        );
        add(
            AGENT_CLIENT,
            Some(AGENT_COORDINATOR),
            v1::AgentState::Waiting,
        );
        add(
            AGENT_PR_WATCH,
            Some(AGENT_COORDINATOR),
            v1::AgentState::Waiting,
        );
        add(
            AGENT_EVENTS,
            Some(AGENT_LOCATION_STREAM),
            v1::AgentState::Running,
        );
        add(AGENT_MAP_VIEW, Some(AGENT_CLIENT), v1::AgentState::Running);
        add(
            AGENT_REPLAY_TESTS,
            Some(AGENT_EVENTS),
            v1::AgentState::Queued,
        );
        add(
            AGENT_ROUTE_REPLAY,
            Some(AGENT_MAP_VIEW),
            v1::AgentState::Done,
        );
        for i in 1..=5 {
            add(
                &format!("agent-w{i:03}"),
                Some(AGENT_EVENTS),
                v1::AgentState::Done,
            );
        }
        for i in 6..=10 {
            add(
                &format!("agent-w{i:03}"),
                Some(AGENT_MAP_VIEW),
                v1::AgentState::Done,
            );
        }

        let empty = HashSet::new();
        let folded = build_topology_with_decks(
            &agents,
            AGENT_COORDINATOR,
            None,
            &empty,
            false,
            None,
            LayoutMode::Laptop,
        );
        assert_eq!(folded.nodes.len(), 8);
        assert_eq!(folded.folded_deck_counts.get(AGENT_EVENTS), Some(&5));
        assert_eq!(folded.folded_deck_counts.get(AGENT_MAP_VIEW), Some(&5));
        assert!(folded.expanded_deck_ids.is_empty());

        let mut expanded_set = HashSet::new();
        expanded_set.insert(AGENT_EVENTS.to_owned());
        let unfolded = build_topology_with_decks(
            &agents,
            AGENT_COORDINATOR,
            None,
            &expanded_set,
            false,
            None,
            LayoutMode::Laptop,
        );
        assert_eq!(unfolded.nodes.len(), 13);
        assert_eq!(unfolded.folded_deck_counts.get(AGENT_EVENTS), None);
        assert_eq!(unfolded.folded_deck_counts.get(AGENT_MAP_VIEW), Some(&5));
        assert!(unfolded.expanded_deck_ids.contains(AGENT_EVENTS));

        let refolded = build_topology_with_decks(
            &agents,
            AGENT_COORDINATOR,
            None,
            &empty,
            false,
            None,
            LayoutMode::Laptop,
        );
        assert_eq!(refolded.nodes.len(), 8);
        assert_eq!(refolded.folded_deck_counts.get(AGENT_EVENTS), Some(&5));
    }

    #[gpui::test]
    fn figma_input_physics_and_reveal_tween_behave_smoothly(cx: &mut gpui::TestAppContext) {
        use akort_client::shadow::atlas::ENV_LOCAL;
        use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
        use gpui::{
            AppContext as _, Keystroke, Modifiers, PinchEvent, ScrollDelta, ScrollEvent,
            VisualContext as _, size,
        };

        use crate::RootView;
        use crate::session::bootstrap_store;
        use crate::views::shortcuts::register_keybindings;

        let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session =
            cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));
        let (_root, main_vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut main_vcx = main_vcx.clone();
        main_vcx.simulate_resize(size(px(1440.0), px(900.0)));
        main_vcx.run_until_parked();
        let main_win_id = main_vcx.window_handle().window_id();

        // Wave status copy uses Batch / Waiting on copy with zero Barrier jargon.
        session.read_with(&main_vcx, |s, _| {
            let label = wave_status_label(s, AGENT_COORDINATOR);
            assert!(
                label.contains("Batch 3") && label.contains("Waiting on 4/6 leads"),
                "unexpected wave status copy: {label}"
            );
            assert!(!label.contains("Barrier") && !label.contains("Wave"));

            let coord_agent = s.agent(AGENT_COORDINATOR).expect("coordinator agent");
            let coord_compact = agent_display(AGENT_COORDINATOR, coord_agent, s, true);
            assert_eq!(coord_compact.summary, "4/6 leads");
            assert!((coord_compact.progress.expect("wave progress") - 4.0 / 6.0).abs() < 1e-6);

            // The watcher has no usage, team or transcript rows, so nothing may be claimed for it.
            let pr_watch_agent = s.agent(AGENT_PR_WATCH).expect("pr watch agent");
            let pr_watch = agent_display(AGENT_PR_WATCH, pr_watch_agent, s, false);
            assert_eq!(pr_watch.summary, "Watcher");
            assert_eq!((pr_watch.tokens, pr_watch.progress), (None, None));
        });

        let stage_pt = point(px(900.0), px(300.0));
        // Plain two-finger scroll pans without changing zoom.
        main_vcx.simulate_event(ScrollEvent {
            position: stage_pt,
            delta: ScrollDelta::Pixels(point(px(40.0), px(-30.0))),
            modifiers: Modifiers::none(),
            ..Default::default()
        });
        main_vcx.run_until_parked();
        let (zoom_after_pan, pan_after_pan) =
            session.read_with(&main_vcx, |s, _| (s.tree_zoom, s.tree_pan));
        assert!(session.read_with(&main_vcx, |s, _| s.tree_camera_custom));

        // Ctrl+scroll zooms around cursor within 0.15..=1.5.
        main_vcx.simulate_event(ScrollEvent {
            position: stage_pt,
            delta: ScrollDelta::Pixels(point(px(0.0), px(120.0))),
            modifiers: Modifiers::control(),
            ..Default::default()
        });
        main_vcx.run_until_parked();
        let zoom_after_ctrl = session.read_with(&main_vcx, |s, _| s.tree_zoom);
        assert!(
            zoom_after_ctrl > zoom_after_pan && zoom_after_ctrl <= CAMERA_ZOOM_MAX,
            "Ctrl+scroll should zoom in: {zoom_after_pan} -> {zoom_after_ctrl}"
        );

        // Trackpad pinch zooms around cursor within 0.15..=1.5.
        main_vcx.simulate_event(PinchEvent {
            position: stage_pt,
            delta: -0.25,
            ..Default::default()
        });
        main_vcx.run_until_parked();
        let zoom_after_pinch = session.read_with(&main_vcx, |s, _| s.tree_zoom);
        assert!(
            zoom_after_pinch < zoom_after_ctrl && zoom_after_pinch >= CAMERA_ZOOM_MIN,
            "pinch out should decrease zoom: {zoom_after_ctrl} -> {zoom_after_pinch}"
        );

        // Space+drag over an agent card pans instead of opening the card inline.
        let card_center = session.read_with(&main_vcx, |s, _| {
            let layout = compute_layout_with_split(
                1440.0,
                900.0,
                s.sidebar_collapsed,
                false,
                crate::layout::PORTRAIT_TOP_FRACTION,
            );
            let metrics = metrics_for_layout(&layout);
            let topo = build_topology_with_decks(
                &s.snapshot.agents,
                AGENT_COORDINATOR,
                None,
                &s.tree_expanded_decks,
                false,
                None,
                layout.mode,
            );
            let tl = layout_tree(&topo.nodes, metrics);
            let cam = effective_camera(&TreeViewState::from_session(s), &layout, tl.world);
            let card = tl.card(AGENT_MAP_VIEW).expect("map view card visible");
            let (sx, sy) = cam.world_to_screen((card.rect.x, card.rect.y));
            point(
                px(layout.panel_body.x + sx + card.rect.w * cam.zoom * 0.5),
                px(layout.panel_body.y + sy + card.rect.h * cam.zoom * 0.5),
            )
        });
        main_vcx.update(|window, cx| {
            let handle = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot_mut(main_win_id)
                .focus_handle
                .clone()
                .expect("canvas focus handle");
            handle.focus(window, cx);
        });
        main_vcx.run_until_parked();
        main_vcx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("space").expect("space keystroke"),
            is_held: false,
            prefer_character_input: false,
        });
        main_vcx.simulate_mouse_down(card_center, MouseButton::Left, Modifiers::none());
        main_vcx.simulate_mouse_move(
            point(card_center.x + px(60.0), card_center.y + px(30.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        main_vcx.simulate_mouse_up(
            point(card_center.x + px(60.0), card_center.y + px(30.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        main_vcx.simulate_event(KeyUpEvent {
            keystroke: Keystroke::parse("space").expect("space keystroke"),
        });
        main_vcx.run_until_parked();
        session.read_with(&main_vcx, |s, _| {
            assert!(
                s.inline_agent.is_none(),
                "Space+drag over agent card must pan, not open card inline"
            );
            assert_ne!(s.tree_pan, pan_after_pan);
        });

        // Middle-mouse drag over an agent card also pans without opening it inline.
        let pan_before_middle = session.read_with(&main_vcx, |s, _| s.tree_pan);
        main_vcx.simulate_mouse_down(card_center, MouseButton::Middle, Modifiers::none());
        main_vcx.simulate_mouse_move(
            point(card_center.x - px(45.0), card_center.y - px(20.0)),
            MouseButton::Middle,
            Modifiers::none(),
        );
        main_vcx.simulate_mouse_up(
            point(card_center.x - px(45.0), card_center.y - px(20.0)),
            MouseButton::Middle,
            Modifiers::none(),
        );
        main_vcx.run_until_parked();
        session.read_with(&main_vcx, |s, _| {
            assert!(
                s.inline_agent.is_none(),
                "Middle-mouse drag over agent card must pan, not open card inline"
            );
            assert_ne!(s.tree_pan, pan_before_middle);
        });

        // Holding Space then losing focus clears space_held cleanly.
        main_vcx.simulate_event(KeyDownEvent {
            keystroke: Keystroke::parse("space").expect("space keystroke"),
            is_held: false,
            prefer_character_input: false,
        });
        main_vcx.update(|window, cx| {
            assert!(
                cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(main_win_id)
                    .space_held
            );
            window.blur(cx);
        });
        main_vcx.run_until_parked();
        main_vcx.update(|_, cx| {
            assert!(
                !cx.default_global::<hover::TreeWindowRegistry>()
                    .slot_mut(main_win_id)
                    .space_held,
                "focus blur must clear space_held"
            );
        });

        // Reveal agent starts finite 180ms CameraTween under normal motion and snaps under reduce_motion.
        session.update(&mut main_vcx, |s, cx| {
            s.request_reveal_agent(AGENT_ROUTE_REPLAY.to_owned(), cx);
        });
        main_vcx.run_until_parked();
        main_vcx.update(|_, cx| {
            let slot = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot(main_win_id)
                .expect("main window slot");
            assert!(
                slot.camera_tween.is_some(),
                "request_reveal_agent should start a 180ms CameraTween"
            );
        });
        session.read_with(&main_vcx, |s, _| {
            assert_eq!(s.pending_reveal_agent, None);
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_ROUTE_REPLAY));
        });
        // Wait for the finite 180ms tween duration, then trigger a frame so it completes and commits.
        main_vcx.update(|window, cx| {
            let slot = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot_mut(main_win_id);
            if let Some(tween) = &mut slot.camera_tween {
                tween.started_at = Instant::now() - Duration::from_millis(250);
            }
            window.refresh();
        });
        main_vcx.run_until_parked();
        main_vcx.update(|_, cx| {
            let slot = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot(main_win_id)
                .expect("main window slot");
            assert!(
                slot.camera_tween.is_none(),
                "CameraTween must terminate cleanly once t >= 1.0"
            );
            assert!(
                slot.pending_camera_commit.is_none(),
                "completed CameraTween must commit final camera"
            );
        });

        main_vcx.update(|_, cx| cx.set_reduce_motion(true));
        session.update(&mut main_vcx, |s, cx| {
            s.request_reveal_agent(AGENT_PR_WATCH.to_owned(), cx);
        });
        main_vcx.run_until_parked();
        main_vcx.update(|_, cx| {
            let slot = cx
                .default_global::<hover::TreeWindowRegistry>()
                .slot(main_win_id)
                .expect("main window slot");
            assert!(
                slot.camera_tween.is_none(),
                "reduce_motion must snap reveal camera without starting a tween"
            );
        });
        session.read_with(&main_vcx, |s, _| {
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_PR_WATCH));
        });
    }
}
