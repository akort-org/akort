//! Main window: unified 40px chrome, collapsible rail, Coordinator, Control Panel, portrait drawer/splitter, and 34px status strip.

use std::collections::HashSet;

use akort_client::shadow::atlas::{
    ENV_LOCAL, MISSION_IMPORT, MISSION_LIVE, MISSION_SEARCH, MISSION_USAGE, PROJECT_ATLAS,
    PROJECT_BEACON,
};
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, CursorStyle, Entity, FocusHandle,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Subscription, WeakEntity, Window, WindowId, div, prelude::FluentBuilder as _, px,
};

use crate::brand;
use crate::components;
use crate::layout::{
    LayoutMode, LayoutRects, Rect, compute_layout_with_split, mode_for,
    portrait_fraction_from_pointer_y,
};
use crate::local_history::{
    HistoryMessage, HistoryProject, HistoryRequest, HistoryResponse, HistoryThread,
    HistoryWorkspace, SharedHistorySource,
};
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, DetailsSubView, EnvTab, ManagementView,
    PanelTab, RoutingTab, WindowKey,
};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::coordinator::{
    CoordinatorUiState, coordinator_composer_focus_handle, render_coordinator_with_state,
};
use crate::views::shortcuts::{
    DismissState, DismissTarget, DismissTopLayer, NewThread, OpenRoutePicker, OpenSettings,
    PopOutActive, ROOT_KEY_CONTEXT, SwitchTab1, SwitchTab2, SwitchTab3, SwitchTab4, SwitchTab5,
    SwitchTab6, TogglePalette, ToggleSidebar, ZoomIn, ZoomOut, ZoomReset, chord,
    resolve_dismiss_state, shift_chord,
};
use crate::views::{
    agent_chat, details, environments, grid, local, needs_you, onboarding, overlays, placed, plan,
    prs, routing, settings, t3_panels, t3_plan, tree,
};

const PORTRAIT_DRAWER_W: f32 = 260.0;
const HISTORY_TREE_PAGE: usize = 50;
const HISTORY_TREE_PAGES: usize = 8;

#[derive(Default)]
struct ShellUiState {
    pause_menu_open: bool,
    stop_all_armed: bool,
    collapsed_projects: HashSet<String>,
    filter_active_missions: bool,
    history_source: Option<SharedHistorySource>,
    projects: Vec<HistoryProject>,
    project: Option<String>,
    status: String,
    threads: Vec<HistoryThread>,
    threads_more: bool,
    selected: Option<HistoryThread>,
    messages: Vec<HistoryMessage>,
    messages_more: bool,
    project_generation: u64,
    thread_generation: u64,
    message_generation: u64,
    history_error: Option<String>,
    workspace: Option<HistoryWorkspace>,
    workspace_offset: usize,
    workspace_generation: u64,
    workspace_loading: bool,
    workspace_error: bool,
}

