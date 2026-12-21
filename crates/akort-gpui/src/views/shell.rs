//! Main window: unified 40px chrome, collapsible rail, Coordinator, Control Panel, portrait drawer/splitter, and 34px status strip.

use std::collections::{BTreeMap, HashSet};

use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, CursorStyle, Entity, FocusHandle,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Subscription, WeakEntity, Window, WindowId, div, px,
};

use crate::brand;
use crate::components;
use crate::layout::{
    LayoutMode, LayoutRects, Rect, compute_layout_with_split, mode_for,
    portrait_fraction_from_pointer_y,
};
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, DetailsSubView, EnvTab, ManagementView,
    OnboardingStep, PanelTab, RoutingTab, SettingsTab, WindowKey,
};
use crate::text_input::{TextInputConfig, input_for};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::coordinator::{
    CoordinatorUiState, coordinator_composer_focus_handle, render_coordinator_with_state,
};
use crate::views::shortcuts::{
    DismissState, DismissTarget, DismissTopLayer, NewThread, OpenRoutePicker, OpenSettings,
    PopOutActive, QuoteSelection, ROOT_KEY_CONTEXT, SwitchTab1, SwitchTab2, SwitchTab3, SwitchTab4,
    SwitchTab5, SwitchTab6, TogglePalette, ToggleSidebar, ZoomIn, ZoomOut, ZoomReset, chord,
    resolve_dismiss_state, shift_chord,
};
use crate::views::{
    agent_chat, details, docs, environments, grid, local, needs_you, onboarding, overlays, placed,
    plan, prs, routing, schedules, settings, tree,
};

const PORTRAIT_DRAWER_W: f32 = 260.0;
const DOCS_SEARCH_INPUT_KEY: &str = "docs-search-query";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellRegion {
    Rail,
    Coordinator,
    #[default]
    Panel,
}

impl ShellRegion {
    fn step(self, reverse: bool, include_coordinator: bool) -> Self {
        let order: &[Self] = if include_coordinator {
            &[Self::Rail, Self::Coordinator, Self::Panel]
        } else {
            &[Self::Rail, Self::Panel]
        };
        let idx = order.iter().position(|r| *r == self).unwrap_or(0);
        let next = if reverse {
            if idx == 0 { order.len() - 1 } else { idx - 1 }
        } else {
            (idx + 1) % order.len()
        };
        order[next]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePillModel {
    pub label: String,
    pub icon: &'static str,
    pub fill: theme::Token,
    pub color: theme::Token,
}

/// Projects daemon update status into the footer Update pill; hidden when idle/up-to-date.
pub fn footer_update_pill(status: Option<&v1::UpdateStatus>) -> Option<UpdatePillModel> {
    let status = status?;
    let phase = status
        .phase
        .and_then(|raw| v1::UpdatePhase::try_from(raw).ok())
        .unwrap_or(v1::UpdatePhase::Idle);
    let available_version = status
        .available
        .as_ref()
        .map(|c| c.version.trim())
        .filter(|v| !v.is_empty());
    let staged_version = status
        .staged
        .as_ref()
        .map(|c| c.version.trim())
        .filter(|v| !v.is_empty());
    match phase {
        v1::UpdatePhase::Idle | v1::UpdatePhase::Checking => None,
        v1::UpdatePhase::Available => Some(UpdatePillModel {
            label: available_version
                .map_or_else(|| "Update available".to_owned(), |v| format!("Update v{v}")),
            icon: "arrow-up",
            fill: theme::STATUS_BLUE,
            color: AgentState::Waiting.color(),
        }),
        v1::UpdatePhase::Staging => {
            let label = match status.progress.as_ref() {
                Some(p) if p.total_bytes > 0 => {
                    let pct = ((p.downloaded_bytes as f64 / p.total_bytes as f64) * 100.0)
                        .clamp(0.0, 100.0)
                        .round() as u32;
                    format!("Downloading {pct}%")
                }
                _ => "Downloading update".to_owned(),
            };
            Some(UpdatePillModel {
                label,
                icon: "arrow-up",
                fill: theme::STATUS_WARN,
                color: theme::RECONNECT,
            })
        }
        v1::UpdatePhase::Staged => Some(UpdatePillModel {
            label: staged_version.or(available_version).map_or_else(
                || "Update ready".to_owned(),
                |v| format!("Update ready · v{v}"),
            ),
            icon: "arrow-up",
            fill: theme::STATUS_PURPLE,
            color: theme::ACCENT,
        }),
        v1::UpdatePhase::Draining => Some(UpdatePillModel {
            label: "Draining for update".to_owned(),
            icon: "arrow-up",
            fill: theme::STATUS_WARN,
            color: theme::RECONNECT,
        }),
        v1::UpdatePhase::Applying => Some(UpdatePillModel {
            label: "Restarting to update".to_owned(),
            icon: "rotate-cw",
            fill: theme::STATUS_WARN,
            color: theme::RECONNECT,
        }),
        v1::UpdatePhase::RolledBack => Some(UpdatePillModel {
            label: "Update rolled back".to_owned(),
            icon: "circle-x",
            fill: theme::STATUS_RED,
            color: theme::DANGER,
        }),
        v1::UpdatePhase::Failed => Some(UpdatePillModel {
            label: "Update failed".to_owned(),
            icon: "circle-x",
            fill: theme::STATUS_RED,
            color: theme::DANGER,
        }),
    }
}

pub fn open_update_settings(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    session.open_management(None, cx);
    session.set_settings_tab(SettingsTab::General, cx);
    session.set_settings_open(true, cx);
    session.refresh_update_status(cx);
}

pub fn should_auto_enter_create_project(session: &DesktopSession) -> bool {
    session.projects_loaded
        && session.is_fresh_empty_state()
        && !session.fresh_onboarding_dismissed
        && !session.settings_open
        && matches!(
            session.active_management,
            None | Some(ManagementView::Onboarding(OnboardingStep::Connect))
        )
}

#[derive(Debug, Default)]
struct ShellUiState {
    pause_menu_open: bool,
    stop_all_armed: bool,
    collapsed_projects: HashSet<String>,
    filter_active_missions: bool,
}

impl ShellUiState {
    fn has_open_menu(&self) -> bool {
        self.pause_menu_open
    }

    fn close_menus(&mut self) -> bool {
        let was_open = self.pause_menu_open;
        self.pause_menu_open = false;
        self.stop_all_armed = false;
        was_open
    }

    fn toggle_project(&mut self, name: &str) {
        if !self.collapsed_projects.remove(name) {
            self.collapsed_projects.insert(name.to_owned());
        }
    }
}

pub struct RootView {
    session: Entity<DesktopSession>,
    shell_ui: Entity<ShellUiState>,
    coordinator_ui: Entity<CoordinatorUiState>,
    focus: FocusHandle,
    palette_focus: FocusHandle,
    prior_focus: Option<FocusHandle>,
    palette_was_open: bool,
    last_inline_target: Option<AgentTarget>,
    last_active_tab: PanelTab,
    last_settings_open: bool,
    last_management_open: bool,
    last_mission_id: String,
    splitter_dragging: bool,
    splitter_grab_offset: f32,
    splitter_hovered: bool,
    focused_region: ShellRegion,
    render_count: u64,
    fresh_onboarding_evaluated: bool,
    _observe_session: Subscription,
    _observe_shell: Subscription,
    _observe_coordinator: Subscription,
    _observe_activation: Subscription,
    _observe_focus_lost: Subscription,
}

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
            last_management_open,
            last_mission_id,
        ) = {
            let s = session.read(cx);
            (
                s.inline_agent.clone(),
                s.active_tab,
                s.settings_open,
                s.active_management.is_some(),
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
            last_management_open,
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

    fn save_prior_focus(&mut self, window: &Window, cx: &App) {
        let current = window.focused(cx);
        if current.as_ref() != Some(&self.palette_focus) {
            self.prior_focus = current;
        }
    }

    fn restore_prior_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.prior_focus.take() {
            prev.focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }

    fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| {
            session.command_palette_open = false;
            session.command_palette_query.clear();
            session.reset_palette_search_state();
            cx.notify();
        });
        self.palette_was_open = false;
        self.restore_prior_focus(window, cx);
        cx.notify();
    }

    fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_prior_focus(window, cx);
        self.session.update(cx, |session, cx| {
            session.command_palette_open = true;
            session.schedule_palette_search(cx);
            cx.notify();
        });
        self.palette_was_open = true;
        self.palette_focus.focus(window, cx);
        cx.notify();
    }

    fn handle_toggle_palette(
        &mut self,
        _: &TogglePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_open = self.session.read(cx).command_palette_open;
        if is_open {
            self.close_command_palette(window, cx);
        } else {
            self.open_command_palette(window, cx);
        }
    }

    fn handle_toggle_sidebar(
        &mut self,
        _: &ToggleSidebar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewport = window.viewport_size();
        let portrait =
            mode_for(f32::from(viewport.width), f32::from(viewport.height)) == LayoutMode::Portrait;
        self.session.update(cx, |session, cx| {
            if portrait {
                session.toggle_drawer(cx);
            } else {
                session.toggle_sidebar(cx);
            }
        });
    }

    fn handle_dismiss_top_layer(
        &mut self,
        _: &DismissTopLayer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_id = window.window_handle().window_id();
        if overlays::is_lightbox_open_for_window(Some(window_id), true, cx) {
            overlays::close_lightbox_in_window(Some(window_id), true, window, cx);
            cx.notify();
            return;
        }
        if self.session.read(cx).import_modal_open {
            self.session.update(cx, |s, cx| s.close_import_modal(cx));
            return;
        }
        let dropdown_open = self.shell_ui.read(cx).has_open_menu();
        let state = {
            let s = self.session.read(cx);
            DismissState {
                context_menu_open: s
                    .context_menu
                    .as_ref()
                    .is_some_and(|m| m.matches_window(window_id, true)),
                account_popover_open: s.account_popover_open,
                new_thread_popover_open: s.new_thread_popover_open,
                route_picker_open: s.route_picker_open,
                command_palette_open: s.command_palette_open,
                shell_dropdown_open: dropdown_open,
                recovery_drawer_open: s.recovery_drawer_open,
                queue_editor_open: s.queue_editor_open,
                drawer_open: s.drawer_open,
                inline_agent_open: s.inline_agent.is_some(),
                focused_subtree_active: s.tree_focused_subtree.is_some(),
                selected_agent_active: s.selected_agent_id.is_some(),
                settings_open: s.settings_open,
                management_open: s.active_management.is_some(),
            }
        };
        match resolve_dismiss_state(&state) {
            Some(DismissTarget::ContextMenu) => {
                self.session.update(cx, |s, cx| {
                    if s.context_menu
                        .as_ref()
                        .is_some_and(|m| m.matches_window(window_id, true))
                    {
                        s.context_menu = None;
                        cx.notify();
                    }
                });
            }
            Some(DismissTarget::AccountPopover) => {
                self.session.update(cx, |s, cx| s.close_account_popover(cx));
            }
            Some(DismissTarget::NewThreadPopover) => {
                self.session
                    .update(cx, |s, cx| s.close_new_thread_popover(cx));
            }
            Some(DismissTarget::RoutePicker) => {
                self.session.update(cx, |s, cx| {
                    s.route_picker_open = false;
                    s.route_picker_target_agent = None;
                    cx.notify();
                });
            }
            Some(DismissTarget::CommandPalette) => {
                self.close_command_palette(window, cx);
            }
            Some(DismissTarget::ShellDropdown) => {
                self.shell_ui.update(cx, |ui, cx| {
                    if ui.close_menus() {
                        cx.notify();
                    }
                });
            }
            Some(DismissTarget::RecoveryDrawer) => {
                self.session.update(cx, |s, cx| {
                    s.recovery_drawer_open = false;
                    cx.notify();
                });
            }
            Some(DismissTarget::QueueEditor) => {
                self.session.update(cx, |s, cx| {
                    s.queue_editor_open = false;
                    cx.notify();
                });
            }
            Some(DismissTarget::SidebarDrawer) => {
                self.session.update(cx, |s, cx| {
                    s.set_drawer_open(false, cx);
                });
            }
            Some(DismissTarget::InlineAgent) => {
                self.session.update(cx, |s, cx| {
                    s.back_to_tree(cx);
                });
            }
            Some(DismissTarget::FocusedSubtree) => {
                self.session.update(cx, |s, cx| {
                    s.tree_focused_subtree = None;
                    cx.notify();
                });
            }
            Some(DismissTarget::SelectedAgent) => {
                self.session.update(cx, |s, cx| {
                    s.select_agent(None, cx);
                });
            }
            Some(DismissTarget::Settings) => {
                self.session.update(cx, |s, cx| {
                    s.set_settings_open(false, cx);
                });
            }
            Some(DismissTarget::ManagementView) => {
                self.session.update(cx, |s, cx| {
                    s.open_management(None, cx);
                });
            }
            None => {}
        }
    }

    fn handle_new_thread(&mut self, _: &NewThread, _: &mut Window, cx: &mut Context<Self>) {
        self.shell_ui.update(cx, |ui, cx| {
            if ui.close_menus() {
                cx.notify();
            }
        });
        self.session.update(cx, |s, cx| {
            s.set_drawer_open(false, cx);
            s.open_new_thread_popover(cx);
        });
    }

    fn handle_open_route_picker(
        &mut self,
        _: &OpenRoutePicker,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.shell_ui.update(cx, |ui, cx| {
            if ui.close_menus() {
                cx.notify();
            }
        });
        self.session.update(cx, |s, cx| {
            s.open_route_picker_for(None, cx);
        });
    }

    fn handle_open_settings(&mut self, _: &OpenSettings, _: &mut Window, cx: &mut Context<Self>) {
        self.shell_ui.update(cx, |ui, cx| {
            if ui.close_menus() {
                cx.notify();
            }
        });
        self.session.update(cx, |s, cx| {
            s.open_management(None, cx);
            s.set_settings_open(true, cx);
        });
    }

    fn handle_pop_out_active(
        &mut self,
        _: &PopOutActive,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session.update(cx, |s, cx| {
            let key = if let Some(target) = &s.inline_agent {
                Some(target.popout_key())
            } else if let Some(agent_id) = &s.selected_agent_id {
                Some(WindowKey::agent(
                    s.mission_id_for_agent(agent_id),
                    agent_id.clone(),
                ))
            } else {
                s.active_popout_key()
            };
            if let Some(key) = key {
                s.open_or_focus_popout(key, window, cx);
            }
        });
    }

    fn handle_quote_selection(
        &mut self,
        _: &QuoteSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if agent_chat::quote_active_assistant_selection(window, cx) {
            cx.notify();
        }
    }

    fn handle_zoom_reset(&mut self, _: &ZoomReset, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |s, cx| {
            s.tree_camera_custom = false;
            s.tree_pan = (0.0, 0.0);
            s.tree_zoom = 1.0;
            cx.notify();
        });
    }

    fn handle_zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |s, cx| {
            s.tree_zoom = (s.tree_zoom * 1.15).clamp(0.15, 1.5);
            s.tree_camera_custom = true;
            cx.notify();
        });
    }

    fn handle_zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |s, cx| {
            s.tree_zoom = (s.tree_zoom / 1.15).clamp(0.15, 1.5);
            s.tree_camera_custom = true;
            cx.notify();
        });
    }

    fn switch_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = PanelTab::ALL.get(index).copied() else {
            return;
        };
        self.shell_ui.update(cx, |ui, cx| {
            if ui.close_menus() {
                cx.notify();
            }
        });
        self.session.update(cx, |session, cx| {
            if tab == PanelTab::Tree {
                session.drawer_open = false;
                session.back_to_tree(cx);
            } else {
                session.set_tab(tab, cx);
            }
        });
    }

    fn handle_switch_tab_1(&mut self, _: &SwitchTab1, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_tab(0, cx);
    }

    fn handle_switch_tab_2(&mut self, _: &SwitchTab2, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_tab(1, cx);
    }

    fn handle_switch_tab_3(&mut self, _: &SwitchTab3, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_tab(2, cx);
    }

    fn handle_switch_tab_4(&mut self, _: &SwitchTab4, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_tab(3, cx);
    }

    fn handle_switch_tab_5(&mut self, _: &SwitchTab5, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_tab(4, cx);
    }

    fn handle_switch_tab_6(&mut self, _: &SwitchTab6, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_tab(5, cx);
    }

    fn cycle_region(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        let include_coordinator = self.session.read(cx).active_management.is_none();
        self.focused_region = self.focused_region.step(reverse, include_coordinator);
        match self.focused_region {
            ShellRegion::Coordinator => {
                let handle = coordinator_composer_focus_handle(cx);
                handle.focus(window, cx);
            }
            ShellRegion::Rail | ShellRegion::Panel => {
                self.focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_id = window.window_handle().window_id();
        if self
            .session
            .read(cx)
            .context_menu
            .as_ref()
            .is_some_and(|m| m.matches_window(window_id, true))
        {
            let handled = self.session.update(cx, |session, cx| {
                overlays::handle_context_menu_key_for_window(session, event, true, window, cx)
            });
            if handled {
                cx.stop_propagation();
            }
            return;
        }
        let ks = &event.keystroke;
        if ks.key == "f6"
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && !self.session.read(cx).main_window_overlay_open()
        {
            self.cycle_region(ks.modifiers.shift, window, cx);
            cx.stop_propagation();
            return;
        }
        let primary = ks.modifiers.control || ks.modifiers.platform;
        if !primary || ks.modifiers.alt {
            return;
        }
        if ks.modifiers.shift {
            match ks.key.as_str() {
                "g" => {
                    self.session.update(cx, |s, cx| {
                        let target_agent = s
                            .inline_agent
                            .as_ref()
                            .map(|t| t.agent_id.clone())
                            .or_else(|| s.selected_agent_id.clone())
                            .or_else(|| s.composer_target_agent_id());
                        if let Some(agent_id) = target_agent {
                            let _ = s.pin_to_grid(&agent_id, cx);
                        } else {
                            s.set_tab(PanelTab::Grid, cx);
                        }
                    });
                    cx.stop_propagation();
                }
                "d" => {
                    self.session.update(cx, |s, cx| {
                        if s.active_management == Some(ManagementView::Docs) {
                            s.open_management(None, cx);
                        } else {
                            s.open_management(Some(ManagementView::Docs), cx);
                        }
                    });
                    cx.stop_propagation();
                }
                "s" => {
                    self.session.update(cx, |s, cx| {
                        if s.active_management == Some(ManagementView::Schedules) {
                            s.open_management(None, cx);
                        } else {
                            s.open_schedules(cx);
                        }
                    });
                    cx.stop_propagation();
                }
                "i" => {
                    self.session.update(cx, |s, cx| s.toggle_import_modal(cx));
                    cx.stop_propagation();
                }
                "e" => {
                    self.session
                        .update(cx, |s, cx| details::open_design_inspector(s, None, cx));
                    cx.stop_propagation();
                }
                _ => {}
            }
        } else if ks.key.eq_ignore_ascii_case("c")
            && (!crate::text_input::is_any_text_input_focused(window, cx)
                || (agent_chat::is_any_composer_focused(window, cx)
                    && !agent_chat::is_any_composer_selecting(window, cx)))
            && agent_chat::selectable_text::copy_active_selection(cx)
        {
            cx.stop_propagation();
        } else if ks.key == "f" {
            let in_docs = self.session.read(cx).active_management == Some(ManagementView::Docs);
            if in_docs {
                let docs_input = input_for(
                    DOCS_SEARCH_INPUT_KEY,
                    TextInputConfig::single_line("Search docs…"),
                    cx,
                );
                docs_input.update(cx, |i, cx| i.focus(window, cx));
                cx.stop_propagation();
            } else if !self.session.read(cx).command_palette_open {
                self.open_command_palette(window, cx);
                cx.stop_propagation();
            }
        }
    }

    fn handle_shifted_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        if !(ks.modifiers.shift && (ks.modifiers.control || ks.modifiers.platform)) {
            return;
        }
        match ks.key.as_str() {
            "p" => {
                self.session
                    .update(cx, |session, cx| session.pause_or_resume_tree(cx));
            }
            "." | ">" => {
                self.shell_ui.update(cx, |ui, cx| {
                    ui.pause_menu_open = true;
                    ui.stop_all_armed = true;
                    cx.notify();
                });
            }
            _ => {}
        }
    }

    fn start_splitter_drag(&mut self, pointer_y: f32, splitter_y: f32, cx: &mut Context<Self>) {
        self.splitter_dragging = true;
        self.splitter_grab_offset = pointer_y - splitter_y;
        cx.notify();
    }

    fn set_splitter_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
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

        let (palette_open, inline_target, active_tab, settings_open, management_open, mission_id) = {
            let s = self.session.read(cx);
            (
                s.command_palette_open,
                s.inline_agent.clone(),
                s.active_tab,
                s.settings_open,
                s.active_management.is_some(),
                s.active_mission_id.clone(),
            )
        };

        let inline_left =
            self.last_inline_target.is_some() && self.last_inline_target != inline_target;
        let tab_changed = self.last_active_tab != active_tab;
        let settings_changed = self.last_settings_open != settings_open;
        let management_changed = self.last_management_open != management_open;
        let same_mission = self.last_mission_id == mission_id;
        let surface_transitioned =
            inline_left || tab_changed || settings_changed || management_changed || !same_mission;

        self.last_inline_target = inline_target;
        self.last_active_tab = active_tab;
        self.last_settings_open = settings_open;
        self.last_management_open = management_open;
        self.last_mission_id = mission_id;

        let coordinator_focus = coordinator_composer_focus_handle(cx);
        let focused = window.focused(cx);
        let on_coordinator =
            !management_open && same_mission && focused.as_ref() == Some(&coordinator_focus);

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

/// The session's current geometry for a window of `width`×`height` logical pixels.
pub fn layout_for(session: &DesktopSession, width: f32, height: f32) -> LayoutRects {
    compute_layout_with_split(
        width,
        height,
        session.sidebar_collapsed,
        session.active_management.is_some(),
        session.portrait_fraction,
    )
}

/// Composes every region at its rectangle and delegates bodies to the view modules.
pub fn compose(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    compose_with_state(
        session,
        layout,
        None,
        None,
        None,
        None,
        None,
        (false, false),
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn compose_with_state(
    session: &DesktopSession,
    layout: &LayoutRects,
    window_id: Option<WindowId>,
    shell_ui: Option<&Entity<ShellUiState>>,
    coordinator_ui: Option<&Entity<CoordinatorUiState>>,
    palette_focus: Option<&FocusHandle>,
    root_view: Option<&WeakEntity<RootView>>,
    splitter_visual: (bool, bool),
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let chrome_rect = match layout.rail {
        Some(rail) => Rect::new(
            rail.right(),
            layout.chrome.y,
            (layout.chrome.w - rail.right()).max(0.0),
            layout.chrome.h,
        ),
        None => layout.chrome,
    };
    let mut root = div()
        .relative()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(placed(chrome_rect).child(render_chrome(
            session,
            layout,
            chrome_rect,
            shell_ui,
            cx,
        )));
    if let Some(rail) = layout.rail {
        let full_rail = Rect::new(rail.x, 0.0, rail.w, layout.window.h);
        root = root.child(placed(full_rail).child(render_rail(session, layout, shell_ui, cx)));
    }
    match session.active_management {
        Some(view) => {
            let body = match view {
                ManagementView::Routing(_) => routing::render_routing(session, layout, cx),
                ManagementView::Environments(_) => {
                    environments::render_environments(session, layout, cx)
                }
                ManagementView::Onboarding(_) => onboarding::render_onboarding(session, layout, cx),
                ManagementView::Docs => docs::render_docs(session, layout, cx),
                ManagementView::Schedules => schedules::render_schedules(session, layout, cx),
            };
            let area = management_area(layout);
            root = root.child(placed(area).child(body));
        }
        None => {
            root = root
                .child(
                    placed(layout.coordinator).child(render_coordinator_with_state(
                        session,
                        layout,
                        coordinator_ui,
                        cx,
                    )),
                )
                .child(placed(layout.panel).child(render_panel(session, layout, cx)));
            if layout.mode != LayoutMode::Portrait {
                root = root.child(
                    placed(Rect::new(
                        layout.panel.x,
                        layout.panel.y,
                        1.0,
                        layout.panel.h,
                    ))
                    .bg(theme::HAIRLINE),
                );
            }
        }
    }
    if session.active_management.is_none()
        && let (Some(splitter), Some(grip)) = (layout.splitter, layout.splitter_grip)
    {
        root = root.child(render_portrait_splitter(
            splitter,
            grip,
            root_view,
            splitter_visual,
        ));
    }
    root = root.child(placed(layout.status).child(render_status(session, layout, cx)));
    if layout.mode == LayoutMode::Portrait && session.drawer_open {
        root = root.child(render_portrait_drawer(session, layout, shell_ui, cx));
    }
    if let Some(ui) = shell_ui {
        root = root.child(render_shell_dropdowns(session, layout, ui, cx));
    }
    root.child(overlays::render_overlays_for_window(
        session,
        layout,
        window_id,
        true,
        palette_focus,
        cx,
    ))
    .into_any_element()
}

fn render_portrait_splitter(
    splitter: Rect,
    grip: Rect,
    root_view: Option<&WeakEntity<RootView>>,
    (dragging, hovered): (bool, bool),
) -> AnyElement {
    let grip_color = if dragging {
        theme::ACCENT
    } else if hovered {
        theme::INK
    } else {
        theme::EDGE_IDLE
    };
    let bg_color = if dragging || hovered {
        theme::RAISED
    } else {
        theme::NAV
    };

    let mut strip = placed(splitter)
        .id("portrait-splitter")
        .cursor(CursorStyle::ResizeUpDown)
        .bg(bg_color)
        .border_b_2()
        .border_color(theme::ACCENT)
        .child(
            placed(local(grip, splitter))
                .rounded(px(1.0))
                .bg(grip_color),
        );

    if let Some(weak_root) = root_view {
        let down_root = weak_root.clone();
        let hover_root = weak_root.clone();
        let splitter_y = splitter.y;
        strip = strip
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    if let Some(root) = down_root.upgrade() {
                        root.update(cx, |root, cx| {
                            root.start_splitter_drag(f32::from(event.position.y), splitter_y, cx);
                        });
                    }
                },
            )
            .on_hover(move |is_hovered: &bool, _window, cx| {
                if let Some(root) = hover_root.upgrade() {
                    root.update(cx, |root, cx| {
                        root.set_splitter_hovered(*is_hovered, cx);
                    });
                }
            });
    }

    strip.into_any_element()
}

fn render_portrait_drawer(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let drawer_w = PORTRAIT_DRAWER_W.min((layout.window.w - 32.0).max(200.0));
    let drawer_rect = Rect::new(0.0, 0.0, drawer_w, layout.window.h);

    div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .child(
            placed(layout.window)
                .id("portrait-drawer-backdrop")
                .occlude()
                .bg(theme::BG.alpha(0.55))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_drawer_open(false, cx))),
        )
        .child(
            placed(drawer_rect)
                .id("portrait-drawer")
                .occlude()
                .shadow_lg()
                .child(render_expanded_rail_content(
                    session, layout, shell_ui, true, cx,
                )),
        )
        .into_any_element()
}

