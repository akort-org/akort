//! What the sidebar draws, expanded or folded.

use std::cell::RefCell;
use std::collections::BTreeMap;

use gpui::{App, Entity, ListState};

use super::settings_rail::{ProjectFaces, SettingsRailModel};
use super::{ArcMemo, OpenRequests};
use crate::session::{DesktopSession, ManagementView, PanelTab};
use crate::v1;
use crate::views::schedules;
use crate::views::shell::ShellUiState;
use crate::views::sidebar::{ContentMemo, ProjectsModel, RailScroll};

/// Everything the sidebar reads. Equal models draw the same picture.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RailModel {
    pub(crate) folded: bool,
    /// Drawn over the page in portrait, always expanded.
    pub(crate) in_drawer: bool,
    pub(crate) home_active: bool,
    pub(crate) needs_you_active: bool,
    pub(crate) open_requests: usize,
    pub(crate) import_active: bool,
    pub(crate) docs_active: bool,
    pub(crate) schedules_active: bool,
    pub(crate) has_running_schedule: bool,
    pub(crate) account_open: bool,
    pub(crate) settings_active: bool,
    pub(crate) has_sync_error: bool,
    /// Shown on the account button; `None` when signed out.
    pub(crate) initials: Option<String>,
    pub(crate) projects: ProjectsModel,
    /// Replaces New thread, Search and the project list while Settings is open.
    pub(crate) settings: Option<SettingsRailModel>,
}

#[derive(Default)]
struct Memo {
    content: ContentMemo,
    scroll: RailScroll,
}

/// Builds one sidebar's model, reusing what did not change, and keeps its scroll position.
pub(crate) struct RailState {
    pub(crate) shell_ui: Option<Entity<ShellUiState>>,
    in_drawer: bool,
    requests: OpenRequests,
    has_running_schedule: ArcMemo<BTreeMap<String, v1::ScheduledTask>, bool>,
    memo: RefCell<Memo>,
    settings_projects: ProjectFaces,
}

impl RailState {
    pub(crate) fn new(shell_ui: Option<Entity<ShellUiState>>, in_drawer: bool) -> Self {
        Self {
            shell_ui,
            in_drawer,
            requests: OpenRequests::default(),
            has_running_schedule: ArcMemo::default(),
            memo: RefCell::default(),
            settings_projects: ProjectFaces::default(),
        }
    }

    /// The drawer is drawn only while it is open.
    pub(crate) fn is_open(&self, session: &DesktopSession) -> bool {
        !self.in_drawer || session.drawer_open
    }

    pub(crate) fn model(&self, session: &DesktopSession, cx: &App) -> RailModel {
        let has_running_schedule = self
            .has_running_schedule
            .get(&session.snapshot.scheduled_tasks, |tasks| {
                schedules::count_active_schedules(tasks) > 0
            });
        let folded = session.sidebar_collapsed && !self.in_drawer;
        let management = session.active_management;
        let account = &session.coordination_account;
        let initials = account.signed_in.then(|| {
            let known = account.user_initials.as_deref();
            known.filter(|s| !s.is_empty()).unwrap_or("AK").to_owned()
        });
        let ui = self.shell_ui.as_ref().map(|ui| ui.read(cx));
        RailModel {
            folded,
            in_drawer: self.in_drawer,
            home_active: session.visible_management() == Some(ManagementView::Home),
            needs_you_active: session.active_tab == PanelTab::NeedsYou
                && !session.panel_collapsed
                && !session.full_page_open(),
            open_requests: self.requests.count(session),
            import_active: session.import_modal_open,
            docs_active: management == Some(ManagementView::Docs),
            schedules_active: management == Some(ManagementView::Schedules),
            has_running_schedule,
            account_open: session.account_popover_open,
            settings_active: session.settings_open,
            has_sync_error: account.sync_error.is_some(),
            initials,
            projects: ProjectsModel::of(
                session,
                ui,
                folded,
                &mut self.memo.borrow_mut().content,
                cx,
            ),
            settings: SettingsRailModel::of(session, &self.settings_projects, cx),
        }
    }

    /// The project list's scroll state, brought up to date with the rows of `model`.
    pub(crate) fn list(&self, model: &RailModel, bump: f32) -> ListState {
        let content = &model.projects.content;
        self.memo.borrow_mut().scroll.sync(content, bump)
    }
}