impl ShellUiState {
    fn load(&mut self, request: HistoryRequest, cx: &mut Context<Self>) {
        let Some(source) = self.history_source.clone() else {
            return;
        };
        let generation = match &request {
            HistoryRequest::Projects => {
                self.project_generation += 1;
                self.project_generation
            }
            HistoryRequest::Threads { .. } => {
                self.thread_generation += 1;
                self.thread_generation
            }
            HistoryRequest::Messages { .. } => {
                self.message_generation += 1;
                self.message_generation
            }
            HistoryRequest::Workspace { .. } => {
                self.workspace_loading = true;
                self.workspace_error = false;
                self.workspace_generation += 1;
                self.workspace_generation
            }
        };
        if !matches!(request, HistoryRequest::Workspace { .. }) {
            self.history_error = None;
        }
        let background = cx.background_executor().spawn({
            let request = request.clone();
            async move { source.load(request) }
        });
        cx.spawn(async move |this, cx| {
            let result = background.await;
            this.update(cx, |state, cx| {
                let current = match &request {
                    HistoryRequest::Projects => state.project_generation,
                    HistoryRequest::Threads { .. } => state.thread_generation,
                    HistoryRequest::Messages { .. } => state.message_generation,
                    HistoryRequest::Workspace { .. } => state.workspace_generation,
                };
                if current != generation {
                    return;
                }
                match (request, result) {
                    (HistoryRequest::Projects, Ok(HistoryResponse::Projects(rows))) => {
                        state.projects = rows
                    }
                    (
                        HistoryRequest::Threads { offset, .. },
                        Ok(HistoryResponse::Threads { rows, more }),
                    ) => {
                        if offset == 0 {
                            state.threads.clear();
                        }
                        state.threads.extend(rows);
                        state.threads_more = more;
                    }
                    (
                        HistoryRequest::Messages { offset, .. },
                        Ok(HistoryResponse::Messages { rows, more }),
                    ) => {
                        tracing::debug!(count = rows.len(), more, "Loaded T3 transcript page");
                        if offset == 0 {
                            state.messages.clear();
                        }
                        state.messages.extend(rows);
                        state.messages_more = more;
                    }
                    (
                        HistoryRequest::Workspace { thread_id, offset },
                        Ok(HistoryResponse::Workspace(mut workspace)),
                    ) if workspace.selected_id == thread_id => {
                        tracing::debug!(
                            threads = workspace.threads.len(),
                            sections = workspace.sections.len(),
                            more = workspace.more,
                            "Loaded T3 workspace page"
                        );
                        state.workspace_loading = false;
                        state.workspace_offset = offset + HISTORY_TREE_PAGE;
                        if let Some(thread) = workspace.threads.iter().find(|t| t.id == thread_id)
                            && let Some(selected) = &mut state.selected
                        {
                            selected.title.clone_from(&thread.title);
                        }
                        if offset == 0 {
                            state.workspace = Some(workspace);
                        } else if let Some(previous) = &mut state.workspace {
                            previous.more = workspace.more;
                            let mut seen: HashSet<_> =
                                previous.threads.iter().map(|t| t.id.clone()).collect();
                            previous.threads.extend(
                                workspace
                                    .threads
                                    .drain(..)
                                    .filter(|t| seen.insert(t.id.clone())),
                            );
                        }
                    }
                    (HistoryRequest::Workspace { .. }, _) => {
                        state.workspace_loading = false;
                        state.workspace_error = true;
                    }
                    (_, Err(_)) => {
                        state.history_error = Some("Could not load local T3 history.".into())
                    }
                    _ => state.history_error = Some("Unexpected local T3 history response.".into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_threads(&mut self, offset: usize, cx: &mut Context<Self>) {
        if let Some(project_id) = self.project.clone() {
            self.load(
                HistoryRequest::Threads {
                    project_id,
                    status: self.status.clone(),
                    offset,
                },
                cx,
            );
        }
    }

    fn load_messages(&mut self, offset: usize, cx: &mut Context<Self>) {
        if let Some(thread) = &self.selected {
            self.load(
                HistoryRequest::Messages {
                    thread_id: thread.id.clone(),
                    offset,
                },
                cx,
            );
        }
    }

    fn select_history(&mut self, thread: HistoryThread, cx: &mut Context<Self>) {
        self.close_menus();
        self.selected = Some(thread);
        self.messages.clear();
        self.messages_more = false;
        self.workspace = None;
        self.workspace_offset = 0;
        self.load_messages(0, cx);
        self.load_workspace(cx);
        cx.notify();
    }

    fn load_workspace(&mut self, cx: &mut Context<Self>) {
        if let Some(thread) = &self.selected {
            self.load(
                HistoryRequest::Workspace {
                    thread_id: thread.id.clone(),
                    offset: self.workspace_offset,
                },
                cx,
            );
        }
    }

    fn leave_history(&mut self, cx: &mut Context<Self>) {
        self.selected = None;
        self.workspace = None;
        self.message_generation += 1;
        self.workspace_generation += 1;
        cx.notify();
    }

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
        Self::new_with_history(session, None, None, window, cx)
    }

    pub fn new_with_history(
        session: Entity<DesktopSession>,
        history_source: Option<std::sync::Arc<dyn crate::local_history::HistorySource>>,
        initial_history_thread: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let shell_ui = cx.new(|_| ShellUiState {
            history_source: history_source.clone(),
            status: "root".into(),
            project: Some(String::new()),
            ..Default::default()
        });
        shell_ui.update(cx, |state, cx| {
            state.load(HistoryRequest::Projects, cx);
            state.load_threads(0, cx);
            if let Some(id) = initial_history_thread {
                state.select_history(
                    HistoryThread {
                        id,
                        title: "T3 thread".into(),
                    },
                    cx,
                );
            }
        });
        let coordinator_ui = cx.new(|_| CoordinatorUiState::default());
        let observe_session = cx.observe(&session, |_, _, cx| cx.notify());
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
        session.update(cx, |s, _| {
            s.main_window_id = Some(main_window_id);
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
            cx.notify();
        });
        self.palette_was_open = false;
        self.restore_prior_focus(window, cx);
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
            self.save_prior_focus(window, cx);
            self.session.update(cx, |session, cx| {
                session.command_palette_open = true;
                cx.notify();
            });
            self.palette_was_open = true;
            self.palette_focus.focus(window, cx);
            cx.notify();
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
        let target = resolve_dismiss_state(&state);
        if matches!(
            target,
            None | Some(DismissTarget::FocusedSubtree | DismissTarget::SelectedAgent)
        ) && self.shell_ui.read(cx).selected.is_some()
            && self.session.read(cx).active_tab == PanelTab::Plan
            && t3_plan::clear_selection_for_escape(window, cx)
        {
            return;
        }
        match target {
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
        if self.shell_ui.read(cx).selected.is_some() {
            return;
        }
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

    fn handle_zoom_reset(&mut self, _: &ZoomReset, window: &mut Window, cx: &mut Context<Self>) {
        if self.shell_ui.read(cx).selected.is_some()
            && self.session.read(cx).active_tab == PanelTab::Plan
            && t3_plan::zoom_reset(window, cx)
        {
            return;
        }
        self.session.update(cx, |s, cx| {
            s.tree_camera_custom = false;
            s.tree_pan = (0.0, 0.0);
            s.tree_zoom = 1.0;
            cx.notify();
        });
    }

    fn handle_zoom_in(&mut self, _: &ZoomIn, window: &mut Window, cx: &mut Context<Self>) {
        if self.shell_ui.read(cx).selected.is_some()
            && self.session.read(cx).active_tab == PanelTab::Plan
            && t3_plan::zoom_in(window, cx)
        {
            return;
        }
        self.session.update(cx, |s, cx| {
            s.tree_zoom = (s.tree_zoom * 1.15).clamp(0.15, 1.5);
            s.tree_camera_custom = true;
            cx.notify();
        });
    }

    fn handle_zoom_out(&mut self, _: &ZoomOut, window: &mut Window, cx: &mut Context<Self>) {
        if self.shell_ui.read(cx).selected.is_some()
            && self.session.read(cx).active_tab == PanelTab::Plan
            && t3_plan::zoom_out(window, cx)
        {
            return;
        }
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

    fn handle_context_menu_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_id = window.window_handle().window_id();
        if !self
            .session
            .read(cx)
            .context_menu
            .as_ref()
            .is_some_and(|m| m.matches_window(window_id, true))
        {
            return;
        }
        let handled = self.session.update(cx, |session, cx| {
            overlays::handle_context_menu_key_for_window(session, event, true, window, cx)
        });
        if handled {
            cx.stop_propagation();
        }
    }

    fn handle_shifted_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shell_ui.read(cx).selected.is_some() {
            return;
        }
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
            .on_action(cx.listener(Self::handle_zoom_reset))
            .on_action(cx.listener(Self::handle_zoom_in))
            .on_action(cx.listener(Self::handle_zoom_out))
            .capture_key_down(cx.listener(Self::handle_context_menu_key_down))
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
            };
            let area = management_area(layout);
            root = root.child(placed(area).child(body));
        }
        None => {
            root = root
                .child(placed(layout.coordinator).child(
                    if let Some(ui) = shell_ui.filter(|ui| ui.read(cx).selected.is_some()) {
                        render_history_messages(ui, cx)
                    } else {
                        render_coordinator_with_state(session, layout, coordinator_ui, cx)
                    },
                ))
                .child(placed(layout.panel).child(render_panel(session, layout, shell_ui, cx)));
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
    shell_ui: Option<&Entity<ShellUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if session.settings_open {
        return settings::render_settings(session, layout, cx);
    }
    if let Some(ui) = shell_ui.filter(|ui| ui.read(cx).selected.is_some()) {
        return render_history_panel(session, layout, ui, cx);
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

fn render_history_panel(
    session: &DesktopSession,
    layout: &LayoutRects,
    ui: &Entity<ShellUiState>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = ui.read(cx);
    let bump = layout.type_bump;
    let tab = session.active_tab;
    let canvas = !session.tree_outline_mode;
    let loading = state.workspace_loading;
    let failed = state.workspace_error;
    let workspace = state.workspace.clone();
    let may_load = workspace.as_ref().is_some_and(|w| w.more);
    let at_limit = state.workspace_offset >= HISTORY_TREE_PAGE * HISTORY_TREE_PAGES;
    let target = ui.clone();
    let body = match &workspace {
        Some(workspace) => t3_panels::render(
            workspace,
            std::sync::Arc::new(move |id, cx| {
                target.update(cx, |state, cx| {
                    let title = state
                        .workspace
                        .as_ref()
                        .and_then(|w| w.threads.iter().find(|t| t.id == id))
                        .map_or_else(|| "T3 thread".into(), |t| t.title.clone());
                    state.select_history(HistoryThread { id, title }, cx);
                });
            }),
            session,
            layout,
            cx,
        ),
        None => crate::views::placeholder(
            "T3 history",
            if failed {
                "Could not load the thread workspace."
            } else {
                "Loading thread workspace…"
            },
            bump,
        ),
    };
    let hierarchy = matches!(tab, PanelTab::Tree | PanelTab::Grid);
    let mut bar = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(4.0));
    if tab == PanelTab::Tree {
        for (id, title, outline) in [
            ("t3-canvas", "Canvas", false),
            ("t3-outline", "Outline", true),
        ] {
            bar = bar.child(
                div()
                    .id(id)
                    .cursor_pointer()
                    .px(px(6.0))
                    .bg(if outline == !canvas {
                        theme::CARD_EDGE
                    } else {
                        theme::PANEL
                    })
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::BODY,
                        title,
                    ))
                    .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                        session.tree_outline_mode = outline;
                        cx.notify();
                    })),
            );
        }
    }
    if failed || hierarchy && may_load && !at_limit {
        let target = ui.clone();
        bar = bar.child(
            div()
                .id("t3-workspace-more")
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::ACCENT,
                    if loading {
                        "Loading…"
                    } else if failed {
                        "Retry"
                    } else {
                        "Load more threads"
                    },
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    target.update(cx, |state, cx| {
                        if !state.workspace_loading {
                            state.load_workspace(cx);
                            cx.notify();
                        }
                    });
                })),
        );
    } else if hierarchy && may_load {
        bar = bar.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Thread display limit reached",
        ));
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::BG)
        .when(
            tab == PanelTab::Tree || failed || (hierarchy && may_load),
            |el| el.child(bar),
        )
        .child(div().flex_1().min_h_0().child(body))
        .into_any_element()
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
            .child(components::icon("arrow-left", 13.0, theme::MUTED))
            .child("Back to thread")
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

    let history = shell_ui
        .map(|ui| ui.read(cx))
        .filter(|state| state.selected.is_some());
    let mission = if history.is_some() {
        "Local T3 history"
    } else {
        session
            .active_mission()
            .map_or("Live courier tracking", |m| m.title.as_str())
    }
    .to_owned();
    let paused = session.is_paused();
    let requests = match history {
        Some(state) => state.workspace.as_ref().map_or(0, |workspace| {
            workspace
                .sections
                .iter()
                .filter(|s| s.kind == "needs")
                .map(|s| s.rows.len())
                .sum()
        }),
        None => session.snapshot.open_requests().len(),
    };
    let stage_label = "Build · 4/6";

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

    left = left.child(mission_el);
    if history.is_none() {
        left = left.child(stage_pill).child(split_pause);
    }

    if paused && history.is_none() {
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
                .child("Paused · 6 checkpoints saved"),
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
    if history.is_none()
        && session.inline_agent.is_none()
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
    }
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

    let menu_x = if layout.mode == LayoutMode::Portrait {
        180.0
    } else {
        240.0
    };
    let menu_h = if stop_armed { 166.0 } else { 126.0 };
    let ui_pause = shell_ui.clone();
    let ui_resume = shell_ui.clone();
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
        )
        .child(components::hairline_h().my(px(4.0)))
        .child(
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

fn render_history_projects(
    ui: &Entity<ShellUiState>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = ui.read(cx);
    if state.history_source.is_none() {
        return div().into_any_element();
    }
    let mut projects = vec![HistoryProject {
        id: String::new(),
        title: "All projects".into(),
    }];
    projects.extend(state.projects.clone());
    let selected_project = state.project.clone();
    let status = state.status.clone();
    let threads = state.threads.clone();
    let more = state.threads_more;
    let selected_thread = state.selected.as_ref().map(|thread| thread.id.clone());
    let error = state.history_error.clone();
    let mut list = div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .px(px(10.0))
        .child(components::section_label("LOCAL T3 HISTORY"));
    if let Some(error) = error {
        list = list.child(components::text(
            theme::size::CHROME_SMALL,
            theme::MUTED,
            error,
        ));
    }
    for project in projects {
        let project_id = project.id.clone();
        let selected = selected_project.as_ref() == Some(&project.id);
        let target = ui.clone();
        list = list.child(
            div()
                .id(SharedString::from(format!(
                    "history-project-{}",
                    project.id
                )))
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme::PANEL))
                .child(
                    components::text(
                        theme::size::CHROME,
                        if selected { theme::INK } else { theme::BODY },
                        project.title,
                    )
                    .truncate(),
                )
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    target.update(cx, |state, cx| {
                        state.project = Some(project_id.clone());
                        state.threads.clear();
                        state.threads_more = false;
                        state.load_threads(0, cx);
                        cx.notify();
                    });
                })),
        );
        if selected {
            let mut filters = div().flex().gap(px(4.0));
            for (key, label) in [
                ("root", "Root"),
                ("delegated", "Delegated"),
                ("archived", "Archived"),
            ] {
                let target = ui.clone();
                filters = filters.child(
                    div()
                        .id(SharedString::from(format!("history-filter-{key}")))
                        .px(px(4.0))
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .bg(if status == key {
                            theme::PANEL
                        } else {
                            theme::NAV
                        })
                        .child(components::text(
                            theme::size::CHROME_SMALL,
                            theme::BODY,
                            label,
                        ))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            target.update(cx, |state, cx| {
                                state.status = key.into();
                                state.threads.clear();
                                state.threads_more = false;
                                state.load_threads(0, cx);
                                cx.notify();
                            });
                        })),
                );
            }
            list = list.child(filters);
            for thread in &threads {
                let target = ui.clone();
                let thread = thread.clone();
                let active = selected_thread.as_ref() == Some(&thread.id);
                list = list.child(
                    div()
                        .id(SharedString::from(format!("history-thread-{}", thread.id)))
                        .pl(px(12.0))
                        .pr(px(4.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .bg(if active { theme::PANEL } else { theme::NAV })
                        .hover(|s| s.bg(theme::PANEL))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL,
                                theme::BODY,
                                thread.title.clone(),
                            )
                            .truncate(),
                        )
                        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                            target.update(cx, |state, cx| {
                                state.select_history(thread.clone(), cx);
                            });
                            session.open_management(None, cx);
                            session.set_settings_open(false, cx);
                            session.set_drawer_open(false, cx);
                        })),
                );
            }
            if more {
                let target = ui.clone();
                list = list.child(
                    div()
                        .id("history-more-threads")
                        .px(px(12.0))
                        .py(px(4.0))
                        .cursor_pointer()
                        .child(components::text(
                            theme::size::CHROME_SMALL,
                            theme::ACCENT,
                            "Load more threads",
                        ))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            target.update(cx, |state, cx| {
                                let offset = state.threads.len();
                                state.threads_more = false;
                                state.load_threads(offset, cx);
                                cx.notify();
                            });
                        })),
                );
            }
        }
    }
    list.into_any_element()
}

