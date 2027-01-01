//! `AgentRunner` backed by the harness pool's runtime adapters: the outbox worker's production runner.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_proto::v1;
use parking_lot::Mutex;
use rusqlite::{OptionalExtension, params};

use super::hibernation::{
    Exit, HeldPass, HibernationError, Hibernator, Reservation, RetireOutcome, RetirePlan,
    WakeOutcome,
};
use super::pool::{
    AccountStamp, CancelOutcome, NotRun, PoolError, ReattachRefused, RuntimeAdapter, RuntimeClass,
    RuntimeTable, SessionKey, SessionLaunch, TurnAttempt, TurnReconcile, TurnRequest,
};
use super::restart::{Restarter, release_attempt_in_tx};
use super::session_store::OutboxClaim;
use super::session_store::{
    self as store, DispatchAuthorization, DispatchBlock, Fence, HandleState, SessionHandle,
    StoreError, TurnFence,
};
use super::settle::{DispatchedGovernance, TurnLedger, accept_attempt_in_tx};
use crate::Io;
use crate::authz::{CanonicalRole, effective_role_class};
use crate::daemon::AkortDaemon;
use crate::error::NO_ROUTE_REASON;
use crate::mcp::preamble::{
    DocHintSource, NoDocHints, RoleInstructionContext, StageSpecSummary, build_role_instructions,
};
use crate::mission::{
    AgentDispatch, AgentDispatchAction, AgentRunner, CancelPhase, CancelResolution, DispatchAck,
    DispatchError, HeldRecovery, OutboxRetry, ReconcileOutcome, RestartEnvelopes, RestartPhase,
    SafeRestartBegin, SteerFence, begin_safe_restart_in_tx, cancel_phase, resolve_cancel_in_tx,
    stamp_cancel_in_tx, steer_fence_in_tx,
};
use crate::routing::accounts;
use crate::routing::governance::{
    self, ApprovalRequester, ApprovalScope, ApprovalTuple, ApprovedDispatch, ChainEntry,
    DispatchKind, EffectivePolicy, GovernanceError, GovernanceInput,
};
use crate::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase};
use crate::storage::Tx;

/// Bounds the parent walk that derives an agent's depth.
const MAX_AGENT_DEPTH: u32 = 8;

/// Reason recorded when an adapter proves it never started the provider runtime.
pub const NOT_WIRED_REASON: &str = "provider runtime not wired";

/// What this runner knows about an intent it last left `Transient`, so `reconcile` can answer without guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Attempted {
    /// Failed before `deliver_turn` was called: provably never handed to a runtime.
    Undelivered,
    /// `deliver_turn` was called on this session generation and its outcome is unknown.
    Delivered(Box<Delivery>),
}

/// Where a turn was handed to a runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Delivery {
    key: SessionKey,
    session_gen: i64,
    attempt: TurnAttempt,
    /// The transcript ordinal the session holds once this turn is accepted, fixed when the turn was prepared.
    delivered_through: i64,
}

/// What one provider-side cancel of an attempt proved.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProviderCancel {
    Ended(CancelResolution),
    /// A per-session interrupt was written; only its terminal or a proven exit ends the turn.
    Sent,
    Unproven(String),
    /// Boot proved this exact in-process attempt's runtime died with its daemon; the cancel commit consumes that proof.
    BootAbsent(ActiveAttempt),
}

/// What the durable session row proves about the runtime an attempt was delivered to.
enum Binding {
    /// Boot's affirmative absence proof for this exact in-process attempt.
    BootAbsent,
    /// The exact session (generation and bind token) is live: warm, or a held row reattached and verified.
    Live(SessionLaunch),
    /// A held row reattached and verified whose terminal tracking could not resume: it reaches the provider for an
    /// affirmative cancel answer, never for a wait on the terminal or a steer.
    Untracked(SessionLaunch),
    /// Superseded by a newer generation, hibernated or closed, or its exact process (pid and start identity) exited.
    Exited,
    Unknown,
}

/// What a session row alone says about the exact session an attempt was delivered to.
enum Recorded {
    BootAbsent,
    Warm(SessionLaunch),
    Unsettled(Box<SessionHandle>, Option<v1::OwnedProcess>),
    Exited,
    Unknown,
}

/// Removes an intent from the in-flight set when its delivery returns or is dropped.
struct InFlight<'a> {
    set: &'a Mutex<BTreeSet<String>>,
    intent_key: String,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.set.lock().remove(&self.intent_key);
    }
}

fn turn_of(attempt: &ActiveAttempt) -> TurnAttempt {
    TurnAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
    }
}

fn session_key_of(agent_id: &str, attempt: &ActiveAttempt) -> SessionKey {
    SessionKey {
        agent_id: agent_id.to_owned(),
        harness_key: attempt.key.harness_key.clone(),
        provider_key: attempt.key.provider_key.clone(),
        account_key: attempt.key.account_key.clone(),
    }
}