fn management_area(layout: &LayoutRects) -> Rect {
    match (layout.management_list, layout.management_detail) {
        (Some(list), Some(detail)) => Rect::new(list.x, list.y, list.w + detail.w, list.h),
        (None, Some(detail)) => detail,
        _ => layout.panel,
    }
}

fn render_panel(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if session.settings_open {
        return settings::render_settings(session, layout, cx);
    }
    if let Some(target) = &session.inline_agent {
        return agent_chat::render_agent_chat(
            session,
            target,
            AgentPresentation::Inline,
            layout,
            cx,
        );
    }
    match session.active_tab {
        PanelTab::Tree => tree::render_tree(session, layout, cx),
        PanelTab::Grid => grid::render_grid(session, layout, cx),
        PanelTab::Plan => plan::render_plan(session, layout, cx),
        PanelTab::Prs => prs::render_prs(session, layout, cx),
        PanelTab::NeedsYou => needs_you::render_needs_you(session, layout, cx),
        PanelTab::Details => details::render_details(session, layout, cx),
    }
}

fn render_chrome(
    session: &DesktopSession,
    layout: &LayoutRects,
    chrome_rect: Rect,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let portrait = layout.mode == LayoutMode::Portrait;

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(if portrait { 6.0 } else { 8.0 }))
        .h_full()
        .px(px(12.0));

    if portrait {
        left = left
            .child(
                div()
                    .id("portrait-drawer-toggle")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .bg(if session.drawer_open {
                        theme::RAISED
                    } else {
                        theme::NAV
                    })
                    .hover(|s| s.bg(theme::RAISED))
                    .cursor_pointer()
                    .child(components::icon(
                        "panel-left",
                        15.0,
                        if session.drawer_open {
                            theme::INK
                        } else {
                            theme::MUTED
                        },
                    ))
                    .tooltip(components::tooltip_with_shortcut(
                        "Toggle sidebar",
                        chord("B"),
                    ))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_drawer(cx))),
            )
            .child(brand::pin_block_mark(18.0));
    } else if layout.folded {
        left = left.child(
            div()
                .id("chrome-sidebar-toggle")
                .flex()
                .items_center()
                .justify_center()
                .size(px(26.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("panel-left", 15.0, theme::MUTED))
                .tooltip(components::tooltip_with_shortcut(
                    "Expand sidebar",
                    chord("B"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_sidebar(cx))),
        );
    }

    if let Some(mgmt) = session.active_management {
        let title = management_header_title(mgmt);
        let (exit_icon, exit_label) =
            management_exit_button_copy(mgmt, session.active_mission().is_some());
        left = left.child(
            components::text(theme::size::CHROME + bump, theme::INK, title)
                .font_weight(FontWeight::SEMIBOLD),
        );
        let back_btn = div()
            .id("chrome-back-mission")
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::BODY)
            .cursor_pointer()
            .child(components::icon(exit_icon, 13.0, theme::MUTED))
            .child(exit_label)
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.open_management(None, cx);
            }));
        return div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .size_full()
            .pr(px(12.0))
            .bg(theme::NAV)
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .child(left)
            .child(back_btn)
            .into_any_element();
    }

    let mission = session
        .active_mission()
        .map_or("No active thread", |m| m.title.as_str())
        .to_owned();
    let paused = session.is_paused();
    let requests = session.snapshot.open_requests().len();
    let stage_label = active_stage_label(session);

    let pause_ui = shell_ui.cloned();
    let split_pause = div()
        .flex()
        .flex_row()
        .items_center()
        .w(px(148.0))
        .h(px(28.0))
        .rounded(px(7.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(
            div()
                .id("pause-tree")
                .flex_1()
                .h_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(8.0))
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if paused { theme::ACCENT } else { theme::BODY })
                .hover(|s| s.bg(theme::RAISED).text_color(theme::INK))
                .cursor_pointer()
                .child(components::icon(
                    if paused { "play" } else { "pause" },
                    12.0,
                    if paused { theme::ACCENT } else { theme::MUTED },
                ))
                .child(if paused { "Resume Tree" } else { "Pause Tree" })
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.pause_or_resume_tree(cx))),
        )
        .child(div().w(px(1.0)).h_full().bg(theme::CARD_EDGE))
        .child(
            div()
                .id("pause-tree-chevron")
                .w(px(26.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("chevron-down", 12.0, theme::MUTED))
                .tooltip(components::text_tooltip("Thread controls"))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    if let Some(ui) = &pause_ui {
                        ui.update(cx, |s, cx| {
                            s.pause_menu_open = !s.pause_menu_open;
                            s.stop_all_armed = false;
                            cx.notify();
                        });
                    }
                })),
        );

    let mut mission_el = components::text(theme::size::CHROME + bump, theme::INK, mission)
        .font_weight(FontWeight::SEMIBOLD)
        .truncate();
    if portrait {
        mission_el = mission_el.max_w(px(156.0));
    }

    let regen_btn = (!session.active_mission_id.is_empty()).then(|| {
        let mission_id = session.active_mission_id.clone();
        div()
            .id("chrome-regenerate-title")
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(px(22.0))
            .rounded(px(5.0))
            .hover(|s| s.bg(theme::RAISED))
            .cursor_pointer()
            .tooltip(components::text_tooltip("Regenerate title"))
            .child(components::icon("rotate-cw", 12.0, theme::TERTIARY))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.regenerate_mission_title(mission_id.clone(), cx);
            }))
    });

    let stage_pill = div()
        .id("chrome-stage-pill")
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(24.0))
        .px(px(9.0))
        .rounded_full()
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .text_color(theme::MUTED)
        .cursor_pointer()
        .child(components::icon("list-checks", 12.0, theme::MUTED))
        .child(stage_label)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.active_details = DetailsSubView::Stages;
            s.set_tab(PanelTab::Details, cx);
        }));

    left = left
        .child(mission_el)
        .children(regen_btn)
        .child(stage_pill)
        .child(split_pause);

    if paused {
        left = left.child(
            div()
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .bg(theme::STATUS_PURPLE)
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(theme::ACCENT)
                .child("Paused"),
        );
    }

    let tabs = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .h_full()
        .children(PanelTab::ALL.iter().copied().map(|tab| {
            let active = session.active_tab == tab
                && session.active_management.is_none()
                && !session.settings_open;
            let mut tab_el = div()
                .id(SharedString::from(format!("tab-{}", tab.label())))
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h_full()
                .px(px(10.0))
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { theme::INK } else { theme::MUTED })
                .hover(|s| s.text_color(theme::INK))
                .cursor_pointer()
                .child(tab.label())
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.set_tab(tab, cx)));

            if tab == PanelTab::NeedsYou && requests > 0 {
                tab_el = tab_el.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(18.0))
                        .min_w(px(18.0))
                        .px(px(5.0))
                        .rounded_full()
                        .bg(theme::STATUS_WARN)
                        .font_family(theme::FONT_MONO)
                        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                        .text_color(AgentState::NeedsYou.color())
                        .child(format!("{requests}")),
                );
            }
            if active {
                tab_el = tab_el.child(
                    div()
                        .absolute()
                        .left(px(6.0))
                        .right(px(6.0))
                        .bottom(px(0.0))
                        .h(px(2.0))
                        .bg(theme::ACCENT),
                );
            }
            tab_el
        }));

    let mut right = div()
        .absolute()
        .right(px(12.0))
        .top(px(0.0))
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0));

    // Inline agent chat owns its own single Pop out button, and non-detachable surfaces omit it.
    if session.inline_agent.is_none()
        && !session.settings_open
        && session.active_popout_key().is_some()
    {
        let popout_btn = div()
            .id("chrome-popout")
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::BODY)
            .cursor_pointer()
            .child(components::icon("external-link", 12.0, theme::MUTED))
            .child("Pop out")
            .on_click(cx.listener(|s, _: &ClickEvent, window, cx| {
                if s.inline_agent.is_none()
                    && !s.settings_open
                    && let Some(key) = s.active_popout_key()
                {
                    s.open_or_focus_popout(key, window, cx);
                }
            }));
        right = right.child(popout_btn);
    }

    let tabs_rect = if portrait {
        Rect::new(
            (chrome_rect.w * 0.44).round(),
            0.0,
            (chrome_rect.w * 0.44).round(),
            chrome_rect.h,
        )
    } else {
        Rect::new(
            (layout.panel.x - chrome_rect.x + 8.0).max(0.0),
            0.0,
            (layout.panel.w - 110.0).max(160.0),
            chrome_rect.h,
        )
    };

    div()
        .relative()
        .size_full()
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .child(placed(tabs_rect).child(tabs))
        .child(right)
        .into_any_element()
}

