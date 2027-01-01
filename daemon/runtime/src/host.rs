//! Host service methods for observations and supervisor edges. Adapters, the health supervisor, Root
//! watchers and agents call these; every one commits through the same writer as client commands.

use akort_daemon_mission::{harness, remote};
use akort_proto::v1;
use tonic::Status;

use crate::bound::doc_changes::doc_changes;
use crate::daemon::AkortDaemon;
use crate::error::issue_status;
use crate::plan_engine::{self, SettleOutcome};
use crate::process;
use crate::scheduler::{self, ErrorOutcome};

impl AkortDaemon {
    async fn host_call<R: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut crate::storage::Tx) -> Result<R, crate::error::Rejection>
        + Send
        + 'static,
    ) -> Result<R, Status> {
        self.host(decide).await?.map_err(issue_status)
    }

    /// Applies one classified provider error seen on pin `generation`; stale generations are no-ops.
    pub async fn report_provider_error(
        &self,
        agent_id: &str,
        generation: u64,
        error: v1::ProviderError,
    ) -> Result<ErrorOutcome, Status> {
        let agent = agent_id.to_owned();
        self.host_call(move |tx| scheduler::report_provider_error(tx, &agent, generation, &error))
            .await
    }

    /// Health supervisor green edge for one account probe owner.
    pub async fn report_green(&self, account_key: &str) -> Result<Vec<String>, Status> {
        let account = account_key.to_owned();
        self.host_call(move |tx| scheduler::report_green(tx, &account))
            .await
    }

    /// Settles `(turn_id, turn_generation)` observed on pin `pin_generation`; stale attempts or pins are rejected.
    pub async fn turn_boundary(
        &self,
        agent_id: &str,
        turn_id: &str,
        turn_generation: u64,
        pin_generation: u64,
    ) -> Result<Option<v1::Pin>, Status> {
        let (agent, turn) = (agent_id.to_owned(), turn_id.to_owned());
        self.host_call(move |tx| {
            scheduler::turn_boundary(tx, &agent, &turn, turn_generation, pin_generation)
        })
        .await
    }

    /// `turn_boundary` plus returning a still-Running agent to Waiting, in one transaction; stale attempts are rejected.
    pub async fn settle_turn(
        &self,
        agent_id: &str,
        turn_id: &str,
        turn_generation: u64,
        pin_generation: u64,
    ) -> Result<Option<v1::Pin>, Status> {
        let (agent, turn) = (agent_id.to_owned(), turn_id.to_owned());
        self.host_call(move |tx| {
            akort_daemon_mission::mission::settle_turn(
                tx,
                &agent,
                &turn,
                turn_generation,
                pin_generation,
            )
        })
        .await
    }

    /// The agent's active logical turn and current pin generation.
    pub fn active_turn(&self, agent_id: &str) -> Option<(String, u64)> {
        self.read(|state| {
            let turn = state.internal.agents.get(agent_id)?.turn_id.clone();
            let generation = state.get::<v1::Pin>(agent_id)?.generation;
            Some((turn, generation))
        })
    }

    /// The agent's active turn attempt generation, incremented on each new turn or continuation.
    pub fn active_turn_generation(&self, agent_id: &str) -> Option<u64> {
        self.read(|state| {
            state
                .internal
                .agents
                .get(agent_id)
                .map(|m| m.turn_generation)
        })
    }

    pub async fn advance_congestion_window(&self, account_key: &str) -> Result<u32, Status> {
        let account = account_key.to_owned();
        self.host_call(move |tx| scheduler::advance_congestion_window(tx, &account))
            .await
    }

    pub async fn reserve_account_slot(&self, account_key: &str) -> Result<u32, Status> {
        let account = account_key.to_owned();
        self.host_call(move |tx| scheduler::reserve_account_slot(tx, &account))
            .await
    }

    pub async fn release_account_reservation(&self, account_key: &str) -> Result<u32, Status> {
        let account = account_key.to_owned();
        self.host_call(move |tx| scheduler::release_account_reservation(tx, &account))
            .await
    }

    pub async fn recovery_pause(
        &self,
        recovery_id: &str,
        lead_ids: Vec<String>,
    ) -> Result<v1::RecoveryBatch, Status> {
        let recovery = recovery_id.to_owned();
        self.host_call(move |tx| scheduler::recovery_pause(tx, &recovery, &lead_ids))
            .await
    }

    pub async fn set_fallback_chain(
        &self,
        policy_id: &str,
        entries: Vec<v1::FallbackEntry>,
    ) -> Result<v1::FallbackChain, Status> {
        let policy = policy_id.to_owned();
        self.host_call(move |tx| scheduler::set_fallback_chain(tx, &policy, entries))
            .await
    }

    pub async fn plan_add_node(
        &self,
        mission_id: &str,
        repo_id: &str,
        node: v1::PlanNode,
    ) -> Result<v1::PlanNode, Status> {
        let (mission, repo) = (mission_id.to_owned(), repo_id.to_owned());
        self.host_call(move |tx| plan_engine::add_node(tx, &mission, &repo, node))
            .await
    }

    pub async fn plan_add_edge(
        &self,
        prerequisite: &str,
        dependent: &str,
    ) -> Result<v1::Edge, Status> {
        let (from, to) = (prerequisite.to_owned(), dependent.to_owned());
        self.host_call(move |tx| plan_engine::add_edge(tx, &from, &to, ""))
            .await
    }

    pub async fn claim_effect(&self, effect_key: &str, node_id: &str) -> Result<u64, Status> {
        let (key, node) = (effect_key.to_owned(), node_id.to_owned());
        self.host_call(move |tx| plan_engine::claim_effect(tx, &key, &node))
            .await
    }

    pub async fn settle_effect(
        &self,
        effect_key: &str,
        observation_id: &str,
        outcome: &str,
    ) -> Result<SettleOutcome, Status> {
        let (key, observation, result) = (
            effect_key.to_owned(),
            observation_id.to_owned(),
            outcome.to_owned(),
        );
        self.host_call(move |tx| plan_engine::settle_effect(tx, &key, &observation, &result))
            .await
    }

    pub async fn record_verification(
        &self,
        lane_id: &str,
        attempt_id: &str,
        passed: bool,
    ) -> Result<(), Status> {
        let docs = doc_changes(self, lane_id, attempt_id).await?;
        let (lane, attempt) = (lane_id.to_owned(), attempt_id.to_owned());
        self.host_call(move |tx| {
            plan_engine::verify::settle(tx, &lane, &attempt, passed, docs.as_ref(), None)
        })
        .await
    }

    pub async fn observe_check(
        &self,
        pr_id: &str,
        name: &str,
        head_sha: &str,
        status: v1::CheckStatus,
    ) -> Result<(), Status> {
        let (pr, check, head) = (pr_id.to_owned(), name.to_owned(), head_sha.to_owned());
        self.host_call(move |tx| {
            akort_daemon_plan_engine::pr_sync::observe_check(tx, &pr, &check, &head, status)
        })
        .await
    }

    pub async fn register_process(&self, process: v1::OwnedProcess) -> Result<(), Status> {
        self.host_call(move |tx| process::register_process(tx, process))
            .await
    }

    pub async fn complete_handshake(
        &self,
        harness_key: &str,
        verified: bool,
        permissions_reviewed: bool,
    ) -> Result<v1::Harness, Status> {
        let key = harness_key.to_owned();
        self.host_call(move |tx| {
            harness::complete_handshake(tx, &key, verified, permissions_reviewed)
        })
        .await
    }

    pub async fn report_host_unreachable(
        &self,
        environment_id: &str,
    ) -> Result<v1::Environment, Status> {
        let env_id = environment_id.to_owned();
        self.host_call(move |tx| remote::mark_host_unreachable(tx, &env_id))
            .await
    }

    pub async fn report_host_reachable(
        &self,
        environment_id: &str,
    ) -> Result<Vec<v1::Mission>, Status> {
        let env_id = environment_id.to_owned();
        self.host_call(move |tx| remote::mark_host_reachable(tx, &env_id))
            .await
    }
}
