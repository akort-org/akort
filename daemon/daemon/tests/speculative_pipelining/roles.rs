//! The parties around a lane: its forge, its bound reviewers and an adopting agent.

use std::collections::VecDeque;
use std::sync::Mutex;

use akort_daemon_kernel::Io;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::mesh::SecretVault as _;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;
use akort_daemon_kernel::state::{AgentMeta, ReviewBinding};
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec, MintedAgentToken};
use akort_daemon_plan_engine::plan_engine::{self, AdoptEvidence, AdoptRequest};
use akort_daemon_plan_engine::pr_sync::{
    self, ForgeCheck, ForgeClient, ForgeError, ForgeMergeOutcome, ForgePr, ForgePrState,
    ForgeToken, Observed,
};
use akort_daemon_runtime::bound;
use akort_daemon_supervisor::pr_poller;
use akort_proto::v1;
use serde_json::{Value, json};

use super::support::*;
use crate::common::{assert_accepted, entity, meta, node, owner};

const ROOT_AGENT: &str = "root-agent";

/// Answers merges in order, `Merged` when nothing else was scripted, and records every one.
#[derive(Default)]
pub struct Forge {
    pub answers: Mutex<VecDeque<ForgeMergeOutcome>>,
    pub merges: Mutex<Vec<(u64, String)>>,
    pub pull: Mutex<Option<ForgePr>>,
}

impl Forge {
    pub fn merges(&self) -> Vec<(u64, String)> {
        self.merges.lock().expect("merges").clone()
    }
}

impl ForgeClient for Forge {
    fn pull_request<'a>(
        &'a self,
        _token: &'a ForgeToken,
        _repo_id: &'a str,
        _number: u64,
    ) -> Io<'a, Result<ForgePr, ForgeError>> {
        let pull = self.pull.lock().expect("pull").clone();
        Box::pin(async move { pull.ok_or(ForgeError::NotFound) })
    }

    fn merge_pr<'a>(
        &'a self,
        _token: &'a ForgeToken,
        _repo_id: &'a str,
        number: u64,
        head_sha: &'a str,
    ) -> Io<'a, Result<ForgeMergeOutcome, ForgeError>> {
        let merge = (number, head_sha.to_owned());
        self.merges.lock().expect("merges").push(merge);
        let answer = self.answers.lock().expect("answers").pop_front();
        Box::pin(async move { Ok(answer.unwrap_or(ForgeMergeOutcome::Merged)) })
    }
}

/// What GitHub reports for a PR at `head` with one green check.
pub fn green(state: ForgePrState, head: &str) -> ForgePr {
    ForgePr {
        state,
        head_sha: head.to_owned(),
        checks: Ok(vec![ForgeCheck {
            name: "build".to_owned(),
            status: v1::CheckStatus::Success,
        }]),
    }
}

/// A reviewer agent bound to one head of one lane, as `request_review` binds it.
pub struct Reviewer {
    actor: Actor,
    lane: String,
    binding: ReviewBinding,
}

fn agent_row(id: &str, role: &str, parent: Option<&str>, state: v1::AgentState) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: ENV.to_owned(),
        }),
        thread_id: format!("thread-{id}"),
        title: id.to_owned(),
        role_key: role.to_owned(),
        parent_id: parent.map(str::to_owned),
        state: Some(state as i32),
        execution_environment_id: ENV.to_owned(),
        ..Default::default()
    }
}

impl World {
    /// An agent with an open turn.
    pub async fn agent(&self, id: &str, role: &str, binding: Option<ReviewBinding>) {
        self.put_agent(id, role, v1::AgentState::Running, binding)
            .await;
    }

    /// An agent between two turns, which `run_ready` can give a node.
    pub async fn idle_agent(&self, id: &str, role: &str) {
        self.put_agent(id, role, v1::AgentState::Waiting, None)
            .await;
    }