fn management_header_title(view: ManagementView) -> &'static str {
    match view {
        ManagementView::Routing(_) => "Routing & Accounts",
        ManagementView::Environments(_) => "Environments",
        ManagementView::Onboarding(_) => "Onboarding",
        ManagementView::Docs => "Docs",
        ManagementView::Schedules => "Schedules",
    }
}

fn management_exit_button_copy(
    mgmt: ManagementView,
    has_active_thread: bool,
) -> (&'static str, &'static str) {
    if has_active_thread {
        ("arrow-left", "Back to thread")
    } else if matches!(mgmt, ManagementView::Onboarding(_)) {
        ("x", "Skip setup")
    } else {
        ("x", "Close")
    }
}

fn active_stage_label(session: &DesktopSession) -> String {
    if let Some(counts) = session.active_mission().and_then(|m| m.counts.as_ref()) {
        let total = counts.running + counts.waiting + counts.needs_you + counts.done;
        if total > 0 {
            return format!("Stages · {}/{total}", counts.done);
        }
    }
    "Stages".to_owned()
}

fn render_shell_dropdowns(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: &Entity<ShellUiState>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ui = shell_ui.read(cx);
    let pause_open = ui.pause_menu_open;
    let stop_armed = ui.stop_all_armed;
    if !pause_open {
        return div().into_any_element();
    }
    let bump = layout.type_bump;
    let paused = session.is_paused();
    let dismiss_ui = shell_ui.clone();

    let active_mission_id =
        (!session.active_mission_id.is_empty()).then(|| session.active_mission_id.clone());
    let active_thread_id = session
        .inline_agent
        .as_ref()
        .map(|t| t.thread_id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| session.coordinator_thread_id());
    let extra_rows =
        usize::from(active_mission_id.is_some()) + usize::from(active_thread_id.is_some());
    let menu_x = if layout.mode == LayoutMode::Portrait {
        180.0
    } else {
        240.0
    };
    let menu_h = (if stop_armed { 166.0 } else { 126.0 }) + (extra_rows as f32 * 34.0);
    let ui_pause = shell_ui.clone();
    let ui_resume = shell_ui.clone();
    let ui_regen = shell_ui.clone();
    let ui_clear = shell_ui.clone();
    let ui_stop = shell_ui.clone();
    let ui_confirm = shell_ui.clone();

    let mut menu = components::l5_surface()
        .flex()
        .flex_col()
        .size_full()
        .p(px(6.0))
        .gap(px(2.0))
        .child(
            div()
                .id("menu-pause-tree")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::INK,
                    if paused { "Resume Tree" } else { "Pause Tree" },
                ))
                .child(components::keycap(shift_chord("P")))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.pause_or_resume_tree(cx);
                    ui_pause.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        )
        .child(
            div()
                .id("menu-resume-all")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    "Resume all",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.resume_active_tree(cx);
                    ui_resume.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );

    if let Some(mission_id) = active_mission_id {
        menu = menu.child(
            div()
                .id("menu-regenerate-title")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("rotate-cw", 12.0, theme::ACCENT))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    "Regenerate title",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.regenerate_mission_title(mission_id.clone(), cx);
                    ui_regen.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );
    }

    if let Some(thread_id) = active_thread_id {
        menu = menu.child(
            div()
                .id("menu-clear-context")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("rotate-ccw", 12.0, theme::MUTED))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    "Clear context",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.clear_context_for_thread(thread_id.clone(), cx);
                    ui_clear.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );
    }

    menu = menu.child(components::hairline_h().my(px(4.0))).child(
        div()
            .id("menu-stop-all")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(32.0))
            .px(px(10.0))
            .rounded(px(6.0))
            .text_color(if stop_armed {
                theme::DANGER
            } else {
                theme::BODY
            })
            .hover(|s| s.bg(theme::STATUS_RED).text_color(theme::DANGER))
            .cursor_pointer()
            .child(
                div()
                    .text_size(theme::type_px(theme::size::CHROME, bump))
                    .child("Stop all agents"),
            )
            .child(components::keycap(shift_chord(".")))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                ui_stop.update(cx, |u, cx| {
                    u.stop_all_armed = true;
                    cx.notify();
                });
            })),
    );

    if stop_armed {
        menu = menu.child(
            div()
                .id("menu-stop-all-confirm")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .bg(theme::STATUS_RED)
                .cursor_pointer()
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::DANGER,
                        "Confirm stop all active agents",
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.stop_all_agents(cx);
                    ui_confirm.update(cx, |u, cx| {
                        u.close_menus();
                        cx.notify();
                    });
                })),
        );
    }

    div()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full()
        .child(
            placed(layout.window)
                .id("shell-dropdown-backdrop")
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    dismiss_ui.update(cx, |s, cx| {
                        s.close_menus();
                        cx.notify();
                    });
                })),
        )
        .child(placed(Rect::new(menu_x, layout.chrome.h + 4.0, 240.0, menu_h)).child(menu))
        .into_any_element()
}

