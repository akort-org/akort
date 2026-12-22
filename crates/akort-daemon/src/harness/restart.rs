//! LD3: the one restart state machine. Rotation restarts, owner Keep/Compact/Fresh restarts and same-key model
//! switches all plan from the durable `RestartProgress` on their claimed outbox row, never from runner memory.

use std::sync::Arc;

use akort_proto::v1;

use super::hibernation::{Hibernator, RetireOutcome, RetirePlan, WakeOutcome};
use super::pool::{
    HandoffReplay, PoolError, RuntimeAdapter, SessionKey, SessionLaunch, TurnAccepted, TurnAttempt,
    TurnReconcile, TurnRequest,
};
use super::runner::{
    FirstTurn, admit_in_tx, block_error, first_turn_context, gate_error, launched, probe_in_tx,
    turn_one_text,
};
use super::session_store::{
    self as store, DispatchAuthorization, DispatchBlock, Fence, HandleState, OutboxClaim,
    ResumeFence, StoreError, TurnFence,
};
use super::settle::{TurnLedger, accept_attempt_in_tx, clear_attempt_in_tx};
use crate::daemon::AkortDaemon;
use crate::handoff::SeedError;
use crate::mcp::preamble::DocHintSource;
use crate::routing::governance::DispatchKind;
use rusqlite::OptionalExtension;

use crate::mission::{
    AgentDispatch, DispatchAck, DispatchError, OUTBOX_KIND_RESTART_AGENT, ReconcileOutcome,
    RestartEnvelopes, RestartPhase, RestartProgress, SeedAck, SeedDelivery,
};
use crate::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase};
use crate::storage::Tx;

/// A seed proven not executed this many times fails the restart (OD2 settles its turn).
pub const MAX_SEED_ATTEMPTS: u32 = 3;

/// Suffix of the one re-enqueue T10 allows after a proven non-execution.
pub const RETRY_SUFFIX: &str = ":r1";

/// Retire, relaunch, seed: a plan never needs more passes than that plus one re-read.
const MAX_STEPS: usize = 4;

const CONTINUE_KEEP: &str = "Your session was restarted and the conversation so far was replayed above. Continue the work from where it stopped.";
const CONTINUE_COMPACT: &str = "Your session was restarted from the seed above instead of the full conversation. Continue the work from that seed.";
const CONTINUE_FRESH: &str = "Your session was restarted fresh, without the earlier conversation. Reload your scope with scope_manage(action=\"get\") and continue the work.";

/// T10's retry index, read from the envelope the retry was enqueued with; the intent key never decides it.
pub fn retry_index(envelopes: &RestartEnvelopes) -> u32 {
    envelopes.retry
}

pub fn retry_key(intent_key: &str) -> String {
    format!("{intent_key}{RETRY_SUFFIX}")
}

/// True while the restart's seed may have reached a provider, so its claim must stay claimed and be reconciled.
pub fn seed_in_flight(envelopes: &RestartEnvelopes) -> bool {
    matches!(
        envelopes.progress.as_ref().map(|progress| &progress.phase),
        Some(RestartPhase::Seeding(_))
    )
}

/// Clears `agent_id`'s active attempt when it is still `intent_key`'s: the attempt was proven never to run.
pub fn release_attempt_in_tx(tx: &mut Tx, agent_id: &str, intent_key: &str) {
    clear_attempt_in_tx(tx, agent_id, |active| active.intent_key == intent_key);
}

/// What the plan tx found for one claimed restart.
#[derive(Debug)]
enum Step {
    Retire {
        key: SessionKey,
        source: Fence,
        origin: TurnFence,
    },
    /// Retired (or never had a session): launch the target; `cold` rows wake, absent rows launch fresh.
    Relaunch {
        key: SessionKey,
        cold: bool,
        turn: TurnFence,
    },
    Seed {
        key: SessionKey,
        session_gen: i64,
        progress: RestartProgress,
        envelopes: Box<RestartEnvelopes>,
    },
    Seeded(SeedAck),
    /// A durable terminal decision: the restart is failed and settled, never dispatched again.
    Failed(String),
    SeedInFlight,
    NotExecuted(String),
    Blocked(DispatchBlock),
    /// The model-governance probe refused the live pin; nothing was retired, launched or consumed.
    Refused(DispatchError),
}

