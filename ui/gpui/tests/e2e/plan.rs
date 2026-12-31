//! What the owner and the agents do on the host: missions, plan steps and designs.

use std::path::Path;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_plan_engine::plan_engine::commit_dag::{CommitDagInput, CommitDagOutcome};
use akort_daemon_runtime::daemon::Command;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::design::source::RootedFs;
use akort_design_host::{Companions, capture};
use akort_proto::v1::{self, ReceiptPhase, WorktreePolicy};
use serde_json::json;

use crate::host::Host;

/// The plan step that the design cases are about.
pub const STEP: &str = "map-step";
/// The design that agents attach.
pub const DESIGN: &str = "design/x.akd";
/// How the host tells an agent that its steps were started.
pub const LAUNCHED: &str = "These plan nodes you own were launched";

/// One agent of a mission.
#[derive(Debug, Clone)]
pub struct Member {
    pub agent: String,
    pub thread: String,
    pub mission: String,
}

fn local() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.to_owned(),
        ..Default::default()
    }
}

fn step() -> v1::Target {
    v1::Target {
        node_id: Some(STEP.to_owned()),
        ..local()
    }
}

fn meta(target: v1::Target, expected_revision: u64, device_id: String) -> v1::CommandMeta {
    v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(target),
        expected_revision,
        device_id,
    }
}

fn owner_meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(meta(target, expected_revision, Actor::owner().device))
}

fn accepted(receipt: v1::Receipt) -> v1::Receipt {
    let phase = receipt.phase();
    let is_accepted = matches!(phase, ReceiptPhase::Accepted | ReceiptPhase::Completed);
    assert!(is_accepted, "{receipt:?}");
    receipt
}

/// Writes a small design below `folder`; another `color` makes another digest.
pub fn write_design(folder: &Path, color: &str) {
    let source = format!(
        "artboard \"Home\" id=\"home\" w=64 h=48 layout=none fill=#ffffff {{\n  \
         rect \"Card\" id=\"home.card\" x=8 y=8 w=20 h=20 fill={color}\n}}\n"
    );
    write_file(folder, DESIGN, source.as_bytes());
}

pub fn write_file(folder: &Path, path: &str, bytes: &[u8]) {
    let path = folder.join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create folder");
    std::fs::write(path, bytes).expect("write file");
}

/// The digest of the design as it lies in `folder`.
pub fn digest_in(folder: &Path, path: &str) -> String {
    let files = RootedFs::open(folder).expect("open the folder");
    let captured = capture(&files, path, Companions::default()).expect("capture");
    captured.bundle.digest()
}

