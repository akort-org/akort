//! `AgentRunner` backed by the harness pool's runtime adapters: the outbox worker's production runner.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_proto::v1;
use parking_lot::Mutex;
use rusqlite::{OptionalExtension, params};

use super::hibernation::{
    Exit, HeldPass, HibernationError, Hibernator, RetireOutcome, RetirePlan, WakeOutcome,
};
use super::pool::{
    CancelOutcome, NotRun, PoolError, ReattachRefused, RuntimeAdapter, RuntimeClass, RuntimeTable,
    SessionKey, SessionLaunch, TurnAttempt, TurnReconcile, TurnRequest,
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
    DispatchError, HeldRecovery, OutboxRetry, ReconcileOutcome, RestartPhase, SafeRestartBegin,
    SteerFence, begin_safe_restart_in_tx, cancel_phase, resolve_cancel_in_tx, stamp_cancel_in_tx,
    steer_fence_in_tx,
};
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

const GOVERNANCE_REFUSAL_PREFIX: &str = "model governance gate refused dispatch: ";

fn plan_node_id_of(state: &crate::state::DaemonState, agent_id: &str) -> Option<String> {
    if let Some(binding) = state
        .internal
        .agents
        .get(agent_id)
        .and_then(|meta| meta.review_binding.as_ref())
        && !binding.lane_id.is_empty()
    {
        return Some(binding.lane_id.clone());
    }
    state
        .rows::<v1::PlanNode>()
        .values()
        .find(|node| node.owner == agent_id)
        .map(|node| node.id.clone())
}

