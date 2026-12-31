use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_proto::v1;
use tokio::sync::watch;

use super::owner_recovery::HeldRecovery;
use crate::Io;
use crate::harness::session_store::{DispatchAuthorization, TurnFence};
use crate::state::ActiveAttempt;

pub fn cancel_intent_key(attempt_intent_key: &str) -> String {
    format!("cancel:{attempt_intent_key}")
}

fn format_agent_intent_key(
    prefix: &str,
    agent_id: &str,
    actor: &str,
    device_id: &str,
    command_id: &str,
) -> String {
    format!(
        "{prefix}:{}:{}:{}:{}:{}:{}:{}:{}",
        agent_id.len(),
        agent_id,
        actor.len(),
        actor,
        device_id.len(),
        device_id,
        command_id.len(),
        command_id,
    )
}

pub fn steer_intent_key(agent_id: &str, actor: &str, device_id: &str, command_id: &str) -> String {
    format_agent_intent_key("steer", agent_id, actor, device_id, command_id)
}

pub fn send_intent_key(agent_id: &str, actor: &str, device_id: &str, command_id: &str) -> String {
    format_agent_intent_key("send", agent_id, actor, device_id, command_id)
}

pub fn restart_intent_key(
    agent_id: &str,
    actor: &str,
    device_id: &str,
    command_id: &str,
) -> String {
    format_agent_intent_key("restart", agent_id, actor, device_id, command_id)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentOutboxPayload {
    Steer {
        agent_id: String,
        thread_id: String,
        turn_id: String,
        turn_generation: u64,
        method: i32,
        payload_text: String,
        attachments: Vec<Vec<u8>>,
        promoted_item_id: Option<String>,
        command_id: String,
        actor: String,
        device_id: String,
        target_bytes: Vec<u8>,
        result_ref_bytes: Vec<u8>,
        revision: u64,
    },
    Send {
        agent_id: String,
        thread_id: String,
        turn_id: String,
        turn_generation: u64,
        payload_text: String,
        attachments: Vec<Vec<u8>>,
        command_id: String,
        actor: String,
        device_id: String,
        target_bytes: Vec<u8>,
        result_ref_bytes: Vec<u8>,
        revision: u64,
    },
    RestartAgent {
        agent_id: String,
        thread_id: String,
        turn_id: String,
        turn_generation: u64,
        context_policy: i32,
        command_id: String,
        actor: String,
        device_id: String,
        target_bytes: Vec<u8>,
        result_ref_bytes: Vec<u8>,
        revision: u64,
    },
}

/// A Stop's cancel row; kept out of `AgentOutboxPayload` so its consumers need no new arm.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CancelOutboxPayload {
    CancelTurn {
        agent_id: String,
        attempt: ActiveAttempt,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentDispatchAction {
    Steer {
        method: v1::SteerMethod,
        payload_text: String,
        promoted_item_id: Option<String>,
    },
    RestartAgent {
        context_policy: v1::ContextPolicy,
    },
    /// Starts the new turn `turn_id`; the agent is marked Running only once the runtime acknowledges.
    Send {
        payload_text: String,
    },
    /// Cancels `attempt` as recorded when Stop committed; resolved from that record, never the pin.
    CancelTurn {
        attempt: ActiveAttempt,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDispatch {
    pub intent_key: String,
    pub claim_generation: u64,
    pub agent_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub turn_generation: u64,
    pub command_id: String,
    pub action: AgentDispatchAction,
    pub attachments: Vec<v1::Attachment>,
    /// The `(turn_gen, pin_gen)` the intent was created for.
    pub origin: TurnFence,
    /// The claim transaction's gate authorization; set only on intents handed to the runner.
    pub authorization: Option<DispatchAuthorization>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DispatchError {
    #[error("transient dispatch failure: {0}")]
    Transient(String),
    #[error("permanent dispatch failure: {0}")]
    Permanent(String),
    /// A `Permanent` failure in the provider's own words, `detail`; the thread only ever quotes `shown`.
    #[error("permanent dispatch failure: {detail}")]
    Rejected { shown: String, detail: String },
    /// Proven never started and owned by no runtime; settled at once as failed, never retried.
    #[error("dispatch not executed: {0}")]
    NotExecuted(String),
}

/// Runtime acknowledgment proving a provider runtime accepted and owns an outbox dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchAck {
    pub runtime_ack_id: String,
    /// The accepted attempt the outbox commit stores as `AgentMeta.active_attempt`.
    pub active: Option<ActiveAttempt>,
}

impl DispatchAck {
    pub fn new(runtime_ack_id: impl Into<String>) -> Self {
        Self {
            runtime_ack_id: runtime_ack_id.into(),
            active: None,
        }
    }
}

/// A rotation restart's seed and its retry count; `retry` is 0 on the first enqueue and 1 on the one allowed re-enqueue.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestartRotation {
    pub rotation_gen: u64,
    pub target_session_gen: u64,
    /// Id of the seed `Artifact` the fresh session is seeded from.
    pub seed_ref: String,
    #[serde(default)]
    pub retry: u32,
}

/// The seed delivery recorded before the adapter is asked to deliver it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SeedDelivery {
    /// The reserved attempt; it carries the intent key and the session binding (key, `session_gen`, bind token).
    pub attempt: ActiveAttempt,
    /// The transcript ordinal the prepared seed covers, persisted before handoff; acceptance reconciliation passes it to `commit_turn_accepted` so accepted replay is never redelivered.
    pub delivered_through: i64,
}

/// The stable acknowledgment stamped with `commit_turn_accepted` under the same claim generation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SeedAck {
    pub runtime_ack_id: String,
    #[serde(default)]
    pub provider_turn_id: Option<String>,
    /// The claim generation that stamped it; a stale claim never overwrites a newer ack.
    pub claim_generation: u64,
}

/// `Retired` then `Seeding` means delivery may or may not have reached the provider; only `Seeded` proves acceptance.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RestartPhase {
    #[default]
    Planned,
    Retiring,
    Retired,
    Seeding(SeedDelivery),
    Seeded(SeedAck),
    /// The durable terminal decision (permanent rejection or the seed cap): reopen settles it, never re-dispatches.
    Failed(String),
}

