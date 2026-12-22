//! `RootView` lifecycle, focus arbitration, portrait splitter drag and render.

use gpui::{
    App, AppContext as _, Context, CursorStyle, Entity, FocusHandle, InteractiveElement,
    IntoElement, MouseButton, MouseMoveEvent, MouseUpEvent, ParentElement, Render, Styled, Window,
    div,
};

use crate::layout::{LayoutMode, mode_for, portrait_fraction_from_pointer_y};
use crate::session::DesktopSession;
use crate::theme;
use crate::views::coordinator::{CoordinatorUiState, coordinator_composer_focus_handle};
use crate::views::shortcuts::ROOT_KEY_CONTEXT;
use crate::views::{details, onboarding};

use super::{
    RootView, ShellRegion, ShellUiState, compose_with_state, layout_for,
    should_auto_enter_create_project,
};

impl RootView {
    pub fn new(
        session: Entity<DesktopSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let shell_ui = cx.new(|_| ShellUiState::default());
        let coordinator_ui = cx.new(|_| CoordinatorUiState::default());
        let observe_session = cx.observe(&session, |this, session, cx| {
            if !this.fresh_onboarding_evaluated && session.read(cx).projects_loaded {
                this.fresh_onboarding_evaluated = true;
                session.update(cx, |s, cx| {
                    if should_auto_enter_create_project(s) {
                        onboarding::open_create_project_flow(s, cx);
                    }
                });
            }
            cx.notify();
        });
        let observe_shell = cx.observe(&shell_ui, |_, _, cx| cx.notify());
        let observe_coordinator = cx.observe(&coordinator_ui, |_, _, cx| cx.notify());
        let observe_activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.cancel_splitter_drag(cx);
            }
        });
        let observe_focus_lost = cx.on_focus_lost(window, |this, window, cx| {
            if this.session.read(cx).command_palette_open {
                this.palette_focus.focus(window, cx);
            } else {
                this.focus.focus(window, cx);
            }
        });
        let main_window_id = window.window_handle().window_id();
        let fresh_onboarding_evaluated = session.update(cx, |s, cx| {
            s.main_window_id = Some(main_window_id);
            if std::mem::take(&mut s.capture_design_inspector) {
                details::open_design_inspector(s, None, cx);
            }
            if !s.projects_loaded {
                s.refresh_projects(cx);
                false
            } else {
                if should_auto_enter_create_project(s) {
                    onboarding::open_create_project_flow(s, cx);
                }
                true
            }
        });
        let (
            last_inline_target,
            last_active_tab,
            last_settings_open,
            last_full_page_open,
            last_mission_id,
        ) = {
            let s = session.read(cx);
            (
                s.inline_agent.clone(),
                s.active_tab,
                s.settings_open,
                s.full_page_open(),
                s.active_mission_id.clone(),
            )
        };
        let focus = cx.focus_handle();
        let palette_focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            session,
            shell_ui,
            coordinator_ui,
            focus,
            palette_focus,
            prior_focus: None,
            palette_was_open: false,
            last_inline_target,
            last_active_tab,
            last_settings_open,
            last_full_page_open,
            last_mission_id,
            splitter_dragging: false,
            splitter_grab_offset: 0.0,
            splitter_hovered: false,
            focused_region: ShellRegion::Panel,
            render_count: 0,
            fresh_onboarding_evaluated,
            _observe_session: observe_session,
            _observe_shell: observe_shell,
            _observe_coordinator: observe_coordinator,
            _observe_activation: observe_activation,
            _observe_focus_lost: observe_focus_lost,
        }
    }

    pub fn session(&self) -> &Entity<DesktopSession> {
        &self.session
    }

    pub fn root_focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub fn palette_focus_handle(&self) -> &FocusHandle {
        &self.palette_focus
    }

    pub fn focused_region(&self) -> ShellRegion {
        self.focused_region
    }

    pub fn render_count(&self) -> u64 {
        self.render_count
    }

    pub(super) fn save_prior_focus(&mut self, window: &Window, cx: &App) {
        let current = window.focused(cx);
        if current.as_ref() != Some(&self.palette_focus) {
            self.prior_focus = current;
        }
    }

    pub(super) fn start_splitter_drag(
        &mut self,
        pointer_y: f32,
        splitter_y: f32,
        cx: &mut Context<Self>,
    ) {
        self.splitter_dragging = true;
        self.splitter_grab_offset = pointer_y - splitter_y;
        cx.notify();
    }

    pub(super) fn set_splitter_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.splitter_hovered != hovered {
            self.splitter_hovered = hovered;
            cx.notify();
        }
    }

    fn cancel_splitter_drag(&mut self, cx: &mut Context<Self>) {
        if self.splitter_dragging {
            self.splitter_dragging = false;
            self.splitter_grab_offset = 0.0;
            cx.notify();
        }
    }

    fn handle_root_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.splitter_dragging {
            return;
        }
        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        if mode_for(width, height) != LayoutMode::Portrait
            || event.pressed_button != Some(MouseButton::Left)
        {
            self.cancel_splitter_drag(cx);
            return;
        }
        let grab_offset = self.splitter_grab_offset;
        let frac =
            portrait_fraction_from_pointer_y(f32::from(event.position.y), height, grab_offset);
        self.session.update(cx, |session, cx| {
            session.set_portrait_fraction(frac, cx);
        });
    }

    fn handle_root_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left {
            self.cancel_splitter_drag(cx);
        }
    }
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count = self.render_count.saturating_add(1);
        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        let portrait = mode_for(width, height) == LayoutMode::Portrait;
        if !portrait && (self.splitter_dragging || self.splitter_hovered) {
            self.splitter_dragging = false;
            self.splitter_hovered = false;
            self.splitter_grab_offset = 0.0;
        }

        let (palette_open, inline_target, active_tab, settings_open, full_page_open, mission_id) = {
            let s = self.session.read(cx);
            (
                s.command_palette_open,
                s.inline_agent.clone(),
                s.active_tab,
                s.settings_open,
                s.full_page_open(),
                s.active_mission_id.clone(),
            )
        };

        let inline_left =
            self.last_inline_target.is_some() && self.last_inline_target != inline_target;
        let tab_changed = self.last_active_tab != active_tab;
        let settings_changed = self.last_settings_open != settings_open;
        let full_page_changed = self.last_full_page_open != full_page_open;
        let same_mission = self.last_mission_id == mission_id;
        let surface_transitioned =
            inline_left || tab_changed || settings_changed || full_page_changed || !same_mission;

        self.last_inline_target = inline_target;
        self.last_active_tab = active_tab;
        self.last_settings_open = settings_open;
        self.last_full_page_open = full_page_open;
        self.last_mission_id = mission_id;

        let coordinator_focus = coordinator_composer_focus_handle(cx);
        let focused = window.focused(cx);
        let on_coordinator =
            !full_page_open && same_mission && focused.as_ref() == Some(&coordinator_focus);

        if palette_open && !self.palette_was_open {
            self.save_prior_focus(window, cx);
            self.palette_was_open = true;
            self.palette_focus.focus(window, cx);
        } else if !palette_open && self.palette_was_open {
            self.palette_was_open = false;
            if surface_transitioned {
                self.prior_focus = None;
                if !on_coordinator && focused.as_ref() != Some(&self.focus) {
                    self.focus.focus(window, cx);
                }
            } else if focused.is_none() || focused.as_ref() == Some(&self.palette_focus) {
                self.restore_prior_focus(window, cx);
            } else {
                self.prior_focus = None;
            }
        } else if palette_open {
            if surface_transitioned {
                self.prior_focus = None;
            }
            if focused.is_none() {
                self.palette_focus.focus(window, cx);
            }
        } else if (focused.is_none() || surface_transitioned)
            && focused.as_ref() != Some(&self.focus)
            && !on_coordinator
        {
            self.prior_focus = None;
            self.focus.focus(window, cx);
        }

        let shell_ui = self.shell_ui.clone();
        let coordinator_ui = self.coordinator_ui.clone();
        let palette_focus = self.palette_focus.clone();
        let weak_root = cx.weak_entity();
        let splitter_visual = (self.splitter_dragging, self.splitter_hovered);
        let window_id = window.window_handle().window_id();

        let body = self.session.update(cx, |session, cx| {
            let layout = layout_for(session, width, height);
            compose_with_state(
                session,
                &layout,
                Some(window_id),
                Some(&shell_ui),
                Some(&coordinator_ui),
                Some(&palette_focus),
                Some(&weak_root),
                splitter_visual,
                cx,
            )
        });

        let mut root = div()
            .id("akort-root")
            .key_context(ROOT_KEY_CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(theme::BG)
            .on_action(cx.listener(Self::handle_toggle_palette))
            .on_action(cx.listener(Self::handle_toggle_sidebar))
            .on_action(cx.listener(Self::handle_toggle_panel))
            .on_action(cx.listener(Self::handle_dismiss_top_layer))
            .on_action(cx.listener(Self::handle_switch_tab_1))
            .on_action(cx.listener(Self::handle_switch_tab_2))
            .on_action(cx.listener(Self::handle_switch_tab_3))
            .on_action(cx.listener(Self::handle_switch_tab_4))
            .on_action(cx.listener(Self::handle_switch_tab_5))
            .on_action(cx.listener(Self::handle_switch_tab_6))
            .on_action(cx.listener(Self::handle_new_thread))
            .on_action(cx.listener(Self::handle_open_route_picker))
            .on_action(cx.listener(Self::handle_open_settings))
            .on_action(cx.listener(Self::handle_pop_out_active))
            .on_action(cx.listener(Self::handle_quote_selection))
            .on_action(cx.listener(Self::handle_zoom_reset))
            .on_action(cx.listener(Self::handle_zoom_in))
            .on_action(cx.listener(Self::handle_zoom_out))
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .on_key_down(cx.listener(Self::handle_shifted_key_down))
            .on_mouse_move(cx.listener(Self::handle_root_mouse_move))
            .capture_any_mouse_up(cx.listener(Self::handle_root_mouse_up))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_root_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::handle_root_mouse_up))
            .child(body);
        if self.splitter_dragging {
            root = root.cursor(CursorStyle::ResizeUpDown);
        }
        root
    }
}
