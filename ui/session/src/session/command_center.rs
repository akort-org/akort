//! Session-owned Command Center state: drawer, page view, project filter, device log, marks and exposure.

use std::collections::BTreeSet;

use gpui::Context;

use super::exposure::ExposureState;
use super::updates::UpdateRefreshState;
use super::{DesktopSession, Failure, ManagementView, PanelTab, SettingsAnchor, SettingsPage};
use crate::command_center::{Action, EventKey, Jump};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CommandCenterView {
    #[default]
    Overview,
    NeedsYou,
    Ongoing,
    Recent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLogEntry {
    pub id: u64,
    pub at_ms: i64,
    pub title: String,
    pub detail: Option<String>,
    pub times: u32,
    pub manifest_id: Option<String>,
    pub action: Option<Action>,
    pub unread: bool,
}

/// Journal row ids. An id is never used twice, so a mark can never apply to another event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityMarks {
    pub read: BTreeSet<String>,
    pub dismissed: BTreeSet<String>,
}

/// Rows painted on screen in the last frame, used to settle read state and banner suppression.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExposedRows {
    pub requests: BTreeSet<String>,
    pub events: BTreeSet<EventKey>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandCenter {
    pub drawer_open: bool,
    pub view: CommandCenterView,
    pub project: Option<String>,
    pub reveal_request: Option<String>,
    pub log: Vec<DeviceLogEntry>,
    pub next_log_id: u64,
    pub marks: ActivityMarks,
    pub seen_recoveries: BTreeSet<String>,
    pub exposed: ExposedRows,
    pub exposure: ExposureState,
    pub(super) update_refresh: UpdateRefreshState,
}

impl DesktopSession {
    pub fn toggle_command_center(&mut self, cx: &mut Context<Self>) {
        if self.visible_management() == Some(ManagementView::Home) {
            self.open_management(None, cx);
            return;
        }
        if self.center.drawer_open {
            self.close_command_center(cx);
            return;
        }
        self.clear_main_window_context_menu();
        self.account_popover_open = false;
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
        self.route_picker_open = false;
        self.route_picker_target_agent = None;
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.drawer_open = false;
        self.center.drawer_open = true;
        cx.notify();
    }

    pub fn open_command_center(&mut self, view: CommandCenterView, cx: &mut Context<Self>) {
        self.center.view = view;
        self.open_home(cx);
    }

    pub fn close_command_center(&mut self, cx: &mut Context<Self>) {
        if self.center.drawer_open {
            self.center.drawer_open = false;
            cx.notify();
        }
    }

    pub fn run_action(&mut self, action: Action, cx: &mut Context<Self>) {
        match action {
            Action::CancelImport(id) => {
                let _ = self.cancel_history_import(&id, cx);
            }
            Action::RetryImport(id) => {
                let _ = self.retry_history_import(&id, cx);
            }
            Action::StageUpdate(version) => self.stage_update(&version, cx),
            Action::CancelUpdate => self.cancel_update(None, cx),
            Action::OpenUpdates => {
                self.open_settings_at(SettingsPage::App, SettingsAnchor::Section("updates"), cx);
            }
            Action::Pause(mission_id) => self.pause_thread(&mission_id, cx),
            Action::Resume(mission_id) => self.resume_thread(&mission_id, cx),
            Action::Stop(mission_id) => self.stop_mission(&mission_id, cx),
            Action::ResumeRecovery(recovery_id) => self.resume_all_recovery(&recovery_id, cx),
            Action::RunSchedule(task_id) => self.run_scheduled_task_now(task_id, cx),
        }
    }

    pub fn jump(&mut self, target: Jump, cx: &mut Context<Self>) {
        match target {
            Jump::Thread(mission_id) => {
                if !self.snapshot.missions.contains_key(&mission_id) {
                    self.report_failure(Failure::action("Thread is no longer available", None), cx);
                    return;
                }
                self.select_mission(mission_id, cx);
            }
            Jump::Agent {
                mission_id,
                agent_id,
            } => {
                if !self.snapshot.missions.contains_key(&mission_id) {
                    self.report_failure(Failure::action("Agent is no longer available", None), cx);
                    return;
                }
                if let Some(resolved) = self.resolve_agent_target(&agent_id) {
                    self.open_agent_inline(resolved, cx);
                } else if self.active_mission_id != mission_id {
                    self.select_mission(mission_id, cx);
                    self.request_reveal_agent(agent_id, cx);
                } else {
                    self.report_failure(Failure::action("Agent is no longer available", None), cx);
                }
            }
            Jump::Pr { mission_id, pr_id } => {
                let mission_ok =
                    mission_id.is_empty() || self.snapshot.missions.contains_key(&mission_id);
                if !mission_ok || !self.snapshot.prs.contains_key(&pr_id) {
                    self.report_failure(
                        Failure::action("Pull request is no longer available", None),
                        cx,
                    );
                    return;
                }
                if !mission_id.is_empty() && self.active_mission_id != mission_id {
                    self.select_mission(mission_id, cx);
                }
                self.selected_pr_id = pr_id;
                self.set_tab(PanelTab::Prs, cx);
            }
            Jump::Schedule(task_id) => {
                if !self.snapshot.scheduled_tasks.contains_key(&task_id) {
                    self.report_failure(
                        Failure::action("Schedule is no longer available", None),
                        cx,
                    );
                    return;
                }
                self.select_schedule(task_id, cx);
            }
            Jump::Request(request_id) => {
                let open = self
                    .snapshot
                    .requests
                    .get(&request_id)
                    .is_some_and(|req| req.resolution.is_none());
                if !open {
                    self.report_failure(
                        Failure::action("Request is no longer available", None),
                        cx,
                    );
                    return;
                }
                self.open_request(&request_id, cx);
            }
            Jump::Recovery(recovery_id) => {
                let open = self
                    .snapshot
                    .recovery_batches
                    .get(&recovery_id)
                    .is_some_and(|batch| batch.unresolved_count > 0);
                if !open {
                    self.report_failure(
                        Failure::action("Recovery batch is no longer available", None),
                        cx,
                    );
                    return;
                }
                self.center.drawer_open = false;
                self.recovery_drawer_open = true;
                cx.notify();
            }
            Jump::Imports => self.open_import_modal(cx),
            Jump::Updates => {
                self.open_settings_at(SettingsPage::App, SettingsAnchor::Section("updates"), cx);
            }
            Jump::Accounts => self.open_settings(SettingsPage::Accounts, cx),
        }
    }
}