    async fn put_agent(
        &self,
        id: &str,
        role: &str,
        state: v1::AgentState,
        binding: Option<ReviewBinding>,
    ) {
        let running = v1::AgentState::Running;
        let parent = agent_row(ROOT_AGENT, "root", None, running);
        let agent = agent_row(id, role, Some(ROOT_AGENT), state);
        self.tx(move |tx| {
            for (row, review_binding) in [(parent, None), (agent, binding)] {
                let id = row.r#ref.as_ref().expect("ref").id.clone();
                let meta = AgentMeta {
                    mission_id: MISSION.to_owned(),
                    turn_id: format!("turn-{id}"),
                    turn_settled: row.state != Some(running as i32),
                    review_binding,
                    ..Default::default()
                };
                tx.internal().agents.insert(id.clone(), meta);
                tx.put(row);
                tx.put(v1::Pin {
                    r#ref: Some(tx.make_ref("pins", &id, 1)),
                    agent_id: id,
                    generation: 1,
                    ..Default::default()
                });
            }
        })
        .await;
    }

    pub async fn token(&self, agent: &str, role: &str) -> MintedAgentToken {
        let spec = MintTokenSpec {
            agent_id: agent.to_owned(),
            role_key: role.to_owned(),
            mission_id: MISSION.to_owned(),
            owner_epoch: 1,
            pin_generation: 1,
        };
        let authority = McpTokenAuthority::new().expect("authority");
        let minted = within(authority.mint_agent_token(&self.daemon, spec)).await;
        minted.expect("token")
    }

    /// Binds a new reviewer to `head` at the lane's current review generation.
    pub async fn reviewer(&self, lane: &str, name: &str, head: &str) -> Reviewer {
        let node = self.node(lane);
        let binding = ReviewBinding {
            lane_id: lane.to_owned(),
            head_sha: head.to_owned(),
            review_slot_id: format!("slot-{name}"),
            round: 1,
            tail_items: Vec::new(),
            plan_id: String::new(),
            structural_revision: node.structural_revision,
            review_generation: node.review_generation,
            admitted_review_id: None,
        };
        self.agent(name, "reviewer", Some(binding.clone())).await;
        let token = self.token(name, "reviewer").await.token_id;
        Reviewer {
            actor: Actor::agent(token, name, "reviewer", MISSION, 1, 1),
            lane: lane.to_owned(),
            binding,
        }
    }

    /// The reviewer approves the head it was bound to.
    pub async fn submit_review(&self, reviewer: &Reviewer) -> v1::Receipt {
        let Reviewer {
            actor,
            lane,
            binding,
        } = reviewer;
        let mut meta = meta(node(lane), self.node(lane).revision);
        meta.as_mut().expect("meta").device_id = actor.device.clone();
        let request = v1::ReviewSubmitRequest {
            meta,
            reviewed_sha: binding.head_sha.clone(),
            review_slot_id: binding.review_slot_id.clone(),
            review_generation: binding.review_generation,
            review_round: binding.round,
            verdict: Some(v1::ReviewVerdict {
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            }),
        };
        let submitted = within(self.daemon.submit(actor, request)).await;
        submitted.expect("review submit")
    }

