//! Layers over the main window: which one is on top, and what Escape does to it.

use gpui::Context;

use super::DesktopSession;
use akort_ui_kit::shortcuts::{DismissState, DismissTarget, resolve_dismiss_state};

impl DesktopSession {
    /// The layer Escape unwinds next; thread state counts only while the thread is on screen.
    pub fn top_dismiss_target(&self, shell_dropdown_open: bool) -> Option<DismissTarget> {
        resolve_dismiss_state(&self.dismiss_state(shell_dropdown_open))
    }

    fn dismiss_state(&self, shell_dropdown_open: bool) -> DismissState {
        let thread_visible = !self.full_page_open();
        DismissState {
            settings_search_active: self.settings_open && !self.settings_query.is_empty(),
            context_menu_open: self.context_menu_owned_by_main_window(),
            account_popover_open: self.account_popover_open,
            new_thread_popover_open: self.new_thread_popover_open,
            route_picker_open: self.route_picker_open,
            command_palette_open: self.command_palette_open,
            import_modal_open: self.import_modal_open,
            action_prompt_modal_open: self.active_action_prompt_modal().is_some(),
            command_center_drawer_open: self.center.drawer_open,
            shell_dropdown_open,
            recovery_drawer_open: self.recovery_drawer_takes_escape(),
            queue_editor_open: self.queue_editor_open && thread_visible,
            drawer_open: self.drawer_open,
            settings_menu_open: self.full_page_open() && self.settings_menu.is_some(),
            settings_open: self.settings_open,
            management_open: self.active_management.is_some(),
            inline_agent_open: self.inline_agent.is_some() && thread_visible,
            focused_subtree_active: self.tree_focused_subtree.is_some() && thread_visible,
            selected_agent_active: self.selected_agent_id.is_some() && thread_visible,
        }
    }

    /// The overlay that covers the page and owns the keyboard, if any.
    pub fn top_overlay(&self) -> Option<DismissTarget> {
        resolve_dismiss_state(&self.dismiss_state(false)).filter(|target| target.covers_page())
    }

    /// True when an overlay owned by the main window should suppress main-window primary CTAs.
    pub fn main_window_overlay_open(&self) -> bool {
        self.top_overlay().is_some()
    }

    /// Closes one layer of session state. The caller closes what views own: the dropdown, a page inside a setup step, the settings sidebar unfolded for a search.
    pub fn dismiss_layer(&mut self, target: DismissTarget, cx: &mut Context<Self>) {
        match target {
            DismissTarget::SettingsSearch => self.clear_settings_query(cx),
            DismissTarget::ContextMenu => self.clear_main_window_context_menu(),
            DismissTarget::AccountPopover => self.close_account_popover(cx),
            DismissTarget::NewThreadPopover => self.close_new_thread_popover(cx),
            DismissTarget::RoutePicker => {
                self.route_picker_open = false;
                self.route_picker_target_agent = None;
            }
            DismissTarget::CommandPalette => {
                self.command_palette_open = false;
                self.command_palette_query.clear();
                self.reset_palette_search_state();
            }
            DismissTarget::ImportModal => self.close_import_modal(cx),
            DismissTarget::ActionPromptModal => {
                self.dismiss_active_action_prompt_modal(cx);
            }
            DismissTarget::CommandCenterDrawer => self.center.drawer_open = false,
            DismissTarget::ShellDropdown => {}
            DismissTarget::RecoveryDrawer => self.close_recovery_drawer(cx),
            DismissTarget::QueueEditor => self.queue_editor_open = false,
            DismissTarget::SidebarDrawer => self.set_drawer_open(false, cx),
            DismissTarget::SettingsMenu => self.settings_menu = None,
            DismissTarget::Settings => self.close_settings(cx),
            DismissTarget::ManagementView => self.open_management(None, cx),
            DismissTarget::InlineAgent => self.back_to_tree(cx),
            DismissTarget::FocusedSubtree => self.tree_focused_subtree = None,
            DismissTarget::SelectedAgent => self.select_agent(None, cx),
        }
        cx.notify();
    }
}
