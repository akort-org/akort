use std::num::NonZeroU64;

use crate::client::Rpc;
use crate::command::Command;
use crate::store::AkortStore;
use crate::store::bounded::rrev;
use crate::store::validate::require_text;
use crate::v1;

impl AkortStore {
    pub fn rename_mission(
        &self,
        mission_id: &str,
        title: &str,
        expected_revision: Option<u64>,
    ) -> Rpc<v1::Receipt> {
        let built = require_text("mission_id", mission_id).and_then(|()| {
            Command::rename_mission(
                self.meta(
                    self.mission_target(mission_id),
                    expected_revision.unwrap_or(0),
                ),
                title,
            )
        });
        self.submit_built(built)
    }

    pub fn regenerate_mission_title(&self, mission_id: &str) -> Rpc<v1::Receipt> {
        let built = require_text("mission_id", mission_id).and_then(|()| {
            Command::regenerate_mission_title(self.meta(self.mission_target(mission_id), 0))
        });
        self.submit_built(built)
    }

    /// Steers the named active turn; a stale turn is rejected and the caller keeps its draft.
    pub fn steer_agent(
        &self,
        agent_id: &str,
        turn_id: &str,
        method: v1::SteerMethod,
        text: Option<String>,
        promote_item_id: Option<String>,
    ) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let (agent_id, turn_id) = (agent_id.to_owned(), turn_id.to_owned());
        Box::pin(async move {
            let target = store.agent_target(&agent_id);
            let message_ref = match text {
                Some(text) => Some(
                    store
                        .stage_for(
                            v1::StagePurpose::MessageBody,
                            target.clone(),
                            text.into_bytes(),
                        )
                        .await?,
                ),
                None => None,
            };
            let request = v1::SteerRequest {
                meta: store.meta(target, 0),
                turn_id,
                method: Some(method as i32),
                message_ref,
                promote_item_id,
            };
            store.submit(Command::Steer(request)).await
        })
    }

    pub(super) fn agent_target(&self, agent_id: &str) -> v1::Target {
        let snapshot = self.snapshot();
        v1::Target {
            entity_id: Some(agent_id.to_owned()),
            thread_id: snapshot.agents.get(agent_id).map(|a| a.thread_id.clone()),
            ..self.target()
        }
    }

    /// Carries no revision that a person has seen; the desktop must use `stop_agent_fenced`.
    pub fn stop_agent(&self, agent_id: &str, turn_id: &str) -> Rpc<v1::Receipt> {
        self.stop_agent_at(agent_id, turn_id, 0)
    }

    /// Stops what the owner saw at `revision` of the agent's mission; the host refuses if a person started work after it.
    pub fn stop_agent_fenced(
        &self,
        agent_id: &str,
        turn_id: &str,
        revision: NonZeroU64,
    ) -> Rpc<v1::Receipt> {
        self.stop_agent_at(agent_id, turn_id, revision.get())
    }

    fn stop_agent_at(
        &self,
        agent_id: &str,
        turn_id: &str,
        expected_revision: u64,
    ) -> Rpc<v1::Receipt> {
        let request = v1::StopAgentRequest {
            meta: self.meta(self.agent_target(agent_id), expected_revision),
            turn_id: turn_id.to_owned(),
        };
        self.submit(Command::StopAgent(request))
    }

    pub(super) fn mission_target(&self, mission_id: &str) -> v1::Target {
        v1::Target {
            mission_id: Some(mission_id.to_owned()),
            ..self.target()
        }
    }

    pub(super) fn mission_revision(&self, mission_id: &str) -> u64 {
        self.snapshot()
            .missions
            .get(mission_id)
            .map_or(0, |m| rrev(&m.r#ref))
    }

    pub fn pause_tree(&self, mission_id: &str) -> Rpc<v1::Receipt> {
        let request = v1::PauseTreeRequest {
            meta: self.meta(
                self.mission_target(mission_id),
                self.mission_revision(mission_id),
            ),
        };
        self.submit(Command::PauseTree(request))
    }

    pub fn resume_tree(&self, mission_id: &str) -> Rpc<v1::Receipt> {
        let request = v1::ResumeTreeRequest {
            meta: self.meta(
                self.mission_target(mission_id),
                self.mission_revision(mission_id),
            ),
        };
        self.submit(Command::ResumeTree(request))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_mission(
        &self,
        project_id: &str,
        goal: &str,
        title: Option<String>,
        runtime_mode: v1::RuntimeMode,
        interaction_mode: v1::InteractionMode,
        worktree_policy: v1::WorktreePolicy,
        initial_route: Option<v1::RouteTarget>,
    ) -> Rpc<v1::Receipt> {
        self.create_mission_with_folders(
            project_id,
            goal,
            title,
            runtime_mode,
            interaction_mode,
            worktree_policy,
            initial_route,
            Vec::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_mission_with_folders(
        &self,
        project_id: &str,
        goal: &str,
        title: Option<String>,
        runtime_mode: v1::RuntimeMode,
        interaction_mode: v1::InteractionMode,
        worktree_policy: v1::WorktreePolicy,
        initial_route: Option<v1::RouteTarget>,
        target_folders: Vec<String>,
    ) -> Rpc<v1::Receipt> {
        self.create_mission_with_stages_and_folders(
            project_id,
            goal,
            None,
            title,
            runtime_mode,
            interaction_mode,
            worktree_policy,
            initial_route,
            target_folders,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_mission_with_stages_and_folders(
        &self,
        project_id: &str,
        goal: &str,
        stages_ref: Option<v1::Ref>,
        title: Option<String>,
        runtime_mode: v1::RuntimeMode,
        interaction_mode: v1::InteractionMode,
        worktree_policy: v1::WorktreePolicy,
        initial_route: Option<v1::RouteTarget>,
        target_folders: Vec<String>,
    ) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            project_id: Some(project_id.to_owned()),
            ..self.target()
        };
        let meta = self.meta(target, 0);
        self.submit_built(Command::create_mission_with_folders(
            meta,
            goal,
            stages_ref,
            runtime_mode,
            interaction_mode,
            worktree_policy,
            title,
            initial_route,
            target_folders,
        ))
    }

    pub fn create_thread(
        &self,
        parent_agent_id: &str,
        role_key: &str,
        route_ref: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        self.spawn(parent_agent_id, role_key, route_ref)
    }

    pub fn restart_agent(&self, agent_id: &str, policy: v1::ContextPolicy) -> Rpc<v1::Receipt> {
        let request = v1::RestartAgentRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            context_policy: Some(policy as i32),
        };
        self.submit(Command::RestartAgent(request))
    }

    pub fn set_watcher(
        &self,
        watcher_or_agent_id: &str,
        action: v1::WatcherAction,
    ) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            entity_id: Some(watcher_or_agent_id.to_owned()),
            ..self.target()
        };
        let request = v1::SetWatcherRequest {
            meta: self.meta(target, 0),
            rule_ref: Some(v1::Ref {
                kind: "watcher".to_owned(),
                id: watcher_or_agent_id.to_owned(),
                revision: 0,
                environment_id: self.inner.scope.environment_id.clone(),
            }),
            action: Some(action as i32),
        };
        self.submit(Command::SetWatcher(request))
    }

    /// Reads the newest revision itself, not one that a person has seen; the desktop must use `stop_all_fenced`.
    pub fn stop_all(&self, mission_id: &str) -> Rpc<v1::Receipt> {
        self.stop_all_at(mission_id, self.mission_revision(mission_id))
    }

    /// Stops what the owner saw at `revision`; the host refuses if a person started work after it.
    pub fn stop_all_fenced(&self, mission_id: &str, revision: NonZeroU64) -> Rpc<v1::Receipt> {
        self.stop_all_at(mission_id, revision.get())
    }

    fn stop_all_at(&self, mission_id: &str, revision: u64) -> Rpc<v1::Receipt> {
        let request = v1::StopAllRequest {
            meta: self.meta(self.mission_target(mission_id), revision),
            scope_ref: Some(v1::Ref {
                kind: "mission".to_owned(),
                id: mission_id.to_owned(),
                revision,
                environment_id: self.inner.scope.environment_id.clone(),
            }),
        };
        self.submit(Command::StopAll(request))
    }

    pub fn resume_agent(&self, agent_id: &str) -> Rpc<v1::Receipt> {
        let request = v1::ResumeAgentRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            checkpoint_ref: None,
        };
        self.submit(Command::ResumeAgent(request))
    }

    pub fn set_agent_route(
        &self,
        agent_id: &str,
        target_route: v1::RouteTarget,
        context_policy: v1::ContextPolicy,
        apply_timing: v1::RouteApplyTiming,
        target_account_key: Option<String>,
    ) -> Rpc<v1::Receipt> {
        let expected_generation = self
            .snapshot()
            .pins
            .get(agent_id)
            .map_or(0, |p| p.generation);
        let request = v1::SetAgentRouteRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            agent_id: agent_id.to_owned(),
            target_route: Some(target_route),
            context_policy: Some(context_policy as i32),
            apply_timing: Some(apply_timing as i32),
            expected_generation,
            target_account_key,
        };
        self.submit(Command::SetAgentRoute(request))
    }

    pub fn answer_request(&self, request_id: &str, answer: v1::RequestAnswer) -> Rpc<v1::Receipt> {
        let revision = self
            .snapshot()
            .requests
            .get(request_id)
            .map_or(0, |r| rrev(&r.r#ref));
        let target = v1::Target {
            entity_id: Some(request_id.to_owned()),
            ..self.target()
        };
        let request = v1::AnswerRequestRequest {
            meta: self.meta(target, revision),
            request_id: request_id.to_owned(),
            answer: Some(answer),
        };
        self.submit(Command::AnswerRequest(request))
    }

    /// Fetches a mission's observed ROI summary and caches it until a usage change invalidates it.
    pub fn mission_roi_summary(&self, mission_id: &str) -> Rpc<v1::MissionRoiSummary> {
        let inner = self.inner.clone();
        let target = self.mission_target(mission_id);
        let mission_id = mission_id.to_owned();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let summary = inner.client.get_mission_roi_summary(target).await?;
            let mut state = inner.state.lock();
            if state.apply_roi_summary(&mission_id, generation, summary.clone()) {
                inner.publish(&mut state);
            }
            Ok(summary)
        })
    }

    pub fn spawn(
        &self,
        parent_id: &str,
        role_key: &str,
        route_ref: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        let request = v1::SpawnRequest {
            meta: self.meta(self.agent_target(parent_id), 0),
            parent_id: parent_id.to_owned(),
            role_key: role_key.to_owned(),
            stages_ref: None,
            route_ref,
            wave_id: None,
            expected_wave_generation: None,
            stages: Vec::new(),
            ..Default::default()
        };
        self.submit(Command::Spawn(request))
    }

    pub fn failback(&self, agent_id: &str, pin_generation: u64) -> Rpc<v1::Receipt> {
        let request = v1::FailbackRequest {
            meta: self.meta(self.agent_target(agent_id), 0),
            pin_generation,
        };
        self.submit(Command::Failback(request))
    }

    pub fn handoff_mission(
        &self,
        mission_id: &str,
        destination_id: &str,
        checkpoint_ref: Option<v1::Ref>,
        handoff_fence: u64,
    ) -> Rpc<v1::Receipt> {
        let request = v1::HandoffMissionRequest {
            meta: self.meta(self.mission_target(mission_id), 0),
            destination_id: destination_id.to_owned(),
            checkpoint_ref,
            handoff_fence,
        };
        self.submit(Command::HandoffMission(request))
    }
}