fn render_rail(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if layout.folded {
        return render_folded_rail(session, layout, cx);
    }
    render_expanded_rail_content(session, layout, shell_ui, false, cx)
}

fn render_expanded_rail_content(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    in_drawer: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let requests = session.snapshot.open_requests().len();
    let active_mgmt = session.active_management;
    let (collapsed_projects, filter_active) = shell_ui
        .map(|ui| {
            let s = ui.read(cx);
            (s.collapsed_projects.clone(), s.filter_active_missions)
        })
        .unwrap_or_default();

    let collapse_btn = div()
        .id(if in_drawer {
            "drawer-close"
        } else {
            "rail-collapse"
        })
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded(px(6.0))
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
        .child(components::icon("panel-left", 15.0, theme::MUTED))
        .tooltip(components::tooltip_with_shortcut(
            if in_drawer {
                "Close sidebar"
            } else {
                "Collapse sidebar"
            },
            chord("B"),
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if in_drawer {
                s.set_drawer_open(false, cx);
            } else {
                s.toggle_sidebar(cx);
            }
        }));

    let brand_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(crate::layout::CHROME_H))
        .px(px(12.0))
        .mb(px(10.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(brand::pin_block_mark(22.0))
                .child(
                    components::text(theme::size::HEADING + bump, theme::INK, "Akort")
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(collapse_btn);

    let new_thread_btn = div()
        .id("rail-new-mission")
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(32.0))
        .mx(px(10.0))
        .mb(px(8.0))
        .rounded(px(8.0))
        .bg(theme::TILE)
        .border_1()
        .border_color(theme::LINE)
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .cursor_pointer()
        .child(components::icon("plus", 14.0, theme::INK))
        .child("New thread")
        .tooltip(components::tooltip_with_shortcut("New thread", chord("N")))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if in_drawer {
                s.set_drawer_open(false, cx);
            }
            s.open_new_thread_popover(cx);
        }));

    let search_row = div()
        .id("rail-search")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .hover(|s| s.bg(theme::PANEL).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(theme::MUTED)
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("search", 14.0, theme::MUTED))
                .child("Search"),
        )
        .child(components::keycap(chord("K")))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.set_drawer_open(false, cx);
            s.toggle_command_palette(cx);
        }));

    let needs_active = session.active_tab == PanelTab::NeedsYou
        && session.active_management.is_none()
        && !session.settings_open;
    let mut needs_row = div()
        .id("rail-needs-you")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .bg(if needs_active {
            theme::PANEL
        } else {
            theme::NAV
        })
        .hover(|s| s.bg(theme::PANEL).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(if needs_active {
            theme::INK
        } else {
            theme::MUTED
        })
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    "inbox",
                    14.0,
                    if needs_active {
                        theme::INK
                    } else {
                        theme::MUTED
                    },
                ))
                .child("Needs you"),
        )
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_tab(PanelTab::NeedsYou, cx)));

    if requests > 0 {
        needs_row = needs_row.child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .h(px(18.0))
                .min_w(px(20.0))
                .px(px(6.0))
                .rounded_full()
                .bg(theme::STATUS_WARN)
                .font_family(theme::FONT_MONO)
                .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                .text_color(AgentState::NeedsYou.color())
                .child(format!("{requests}")),
        );
    }

    let docs_active = matches!(active_mgmt, Some(ManagementView::Docs));
    let docs_row = div()
        .id("rail-docs")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .bg(if docs_active {
            theme::PANEL
        } else {
            theme::NAV
        })
        .hover(|s| s.bg(theme::PANEL).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(if docs_active {
            theme::INK
        } else {
            theme::MUTED
        })
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    "file-text",
                    14.0,
                    if docs_active {
                        theme::INK
                    } else {
                        theme::MUTED
                    },
                ))
                .child("Docs"),
        )
        .tooltip(components::tooltip_with_shortcut("Docs", shift_chord("D")))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            if s.active_management == Some(ManagementView::Docs) {
                s.open_management(None, cx);
            } else {
                s.open_management(Some(ManagementView::Docs), cx);
            }
        }));

    let schedules_active = matches!(active_mgmt, Some(ManagementView::Schedules));
    let active_schedules = schedules::count_active_schedules(&session.snapshot.scheduled_tasks);
    let mut schedules_row = div()
        .id("rail-schedules")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .bg(if schedules_active {
            theme::PANEL
        } else {
            theme::NAV
        })
        .hover(|s| s.bg(theme::PANEL).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(if schedules_active {
            theme::INK
        } else {
            theme::MUTED
        })
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    "clock",
                    14.0,
                    if schedules_active {
                        theme::INK
                    } else {
                        theme::MUTED
                    },
                ))
                .child("Schedules"),
        )
        .tooltip(components::tooltip_with_shortcut(
            "Schedules",
            shift_chord("S"),
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if in_drawer {
                s.set_drawer_open(false, cx);
            }
            if s.active_management == Some(ManagementView::Schedules) {
                s.open_management(None, cx);
            } else {
                s.open_schedules(cx);
            }
        }));
    if active_schedules > 0 {
        schedules_row = schedules_row.child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .h(px(18.0))
                .min_w(px(20.0))
                .px(px(6.0))
                .rounded_full()
                .bg(theme::STATUS_POSITIVE)
                .font_family(theme::FONT_MONO)
                .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
                .text_color(AgentState::Running.color())
                .child(format!("{active_schedules}")),
        );
    }

    let import_active = session.import_modal_open;
    let import_row = div()
        .id("rail-import")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(30.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .bg(if import_active {
            theme::PANEL
        } else {
            theme::NAV
        })
        .hover(|s| s.bg(theme::PANEL).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(if import_active {
            theme::INK
        } else {
            theme::MUTED
        })
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon(
                    "archive",
                    14.0,
                    if import_active {
                        theme::INK
                    } else {
                        theme::MUTED
                    },
                ))
                .child("Import"),
        )
        .tooltip(components::tooltip_with_shortcut(
            "Import existing work",
            shift_chord("I"),
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if in_drawer {
                s.set_drawer_open(false, cx);
            }
            s.toggle_import_modal(cx);
        }));

    let filter_ui = shell_ui.cloned();
    let projects_header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(14.0))
        .child(components::section_label("PROJECTS"))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .child(
                    div()
                        .id("rail-new-project")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(5.0))
                        .hover(|s| s.bg(theme::PANEL))
                        .cursor_pointer()
                        .child(components::icon("plus", 13.0, theme::TERTIARY))
                        .tooltip(components::text_tooltip("New project"))
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            if in_drawer {
                                s.set_drawer_open(false, cx);
                            }
                            onboarding::open_create_project_flow(s, cx);
                        })),
                )
                .child(
                    div()
                        .id("rail-projects-filter")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(5.0))
                        .bg(if filter_active {
                            theme::PANEL
                        } else {
                            theme::NAV
                        })
                        .hover(|s| s.bg(theme::PANEL))
                        .cursor_pointer()
                        .child(components::icon(
                            "list-filter",
                            13.0,
                            if filter_active {
                                theme::ACCENT
                            } else {
                                theme::TERTIARY
                            },
                        ))
                        .tooltip(components::text_tooltip(if filter_active {
                            "Show all threads"
                        } else {
                            "Active threads"
                        }))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(ui) = &filter_ui {
                                ui.update(cx, |s, cx| {
                                    s.filter_active_missions = !s.filter_active_missions;
                                    cx.notify();
                                });
                            }
                        })),
                ),
        );

    let project_groups = grouped_projects(session, filter_active);
    let mut projects_list = div()
        .id("rail-projects-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .pt(px(10.0))
        .gap(px(8.0))
        .child(projects_header);

    if project_groups.is_empty() && !filter_active {
        projects_list = projects_list.child(
            div()
                .id("rail-empty-new-project")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .mx(px(10.0))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .child(components::icon("plus", 13.0, theme::ACCENT))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::INK, "New project")
                        .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if in_drawer {
                        s.set_drawer_open(false, cx);
                    }
                    onboarding::open_create_project_flow(s, cx);
                })),
        );
    }

    for group in project_groups {
        let collapsed = collapsed_projects.contains(&group.name);
        let project_key = group.name.clone();
        let toggle_ui = shell_ui.cloned();
        let mut section = div().flex().flex_col().gap(px(2.0)).child(
            div()
                .id(SharedString::from(format!("rail-project-{}", group.name)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .hover(|s| s.bg(theme::PANEL))
                .cursor_pointer()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .min_w_0()
                        .child(components::icon(
                            if collapsed {
                                "chevron-right"
                            } else {
                                "chevron-down"
                            },
                            13.0,
                            theme::TERTIARY,
                        ))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::BODY,
                                group.name,
                            )
                            .font_weight(FontWeight::MEDIUM)
                            .truncate(),
                        ),
                )
                .child(
                    div()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::HAIRLINE)
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            group.host.clone(),
                        )),
                )
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    if let Some(ui) = &toggle_ui {
                        ui.update(cx, |s, cx| {
                            s.toggle_project(&project_key);
                            cx.notify();
                        });
                    }
                })),
        );

        if !collapsed {
            if group.missions.is_empty() {
                section = section.child(
                    div()
                        .id(SharedString::from(format!(
                            "rail-project-empty-{}",
                            group.id
                        )))
                        .mx(px(10.0))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .hover(|s| s.bg(theme::PANEL))
                        .cursor_pointer()
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::MUTED,
                            "No threads · New thread",
                        ))
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            if in_drawer {
                                s.set_drawer_open(false, cx);
                            }
                            s.open_new_thread_popover(cx);
                        })),
                );
            }
            for (id, title) in group.missions {
                let active = id == session.active_mission_id
                    && active_mgmt.is_none()
                    && !session.settings_open;
                let summary = mission_status_summary(session, &id, &group.env_id);
                let status_indicator = if mission_is_running_only(session, &id) {
                    div()
                        .mt(px(3.0))
                        .flex_none()
                        .child(components::running_icon(
                            SharedString::from(format!("rail-thread-running-{id}")),
                            12.0,
                            theme::RUNNING_DOT,
                        ))
                        .into_any_element()
                } else {
                    let dot_color = mission_status_dot(session, &id);
                    div()
                        .mt(px(5.0))
                        .size(px(8.0))
                        .rounded_full()
                        .flex_none()
                        .bg(dot_color)
                        .into_any_element()
                };
                let mut row = div()
                    .id(SharedString::from(format!("rail-mission-{id}")))
                    .relative()
                    .flex()
                    .flex_row()
                    .items_start()
                    .min_w_0()
                    .gap(px(8.0))
                    .py(px(6.0))
                    .mx(px(8.0))
                    .px(px(10.0))
                    .rounded(px(8.0))
                    .cursor_pointer();
                if active {
                    row = row.bg(theme::PANEL).child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(6.0))
                            .bottom(px(6.0))
                            .w(px(2.0))
                            .rounded(px(1.0))
                            .bg(theme::ACCENT),
                    );
                } else {
                    row = row.hover(|s| s.bg(theme::PANEL));
                }
                section = section.child(
                    row.child(status_indicator)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(theme::type_px(theme::size::CHROME, bump))
                                        .font_weight(if active {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if active { theme::INK } else { theme::BODY })
                                        .child(title),
                                )
                                .child(
                                    components::text(
                                        theme::size::CHROME_SMALL + bump,
                                        theme::MUTED,
                                        summary,
                                    )
                                    .w_full()
                                    .min_w_0()
                                    .truncate(),
                                ),
                        )
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            s.select_mission(id.clone(), cx);
                        })),
                );
            }
        }
        projects_list = projects_list.child(section);
    }

    let routing_active = matches!(active_mgmt, Some(ManagementView::Routing(_)));
    let envs_active = matches!(active_mgmt, Some(ManagementView::Environments(_)));
    let settings_active = session.settings_open && active_mgmt.is_none();

    let bottom_bar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .px(px(10.0))
        .pt(px(8.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(render_account_avatar_button(
            "rail-account-avatar",
            session,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    rail_icon_button("rail-design", "drafting-compass", false)
                        .tooltip(components::tooltip_with_shortcut(
                            "Design Inspector",
                            shift_chord("E"),
                        ))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            details::open_design_inspector(s, None, cx);
                        })),
                )
                .child(
                    rail_icon_button("rail-routing", "sliders-horizontal", routing_active)
                        .tooltip(components::text_tooltip("Routing & Accounts"))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.open_management(Some(ManagementView::Routing(RoutingTab::Pools)), cx);
                        })),
                )
                .child(
                    rail_icon_button("rail-envs", "monitor", envs_active)
                        .tooltip(components::text_tooltip("Environments"))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.open_management(
                                Some(ManagementView::Environments(EnvTab::Machines)),
                                cx,
                            );
                        })),
                )
                .child(
                    rail_icon_button("rail-settings", "settings", settings_active)
                        .tooltip(components::tooltip_with_shortcut("Settings", chord(",")))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.open_management(None, cx);
                            s.set_settings_open(true, cx);
                        })),
                ),
        );

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .pb(px(10.0))
        .child(brand_row)
        .child(new_thread_btn)
        .child(search_row)
        .child(needs_row)
        .child(docs_row)
        .child(schedules_row)
        .child(import_row)
        .child(projects_list)
        .child(bottom_bar)
        .into_any_element()
}

