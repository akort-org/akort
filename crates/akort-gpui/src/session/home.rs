//! Home and Control Panel visibility: which full-width page, if any, replaces the thread.

use gpui::Context;

use super::{DesktopSession, ManagementView, PanelTab, SettingsTab};
use crate::v1;

#[cfg(test)]
thread_local! {
    pub(crate) static OWNER_REQUEST_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl DesktopSession {
    /// The management page on screen: the open one, or Home when there is no thread to show.
    pub fn visible_management(&self) -> Option<ManagementView> {
        self.active_management
            .or_else(|| self.lands_on_home().then_some(ManagementView::Home))
    }

    fn lands_on_home(&self) -> bool {
        !self.settings_open
            && !self.threadless_tab_open
            && self.inline_agent.is_none()
            && self.active_mission().is_none()
    }

    /// True when a management page or Settings replaces Coordinator + panel.
    pub fn full_page_open(&self) -> bool {
        self.settings_open || self.visible_management().is_some()
    }

    /// True while typing on Home reaches Home: it is on screen and nothing covers it.
    pub fn home_owns_input(&self) -> bool {
        self.visible_management() == Some(ManagementView::Home) && !self.main_window_overlay_open()
    }

    pub fn open_home(&mut self, cx: &mut Context<Self>) {
        self.clear_main_window_context_menu();
        self.account_popover_open = false;
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
        self.clear_project_settings_state(cx);
        self.route_picker_open = false;
        self.route_picker_target_agent = None;
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.import_modal_open = false;
        self.open_management(Some(ManagementView::Home), cx);
        if !self.projects_loaded {
            self.refresh_projects(cx);
        }
    }

    /// Hides or restores the landscape Control Panel; portrait layouts ignore it.
    pub fn set_panel_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        if self.panel_collapsed != collapsed {
            self.panel_collapsed = collapsed;
            cx.notify();
        }
    }

    pub fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        self.set_panel_collapsed(!self.panel_collapsed, cx);
    }

    /// Open owner requests for presentation; empty in the `w2-home-zero` capture.
    pub fn owner_requests(&self) -> Vec<&v1::OwnerRequest> {
        #[cfg(test)]
        OWNER_REQUEST_READS.with(|reads| reads.set(reads.get() + 1));
        if self.capture_home_zero {
            return Vec::new();
        }
        self.snapshot.open_requests()
    }

    pub(super) fn reset_page_state(&mut self) {
        self.capture_home_zero = false;
        self.capture_design_inspector = false;
        self.panel_collapsed = false;
        self.threadless_tab_open = false;
    }

    /// Board state for the page stems; every other stem is a plain Tree board.
    pub(super) fn apply_page_stem(&mut self, stem: &str) -> (PanelTab, Option<ManagementView>) {
        let management = match stem {
            "w2-home" => ManagementView::Home,
            "w2-home-zero" => {
                self.capture_home_zero = true;
                ManagementView::Home
            }
            "w2-schedules" => ManagementView::Schedules,
            "w2-docs" => ManagementView::Docs,
            "w2-thread-focus" => {
                self.dev_mode = false;
                self.panel_collapsed = true;
                return (PanelTab::Tree, None);
            }
            "w2-settings" => {
                self.dev_mode = false;
                self.settings_tab = SettingsTab::General;
                self.settings_open = true;
                return (PanelTab::Tree, None);
            }
            "w2-inspector" => {
                self.dev_mode = false;
                self.capture_design_inspector = true;
                return (PanelTab::Details, None);
            }
            _ => return (PanelTab::Tree, None),
        };
        self.dev_mode = false;
        (PanelTab::Tree, Some(management))
    }
}
