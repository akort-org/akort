//! Session-owned Command Center state: drawer, page view, project filter, device log, marks and exposure.

use std::collections::BTreeSet;
use std::sync::Arc;

pub use akort_client::ActivityMarks;
use akort_client::InterestPhase;
use gpui::Context;

use super::exposure::ExposureState;
use super::updates::UpdateRefreshState;
use super::{
    DesktopSession, Failure, ManagementView, PanelTab, SettingsAnchor, SettingsPage,
    interest_live_at_least,
};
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

/// Rows painted on screen in the last frame, used to settle read state and banner suppression.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExposedRows {
    pub requests: BTreeSet<String>,
    pub events: BTreeSet<EventKey>,
}

/// An agent jump waiting for its thread's tree interest to finish loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAgentJump {
    pub mission_id: String,
    pub agent_id: String,
    pub navigation_gen: u64,
    pub min_tree_gen: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandCenter {
    pub drawer_open: bool,
    pub view: CommandCenterView,
    pub project: Option<String>,
    pub reveal_request: Option<String>,
    pub pending_agent_jump: Option<PendingAgentJump>,
    pub recovery_drawer_batch: Option<String>,
    /// Replaced only when an entry changes, so that caches can compare the pointer; `marks` too.
    pub log: Arc<Vec<DeviceLogEntry>>,
    pub next_log_id: u64,
    pub marks: Arc<ActivityMarks>,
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
                if !self.cancel_history_import(&id, cx) {
                    self.report_failure(
                        Failure::action("Import can no longer be cancelled", None),
                        cx,
                    );
                }
            }
            Action::RetryImport(id) => {
                if !self.retry_history_import(&id, cx) {
                    self.report_failure(
                        Failure::action("Import can no longer be retried", None),
                        cx,
                    );
                }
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
        self.center.pending_agent_jump = None;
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
                let prev_tree_gen = self.snapshot.interest("tree").map_or(0, |i| i.generation);
                let switched = self.active_mission_id != mission_id;
                if switched {
                    self.select_mission(mission_id.clone(), cx);
                }
                if let Some(resolved) = self
                    .resolve_agent_target(&agent_id)
                    .filter(|target| target.mission_id == mission_id)
                {
                    self.open_agent_inline(resolved, cx);
                    return;
                }
                if !switched && self.mission_tree_loaded(&mission_id, 0) {
                    self.report_failure(Failure::action("Agent is no longer available", None), cx);
                    return;
                }
                let min_tree_gen = if switched {
                    prev_tree_gen.saturating_add(1)
                } else {
                    prev_tree_gen
                };
                self.center.pending_agent_jump = Some(PendingAgentJump {
                    mission_id,
                    agent_id,
                    navigation_gen: self.navigation_gen,
                    min_tree_gen,
                });
                self.watch_pending_agent_jump(min_tree_gen, cx);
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
                if !self.snapshot.recovery_batches.contains_key(&recovery_id) {
                    self.report_failure(
                        Failure::action("Recovery batch is no longer available", None),
                        cx,
                    );
                    return;
                }
                self.open_recovery_drawer(recovery_id, cx);
            }
            Jump::Imports => self.open_import_modal(cx),
            Jump::Updates => {
                self.open_settings_at(SettingsPage::App, SettingsAnchor::Section("updates"), cx);
            }
            Jump::Accounts => self.open_settings(SettingsPage::Accounts, cx),
        }
    }

    fn mission_tree_loaded(&self, mission_id: &str, min_tree_gen: u64) -> bool {
        let Some(mission) = self.snapshot.missions.get(mission_id) else {
            return false;
        };
        interest_live_at_least(&self.snapshot, "tree", min_tree_gen)
            && (mission.root_id.is_empty() || self.snapshot.agents.contains_key(&mission.root_id))
    }

    fn tree_interest_failed(&self, min_tree_gen: u64) -> bool {
        self.snapshot.interest("tree").is_some_and(|i| {
            i.generation >= min_tree_gen && matches!(i.phase, InterestPhase::Failed(_))
        })
    }

    fn watch_pending_agent_jump(&mut self, min_tree_gen: u64, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let handle = self.rt.spawn(async move {
            let _ = store
                .wait_for(move |s| {
                    interest_live_at_least(s, "tree", min_tree_gen)
                        || s.interest("tree").is_some_and(|i| {
                            i.generation >= min_tree_gen
                                && matches!(i.phase, InterestPhase::Failed(_))
                        })
                })
                .await;
        });
        cx.spawn(async move |this, cx| {
            let _ = handle.await;
            this.update(cx, |session, cx| {
                session.receive_store_snapshot(session.store.snapshot(), cx);
                session.settle_pending_agent_jump(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Resolves a queued agent jump once its thread's tree has loaded; returns true if handled or cancelled.
    pub fn settle_pending_agent_jump(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(pending) = self.center.pending_agent_jump.clone() else {
            return false;
        };
        if pending.navigation_gen != self.navigation_gen
            || pending.mission_id != self.active_mission_id
        {
            self.center.pending_agent_jump = None;
            return true;
        }
        if !self.snapshot.missions.contains_key(&pending.mission_id)
            || self.tree_interest_failed(pending.min_tree_gen)
        {
            self.center.pending_agent_jump = None;
            self.report_failure(Failure::action("Agent is no longer available", None), cx);
            return true;
        }
        if !self.mission_tree_loaded(&pending.mission_id, pending.min_tree_gen) {
            return false;
        }
        self.center.pending_agent_jump = None;
        if let Some(resolved) = self
            .resolve_agent_target(&pending.agent_id)
            .filter(|target| target.mission_id == pending.mission_id)
        {
            self.open_agent_inline(resolved, cx);
        } else {
            self.report_failure(Failure::action("Agent is no longer available", None), cx);
        }
        true
    }
}