fn rail_icon_button(
    id: &'static str,
    icon_name: &'static str,
    active: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded(px(6.0))
        .bg(if active { theme::PANEL } else { theme::NAV })
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
        .child(components::icon(
            icon_name,
            14.0,
            if active { theme::INK } else { theme::MUTED },
        ))
}

fn render_account_avatar_button(
    id: &'static str,
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let account = &session.coordination_account;
    let active = session.account_popover_open;
    let tooltip_label = if account.sync_error.is_some() {
        "Account · Sync issue"
    } else {
        "Account"
    };
    let mut avatar = div()
        .id(id)
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded_full()
        .bg(if active { theme::RAISED } else { theme::PANEL })
        .border_1()
        .border_color(if active {
            theme::HOVER_EDGE
        } else {
            theme::CARD_EDGE
        })
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .tooltip(components::text_tooltip(tooltip_label))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_account_popover(cx)));

    if account.signed_in {
        let initials = account
            .user_initials
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("AK")
            .to_owned();
        avatar = avatar.child(
            components::text(theme::size::MONO_COUNTER, theme::INK, initials)
                .font_weight(FontWeight::SEMIBOLD),
        );
    } else {
        avatar = avatar.child(components::icon("user-round", 14.0, theme::MUTED));
    }

    if account.sync_error.is_some() {
        avatar = avatar.child(
            div()
                .absolute()
                .right(px(-1.0))
                .top(px(-1.0))
                .size(px(6.0))
                .rounded_full()
                .bg(theme::RECONNECT),
        );
    }

    avatar.into_any_element()
}

