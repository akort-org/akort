//! Actions on running agents and their tree: stop, resume, restart, watch, pin and land.

use akort_client::{Command, ScenarioInput};
use gpui::{ClipboardItem, Context, Window};

use super::{
    AgentAction, AgentTarget, DesktopSession, DetailsSubView, GRID_PIN_LIMIT_ERROR,
    OperationalStopKind, PanelTab, PinGridOutcome, agent, operational_stop_kind,
    pin_or_toggle_grid_agent,
};
use crate::v1;

impl DesktopSession {
    pub fn stop_all_agents(&mut self, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let rpc = self.store.stop_all(&mission_id);
        self.run_receipt_with_toast(
            "stop all",
            rpc,
            Some("Stopped all running agents"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn resume_active_tree(&mut self, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let rpc = self.store.resume_tree(&mission_id);
        self.run_receipt_with_toast(
            "resume thread",
            rpc,
            Some("Resumed thread"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn run_ready_lanes(&mut self, node_ids: Vec<String>, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let rpc = self.store.run_ready(&mission_id, node_ids);
        self.run_receipt_with_toast(
            "run ready lanes",
            rpc,
            Some("Started ready lanes"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn restart_agent_fresh(&mut self, target: &AgentTarget, cx: &mut Context<Self>) {
        let request = agent::build_restart_agent_request(&self.store, target);
        let rpc = self.store.submit(Command::RestartAgent(request));
        self.run_receipt("restart agent", rpc, cx, |session, _receipt, _cx| {
            session.status_notice = Some("Restart requested (fresh context)".to_owned());
        });
    }

    pub fn set_watcher_enabled(
        &mut self,
        target: &AgentTarget,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let rpc = agent::set_watcher_enabled_rpc(&self.store, target, enabled);
        let label = if enabled {
            "resume watcher"
        } else {
            "pause watcher"
        };
        let notice = if enabled {
            "Watcher resumed"
        } else {
            "Watcher paused"
        };
        let agent_id = target.agent_id.clone();
        self.run_receipt(label, rpc, cx, move |session, _receipt, _cx| {
            session.watcher_enabled_overrides.insert(agent_id, enabled);
            session.status_notice = Some(notice.to_owned());
        });
    }

    pub fn disable_watcher(&mut self, target: &AgentTarget, cx: &mut Context<Self>) {
        self.set_watcher_enabled(target, false, cx);
    }

    pub fn pin_to_grid(&mut self, agent_id: &str, cx: &mut Context<Self>) -> PinGridOutcome {
        let outcome = pin_or_toggle_grid_agent(&mut self.pinned_grid_ids, agent_id);
        match outcome {
            PinGridOutcome::Pinned => {
                self.last_error = None;
                self.status_notice = Some("Pinned to Grid".to_owned());
                self.selected_agent_id = Some(agent_id.to_owned());
                self.set_tab(PanelTab::Grid, cx);
            }
            PinGridOutcome::Unpinned => {
                self.last_error = None;
                self.status_notice = Some("Unpinned from Grid".to_owned());
                cx.notify();
            }
            PinGridOutcome::AtLimit => {
                self.fail(GRID_PIN_LIMIT_ERROR, cx);
            }
        }
        outcome
    }

    pub fn dispatch_agent_action(
        &mut self,
        target: AgentTarget,
        action: AgentAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == AgentAction::PopOutWindow {
            self.context_menu = None;
            self.open_or_focus_popout(target.popout_key(), window, cx);
            return;
        }
        let _ = self.dispatch_agent_action_without_window(target, action, cx);
    }

    pub fn dispatch_agent_action_without_window(
        &mut self,
        target: AgentTarget,
        action: AgentAction,
        cx: &mut Context<Self>,
    ) -> bool {
        self.context_menu = None;
        match action {
            AgentAction::OpenInline => {
                self.open_agent_inline(target, cx);
                true
            }
            AgentAction::PopOutWindow => false,
            AgentAction::PinToGrid => {
                let _ = self.pin_to_grid(&target.agent_id, cx);
                true
            }
            AgentAction::SteerNow => {
                let thread_id = target.thread_id.clone();
                self.open_agent_inline(target, cx);
                self.select_steer_for_thread(&thread_id, cx);
                true
            }
            AgentAction::SwitchModel => {
                self.open_route_picker_for(Some(target.agent_id), cx);
                true
            }
            AgentAction::FocusSubtree => {
                self.tree_focused_subtree = Some(target.agent_id.clone());
                self.selected_agent_id = Some(target.agent_id);
                self.back_to_tree(cx);
                true
            }
            AgentAction::ViewDetailsAndLogs => {
                self.selected_agent_id = Some(target.agent_id);
                self.active_details = DetailsSubView::Log;
                self.set_tab(PanelTab::Details, cx);
                true
            }
            AgentAction::CopyThreadLink => {
                let link = target.canonical_thread_link();
                cx.write_to_clipboard(ClipboardItem::new_string(link));
                self.last_error = None;
                self.status_notice = Some("Copied thread link".to_owned());
                cx.notify();
                true
            }
            AgentAction::RestartFresh => {
                self.restart_agent_fresh(&target, cx);
                true
            }
            AgentAction::StopAgentOrSubtree => {
                match operational_stop_kind(self.agent(&target.agent_id)) {
                    OperationalStopKind::Watcher => {
                        let paused = self.is_watcher_agent_paused(&target.agent_id);
                        self.set_watcher_enabled(&target, paused, cx);
                    }
                    OperationalStopKind::Subtree => self.stop_thread(&target, true, cx),
                    OperationalStopKind::SingleAgent => self.stop_thread(&target, false, cx),
                }
                true
            }
        }
    }

    pub fn stop_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        let turn = self
            .agent(agent_id)
            .and_then(|a| self.current_turn(&a.thread_id))
            .unwrap_or_default();
        let rpc = self.store.stop_agent(agent_id, &turn);
        self.run_receipt("stop", rpc, cx, |_, _, _| {});
    }

    pub fn pause_or_resume_tree(&mut self, cx: &mut Context<Self>) {
        let mission = self.active_mission_id.clone();
        let rpc = if self.is_paused() {
            self.store.resume_tree(&mission)
        } else {
            self.store.pause_tree(&mission)
        };
        self.run_receipt("pause tree", rpc, cx, |_, _, _| {});
    }

    pub fn triage_follow_up(
        &mut self,
        finding_id: &str,
        disposition: v1::TriageDisposition,
        reason: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .triage_finding(finding_id, disposition, reason, None);
        self.run_receipt("triage", rpc, cx, |_, _, _| {});
    }

    pub fn land_lane(&mut self, node_id: &str, head_sha: &str, cx: &mut Context<Self>) {
        let rpc = self.store.land_lane(node_id, head_sha);
        self.run_receipt("land lane", rpc, cx, |_, _, _| {});
    }

    /// Resume all: resolves the full unresolved set by cursor and submits bounded groups with fresh keys.
    pub fn resume_all_recovery(&mut self, cx: &mut Context<Self>) {
        let Some(banner) = self.snapshot.recovery_banner() else {
            return;
        };
        let rpc = self.store.retry_unresolved(&banner.recovery_id);
        self.run("resume all", rpc, cx, |_, _, _| {});
    }

    /// Shadow demo controls only; a gRPC session has no fault driver.
    pub fn inject_scenario(&mut self, input: ScenarioInput, cx: &mut Context<Self>) {
        let Some(shadow) = self.shadow.clone() else {
            return self.fail("scenario: Shadow controls unavailable on gRPC", cx);
        };
        self.run("scenario", shadow.inject(input), cx, |_, _, _| {});
    }
}