fn existing_approval(
    sql: &rusqlite::Connection,
    input: &GovernanceInput<'_>,
    tuple: &ApprovalTuple,
) -> Result<Option<ApprovedDispatch>, GovernanceError> {
    let generation = i64::try_from(tuple.account_generation()).unwrap_or(i64::MAX);
    let revision = i64::try_from(tuple.policy_revision()).unwrap_or(i64::MAX);
    let grant = sql
        .prepare_cached(
            "SELECT grant_id, scope FROM model_approval_grants
             WHERE revoked_at_ms IS NULL
               AND role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND ((scope = 'mission' AND mission_id = ?8) OR (scope = 'role' AND mission_id IS NULL))
             ORDER BY scope = 'role', grant_id LIMIT 1",
        )?
        .query_row(
            params![
                input.role,
                tuple.route_spec(),
                tuple.selected_model(),
                tuple.reasoning_effort(),
                tuple.account_id(),
                generation,
                revision,
                input.requester.mission_id,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((approval_id, scope)) = grant {
        let scope = match scope.as_str() {
            "mission" => ApprovalScope::Mission,
            "role" => ApprovalScope::Role,
            _ => return Ok(None),
        };
        return Ok(Some(ApprovedDispatch {
            approval_id,
            scope,
            tuple: tuple.clone(),
        }));
    }
    let binding = sql
        .prepare_cached(
            "SELECT approval_id FROM model_approval_bindings
             WHERE state = 'approved' AND scope = 'once'
               AND role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND requester_mission_id = ?8 AND requester_agent_id = ?9
             LIMIT 1",
        )?
        .query_row(
            params![
                input.role,
                tuple.route_spec(),
                tuple.selected_model(),
                tuple.reasoning_effort(),
                tuple.account_id(),
                generation,
                revision,
                input.requester.mission_id,
                input.requester.agent_id,
            ],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(binding.map(|approval_id| ApprovedDispatch {
        approval_id,
        scope: ApprovalScope::Once,
        tuple: tuple.clone(),
    }))
}

fn refused(reason: impl std::fmt::Display) -> StoreError {
    StoreError::Writer(format!("{GOVERNANCE_REFUSAL_PREFIX}{reason}"))
}

pub(super) fn gate_error(error: StoreError) -> DispatchError {
    match error {
        StoreError::Blocked(block) => block_error(block),
        StoreError::Writer(message) if message.starts_with(GOVERNANCE_REFUSAL_PREFIX) => {
            // No pin is not a governance verdict: the Owner reads that text without the gate's prefix.
            if message.ends_with(NO_ROUTE_REASON) {
                return DispatchError::NotExecuted(NO_ROUTE_REASON.into());
            }
            DispatchError::NotExecuted(message)
        }
        error => DispatchError::NotExecuted(format!("{GOVERNANCE_REFUSAL_PREFIX}{error}")),
    }
}

fn present(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// The consuming pre-dispatch gate, run in the writer tx right before `deliver_turn`: the delivery fence first, so a
/// stale claim, moved pin or Stop fails before any once approval is spent, then the live governance gate.
#[allow(clippy::too_many_arguments)]
pub(super) fn admit_in_tx(
    tx: &mut Tx,
    intent: &AgentDispatch,
    auth: &store::DispatchAuthorization,
    key: &SessionKey,
    session_gen: i64,
    launch: &SessionLaunch,
    kind: DispatchKind,
) -> Result<DispatchedGovernance, StoreError> {
    store::revalidate_delivery(tx, auth, key, session_gen, launch).map_err(StoreError::Blocked)?;
    gate_in_tx(tx, &intent.agent_id, kind)
}

/// Why a probe's savepoint unwound: every outcome rolls back, so the probe never writes.
enum Probe {
    Admitted,
    Refused(StoreError),
    Storage(crate::error::DaemonError),
}

impl From<crate::error::DaemonError> for Probe {
    fn from(error: crate::error::DaemonError) -> Self {
        Self::Storage(error)
    }
}

/// The same live gate as `admit_in_tx`, run in a savepoint that always rolls back: refuses an ineligible, unapproved
/// or unenforceable dispatch without consuming a once approval or recording a pending binding.
pub(super) fn probe_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    kind: DispatchKind,
) -> Result<Result<(), DispatchError>, StoreError> {
    let unwound = tx
        .savepoint(|tx| -> Result<std::convert::Infallible, Probe> {
            match gate_in_tx(tx, agent_id, kind) {
                Ok(_) => Err(Probe::Admitted),
                Err(error) => Err(Probe::Refused(error)),
            }
        })
        .map_err(|error| StoreError::Writer(error.to_string()))?;
    match unwound {
        Err(Probe::Admitted) => Ok(Ok(())),
        Err(Probe::Refused(error)) => Ok(Err(gate_error(error))),
        Err(Probe::Storage(error)) => Err(StoreError::Writer(error.to_string())),
        Ok(never) => match never {},
    }
}

/// The live governance gate for `agent_id`'s pin: exact route identity, honored effort, legacy account source,
/// live eligibility and the policy recheck (consuming a once approval last); fails closed on anything missing.
fn gate_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    kind: DispatchKind,
) -> Result<DispatchedGovernance, StoreError> {
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(|| refused(format_args!("agent {agent_id} has no row")))?;
    let pin = tx
        .get::<v1::Pin>(agent_id)
        .cloned()
        .ok_or_else(|| refused(NO_ROUTE_REASON))?;
    let route = pin
        .route
        .clone()
        .ok_or_else(|| refused(format_args!("agent {agent_id} has no route")))?;
    let meta = tx.internal_ref().agents.get(agent_id);
    let mission_id = meta.map(|meta| meta.mission_id.clone()).unwrap_or_default();
    let route_ordinal = meta.map_or(0, |meta| meta.route_ordinal);
    let (Some(_), Some(_), Some(_), Some(_)) = (
        present(&route.model_key),
        present(&agent.role_key),
        present(&mission_id),
        present(&pin.account_key),
    ) else {
        return Err(refused(format_args!(
            "agent {agent_id} has no complete route identity (model, role, mission, account)"
        )));
    };
    if !governance::effort_enforceable(&route) {
        return Err(refused(
            "reasoning effort cannot be enforced by the runtime adapter",
        ));
    }
    let chain_entry = if route_ordinal == 0 {
        ChainEntry::Standard
    } else {
        ChainEntry::FallbackOnly {
            failover_eligible: true,
        }
    };
    let adapter_key = route.harness_key.clone();
    let endpoint_fingerprint = (adapter_key == governance::LOCAL_V1_ADAPTER)
        .then(|| {
            tx.state()
                .internal
                .accounts
                .get(&pin.account_key)
                .and_then(|meta| meta.endpoint.as_ref())
                .or_else(|| tx.state().internal.route_endpoints.get(&pin.account_key))
        })
        .flatten()
        .map(governance::endpoint_fingerprint);
    let plan_node_id = plan_node_id_of(tx.state(), agent_id);
    let now_ms = tx.now.timestamp_millis();
    governance::ensure_legacy_account_source(tx.sql, tx.state(), &pin.account_key, now_ms)
        .map_err(refused)?;
    let input = GovernanceInput {
        kind,
        requester: ApprovalRequester {
            mission_id: &mission_id,
            agent_id,
        },
        role: &agent.role_key,
        route: &route,
        adapter_key: &adapter_key,
        dispatch_account_key: &pin.account_key,
        endpoint_fingerprint: endpoint_fingerprint.as_deref(),
        chain_entry,
        standard_primary_model: None,
    };
    let live = governance::DispatchLiveState {
        state: tx.state(),
        now_ms,
    };
    let policy = match governance::recheck_before_dispatch(tx.sql, &input, &live, None, now_ms) {
        Ok(policy) => policy,
        Err(GovernanceError::Stale) => {
            let current_policy = governance::load_policy(tx.sql, &agent.role_key, &route.model_key)
                .map_err(refused)?;
            let generation = governance::account_generation(tx.sql, &pin.account_key)
                .map_err(refused)?
                .ok_or_else(|| refused(GovernanceError::Stale))?;
            let tuple = ApprovalTuple::new(
                &route,
                &adapter_key,
                &pin.account_key,
                endpoint_fingerprint.as_deref(),
                generation,
                current_policy.policy_revision,
            )
            .map_err(refused)?;
            let approval = existing_approval(tx.sql, &input, &tuple).map_err(refused)?;
            governance::recheck_before_dispatch(tx.sql, &input, &live, approval.as_ref(), now_ms)
                .map_err(refused)?
        }
        Err(error) => return Err(refused(error)),
    };
    Ok(DispatchedGovernance {
        policy,
        mission_id,
        agent_id: agent_id.to_owned(),
        plan_node_id,
        role: agent.role_key,
        route,
        adapter_key,
        account_id: pin.account_key,
        endpoint_fingerprint,
        chain_entry,
    })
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

impl PoolRunner {
    pub fn new(
        daemon: Arc<AkortDaemon>,
        registry: &RuntimeTable,
        launcher: Arc<Hibernator>,
        ledger: Arc<TurnLedger>,
    ) -> Self {
        let adapters = registry
            .adapter_keys()
            .filter_map(|key| registry.get(key).map(|adapter| (key.to_owned(), adapter)))
            .collect();
        Self {
            daemon,
            adapters,
            launcher,
            ledger,
            docs: Arc::new(NoDocHints),
            attempts: Mutex::new(BTreeMap::new()),
            relaunched: Mutex::new(BTreeSet::new()),
            inflight: Mutex::new(BTreeSet::new()),
        }
    }

    /// Where a session's first turn gets its doc pointers; without one it carries none.
    pub fn with_doc_hints(mut self, docs: Arc<dyn DocHintSource>) -> Self {
        self.docs = docs;
        self
    }

    fn restarter<'a>(
        &'a self,
        adapter: &'a (dyn Fn(&SessionKey) -> Option<Arc<dyn RuntimeAdapter>> + Sync),
    ) -> Restarter<'a> {
        Restarter {
            daemon: &self.daemon,
            launcher: &self.launcher,
            ledger: &self.ledger,
            docs: &self.docs,
            adapter,
        }
    }

    /// Clears the agent's Reserved attempt for `intent_key` once its delivery is proven never to have run.
    async fn release_reserved(&self, agent_id: &str, intent_key: &str) {
        let (agent_id, intent_key) = (agent_id.to_owned(), intent_key.to_owned());
        let released = store::write(&self.daemon, move |tx| {
            release_attempt_in_tx(tx, &agent_id, &intent_key);
            Ok(())
        })
        .await;
        if let Err(error) = released {
            tracing::warn!(%error, "reserved attempt not released; the next settle or boot clears it");
        }
    }

    /// A dispatch proven undelivered: its reservation released and its exact claim back to `pending` in one tx, so the
    /// proof never lives only in this runner's memory; only a failed write leaves it to `reconcile`.
    async fn requeue_undelivered(&self, intent: &AgentDispatch) {
        let (agent_id, intent_key, generation) = (
            intent.agent_id.clone(),
            intent.intent_key.clone(),
            intent.claim_generation,
        );
        let requeued = store::write(&self.daemon, move |tx| {
            release_attempt_in_tx(tx, &agent_id, &intent_key);
            crate::mission::requeue_claim(tx, &intent_key, generation)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await;
        if let Err(error) = requeued {
            tracing::warn!(%error, "undelivered claim not requeued; reconcile proves it");
            self.attempts
                .lock()
                .insert(intent.intent_key.clone(), Attempted::Undelivered);
        }
    }

    /// The authorized session, else a new key on the live pin's `(harness, account)`; `None` without a pin.
    fn session_for(&self, intent: &AgentDispatch) -> Option<(SessionKey, bool)> {
        if let Some(key) = intent
            .authorization
            .as_ref()
            .and_then(|auth| auth.key.clone())
        {
            return Some((key, true));
        }
        let pin = self
            .daemon
            .read(|state| state.get::<v1::Pin>(&intent.agent_id).cloned())?;
        let harness_key = pin.route.map(|route| route.harness_key)?;
        Some((
            SessionKey {
                agent_id: intent.agent_id.clone(),
                provider_key: harness_key.clone(),
                harness_key,
                account_key: pin.account_key,
            },
            false,
        ))
    }

    fn adapter(&self, key: &SessionKey) -> Option<Arc<dyn RuntimeAdapter>> {
        self.adapters.get(&key.harness_key).cloned()
    }

    /// Re-validates the delivery fence, then runs the live model-governance gate in the same writer tx (F219/F228).
    async fn governance_pre_dispatch_gate(
        &self,
        intent: &AgentDispatch,
        auth: &store::DispatchAuthorization,
        warm: &Warm,
        authorized: bool,
    ) -> Result<DispatchedGovernance, DispatchError> {
        let (intent, auth, key, session_gen, launch) = (
            intent.clone(),
            auth.clone(),
            warm.key.clone(),
            warm.session_gen,
            warm.launch.clone(),
        );
        let kind = if authorized {
            DispatchKind::WarmReuse
        } else {
            DispatchKind::FreshLaunch
        };
        store::write(&self.daemon, move |tx| {
            admit_in_tx(tx, &intent, &auth, &key, session_gen, &launch, kind)
        })
        .await
        .map_err(gate_error)
    }

    /// F519: the `Restarter` probes governance after its claim and origin checks and spends approvals only in the seed tx.
    async fn restart(
        &self,
        intent: &AgentDispatch,
        policy: v1::ContextPolicy,
    ) -> Result<DispatchAck, DispatchError> {
        let lookup = |key: &SessionKey| self.adapter(key);
        let outcome = self.restarter(&lookup).dispatch(intent, policy).await;
        if !self.ledger.tracks(&intent.intent_key) {
            self.ledger.forget_governance(&intent.intent_key);
        }
        outcome
    }

    /// Verifies the provider-reported model against the policy captured at dispatch (F228/F218).
    pub async fn verify_executed_model(
        &self,
        intent_key: &str,
        executed_model: &str,
    ) -> Result<governance::ExecutedModelCheck, GovernanceError> {
        let Some(gov) = self.ledger.dispatched_governance(intent_key) else {
            return Err(GovernanceError::Stale);
        };
        let executed = executed_model.to_owned();
        store::write(&self.daemon, move |tx| {
            let input = gov.input();
            Ok(governance::record_executed_model_check(
                tx,
                &gov.mission_id,
                gov.plan_node_id.as_deref(),
                &input,
                &gov.policy,
                &executed,
            ))
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "executed model check transaction failed");
            GovernanceError::Db(rusqlite::Error::InvalidQuery)
        })?
    }

    /// The policy retained for an admitted dispatch, if this runner still holds it.
    pub fn dispatched_policy(&self, intent_key: &str) -> Option<EffectivePolicy> {
        self.ledger
            .dispatched_governance(intent_key)
            .map(|gov| gov.policy)
    }

    /// First launch of `key` through the hibernator's launch state machine; returns the warm `session_gen`.
    async fn launch(&self, key: &SessionKey, turn: TurnFence) -> Result<i64, DispatchError> {
        launched(
            self.launcher
                .launch_fresh_supervised(key.clone(), turn)
                .await,
        )
    }

    /// The recorded launch of `key`'s session, which must still be warm at `session_gen`, plus `prepare` read in the same transaction.
    async fn warm<P: Send + 'static>(
        &self,
        key: &SessionKey,
        session_gen: i64,
        prepare: impl FnOnce(&Tx, &SessionHandle) -> Result<P, StoreError> + Send + 'static,
    ) -> Result<(Warm, P), DispatchError> {
        let target = key.clone();
        let found = store::write(&self.daemon, move |tx| {
            let Some(handle) = store::load(tx.sql, &target)? else {
                return Ok(None);
            };
            if handle.state != HandleState::Warm || handle.session_gen != session_gen {
                return Ok(None);
            }
            let process = store::session_process(tx, &target);
            let prepared = prepare(tx, &handle)?;
            Ok(Some((handle, process, prepared)))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("session lookup failed: {error}")))?;
        let (handle, process, prepared) = found.ok_or_else(|| {
            DispatchError::Transient("authorized session is no longer warm".into())
        })?;
        let warm = Warm {
            launch: store::launch_of(&handle, process.as_ref()),
            key: handle.key,
            session_gen: handle.session_gen,
        };
        Ok((warm, prepared))
    }

    async fn prepare_session_for_delivery(
        &self,
        key: &SessionKey,
        authorized: bool,
        auth: &DispatchAuthorization,
        claim: &OutboxClaim,
        origin: TurnFence,
    ) -> Result<(i64, bool), DispatchError> {
        enum SessionPrep {
            ReuseWarm(i64),
            AlreadyFreshWarm(i64),
            LaunchFresh,
            WakeCold,
            RelaunchRetired,
            RetireAndRelaunch(Fence),
        }

        let target = key.clone();
        let claim_key = claim.intent_key.clone();
        let auth_gen = auth.session_gen;
        let prep = store::write(&self.daemon, move |tx| {
            let pending = tx
                .internal_ref()
                .agents
                .get(&target.agent_id)
                .is_some_and(|meta| meta.pending_fresh_context);
            let handle = store::load(tx.sql, &target)?;
            let stale_handle = handle
                .as_ref()
                .is_some_and(|h| store::handle_has_stale_pre_clear_context(tx, h));
            if !pending && !stale_handle {
                return Ok(match authorized {
                    true => SessionPrep::ReuseWarm(auth_gen),
                    false => SessionPrep::LaunchFresh,
                });
            }
            let Some(handle) = handle else {
                return Ok(SessionPrep::LaunchFresh);
            };
            match handle.state {
                HandleState::Closed => Ok(SessionPrep::LaunchFresh),
                HandleState::Hibernated => {
                    let retired_for_claim =
                        store::restart_row(tx, &claim_key)?.is_some_and(|row| {
                            row.envelopes
                                .progress
                                .as_ref()
                                .is_some_and(|progress| progress.phase == RestartPhase::Retired)
                                && row.retired_source.is_some_and(|source| source.is(&handle))
                        });
                    if retired_for_claim {
                        Ok(SessionPrep::RelaunchRetired)
                    } else if handle.external_session_id.is_some() {
                        Ok(SessionPrep::RetireAndRelaunch(handle.fence()))
                    } else {
                        Ok(SessionPrep::WakeCold)
                    }
                }
                HandleState::Warm => {
                    let needs_retire = store::handle_has_stale_pre_clear_context(tx, &handle);
                    if !needs_retire {
                        Ok(SessionPrep::AlreadyFreshWarm(handle.session_gen))
                    } else if authorized && handle.session_gen != auth_gen {
                        Err(StoreError::Blocked(DispatchBlock::FenceMoved))
                    } else {
                        Ok(SessionPrep::RetireAndRelaunch(handle.fence()))
                    }
                }
                _ => Err(StoreError::Blocked(DispatchBlock::FenceMoved)),
            }
        })
        .await
        .map_err(|error| match error {
            StoreError::Blocked(block) => block_error(block),
            other => DispatchError::Transient(format!("fresh session preparation failed: {other}")),
        })?;

        match prep {
            SessionPrep::ReuseWarm(session_gen) => Ok((session_gen, true)),
            SessionPrep::AlreadyFreshWarm(session_gen) => Ok((session_gen, false)),
            SessionPrep::LaunchFresh => Ok((self.launch(key, origin).await?, false)),
            SessionPrep::WakeCold => Ok((launched(self.launcher.wake(key).await)?, false)),
            SessionPrep::RelaunchRetired => Ok((
                launched(self.launcher.relaunch_retired(key, claim, origin).await)?,
                false,
            )),
            SessionPrep::RetireAndRelaunch(source) => {
                match self
                    .launcher
                    .retire(
                        key,
                        RetirePlan {
                            claim: claim.clone(),
                            origin,
                            source,
                        },
                    )
                    .await
                {
                    Ok(RetireOutcome::Retired(_)) => {}
                    Ok(RetireOutcome::Fenced(block)) => return Err(block_error(block)),
                    Ok(RetireOutcome::RecoveryHold) => {
                        return Err(DispatchError::Transient(
                            "fresh retirement held for recovery: old session exit unproven".into(),
                        ));
                    }
                    Err(error) => {
                        return Err(DispatchError::Transient(format!(
                            "fresh retirement failed: {error}"
                        )));
                    }
                }
                let session_gen =
                    launched(self.launcher.relaunch_retired(key, claim, origin).await)?;
                Ok((session_gen, false))
            }
        }
    }

    /// Delivers `text` as a new turn of kind `kind` on the authorized session.
    async fn deliver(
        &self,
        intent: &AgentDispatch,
        text: String,
        kind: AttemptKind,
    ) -> Result<DispatchAck, Failed> {
        let _inflight = self.enter(&intent.intent_key);
        let Some((key, authorized)) = self.session_for(intent) else {
            return Err(DispatchError::NotExecuted(NO_ROUTE_REASON.into()).into());
        };
        let Some(adapter) = self.adapter(&key) else {
            return Err(DispatchError::NotExecuted(format!(
                "no runtime adapter for harness {}",
                key.harness_key
            ))
            .into());
        };
        let Some(auth) = &intent.authorization else {
            return Err(DispatchError::NotExecuted(
                "dispatch carries no claim authorization".into(),
            )
            .into());
        };
        let claim = OutboxClaim {
            intent_key: intent.intent_key.clone(),
            claim_generation: intent.claim_generation,
        };
        let origin = TurnFence {
            turn_gen: auth.turn_gen,
            pin_gen: auth.pin_gen,
        };
        let (expected_gen, warm_reuse) = match self
            .prepare_session_for_delivery(&key, authorized, auth, &claim, origin)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => return Err(self.unless_held(&intent.agent_id, error).await.into()),
        };
        let attempt = TurnAttempt {
            intent_key: intent.intent_key.clone(),
            turn_id: intent.turn_id.clone(),
            turn_generation: intent.turn_generation,
        };
        let prepare_for = attempt.clone();
        let (warm, prepared) = self
            .warm(&key, expected_gen, move |tx, handle| {
                let prepared = store::prepare_delivery(tx, &handle.key, &prepare_for)?;
                let first = (handle.last_delivered_ordinal == 0
                    && (prepared.replay.is_none() || prepared.is_migration_continuation))
                    .then(|| first_turn_context(tx, &handle.key))
                    .flatten();
                Ok((prepared, first))
            })
            .await?;
        let (prepared, first) = prepared;
        let text = match first {
            Some(first) => turn_one_text(&self.docs, first, text).await?,
            None => text,
        };
        let reserved = ActiveAttempt {
            intent_key: attempt.intent_key.clone(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: attempt.turn_generation,
            kind,
            key: AttemptKey {
                harness_key: warm.key.harness_key.clone(),
                provider_key: warm.key.provider_key.clone(),
                account_key: warm.key.account_key.clone(),
            },
            session_gen: warm.session_gen,
            session_bind_token: warm.launch.session_bind_token.clone(),
            pin_generation: auth.pin_gen,
            phase: AttemptPhase::Reserved,
        };
        self.launcher
            .reserve_delivery(
                auth,
                &warm.key,
                warm.session_gen,
                &warm.launch,
                &claim,
                reserved.clone(),
                None,
            )
            .await
            .map_err(block_error)?;
        let governance = match self
            .governance_pre_dispatch_gate(intent, auth, &warm, warm_reuse)
            .await
        {
            Ok(governance) => governance,
            Err(error) => {
                self.release_reserved(&intent.agent_id, &intent.intent_key)
                    .await;
                return Err(Failed {
                    error,
                    delivered: None,
                });
            }
        };
        self.ledger
            .record_dispatched_governance(&intent.intent_key, governance);
        let delivery = Delivery {
            key: warm.key,
            session_gen: warm.session_gen,
            attempt: attempt.clone(),
            delivered_through: prepared.delivered_through,
        };
        let turn = TurnRequest {
            attempt,
            thread_id: intent.thread_id.clone(),
            text,
            replay: prepared.replay,
        };
        self.ledger
            .expect(&intent.agent_id, &turn.attempt, auth.pin_gen);
        match adapter.deliver_turn(&warm.launch, &turn).await {
            Ok(accepted) => match self.commit_accepted(&delivery).await {
                Ok(()) => {
                    let provider_turn_id = adapter.turn_identity(&warm.launch, &turn.attempt).await;
                    let active = ActiveAttempt {
                        phase: AttemptPhase::Accepted { provider_turn_id },
                        ..reserved
                    };
                    if self.stopped(&intent.agent_id).await {
                        // A Stop that committed while this turn was in flight: cancel it now that it is accepted.
                        let resolved = match self.record_acceptance(&intent.agent_id, &active).await
                        {
                            Ok(()) => {
                                self.resolve_stop_cancel(&intent.agent_id, &intent.intent_key, true)
                                    .await
                            }
                            Err(error) => Err(error),
                        };
                        if let Err(error) = resolved {
                            tracing::warn!(%error, "in-flight stop cancel left to its cancel row");
                        }
                    }
                    Ok(DispatchAck {
                        runtime_ack_id: accepted.runtime_ack_id,
                        active: Some(active),
                    })
                }
                Err(error) => Err(Failed {
                    error,
                    delivered: Some(Box::new(delivery)),
                }),
            },
            Err(PoolError::NeverRan(reason)) => {
                let ended = &delivery;
                Err(self
                    .session_ended(intent, &ended.key, ended.session_gen, authorized, reason)
                    .await)
            }
            Err(error) => Err(self
                .rejected(&intent.agent_id, claim, auth.pin_gen, error, delivery)
                .await),
        }
    }

    /// A session found over before it took this turn is let go. One that was warm already is relaunched, once per Send;
    /// one launched for this Send, or over again, fails it with the reason.
    async fn session_ended(
        &self,
        intent: &AgentDispatch,
        key: &SessionKey,
        session_gen: i64,
        was_warm: bool,
        reason: NotRun,
    ) -> Failed {
        self.release_reserved(&intent.agent_id, &intent.intent_key)
            .await;
        if let Err(error) = self
            .launcher
            .release_ended(key, session_gen, reason.clone())
            .await
        {
            return DispatchError::Transient(format!("ended session not released: {error}")).into();
        }
        let first = self.relaunched.lock().insert(intent.intent_key.clone());
        if was_warm && first {
            return DispatchError::Transient(format!("relaunching an ended session: {reason}"))
                .into();
        }
        self.unless_held(
            &intent.agent_id,
            DispatchError::NotExecuted(reason.to_string()),
        )
        .await
        .into()
    }

    /// A Send refused while its session is held stays queued behind that hold instead of failing as if nothing ran.
    async fn unless_held(&self, agent_id: &str, error: DispatchError) -> DispatchError {
        let (DispatchError::Permanent(reason)
        | DispatchError::NotExecuted(reason)
        | DispatchError::Rejected { detail: reason, .. }) = &error
        else {
            return error;
        };
        let agent = agent_id.to_owned();
        let held = store::write(&self.daemon, move |tx| {
            store::agent_has_session_recovery_hold(tx, &agent)
        })
        .await
        .unwrap_or(true);
        match held {
            true => DispatchError::Transient(format!("session held: {reason}")),
            false => error,
        }
    }

    /// A delivery the adapter proved refused before acceptance, with outage-class evidence, holds the agent and requeues its input.
    async fn rejected(
        &self,
        agent_id: &str,
        claim: OutboxClaim,
        pin_gen: u64,
        error: PoolError,
        delivery: Delivery,
    ) -> Failed {
        let PoolError::Refused { signal, .. } = &error else {
            return Failed {
                error: dispatch_error(error),
                delivered: Some(Box::new(delivery)),
            };
        };
        let signal = (**signal).clone();
        let error = dispatch_error(error);
        let attempt = delivery.attempt.clone();
        let agent = agent_id.to_owned();
        let held = store::write(&self.daemon, move |tx| {
            crate::scheduler::outage_rejected_in_tx(tx, &agent, &claim, &attempt, pin_gen, &signal)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await;
        match held {
            Ok(true) => Failed {
                error: DispatchError::Transient(format!("held after provider rejection: {error}")),
                delivered: None,
            },
            Ok(false) => Failed {
                error,
                delivered: Some(Box::new(delivery)),
            },
            Err(store_error) => {
                tracing::warn!(%store_error, "outage hold for a rejected delivery not written");
                Failed {
                    error,
                    delivered: Some(Box::new(delivery)),
                }
            }
        }
    }

    /// Records the runtime's acceptance on the session (retiring any replay); no ack is given until this commits.
    async fn commit_accepted(&self, delivery: &Delivery) -> Result<(), DispatchError> {
        let delivered = delivery.clone();
        store::write(&self.daemon, move |tx| {
            let handle = store::commit_turn_accepted(
                tx,
                &delivered.key,
                delivered.session_gen,
                delivered.delivered_through,
            )?;
            store::clear_pending_fresh_for_attempt(
                tx,
                &delivered.key.agent_id,
                &delivered.attempt.intent_key,
                delivered.attempt.turn_generation,
                delivered.delivered_through,
            );
            Ok(handle)
        })
        .await
        .map(drop)
        .map_err(|error| {
            DispatchError::Transient(format!(
                "accepted turn not recorded on its session: {error}"
            ))
        })
    }

    fn enter(&self, intent_key: &str) -> InFlight<'_> {
        self.inflight.lock().insert(intent_key.to_owned());
        InFlight {
            set: &self.inflight,
            intent_key: intent_key.to_owned(),
        }
    }

    async fn stopped(&self, agent_id: &str) -> bool {
        let agent_id = agent_id.to_owned();
        store::write(&self.daemon, move |tx| {
            Ok(store::resume_fence(tx, &agent_id) == Some(store::ResumeFence::Stopped))
        })
        .await
        .unwrap_or(true)
    }

    async fn open_attempt(&self, agent_id: &str) -> Result<Option<ActiveAttempt>, DispatchError> {
        let agent_id = agent_id.to_owned();
        store::write(&self.daemon, move |tx| {
            Ok(tx
                .internal_ref()
                .agents
                .get(&agent_id)
                .and_then(|meta| meta.active_attempt.clone()))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("attempt lookup failed: {error}")))
    }

    /// Classifies `attempt`'s session from its record: warm at its generation and token, a held or moving row
    /// reattached and verified through `adapter`, a proven exit (by row or by exact process exit), or unknown.
    async fn binding_of(
        &self,
        key: &SessionKey,
        attempt: &ActiveAttempt,
        adapter: &dyn RuntimeAdapter,
    ) -> Result<Binding, DispatchError> {
        let (target, session_gen, bind) = (
            key.clone(),
            attempt.session_gen,
            attempt.session_bind_token.clone(),
        );
        let (open, instance) = (attempt.clone(), self.launcher.instance().to_owned());
        let recorded = store::write(&self.daemon, move |tx| {
            if store::boot_absent_attempt(tx, &target.agent_id, &instance).as_ref() == Some(&open) {
                return Ok(Recorded::BootAbsent);
            }
            let Some(handle) = store::load(tx.sql, &target)? else {
                return Ok(Recorded::Unknown);
            };
            if handle.session_gen > session_gen {
                return Ok(Recorded::Exited);
            }
            if handle.session_gen != session_gen
                || handle.session_bind_token.as_deref() != Some(bind.as_str())
            {
                return Ok(Recorded::Unknown);
            }
            let process = store::session_process(tx, &target);
            Ok(match handle.state {
                HandleState::Warm => Recorded::Warm(store::launch_of(&handle, process.as_ref())),
                HandleState::Hibernated | HandleState::Closed => Recorded::Exited,
                HandleState::RecoveryHold | HandleState::Hibernating | HandleState::Resuming => {
                    Recorded::Unsettled(Box::new(handle), process)
                }
            })
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("session lookup failed: {error}")))?;
        Ok(match recorded {
            Recorded::BootAbsent => Binding::BootAbsent,
            Recorded::Warm(launch) => Binding::Live(launch),
            Recorded::Exited => Binding::Exited,
            Recorded::Unknown => Binding::Unknown,
            Recorded::Unsettled(handle, process) => {
                if handle.state == HandleState::RecoveryHold {
                    match self.launcher.reattach_verified(&handle, adapter).await {
                        Ok(reattached) => {
                            return Ok(self
                                .tracked_binding(key, attempt, adapter, reattached.launch)
                                .await);
                        }
                        // The host durably recorded this exact binding's unbind: the attempt's runtime is gone.
                        Err(ReattachRefused::Absent)
                            if adapter.runtime_class() == RuntimeClass::Multiplexed =>
                        {
                            return Ok(Binding::Exited);
                        }
                        Err(_) => {}
                    }
                }
                // Exact pid and start identity only; a runtime without a recorded process proves nothing here.
                match process
                    .as_ref()
                    .map(|process| self.launcher.exit_now(Some(process)))
                {
                    Some(Exit::Confirmed)
                        if adapter.runtime_class() != RuntimeClass::Multiplexed =>
                    {
                        Binding::Exited
                    }
                    _ => Binding::Unknown,
                }
            }
        })
    }

    /// A reattached held session is live for `attempt` only once its terminal can settle: a ledger that lost the
    /// attempt (a restarted daemon) resumes tracking on the reattached launch first, else the binding is untracked.
    async fn tracked_binding(
        &self,
        key: &SessionKey,
        attempt: &ActiveAttempt,
        adapter: &dyn RuntimeAdapter,
        launch: SessionLaunch,
    ) -> Binding {
        if self.ledger.ticket(&attempt.intent_key).is_some() {
            return Binding::Live(launch);
        }
        let turn = turn_of(attempt);
        self.ledger
            .expect(&key.agent_id, &turn, attempt.pin_generation);
        self.ledger.started(&turn.intent_key).await;
        let provider_turn_id = match &attempt.phase {
            AttemptPhase::Accepted { provider_turn_id } => provider_turn_id.as_deref(),
            AttemptPhase::Reserved => None,
        };
        match adapter
            .resume_tracking(&launch, &turn, provider_turn_id)
            .await
        {
            Ok(()) => Binding::Live(launch),
            Err(_) => {
                self.ledger.forget(&turn.intent_key);
                Binding::Untracked(launch)
            }
        }
    }

    /// Ends `attempt`'s turn on the provider, resolved from the record and never the pin (D2a Stop table). An
    /// interrupt already `sent` is never written again: only its terminal or a proven exit can end it now.
    async fn cancel_on_provider(
        &self,
        agent_id: &str,
        mut attempt: ActiveAttempt,
        sent: bool,
    ) -> Result<ProviderCancel, DispatchError> {
        let key = session_key_of(agent_id, &attempt);
        let Some(adapter) = self.adapter(&key) else {
            return Ok(ProviderCancel::Unproven("no runtime adapter".into()));
        };
        let (launch, tracked) = match self.binding_of(&key, &attempt, adapter.as_ref()).await? {
            Binding::Live(launch) => (launch, true),
            Binding::Untracked(launch) => (launch, false),
            Binding::Exited => return Ok(ProviderCancel::Ended(CancelResolution::ProvenExit)),
            Binding::BootAbsent => return Ok(ProviderCancel::BootAbsent(attempt)),
            Binding::Unknown => {
                return Ok(ProviderCancel::Unproven(
                    "session binding unverified".into(),
                ));
            }
        };
        if sent {
            return Ok(match tracked {
                true => ProviderCancel::Sent,
                false => {
                    ProviderCancel::Unproven("terminal tracking lost with the reattach".into())
                }
            });
        }
        let turn = turn_of(&attempt);
        if attempt.phase == AttemptPhase::Reserved {
            match adapter.reconcile_turn(&launch, &attempt.intent_key).await {
                TurnReconcile::Accepted(_) => {
                    let provider_turn_id = adapter.turn_identity(&launch, &turn).await;
                    attempt.phase = AttemptPhase::Accepted { provider_turn_id };
                    self.record_acceptance(agent_id, &attempt).await?;
                }
                TurnReconcile::NotExecuted => {
                    return Ok(ProviderCancel::Ended(CancelResolution::NotExecuted));
                }
                TurnReconcile::Unknown(why) => return Ok(ProviderCancel::Unproven(why)),
            }
        }
        let provider_turn_id = match &attempt.phase {
            AttemptPhase::Accepted { provider_turn_id } => provider_turn_id.as_deref(),
            AttemptPhase::Reserved => None,
        };
        let outcome = match provider_turn_id {
            Some(id) => match adapter.cancel_provider_turn(&launch, &turn, id).await {
                CancelOutcome::Cancelled => ProviderCancel::Ended(CancelResolution::Cancelled),
                CancelOutcome::AlreadyTerminal => {
                    ProviderCancel::Ended(CancelResolution::AlreadyTerminal)
                }
                CancelOutcome::Unknown => {
                    ProviderCancel::Unproven("provider cancel unknown".into())
                }
            },
            // A legacy cancel proves nothing on a shared host, which acks attempts it never had.
            None if tracked && adapter.runtime_class() == RuntimeClass::PerSessionSubprocess => {
                match adapter.cancel_turn(&launch, &turn).await {
                    Ok(()) => ProviderCancel::Sent,
                    Err(error) => ProviderCancel::Unproven(error.to_string()),
                }
            }
            None => ProviderCancel::Unproven("no provider turn id on a shared host".into()),
        };
        Ok(outcome)
    }

    async fn record_acceptance(
        &self,
        agent_id: &str,
        attempt: &ActiveAttempt,
    ) -> Result<(), DispatchError> {
        let (agent, accepted) = (agent_id.to_owned(), attempt.clone());
        store::write(&self.daemon, move |tx| {
            accept_attempt_in_tx(tx, &agent, &accepted);
            Ok(())
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("acceptance not recorded: {error}")))
    }

    /// The one resolver of a Stop's cancel, for every entry point: the `cancel:` row's dispatch and replay (boot
    /// included) and the delivering runner that saw the Stop at accept. It reads the durable phase, never resends
    /// a sent interrupt, and closes the row only on a resolution; anything unproven holds the session.
    async fn resolve_stop_cancel(
        &self,
        agent_id: &str,
        attempt_intent_key: &str,
        delivering: bool,
    ) -> Result<CancelPhase, DispatchError> {
        let (agent, key) = (agent_id.to_owned(), attempt_intent_key.to_owned());
        let (open, phase) = store::write(&self.daemon, move |tx| {
            let open = tx
                .internal_ref()
                .agents
                .get(&agent)
                .and_then(|meta| meta.active_attempt.clone())
                .filter(|open| open.intent_key == key);
            let phase = cancel_phase(tx, &key)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))?
                .unwrap_or_default();
            Ok((open, phase))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("cancel lookup failed: {error}")))?;
        if let CancelPhase::Resolved(resolution) = phase {
            return Ok(CancelPhase::Resolved(resolution));
        }
        let Some(open) = open else {
            return self
                .commit_cancel(agent_id, attempt_intent_key, CancelResolution::Terminal)
                .await;
        };
        if !delivering
            && open.phase == AttemptPhase::Reserved
            && self.inflight.lock().contains(&open.intent_key)
        {
            return Err(DispatchError::Transient(
                "reserved attempt still being delivered".into(),
            ));
        }
        let sent = matches!(phase, CancelPhase::Sent { .. });
        let session = session_key_of(agent_id, &open);
        match self.cancel_on_provider(agent_id, open, sent).await? {
            ProviderCancel::Ended(resolution) => {
                let resolved = self
                    .commit_cancel(agent_id, attempt_intent_key, resolution)
                    .await?;
                if resolution == CancelResolution::ProvenExit {
                    self.recover_exited(&session, HeldPass::ExitProven).await;
                }
                Ok(resolved)
            }
            ProviderCancel::BootAbsent(attempt) => {
                let (agent, key, instance) = (
                    agent_id.to_owned(),
                    attempt_intent_key.to_owned(),
                    self.launcher.instance().to_owned(),
                );
                let consumed = store::write(&self.daemon, move |tx| {
                    if !store::take_boot_absence(tx, &agent, &attempt, &instance) {
                        return Ok(false);
                    }
                    resolve_cancel_in_tx(tx, &agent, &key, CancelResolution::ProvenExit)
                        .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))?;
                    Ok(true)
                })
                .await
                .map_err(|error| {
                    DispatchError::Transient(format!("cancel not resolved: {error}"))
                })?;
                if !consumed {
                    return Err(DispatchError::Transient(
                        "boot absence proof moved before the cancel committed".into(),
                    ));
                }
                self.recover_exited(&session, HeldPass::ExitProven).await;
                Ok(CancelPhase::Resolved(CancelResolution::ProvenExit))
            }
            ProviderCancel::Sent => {
                let next = match phase {
                    CancelPhase::Sent { at_ms } => CancelPhase::Sent { at_ms },
                    _ => CancelPhase::Sent {
                        at_ms: store::write(&self.daemon, |tx| Ok(tx.now.timestamp_millis()))
                            .await
                            .unwrap_or_default(),
                    },
                };
                self.stamp_cancel(attempt_intent_key, next).await
            }
            ProviderCancel::Unproven(reason) => {
                let key = store::write(&self.daemon, {
                    let (agent, key) = (agent_id.to_owned(), attempt_intent_key.to_owned());
                    move |tx| {
                        Ok(tx
                            .internal_ref()
                            .agents
                            .get(&agent)
                            .and_then(|meta| meta.active_attempt.clone())
                            .filter(|open| open.intent_key == key)
                            .map(|open| session_key_of(&agent, &open)))
                    }
                })
                .await
                .map_err(|error| {
                    DispatchError::Transient(format!("cancel lookup failed: {error}"))
                })?;
                if let Some(key) = key {
                    self.hold_session(&key).await?;
                }
                self.stamp_cancel(attempt_intent_key, CancelPhase::Held { reason })
                    .await
            }
        }
    }

    async fn commit_cancel(
        &self,
        agent_id: &str,
        attempt_intent_key: &str,
        resolution: CancelResolution,
    ) -> Result<CancelPhase, DispatchError> {
        let (agent, key) = (agent_id.to_owned(), attempt_intent_key.to_owned());
        store::write(&self.daemon, move |tx| {
            resolve_cancel_in_tx(tx, &agent, &key, resolution)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("cancel not resolved: {error}")))?;
        Ok(CancelPhase::Resolved(resolution))
    }

    /// After a proven exit the held session goes through the hibernator's own recovery transition, which checks
    /// any `retire:` marker, effects and the fence itself; the cancel never releases a hold.
    async fn recover_exited(&self, key: &SessionKey, pass: HeldPass) {
        let target = key.clone();
        let held = store::write(&self.daemon, move |tx| {
            Ok(store::load(tx.sql, &target)?
                .filter(|handle| handle.state == HandleState::RecoveryHold)
                .map(|handle| {
                    let process = store::session_process(tx, &target);
                    (handle, process)
                }))
        })
        .await;
        match held {
            Ok(Some((handle, process))) => {
                if let Err(error) = self.launcher.reconcile_held(handle, process, pass).await {
                    tracing::warn!(?key, %error, "exited session left held for recovery");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(?key, %error, "exited session not loaded for recovery"),
        }
    }

    async fn stamp_cancel(
        &self,
        attempt_intent_key: &str,
        phase: CancelPhase,
    ) -> Result<CancelPhase, DispatchError> {
        let (key, stamped) = (attempt_intent_key.to_owned(), phase.clone());
        store::write(&self.daemon, move |tx| {
            stamp_cancel_in_tx(tx, &key, &stamped)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("cancel phase not recorded: {error}")))?;
        Ok(phase)
    }

    /// Fail-closed end of a cancel: the session goes to `recovery_hold`; with no holdable row the cancel retries.
    async fn hold_session(&self, key: &SessionKey) -> Result<(), DispatchError> {
        let target = key.clone();
        let held = store::write(&self.daemon, move |tx| {
            let Some(handle) = store::load(tx.sql, &target)? else {
                return Ok(false);
            };
            match handle.state {
                HandleState::RecoveryHold => Ok(true),
                HandleState::Warm | HandleState::Hibernating | HandleState::Resuming => {
                    store::hold_for_recovery(tx, &target, handle.fence()).map(|_| true)
                }
                _ => Ok(false),
            }
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("recovery hold failed: {error}")))?;
        match held {
            true => Ok(()),
            false => Err(DispatchError::Transient(format!(
                "cancel unproven and session {key:?} cannot be held; retried"
            ))),
        }
    }

    /// The `cancel:` row's dispatch and replay; it is done only once its cancel resolved.
    async fn cancel_stopped(
        &self,
        intent: &AgentDispatch,
        record: &ActiveAttempt,
    ) -> Result<DispatchAck, DispatchError> {
        match self
            .resolve_stop_cancel(&intent.agent_id, &record.intent_key, false)
            .await?
        {
            CancelPhase::Resolved(resolution) => Ok(DispatchAck::new(format!(
                "{}:{resolution:?}",
                intent.intent_key
            ))),
            phase => Err(DispatchError::Transient(format!(
                "stop cancel unresolved: {phase:?}"
            ))),
        }
    }

    /// OD1 SendNow: native injection into the accepted turn only; anything else is Permanent and the draft returns.
    async fn send_now(
        &self,
        intent: &AgentDispatch,
        text: &str,
    ) -> Result<DispatchAck, DispatchError> {
        let open = self
            .open_attempt(&intent.agent_id)
            .await?
            .filter(|open| matches!(open.phase, AttemptPhase::Accepted { .. }))
            .ok_or_else(|| DispatchError::Permanent("no accepted turn to steer".into()))?;
        if open.turn_generation != intent.turn_generation {
            return Err(DispatchError::Permanent(
                "the steered turn has moved on".into(),
            ));
        }
        let key = session_key_of(&intent.agent_id, &open);
        let adapter = self.adapter(&key).ok_or_else(|| {
            DispatchError::Permanent(format!(
                "no runtime adapter for harness {}",
                key.harness_key
            ))
        })?;
        let Binding::Live(launch) = self.binding_of(&key, &open, adapter.as_ref()).await? else {
            return Err(DispatchError::Permanent(
                "steered turn's session is not live".into(),
            ));
        };
        let fence = self.steer_fence(intent, open.pin_generation).await?;
        if let Some(fence) = fence {
            return Err(DispatchError::Permanent(format!(
                "steer fenced before injection: {fence:?}"
            )));
        }
        adapter
            .steer_turn(&launch, &turn_of(&open), text)
            .await
            .map_err(dispatch_error)?;
        Ok(DispatchAck::new(format!("steer:{}", intent.intent_key)))
    }

    /// SafeRestart: cancel the open attempt and stay Transient until it settles, then start the steer turn at gen+1.
    async fn safe_restart(
        &self,
        intent: &AgentDispatch,
        text: String,
    ) -> Result<DispatchAck, Failed> {
        let pin_gen = intent
            .authorization
            .as_ref()
            .map(|auth| auth.pin_gen)
            .unwrap_or_default();
        if let Some(open) = self.open_attempt(&intent.agent_id).await?
            && open.intent_key != intent.intent_key
        {
            // Only the turn this Steer was taken against is cancelled, and never after a Stop or Restart moved it.
            match self.steer_fence(intent, pin_gen).await? {
                Some(SteerFence::Moved(why)) => {
                    return Err(
                        DispatchError::NotExecuted(format!("safe restart fenced: {why}")).into(),
                    );
                }
                Some(SteerFence::Wait(why)) => {
                    return Err(
                        DispatchError::Transient(format!("safe restart waits: {why}")).into(),
                    );
                }
                None => {}
            }
            if open.turn_generation != intent.turn_generation {
                return Err(DispatchError::NotExecuted(
                    "the open attempt is not the turn this Steer restarts".into(),
                )
                .into());
            }
            if open.phase == AttemptPhase::Reserved
                && self.inflight.lock().contains(&open.intent_key)
            {
                return Err(
                    DispatchError::Transient("old attempt still being delivered".into()).into(),
                );
            }
            let end = self
                .cancel_on_provider(&intent.agent_id, open.clone(), false)
                .await?;
            if let ProviderCancel::Unproven(_) = end {
                self.hold_session(&session_key_of(&intent.agent_id, &open))
                    .await?;
            }
            return Err(DispatchError::Transient(format!(
                "old attempt cancel {end:?}; waiting for its settle"
            ))
            .into());
        }
        let (agent, key, claim_gen, old_gen) = (
            intent.agent_id.clone(),
            intent.intent_key.clone(),
            intent.claim_generation,
            intent.turn_generation,
        );
        let begun = store::write(&self.daemon, move |tx| {
            begin_safe_restart_in_tx(tx, &agent, &key, claim_gen, pin_gen, old_gen)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("safe restart not begun: {error}")))?;
        let generation = match begun {
            SafeRestartBegin::Begun(generation) => generation,
            SafeRestartBegin::Wait(why) => return Err(DispatchError::Transient(why).into()),
            SafeRestartBegin::Fenced(why) => return Err(DispatchError::NotExecuted(why).into()),
        };
        let mut steer = intent.clone();
        steer.turn_generation = generation;
        if let Some(auth) = steer.authorization.as_mut() {
            auth.turn_gen = generation;
        }
        self.deliver(&steer, text, AttemptKind::SafeRestart).await
    }

    async fn steer_fence(
        &self,
        intent: &AgentDispatch,
        pin_generation: u64,
    ) -> Result<Option<SteerFence>, DispatchError> {
        let (agent, key, claim_gen, turn_gen) = (
            intent.agent_id.clone(),
            intent.intent_key.clone(),
            intent.claim_generation,
            intent.turn_generation,
        );
        store::write(&self.daemon, move |tx| {
            steer_fence_in_tx(tx, &agent, &key, claim_gen, pin_generation, turn_gen)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("steer fence check failed: {error}")))
    }

    /// Delivery plus the bookkeeping `reconcile` relies on for whatever it left unproven.
    async fn tracked(
        &self,
        intent: &AgentDispatch,
        outcome: Result<DispatchAck, Failed>,
    ) -> Result<DispatchAck, DispatchError> {
        let failed = match outcome {
            Ok(ack) => {
                self.relaunched.lock().remove(&intent.intent_key);
                return Ok(ack);
            }
            Err(failed) => failed,
        };
        if !matches!(failed.error, DispatchError::Transient(_)) {
            self.relaunched.lock().remove(&intent.intent_key);
        }
        match (&failed.error, failed.delivered) {
            (DispatchError::Transient(_), Some(delivery)) => {
                self.attempts
                    .lock()
                    .insert(intent.intent_key.clone(), Attempted::Delivered(delivery));
            }
            (DispatchError::Transient(_), None) => {
                self.ledger.forget(&intent.intent_key);
                self.requeue_undelivered(intent).await;
            }
            _ => {
                self.ledger.forget(&intent.intent_key);
                self.release_reserved(&intent.agent_id, &intent.intent_key)
                    .await;
            }
        }
        Err(failed.error)
    }

    async fn reconcile_delivered(
        &self,
        delivery: Delivery,
    ) -> Result<ReconcileOutcome, DispatchError> {
        let Some(adapter) = self.adapter(&delivery.key) else {
            return Ok(ReconcileOutcome::Uncertain(format!(
                "no runtime adapter for harness {}",
                delivery.key.harness_key
            )));
        };
        let warm = match self
            .warm(&delivery.key, delivery.session_gen, |_, _| Ok(()))
            .await
        {
            Ok((warm, ())) => warm,
            Err(error) => return Ok(ReconcileOutcome::Uncertain(error.to_string())),
        };
        Ok(
            match adapter
                .reconcile_turn(&warm.launch, &delivery.attempt.intent_key)
                .await
            {
                TurnReconcile::Accepted(accepted) => {
                    if let Err(error) = self.commit_accepted(&delivery).await {
                        let intent_key = delivery.attempt.intent_key.clone();
                        self.attempts
                            .lock()
                            .insert(intent_key, Attempted::Delivered(Box::new(delivery)));
                        return Err(error);
                    }
                    let provider_turn_id =
                        adapter.turn_identity(&warm.launch, &delivery.attempt).await;
                    let active = self
                        .open_attempt(&delivery.key.agent_id)
                        .await?
                        .filter(|open| open.intent_key == delivery.attempt.intent_key)
                        .map(|reserved| ActiveAttempt {
                            phase: AttemptPhase::Accepted { provider_turn_id },
                            ..reserved
                        });
                    ReconcileOutcome::Confirmed(DispatchAck {
                        runtime_ack_id: accepted.runtime_ack_id,
                        active,
                    })
                }
                TurnReconcile::NotExecuted => {
                    self.ledger.forget(&delivery.attempt.intent_key);
                    self.release_reserved(&delivery.key.agent_id, &delivery.attempt.intent_key)
                        .await;
                    ReconcileOutcome::NotExecuted
                }
                TurnReconcile::Unknown(reason) => ReconcileOutcome::Uncertain(reason),
            },
        )
    }
}

impl AgentRunner for PoolRunner {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            self.attempts.lock().remove(&intent.intent_key);
            match &intent.action {
                AgentDispatchAction::RestartAgent { context_policy } => {
                    self.restart(&intent, *context_policy).await
                }
                AgentDispatchAction::CancelTurn { attempt } => {
                    self.cancel_stopped(&intent, attempt).await
                }
                AgentDispatchAction::Steer {
                    method: v1::SteerMethod::SendNow,
                    payload_text,
                    ..
                } => self.send_now(&intent, payload_text).await,
                AgentDispatchAction::Steer {
                    method: v1::SteerMethod::SafeRestart,
                    payload_text,
                    ..
                } => {
                    let outcome = self.safe_restart(&intent, payload_text.clone()).await;
                    self.tracked(&intent, outcome).await
                }
                AgentDispatchAction::Send { payload_text } => {
                    let outcome = self
                        .deliver(&intent, payload_text.clone(), AttemptKind::Send)
                        .await;
                    self.tracked(&intent, outcome).await
                }
            }
        })
    }

    /// A restart answers from its durable progress; any other intent only if this runner left it `Transient`.
    fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
        let attempted = self.attempts.lock().remove(intent_key);
        let intent_key = intent_key.to_owned();
        Box::pin(async move {
            let lookup = |key: &SessionKey| self.adapter(key);
            if let Some(outcome) = self.restarter(&lookup).reconcile(&intent_key).await {
                return outcome;
            }
            let outcome = match attempted {
                Some(Attempted::Undelivered) => Ok(ReconcileOutcome::NotExecuted),
                Some(Attempted::Delivered(delivery)) => self.reconcile_delivered(*delivery).await,
                None => self.unrecorded(&intent_key).await,
            };
            if matches!(
                outcome,
                Ok(ReconcileOutcome::NotExecuted | ReconcileOutcome::Uncertain(_))
            ) {
                self.ledger.forget(&intent_key);
            }
            outcome
        })
    }

    fn dispatched<'a>(&'a self, intent_key: &'a str) -> Io<'a, ()> {
        Box::pin(self.ledger.started(intent_key))
    }

    fn quarantined(&self, agent_id: &str) -> bool {
        self.ledger.quarantined(agent_id)
    }

    fn recover_held<'a>(&'a self, agent_id: &'a str) -> Io<'a, HeldRecovery> {
        Box::pin(async move {
            let requested = match self.owner_requested(agent_id).await {
                Ok(requested) => requested,
                Err(reason) => return HeldRecovery::StillHeld { reason },
            };
            let remaining = requested.len();
            // Each hold instance's request, its row, Stop and Pause are re-read in the tx that releases it.
            for (key, hold_id) in &requested {
                let pass = HeldPass::OwnerRequested { hold_id: *hold_id };
                self.recover_exited(key, pass).await;
            }
            let agent = agent_id.to_owned();
            match store::write(&self.daemon, move |tx| {
                store::agent_has_session_recovery_hold(tx, &agent)
            })
            .await
            {
                Ok(false) => HeldRecovery::Released,
                _ => HeldRecovery::StillHeld {
                    reason: format!(
                        "runtime or effects unproven: {remaining} requested session(s), some still held"
                    ),
                },
            }
        })
    }
}