/// A failed dispatch and whether the turn had reached `deliver_turn`.
struct Failed {
    error: DispatchError,
    delivered: Option<Box<Delivery>>,
}

/// One classification of adapter failures for both launch and delivery.
fn dispatch_error(error: PoolError) -> DispatchError {
    match error {
        PoolError::NotWired { .. } => DispatchError::NotExecuted(NOT_WIRED_REASON.into()),
        PoolError::NeverRan(reason) => DispatchError::NotExecuted(reason.to_string()),
        PoolError::Launch(_)
        | PoolError::MayStillRun(_)
        | PoolError::Signal(_)
        | PoolError::ResumeUnsupported(_) => DispatchError::Transient(error.to_string()),
        PoolError::TurnRejected(_) => DispatchError::Rejected {
            shown: error.shown("the provider"),
            detail: error.to_string(),
        },
        PoolError::LaunchRefused(_)
        | PoolError::Unverified(_)
        | PoolError::Unsupported(_)
        | PoolError::BindingMismatch(_) => DispatchError::Permanent(error.to_string()),
        PoolError::Refused { .. } => {
            let shown = error.shown("the provider");
            match dispatch_error(error.unrefused().clone()) {
                DispatchError::Rejected { detail, .. } => DispatchError::Rejected { shown, detail },
                other => other,
            }
        }
    }
}

/// One mapping of a launch or wake outcome to the warm `session_gen` or a dispatch error.
pub(super) fn launched(
    outcome: Result<WakeOutcome, HibernationError>,
) -> Result<i64, DispatchError> {
    let retry = |why: String| DispatchError::Transient(format!("session not launched: {why}"));
    match outcome {
        Ok(WakeOutcome::Resumed { session_gen, .. }) => Ok(session_gen),
        Ok(WakeOutcome::AlreadyWarm) => Err(retry("another launch won".into())),
        Ok(WakeOutcome::NotWakeable(state)) => Err(retry(format!("session is {state:?}"))),
        Ok(WakeOutcome::Fenced(fence)) => Err(retry(format!("{fence:?}"))),
        Ok(WakeOutcome::Superseded(block)) => Err(retry(format!("{block:?}"))),
        Err(HibernationError::Pool(error)) => Err(dispatch_error(error)),
        Err(error @ HibernationError::UnknownHarness(_)) => {
            Err(DispatchError::NotExecuted(error.to_string()))
        }
        Err(error @ (HibernationError::Store(_) | HibernationError::ShuttingDown)) => {
            Err(retry(error.to_string()))
        }
        Err(
            error @ (HibernationError::Memory(_)
            | HibernationError::Checkpoint(_)
            | HibernationError::ExitTimeout
            | HibernationError::ExitUnconfirmed),
        ) => Err(DispatchError::Permanent(error.to_string())),
    }
}

/// Why a claimed turn may not be delivered now: Stop settles it, a refused resume can never succeed, the rest requeue for the gate.
pub(super) fn block_error(block: DispatchBlock) -> DispatchError {
    match block {
        DispatchBlock::Stopped => DispatchError::NotExecuted(format!("delivery fenced: {block:?}")),
        DispatchBlock::ResumeRefused { reason } => {
            DispatchError::Permanent(format!("resume refused: {reason}"))
        }
        DispatchBlock::Paused
        | DispatchBlock::FenceMoved
        | DispatchBlock::RecoveryHold
        | DispatchBlock::AmbiguousSession
        | DispatchBlock::ShuttingDown
        | DispatchBlock::AdmissionFenced
        | DispatchBlock::ResumeFailed { .. } => {
            DispatchError::Transient(format!("delivery fenced: {block:?}"))
        }
    }
}

impl From<DispatchError> for Failed {
    fn from(error: DispatchError) -> Self {
        Self {
            error,
            delivered: None,
        }
    }
}

/// A warm session ready to take a turn.
struct Warm {
    key: SessionKey,
    session_gen: i64,
    launch: SessionLaunch,
}

/// What a session's first turn needs to build its role instructions, read in the delivery transaction.
pub(super) struct FirstTurn {
    role: CanonicalRole,
    ctx: RoleInstructionContext,
}

/// Turn-1 text: the role instructions with doc pointers for the agent's files, then the message.
pub(super) async fn turn_one_text(
    docs: &Arc<dyn DocHintSource>,
    first: FirstTurn,
    text: String,
) -> Result<String, DispatchError> {
    let docs = docs.clone();
    let instructions = tokio::task::spawn_blocking(move || {
        build_role_instructions(first.role).for_turn_one(&first.ctx, docs.as_ref())
    })
    .await
    .map_err(|error| DispatchError::Transient(format!("turn-1 instructions failed: {error}")))?;
    Ok(format!("{}\n\n## Message\n{text}", instructions.render()))
}

