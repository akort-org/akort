//! Stops one agent or all agents of a mission.

use gpui::Context;

use super::DesktopSession;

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

    pub fn stop_all_agents(&mut self, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        self.stop_mission(&mission_id, cx);
    }

    pub fn stop_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        let turn = self
            .agent(agent_id)
            .and_then(|a| self.current_turn(&a.thread_id))
            .unwrap_or_default();
        let rpc = self.store.stop_agent(agent_id, &turn);
        self.run_receipt("stop", rpc, cx, |_, _, _| {});
    }
}