/// The live pin's session key for `agent_id`; `None` without a routed pin.
fn pin_key(tx: &Tx, agent_id: &str) -> Option<SessionKey> {
    let pin = tx.get::<v1::Pin>(agent_id)?;
    let harness_key = pin.route.as_ref()?.harness_key.clone();
    Some(SessionKey {
        agent_id: agent_id.to_owned(),
        provider_key: harness_key.clone(),
        harness_key,
        account_key: pin.account_key.clone(),
    })
}

fn claimed_row(tx: &Tx, claim: &OutboxClaim) -> Result<Option<RestartEnvelopes>, StoreError> {
    Ok(store::restart_row(tx, &claim.intent_key)?
        .filter(|row| row.state == "claimed" && row.claim_generation == claim.claim_generation)
        .map(|row| row.envelopes))
}

/// The plan tx: claim, Stop/Pause/lease fence, origin fence, then the live session against the source and progress.
fn plan(tx: &mut Tx, agent_id: &str, claim: &OutboxClaim) -> Result<Step, StoreError> {
    let Some(envelopes) = claimed_row(tx, claim)? else {
        return Ok(Step::Blocked(DispatchBlock::FenceMoved));
    };
    let progress = envelopes.progress.clone().unwrap_or_default();
    match &progress.phase {
        RestartPhase::Seeded(ack) => return Ok(Step::Seeded(ack.clone())),
        RestartPhase::Seeding(_) => return Ok(Step::SeedInFlight),
        RestartPhase::Failed(reason) => return Ok(Step::Failed(reason.clone())),
        RestartPhase::Planned | RestartPhase::Retiring | RestartPhase::Retired => {}
    }
    match store::resume_fence(tx, agent_id) {
        Some(ResumeFence::Stopped) => return Ok(Step::NotExecuted("agent stopped".into())),
        Some(fence) => return Ok(Step::Blocked(fence.into())),
        None => {}
    }
    let turn = store::turn_fence(tx, agent_id);
    if envelopes.origin.is_some_and(|origin| origin != turn) {
        return Ok(Step::NotExecuted("restart origin fence moved".into()));
    }
    if let Err(refusal) = probe_in_tx(tx, agent_id, DispatchKind::FreshLaunch)? {
        return Ok(Step::Refused(refusal));
    }
    let live = match store::live_session(tx, agent_id) {
        Ok(live) => live,
        Err(block) => return Ok(Step::Blocked(block)),
    };
    // A rotation restart names its source; an owner restart retires whatever session the live pin has.
    let rotation = envelopes.rotation.as_ref();
    let retired = progress.phase == RestartPhase::Retired;
    let step = match (retired, live) {
        (_, Some(handle)) if handle.state == HandleState::RecoveryHold => {
            Step::Blocked(DispatchBlock::RecoveryHold)
        }
        (false, Some(handle))
            if matches!(handle.state, HandleState::Warm | HandleState::Hibernated) =>
        {
            match rotation {
                Some(rotation)
                    if !crate::mission::rotation::is_rotation_source(
                        tx,
                        rotation,
                        &handle.key,
                        handle.session_gen,
                    ) =>
                {
                    Step::NotExecuted(format!(
                        "live session {:?} gen {} is not the rotation source",
                        handle.key, handle.session_gen
                    ))
                }
                _ => Step::Retire {
                    source: handle.fence(),
                    key: handle.key,
                    origin: turn,
                },
            }
        }
        (false, None) if rotation.is_some() => {
            Step::NotExecuted("the rotation source session is gone".into())
        }
        (false, None) => {
            let Some(key) = pin_key(tx, agent_id) else {
                return Ok(Step::NotExecuted("agent has no route pin".into()));
            };
            // Nothing to retire: the first session launched from here is already a fresh descendant.
            let retired = RestartProgress {
                phase: RestartPhase::Retired,
                ..progress
            };
            store::stamp_progress(tx, claim, &retired)?;
            Step::Relaunch {
                key,
                cold: false,
                turn,
            }
        }
        (true, None) => match pin_key(tx, agent_id) {
            Some(key) => Step::Relaunch {
                key,
                cold: false,
                turn,
            },
            None => Step::NotExecuted("agent has no route pin".into()),
        },
        (true, Some(handle)) if handle.state == HandleState::Hibernated => Step::Relaunch {
            key: handle.key,
            cold: true,
            turn,
        },
        (true, Some(handle)) if handle.state == HandleState::Warm => match rotation {
            Some(rotation)
                if u64::try_from(handle.session_gen).ok() != Some(rotation.target_session_gen) =>
            {
                Step::NotExecuted(format!(
                    "live session gen {} is not the rotation target {}",
                    handle.session_gen, rotation.target_session_gen
                ))
            }
            _ => Step::Seed {
                key: handle.key,
                session_gen: handle.session_gen,
                progress,
                envelopes: Box::new(envelopes),
            },
        },
        (_, Some(_)) => Step::Blocked(DispatchBlock::FenceMoved),
    };
    Ok(step)
}

