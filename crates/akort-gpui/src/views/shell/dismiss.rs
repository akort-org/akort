//! Escape: unwinds the top layer of the main window.

use gpui::{Context, Window};

use crate::views::overlays;
use crate::views::shortcuts::{
    DismissState, DismissTarget, DismissTopLayer, resolve_dismiss_state,
};

use super::RootView;

impl RootView {
    pub(super) fn handle_dismiss_top_layer(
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
                project_settings_open: s.project_settings_project_id.is_some(),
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
            Some(DismissTarget::ProjectSettings) => {
                self.session
                    .update(cx, |s, cx| s.close_project_settings(cx));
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
}