fn render_history_messages(
    ui: &Entity<ShellUiState>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = ui.read(cx);
    let title = state
        .selected
        .as_ref()
        .map(|thread| thread.title.clone())
        .unwrap_or_default();
    let messages = state.messages.clone();
    let more = state.messages_more;
    let error = state.history_error.clone();
    let back = ui.clone();
    let mut content = div()
        .id("history-messages-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(16.0));
    if let Some(error) = error {
        content = content.child(components::text(theme::size::CHROME, theme::MUTED, error));
    }
    for message in messages {
        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    components::text(theme::size::CHROME_SMALL, theme::ACCENT, message.role)
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::text(
                    theme::size::CHROME,
                    theme::BODY,
                    message.text,
                )),
        );
    }
    if more {
        let target = ui.clone();
        content = content.child(
            div()
                .id("history-more-messages")
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME,
                    theme::ACCENT,
                    "Load more messages",
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    target.update(cx, |state, cx| {
                        let offset = state.messages.len();
                        state.messages_more = false;
                        state.load_messages(offset, cx);
                        cx.notify();
                    });
                })),
        );
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::BG)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .p(px(12.0))
                .border_b_1()
                .border_color(theme::HAIRLINE)
                .child(
                    div()
                        .id("history-back")
                        .cursor_pointer()
                        .child(components::text(theme::size::CHROME, theme::ACCENT, "Back"))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            back.update(cx, |state, cx| state.leave_history(cx));
                        })),
                )
                .child(components::text(theme::size::CHROME, theme::INK, title).truncate()),
        )
        .child(content)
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
        );

    let project_groups = grouped_missions(session, filter_active);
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
                let history_ui = shell_ui.cloned();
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
                            if let Some(ui) = &history_ui {
                                ui.update(cx, |state, cx| state.leave_history(cx));
                            }
                            s.select_mission(id.clone(), cx);
                        })),
                );
            }
        }
        projects_list = projects_list.child(section);
    }

    if let Some(ui) = shell_ui {
        projects_list = projects_list.child(render_history_projects(ui, cx));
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
        None if env_id == ENV_LOCAL => "Local",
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
    if env_id != ENV_LOCAL {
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
        .unwrap_or(PROJECT_ATLAS);

    let monograms = [
        ("A", "Atlas", PROJECT_ATLAS, MISSION_LIVE),
        ("B", "Beacon", PROJECT_BEACON, MISSION_USAGE),
    ];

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

    for (letter, project_name, project_id, mission_id) in monograms {
        let active =
            active_project == project_id && active_mgmt.is_none() && !session.settings_open;
        let target_mission = mission_id.to_owned();
        let mut tile = div()
            .id(SharedString::from(format!("folded-proj-{letter}")))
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
            .tooltip(components::text_tooltip(project_name))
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
            s.select_mission(target_mission.clone(), cx);
        })));
    }

    let settings_active = session.settings_open && active_mgmt.is_none();

    rail = rail.child(div().flex_1()).child(
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.0))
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

