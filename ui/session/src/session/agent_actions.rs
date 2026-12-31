//! Actions on running agents and their tree: stop, resume, restart, watch, pin and land.

use akort_client::{Command, ScenarioInput};
use gpui::{ClipboardItem, Context, Window};

use super::{
    AgentAction, AgentTarget, DesktopSession, DetailsSubView, Failure, GRID_PIN_LIMIT_ERROR,
    OperationalStopKind, PanelTab, PinGridOutcome, agent, operational_stop_kind,
    pin_or_toggle_grid_agent,
};
use crate::v1;

/// How many nodes an accepted `run_ready` left alone for lack of design check budget; its `revision` counts the started ones.
fn left_over_budget(receipt: &v1::Receipt) -> u64 {
    receipt
        .issue
        .as_ref()
        .filter(|issue| {
            issue
                .blockers
                .as_ref()
                .is_some_and(|blockers| blockers.kind == "design_verification_budget")
        })
        .and_then(|issue| issue.blocker_count)
        .unwrap_or_default()
}

fn not_started_title(count: u64) -> String {
    match count {
        1 => "1 node not started".to_owned(),
        _ => format!("{count} nodes not started"),
    }
}

impl DesktopSession {
    pub fn stop_mission(&mut self, mission_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.stop_all(mission_id);
        self.run_receipt_with_toast(
            "stop all",
            rpc,
            Some("Stopped all running agents"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn pause_thread(&mut self, mission_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.pause_tree(mission_id);
        self.run_receipt("pause tree", rpc, cx, |_, _, _| {});
    }

    pub fn resume_thread(&mut self, mission_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.resume_tree(mission_id);
        self.run_receipt_with_toast(
            "resume thread",
            rpc,
            Some("Resumed thread"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn stop_all_agents(&mut self, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        self.stop_mission(&mission_id, cx);
    }

    pub fn resume_active_tree(&mut self, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        self.resume_thread(&mission_id, cx);
    }

    pub fn run_ready_lanes(&mut self, node_ids: Vec<String>, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let rpc = self.store.run_ready(&mission_id, node_ids);
        self.run_receipt_with_toast("run ready lanes", rpc, None, cx, |session, receipt, cx| {
            let left = left_over_budget(&receipt);
            if left == 0 || receipt.revision > 0 {
                session.push_info_toast("Started ready lanes", None, cx);
            }
            if left > 0 {
                session.push_info_toast(
                    not_started_title(left),
                    Some("The design check limit was reached. Run again to continue.".into()),
                    cx,
                );
            }
        });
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

    pub fn pin_to_grid(&mut self, agent_id: &str, cx: &mut Context<Self>) -> PinGridOutcome {
        let outcome = pin_or_toggle_grid_agent(&mut self.pinned_grid_ids, agent_id);
        match outcome {
            PinGridOutcome::Pinned => {
                self.clear_last_error();
                self.status_notice = Some("Pinned to Grid".to_owned());
                self.selected_agent_id = Some(agent_id.to_owned());
                self.set_tab(PanelTab::Grid, cx);
            }
            PinGridOutcome::Unpinned => {
                self.clear_last_error();
                self.status_notice = Some("Unpinned from Grid".to_owned());
                cx.notify();
            }
            PinGridOutcome::AtLimit => {
                self.report_failure(Failure::action(GRID_PIN_LIMIT_ERROR, None), cx);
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
                self.clear_last_error();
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
        if self.is_paused() {
            self.resume_thread(&mission, cx);
        } else {
            self.pause_thread(&mission, cx);
        }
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
    pub fn resume_all_recovery(&mut self, recovery_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.retry_unresolved(recovery_id);
        self.run("resume all", rpc, cx, |session, resumed, cx| {
            if let Err(error) = resumed.refresh {
                let text = format!("refresh recovery after resuming: {error}");
                session.report_failure(Failure::read(text), cx);
            }
        });
    }

    /// Shadow demo controls only; a gRPC session has no fault driver.
    pub fn inject_scenario(&mut self, input: ScenarioInput, cx: &mut Context<Self>) {
        let Some(shadow) = self.shadow.clone() else {
            let text = "scenario: Shadow controls unavailable on gRPC";
            return self.report_failure(Failure::action(text, None), cx);
        };
        self.run("scenario", shadow.inject(input), cx, |_, _, _| {});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_budget_issue_counts_nodes_not_started() {
        let receipt = |kind: &str| v1::Receipt {
            phase: Some(v1::ReceiptPhase::Accepted as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                blockers: Some(v1::Ref {
                    kind: kind.to_owned(),
                    id: "n1,n2".to_owned(),
                    ..Default::default()
                }),
                blocker_count: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(left_over_budget(&receipt("design_verification_budget")), 2);
        assert_eq!(left_over_budget(&receipt("design_gate")), 0);
        assert_eq!(left_over_budget(&v1::Receipt::default()), 0);
        assert_eq!(not_started_title(1), "1 node not started");
        assert_eq!(not_started_title(2), "2 nodes not started");
    }
}
