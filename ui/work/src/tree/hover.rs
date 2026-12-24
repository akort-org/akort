use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui::{
    App, Entity, EntityId, FocusHandle, Global, MouseButton, Subscription, Window, WindowId,
};

use crate::tree::TreeInteractionTarget;
use akort_ui_kit::perf::{Camera, CameraTween};
use akort_ui_kit::repaint;
use akort_ui_session::session::{DesktopSession, PanelTab, WindowSlot};

pub const TRAY_HEIGHT_PX: f32 = 30.0;
pub const ENTER_DELAY_MS: u64 = 120;
pub const CLOSE_GRACE_MS: u64 = 180;
pub const OPEN_ANIM_MS: u64 = 140;

pub fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnterDelayToken {
    pub agent_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraceTimerToken {
    pub agent_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HoverTrayState {
    pub active_agent: Option<String>,
    pub pointer_in_card: bool,
    pub pointer_in_tray: bool,
    pub generation: u64,
    pub pending_close_gen: Option<u64>,
    pub pending_enter_agent: Option<String>,
    pub pending_enter_gen: Option<u64>,
    pub enter_generation: u64,
    pub anim_start: Option<Instant>,
    pub anim_from: f32,
    pub anim_target: f32,
    pub progress: f32,
    pub interacted: bool,
}

impl Default for HoverTrayState {
    fn default() -> Self {
        Self {
            active_agent: None,
            pointer_in_card: false,
            pointer_in_tray: false,
            generation: 0,
            pending_close_gen: None,
            pending_enter_agent: None,
            pending_enter_gen: None,
            enter_generation: 0,
            anim_start: None,
            anim_from: 0.0,
            anim_target: 0.0,
            progress: 0.0,
            interacted: false,
        }
    }
}

impl HoverTrayState {
    pub fn is_animating(&self) -> bool {
        self.anim_start.is_some()
    }

    pub fn active_agent(&self) -> Option<&str> {
        self.active_agent.as_deref()
    }

    pub fn progress_for(&self, agent_id: &str) -> f32 {
        if self.active_agent.as_deref() == Some(agent_id) {
            self.progress
        } else {
            0.0
        }
    }

    pub fn seed_open(&mut self, agent_id: &str) {
        self.active_agent = Some(agent_id.to_owned());
        self.pointer_in_card = false;
        self.pointer_in_tray = false;
        self.pending_close_gen = None;
        self.pending_enter_agent = None;
        self.pending_enter_gen = None;
        self.anim_start = None;
        self.anim_from = 1.0;
        self.anim_target = 1.0;
        self.progress = 1.0;
    }

    pub fn request_enter_card(&mut self, agent_id: &str, now: Instant) -> Option<EnterDelayToken> {
        self.interacted = true;
        if self.active_agent.as_deref() == Some(agent_id) {
            self.cancel_pending_enter();
            self.enter_card(agent_id, now);
            return None;
        }
        if self.pending_enter_agent.as_deref() == Some(agent_id) && self.pending_enter_gen.is_some()
        {
            return None;
        }
        self.enter_generation = self.enter_generation.wrapping_add(1);
        self.pending_enter_agent = Some(agent_id.to_owned());
        self.pending_enter_gen = Some(self.enter_generation);
        Some(EnterDelayToken {
            agent_id: agent_id.to_owned(),
            generation: self.enter_generation,
        })
    }

    pub fn fire_enter_delay(
        &mut self,
        expected_agent: &str,
        expected_gen: u64,
        context_menu_open: bool,
        now: Instant,
    ) -> bool {
        if self.pending_enter_agent.as_deref() != Some(expected_agent)
            || self.pending_enter_gen != Some(expected_gen)
            || self.enter_generation != expected_gen
        {
            return false;
        }
        self.pending_enter_agent = None;
        self.pending_enter_gen = None;
        if context_menu_open {
            return false;
        }
        self.enter_card(expected_agent, now);
        true
    }

    pub fn cancel_pending_enter(&mut self) -> bool {
        if self.pending_enter_agent.is_none() && self.pending_enter_gen.is_none() {
            return false;
        }
        self.enter_generation = self.enter_generation.wrapping_add(1);
        self.pending_enter_agent = None;
        self.pending_enter_gen = None;
        true
    }

    pub fn cancel_for_context_menu(&mut self) {
        self.clear_for_interaction();
    }

    pub fn snap_animation_if_reduced(&mut self, reduce_motion: bool) {
        if reduce_motion && self.anim_start.is_some() {
            self.progress = self.anim_target;
            self.anim_from = self.anim_target;
            self.anim_start = None;
            if self.progress == 0.0 && self.anim_target == 0.0 {
                self.active_agent = None;
            }
        }
    }

    pub fn enter_card(&mut self, agent_id: &str, now: Instant) {
        self.enter_surface(agent_id, true, now);
    }

    pub fn enter_tray(&mut self, agent_id: &str, now: Instant) {
        self.enter_surface(agent_id, false, now);
    }

    fn enter_surface(&mut self, agent_id: &str, is_card: bool, now: Instant) {
        self.interacted = true;
        self.cancel_pending_enter();
        if self.active_agent.as_deref() != Some(agent_id) {
            self.generation = self.generation.wrapping_add(1);
            self.active_agent = Some(agent_id.to_owned());
            self.pointer_in_card = is_card;
            self.pointer_in_tray = !is_card;
            self.pending_close_gen = None;
            self.progress = 0.0;
            self.anim_from = 0.0;
            self.anim_target = 1.0;
            self.anim_start = Some(now);
            return;
        }
        if is_card {
            self.pointer_in_card = true;
        } else {
            self.pointer_in_tray = true;
        }
        if self.pending_close_gen.take().is_some() {
            // Bump generation so any already-spawned close-grace task from before re-entry is rejected.
            self.generation = self.generation.wrapping_add(1);
        }
        self.start_animation(1.0, now);
    }

    pub fn leave_card(
        &mut self,
        agent_id: &str,
        context_menu_open: bool,
        now: Instant,
    ) -> Option<GraceTimerToken> {
        self.leave_surface(agent_id, true, context_menu_open, now)
    }

    pub fn leave_tray(
        &mut self,
        agent_id: &str,
        context_menu_open: bool,
        now: Instant,
    ) -> Option<GraceTimerToken> {
        self.leave_surface(agent_id, false, context_menu_open, now)
    }

    fn leave_surface(
        &mut self,
        agent_id: &str,
        is_card: bool,
        context_menu_open: bool,
        _now: Instant,
    ) -> Option<GraceTimerToken> {
        self.interacted = true;
        if is_card && self.pending_enter_agent.as_deref() == Some(agent_id) {
            self.cancel_pending_enter();
        }
        if self.active_agent.as_deref() != Some(agent_id) {
            return None;
        }
        if is_card {
            self.pointer_in_card = false;
        } else {
            self.pointer_in_tray = false;
        }
        if self.pointer_in_card || self.pointer_in_tray || context_menu_open {
            return None;
        }
        if self.pending_close_gen == Some(self.generation) {
            return None;
        }
        self.pending_close_gen = Some(self.generation);
        Some(GraceTimerToken {
            agent_id: agent_id.to_owned(),
            generation: self.generation,
        })
    }

    pub fn fire_grace_timer(
        &mut self,
        expected_agent: &str,
        expected_gen: u64,
        context_menu_open: bool,
        now: Instant,
    ) -> bool {
        if self.active_agent.as_deref() != Some(expected_agent)
            || self.generation != expected_gen
            || self.pending_close_gen != Some(expected_gen)
            || self.pointer_in_card
            || self.pointer_in_tray
            || context_menu_open
        {
            return false;
        }
        self.pending_close_gen = None;
        self.start_animation(0.0, now);
        if !self.is_animating() && self.progress == 0.0 {
            self.active_agent = None;
        }
        true
    }

    pub fn start_close(&mut self, now: Instant) -> bool {
        if self.active_agent.is_none() || self.pointer_in_card || self.pointer_in_tray {
            return false;
        }
        self.pending_close_gen = None;
        self.start_animation(0.0, now);
        if !self.is_animating() && self.progress == 0.0 {
            self.active_agent = None;
        }
        true
    }

    pub fn advance_animation(&mut self, now: Instant) -> bool {
        let Some(start) = self.anim_start else {
            return false;
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= Duration::from_millis(OPEN_ANIM_MS) {
            self.progress = self.anim_target;
            self.anim_from = self.anim_target;
            self.anim_start = None;
            if self.progress == 0.0 && self.anim_target == 0.0 {
                self.active_agent = None;
            }
        } else {
            let t = elapsed.as_secs_f32() / (OPEN_ANIM_MS as f32 / 1000.0);
            let eased = ease_out_cubic(t);
            self.progress =
                (self.anim_from + (self.anim_target - self.anim_from) * eased).clamp(0.0, 1.0);
        }
        true
    }

    pub fn clear_for_interaction(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel_pending_enter();
        self.active_agent = None;
        self.pointer_in_card = false;
        self.pointer_in_tray = false;
        self.pending_close_gen = None;
        self.anim_start = None;
        self.anim_from = 0.0;
        self.anim_target = 0.0;
        self.progress = 0.0;
        self.interacted = true;
    }

    pub fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel_pending_enter();
        self.active_agent = None;
        self.pointer_in_card = false;
        self.pointer_in_tray = false;
        self.pending_close_gen = None;
        self.anim_start = None;
        self.anim_from = 0.0;
        self.anim_target = 0.0;
        self.progress = 0.0;
        self.interacted = false;
    }

    fn start_animation(&mut self, target: f32, now: Instant) {
        if let Some(start) = self.anim_start {
            let elapsed_ms = now.saturating_duration_since(start).as_secs_f32() * 1000.0;
            let raw_t = (elapsed_ms / OPEN_ANIM_MS as f32).clamp(0.0, 1.0);
            let eased = ease_out_cubic(raw_t);
            self.progress =
                (self.anim_from + (self.anim_target - self.anim_from) * eased).clamp(0.0, 1.0);
        }
        if (self.progress - target).abs() < 1e-4 {
            self.progress = target;
            self.anim_from = target;
            self.anim_target = target;
            self.anim_start = None;
        } else {
            self.anim_from = self.progress;
            self.anim_target = target;
            self.anim_start = Some(now);
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HoverTracker {
    pub card: Option<String>,
    pub tray: Option<String>,
}

impl HoverTracker {
    pub fn on_card_hover(
        &mut self,
        agent_id: &str,
        hovered: bool,
        pointer_in_attached_tray: bool,
    ) -> Option<String> {
        if hovered {
            self.card = Some(agent_id.to_owned());
            if self.tray.as_deref() != Some(agent_id) {
                self.tray = None;
            }
        } else {
            if self.card.as_deref() == Some(agent_id) {
                self.card = None;
            }
            if pointer_in_attached_tray {
                self.tray = Some(agent_id.to_owned());
            }
        }
        self.active()
    }

    pub fn on_tray_hover(
        &mut self,
        agent_id: &str,
        hovered: bool,
        pointer_in_attached_card: bool,
    ) -> Option<String> {
        if hovered {
            self.tray = Some(agent_id.to_owned());
            if self.card.as_deref() != Some(agent_id) {
                self.card = None;
            }
        } else {
            if self.tray.as_deref() == Some(agent_id) {
                self.tray = None;
            }
            if pointer_in_attached_card {
                self.card = Some(agent_id.to_owned());
            }
        }
        self.active()
    }

    pub fn clear(&mut self) {
        self.card = None;
        self.tray = None;
    }

    pub fn active(&self) -> Option<String> {
        self.card.clone().or_else(|| self.tray.clone())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub enum DragState {
    #[default]
    None,
    Canvas {
        button: MouseButton,
        start_mouse: (f32, f32),
        start_camera: Camera,
    },
    Minimap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeSurfaceId {
    MainWindow,
    Popout(EntityId),
}

impl TreeSurfaceId {
    pub fn from_target(target: &TreeInteractionTarget) -> Self {
        match target {
            TreeInteractionTarget::MainWindow => Self::MainWindow,
            TreeInteractionTarget::Popout(local) => Self::Popout(local.entity_id()),
        }
    }
}

#[derive(Default)]
pub struct WindowTreeSlot {
    pub hover: HoverTrayState,
    pub drag: DragState,
    pub frame_scheduled_gen: Option<u64>,
    pub last_mission_id: String,
    pub last_mission_switch_seq: u64,
    pub seeded_menu_agent: Option<String>,
    pub menu_was_open_for_active: bool,
    pub focus_handle: Option<FocusHandle>,
    pub space_held: bool,
    /// The user picked Canvas in this window, so a narrow panel keeps it.
    pub canvas_chosen: bool,
    pub camera_tween: Option<CameraTween>,
    pub pending_camera_commit: Option<(Camera, bool)>,
    pub window_observers: Vec<Subscription>,
}

impl WindowTreeSlot {
    pub fn reset_for_context_change(&mut self) {
        self.hover.reset();
        self.drag = DragState::None;
        self.frame_scheduled_gen = None;
        self.seeded_menu_agent = None;
        self.menu_was_open_for_active = false;
        self.space_held = false;
        self.camera_tween = None;
        self.pending_camera_commit = None;
    }

    pub fn reset_hover_only(&mut self) {
        self.hover.reset();
        self.drag = DragState::None;
        self.frame_scheduled_gen = None;
        self.menu_was_open_for_active = false;
        self.space_held = false;
    }

    pub fn clear_for_blur(&mut self) -> bool {
        let changed = self.space_held || !matches!(self.drag, DragState::None);
        self.space_held = false;
        self.drag = DragState::None;
        changed
    }
}

#[derive(Default)]
pub struct TreeWindowRegistry {
    windows: HashMap<WindowId, WindowTreeSlot>,
    surface_to_window: HashMap<TreeSurfaceId, WindowId>,
    window_closed_registered: bool,
    observed_sessions: HashSet<EntityId>,
}

impl Global for TreeWindowRegistry {}

impl TreeWindowRegistry {
    pub fn slot(&self, window_id: WindowId) -> Option<&WindowTreeSlot> {
        self.windows.get(&window_id)
    }

    pub fn slot_mut(&mut self, window_id: WindowId) -> &mut WindowTreeSlot {
        self.windows.entry(window_id).or_default()
    }

    pub fn bind_surface(&mut self, surface: TreeSurfaceId, actual_id: WindowId) {
        if let Some(prev_id) = self.surface_to_window.insert(surface, actual_id)
            && prev_id != actual_id
            && let Some(prev_slot) = self.windows.remove(&prev_id)
        {
            let keep_existing = self.windows.get(&actual_id).is_some_and(|existing| {
                existing.hover.interacted
                    || existing.hover.active_agent.is_some()
                    || existing.focus_handle.is_some()
                    || existing.camera_tween.is_some()
            });
            if !keep_existing {
                self.windows.insert(actual_id, prev_slot);
            }
        }
    }

    pub fn remove_window(&mut self, window_id: WindowId) {
        self.windows.remove(&window_id);
        self.surface_to_window.retain(|_, id| *id != window_id);
    }

    pub fn resolve_window_id(
        &mut self,
        surface: TreeSurfaceId,
        session: &DesktopSession,
        open_windows: &[WindowId],
    ) -> WindowId {
        if let Some(&bound) = self.surface_to_window.get(&surface)
            && (open_windows.is_empty() || open_windows.contains(&bound))
        {
            return bound;
        }
        match surface {
            TreeSurfaceId::MainWindow => {
                let popout_ids: HashSet<WindowId> = session
                    .window_registry
                    .values()
                    .filter_map(|slot| match slot {
                        WindowSlot::Open(handle) => Some(handle.window_id()),
                        WindowSlot::Opening => None,
                    })
                    .collect();
                if let Some(&main_id) = open_windows.iter().find(|id| !popout_ids.contains(id)) {
                    self.bind_surface(surface, main_id);
                    return main_id;
                }
                let fallback = WindowId::from(0);
                self.surface_to_window.insert(surface, fallback);
                fallback
            }
            TreeSurfaceId::Popout(entity_id) => {
                let fallback = WindowId::from(entity_id.as_u64() ^ (1u64 << 63));
                self.surface_to_window.insert(surface, fallback);
                fallback
            }
        }
    }
}

pub fn is_main_tree_visible(session: &DesktopSession) -> bool {
    session.active_tab == PanelTab::Tree
        && session.inline_agent.is_none()
        && !session.full_page_open()
        && !session.tree_outline_mode
}

pub fn ensure_observers_installed(session_entity: &Entity<DesktopSession>, cx: &mut App) {
    let session_id = session_entity.entity_id();
    let (need_window_closed, need_session_observer) = {
        let registry = cx.default_global::<TreeWindowRegistry>();
        let need_closed = !registry.window_closed_registered;
        let need_session = !registry.observed_sessions.contains(&session_id);
        if need_closed {
            registry.window_closed_registered = true;
        }
        if need_session {
            registry.observed_sessions.insert(session_id);
        }
        (need_closed, need_session)
    };

    if need_window_closed {
        cx.on_window_closed(|cx, window_id| {
            if cx.has_global::<TreeWindowRegistry>() {
                cx.global_mut::<TreeWindowRegistry>()
                    .remove_window(window_id);
            }
        })
        .detach();
    }

    if need_session_observer {
        cx.observe(session_entity, |entity, cx| {
            let (visible, mission_id, switch_seq) = {
                let s = entity.read(cx);
                (
                    is_main_tree_visible(s),
                    s.active_mission_id.clone(),
                    s.mission_switch_seq,
                )
            };
            if !cx.has_global::<TreeWindowRegistry>() {
                return;
            }
            let registry = cx.global_mut::<TreeWindowRegistry>();
            let Some(&main_id) = registry.surface_to_window.get(&TreeSurfaceId::MainWindow) else {
                return;
            };
            let Some(slot) = registry.windows.get_mut(&main_id) else {
                return;
            };
            let mission_changed =
                slot.last_mission_id != mission_id || slot.last_mission_switch_seq != switch_seq;
            if mission_changed {
                slot.reset_for_context_change();
                slot.last_mission_id = mission_id;
                slot.last_mission_switch_seq = switch_seq;
            } else if !visible && (slot.hover.active_agent.is_some() || slot.hover.is_animating()) {
                slot.reset_hover_only();
            }
        })
        .detach();
    }
}

pub fn schedule_frame_if_animating(
    session: Entity<DesktopSession>,
    target: TreeInteractionTarget,
    window: &mut Window,
    window_id: WindowId,
    cx: &mut App,
) {
    let reduce_motion = cx.reduce_motion();
    let expected_gen = {
        let registry = cx.default_global::<TreeWindowRegistry>();
        let slot = registry.slot_mut(window_id);
        if !slot.hover.is_animating() {
            slot.frame_scheduled_gen = None;
            return;
        }
        if reduce_motion {
            slot.hover.snap_animation_if_reduced(true);
            slot.frame_scheduled_gen = None;
            // The board calls this while it is drawn, when a repaint would be lost.
            window.defer(cx, repaint::panel);
            return;
        }
        let generation = slot.hover.generation;
        if slot.frame_scheduled_gen == Some(generation) {
            return;
        }
        slot.frame_scheduled_gen = Some(generation);
        generation
    };

    window.on_next_frame(move |window, cx| {
        let is_visible = match &target {
            TreeInteractionTarget::MainWindow => is_main_tree_visible(session.read(cx)),
            TreeInteractionTarget::Popout(local) => !local.read(cx).tree.outline_mode,
        };
        let reduce_motion = cx.reduce_motion();
        let (stepped, still_animating) = {
            let registry = cx.default_global::<TreeWindowRegistry>();
            let slot = registry.slot_mut(window_id);
            if slot.frame_scheduled_gen == Some(expected_gen) {
                slot.frame_scheduled_gen = None;
            }
            if !is_visible {
                slot.reset_hover_only();
                (false, false)
            } else if slot.hover.generation != expected_gen || !slot.hover.is_animating() {
                (false, false)
            } else if reduce_motion {
                slot.hover.snap_animation_if_reduced(true);
                (true, false)
            } else {
                let stepped = slot.hover.advance_animation(Instant::now());
                (stepped, slot.hover.is_animating())
            }
        };
        // Repaint only the panel so hover glide never invalidates DesktopSession or sibling windows.
        if stepped {
            repaint::panel(window, cx);
        }
        if still_animating {
            schedule_frame_if_animating(session, target, window, window_id, cx);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn card_to_tray_travel_keeps_tray_open_across_seam_and_grace() {
        let t0 = Instant::now();
        let mut state = HoverTrayState::default();

        state.enter_card("agent-map-view", t0);
        assert_eq!(state.active_agent(), Some("agent-map-view"));
        assert!(state.pointer_in_card);
        assert!(!state.pointer_in_tray);
        assert!(state.is_animating());

        assert!(state.advance_animation(t0 + ms(OPEN_ANIM_MS)));
        assert_eq!(state.progress, 1.0);
        assert!(!state.is_animating());

        let token = state
            .leave_card("agent-map-view", false, t0 + ms(200))
            .expect("leaving card with empty tray schedules 180ms grace timer");
        assert_eq!(token.agent_id, "agent-map-view");
        assert_eq!(state.pending_close_gen, Some(token.generation));
        assert_eq!(state.progress, 1.0);
        assert!(!state.is_animating());

        // Pointer enters attached tray before the 180ms grace expires.
        state.enter_tray("agent-map-view", t0 + ms(230));
        assert!(state.pointer_in_tray);
        assert!(state.pending_close_gen.is_none());
        assert_eq!(state.progress, 1.0);
        assert!(!state.is_animating());

        // Stale close timer from card leave is rejected.
        assert!(!state.fire_grace_timer(
            &token.agent_id,
            token.generation,
            false,
            t0 + ms(200 + CLOSE_GRACE_MS),
        ));
        assert_eq!(state.active_agent(), Some("agent-map-view"));
        assert_eq!(state.progress, 1.0);

        // Traveling back from tray to card preserves open state too.
        let back_token = state
            .leave_tray("agent-map-view", false, t0 + ms(400))
            .expect("leaving tray schedules grace");
        state.enter_card("agent-map-view", t0 + ms(420));
        assert!(!state.fire_grace_timer(
            &back_token.agent_id,
            back_token.generation,
            false,
            t0 + ms(400 + CLOSE_GRACE_MS),
        ));
        assert_eq!(state.active_agent(), Some("agent-map-view"));
        assert_eq!(state.progress, 1.0);
    }

    #[test]
    fn stale_grace_timer_rejected_after_switching_to_another_card() {
        let t0 = Instant::now();
        let mut state = HoverTrayState::default();

        state.enter_card("agent-a", t0);
        assert!(state.advance_animation(t0 + ms(OPEN_ANIM_MS)));
        let token_a = state
            .leave_card("agent-a", false, t0 + ms(200))
            .expect("leaving A schedules grace");

        state.enter_card("agent-b", t0 + ms(240));
        assert_eq!(state.active_agent(), Some("agent-b"));
        assert_ne!(state.generation, token_a.generation);

        assert!(!state.fire_grace_timer(
            &token_a.agent_id,
            token_a.generation,
            false,
            t0 + ms(200 + CLOSE_GRACE_MS),
        ));
        assert_eq!(state.active_agent(), Some("agent-b"));
        assert_eq!(state.anim_target, 1.0);
        assert!(state.is_animating());

        assert!(state.advance_animation(t0 + ms(240 + OPEN_ANIM_MS)));
        assert_eq!(state.progress, 1.0);
        assert!(!state.is_animating());
    }

    #[test]
    fn ease_out_cubic_animation_terminates_cleanly_at_open_and_close() {
        let t0 = Instant::now();
        let mut state = HoverTrayState::default();

        state.enter_card("agent-events", t0);
        assert_eq!(state.progress, 0.0);
        assert!(state.is_animating());

        assert!(state.advance_animation(t0 + ms(OPEN_ANIM_MS / 2)));
        let expected_mid = ease_out_cubic(0.5);
        assert!((state.progress - expected_mid).abs() < 1e-4);
        assert!(state.is_animating());

        assert!(state.advance_animation(t0 + ms(OPEN_ANIM_MS)));
        assert_eq!(state.progress, 1.0);
        assert!(!state.is_animating());
        assert!(!state.advance_animation(t0 + ms(OPEN_ANIM_MS + 16)));

        let close_token = state
            .leave_card("agent-events", false, t0 + ms(300))
            .expect("leave schedules grace");
        let close_start = t0 + ms(300 + CLOSE_GRACE_MS);
        assert!(state.fire_grace_timer(
            &close_token.agent_id,
            close_token.generation,
            false,
            close_start,
        ));
        assert!(state.is_animating());
        assert_eq!(state.anim_target, 0.0);

        assert!(state.advance_animation(close_start + ms(OPEN_ANIM_MS / 2)));
        assert!((state.progress - (1.0 - expected_mid)).abs() < 1e-4);
        assert_eq!(state.active_agent(), Some("agent-events"));

        assert!(state.advance_animation(close_start + ms(OPEN_ANIM_MS)));
        assert_eq!(state.progress, 0.0);
        assert!(!state.is_animating());
        assert_eq!(state.active_agent(), None);
        assert!(!state.advance_animation(close_start + ms(OPEN_ANIM_MS + 16)));
    }

    #[test]
    fn reentering_mid_close_reverses_smoothly_and_context_menu_blocks_close() {
        let t0 = Instant::now();
        let mut state = HoverTrayState::default();

        state.enter_card("agent-map-view", t0);
        state.advance_animation(t0 + ms(OPEN_ANIM_MS));

        let token = state
            .leave_card("agent-map-view", false, t0 + ms(200))
            .expect("grace token");
        let close_start = t0 + ms(200 + CLOSE_GRACE_MS);
        assert!(state.fire_grace_timer(&token.agent_id, token.generation, false, close_start,));

        let mid_close = close_start + ms(OPEN_ANIM_MS / 2);
        state.enter_card("agent-map-view", mid_close);
        assert!(state.anim_from > 0.0 && state.anim_from < 0.2);
        assert_eq!(state.anim_target, 1.0);
        assert!(state.is_animating());
        assert!(state.advance_animation(mid_close + ms(OPEN_ANIM_MS)));
        assert_eq!(state.progress, 1.0);
        assert!(!state.is_animating());

        assert!(
            state
                .leave_card("agent-map-view", true, mid_close + ms(200))
                .is_none(),
            "open context menu must suppress close-grace scheduling"
        );
        assert_eq!(state.active_agent(), Some("agent-map-view"));
        assert_eq!(state.progress, 1.0);
    }

    #[test]
    fn seed_open_is_settled_and_reset_invalidates_pending_generation() {
        let t0 = Instant::now();
        let mut state = HoverTrayState::default();
        state.seed_open("agent-map-view");
        assert_eq!(state.active_agent(), Some("agent-map-view"));
        assert_eq!(state.progress, 1.0);
        assert!(!state.is_animating());
        assert!(!state.interacted);

        state.enter_card("agent-map-view", t0);
        let token = state
            .leave_card("agent-map-view", false, t0 + ms(50))
            .expect("grace token");
        state.reset();
        assert_eq!(state.active_agent(), None);
        assert_eq!(state.progress, 0.0);
        assert!(!state.is_animating());
        assert!(!state.interacted);
        assert!(!state.fire_grace_timer(
            &token.agent_id,
            token.generation,
            false,
            t0 + ms(50 + CLOSE_GRACE_MS),
        ));
    }

    #[test]
    fn per_window_registry_isolates_windows_and_migrates_surface_binding() {
        let mut reg = TreeWindowRegistry::default();
        let win_a = WindowId::from(10);
        let win_b = WindowId::from(20);
        let t0 = Instant::now();

        reg.slot_mut(win_a).hover.enter_card("agent-a", t0);
        reg.slot_mut(win_b).hover.enter_card("agent-b", t0);
        assert_eq!(reg.slot_mut(win_a).hover.active_agent(), Some("agent-a"));
        assert_eq!(reg.slot_mut(win_b).hover.active_agent(), Some("agent-b"));

        reg.remove_window(win_a);
        assert_eq!(reg.slot_mut(win_a).hover.active_agent(), None);
        assert_eq!(reg.slot_mut(win_b).hover.active_agent(), Some("agent-b"));

        let fallback = WindowId::from(0);
        reg.surface_to_window
            .insert(TreeSurfaceId::MainWindow, fallback);
        reg.slot_mut(fallback).hover.seed_open("agent-map-view");
        reg.bind_surface(TreeSurfaceId::MainWindow, win_a);
        assert_eq!(
            reg.slot_mut(win_a).hover.active_agent(),
            Some("agent-map-view")
        );
    }

    #[test]
    fn enter_delay_prevents_rapid_sweep_flash_and_cancels_on_context_menu() {
        let t0 = Instant::now();
        let mut state = HoverTrayState::default();

        // Rapid sweep across card A (< 120ms) never opens tray.
        let tok_a = state
            .request_enter_card("agent-a", t0)
            .expect("initial hover schedules 120ms enter delay");
        assert_eq!(state.active_agent(), None);
        assert_eq!(state.progress, 0.0);
        assert!(state.leave_card("agent-a", false, t0 + ms(40)).is_none());
        assert!(!state.fire_enter_delay(
            &tok_a.agent_id,
            tok_a.generation,
            false,
            t0 + ms(ENTER_DELAY_MS)
        ));
        assert_eq!(state.active_agent(), None);

        // Resting on card B for 120ms opens tray and starts 140ms glide.
        let tok_b = state
            .request_enter_card("agent-b", t0 + ms(50))
            .expect("enter delay for B");
        assert!(state.fire_enter_delay(
            &tok_b.agent_id,
            tok_b.generation,
            false,
            t0 + ms(50 + ENTER_DELAY_MS),
        ));
        assert_eq!(state.active_agent(), Some("agent-b"));
        assert!(state.is_animating());

        // Re-entering already-active card B bypasses the 120ms delay.
        assert!(state.request_enter_card("agent-b", t0 + ms(200)).is_none());
        assert_eq!(state.active_agent(), Some("agent-b"));

        // Opening a context menu cancels active hover and any pending enter in 0ms.
        let tok_c = state
            .request_enter_card("agent-c", t0 + ms(220))
            .expect("pending enter for C");
        state.cancel_for_context_menu();
        assert_eq!(state.active_agent(), None);
        assert_eq!(state.progress, 0.0);
        assert!(state.pending_enter_agent.is_none());
        assert!(!state.fire_enter_delay(
            &tok_c.agent_id,
            tok_c.generation,
            true,
            t0 + ms(220 + ENTER_DELAY_MS),
        ));
    }
}