struct ProjectGroup {
    name: String,
    host: String,
    env_id: String,
    missions: Vec<(String, String)>,
}

fn group_env_id(session: &DesktopSession, missions: &[(String, String)]) -> String {
    missions
        .first()
        .and_then(|(id, _)| session.snapshot.missions.get(id))
        .and_then(|m| m.r#ref.as_ref())
        .map(|r| r.environment_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(ENV_LOCAL)
        .to_owned()
}

fn grouped_missions(session: &DesktopSession, active_only: bool) -> Vec<ProjectGroup> {
    let mut atlas = Vec::new();
    let mut beacon = Vec::new();
    let mut other = Vec::new();

    let preferred_order = [MISSION_LIVE, MISSION_SEARCH, MISSION_IMPORT, MISSION_USAGE];
    for id in preferred_order {
        if let Some(m) = session.snapshot.missions.get(id)
            && !m.archived
            && (!active_only || mission_is_active(session, id) || id == session.active_mission_id)
        {
            let entry = (id.to_owned(), m.title.clone());
            match m.project_id.as_str() {
                PROJECT_ATLAS => atlas.push(entry),
                PROJECT_BEACON => beacon.push(entry),
                _ => other.push(entry),
            }
        }
    }
    for (id, m) in session.snapshot.missions.iter() {
        if m.archived || preferred_order.contains(&id.as_str()) {
            continue;
        }
        if active_only && !mission_is_active(session, id) && id != &session.active_mission_id {
            continue;
        }
        let entry = (id.clone(), m.title.clone());
        match m.project_id.as_str() {
            PROJECT_ATLAS => atlas.push(entry),
            PROJECT_BEACON => beacon.push(entry),
            _ => other.push(entry),
        }
    }

    let mut groups = Vec::new();
    if !atlas.is_empty() {
        let env_id = group_env_id(session, &atlas);
        let host = route_kind_label(session, &env_id).to_owned();
        groups.push(ProjectGroup {
            name: "Atlas".to_owned(),
            host,
            env_id,
            missions: atlas,
        });
    }
    if !beacon.is_empty() {
        let env_id = group_env_id(session, &beacon);
        let host = session
            .snapshot
            .environments
            .get(&env_id)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| route_kind_label(session, &env_id).to_owned());
        groups.push(ProjectGroup {
            name: "Beacon".to_owned(),
            host,
            env_id,
            missions: beacon,
        });
    }
    if !other.is_empty() {
        let env_id = group_env_id(session, &other);
        let host = route_kind_label(session, &env_id).to_owned();
        groups.push(ProjectGroup {
            name: "Other".to_owned(),
            host,
            env_id,
            missions: other,
        });
    }
    groups
}

fn render_status(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let env_label = if snapshot.environment_id == ENV_LOCAL {
        "Local".to_owned()
    } else {
        snapshot
            .environments
            .get(&snapshot.environment_id)
            .map_or_else(|| snapshot.environment_id.clone(), |e| e.name.clone())
    };
    let latency = match snapshot
        .environments
        .get(&snapshot.environment_id)
        .and_then(|e| e.latency_ms)
    {
        Some(0) | None => "12 ms".to_owned(),
        Some(ms) => format!("{ms} ms"),
    };
    let connection_text = if session.dev_mode {
        format!("{env_label} · {latency}")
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
        .gap(px(10.0))
        .child(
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
                    "1.24M tok · 86% cached · $8.42",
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
