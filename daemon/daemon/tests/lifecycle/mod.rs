//! Agents of isolated missions from the command to the turn: real git, real workers, and a provider that only records.
//!
//! [`rig`] holds the daemon, the workers and the provider's side; the commands a test can send are here.

mod designs;
mod full_run;
mod quota;
mod removal;
mod replaced;
mod rig;
mod worktrees;

use std::path::Path;

use akort_daemon_runtime::daemon::Command;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, WorktreePolicy};

use self::rig::Rig;
use crate::common::{assert_accepted, entity, local, meta, mission, owner, staged_message};

/// One agent of a mission.
#[derive(Debug, Clone)]
pub struct Member {
    pub agent: String,
    pub thread: String,
    pub mission: String,
}

impl Member {
    fn target(&self) -> v1::Target {
        v1::Target {
            thread_id: Some(self.thread.clone()),
            entity_id: Some(self.agent.clone()),
            ..mission(&self.mission)
        }
    }
}

/// Commands, sent as the owner.
impl Rig {
    /// Submits as the owner, whatever the answer.
    pub async fn ask<R: Command + 'static>(&self, request: R) -> v1::Receipt {
        let answered = self.daemon().submit(&owner(), request).await;
        answered.expect("an answer")
    }

    /// Submits as the owner and expects acceptance.
    pub async fn submit<R: Command + 'static>(&self, request: R) -> v1::Receipt {
        let receipt = self.ask(request).await;
        assert_accepted(&receipt);
        receipt
    }

    /// A project that tracks `folders`; the first one is where its agents work.
    pub async fn add_project(&self, name: &str, folders: &[&Path]) -> String {
        let tracked = folders.iter().map(|folder| v1::TrackedFolder {
            path: folder.to_str().expect("utf8").to_owned(),
            ..Default::default()
        });
        let receipt = self
            .submit(v1::UpsertProjectRequest {
                meta: meta(local(), 0),
                name: name.to_owned(),
                settings: Some(v1::ProjectSettings {
                    tracked_folders: tracked.collect(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await;
        receipt.result.expect("project").id
    }

    /// Without a `goal` the mission starts as an empty thread.
    pub fn mission_request(
        &self,
        project: &str,
        policy: WorktreePolicy,
        goal: &str,
    ) -> v1::CreateMissionRequest {
        let target = v1::Target {
            project_id: Some(project.to_owned()),
            ..local()
        };
        v1::CreateMissionRequest {
            meta: meta(target, 0),
            goal: goal.to_owned(),
            title: Some("Lifecycle".to_owned()),
            runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
            interaction_mode: Some(v1::InteractionMode::Default as i32),
            worktree_policy: Some(policy as i32),
            initial_route: Some(v1::RouteTarget {
                environment_id: ids::ENV_LOCAL.into(),
                harness_key: ids::HARNESS_CLAUDE.into(),
                model_key: ids::MODEL_CLAUDE_OPUS.into(),
                pool_key: ids::POOL_CLAUDE.into(),
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The root of a new isolated mission in the rig's project.
    pub async fn isolated_mission(&self, goal: &str) -> Member {
        let request = self.mission_request(&self.project, WorktreePolicy::IsolatedPerLane, goal);
        let mission = self.submit(request).await.result.expect("mission").id;
        let root = self.daemon().read(|state| {
            let mission = state.get::<v1::Mission>(&mission).expect("mission row");
            mission.root_id.clone()
        });
        self.member(root, mission)
    }

    fn member(&self, agent: String, mission: String) -> Member {
        let thread = self.agent_row(&agent).thread_id;
        Member {
            agent,
            thread,
            mission,
        }
    }

    /// A spawn as `role`'s own tool would ask for it; change it where a test needs more.
    pub fn spawn_request(&self, parent: &Member, role: &str, task: &str) -> v1::SpawnRequest {
        let (action, owned_files) = match role {
            "lead" => (v1::SpawnAction::SpawnLead, Vec::new()),
            "implementer" => (v1::SpawnAction::Implement, vec!["a.txt".to_owned()]),
            "researcher" => (v1::SpawnAction::Research, Vec::new()),
            _ => panic!("the rig does not know how {role} is spawned"),
        };
        v1::SpawnRequest {
            meta: meta(mission(&parent.mission), 0),
            parent_id: parent.agent.clone(),
            role_key: role.to_owned(),
            action: Some(action as i32),
            owned_files,
            task_text: Some(task.to_owned()),
            ..Default::default()
        }
    }

    pub async fn spawn_as(&self, request: v1::SpawnRequest) -> Member {
        let parent = request.parent_id.clone();
        let agent = self.submit(request).await.result.expect("agent").id;
        self.member(agent, self.meta_of(&parent).mission_id)
    }

    pub async fn spawn(&self, parent: &Member, role: &str, task: &str) -> Member {
        self.spawn_as(self.spawn_request(parent, role, task)).await
    }

    /// A message from the owner; it queues while the agent is busy.
    pub async fn send(&self, to: &Member, text: &str) {
        let target = to.target();
        let message = staged_message(self.daemon(), &owner(), target.clone(), text).await;
        self.submit(v1::SendRequest {
            meta: meta(target, 0),
            message_ref: Some(message),
            delivery_mode: Some(v1::SendDeliveryMode::Auto as i32),
            ..Default::default()
        })
        .await;
    }

    pub async fn restart(&self, member: &Member, policy: v1::ContextPolicy) {
        self.submit(v1::RestartAgentRequest {
            meta: meta(entity(&member.agent), 0),
            context_policy: Some(policy as i32),
        })
        .await;
    }

    pub async fn stop(&self, member: &Member) {
        self.submit(v1::StopAgentRequest {
            meta: meta(entity(&member.agent), 0),
            ..Default::default()
        })
        .await;
    }

    pub async fn resume(&self, member: &Member) {
        self.submit(v1::ResumeAgentRequest {
            meta: meta(entity(&member.agent), 0),
            ..Default::default()
        })
        .await;
    }
}