    /// A running agent adopts the lane at `head`; `git` evidence needs a cgroup, so it is given.
    pub async fn adopt(&self, lane: &str, head: &str) {
        let adopter = format!("adopter-{lane}");
        self.agent(&adopter, "implementer", None).await;
        let (lane, head) = (lane.to_owned(), head.to_owned());
        let adopted = self.tx(move |tx| {
            let workspace = v1::Ref {
                kind: "workspace".to_owned(),
                id: "workspace".to_owned(),
                ..Default::default()
            };
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", PROJECT, 1)),
                name: "app".to_owned(),
                workspace_ref: Some(workspace),
                ..Default::default()
            });
            let evidence = AdoptEvidence {
                head_sha: head,
                dirty_paths: Vec::new(),
                workspace_id: Some("workspace".to_owned()),
                workspace_path: None,
                git_dir: None,
                snapshot_fingerprint: None,
                tree_fingerprint: None,
                observed_node_revision: None,
                observed_agent_stamp: None,
                fence_required: false,
            };
            let request = AdoptRequest {
                agent_id: &adopter,
                node_id: &lane,
                mission_id: MISSION,
            };
            plan_engine::adopt_agent(tx, &owner(), &request, &evidence).map(drop)
        });
        adopted.await.expect("adopt");
    }

    pub async fn link_pr(&self, lane: &str, number: u64) {
        let request = v1::LinkPrRequest {
            meta: meta(node(lane), 0),
            repo_id: REPO.to_owned(),
            number,
        };
        let linked = within(self.daemon.submit(&owner(), request)).await;
        assert_accepted(&linked.expect("link PR"));
        let request = v1::WatchPrRequest {
            meta: meta(entity(&format!("pr-{REPO}-{number}")), 0),
            enabled: true,
        };
        let watched = within(self.daemon.submit(&owner(), request)).await;
        assert_accepted(&watched.expect("watch PR"));
    }

    /// The owner takes back a landing of the PR that has not reached the forge.
    pub async fn withdraw(&self, number: u64, head: &str) {
        let id = format!("pr-{REPO}-{number}");
        let revision = self.daemon.read(|s| {
            let pr = s.get::<v1::PullRequest>(&id).expect("linked PR");
            pr.r#ref.as_ref().expect("ref").revision
        });
        let request = v1::WithdrawMergeRequest {
            meta: meta(entity(&id), revision),
            head_sha: head.to_owned(),
        };
        let withdrawn = within(self.daemon.submit(&owner(), request)).await;
        assert_accepted(&withdrawn.expect("withdraw"));
    }

    /// The forge reports the PR; `Open` stands for a push of `head`.
    pub async fn observe(&self, number: u64, state: ForgePrState, head: &str) {
        let (id, seen) = (format!("pr-{REPO}-{number}"), green(state, head));
        let observed = pr_poller::observe(&self.daemon, &id, &seen);
        let observed = within(observed).await.expect("observe");
        assert_ne!(observed, Observed::Gone, "the PR is linked and watched");
    }

    pub async fn push(&self, number: u64, head: &str) {
        self.observe(number, ForgePrState::Open, head).await;
    }

    pub async fn land(&self, lane: &str, head: &str) -> Value {
        let args = json!({
            "action": "land_lane", "node_id": lane, "head_sha": head,
            "expected_revision": self.node(lane).revision,
        });
        self.mcp("akort.lane_complete", args).await
    }

    pub async fn drain_forge(&self, forge: &Forge) {
        let vault = MemoryVault::new();
        let key = pr_sync::token_key(pr_sync::GITHUB);
        let record = pr_sync::vault_record("env:GH_TOKEN", "ghp_PIPELININGtoken0123456789");
        let token = vault.put(&key, record.as_bytes());
        within(token).await.expect("token");
        let drained = bound::forge_outbox::drain_forge_outbox(&self.daemon, forge, &vault);
        within(drained).await.expect("forge outbox");
    }

    /// Lands `head` through a forge that merges at once.
    pub async fn land_now(&self, lane: &str, number: u64, head: &str) {
        let landing = self.land(lane, head).await;
        assert_eq!(phase(&landing), "accepted", "{landing}");
        assert!(!self.is_done(lane), "only the merge finishes the lane");
        let forge = Forge::default();
        self.drain_forge(&forge).await;
        assert_eq!(forge.merges(), [(number, head.to_owned())]);
        let ended = self.landing(number, head);
        assert!(
            self.is_done(lane),
            "PR {number} merged at {head}: {ended:?}"
        );
    }

    /// `(verify, merge, cleanup)` of the PR's landing at `head`.
    pub fn landing(&self, number: u64, head: &str) -> [v1::LandingStageState; 3] {
        [0, 1, 2].map(|ordinal| {
            let id = format!("land:{REPO}:{number}:{head}:{ordinal}");
            let state = self.daemon.read(|s| {
                let stage = s.get::<v1::LandingStage>(&id).expect("stage");
                stage.state.expect("state")
            });
            v1::LandingStageState::try_from(state).expect("known state")
        })
    }

    pub async fn retry_stage(&self, lane: &str, number: u64, head: &str, ordinal: u8) {
        let id = format!("land:{REPO}:{number}:{head}:{ordinal}");
        let args = json!({
            "action": "retry_landing", "node_id": lane,
            "stage_receipt": { "kind": "landing_stages", "id": id },
        });
        let retried = self.mcp("akort.lane_complete", args).await;
        assert_eq!(phase(&retried), "accepted", "{retried}");
    }

    /// Folds the done node `id` into `milestone`.
    pub async fn compact(&self, milestone: &str, id: &str) -> Value {
        let args = json!({
            "action": "compact_plan", "mission_id": MISSION, "milestone_id": milestone,
            "selection": [{ "node_id": id, "expected_revision": self.node(id).revision }],
        });
        self.mcp("akort.plan_manage", args).await
    }
}
