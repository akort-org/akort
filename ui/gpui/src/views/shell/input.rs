//! Root key actions and captured key handling.

use gpui::{Context, KeyDownEvent, Window};

use crate::views::overlays;
use akort_ui_chat::agent_chat;
use akort_ui_chat::coordinator::coordinator_composer_focus_handle;
use akort_ui_design::design_inspector::open;
use akort_ui_kit::layout::{LayoutMode, mode_for};
use akort_ui_kit::shortcuts::{
    NewThread, OpenRoutePicker, OpenSettings, PopOutActive, QuoteSelection, SwitchTab1, SwitchTab2,
    SwitchTab3, SwitchTab4, SwitchTab5, SwitchTab6, TogglePalette, TogglePanel, ToggleSidebar,
    ZoomIn, ZoomOut, ZoomReset,
};
use akort_ui_kit::text_input::{TextInputConfig, input_for};
use akort_ui_session::composer::inputs;
use akort_ui_session::session::{DesktopSession, ManagementView, PanelTab, WindowKey};
use akort_ui_settings::settings::{search, search_field};

use super::chrome::panel_toggle_available;
use super::{DOCS_SEARCH_INPUT_KEY, RootView, ShellRegion, layout_for, stop};

/// Whether the thread page is open, not a page that replaces it.
fn shows_thread(session: &DesktopSession) -> bool {
    !session.full_page_open() && session.active_mission().is_some()
}

impl RootView {
    /// Whether a layer lies over the page, so that no shortcut may move the focus there.
    fn is_page_covered(&self, cx: &Context<Self>) -> bool {
        self.layers.page_cover(self.session.read(cx), cx).is_some()
    }

    pub(super) fn restore_prior_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.prior_focus.take() {
            prev.focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }

    pub(super) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| {
            session.command_palette_open = false;
            session.command_palette_query.clear();
            session.reset_palette_search_state();
            cx.notify();
        });
        match self.page_overlay(window, cx) {
            Some(overlay) => self.focus_overlay(overlay, window, cx),
            None => {
                self.focused_overlay = None;
                self.restore_prior_focus(window, cx);
            }
        }
        cx.notify();
    }

    fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focused_overlay.is_none() {
            self.prior_focus = window.focused(cx);
        }
        self.session.update(cx, |session, cx| {
            session.command_palette_open = true;
            session.schedule_palette_search(cx);
            cx.notify();
        });
        if let Some(overlay) = self.page_overlay(window, cx) {
            self.focus_overlay(overlay, window, cx);
        }
        cx.notify();
    }

    pub(super) fn handle_toggle_palette(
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

    pub(super) fn handle_toggle_sidebar(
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

    pub(super) fn handle_toggle_panel(
        &mut self,
        _: &TogglePanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewport = window.viewport_size();
        self.session.update(cx, |session, cx| {
            let layout = layout_for(
                session,
                f32::from(viewport.width),
                f32::from(viewport.height),
            );
            if panel_toggle_available(session, &layout) {
                session.toggle_panel(cx);
            }
        });
    }

    pub(super) fn handle_new_thread(
        &mut self,
        _: &NewThread,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn handle_open_route_picker(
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

    pub(super) fn handle_open_settings(
        &mut self,
        _: &OpenSettings,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.shell_ui.update(cx, |ui, cx| {
            if ui.close_menus() {
                cx.notify();
            }
        });
        self.session.update(cx, |s, cx| {
            s.reopen_settings(cx);
        });
    }

    pub(super) fn handle_pop_out_active(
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

    pub(super) fn handle_quote_selection(
        &mut self,
        _: &QuoteSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The quote takes the keyboard to a composer, which a layer over the page would hide.
        if self.is_page_covered(cx) {
            return;
        }
        if agent_chat::quote_active_assistant_selection(window, cx) {
            self.session.update(cx, |_, cx| cx.notify());
        }
    }

    pub(super) fn handle_zoom_reset(
        &mut self,
        _: &ZoomReset,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session.update(cx, |s, cx| {
            s.tree_camera_custom = false;
            s.tree_pan = (0.0, 0.0);
            s.tree_zoom = 1.0;
            cx.notify();
        });
    }

    pub(super) fn handle_zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |s, cx| {
            s.tree_zoom = (s.tree_zoom * 1.15).clamp(0.15, 1.5);
            s.tree_camera_custom = true;
            cx.notify();
        });
    }

    pub(super) fn handle_zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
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
                session.set_panel_collapsed(false, cx);
                session.back_to_tree(cx);
            } else {
                session.set_tab(tab, cx);
            }
        });
    }

    pub(super) fn handle_switch_tab_1(
        &mut self,
        _: &SwitchTab1,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(0, cx);
    }

    pub(super) fn handle_switch_tab_2(
        &mut self,
        _: &SwitchTab2,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(1, cx);
    }

    pub(super) fn handle_switch_tab_3(
        &mut self,
        _: &SwitchTab3,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(2, cx);
    }

    pub(super) fn handle_switch_tab_4(
        &mut self,
        _: &SwitchTab4,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(3, cx);
    }

    pub(super) fn handle_switch_tab_5(
        &mut self,
        _: &SwitchTab5,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(4, cx);
    }

    pub(super) fn handle_switch_tab_6(
        &mut self,
        _: &SwitchTab6,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(5, cx);
    }

    fn cycle_region(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        let include_coordinator = !self.session.read(cx).full_page_open();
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

    /// A plain slash, also where the layout needs Shift for it, that no field or overlay is taking.
    fn is_settings_search_key(
        &self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        let ks = &event.keystroke;
        let slash = ks.key == "/" || ks.key_char.as_deref() == Some("/");
        let session = self.session.read(cx);
        slash
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && session.settings_open
            && !self.is_page_covered(cx)
            && !akort_ui_kit::text_input::is_any_text_input_focused(window, cx)
    }

    /// Brings the field on screen first: it lives in the drawer in portrait and is hidden in a folded rail.
    fn open_settings_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = window.viewport_size();
        let portrait =
            mode_for(f32::from(viewport.width), f32::from(viewport.height)) == LayoutMode::Portrait;
        self.session.update(cx, |session, cx| {
            if portrait {
                session.set_drawer_open(true, cx);
            } else {
                search_field::unfold(session, cx);
            }
        });
        search_field::focus_search(window, cx);
    }

    /// The keys that move through results also work after a click beside them took the field's focus.
    fn handle_results_key(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let ks = &event.keystroke;
        let session = self.session.read(cx);
        if ks.modifiers.modified()
            || !session.settings_searching()
            || self.is_page_covered(cx)
            || akort_ui_kit::text_input::is_any_text_input_focused(window, cx)
        {
            return false;
        }
        self.session.update(cx, |s, cx| {
            match ks.key.as_str() {
                "up" => search::move_selection(s, -1, cx),
                "down" => search::move_selection(s, 1, cx),
                "enter" => search::open_selected(s, cx),
                _ => return false,
            }
            true
        })
    }

    pub(super) fn handle_capture_key_down(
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
            && !self.is_page_covered(cx)
        {
            self.cycle_region(ks.modifiers.shift, window, cx);
            cx.stop_propagation();
            return;
        }
        if self.is_settings_search_key(event, window, cx) {
            self.open_settings_search(window, cx);
            cx.stop_propagation();
            return;
        }
        if self.handle_results_key(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        let primary = ks.modifiers.control || ks.modifiers.platform;
        if !primary || ks.modifiers.alt {
            return;
        }
        if ks.modifiers.shift {
            match ks.key.as_str() {
                "a" => {
                    let onboarding = matches!(
                        self.session.read(cx).visible_management(),
                        Some(ManagementView::Onboarding(_))
                    );
                    if !onboarding {
                        if !event.is_held {
                            self.shell_ui.update(cx, |ui, cx| {
                                if ui.close_menus() {
                                    cx.notify();
                                }
                            });
                            self.session.update(cx, |s, cx| s.toggle_command_center(cx));
                        }
                        cx.stop_propagation();
                    }
                }
                "b" => {
                    if !event.is_held && !self.is_page_covered(cx) {
                        self.session.update(cx, |s, cx| {
                            if shows_thread(s) {
                                s.go_back(Some(window_id), cx);
                            }
                        });
                    }
                    cx.stop_propagation();
                }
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
                        .update(cx, |s, cx| open::open_design_inspector(s, None, cx));
                    cx.stop_propagation();
                }
                _ => {}
            }
        } else if ks.key.eq_ignore_ascii_case("c")
            && (!akort_ui_kit::text_input::is_any_text_input_focused(window, cx)
                || (inputs::is_any_composer_focused(window, cx)
                    && !inputs::is_any_composer_selecting(window, cx)))
            && agent_chat::selectable_text::copy_active_selection(cx)
        {
            cx.stop_propagation();
        } else if ks.key == "f" {
            let session = self.session.read(cx);
            let in_docs = session.active_management == Some(ManagementView::Docs);
            if in_docs && self.is_page_covered(cx) {
                // The field is below that layer.
                cx.stop_propagation();
            } else if in_docs {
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

    pub(super) fn handle_shifted_key_down(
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
                if self.is_page_covered(cx) {
                    return;
                }
                let shell_ui = self.shell_ui.clone();
                self.session.update(cx, |session, cx| {
                    if shows_thread(session) {
                        stop::arm_open_thread(session, &shell_ui, cx);
                    }
                });
            }
            _ => {}
        }
    }
}