fn mission_is_running_only(session: &DesktopSession, mission_id: &str) -> bool {
    session
        .snapshot
        .missions
        .get(mission_id)
        .and_then(|m| m.counts.as_ref())
        .is_some_and(|counts| counts.needs_you == 0 && counts.running > 0)
}

fn mission_status_dot(session: &DesktopSession, mission_id: &str) -> theme::Token {
    match session
        .snapshot
        .missions
        .get(mission_id)
        .and_then(|m| m.counts.as_ref())
    {
        Some(counts) if counts.needs_you > 0 => theme::NEEDS_YOU_DOT,
        Some(counts) if counts.running > 0 => theme::RUNNING_DOT,
        _ => theme::WAITING_DOT,
    }
}

fn mission_is_active(session: &DesktopSession, mission_id: &str) -> bool {
    session
        .snapshot
        .missions
        .get(mission_id)
        .and_then(|m| m.counts.as_ref())
        .is_some_and(|c| c.running > 0 || c.needs_you > 0)
}

fn is_local_env(session: &DesktopSession, env_id: &str) -> bool {
    env_id.is_empty() || env_id == session.snapshot.environment_id
}

fn route_kind_label(session: &DesktopSession, env_id: &str) -> &'static str {
    match session
        .snapshot
        .preferred_route(env_id)
        .and_then(|r| r.kind)
        .and_then(|k| v1::ConnectionRouteKind::try_from(k).ok())
    {
        Some(v1::ConnectionRouteKind::Local) => "Local",
        Some(v1::ConnectionRouteKind::Lan) => "LAN",
        Some(v1::ConnectionRouteKind::Tailscale) => "Tailscale",
        Some(v1::ConnectionRouteKind::Ssh) => "SSH",
        Some(v1::ConnectionRouteKind::SelfHostedRelay) => "Sync",
        Some(v1::ConnectionRouteKind::DirectPublic) => "Direct",
        None if is_local_env(session, env_id) => "Local",
        None => "Sync",
    }
}

fn mission_status_summary(session: &DesktopSession, mission_id: &str, env_id: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(counts) = session
        .snapshot
        .missions
        .get(mission_id)
        .and_then(|m| m.counts.as_ref())
    {
        if counts.running > 0 {
            parts.push(format!("{} Running", counts.running));
        }
        if counts.waiting > 0 {
            parts.push(format!("{} Waiting", counts.waiting));
        }
        if parts.len() < 2 && counts.needs_you > 0 {
            parts.push(format!("{} Needs you", counts.needs_you));
        }
        if parts.is_empty() && counts.done > 0 {
            parts.push(format!("{} Done", counts.done));
        }
    }
    if !is_local_env(session, env_id) {
        let route_label = route_kind_label(session, env_id);
        if route_label != "Local" {
            parts.push(route_label.to_owned());
        }
    }
    if parts.is_empty() {
        "Idle".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn project_monogram(name: &str) -> String {
    name.chars()
        .find(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "P".to_owned())
}

fn render_folded_rail(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let requests = session.snapshot.open_requests().len();
    let active_mgmt = session.active_management;
    let active_project = session
        .active_mission()
        .map(|m| m.project_id.as_str())
        .filter(|id| !id.is_empty());
    let project_groups = grouped_projects(session, false);

    let mut rail = div()
        .flex()
        .flex_col()
        .items_center()
        .size_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .py(px(10.0))
        .gap(px(8.0))
        .child(
            div()
                .id("folded-brand")
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.0))
                .rounded(px(8.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(brand::pin_block_mark(24.0))
                .tooltip(components::tooltip_with_shortcut(
                    "Expand sidebar",
                    chord("B"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_sidebar(cx))),
        )
        .child(
            div()
                .id("folded-new")
                .flex()
                .items_center()
                .justify_center()
                .size(px(34.0))
                .rounded(px(8.0))
                .bg(theme::TILE)
                .border_1()
                .border_color(theme::LINE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .child(components::icon("plus", 15.0, theme::INK))
                .tooltip(components::tooltip_with_shortcut("New thread", chord("N")))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_new_thread_popover(cx);
                })),
        )
        .child(
            div()
                .id("folded-search")
                .flex()
                .items_center()
                .justify_center()
                .size(px(34.0))
                .rounded(px(8.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("search", 15.0, theme::MUTED))
                .tooltip(components::tooltip_with_shortcut(
                    "Command palette",
                    chord("K"),
                ))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_command_palette(cx))),
        )
        .child(
            div()
                .id("folded-needs")
                .flex()
                .items_center()
                .justify_center()
                .gap(px(2.0))
                .size(px(34.0))
                .rounded(px(8.0))
                .bg(if requests > 0 {
                    theme::STATUS_WARN
                } else {
                    theme::NAV
                })
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(if requests > 0 {
                    components::mono(
                        theme::size::MONO_COUNTER + bump,
                        AgentState::NeedsYou.color(),
                        format!("{requests}"),
                    )
                    .into_any_element()
                } else {
                    components::icon("inbox", 15.0, theme::MUTED).into_any_element()
                })
                .tooltip(components::tooltip_with_shortcut("Needs you", chord("5")))
                .on_click(
                    cx.listener(|s, _: &ClickEvent, _, cx| s.set_tab(PanelTab::NeedsYou, cx)),
                ),
        )
        .child(components::hairline_h().w(px(32.0)));

    if project_groups.is_empty() {
        rail = rail.child(
            div()
                .id("folded-new-project")
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .child(components::icon("folder", 15.0, theme::ACCENT))
                .tooltip(components::text_tooltip("New project"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    onboarding::open_create_project_flow(s, cx);
                })),
        );
    } else {
        for group in project_groups {
            let letter = project_monogram(&group.name);
            let active = active_project == Some(group.id.as_str())
                && active_mgmt.is_none()
                && !session.settings_open;
            let first_mission = group.missions.first().map(|(id, _)| id.clone());
            let mut tile = div()
                .id(SharedString::from(format!("folded-proj-{}", group.id)))
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.0))
                .rounded(px(8.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .text_color(if active { theme::INK } else { theme::MUTED })
                .cursor_pointer()
                .tooltip(components::text_tooltip(group.name))
                .child(letter);
            if active {
                tile = tile.bg(theme::PANEL).child(
                    div()
                        .absolute()
                        .left(px(-12.0))
                        .top(px(8.0))
                        .w(px(2.0))
                        .h(px(20.0))
                        .rounded(px(1.0))
                        .bg(theme::ACCENT),
                );
            } else {
                tile = tile.hover(|s| s.bg(theme::PANEL).text_color(theme::BODY));
            }
            rail = rail.child(tile.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                if let Some(mission_id) = &first_mission {
                    s.select_mission(mission_id.clone(), cx);
                } else {
                    s.open_new_thread_popover(cx);
                }
            })));
        }
    }

    let docs_active = matches!(active_mgmt, Some(ManagementView::Docs));
    let schedules_active = matches!(active_mgmt, Some(ManagementView::Schedules));
    let import_active = session.import_modal_open;
    let settings_active = session.settings_open && active_mgmt.is_none();

    rail = rail.child(div().flex_1()).child(
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .child(
                rail_icon_button("folded-docs", "file-text", docs_active)
                    .tooltip(components::tooltip_with_shortcut("Docs", shift_chord("D")))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        if s.active_management == Some(ManagementView::Docs) {
                            s.open_management(None, cx);
                        } else {
                            s.open_management(Some(ManagementView::Docs), cx);
                        }
                    })),
            )
            .child(
                rail_icon_button("folded-schedules", "clock", schedules_active)
                    .tooltip(components::tooltip_with_shortcut(
                        "Schedules",
                        shift_chord("S"),
                    ))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        if s.active_management == Some(ManagementView::Schedules) {
                            s.open_management(None, cx);
                        } else {
                            s.open_schedules(cx);
                        }
                    })),
            )
            .child(
                rail_icon_button("folded-import", "archive", import_active)
                    .tooltip(components::tooltip_with_shortcut(
                        "Import existing work",
                        shift_chord("I"),
                    ))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.toggle_import_modal(cx);
                    })),
            )
            .child(render_account_avatar_button(
                "folded-account-avatar",
                session,
                cx,
            ))
            .child(
                div()
                    .id("folded-settings")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded(px(8.0))
                    .bg(if settings_active {
                        theme::PANEL
                    } else {
                        theme::NAV
                    })
                    .hover(|s| s.bg(theme::RAISED))
                    .cursor_pointer()
                    .child(components::icon(
                        "settings",
                        15.0,
                        if settings_active {
                            theme::INK
                        } else {
                            theme::MUTED
                        },
                    ))
                    .tooltip(components::tooltip_with_shortcut("Settings", chord(",")))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.open_management(None, cx);
                        s.set_settings_open(true, cx);
                    })),
            ),
    );

    rail.into_any_element()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectGroup {
    pub id: String,
    pub name: String,
    pub host: String,
    pub env_id: String,
    pub missions: Vec<(String, String)>,
}