impl PoolRunner {
    /// An intent this runner holds no record of: a Send whose claim never reserved a delivery provably never ran.
    async fn unrecorded(&self, intent_key: &str) -> Result<ReconcileOutcome, DispatchError> {
        let key = intent_key.to_owned();
        let never_reserved = store::write(&self.daemon, move |tx| {
            crate::mission::send_never_reserved(tx, &key)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("claim lookup failed: {error}")))?;
        Ok(match never_reserved {
            true => ReconcileOutcome::NotExecuted,
            false => ReconcileOutcome::Uncertain("no runtime record of this intent".into()),
        })
    }

    /// The agent's held session instances the Owner asked to recover, sampled in one tx with the Stop and Pause fences.
    async fn owner_requested(&self, agent_id: &str) -> Result<Vec<(SessionKey, u64)>, String> {
        let agent = agent_id.to_owned();
        store::write(&self.daemon, move |tx| {
            crate::mission::owner_recovery_sessions(tx, &agent)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await
        .map_err(|error| format!("owner request not readable: {error}"))
    }
}

/// The outbox worker's stop sender and task.
pub type OutboxWorker = (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
);

/// akortd's dispatch wiring: a `PoolRunner` over `registry` behind the hibernator's gate.
pub fn spawn_outbox_worker(
    daemon: &Arc<AkortDaemon>,
    registry: &RuntimeTable,
    gate: Arc<Hibernator>,
    ledger: Arc<TurnLedger>,
) -> Option<OutboxWorker> {
    let runner = Arc::new(
        PoolRunner::new(daemon.clone(), registry, gate.clone(), ledger)
            .with_doc_hints(Arc::new(crate::doc_hints::DocHints::new(daemon.clone()))),
    );
    daemon.spawn_stoppable_gated_outbox_worker(runner, gate, OutboxRetry::default())
}

/// Shutdown order: close claim admission, stop and join the outbox worker, then drain in-flight resumes.
pub async fn shutdown_dispatch(
    hibernator: &Hibernator,
    worker: Option<OutboxWorker>,
    deadline: tokio::time::Instant,
    late_deadline: tokio::time::Instant,
) {
    hibernator.close_admission();
    if let Some((stop, task)) = worker {
        let _ = stop.send(true);
        let _ = task.await;
    }
    hibernator.drain(deadline, late_deadline).await;
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::daemon::test_support::{self as ts, TempDir};
    use crate::memory::FakeSampler;
    use crate::mission::{AgentOutboxPayload, OUTBOX_KIND_SEND, send_intent_key};
    use crate::pool::SessionBinding;
    use crate::pool::{
        FakeAdapter, FakeCall, LaunchSpec, Prepared, ReattachRefused, Reattached, RuntimeClass,
        TerminateOutcome, TurnAccepted, TurnObserver, TurnOutcome,
    };
    use crate::settle::SettlementBridge;
    use crate::transcript::Output;
    use crate::workspace::{LaunchSpecSource, WorkspaceError};

    /// A `FakeAdapter` whose turn delivery and reconciliation are scripted and recorded.
    /// Idempotent per `intent_key` like a real runtime: a repeat delivery returns the first ack and is not re-sent.
    struct TurnAdapter {
        inner: FakeAdapter,
        deliver: Mutex<Result<TurnAccepted, PoolError>>,
        reconcile: Mutex<Option<TurnReconcile>>,
        accepted: Mutex<BTreeMap<String, TurnAccepted>>,
        turns: Mutex<Vec<(SessionLaunch, TurnRequest)>>,
        /// When set, the next acceptance (delivery or reconcile) moves `a1`'s session out of `warm`, so its commit fails.
        unwarm_on_accept: Mutex<Option<Arc<AkortDaemon>>>,
        /// When set, `spawn` signals the first `Notify` and waits on the second before launching.
        hold_spawn: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
        /// When set, the runtime reports the turn completed before `deliver_turn` returns.
        settle_on_accept: Mutex<Option<Arc<dyn TurnObserver>>>,
        /// When set, a failing delivery first reports this provider signal, as a rejected request does.
        reject_with: Mutex<Option<(Arc<dyn TurnObserver>, crate::ProviderSignal)>>,
    }

    impl TurnAdapter {
        fn accepting() -> Arc<Self> {
            Arc::new(Self {
                inner: FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess),
                deliver: Mutex::new(Ok(TurnAccepted {
                    runtime_ack_id: "rt-ack".into(),
                })),
                reconcile: Mutex::new(None),
                accepted: Mutex::new(BTreeMap::new()),
                turns: Mutex::new(Vec::new()),
                unwarm_on_accept: Mutex::new(None),
                hold_spawn: Mutex::new(None),
                settle_on_accept: Mutex::new(None),
                reject_with: Mutex::new(None),
            })
        }

        fn deliver_fails(&self, error: PoolError) {
            *self.deliver.lock() = Err(error);
        }

        fn turns(&self) -> Vec<(SessionLaunch, TurnRequest)> {
            self.turns.lock().clone()
        }
    }

    impl RuntimeAdapter for TurnAdapter {
        fn adapter_key(&self) -> &'static str {
            self.inner.adapter_key()
        }

        fn runtime_class(&self) -> RuntimeClass {
            self.inner.runtime_class()
        }

        fn prepare<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
        ) -> Io<'a, Result<Prepared, PoolError>> {
            self.inner.prepare(key, spec)
        }

        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            Box::pin(async move {
                let hold = self.hold_spawn.lock().take();
                if let Some((entered, release)) = hold {
                    entered.notify_one();
                    release.notified().await;
                }
                self.inner.spawn(key, spec, binding).await
            })
        }

        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.inner.resume(key, spec, external_session_id, binding)
        }

        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<Reattached, ReattachRefused>> {
            self.inner.reattach(key, binding)
        }

        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
            self.inner.terminate(launch)
        }

        fn deliver_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            turn: &'a TurnRequest,
        ) -> Io<'a, Result<TurnAccepted, PoolError>> {
            Box::pin(async move {
                if let Some(ack) = self.accepted.lock().get(&turn.attempt.intent_key) {
                    return Ok(ack.clone());
                }
                self.turns.lock().push((launch.clone(), turn.clone()));
                let rejected = self.deliver.lock().is_err();
                let reject_with = self.reject_with.lock().clone().filter(|_| rejected);
                if let Some((observer, signal)) = reject_with {
                    observer
                        .on_provider_error("a1", &turn.attempt, signal)
                        .await;
                }
                let accepted = self.deliver.lock().clone()?;
                self.accepted
                    .lock()
                    .insert(turn.attempt.intent_key.clone(), accepted.clone());
                self.unwarm_if_armed().await;
                let settle = self.settle_on_accept.lock().take();
                if let Some(observer) = settle {
                    observer
                        .on_turn_settled("a1", &turn.attempt, TurnOutcome::Completed)
                        .await;
                }
                Ok(accepted)
            })
        }

        fn reconcile_turn<'a>(
            &'a self,
            _launch: &'a SessionLaunch,
            intent_key: &'a str,
        ) -> Io<'a, TurnReconcile> {
            Box::pin(async move {
                if let Some(scripted) = self.reconcile.lock().clone() {
                    return scripted;
                }
                let accepted = self.accepted.lock().get(intent_key).cloned();
                match accepted {
                    Some(ack) => {
                        self.unwarm_if_armed().await;
                        TurnReconcile::Accepted(ack)
                    }
                    None => TurnReconcile::NotExecuted,
                }
            })
        }
    }

    impl TurnAdapter {
        async fn unwarm_if_armed(&self) {
            let armed = self.unwarm_on_accept.lock().take();
            if let Some(daemon) = armed {
                set_handle_state(&daemon, HandleState::Hibernating).await;
            }
        }
    }

    /// Moves agent `a1`'s session row to `state`, keeping its generation and launch identity.
    async fn set_handle_state(daemon: &AkortDaemon, state: HandleState) {
        store::write(daemon, move |tx| {
            let key = ts::key("a1", "claude", "acct");
            let mut handle = store::load(tx.sql, &key)?.unwrap();
            handle.state = state;
            store::put_handle(tx, &handle)
        })
        .await
        .unwrap();
    }

    async fn stop_agent(daemon: &AkortDaemon) {
        store::write(daemon, |tx| {
            let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
            agent.state = Some(v1::AgentState::Stopped as i32);
            tx.put(agent);
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Agent `a1`'s state, current turn id and whether that turn is settled.
    fn turn_state(daemon: &AkortDaemon) -> (Option<v1::AgentState>, String, bool) {
        daemon.read(|state| {
            let meta = state.internal.agents.get("a1").unwrap();
            (
                state
                    .get::<v1::Agent>("a1")
                    .and_then(crate::state::agent_state),
                meta.turn_id.clone(),
                meta.turn_settled,
            )
        })
    }

    /// Pins `key` with a complete governed route identity: model, role, mission and an active account.
    async fn pin_governed(daemon: &AkortDaemon, key: &SessionKey) {
        ts::pin(daemon, key).await;
        let key = key.clone();
        store::write(daemon, move |tx| {
            let mut pin = tx.get::<v1::Pin>(&key.agent_id).cloned().unwrap();
            if let Some(route) = pin.route.as_mut() {
                route.model_key = "claude-sonnet".into();
                route.pool_key = "claude-pool".into();
            }
            tx.put(pin);
            let mut agent = tx.get::<v1::Agent>(&key.agent_id).cloned().unwrap();
            agent.role_key = "test-worker".into();
            tx.put(agent);
            if let Some(meta) = tx.internal().agents.get_mut(&key.agent_id) {
                meta.mission_id = "m1".into();
            }
            if tx.get::<v1::Account>(&key.account_key).is_none() {
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", &key.account_key, 1)),
                    harness_key: key.harness_key.clone(),
                    label: key.account_key.clone(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                });
                crate::routing::accounts::register_source(
                    tx,
                    &key.harness_key,
                    &key.account_key,
                    &key.account_key,
                    100,
                    crate::routing::accounts::SourceBinding::OwnHome,
                )
                .expect("source");
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    struct FixedSpec(Result<PathBuf, WorkspaceError>);

    impl LaunchSpecSource for FixedSpec {
        fn launch_spec(
            &self,
            _state: &crate::state::DaemonState,
            _key: &SessionKey,
        ) -> Result<LaunchSpec, WorkspaceError> {
            Ok(LaunchSpec {
                cwd: self.0.clone()?,
                ..LaunchSpec::default()
            })
        }
    }

    struct Rig {
        _dir: TempDir,
        daemon: Arc<AkortDaemon>,
        adapter: Arc<TurnAdapter>,
        hibernator: Arc<Hibernator>,
        ledger: Arc<TurnLedger>,
        runner: PoolRunner,
        key: SessionKey,
    }

    async fn rig(label: &str, spec: FixedSpec) -> Rig {
        let dir = TempDir::new(label);
        let daemon = ts::open(&dir, ts::clock());
        let key = ts::key("a1", "claude", "acct");
        store::write(&daemon, |tx| {
            let agent = v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "thread-a1".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            };
            tx.put(agent);
            tx.internal().agents.insert(
                "a1".into(),
                crate::state::AgentMeta {
                    turn_generation: 0,
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .unwrap();
        pin_governed(&daemon, &key).await;
        let adapter = TurnAdapter::accepting();
        let registry = RuntimeTable::empty().with(adapter.clone());
        let hibernator = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                ts::clock(),
                Arc::new(crate::process::ProcfsHost),
            )
            .with_registry(&registry)
            .with_launch_specs(Arc::new(spec)),
        );
        let ledger = Arc::new(TurnLedger::new(daemon.clone()));
        let runner = PoolRunner::new(
            daemon.clone(),
            &registry,
            hibernator.clone(),
            ledger.clone(),
        );
        Rig {
            _dir: dir,
            daemon,
            adapter,
            hibernator,
            ledger,
            runner,
            key,
        }
    }

    impl Rig {
        async fn warm(&self) {
            let mut handle = ts::handle(&self.key, HandleState::Warm);
            handle.launch_marker = store::LaunchMarker::Running;
            handle.session_bind_token = Some("bind-1".into());
            ts::seed(&self.daemon, handle).await;
        }

        fn open_attempt_cleared(&self) -> bool {
            self.daemon.read(|state| {
                state
                    .internal
                    .agents
                    .get("a1")
                    .is_some_and(|meta| meta.active_attempt.is_none())
            })
        }

        async fn enqueue_send(&self, text: &str) -> String {
            self.enqueue_command("cmd-1", text).await
        }

        async fn enqueue_command(&self, command_id: &str, text: &str) -> String {
            let intent_key = send_intent_key("a1", "", "", command_id);
            let (key, text, command_id) =
                (intent_key.clone(), text.to_owned(), command_id.to_owned());
            store::write(&self.daemon, move |tx| {
                let turn_generation = tx
                    .internal_ref()
                    .agents
                    .get("a1")
                    .map_or(1, |meta| meta.turn_generation + 1);
                let mut payload = serde_json::to_value(AgentOutboxPayload::Send {
                    agent_id: "a1".into(),
                    thread_id: "thread-a1".into(),
                    turn_id: format!("turn-a1-{turn_generation}"),
                    turn_generation,
                    payload_text: text,
                    command_id,
                    actor: String::new(),
                    device_id: String::new(),
                    target_bytes: Vec::new(),
                    result_ref_bytes: Vec::new(),
                    revision: 0,
                })
                .unwrap();
                payload["origin"] = serde_json::to_value(store::turn_fence(tx, "a1")).unwrap();
                tx.enqueue(
                    key,
                    OUTBOX_KIND_SEND,
                    ("agents", "a1"),
                    serde_json::to_vec(&payload).unwrap(),
                );
                Ok(())
            })
            .await
            .unwrap();
            intent_key
        }

        async fn drain(&self) -> crate::mission::AgentOutboxReport {
            self.daemon
                .drain_agent_outbox_gated(&self.runner, self.hibernator.clone())
                .await
                .unwrap()
        }

        /// A dispatch authorized by the real gate, as the outbox worker would hand it over.
        async fn dispatch(&self, action: AgentDispatchAction) -> AgentDispatch {
            let authorization = store::write(&self.daemon, |tx| {
                Ok(match store::check_dispatch(tx, "a1") {
                    store::DispatchCheck::Authorized(auth) => auth,
                    other => panic!("not authorized: {other:?}"),
                })
            })
            .await
            .unwrap();
            let origin = TurnFence {
                turn_gen: authorization.turn_gen,
                pin_gen: authorization.pin_gen,
            };
            let payload = serde_json::json!({ "pre_reservation_claim": 1, "origin": origin });
            self.daemon
                .host(move |tx| {
                    tx.sql
                        .execute(
                            "INSERT OR IGNORE INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                             VALUES ('intent-1', ?1, ?2, 'claimed', 1, 0, 'agents', 'a1')",
                            rusqlite::params![crate::mission::OUTBOX_KIND_SEND, payload.to_string().into_bytes()],
                        )
                        .unwrap();
                    Ok(())
                })
                .await
                .unwrap()
                .unwrap();
            AgentDispatch {
                intent_key: "intent-1".into(),
                claim_generation: 1,
                agent_id: "a1".into(),
                thread_id: "thread-a1".into(),
                turn_id: "turn-a1-1".into(),
                turn_generation: 1,
                command_id: "cmd-1".into(),
                action,
                origin,
                authorization: Some(authorization),
            }
        }
    }

    fn send(text: &str) -> AgentDispatchAction {
        AgentDispatchAction::Send {
            payload_text: text.into(),
        }
    }

    fn no_spec() -> FixedSpec {
        FixedSpec(Err(WorkspaceError::NoWorkspace("a1".into())))
    }

    async fn claims(daemon: &AkortDaemon) -> usize {
        store::write(daemon, |tx| {
            Ok(crate::mission::claimed_dispatch_keys(tx.sql, "a1")?.len())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn warm_authorized_send_reaches_deliver_turn_through_the_gate() {
        let rig = rig("runner-warm", no_spec()).await;
        rig.warm().await;
        let intent_key = rig.enqueue_send("hello").await;

        let report = rig.drain().await;

        assert_eq!((report.settled, report.failed), (1, 0), "{report:?}");
        let turns = rig.adapter.turns();
        assert_eq!(turns.len(), 1);
        let (launch, turn) = &turns[0];
        assert_eq!(launch.external_session_id, "ext-acct");
        assert_eq!(turn.text, "hello");
        assert_eq!(turn.thread_id, "thread-a1");
        assert_eq!(
            turn.attempt,
            TurnAttempt {
                intent_key,
                turn_id: "turn-a1-1".into(),
                turn_generation: 1,
            }
        );
        assert_eq!(turn.replay, None);
        assert!(
            !rig.adapter
                .inner
                .calls()
                .iter()
                .any(|call| matches!(call, FakeCall::Spawn(_))),
            "a warm-authorized dispatch never launches"
        );
    }

    #[tokio::test]
    async fn not_wired_delivery_settles_not_executed_through_the_gate() {
        let rig = rig("runner-not-wired", no_spec()).await;
        rig.warm().await;
        rig.adapter.deliver_fails(PoolError::NotWired {
            adapter_key: "claude",
            operation: "deliver_turn",
        });
        rig.enqueue_send("hello").await;

        let report = rig.drain().await;

        assert_eq!((report.settled, report.failed), (0, 1), "{report:?}");
        assert_eq!(rig.adapter.turns().len(), 1);
        assert_eq!(
            claims(&rig.daemon).await,
            0,
            "the claim is settled, not held"
        );
    }

    #[tokio::test]
    async fn fresh_launch_uses_the_launch_spec_source_then_delivers() {
        let dir = TempDir::new("runner-fresh-cwd");
        let rig = rig("runner-fresh", FixedSpec(Ok(dir.0.clone()))).await;

        let ack = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

        assert_eq!(ack.map(|ack| ack.runtime_ack_id), Ok("rt-ack".to_owned()));
        let specs = rig.adapter.inner.launch_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].1.cwd, dir.0);
        let recorded = ts::get(&rig.daemon, &specs[0].0).await;
        assert_eq!(recorded.state, HandleState::Warm);
        let turns = rig.adapter.turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(
            Some(turns[0].0.external_session_id.clone()),
            recorded.external_session_id
        );
    }

    #[tokio::test]
    async fn unresolvable_workspace_fails_closed_without_spawning() {
        let rig = rig("runner-no-ws", no_spec()).await;

        let result = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

        assert!(
            matches!(&result, Err(DispatchError::Permanent(reason)) if reason.contains("has no workspace")),
            "{result:?}"
        );
        assert!(rig.adapter.inner.calls().is_empty());
        assert!(rig.adapter.turns().is_empty());
    }

    #[tokio::test]
    async fn send_now_without_an_accepted_turn_is_permanent_and_an_unclaimed_restart_touches_nothing()
     {
        let rig = rig("runner-steer", no_spec()).await;
        rig.warm().await;
        let steer = AgentDispatchAction::Steer {
            method: v1::SteerMethod::SendNow,
            payload_text: "x".into(),
            promoted_item_id: None,
        };
        let result = rig.runner.dispatch(rig.dispatch(steer).await).await;
        assert!(
            matches!(&result, Err(DispatchError::Permanent(reason)) if reason.contains("no accepted turn")),
            "{result:?}"
        );
        let restart = AgentDispatch {
            intent_key: "restart-unclaimed".into(),
            ..rig
                .dispatch(AgentDispatchAction::RestartAgent {
                    context_policy: v1::ContextPolicy::default(),
                })
                .await
        };
        let result = rig.runner.dispatch(restart).await;
        assert!(
            matches!(result, Err(DispatchError::Transient(_))),
            "a restart without its claimed row is fenced, never planned: {result:?}"
        );
        assert!(rig.adapter.turns().is_empty());
        assert!(rig.adapter.inner.calls().is_empty());
    }

    #[tokio::test]
    async fn a_failed_launch_requeues_the_claim_durably() {
        let dir = TempDir::new("runner-reconcile-cwd");
        let rig = rig("runner-reconcile", FixedSpec(Ok(dir.0.clone()))).await;
        rig.adapter
            .inner
            .fail_next_launch(PoolError::Launch("boom".into()));

        let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
        assert!(
            matches!(failed, Err(DispatchError::Transient(_))),
            "{failed:?}"
        );
        assert_eq!(
            outbox_row(&rig.daemon, "intent-1").await.0,
            "pending",
            "proven undelivered, so requeued durably rather than remembered in memory"
        );
        assert!(
            matches!(
                rig.runner.reconcile("intent-1").await,
                Ok(ReconcileOutcome::Uncertain(_))
            ),
            "no in-memory record is left to answer from"
        );
    }

    #[tokio::test]
    async fn reconcile_asks_the_runtime_after_a_lost_delivery() {
        let rig = rig("runner-reconcile-delivered", no_spec()).await;
        rig.warm().await;
        rig.adapter
            .deliver_fails(PoolError::Launch("pipe closed".into()));
        let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
        assert!(
            matches!(failed, Err(DispatchError::Transient(_))),
            "{failed:?}"
        );
        *rig.adapter.reconcile.lock() = Some(TurnReconcile::Accepted(TurnAccepted {
            runtime_ack_id: "rt-late".into(),
        }));
        assert!(
            matches!(
                rig.runner.reconcile("intent-1").await,
                Ok(ReconcileOutcome::Confirmed(DispatchAck { runtime_ack_id, active: Some(active) }))
                    if runtime_ack_id == "rt-late" && matches!(active.phase, AttemptPhase::Accepted { .. })
            ),
            "the confirmed acceptance lands on its reservation"
        );
    }

    #[tokio::test]
    async fn an_unrecorded_acceptance_is_not_acked_and_the_retry_acks_once() {
        let rig = rig("runner-commit-fails", no_spec()).await;
        rig.warm().await;
        *rig.adapter.unwarm_on_accept.lock() = Some(rig.daemon.clone());

        let first = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
        assert!(
            matches!(&first, Err(DispatchError::Transient(reason)) if reason.contains("not recorded")),
            "{first:?}"
        );

        set_handle_state(&rig.daemon, HandleState::Warm).await;
        *rig.adapter.unwarm_on_accept.lock() = Some(rig.daemon.clone());
        assert!(
            matches!(
                rig.runner.reconcile("intent-1").await,
                Err(DispatchError::Transient(_))
            ),
            "a reconcile that cannot commit does not confirm"
        );

        set_handle_state(&rig.daemon, HandleState::Warm).await;
        assert!(matches!(
            rig.runner.reconcile("intent-1").await,
            Ok(ReconcileOutcome::Confirmed(DispatchAck { runtime_ack_id, active: Some(_) }))
                if runtime_ack_id == "rt-ack"
        ));
        let again = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
        assert_eq!(again.map(|ack| ack.runtime_ack_id), Ok("rt-ack".to_owned()));
        assert_eq!(
            rig.adapter.turns().len(),
            1,
            "the input reached the runtime once"
        );
    }

    #[tokio::test]
    async fn a_rejected_turn_is_permanent_and_never_reconciled() {
        let rig = rig("runner-turn-rejected", no_spec()).await;
        rig.warm().await;
        rig.adapter
            .deliver_fails(PoolError::TurnRejected("input too large".into()));

        let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

        assert!(
            matches!(
                &failed,
                Err(DispatchError::Rejected { shown, detail })
                    if detail.contains("input too large") && !shown.contains("input too large")
            ),
            "{failed:?}"
        );
        assert_eq!(rig.adapter.turns().len(), 1);
        assert!(matches!(
            rig.runner.reconcile("intent-1").await,
            Ok(ReconcileOutcome::Uncertain(_))
        ));
    }

    async fn outbox_row(daemon: &AkortDaemon, intent_key: &str) -> (String, i64) {
        let intent_key = intent_key.to_owned();
        store::write(daemon, move |tx| {
            Ok(tx.sql.query_row(
                "SELECT state, claim_generation FROM outbox WHERE intent_key = ?1",
                [intent_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .unwrap()
    }

    fn refused_429() -> PoolError {
        PoolError::Refused {
            error: Box::new(PoolError::TurnRejected("HTTP 429".into())),
            signal: Box::new(crate::ProviderSignal {
                http_status: Some(429),
                retry_after_ms: Some(30_000),
                ..Default::default()
            }),
        }
    }

    #[tokio::test]
    async fn a_refused_429_holds_and_requeues_the_exact_claim_in_one_tx() {
        let rig = rig("runner-refused-429", no_spec()).await;
        rig.warm().await;
        rig.adapter.deliver_fails(refused_429());
        let intent_key = rig.enqueue_send("hi").await;
        let claimed = rig.drain().await;
        assert_eq!(claimed.retryable, 1, "{claimed:?}");
        let (state, generation) = outbox_row(&rig.daemon, &intent_key).await;
        assert_eq!(
            state, "pending",
            "durably requeued, so a restart never closes it as unknown"
        );
        let meta = rig
            .daemon
            .read(|s| s.internal.agents.get("a1").cloned().unwrap());
        assert!(
            matches!(
                meta.hold.as_ref().map(|hold| &hold.reason),
                Some(crate::state::HoldReason::Outage { class, retry_after_until_ms: Some(_), .. })
                    if *class == v1::ErrorClass::MicroRateLimit as i32
            ),
            "{:?}",
            meta.hold
        );
        assert_eq!(meta.active_attempt, None, "the reservation is released");
        assert!(
            rig.ledger.ticket(&intent_key).is_none(),
            "the ledger entry is forgotten"
        );
        let requeued_again = rig
            .daemon
            .host(move |tx| crate::mission::requeue_claim(tx, &intent_key, generation as u64))
            .await
            .unwrap()
            .unwrap();
        assert!(!requeued_again, "the worker's later requeue is a CAS miss");
        assert_eq!(rig.adapter.turns().len(), 1, "delivered once");
    }

    #[tokio::test]
    async fn an_outage_signal_without_a_typed_refusal_never_holds() {
        let rig = rig("runner-ambiguous-signal", no_spec()).await;
        rig.warm().await;
        let bridge: Arc<dyn TurnObserver> =
            Arc::new(crate::outage::HealthBridge::new(rig.ledger.clone()));
        let signal = crate::ProviderSignal {
            http_status: Some(503),
            ..Default::default()
        };
        *rig.adapter.reject_with.lock() = Some((bridge, signal));
        rig.adapter
            .deliver_fails(PoolError::Launch("response lost".into()));

        let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

        assert!(
            matches!(&failed, Err(DispatchError::Transient(reason)) if !reason.contains("held")),
            "{failed:?}"
        );
        let meta = rig
            .daemon
            .read(|s| s.internal.agents.get("a1").cloned().unwrap());
        assert_eq!(meta.hold, None, "an observer signal is no proof of refusal");
        assert_eq!(outbox_row(&rig.daemon, "intent-1").await.0, "claimed");
    }

    #[tokio::test]
    async fn a_stop_after_the_claim_settles_without_delivering_to_the_warm_session() {
        let rig = rig("runner-stop-warm", no_spec()).await;
        rig.warm().await;
        let claimed = rig.dispatch(send("hi")).await;
        stop_agent(&rig.daemon).await;

        let result = rig.runner.dispatch(claimed).await;

        assert!(
            matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.contains("Stopped")),
            "{result:?}"
        );
        assert!(
            rig.adapter.turns().is_empty(),
            "nothing reached the runtime"
        );
    }

    #[tokio::test]
    async fn a_moved_pin_requeues_without_delivering() {
        let rig = rig("runner-pin-moved", no_spec()).await;
        rig.warm().await;
        let claimed = rig.dispatch(send("hi")).await;
        pin_governed(&rig.daemon, &rig.key).await;

        let result = rig.runner.dispatch(claimed).await;

        assert!(
            matches!(&result, Err(DispatchError::Transient(reason)) if reason.contains("FenceMoved")),
            "{result:?}"
        );
        assert_eq!(
            outbox_row(&rig.daemon, "intent-1").await.0,
            "pending",
            "the refusing reservation tx gives the gate the claim back"
        );
        assert!(rig.adapter.turns().is_empty());
    }

    #[tokio::test]
    async fn a_stop_during_a_fresh_launch_delivers_nothing() {
        let dir = TempDir::new("runner-stop-fresh-cwd");
        let rig = rig("runner-stop-fresh", FixedSpec(Ok(dir.0.clone()))).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
        let claimed = rig.dispatch(send("hi")).await;

        let (result, ()) = tokio::join!(rig.runner.dispatch(claimed), async {
            entered.notified().await;
            stop_agent(&rig.daemon).await;
            release.notify_one();
        });

        assert!(
            matches!(
                result,
                Err(DispatchError::NotExecuted(_) | DispatchError::Transient(_))
            ),
            "{result:?}"
        );
        assert!(
            rig.adapter.turns().is_empty(),
            "nothing reached the runtime"
        );
    }

    #[tokio::test]
    async fn a_refused_cold_resume_fails_the_send_once_and_a_new_turn_resumes() {
        use crate::hibernation::{DispatchGate, DispatchGateDecision};

        let dir = TempDir::new("runner-resume-refused-cwd");
        let rig = rig("runner-resume-refused", FixedSpec(Ok(dir.0.clone()))).await;
        ts::seed(&rig.daemon, ts::handle(&rig.key, HandleState::Hibernated)).await;
        rig.adapter
            .inner
            .fail_next_launch(PoolError::LaunchRefused("claude: no MCP bridge".into()));
        rig.enqueue_command("cmd-1", "hello").await;
        assert!(matches!(
            rig.hibernator.await_dispatchable("a1").await,
            DispatchGateDecision::Blocked(DispatchBlock::ResumeRefused { .. })
        ));

        let refused = rig.drain().await;
        assert_eq!((refused.failed, refused.retryable), (1, 0), "{refused:?}");
        let again = rig.drain().await;
        assert_eq!(
            (again.claimed, again.failed, again.retryable),
            (0, 0, 0),
            "nothing left to retry: {again:?}"
        );
        assert!(rig.adapter.turns().is_empty());

        pin_governed(&rig.daemon, &rig.key).await;
        rig.enqueue_command("cmd-2", "after the fix").await;
        assert_eq!(
            rig.hibernator.await_dispatchable("a1").await,
            DispatchGateDecision::Ready
        );
        let resumed = rig.drain().await;
        assert_eq!((resumed.settled, resumed.failed), (1, 0), "{resumed:?}");
        let turns = rig.adapter.turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].1.text, "after the fix");
    }

    #[tokio::test]
    async fn a_dispatch_dropped_mid_spawn_leaves_the_launch_to_the_shutdown_drain() {
        let dir = TempDir::new("runner-drop-mid-spawn-cwd");
        let rig = rig("runner-drop-mid-spawn", FixedSpec(Ok(dir.0.clone()))).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
        let claimed = rig.dispatch(send("hi")).await;

        tokio::select! {
            biased;
            () = entered.notified() => {}
            result = rig.runner.dispatch(claimed) => panic!("dispatch finished before spawn: {result:?}"),
        }
        let now = tokio::time::Instant::now();
        let ((), ()) = tokio::join!(
            rig.hibernator.drain(
                now + std::time::Duration::from_secs(30),
                now + std::time::Duration::from_secs(60)
            ),
            async { release.notify_one() },
        );

        let handles = store::write(&rig.daemon, |tx| store::list_for_agent(tx.sql, "a1"))
            .await
            .unwrap();
        assert_eq!(handles.len(), 1);
        assert_eq!(
            handles[0].state,
            HandleState::Warm,
            "the launch ran to its recorded state"
        );
        assert_eq!(rig.adapter.inner.total_live_sessions(), 1);
        assert!(
            rig.adapter.turns().is_empty(),
            "the stopped worker delivered nothing"
        );
    }

    #[tokio::test]
    async fn a_settled_turn_returns_the_agent_to_waiting_and_the_next_send_dispatches() {
        let rig = rig("runner-settle", no_spec()).await;
        rig.warm().await;
        rig.enqueue_command("cmd-1", "one").await;
        assert_eq!(rig.drain().await.settled, 1);
        assert_eq!(
            turn_state(&rig.daemon),
            (Some(v1::AgentState::Running), "turn-a1-1".into(), false)
        );

        let attempt = rig.adapter.turns()[0].1.attempt.clone();
        SettlementBridge::new(rig.ledger.clone())
            .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
            .await;
        if let Some(ticket) = rig.ledger.ticket(&attempt.intent_key) {
            ticket.wait().await;
        }

        assert_eq!(
            turn_state(&rig.daemon),
            (Some(v1::AgentState::Waiting), "turn-a1-1".into(), true)
        );
        rig.enqueue_command("cmd-2", "two").await;
        assert_eq!(rig.drain().await.settled, 1);
        assert_eq!(rig.adapter.turns().len(), 2);
    }

    #[tokio::test]
    async fn a_second_send_waits_for_the_open_attempt_and_a_superseded_settle_is_dropped() {
        let rig = rig("runner-settle-stale", no_spec()).await;
        rig.warm().await;
        rig.enqueue_command("cmd-1", "one").await;
        assert_eq!(rig.drain().await.settled, 1);
        let first = rig.adapter.turns()[0].1.attempt.clone();

        rig.enqueue_command("cmd-2", "two").await;
        for _ in 0..2 {
            let report = rig.drain().await;
            assert_eq!(
                (report.settled, report.retryable),
                (0, 1),
                "LD2: one open attempt per agent; the second Send is requeued once per drain: {report:?}"
            );
        }
        assert_eq!(rig.adapter.turns().len(), 1);

        let bridge = SettlementBridge::new(rig.ledger.clone());
        let ticket = rig.ledger.ticket(&first.intent_key).expect("first attempt");
        bridge
            .on_turn_settled("a1", &first, TurnOutcome::Completed)
            .await;
        assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Settled));
        assert_eq!(rig.drain().await.settled, 1, "the waiting Send delivers");
        assert_eq!(rig.adapter.turns().len(), 2);

        // A settle for an attempt whose turn has since moved on is dropped and leaves the new turn alone.
        let stale = TurnAttempt {
            intent_key: "superseded".into(),
            ..first
        };
        rig.ledger.expect("a1", &stale, 1);
        rig.ledger.started(&stale.intent_key).await;
        let ticket = rig.ledger.ticket(&stale.intent_key).expect("stale attempt");
        bridge
            .on_turn_settled("a1", &stale, TurnOutcome::Completed)
            .await;
        assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Dropped));
        assert_eq!(
            turn_state(&rig.daemon),
            (Some(v1::AgentState::Running), "turn-a1-2".into(), false)
        );
    }

    #[tokio::test]
    async fn a_settle_before_the_ack_commits_is_held_then_applied() {
        let rig = rig("runner-settle-early", no_spec()).await;
        rig.warm().await;
        *rig.adapter.settle_on_accept.lock() =
            Some(Arc::new(SettlementBridge::new(rig.ledger.clone())));
        rig.enqueue_command("cmd-1", "one").await;

        assert_eq!(rig.drain().await.settled, 1);
        let intent_key = rig.adapter.turns()[0].1.attempt.intent_key.clone();
        if let Some(ticket) = rig.ledger.ticket(&intent_key) {
            ticket.wait().await;
        }

        assert_eq!(
            turn_state(&rig.daemon),
            (Some(v1::AgentState::Waiting), "turn-a1-1".into(), true)
        );
    }

    #[tokio::test]
    async fn a_refused_launch_is_permanent_and_never_retried() {
        let dir = TempDir::new("runner-refused-cwd");
        let rig = rig("runner-refused", FixedSpec(Ok(dir.0.clone()))).await;
        rig.adapter
            .inner
            .fail_next_launch(PoolError::LaunchRefused("claude: binary not found".into()));

        let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

        assert!(
            matches!(failed, Err(DispatchError::Permanent(_))),
            "{failed:?}"
        );
        assert!(
            matches!(
                rig.runner.reconcile("intent-1").await,
                Ok(ReconcileOutcome::NotExecuted)
            ),
            "the claim never reserved a delivery, so it provably never ran"
        );
        assert!(rig.adapter.turns().is_empty());
    }

    #[tokio::test]
    async fn reconcile_of_an_unknown_intent_stays_uncertain() {
        let rig = rig("runner-reconcile-unknown", no_spec()).await;
        assert!(matches!(
            rig.runner.reconcile("never-seen").await,
            Ok(ReconcileOutcome::Uncertain(_))
        ));
    }

    async fn edit_identity(
        daemon: &AkortDaemon,
        edit: impl FnOnce(&mut v1::Agent, &mut v1::RouteTarget, &mut crate::state::AgentMeta)
        + Send
        + 'static,
    ) {
        store::write(daemon, move |tx| {
            let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
            let mut pin = tx.get::<v1::Pin>("a1").cloned().unwrap();
            let mut meta = tx.internal_ref().agents.get("a1").cloned().unwrap();
            edit(&mut agent, pin.route.as_mut().unwrap(), &mut meta);
            tx.put(agent);
            tx.put(pin);
            tx.internal().agents.insert("a1".into(), meta);
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn mismatch_events(daemon: &AkortDaemon) -> i64 {
        store::write(daemon, |tx| {
            Ok(tx.sql.query_row(
                "SELECT COUNT(*) FROM guardrail_events WHERE kind = 'executed_model_mismatch'",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap()
    }

    fn executed(model: &str) -> crate::mcp::advisories::UsageSample {
        crate::mcp::advisories::UsageSample {
            call: Some(crate::mcp::advisories::CallUsage {
                call_key: "call-1".into(),
                model_key: model.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_gate_fails_closed_on_missing_identity_and_unhonored_effort() {
        type Edit = fn(&mut v1::Agent, &mut v1::RouteTarget, &mut crate::state::AgentMeta);
        let cases: [(&str, Edit, &str); 4] = [
            (
                "model",
                |_, route, _| route.model_key.clear(),
                "route identity",
            ),
            (
                "role",
                |agent, _, _| agent.role_key.clear(),
                "route identity",
            ),
            (
                "mission",
                |_, _, meta| meta.mission_id.clear(),
                "route identity",
            ),
            (
                "effort",
                |_, route, _| route.effort_key = Some("high".into()),
                "reasoning effort cannot be enforced by the runtime adapter",
            ),
        ];
        for (label, edit, expected) in cases {
            let rig = rig(&format!("runner-gate-{label}"), no_spec()).await;
            rig.warm().await;
            edit_identity(&rig.daemon, edit).await;
            let intent = rig.dispatch(send("hello")).await;

            let result = rig.runner.dispatch(intent).await;

            assert!(
                matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.contains(expected)),
                "{label}: {result:?}"
            );
            assert!(rig.adapter.turns().is_empty(), "{label}: never delivered");
            assert!(rig.runner.dispatched_policy("intent-1").is_none());
        }
    }

    #[tokio::test]
    async fn a_full_account_still_delivers_on_its_existing_pin() {
        let rig = rig("runner-gate-full", no_spec()).await;
        rig.warm().await;
        store::write(&rig.daemon, |tx| {
            let mut account = tx.get::<v1::Account>("acct").cloned().unwrap();
            account.slots_used = Some(1);
            account.slots_total = Some(1);
            tx.put(account);
            Ok(())
        })
        .await
        .unwrap();
        rig.enqueue_send("hello").await;

        let report = rig.drain().await;

        assert_eq!((report.settled, report.failed), (1, 0), "{report:?}");
        assert_eq!(rig.adapter.turns().len(), 1);
    }

    #[tokio::test]
    async fn a_restart_is_gated_before_any_retire_launch_or_seed() {
        let rig = rig("runner-gate-restart", no_spec()).await;
        rig.warm().await;
        edit_identity(&rig.daemon, |_, route, _| {
            route.effort_key = Some("high".into())
        })
        .await;
        let restart = rig
            .dispatch(AgentDispatchAction::RestartAgent {
                context_policy: v1::ContextPolicy::Fresh,
            })
            .await;

        let result = rig.runner.dispatch(restart).await;

        assert!(
            matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.contains("reasoning effort")),
            "{result:?}"
        );
        assert!(rig.adapter.turns().is_empty());
        assert!(
            rig.adapter.inner.calls().is_empty(),
            "nothing retired or launched"
        );
        assert!(rig.runner.dispatched_policy("intent-1").is_none());
    }

    #[tokio::test]
    async fn a_strict_executed_model_mismatch_fails_the_agent_without_settling() {
        let rig = rig("runner-mismatch-strict", no_spec()).await;
        rig.warm().await;
        edit_identity(&rig.daemon, |agent, _, _| {
            agent.role_key = "reviewer".into()
        })
        .await;
        rig.enqueue_send("hello").await;
        assert_eq!(rig.drain().await.settled, 1);
        let attempt = rig.adapter.turns()[0].1.attempt.clone();
        assert!(rig.runner.dispatched_policy(&attempt.intent_key).is_some());
        let rows = transcript_rows(&rig.daemon);

        rig.ledger
            .record_usage("a1", &attempt, executed("some-other-model"));
        rig.ledger
            .push_output("a1", &attempt, Output::Text("untrusted output".into()))
            .await;
        let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
        SettlementBridge::new(rig.ledger.clone())
            .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
            .await;

        assert_eq!(
            ticket.wait().await,
            Some(crate::settle::Settled::MismatchBlocked)
        );
        assert_eq!(
            mismatch_events(&rig.daemon).await,
            1,
            "the guardrail commits"
        );
        assert_eq!(
            transcript_rows(&rig.daemon),
            rows,
            "F521: the unverified terminal output is never committed"
        );
        assert_eq!(
            turn_state(&rig.daemon),
            (Some(v1::AgentState::Failed), "turn-a1-1".into(), true)
        );
        assert!(rig.open_attempt_cleared());
        assert!(
            rig.runner.dispatched_policy(&attempt.intent_key).is_none(),
            "F532: the settle evicts the dispatched governance"
        );
    }

    fn transcript_rows(daemon: &AkortDaemon) -> usize {
        ts::agent_rows(daemon).len()
    }

    #[tokio::test]
    async fn a_strict_turn_without_executed_model_evidence_fails_closed() {
        let rig = rig("runner-mismatch-unreported", no_spec()).await;
        rig.warm().await;
        edit_identity(&rig.daemon, |agent, _, _| {
            agent.role_key = "reviewer".into()
        })
        .await;
        rig.enqueue_send("hello").await;
        assert_eq!(rig.drain().await.settled, 1);
        let attempt = rig.adapter.turns()[0].1.attempt.clone();
        let rows = transcript_rows(&rig.daemon);

        rig.ledger.record_usage("a1", &attempt, executed(""));
        rig.ledger
            .push_output("a1", &attempt, Output::Text("untrusted output".into()))
            .await;
        let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
        SettlementBridge::new(rig.ledger.clone())
            .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
            .await;

        assert_eq!(
            ticket.wait().await,
            Some(crate::settle::Settled::MismatchBlocked)
        );
        let executed_model: String = store::write(&rig.daemon, |tx| {
            Ok(tx.sql.query_row(
                "SELECT json_extract(detail, '$.executed_model') FROM guardrail_events
                 WHERE kind = 'executed_model_mismatch'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
        assert_eq!(
            executed_model, "",
            "missing evidence is recorded as the empty model"
        );
        assert_eq!(transcript_rows(&rig.daemon), rows);
        assert_eq!(
            turn_state(&rig.daemon),
            (Some(v1::AgentState::Failed), "turn-a1-1".into(), true)
        );
        assert!(rig.open_attempt_cleared());
    }

    #[tokio::test]
    async fn a_lenient_turn_without_executed_model_evidence_settles_unrecorded() {
        let rig = rig("runner-lenient-unreported", no_spec()).await;
        rig.warm().await;
        rig.enqueue_send("hello").await;
        assert_eq!(rig.drain().await.settled, 1);
        let attempt = rig.adapter.turns()[0].1.attempt.clone();
        let rows = transcript_rows(&rig.daemon);

        rig.ledger
            .push_output("a1", &attempt, Output::Text("output".into()))
            .await;
        let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
        SettlementBridge::new(rig.ledger.clone())
            .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
            .await;

        assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Settled));
        assert_eq!(mismatch_events(&rig.daemon).await, 0);
        assert!(transcript_rows(&rig.daemon) > rows, "the output commits");
    }

    /// Gates (`test-worker`, `claude-sonnet`) on owner approval and approves one `Once` binding for `a1`'s live pin.
    async fn approve_once(daemon: &AkortDaemon) {
        store::write(daemon, |tx| {
            let now_ms = tx.now.timestamp_millis();
            governance::put_policy(tx.sql, "test-worker", "claude-sonnet", true, None, now_ms)
                .map_err(refused)?;
            let route = tx.get::<v1::Pin>("a1").unwrap().route.clone().unwrap();
            let input = GovernanceInput {
                kind: DispatchKind::FreshLaunch,
                requester: ApprovalRequester {
                    mission_id: "m1",
                    agent_id: "a1",
                },
                role: "test-worker",
                route: &route,
                adapter_key: &route.harness_key,
                dispatch_account_key: "acct",
                endpoint_fingerprint: None,
                chain_entry: ChainEntry::Standard,
                standard_primary_model: None,
            };
            let live = governance::DispatchLiveState {
                state: tx.state(),
                now_ms,
            };
            let decision = governance::evaluate(tx.sql, &input, &live, now_ms).map_err(refused)?;
            let governance::GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            } = decision
            else {
                panic!("the gated route needs the owner: {decision:?}");
            };
            governance::decide_approval(
                tx.sql,
                "test-worker",
                &approval_id,
                &tuple,
                true,
                "owner",
                now_ms,
            )
            .map_err(refused)
        })
        .await
        .unwrap();
    }

    async fn binding_states(daemon: &AkortDaemon) -> Vec<String> {
        store::write(daemon, |tx| {
            let mut statement = tx
                .sql
                .prepare("SELECT state FROM model_approval_bindings ORDER BY approval_id")?;
            let states = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(states)
        })
        .await
        .unwrap()
    }

    fn restart_policy() -> AgentDispatchAction {
        AgentDispatchAction::RestartAgent {
            context_policy: v1::ContextPolicy::Fresh,
        }
    }

    #[tokio::test]
    async fn a_stale_restart_never_spends_a_once_approval() {
        let dir = TempDir::new("runner-restart-stale-cwd");
        let rig = rig("runner-restart-stale", FixedSpec(Ok(dir.0.clone()))).await;
        approve_once(&rig.daemon).await;
        let restart = rig.dispatch(restart_policy()).await;
        rig.daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "UPDATE outbox SET claim_generation = 2 WHERE intent_key = 'intent-1'",
                        [],
                    )
                    .unwrap();
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();

        let stale = rig.runner.dispatch(restart.clone()).await;

        assert!(stale.is_err(), "{stale:?}");
        assert_eq!(binding_states(&rig.daemon).await, ["approved"]);
        assert!(rig.adapter.inner.calls().is_empty());
        assert!(rig.adapter.turns().is_empty());

        let current = rig
            .runner
            .dispatch(AgentDispatch {
                claim_generation: 2,
                ..restart
            })
            .await;

        assert!(current.is_ok(), "{current:?}");
        assert_eq!(rig.adapter.turns().len(), 1);
        assert_eq!(
            binding_states(&rig.daemon).await,
            ["used"],
            "the seed tx spends the approval"
        );
    }

    #[tokio::test]
    async fn a_restart_whose_quota_runs_out_during_relaunch_is_refused_before_the_seed() {
        let dir = TempDir::new("runner-restart-quota-cwd");
        let rig = rig("runner-restart-quota", FixedSpec(Ok(dir.0.clone()))).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
        let restart = rig.dispatch(restart_policy()).await;

        let exhaust = async {
            entered.notified().await;
            store::write(&rig.daemon, |tx| {
                tx.put(v1::QuotaWindow {
                    r#ref: Some(tx.make_ref("quotas", "quota-acct-5h", 1)),
                    account_key: "acct".into(),
                    window_key: "five_hour".into(),
                    used_fraction: 1.0,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap();
            release.notify_one();
        };
        let (result, ()) = tokio::join!(rig.runner.dispatch(restart), exhaust);

        assert!(
            matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.starts_with(GOVERNANCE_REFUSAL_PREFIX)),
            "{result:?}"
        );
        assert_eq!(rig.adapter.inner.launch_specs().len(), 1, "relaunched");
        assert!(rig.adapter.turns().is_empty(), "never seeded");
        assert!(rig.open_attempt_cleared());
        let phase = store::write(&rig.daemon, |tx| {
            Ok(store::restart_row(tx, "intent-1")?
                .and_then(|row| row.envelopes.progress)
                .map(|progress| (progress.phase, progress.seed_attempts)))
        })
        .await
        .unwrap();
        assert_eq!(
            phase,
            Some((crate::mission::RestartPhase::Retired, 0)),
            "back to its pre-seed phase, uncounted"
        );
        assert!(rig.runner.dispatched_policy("intent-1").is_none());
    }

    #[tokio::test]
    async fn a_lenient_executed_model_mismatch_is_surfaced_and_settles() {
        let rig = rig("runner-mismatch-lenient", no_spec()).await;
        rig.warm().await;
        rig.enqueue_send("hello").await;
        assert_eq!(rig.drain().await.settled, 1);
        let attempt = rig.adapter.turns()[0].1.attempt.clone();

        rig.ledger
            .record_usage("a1", &attempt, executed("some-other-model"));
        let ticket = rig.ledger.ticket(&attempt.intent_key).expect("delivered");
        SettlementBridge::new(rig.ledger.clone())
            .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
            .await;

        assert_eq!(ticket.wait().await, Some(crate::settle::Settled::Settled));
        assert_eq!(mismatch_events(&rig.daemon).await, 1);
        assert_eq!(
            turn_state(&rig.daemon),
            (Some(v1::AgentState::Waiting), "turn-a1-1".into(), true)
        );
        assert!(rig.runner.dispatched_policy(&attempt.intent_key).is_none());
    }

    #[tokio::test]
    async fn migrated_continuation_turn_one_includes_both_role_instructions_and_replay() {
        let rig = rig("runner-migrated-turn-one", no_spec()).await;
        rig.warm().await;
        store::write(&rig.daemon, |tx| {
            let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
            agent.role_key = "coordinator".into();
            tx.put(agent);
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "mig-1", 1)),
                thread_id: "thread-a1".into(),
                turn_id: "mig-turn-1".into(),
                ordinal: 1,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "owner".into(),
                    text: "Original task from t3code".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "mig-2", 1)),
                thread_id: "thread-a1".into(),
                turn_id: "mig-turn-1".into(),
                ordinal: 2,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "agent".into(),
                    text: "Already investigated module A.".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
            store::write_migrated_thread_meta(
                tx.sql(),
                "a1",
                &store::MigratedThreadMeta {
                    source_flavor: "t3code".into(),
                    source_thread_id: "src-1".into(),
                    source_provider: Some("claude".into()),
                    source_model: Some("claude-sonnet".into()),
                    native_session_id: None,
                    imported_through_ordinal: 2,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();

        rig.enqueue_command("cmd-1", "Continue with module B").await;
        assert_eq!(rig.drain().await.settled, 1);

        let turns = rig.adapter.turns();
        assert_eq!(turns.len(), 1);
        let first_turn = &turns[0].1;
        assert!(
            first_turn
                .text
                .contains("## Message\nContinue with module B"),
            "expected turn-1 role instructions wrapper, got: {}",
            first_turn.text
        );
        let replay = first_turn
            .replay
            .as_ref()
            .expect("expected migrated continuation replay on turn 1");
        assert_eq!(replay.covered_from, 1);
        assert_eq!(replay.covered_to, 2);
        assert!(
            replay
                .summary
                .as_deref()
                .is_some_and(|s| s.contains("Migrated from t3code (thread src-1)"))
        );

        let attempt = first_turn.attempt.clone();
        SettlementBridge::new(rig.ledger.clone())
            .on_turn_settled("a1", &attempt, TurnOutcome::Completed)
            .await;
        if let Some(ticket) = rig.ledger.ticket(&attempt.intent_key) {
            ticket.wait().await;
        }

        rig.enqueue_command("cmd-2", "Now run checks").await;
        assert_eq!(rig.drain().await.settled, 1);
        let turns = rig.adapter.turns();
        assert_eq!(turns.len(), 2);
        let second_turn = &turns[1].1;
        assert_eq!(second_turn.text, "Now run checks");
        assert_eq!(second_turn.replay, None);
    }
}