/// What the seed's read tx prepared.
struct SeedInput {
    launch: SessionLaunch,
    replay: Option<HandoffReplay>,
    delivered_through: i64,
    first: Option<FirstTurn>,
    /// Another intent's attempt still open on the agent; its settle must commit before the seed is reserved.
    open_attempt: Option<String>,
}

enum SeedPrep {
    Ready(Box<SeedInput>),
    NotWarm,
    /// The rotation seed artifact is gone: nothing was delivered, so the restart provably cannot run.
    SeedMissing(String),
    /// The handoff seed the restart persisted is missing or does not match; the session is now in `recovery_hold`.
    SeedHeld(String),
}

/// Whether the restart seeds from the handoff seed its payload persisted (not a rotation seed).
fn handoff_compact(policy: v1::ContextPolicy, envelopes: &RestartEnvelopes) -> bool {
    policy == v1::ContextPolicy::Compact && envelopes.rotation.is_none()
}

/// The seed replay each policy delivers ahead of the turn-1 header; `handoff` is the pre-validated handoff Compact seed.
fn seed_replay(
    tx: &mut Tx,
    key: &SessionKey,
    policy: v1::ContextPolicy,
    envelopes: &RestartEnvelopes,
    covered_to: i64,
    intent_key: &str,
    handoff: Option<(String, String)>,
) -> Result<Result<Option<HandoffReplay>, String>, StoreError> {
    let internal_wm = tx
        .internal_ref()
        .agents
        .get(&key.agent_id)
        .and_then(|meta| meta.fresh_context_watermark);
    let floor = i64::try_from(store::effective_replay_floor(
        tx.sql,
        &key.agent_id,
        internal_wm,
    ))
    .unwrap_or(i64::MAX);
    let covered_from = floor.saturating_add(1).max(1);
    let replay = match policy {
        v1::ContextPolicy::Fresh => None,
        v1::ContextPolicy::Keep => Some(HandoffReplay {
            packet_id: format!("restart-keep:{intent_key}"),
            covered_from,
            covered_to,
            summary: None,
            messages: match covered_to >= covered_from {
                true => store::transcript_replay(tx, key, covered_from, covered_to)?,
                false => Vec::new(),
            },
        }),
        v1::ContextPolicy::Compact => {
            if covered_to < covered_from {
                return Ok(Ok(None));
            }
            let (packet_id, seed) = match (&envelopes.rotation, handoff) {
                (None, Some(packet)) => packet,
                (None, None) => return Ok(Ok(None)),
                (Some(rotation), _) => {
                    let chunk = tx
                        .get::<v1::Chunk>(&format!("{}/0", rotation.seed_ref))
                        .map(|chunk| String::from_utf8_lossy(&chunk.data).into_owned());
                    let Some(seed) = chunk else {
                        return Ok(Err(format!(
                            "rotation seed {} is missing",
                            rotation.seed_ref
                        )));
                    };
                    (rotation.seed_ref.clone(), seed)
                }
            };
            Some(HandoffReplay {
                packet_id,
                covered_from,
                covered_to,
                summary: Some(seed),
                messages: Vec::new(),
            })
        }
    };
    Ok(Ok(replay.filter(|replay| {
        replay.summary.is_some() || replay.covered_to >= replay.covered_from
    })))
}

