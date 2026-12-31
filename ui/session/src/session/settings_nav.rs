//! The one Settings location: which page is open, what it points at and where leaving it returns to.

use gpui::Context;

use super::{DesktopSession, ManagementView};

/// Harness, environment and project ids are the host's own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum SettingsPage {
    #[default]
    Accounts,
    /// By harness key.
    Provider(String),
    /// With the harness key chosen before opening it, if any.
    AddAccount(Option<String>),
    CompareProviders,
    OtherProviders,
    Models,
    App,
    Keyboard,
    Tools,
    Machines,
    /// By environment id.
    Machine(String),
    /// By project id.
    Project(String),
}

impl SettingsPage {
    /// The rail row this page belongs to; a detail page highlights its parent.
    pub fn section(&self) -> Self {
        match self {
            Self::Provider(_)
            | Self::AddAccount(_)
            | Self::CompareProviders
            | Self::OtherProviders => Self::Accounts,
            Self::Machine(_) => Self::Machines,
            page => page.clone(),
        }
    }
}

/// A control a deep link expands, scrolls to and highlights.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SettingsAnchor {
    /// A source or account id on a provider page.
    Account(String),
    SignInOrder,
    /// Models, with this role expanded.
    Role(String),
    /// Models, with the role expanded at one approval rule.
    RoleModel {
        role: String,
        model: String,
    },
    /// Models, at the stages new workflows run.
    WorkflowStages,
    Section(&'static str),
}

impl DesktopSession {
    pub fn open_settings(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        self.show_settings(page, None, cx);
    }

    pub fn open_settings_at(
        &mut self,
        page: SettingsPage,
        anchor: SettingsAnchor,
        cx: &mut Context<Self>,
    ) {
        self.show_settings(page, Some(anchor), cx);
    }

    /// Opens the last page used in this session, the first time Accounts; an open page stays as it is.
    pub fn reopen_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_open {
            self.close_layers_for_settings();
            cx.notify();
        } else {
            self.open_settings(self.settings_page.clone(), cx);
        }
    }

    /// Applies `theme` to every open window; the desktop binary persists it by observing the session.
    pub fn set_theme(&mut self, theme: akort_ui_kit::theme::ThemeId, cx: &mut Context<Self>) {
        if akort_ui_kit::theme::active() != theme {
            akort_ui_kit::theme::set_active(theme);
            cx.refresh_windows();
            cx.notify();
        }
    }

    /// Leaves Settings from any depth for the page it was opened from.
    pub fn close_settings(&mut self, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        self.note_navigation();
        self.active_management = self.settings_return;
        self.leave_settings();
        self.drawer_open = false;
        cx.notify();
    }

    pub fn clear_settings_query(&mut self, cx: &mut Context<Self>) {
        if !self.settings_query.is_empty() {
            self.settings_query.clear();
            cx.notify();
        }
    }

    /// Results replace the page body.
    pub fn settings_searching(&self) -> bool {
        self.settings_open && !self.settings_query.trim().is_empty()
    }

    /// The name of what leaving Settings returns to.
    pub fn settings_return_name(&self) -> String {
        if let Some(view) = self.settings_return {
            return view.label().to_owned();
        }
        if let Some(mission) = self.active_mission() {
            return match mission.title.trim() {
                "" => "Untitled thread".to_owned(),
                title => title.to_owned(),
            };
        }
        if let Some(target) = &self.inline_agent {
            let agent = self.snapshot.agents.get(&target.agent_id);
            return agent
                .map(|agent| agent.title.trim())
                .filter(|title| !title.is_empty())
                .unwrap_or("Untitled agent")
                .to_owned();
        }
        if self.threadless_tab_open {
            return self.active_tab.label().to_owned();
        }
        ManagementView::Home.label().to_owned()
    }

    /// Rises whenever a page is opened, so a page does what a link asks for once.
    #[doc(hidden)]
    pub fn settings_visit_seq(&self) -> u64 {
        self.settings_visit_seq
    }

    fn show_settings(
        &mut self,
        page: SettingsPage,
        anchor: Option<SettingsAnchor>,
        cx: &mut Context<Self>,
    ) {
        self.note_navigation();
        self.close_layers_for_settings();
        if !self.settings_open {
            self.settings_return = match self.active_management.take() {
                Some(ManagementView::Onboarding(_)) => {
                    self.fresh_onboarding_dismissed = true;
                    None
                }
                view => view,
            };
            self.settings_open = true;
        }
        self.settings_visit_seq = self.settings_visit_seq.wrapping_add(1);
        self.settings_page = page;
        self.settings_anchor = anchor;
        self.settings_query.clear();
        self.settings_menu = None;
        self.capture_settings_state = None;
        cx.notify();
    }

    fn close_layers_for_settings(&mut self) {
        self.clear_main_window_context_menu();
        self.drawer_open = false;
        self.account_popover_open = false;
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
        self.route_picker_open = false;
        self.route_picker_target_agent = None;
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.import_modal_open = false;
    }

    /// Every way out of Settings ends here; the page is kept for `reopen_settings`.
    pub(super) fn leave_settings(&mut self) {
        self.settings_open = false;
        self.settings_return = None;
        self.settings_anchor = None;
        self.settings_query.clear();
        self.settings_menu = None;
        self.capture_settings_state = None;
    }

    /// Settings as a capture opens it, without closing layers the stem set up itself.
    pub(super) fn capture_settings(&mut self, page: SettingsPage, query: &str) {
        self.settings_page = page;
        self.settings_query = query.to_owned();
        self.settings_open = true;
    }
}

impl ManagementView {
    /// The page's name, in its header and on the button that returns to it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Home => "Command Center",
            Self::Usage => "Usage",
            Self::Onboarding(_) => "Onboarding",
            Self::Docs => "Docs",
            Self::Schedules => "Schedules",
        }
    }
}
