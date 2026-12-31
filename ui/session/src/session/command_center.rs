//! Session-owned Command Center state: drawer, page view, project filter, device log, marks and exposure.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub use akort_client::ActivityMarks;
use akort_client::{ConnectionState, InterestPhase};
use gpui::Context;

use super::action_prompt::request_id;
use super::exposure::ExposureState;
use super::updates::UpdateRefreshState;
use super::{
    DesktopSession, Failure, ManagementView, PanelTab, SettingsAnchor, SettingsPage,
    interest_live_at_least, settled,
};
use crate::command_center::{Action, EventKey, InboxFilter, Jump, Reveal, recent};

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

/// How long a jump waits for its thread's tree, also while the connection is lost.
const AGENT_JUMP_DEADLINE: Duration = Duration::from_secs(30);

/// An agent jump waiting for its thread's tree interest to finish loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAgentJump {
    pub mission_id: String,
    pub agent_id: String,
    navigation_gen: u64,
    /// The generation the tree of `mission_id` was opened with; a reconnect only raises it.
    tree_gen: u64,
    /// Tells this jump from a later one to the same agent.
    seq: u64,
}

/// What decides which requests the page lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PageList {
    view: CommandCenterView,
    project: Option<String>,
    inbox_filter: InboxFilter,
}