/// Where a restart intent got to, persisted so a reopen resumes it instead of repeating it.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestartProgress {
    #[serde(default)]
    pub phase: RestartPhase,
    #[serde(default)]
    pub seed_attempts: u32,
}

/// The restart payload's fields stored beside the tagged `AgentOutboxPayload`; a row without `origin` does not decode.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestartEnvelopes {
    #[serde(default)]
    pub rotation: Option<RestartRotation>,
    pub origin: TurnFence,
    #[serde(default)]
    pub progress: Option<RestartProgress>,
    /// T10 retry index stamped by the re-enqueue; 0 on the first enqueue.
    #[serde(default)]
    pub retry: u32,
    /// A Compact restart's seed source and identity, fixed at enqueue; `None` on rotation rows.
    #[serde(default)]
    pub seed: Option<crate::handoff::RestartSeed>,
}

/// Result of querying a runtime by stable `intent_key` before retrying an interrupted claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The runtime already accepted and executed this exact `intent_key`.
    Confirmed(DispatchAck),
    /// Proof of non-execution: safe to re-claim and dispatch.
    NotExecuted,
    /// Outcome is unknowable; fence further execution instead of blind retry.
    Uncertain(String),
}

pub trait AgentRunner: Send + Sync {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>>;

    /// Called once the outbox committed `intent_key` as dispatched (a Send's turn has started).
    fn dispatched<'a>(&'a self, _intent_key: &'a str) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// Queries the runtime by stable `intent_key` before re-dispatching an interrupted claim.
    fn reconcile(&self, _intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
        Box::pin(async {
            Ok(ReconcileOutcome::Uncertain(
                "reconciliation unsupported".into(),
            ))
        })
    }

    /// An attempt of `agent_id` could not durably settle or hold; its claims must stay pending.
    fn quarantined(&self, _agent_id: &str) -> bool {
        false
    }

    /// Runs the hibernator's recovery transition for the agent's sessions in `recovery_hold`; it releases only what
    /// it proves, so the agent stays held when exit, effects or a retire marker cannot be proven.
    fn recover_held<'a>(&'a self, _agent_id: &'a str) -> Io<'a, HeldRecovery> {
        Box::pin(async {
            HeldRecovery::StillHeld {
                reason: "recovery unsupported".into(),
            }
        })
    }
}

/// Outbox worker retry backoff: doubles from `initial` up to `max` while intents stay retryable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboxRetry {
    pub initial: Duration,
    pub max: Duration,
}

impl Default for OutboxRetry {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(50),
            max: Duration::from_secs(5),
        }
    }
}

impl OutboxRetry {
    #[doc(hidden)]
    pub fn next(self, prev: Option<Duration>) -> Duration {
        prev.map(|prev| prev.saturating_mul(2).min(self.max))
            .unwrap_or(self.initial)
    }
}

#[doc(hidden)]
pub struct OutboxWorkerGuard {
    #[doc(hidden)]
    pub active: Arc<AtomicUsize>,
}

impl Drop for OutboxWorkerGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[doc(hidden)]
pub fn worker_stopped(
    daemon_shutdown: &watch::Receiver<bool>,
    local_stop: &Option<watch::Receiver<bool>>,
) -> bool {
    *daemon_shutdown.borrow() || local_stop.as_ref().is_some_and(|rx| *rx.borrow())
}

#[doc(hidden)]
pub async fn wait_worker_stop(
    daemon_shutdown: &mut watch::Receiver<bool>,
    local_stop: &mut Option<watch::Receiver<bool>>,
) {
    match local_stop {
        Some(local) => {
            tokio::select! {
                _ = daemon_shutdown.wait_for(|stopped| *stopped) => {}
                _ = local.wait_for(|stopped| *stopped) => {}
            }
        }
        None => {
            let _ = daemon_shutdown.wait_for(|stopped| *stopped).await;
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AgentOutboxReport {
    pub claimed: usize,
    pub settled: usize,
    pub retryable: usize,
    pub failed: usize,
    /// Restarts proven not executed that finished with their one T10 retry enqueued, not failed.
    pub retried: usize,
    pub uncertain: usize,
}

#[doc(hidden)]
pub struct ClaimedAgentIntent {
    #[doc(hidden)]
    pub dispatch: AgentDispatch,
    pub(super) actor: String,
    pub(super) device_id: String,
    pub(super) target: Option<v1::Target>,
    pub(super) result_ref: Option<v1::Ref>,
    pub(super) revision: u64,
    pub(super) draft: Option<SteerDraft>,
    pub(super) promoted_send_item_id: Option<String>,
}

/// A Steer's own message, restored to the queue if it never executes (OD1).
#[derive(Clone)]
pub(super) struct SteerDraft {
    pub(super) message: v1::Ref,
    pub(super) meta: crate::state::QueuedSendMeta,
    pub(super) preview: String,
}