/// Drives one claimed RestartAgent through retire, relaunch and seed; borrowed from the `PoolRunner`.
pub(super) struct Restarter<'a> {
    pub daemon: &'a Arc<AkortDaemon>,
    pub launcher: &'a Arc<Hibernator>,
    pub ledger: &'a Arc<TurnLedger>,
    pub docs: &'a Arc<dyn DocHintSource>,
    pub adapter: &'a (dyn Fn(&SessionKey) -> Option<Arc<dyn RuntimeAdapter>> + Sync),
}

impl Restarter<'_> {
    pub async fn dispatch(
        &self,
        intent: &AgentDispatch,
        policy: v1::ContextPolicy,
    ) -> Result<DispatchAck, DispatchError> {
        let Some(auth) = &intent.authorization else {
            return Err(DispatchError::NotExecuted(
                "dispatch carries no claim authorization".into(),
            ));
        };
        let claim = OutboxClaim {
            intent_key: intent.intent_key.clone(),
            claim_generation: intent.claim_generation,
        };
        for _ in 0..MAX_STEPS {
            let (agent, planned) = (intent.agent_id.clone(), claim.clone());
            let step = store::write(self.daemon, move |tx| plan(tx, &agent, &planned))
                .await
                .map_err(|error| {
                    DispatchError::Transient(format!("restart plan failed: {error}"))
                })?;
            match step {
                Step::Retire {
                    key,
                    source,
                    origin,
                } => self.retire(&key, &claim, source, origin).await?,
                Step::Relaunch { key, cold, turn } => {
                    self.relaunch(&key, &claim, cold, turn).await?
                }
                Step::Seed {
                    key,
                    session_gen,
                    progress,
                    envelopes,
                } => {
                    return self
                        .seed(
                            intent,
                            auth,
                            &claim,
                            policy,
                            &key,
                            session_gen,
                            progress,
                            &envelopes,
                        )
                        .await;
                }
                Step::Seeded(ack) => return Ok(DispatchAck::new(ack.runtime_ack_id)),
                Step::Failed(reason) => return Err(DispatchError::Permanent(reason)),
                Step::SeedInFlight => {
                    return Err(DispatchError::Transient(
                        "restart seed outcome unknown; reconcile decides".into(),
                    ));
                }
                Step::NotExecuted(reason) => return Err(DispatchError::NotExecuted(reason)),
                Step::Blocked(block) => return Err(block_error(block)),
                Step::Refused(refusal) => return Err(refusal),
            }
        }
        Err(DispatchError::Transient(
            "restart did not converge; replanned next drain".into(),
        ))
    }

    async fn retire(
        &self,
        key: &SessionKey,
        claim: &OutboxClaim,
        source: Fence,
        origin: TurnFence,
    ) -> Result<(), DispatchError> {
        let plan = RetirePlan {
            claim: claim.clone(),
            origin,
            source,
        };
        match self.launcher.retire(key, plan).await {
            Ok(RetireOutcome::Retired(_)) => Ok(()),
            Ok(RetireOutcome::Fenced(block)) => Err(block_error(block)),
            Ok(RetireOutcome::RecoveryHold) => Err(DispatchError::Transient(
                "restart source held for recovery: its exit is unproven".into(),
            )),
            Err(error) => Err(DispatchError::Transient(format!(
                "restart retire failed: {error}"
            ))),
        }
    }

    async fn relaunch(
        &self,
        key: &SessionKey,
        claim: &OutboxClaim,
        cold: bool,
        turn: TurnFence,
    ) -> Result<(), DispatchError> {
        let outcome = match cold {
            true => self.launcher.relaunch_retired(key, claim, turn).await,
            false => {
                self.launcher
                    .launch_fresh_supervised(key.clone(), turn)
                    .await
            }
        };
        if matches!(outcome, Ok(WakeOutcome::AlreadyWarm)) {
            return Ok(());
        }
        launched(outcome).map(drop)
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed(
        &self,
        intent: &AgentDispatch,
        auth: &DispatchAuthorization,
        claim: &OutboxClaim,
        policy: v1::ContextPolicy,
        key: &SessionKey,
        session_gen: i64,
        progress: RestartProgress,
        envelopes: &RestartEnvelopes,
    ) -> Result<DispatchAck, DispatchError> {
        let Some(adapter) = (self.adapter)(key) else {
            return Err(DispatchError::NotExecuted(format!(
                "no runtime adapter for harness {}",
                key.harness_key
            )));
        };
        let attempt = TurnAttempt {
            intent_key: intent.intent_key.clone(),
            turn_id: intent.turn_id.clone(),
            turn_generation: intent.turn_generation,
        };
        let input = {
            let (key, attempt, envelopes) = (key.clone(), attempt.clone(), envelopes.clone());
            store::write(self.daemon, move |tx| {
                let Some(handle) = store::load(tx.sql, &key)?
                    .filter(|h| h.state == HandleState::Warm && h.session_gen == session_gen)
                else {
                    return Ok(SeedPrep::NotWarm);
                };
                let launch = store::launch_of(&handle, store::session_process(tx, &key).as_ref());
                let thread_id = tx
                    .get::<v1::Agent>(&key.agent_id)
                    .map(|agent| agent.thread_id.clone())
                    .unwrap_or_default();
                let input_from = tx
                    .transcripts()
                    .turn_ordinals(&thread_id, &attempt.turn_id)?
                    .map(|(first, _)| i64::try_from(first).unwrap_or(i64::MAX));
                // Validated before any replay lookup, so a missing seed or chunk holds instead of surfacing as transient.
                let handoff = match handoff_compact(policy, &envelopes) {
                    false => None,
                    true => {
                        let resolved = match input_from {
                            Some(from) => crate::handoff::restart_compact_seed(
                                tx,
                                &key,
                                envelopes.seed.as_ref(),
                                from - 1,
                            ),
                            None => Err(SeedError::Unproven(
                                "restart turn has no transcript marker".into(),
                            )),
                        };
                        match resolved {
                            Ok(packet) => packet,
                            Err(SeedError::Storage(error)) => return Err(error.into()),
                            Err(SeedError::Unproven(reason)) => {
                                store::hold_for_recovery(tx, &key, handle.fence())?;
                                tracing::error!(agent_id = %key.agent_id, %reason, "compact restart seed unproven; session held");
                                return Ok(SeedPrep::SeedHeld(reason));
                            }
                        }
                    }
                };
                let delivered_through =
                    store::prepare_delivery(tx, &key, &attempt)?.delivered_through;
                let covered_to = input_from.map_or(delivered_through, |from| from - 1);
                let replay = match seed_replay(
                    tx,
                    &key,
                    policy,
                    &envelopes,
                    covered_to,
                    &attempt.intent_key,
                    handoff,
                )? {
                    Ok(replay) => replay,
                    Err(reason) => return Ok(SeedPrep::SeedMissing(reason)),
                };
                let open_attempt = tx
                    .internal_ref()
                    .agents
                    .get(&key.agent_id)
                    .and_then(|meta| meta.active_attempt.as_ref())
                    .map(|active| active.intent_key.clone())
                    .filter(|open| *open != attempt.intent_key);
                Ok(SeedPrep::Ready(Box::new(SeedInput {
                    launch,
                    replay,
                    delivered_through,
                    first: first_turn_context(tx, &key),
                    open_attempt,
                })))
            })
            .await
            .map_err(|error| {
                DispatchError::Transient(format!("seed preparation failed: {error}"))
            })?
        };
        let input = match input {
            SeedPrep::Ready(input) => *input,
            SeedPrep::SeedMissing(reason) => return Err(DispatchError::NotExecuted(reason)),
            SeedPrep::SeedHeld(reason) => {
                return Err(DispatchError::Transient(format!(
                    "restart held for recovery: {reason}"
                )));
            }
            SeedPrep::NotWarm => {
                return Err(DispatchError::Transient(
                    "restart target is no longer warm".into(),
                ));
            }
        };
        if let Some(open) = &input.open_attempt
            && let Some(ticket) = self.ledger.ticket(open)
        {
            ticket.wait().await;
        }
        let continue_text = match policy {
            v1::ContextPolicy::Keep => CONTINUE_KEEP,
            v1::ContextPolicy::Compact => CONTINUE_COMPACT,
            v1::ContextPolicy::Fresh => CONTINUE_FRESH,
        };
        let text = match input.first {
            Some(first) => {
                turn_one_text(self.docs, first, &key.harness_key, continue_text.to_owned()).await?
            }
            None => continue_text.to_owned(),
        };
        let reserved = ActiveAttempt {
            intent_key: attempt.intent_key.clone(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: attempt.turn_generation,
            kind: AttemptKind::Seed,
            key: AttemptKey {
                harness_key: key.harness_key.clone(),
                provider_key: key.provider_key.clone(),
                account_key: key.account_key.clone(),
            },
            session_gen,
            session_bind_token: input.launch.session_bind_token.clone(),
            pin_generation: auth.pin_gen,
            phase: AttemptPhase::Reserved,
        };
        let seeding = RestartProgress {
            phase: RestartPhase::Seeding(SeedDelivery {
                attempt: reserved.clone(),
                delivered_through: input.delivered_through,
            }),
            seed_attempts: progress.seed_attempts,
        };
        self.launcher
            .reserve_delivery(
                auth,
                key,
                session_gen,
                &input.launch,
                claim,
                reserved.clone(),
                Some(seeding),
            )
            .await
            .map_err(block_error)?;
        let admitted = {
            let (intent, auth, key, launch, claim) = (
                intent.clone(),
                auth.clone(),
                key.clone(),
                input.launch.clone(),
                claim.clone(),
            );
            store::write(self.daemon, move |tx| {
                if claimed_row(tx, &claim)?.is_none() {
                    return Err(StoreError::Blocked(DispatchBlock::FenceMoved));
                }
                admit_in_tx(
                    tx,
                    &intent,
                    &auth,
                    &key,
                    session_gen,
                    &launch,
                    DispatchKind::FreshLaunch,
                )
            })
            .await
        };
        let governance = match admitted {
            Ok(governance) => governance,
            Err(error) => {
                self.seed_refused(&intent.agent_id, claim, progress).await;
                return Err(gate_error(error));
            }
        };
        self.ledger
            .record_dispatched_governance(&attempt.intent_key, governance);
        let turn = TurnRequest {
            attempt: attempt.clone(),
            thread_id: intent.thread_id.clone(),
            text,
            replay: input.replay,
        };
        self.ledger.expect(&intent.agent_id, &attempt, auth.pin_gen);
        let delivery = SeedDelivery {
            attempt: reserved,
            delivered_through: input.delivered_through,
        };
        let delivered = adapter.deliver_turn(&input.launch, &turn).await;
        // A typed refusal keeps the disposition of the error it wraps: permanent here, retryable through reconcile.
        let outcome = match delivered.as_ref().map_err(PoolError::unrefused) {
            Ok(accepted) => TurnReconcile::Accepted(accepted.clone()),
            Err(PoolError::TurnRejected(reason)) => {
                self.ledger.forget(&attempt.intent_key);
                let rejected = format!("restart seed rejected: {reason}");
                let failed = self
                    .seed_failed(
                        &intent.agent_id,
                        claim,
                        progress.seed_attempts,
                        Some(rejected),
                    )
                    .await?;
                return Err(DispatchError::Permanent(failed.unwrap_or_default()));
            }
            Err(_) => {
                adapter
                    .reconcile_turn(&input.launch, &attempt.intent_key)
                    .await
            }
        };
        self.resolve(
            &intent.agent_id,
            &*adapter,
            &input.launch,
            claim,
            delivery,
            progress.seed_attempts,
            outcome,
        )
        .await
        .and_then(|resolved| match resolved {
            ReconcileOutcome::Confirmed(ack) => Ok(ack),
            ReconcileOutcome::NotExecuted => Err(DispatchError::Transient(
                "restart seed not executed; retried".into(),
            )),
            ReconcileOutcome::Uncertain(reason) => Err(DispatchError::Transient(reason)),
        })
    }

    /// Settles a seed delivery's provider answer: acceptance stamps `Seeded`; proven non-execution counts toward the cap.
    #[allow(clippy::too_many_arguments)]
    async fn resolve(
        &self,
        agent_id: &str,
        adapter: &dyn RuntimeAdapter,
        launch: &SessionLaunch,
        claim: &OutboxClaim,
        delivery: SeedDelivery,
        seed_attempts: u32,
        outcome: TurnReconcile,
    ) -> Result<ReconcileOutcome, DispatchError> {
        match outcome {
            TurnReconcile::Accepted(accepted) => {
                let ack = self
                    .commit_seeded(
                        agent_id,
                        adapter,
                        launch,
                        claim,
                        &delivery,
                        seed_attempts,
                        accepted,
                    )
                    .await?;
                Ok(ReconcileOutcome::Confirmed(ack))
            }
            TurnReconcile::NotExecuted => {
                self.ledger.forget(&claim.intent_key);
                match self
                    .seed_failed(agent_id, claim, seed_attempts, None)
                    .await?
                {
                    Some(reason) => Err(DispatchError::Permanent(reason)),
                    None => Ok(ReconcileOutcome::NotExecuted),
                }
            }
            TurnReconcile::Unknown(reason) => Ok(ReconcileOutcome::Uncertain(reason)),
        }
    }

    /// W0 #1: `commit_turn_accepted` and the `Seeded` stamp in one tx, fenced by the claim generation.
    #[allow(clippy::too_many_arguments)]
    async fn commit_seeded(
        &self,
        agent_id: &str,
        adapter: &dyn RuntimeAdapter,
        launch: &SessionLaunch,
        claim: &OutboxClaim,
        delivery: &SeedDelivery,
        seed_attempts: u32,
        accepted: TurnAccepted,
    ) -> Result<DispatchAck, DispatchError> {
        let attempt = TurnAttempt {
            intent_key: delivery.attempt.intent_key.clone(),
            turn_id: delivery.attempt.turn_id.clone(),
            turn_generation: delivery.attempt.turn_generation,
        };
        let provider_turn_id = adapter.turn_identity(launch, &attempt).await;
        let seeded = RestartProgress {
            phase: RestartPhase::Seeded(SeedAck {
                runtime_ack_id: accepted.runtime_ack_id.clone(),
                provider_turn_id: provider_turn_id.clone(),
                claim_generation: claim.claim_generation,
            }),
            seed_attempts,
        };
        let key = delivery_key(agent_id, delivery);
        let active = ActiveAttempt {
            phase: AttemptPhase::Accepted { provider_turn_id },
            ..delivery.attempt.clone()
        };
        let (claim, session_gen, delivered_through, accepted_attempt) = (
            claim.clone(),
            delivery.attempt.session_gen,
            delivery.delivered_through,
            active.clone(),
        );
        store::write(self.daemon, move |tx| {
            store::commit_turn_accepted(tx, &key, session_gen, delivered_through)?;
            store::clear_pending_fresh_for_attempt(
                tx,
                &key.agent_id,
                &accepted_attempt.intent_key,
                accepted_attempt.turn_generation,
                delivered_through,
            );
            store::stamp_progress(tx, &claim, &seeded)?;
            accept_attempt_in_tx(tx, &key.agent_id, &accepted_attempt);
            Ok(())
        })
        .await
        .map_err(|error| {
            DispatchError::Transient(format!("accepted seed not recorded: {error}"))
        })?;
        Ok(DispatchAck {
            runtime_ack_id: accepted.runtime_ack_id,
            active: Some(active),
        })
    }

    /// A seed that never ran: back to `Retired` with one more counted attempt, or, when `rejected` or the cap is
    /// reached, the durable `Failed` decision; the reservation is released either way. Returns the failure reason.
    async fn seed_failed(
        &self,
        agent_id: &str,
        claim: &OutboxClaim,
        seed_attempts: u32,
        rejected: Option<String>,
    ) -> Result<Option<String>, DispatchError> {
        let attempts = seed_attempts + 1;
        let failed = rejected.or_else(|| {
            (attempts >= MAX_SEED_ATTEMPTS)
                .then(|| format!("restart seed not executed {attempts} times"))
        });
        let progress = RestartProgress {
            phase: match &failed {
                Some(reason) => RestartPhase::Failed(reason.clone()),
                None => RestartPhase::Retired,
            },
            seed_attempts: attempts,
        };
        let (claim, agent_id) = (claim.clone(), agent_id.to_owned());
        store::write(self.daemon, move |tx| {
            store::stamp_progress(tx, &claim, &progress)?;
            release_attempt_in_tx(tx, &agent_id, &claim.intent_key);
            Ok(())
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("seed failure not recorded: {error}")))?;
        Ok(failed)
    }

    /// A seed refused by the final gate never reached `deliver_turn`: its reservation is released and, while the claim
    /// is still held, the progress returns to its pre-seed phase uncounted so a retry relaunches nothing.
    async fn seed_refused(&self, agent_id: &str, claim: &OutboxClaim, progress: RestartProgress) {
        let (claim, agent_id) = (claim.clone(), agent_id.to_owned());
        let reverted = store::write(self.daemon, move |tx| {
            if claimed_row(tx, &claim)?.is_some() {
                store::stamp_progress(tx, &claim, &progress)?;
            }
            release_attempt_in_tx(tx, &agent_id, &claim.intent_key);
            Ok(())
        })
        .await;
        if let Err(error) = reverted {
            tracing::warn!(%error, "refused seed not reverted; reconcile proves it never ran");
        }
    }

    /// Answers from the durable progress, never memory; `None` when `intent_key` is not a claimed restart.
    pub async fn reconcile(
        &self,
        intent_key: &str,
    ) -> Option<Result<ReconcileOutcome, DispatchError>> {
        let wanted = intent_key.to_owned();
        let read = store::write(self.daemon, move |tx| {
            let target: Option<String> = tx
                .sql
                .query_row(
                    "SELECT target_id FROM outbox WHERE intent_key = ?1 AND kind = ?2",
                    [wanted.as_str(), OUTBOX_KIND_RESTART_AGENT],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| StoreError::Sql(error.to_string()))?;
            let Some(agent_id) = target else {
                return Ok(None);
            };
            let Some(row) = store::restart_row(tx, &wanted)?.filter(|row| row.state == "claimed")
            else {
                return Ok(None);
            };
            let claim = OutboxClaim {
                intent_key: wanted,
                claim_generation: row.claim_generation,
            };
            let progress = row.envelopes.progress.unwrap_or_default();
            let launch = match &progress.phase {
                RestartPhase::Seeding(delivery) => {
                    let key = delivery_key(&agent_id, delivery);
                    store::load(tx.sql, &key)?
                        .filter(|handle| {
                            handle.state == HandleState::Warm
                                && handle.session_gen == delivery.attempt.session_gen
                                && handle.session_bind_token.as_deref()
                                    == Some(delivery.attempt.session_bind_token.as_str())
                        })
                        .map(|handle| {
                            let process = store::session_process(tx, &key);
                            (key, store::launch_of(&handle, process.as_ref()))
                        })
                }
                _ => None,
            };
            Ok(Some((agent_id, claim, progress, launch)))
        })
        .await;
        let (agent_id, claim, progress, launch) = match read {
            Ok(Some(read)) => read,
            Ok(None) => return None,
            Err(error) => {
                return Some(Err(DispatchError::Transient(format!(
                    "restart progress unreadable: {error}"
                ))));
            }
        };
        let outcome = match progress.phase {
            RestartPhase::Seeded(ack) => Ok(ReconcileOutcome::Confirmed(DispatchAck::new(
                ack.runtime_ack_id,
            ))),
            RestartPhase::Seeding(delivery) => match launch {
                None => Ok(ReconcileOutcome::Uncertain(
                    "restart seed session is no longer live; boot recovery decides".into(),
                )),
                Some((key, launch)) => match (self.adapter)(&key) {
                    None => Ok(ReconcileOutcome::Uncertain(format!(
                        "no runtime adapter for harness {}",
                        key.harness_key
                    ))),
                    Some(adapter) => {
                        let answer = adapter.reconcile_turn(&launch, intent_key).await;
                        self.resolve(
                            &agent_id,
                            &*adapter,
                            &launch,
                            &claim,
                            delivery,
                            progress.seed_attempts,
                            answer,
                        )
                        .await
                        .map_err(|error| match error {
                            DispatchError::Permanent(reason) => DispatchError::NotExecuted(reason),
                            other => other,
                        })
                    }
                },
            },
            RestartPhase::Failed(reason) => Err(DispatchError::NotExecuted(reason)),
            RestartPhase::Planned | RestartPhase::Retiring | RestartPhase::Retired => {
                Ok(ReconcileOutcome::NotExecuted)
            }
        };
        Some(outcome)
    }
}

fn delivery_key(agent_id: &str, delivery: &SeedDelivery) -> SessionKey {
    SessionKey {
        agent_id: agent_id.to_owned(),
        harness_key: delivery.attempt.key.harness_key.clone(),
        provider_key: delivery.attempt.key.provider_key.clone(),
        account_key: delivery.attempt.key.account_key.clone(),
    }
}