impl Host {
    fn submit<R: Command + 'static>(&self, request: R) -> v1::Receipt {
        let owner = Actor::owner();
        let answer = self.wait(self.daemon().submit(&owner, request));
        accepted(answer.expect("an answer"))
    }

    fn main_folder(&self) -> String {
        self.repo.main().to_str().expect("utf8").to_owned()
    }

    /// A project that is a whole repository, bound to it.
    pub fn add_project(&self) -> String {
        let added = self.submit(v1::UpsertProjectRequest {
            meta: owner_meta(local(), 0),
            name: "Courier".to_owned(),
            settings: Some(v1::ProjectSettings {
                tracked_folders: vec![v1::TrackedFolder {
                    path: self.main_folder(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        });
        let project = added.result.expect("project").id;
        self.submit(v1::SetProjectRepoRequest {
            meta: owner_meta(local(), 0),
            project_id: project.clone(),
            repo_root: self.main_folder(),
        });
        project
    }

    /// The root of a new mission, whose first turn has ended with `reply`.
    pub fn mission(&self, policy: WorktreePolicy, reply: &str) -> Member {
        let target = v1::Target {
            project_id: Some(self.project.clone()),
            ..local()
        };
        let target_folders = match policy {
            WorktreePolicy::SharedCheckout => vec![self.main_folder()],
            WorktreePolicy::IsolatedPerLane => Vec::new(),
        };
        let created = self.submit(v1::CreateMissionRequest {
            meta: owner_meta(target, 0),
            goal: "Build the courier map".to_owned(),
            title: Some("Courier map".to_owned()),
            runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
            interaction_mode: Some(v1::InteractionMode::Default as i32),
            worktree_policy: Some(policy as i32),
            target_folders,
            initial_route: Some(v1::RouteTarget {
                environment_id: ids::ENV_LOCAL.into(),
                harness_key: ids::HARNESS_CLAUDE.into(),
                model_key: ids::MODEL_CLAUDE_OPUS.into(),
                pool_key: ids::POOL_CLAUDE.into(),
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mission = created.result.expect("mission").id;
        let root = self.daemon().read(|state| {
            let mission = state.get::<v1::Mission>(&mission).expect("mission row");
            mission.root_id.clone()
        });
        let root = self.member(root, mission);
        self.end_turn(&root.agent, reply);
        root
    }

    fn member(&self, agent: String, mission: String) -> Member {
        let row = self.daemon().read(|s| s.get::<v1::Agent>(&agent).cloned());
        Member {
            thread: row.expect("agent row").thread_id,
            agent,
            mission,
        }
    }

    /// A Lead below `root` that is at work, so that it has a session and a folder.
    pub fn spawn_lead(&self, root: &Member) -> Member {
        const TASK: &str = "Own the courier map";
        let target = v1::Target {
            mission_id: Some(root.mission.clone()),
            ..local()
        };
        let spawned = self.submit(v1::SpawnRequest {
            meta: owner_meta(target, 0),
            parent_id: root.agent.clone(),
            role_key: "lead".to_owned(),
            action: Some(v1::SpawnAction::SpawnLead as i32),
            task_text: Some(TASK.to_owned()),
            ..Default::default()
        });
        let agent = spawned.result.expect("agent").id;
        let lead = self.member(agent, root.mission.clone());
        self.turn(&lead, TASK);
        lead
    }

    /// The agent as the MCP server knows it by its bearer.
    fn caller(&self, member: &Member) -> Actor {
        let (role_key, owner_epoch, pin_generation) = self.daemon().read(|state| {
            let agent = state.get::<v1::Agent>(&member.agent).expect("agent");
            let mission = state.internal.missions.get(&member.mission);
            let pin = state.get::<v1::Pin>(&member.agent).expect("pin");
            let epoch = mission.expect("mission").owner_epoch;
            (agent.role_key.clone(), epoch, pin.generation)
        });
        let spec = MintTokenSpec {
            agent_id: member.agent.clone(),
            role_key,
            mission_id: member.mission.clone(),
            owner_epoch,
            pin_generation,
        };
        let authority = McpTokenAuthority::new().expect("a key");
        let minted = self.wait(authority.mint_agent_token(self.daemon(), spec));
        let minted = minted.expect("a bearer");
        let actor = self.wait(authority.verify_agent_token(self.daemon(), minted.bearer()));
        actor.expect("a known agent")
    }

    /// The Lead commits a plan with [`STEP`], which it then owns and which changes `file`.
    pub fn commit_step(&self, lead: &Member, file: &str) {
        let revision = self
            .daemon()
            .read(|state| state.internal.missions[&lead.mission].plan_revision);
        let plan = json!({
            "mission_id": lead.mission,
            "repo_id": "courier",
            "expected_revision": revision,
            "client_request_id": akort_proto::new_request_id(),
            "nodes": [{ "id": STEP, "title": "Courier map", "kind": "lane", "owned_files": [file] }],
        });
        let plan: CommitDagInput = serde_json::from_value(plan).expect("a plan");
        let caller = self.caller(lead);
        let outcome = self.wait(self.daemon().commit_dag(&caller, plan));
        let outcome = outcome.expect("an answer");
        assert!(
            matches!(outcome, CommitDagOutcome::Accepted(_)),
            "{outcome:?}"
        );
    }

    /// Gives the step one more file, which makes it another step to its design.
    pub fn edit_step(&self, file: &str) {
        let (row, repo_id) = self.daemon().read(|state| {
            let row = state.get::<v1::PlanNode>(STEP).cloned().expect("the step");
            let meta = state.internal.nodes.get(STEP).expect("the step");
            (row, meta.repo_id.clone())
        });
        self.submit(v1::GrantFilesRequest {
            meta: owner_meta(step(), row.revision),
            repo_id,
            ownership_version: row.ownership_version,
            paths: vec![file.to_owned()],
            batch_ref: None,
        });
    }

    /// What the tool `akort.attach_design` does: the agent attaches [`DESIGN`] from its own folder.
    pub fn attach_design(&self, member: &Member) {
        let caller = self.caller(member);
        let meta = meta(step(), 0, caller.device.clone());
        let attached = self
            .daemon()
            .attach_workspace_design(&caller, meta, DESIGN.to_owned());
        accepted(self.wait(attached).expect("an answer"));
    }

    pub fn is_step_running(&self) -> bool {
        self.daemon().read(|state| {
            let step = state.internal.nodes.get(STEP);
            step.expect("the step").running
        })
    }
}
