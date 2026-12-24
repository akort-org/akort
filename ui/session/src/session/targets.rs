//! Which mission, agent and thread the session points at, and the interests that follow a thread.

use akort_client::StoreSnapshot;
use gpui::Context;

use super::{
    AgentTarget, DesktopSession, MAX_GRID_PINS, close_thread_interest_pair,
    coordinator_thread_id_in_snapshot, is_watcher_paused, open_thread_interest_pair, settled,
    thread_interests_live, transcript_attachments_for_thread,
};
use crate::v1;
use akort_ui_kit::theme::AgentState;

impl DesktopSession {
    // ---- selectors -------------------------------------------------------

    pub fn active_mission(&self) -> Option<&v1::Mission> {
        self.snapshot.missions.get(&self.active_mission_id)
    }

    pub fn active_project_id(&self) -> Option<String> {
        if let Some(id) = self
            .active_mission()
            .map(|m| m.project_id.trim())
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
        if let Some(id) = self
            .snapshot
            .missions
            .values()
            .map(|m| m.project_id.trim())
            .find(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
        self.all_projects()
            .into_iter()
            .filter_map(|p| p.r#ref.map(|r| r.id))
            .find(|id| !id.trim().is_empty())
    }

    pub fn agent(&self, agent_id: &str) -> Option<&v1::Agent> {
        self.snapshot.agents.get(agent_id)
    }

    pub fn agent_state(agent: &v1::Agent) -> Option<AgentState> {
        AgentState::from_wire(agent.state)
    }

    pub fn coordinator_agent_id(&self) -> Option<String> {
        self.active_mission().map(|m| m.root_id.clone())
    }

    pub fn coordinator_thread_id(&self) -> Option<String> {
        self.coordinator_thread_id_for_mission(&self.active_mission_id)
    }

    pub fn coordinator_thread_id_for_mission(&self, mission_id: &str) -> Option<String> {
        coordinator_thread_id_in_snapshot(&self.snapshot, mission_id)
    }

    /// The agent the composer and Steer target: the selection, else the mission's Coordinator.
    pub fn composer_target_agent_id(&self) -> Option<String> {
        self.selected_agent_id
            .clone()
            .or_else(|| self.coordinator_agent_id())
    }

    pub fn is_paused(&self) -> bool {
        self.active_mission()
            .and_then(|m| m.pause_phase)
            .and_then(|p| v1::PausePhase::try_from(p).ok())
            .is_some_and(|p| matches!(p, v1::PausePhase::Paused | v1::PausePhase::PausePending))
    }

    pub fn is_watcher_agent_paused(&self, agent_id: &str) -> bool {
        if let Some(&enabled) = self.watcher_enabled_overrides.get(agent_id) {
            return !enabled;
        }
        self.agent(agent_id).is_some_and(is_watcher_paused)
    }

    /// Store is live and the environment interest has applied its snapshot; capture waits for this.
    pub fn is_settled(&self) -> bool {
        settled(&self.snapshot)
    }

    pub fn is_shadow(&self) -> bool {
        self.shadow.is_some()
    }

    pub fn inline_interest_gen(&self) -> u64 {
        self.inline_interest_gen
    }

    pub fn mission_id_for_agent(&self, agent_id: &str) -> String {
        self.snapshot
            .agent_mission(agent_id)
            .or_else(|| self.store.snapshot().agent_mission(agent_id))
            .unwrap_or_else(|| self.active_mission_id.clone())
    }

    pub fn resolve_agent_target(&self, agent_id: &str) -> Option<AgentTarget> {
        let thread_id = self
            .snapshot
            .agents
            .get(agent_id)
            .map(|a| a.thread_id.clone())
            .or_else(|| {
                self.store
                    .snapshot()
                    .agents
                    .get(agent_id)
                    .map(|a| a.thread_id.clone())
            })?;
        Some(AgentTarget {
            mission_id: self.mission_id_for_agent(agent_id),
            agent_id: agent_id.to_owned(),
            thread_id,
        })
    }

    pub fn is_pinned_to_grid(&self, agent_id: &str) -> bool {
        self.pinned_grid_ids.iter().any(|id| id == agent_id)
    }

    pub fn can_pin_to_grid(&self) -> bool {
        self.pinned_grid_ids.len() < MAX_GRID_PINS
    }

    pub fn is_active_transcript_ready(&self) -> bool {
        if self.inline_agent.is_none() {
            return true;
        }
        match (
            self.inline_transcript_interest.as_deref(),
            self.inline_queue_interest.as_deref(),
        ) {
            (Some(transcript_id), Some(queue_id)) => {
                thread_interests_live(&self.snapshot, transcript_id, queue_id)
            }
            _ => false,
        }
    }

    pub fn open_thread_interests(
        &self,
        prefix: &str,
        mission_id: &str,
        thread_id: &str,
    ) -> (String, String) {
        let (transcript_id, queue_id) =
            open_thread_interest_pair(&self.store, prefix, mission_id, thread_id);
        self.turns
            .cover_chat(&self.store, &transcript_id, &queue_id, thread_id);
        (transcript_id, queue_id)
    }

    pub fn close_thread_interests(&self, transcript_id: &str, queue_id: &str) {
        self.turns.uncover(transcript_id);
        close_thread_interest_pair(&self.store, transcript_id, queue_id);
    }

    pub fn agent_id_for_thread(&self, thread_id: &str) -> Option<String> {
        if let Some(target) = self
            .inline_agent
            .as_ref()
            .filter(|t| t.thread_id == thread_id)
        {
            return Some(target.agent_id.clone());
        }
        self.snapshot
            .agents
            .iter()
            .find(|(_, agent)| agent.thread_id == thread_id)
            .map(|(id, _)| id.clone())
    }

    pub fn needs_you_kind(req: &v1::OwnerRequest) -> akort_client::NeedsYouKind {
        StoreSnapshot::needs_you_kind(req)
    }

    pub fn thread_markers(&self, thread_id: &str) -> Vec<&v1::Marker> {
        self.snapshot.thread_markers(thread_id)
    }

    pub fn transcript_items_for_thread(&self, thread_id: &str) -> Vec<&v1::TranscriptItem> {
        self.snapshot.thread_transcript(thread_id)
    }

    pub fn transcript_attachments_for_thread(
        &self,
        thread_id: &str,
    ) -> Vec<(&v1::TranscriptItem, &v1::Attachment)> {
        transcript_attachments_for_thread(&self.snapshot, thread_id)
    }

    pub fn refresh_markers(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.markers(thread_id);
        self.run("refresh markers", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_markers_from(
        &mut self,
        thread_id: &str,
        page_token: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.markers_from(thread_id, page_token);
        self.run("refresh markers", rpc, cx, |_, _, _| {});
    }
}