impl PageList {
    fn of(center: &CommandCenter) -> Self {
        Self {
            view: center.view,
            project: center.project.clone(),
            inbox_filter: center.inbox_filter,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandCenter {
    pub drawer_open: bool,
    pub view: CommandCenterView,
    pub project: Option<String>,
    pub inbox_filter: InboxFilter,
    /// Read it through `pending_reveal`.
    pub reveal_request: Option<Reveal>,
    pub pending_agent_jump: Option<PendingAgentJump>,
    agent_jump_seq: u64,
    /// Targets of journal rows that a jump found to be gone; replaced only when one is added or comes back.
    pub gone_targets: Arc<HashSet<Jump>>,
    /// The load of the journal that `gone_targets` belongs to.
    gone_in_load: u64,
    pub recovery_drawer_batch: Option<String>,
    /// Replaced only when an entry changes, so that caches can compare the pointer; `marks` too.
    pub log: Arc<Vec<DeviceLogEntry>>,
    pub next_log_id: u64,
    pub marks: Arc<ActivityMarks>,
    pub seen_recoveries: BTreeSet<String>,
    pub exposed: ExposedRows,
    /// Requests and recovery batches the page built in its last frame, on screen or not; read it through `drawn_requests`.
    drawn: Option<BTreeSet<String>>,
    /// What the page showed in the frame of `drawn`.
    drawn_page: PageList,
    pub exposure: ExposureState,
    pub(super) update_refresh: UpdateRefreshState,
    /// Journal row ids seeded by the drawer board; only capture boards use it.
    pub(super) captured_events: Vec<String>,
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

    /// Takes in which requests the page built in a painted frame, and `None` when it is left.
    pub fn set_drawn_requests(&mut self, drawn: Option<BTreeSet<String>>, cx: &mut Context<Self>) {
        let page = PageList::of(&self.center);
        if self.center.drawn != drawn || self.center.drawn_page != page {
            let before = self.shown_banners();
            self.center.drawn = drawn;
            self.center.drawn_page = page;
            // Only the banners follow from it, and the page reports in the frame after it opens.
            if self.shown_banners() != before {
                cx.notify();
            }
        }
    }

    fn shown_banners(&self) -> (Option<String>, Option<String>) {
        let prompt = self.shown_prompt_banner();
        let recovery = self.shown_recovery_banner();
        (
            prompt.map(|request| request_id(request).to_owned()),
            recovery.map(|batch| batch.recovery_id),
        )
    }

    /// Whether the page has reported a frame since it was opened, with whatever view and filters.
    pub fn has_drawn_report(&self) -> bool {
        self.center.drawn.is_some()
    }

    /// What the page last reported, or `None` while no frame with its present view and filters was.
    pub fn drawn_requests(&self) -> Option<&BTreeSet<String>> {
        let is_current = self.center.drawn_page == PageList::of(&self.center);
        self.center.drawn.as_ref().filter(|_| is_current)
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
            Action::RetryImport(key) => {
                if !self.retry_logged_import(&key, cx) {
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
            Action::Stop(mission_id) => {
                tracing::warn!(
                    code = "stop_without_confirmation",
                    %mission_id,
                    "a stop came without its first click, so nothing was stopped"
                );
                let detail = "Press Stop on the thread, then confirm it.".to_owned();
                self.report_failure(Failure::action("Nothing was stopped", Some(detail)), cx);
            }
            Action::ResumeRecovery(recovery_id) => self.resume_all_recovery(&recovery_id, cx),
            Action::RunSchedule(task_id) => self.run_scheduled_task_now(task_id, cx),
        }
    }

    pub fn jump(&mut self, target: Jump, cx: &mut Context<Self>) {
        self.center.pending_agent_jump = None;
        match target {
            Jump::Thread(mission_id) => {
                if !self.snapshot.missions.contains_key(&mission_id) {
                    let title = "Thread is no longer available";
                    self.report_gone(Jump::Thread(mission_id), "missions", title, cx);
                    return;
                }
                self.select_mission(mission_id, cx);
            }
            Jump::Agent {
                mission_id,
                agent_id,
            } => {
                if !self.snapshot.missions.contains_key(&mission_id) {
                    self.report_gone_agent(mission_id, agent_id, "missions", cx);
                    return;
                }
                if self.active_mission_id != mission_id {
                    self.select_mission(mission_id.clone(), cx);
                }
                self.start_agent_jump(mission_id, agent_id, cx);
            }
            Jump::Pr { mission_id, pr_id } => {
                let mission_ok =
                    mission_id.is_empty() || self.snapshot.missions.contains_key(&mission_id);
                if !mission_ok || !self.snapshot.prs.contains_key(&pr_id) {
                    let list = if mission_ok { "prs" } else { "missions" };
                    let title = "Pull request is no longer available";
                    self.report_gone(Jump::Pr { mission_id, pr_id }, list, title, cx);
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
                    let title = "Schedule is no longer available";
                    self.report_gone(Jump::Schedule(task_id), "scheduled_tasks", title, cx);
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

    fn start_agent_jump(&mut self, mission_id: String, agent_id: String, cx: &mut Context<Self>) {
        // The session's own snapshot may not show yet that the tree was just opened.
        let opened = self.store.snapshot();
        self.center.agent_jump_seq += 1;
        let seq = self.center.agent_jump_seq;
        self.center.pending_agent_jump = Some(PendingAgentJump {
            mission_id,
            agent_id,
            navigation_gen: self.navigation_gen,
            tree_gen: opened.interest("tree").map_or(0, |i| i.generation),
            seq,
        });
        self.settle_pending_agent_jump(cx);
        if self.center.pending_agent_jump.is_none() {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AGENT_JUMP_DEADLINE).await;
            this.update(cx, |session, cx| session.expire_agent_jump(seq, cx))
                .ok();
        })
        .detach();
    }

    fn mission_tree_loaded(&self, mission_id: &str, tree_gen: u64) -> bool {
        let Some(mission) = self.snapshot.missions.get(mission_id) else {
            return false;
        };
        interest_live_at_least(&self.snapshot, "tree", tree_gen)
            && (mission.root_id.is_empty() || self.snapshot.agents.contains_key(&mission.root_id))
    }

    fn tree_failure(&self, tree_gen: u64) -> Option<String> {
        let tree = self.snapshot.interest("tree")?;
        match &tree.phase {
            InterestPhase::Failed(reason) if tree.generation >= tree_gen => {
                Some(reason.to_string())
            }
            _ => None,
        }
    }

    /// Ends the waiting agent jump if the current snapshot decides it: opened, failed, or left behind by a navigation.
    pub(super) fn settle_pending_agent_jump(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.center.pending_agent_jump.take() else {
            return;
        };
        if self.has_left_agent_jump(&pending) {
            return;
        }
        let target = self
            .resolve_agent_target(&pending.agent_id)
            .filter(|target| target.mission_id == pending.mission_id);
        if let Some(target) = target {
            self.open_agent_inline(target, cx);
        } else if !self.snapshot.missions.contains_key(&pending.mission_id) {
            self.report_gone_agent(pending.mission_id, pending.agent_id, "missions", cx);
        } else if self.mission_tree_loaded(&pending.mission_id, pending.tree_gen) {
            self.report_gone_agent(pending.mission_id, pending.agent_id, "agents", cx);
        } else if let Some(reason) = self.tree_failure(pending.tree_gen) {
            self.report_unopened_agent(reason, cx);
        } else if self.snapshot.connection == ConnectionState::Closed {
            self.report_unopened_agent("the connection is closed".to_owned(), cx);
        } else {
            self.center.pending_agent_jump = Some(pending);
        }
    }

    fn has_left_agent_jump(&self, pending: &PendingAgentJump) -> bool {
        pending.navigation_gen != self.navigation_gen
            || pending.mission_id != self.active_mission_id
    }

    fn expire_agent_jump(&mut self, seq: u64, cx: &mut Context<Self>) {
        let expired = self
            .center
            .pending_agent_jump
            .take_if(|pending| pending.seq == seq);
        let Some(pending) = expired.filter(|pending| !self.has_left_agent_jump(pending)) else {
            return;
        };
        tracing::warn!(
            agent_id = pending.agent_id,
            "the tree of a jump did not load in time"
        );
        let reason = if self.snapshot.connection == ConnectionState::Live {
            "its thread took too long to load"
        } else {
            "the connection is lost"
        };
        self.report_unopened_agent(reason.to_owned(), cx);
    }

    fn report_gone_agent(
        &mut self,
        mission_id: String,
        agent_id: String,
        list: &str,
        cx: &mut Context<Self>,
    ) {
        let target = Jump::Agent {
            mission_id,
            agent_id,
        };
        self.report_gone(target, list, "Agent is no longer available", cx);
    }

    /// Reports `target`, which the snapshot's `list` lacks; its rows lose their link if that list is whole and current.
    fn report_gone(&mut self, target: Jump, list: &str, title: &str, cx: &mut Context<Self>) {
        if self.is_whole_and_current(list) && !self.is_known_gone(&target) {
            let named = recent::row_targets(self);
            if named.contains(&target) {
                let gone = Arc::make_mut(&mut self.center.gone_targets);
                gone.retain(|known| named.contains(known));
                gone.insert(target);
                self.center.gone_in_load = self.snapshot.activity.loads;
            }
        }
        self.report_failure(Failure::action(title, None), cx);
    }

    /// After a reconnect an interest is live before the events missed meanwhile have arrived.
    fn is_whole_and_current(&self, list: &str) -> bool {
        let interest_id = if list == "agents" {
            "tree"
        } else {
            "environment"
        };
        let interest = self.snapshot.interest(interest_id);
        settled(&self.snapshot)
            && interest.is_some_and(|interest| interest.caught_up)
            && !self.snapshot.truncated_lists.contains_key(list)
    }

    pub(crate) fn is_known_gone(&self, target: &Jump) -> bool {
        self.center.gone_targets.contains(target)
    }

    /// Gives rows their link back once the target has arrived after all, or the journal was loaded again.
    pub(super) fn restore_arrived_targets(&mut self) {
        if self.center.gone_targets.is_empty() {
            return;
        }
        if self.center.gone_in_load != self.snapshot.activity.loads {
            self.center.gone_targets = Arc::default();
            return;
        }
        let gone = self.center.gone_targets.iter();
        let arrived: Vec<Jump> = gone.filter(|t| self.has_target(t)).cloned().collect();
        if !arrived.is_empty() {
            let gone = Arc::make_mut(&mut self.center.gone_targets);
            gone.retain(|target| !arrived.contains(target));
        }
    }

    fn has_target(&self, target: &Jump) -> bool {
        let snapshot = &self.snapshot;
        match target {
            Jump::Thread(mission_id) => snapshot.missions.contains_key(mission_id),
            Jump::Agent {
                mission_id,
                agent_id,
            } => {
                snapshot.missions.contains_key(mission_id)
                    && self
                        .resolve_agent_target(agent_id)
                        .is_some_and(|found| found.mission_id == *mission_id)
            }
            Jump::Pr { mission_id, pr_id } => {
                (mission_id.is_empty() || snapshot.missions.contains_key(mission_id))
                    && snapshot.prs.contains_key(pr_id)
            }
            Jump::Schedule(task_id) => snapshot.scheduled_tasks.contains_key(task_id),
            Jump::Request(request_id) => snapshot.requests.contains_key(request_id),
            Jump::Recovery(recovery_id) => snapshot.recovery_batches.contains_key(recovery_id),
            Jump::Imports | Jump::Updates | Jump::Accounts => true,
        }
    }

    fn report_unopened_agent(&mut self, reason: String, cx: &mut Context<Self>) {
        self.report_failure(
            Failure::action("Agent could not be opened", Some(reason)),
            cx,
        );
    }
}