/// Delivers to the session the claim was authorized against; a session-less claim is first launched by the hibernator.
pub struct PoolRunner {
    daemon: Arc<AkortDaemon>,
    adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    launcher: Arc<Hibernator>,
    ledger: Arc<TurnLedger>,
    docs: Arc<dyn DocHintSource>,
    attempts: Mutex<BTreeMap<String, Attempted>>,
    /// Sends whose session was found over once already; a second time they fail instead of relaunching again.
    relaunched: Mutex<BTreeSet<String>>,
    /// Intents between their reservation and `deliver_turn`'s return; a cancel waits for these to resolve.
    inflight: Mutex<BTreeSet<String>>,
}

/// The agent's turn-1 instruction inputs; `None` when its role class cannot be resolved.
pub(super) fn first_turn_context(tx: &Tx, key: &SessionKey) -> Option<FirstTurn> {
    let agent = tx.get::<v1::Agent>(&key.agent_id)?;
    let role = effective_role_class(tx.sql, &agent.role_key)?;
    let mut depth = 0;
    let mut parent = agent.parent_id.as_deref();
    while let Some(id) = parent.filter(|_| depth < MAX_AGENT_DEPTH) {
        depth += 1;
        parent = tx
            .get::<v1::Agent>(id)
            .and_then(|ancestor| ancestor.parent_id.as_deref());
    }
    let lanes: BTreeSet<&str> = tx
        .rows::<v1::PlanNode>()
        .iter()
        .filter(|(_, node)| node.owner == key.agent_id)
        .map(|(id, _)| id.as_str())
        .collect();
    let meta = tx.internal_ref().agents.get(&key.agent_id);
    let owned_files: BTreeSet<String> = tx
        .rows::<v1::FileLock>()
        .values()
        .filter(|lock| lanes.contains(lock.holder_lane_id.as_str()))
        .map(|lock| lock.canonical_path.clone())
        .chain(
            meta.into_iter()
                .flat_map(|meta| meta.owned_files.iter().cloned()),
        )
        .collect();
    let mission_id = meta.map(|meta| meta.mission_id.clone()).unwrap_or_default();
    let interaction_mode = tx
        .internal_ref()
        .missions
        .get(&mission_id)
        .and_then(|m| m.interaction_mode)
        .and_then(|raw| v1::InteractionMode::try_from(raw).ok())
        .map(|mode| match mode {
            v1::InteractionMode::Plan => "orchestration-first",
            v1::InteractionMode::Default => "direct",
        });
    let agent_actor = crate::daemon::Actor {
        principal: format!("agent:{}", key.agent_id),
        device: String::new(),
        kind: crate::authz::ActorKind::Agent {
            token_id: String::new(),
            agent_id: key.agent_id.clone(),
            role_key: agent.role_key.clone(),
            mission_id: mission_id.clone(),
            owner_epoch: tx
                .internal_ref()
                .missions
                .get(&mission_id)
                .map_or(0, |m| m.owner_epoch),
            pin_generation: 0,
        },
    };
    let viewer = crate::authz::Viewer::resolve(tx.sql(), &agent_actor);
    let stage_ids = crate::mission::control::applicable_stages(tx.state(), &key.agent_id);
    let mut stages: Vec<StageSpecSummary> = stage_ids
        .into_iter()
        .filter_map(|stage_id| {
            let stage = tx.get::<v1::Stage>(&stage_id)?;
            if !crate::authz::agent_can_see_stage(tx.state(), &viewer, stage) {
                return None;
            }
            let checks: Vec<String> = tx
                .rows::<v1::StageCheck>()
                .values()
                .filter(|check| {
                    check.stage_id == stage_id
                        && check.required
                        && crate::authz::agent_can_see_stage_check(tx.state(), &viewer, check)
                })
                .map(|check| check.name.clone())
                .collect();
            Some(StageSpecSummary {
                stage_id,
                ordinal: stage.ordinal,
                name: stage.name.clone(),
                checks,
            })
        })
        .collect();
    stages.sort_by(|a, b| (a.ordinal, &a.stage_id).cmp(&(b.ordinal, &b.stage_id)));
    Some(FirstTurn {
        role,
        ctx: RoleInstructionContext {
            mission_id,
            agent_id: key.agent_id.clone(),
            thread_id: agent.thread_id.clone(),
            depth,
            owned_files: owned_files.into_iter().collect(),
            interaction_mode,
            stages,
            ..RoleInstructionContext::default()
        },
    })
}

mod control;
mod deliver;
#[cfg(test)]
mod exhausted_tests;
mod gate;
mod outdated;
#[cfg(test)]
mod outdated_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_more;
mod worker;

#[cfg(test)]
use gate::{GOVERNANCE_REFUSAL_PREFIX, refused};
use gate::{Reserved, leave_closed_in_tx, reserve_admitted_in_tx};
pub(super) use gate::{admit_in_tx, gate_error, probe_in_tx};
pub(super) use outdated::{ServingLogin, seedable};
pub use worker::{OutboxWorker, shutdown_dispatch, spawn_outbox_worker};
