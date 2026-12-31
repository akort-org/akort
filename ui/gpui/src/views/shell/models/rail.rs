//! What the sidebar draws, expanded or folded.

use std::cell::RefCell;
use std::collections::BTreeMap;

use gpui::{App, Entity, ListState};

use super::ArcMemo;
use super::settings_rail::{ProjectFaces, SettingsRailModel};
use crate::v1;
use crate::views::shell::ShellUiState;
use crate::views::sidebar::{ContentMemo, ProjectsModel, RailScroll};
use akort_ui_session::command_center::{PulseCache, pulse_cached};
use akort_ui_session::schedule_form;
use akort_ui_session::session::{CommandCenterView, DesktopSession, ManagementView};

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
    pub(crate) projects: ProjectsModel,
    /// Replaces New thread, Search and the project list while Settings is open.
    pub(crate) settings: Option<SettingsRailModel>,
}

#[derive(Default)]
struct Memo {
    content: ContentMemo,
    scroll: RailScroll,
    pulse: PulseCache,
}

/// Builds one sidebar's model, reusing what did not change, and keeps its scroll position.
pub(crate) struct RailState {
    pub(crate) shell_ui: Option<Entity<ShellUiState>>,
    in_drawer: bool,
    has_running_schedule: ArcMemo<BTreeMap<String, v1::ScheduledTask>, bool>,
    memo: RefCell<Memo>,
    settings_projects: ProjectFaces,
}

impl RailState {
    pub(crate) fn new(shell_ui: Option<Entity<ShellUiState>>, in_drawer: bool) -> Self {
        Self {
            shell_ui,
            in_drawer,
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
                schedule_form::count_active_schedules(tasks) > 0
            });
        let folded = session.sidebar_collapsed && !self.in_drawer;
        let management = session.active_management;
        let on_home = session.visible_management() == Some(ManagementView::Home);
        let on_needs_page = on_home && session.center.view == CommandCenterView::NeedsYou;
        let ui = self.shell_ui.as_ref().map(|ui| ui.read(cx));
        let mut memo = self.memo.borrow_mut();
        let open_requests = pulse_cached(session, &mut memo.pulse).needs;
        RailModel {
            folded,
            in_drawer: self.in_drawer,
            home_active: on_home && !on_needs_page,
            needs_you_active: on_needs_page,
            open_requests,
            import_active: session.import_modal_open,
            docs_active: management == Some(ManagementView::Docs),
            schedules_active: management == Some(ManagementView::Schedules),
            has_running_schedule,
            account_open: session.account_popover_open,
            settings_active: session.settings_open,
            projects: ProjectsModel::of(session, ui, folded, &mut memo.content, cx),
            settings: SettingsRailModel::of(session, &self.settings_projects, cx),
        }
    }

    /// The project list's scroll state, brought up to date with the rows of `model`.
    pub(crate) fn list(&self, model: &RailModel, bump: f32) -> ListState {
        let content = &model.projects.content;
        self.memo.borrow_mut().scroll.sync(content, bump)
    }
}