fn project_label_from_id(project_id: &str) -> String {
    let trimmed = project_id
        .trim()
        .strip_prefix("proj-")
        .or_else(|| project_id.trim().strip_prefix("project-"))
        .unwrap_or(project_id.trim());
    if trimmed.is_empty() {
        return "Workspace".to_owned();
    }
    trimmed
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn group_env_id(
    session: &DesktopSession,
    missions: &[(String, String)],
    fallback_env: &str,
) -> String {
    missions
        .first()
        .and_then(|(id, _)| session.snapshot.missions.get(id))
        .and_then(|m| m.r#ref.as_ref())
        .map(|r| r.environment_id.as_str())
        .filter(|id| !id.is_empty())
        .or_else(|| (!fallback_env.is_empty()).then_some(fallback_env))
        .unwrap_or(session.snapshot.environment_id.as_str())
        .to_owned()
}

/// Groups real projects from live project records and non-archived missions without fixture literals.
pub fn grouped_projects(session: &DesktopSession, active_only: bool) -> Vec<ProjectGroup> {
    let mut project_names: BTreeMap<String, (String, String)> = BTreeMap::new();
    for project in session.all_projects() {
        let Some(id) = project
            .r#ref
            .as_ref()
            .map(|r| r.id.trim())
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let env = project
            .r#ref
            .as_ref()
            .map(|r| r.environment_id.clone())
            .unwrap_or_default();
        let name = if project.name.trim().is_empty() {
            project_label_from_id(id)
        } else {
            project.name.trim().to_owned()
        };
        project_names.insert(id.to_owned(), (name, env));
    }

    let mut missions_by_project: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for pid in project_names.keys() {
        missions_by_project.entry(pid.clone()).or_default();
    }

    for (id, m) in session.snapshot.missions.iter() {
        if m.archived {
            continue;
        }
        if active_only && !mission_is_active(session, id) && id != &session.active_mission_id {
            continue;
        }
        let pid = if m.project_id.trim().is_empty() {
            "workspace".to_owned()
        } else {
            m.project_id.clone()
        };
        project_names
            .entry(pid.clone())
            .or_insert_with(|| (project_label_from_id(&pid), String::new()));
        missions_by_project
            .entry(pid)
            .or_default()
            .push((id.clone(), m.title.clone()));
    }

    let mut groups: Vec<ProjectGroup> = missions_by_project
        .into_iter()
        .filter(|(_, missions)| !active_only || !missions.is_empty())
        .map(|(pid, mut missions)| {
            missions.sort_by(|(a_id, a_title), (b_id, b_title)| {
                (b_id == &session.active_mission_id)
                    .cmp(&(a_id == &session.active_mission_id))
                    .then_with(|| a_title.cmp(b_title))
                    .then_with(|| a_id.cmp(b_id))
            });
            let (name, project_env) = project_names
                .get(&pid)
                .cloned()
                .unwrap_or_else(|| (project_label_from_id(&pid), String::new()));
            let env_id = group_env_id(session, &missions, &project_env);
            let host = if is_local_env(session, &env_id) {
                route_kind_label(session, &env_id).to_owned()
            } else {
                session
                    .snapshot
                    .environments
                    .get(&env_id)
                    .map(|e| e.name.clone())
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| route_kind_label(session, &env_id).to_owned())
            };
            ProjectGroup {
                id: pid,
                name,
                host,
                env_id,
                missions,
            }
        })
        .collect();

    groups.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    groups
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M tok", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

fn format_status_usage(snapshot: &akort_client::StoreSnapshot) -> String {
    if snapshot.usage_samples.is_empty() {
        return "Usage".to_owned();
    }
    let mut input = 0u64;
    let mut cached = 0u64;
    let mut output = 0u64;
    let mut cost_micros = 0u64;
    for sample in snapshot.usage_samples.values() {
        input = input.saturating_add(sample.input_tokens);
        cached = cached.saturating_add(sample.cached_tokens);
        output = output.saturating_add(sample.output_tokens);
        cost_micros = cost_micros.saturating_add(sample.cost_micros.unwrap_or(0));
    }
    let total = input.saturating_add(cached).saturating_add(output);
    if total == 0 && cost_micros == 0 {
        return "Usage".to_owned();
    }
    let cached_pct = if total > 0 {
        ((cached as f64 / total as f64) * 100.0).round() as u32
    } else {
        0
    };
    let cost_usd = cost_micros as f64 / 1_000_000.0;
    format!(
        "{} · {cached_pct}% cached · ${cost_usd:.2}",
        format_compact_tokens(total)
    )
}

fn render_status(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let env_label = snapshot
        .environments
        .get(&snapshot.environment_id)
        .map(|e| e.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Local".to_owned());
    let latency = match snapshot
        .environments
        .get(&snapshot.environment_id)
        .and_then(|e| e.latency_ms)
    {
        Some(ms) if ms > 0 => format!("{ms} ms"),
        _ => "Local".to_owned(),
    };
    let connection_text = if session.dev_mode {
        format!("{env_label} · {latency}")
    } else if latency == "Local" {
        "Connected".to_owned()
    } else {
        format!("Connected · {latency}")
    };
    let size = theme::size::MONO_COUNTER + bump;

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .child(
            div()
                .id("status-env")
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .h(px(22.0))
                .px(px(6.0))
                .rounded(px(5.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("wifi", 13.0, theme::MUTED))
                .child(components::mono(size, theme::MUTED, connection_text))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Environments(EnvTab::Machines)), cx);
                })),
        )
        .child(div().w(px(1.0)).h(px(12.0)).flex_none().bg(theme::LINE))
        .child(
            div()
                .id("status-resources")
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::HAIRLINE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .child(components::icon("cpu", 13.0, theme::MUTED))
                .child(components::mono(size, theme::BODY, "Resources"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.active_details = DetailsSubView::Resources;
                    s.set_tab(PanelTab::Details, cx);
                })),
        );

    if let Some(notice) = &session.status_notice {
        left = left.child(
            div()
                .id("status-notice")
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .cursor_pointer()
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.clear_status_notice(cx)))
                .child(components::mono(size, theme::ACCENT, notice.clone()).truncate()),
        );
    }

    let mut right = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(10.0));

    if let Some(pill) = footer_update_pill(session.update_status()) {
        right = right.child(
            div()
                .id("status-update-pill")
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .h(px(22.0))
                .px(px(8.0))
                .rounded_full()
                .bg(pill.fill)
                .border_1()
                .border_color(pill.color.alpha(0.35))
                .hover(|s| s.border_color(pill.color))
                .cursor_pointer()
                .child(components::icon(pill.icon, 12.0, pill.color))
                .child(components::mono(size, pill.color, pill.label))
                .tooltip(components::text_tooltip("Open Settings → Updates"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    open_update_settings(s, cx);
                })),
        );
    }

    right = right.child(
        div()
            .id("status-usage")
            .flex()
            .items_center()
            .h(px(22.0))
            .px(px(6.0))
            .rounded(px(5.0))
            .hover(|s| s.bg(theme::RAISED))
            .cursor_pointer()
            .child(components::mono(
                size,
                theme::MUTED,
                format_status_usage(snapshot),
            ))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.open_management(Some(ManagementView::Routing(RoutingTab::Usage)), cx);
            })),
    );

    if session.dev_mode {
        right = right.child(
            div()
                .flex()
                .items_center()
                .h(px(20.0))
                .px(px(7.0))
                .rounded(px(5.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::HAIRLINE)
                .child(components::mono(
                    size,
                    theme::TERTIARY,
                    session.backend_label.clone(),
                )),
        );
    }

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .size_full()
        .px(px(12.0))
        .bg(theme::NAV)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .child(right)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_exit_button_copy_matches_context() {
        assert_eq!(
            management_exit_button_copy(ManagementView::Onboarding(OnboardingStep::Connect), true),
            ("arrow-left", "Back to thread")
        );
        assert_eq!(
            management_exit_button_copy(ManagementView::Onboarding(OnboardingStep::Connect), false),
            ("x", "Skip setup")
        );
        assert_eq!(
            management_exit_button_copy(ManagementView::Routing(RoutingTab::Registry), false),
            ("x", "Close")
        );
    }
}
