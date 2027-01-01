use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::watch;
use tonic::Status;

use akort_daemon_mission::dispatch_gate::{DispatchGate, DispatchPoll, OpenGate};
use akort_daemon_mission::harness::session_store::DispatchBlock;
use akort_daemon_mission::mission::{
    AgentOutboxReport, AgentRunner, ClaimSettlement, ClaimedAgentIntent, DispatchError, Dispatched,
    HeldRecovery, IntentClaim, OutboxRetry, OutboxWorkerGuard, ReconcileOutcome, RestartEnd,
    claim_intent, fail_dispatched, fail_restart, fence_uncertain, load_claimed_agent_outbox,
    owner_recovery_targets, pending_agent_outbox, refuse_intent, requeue_claim, restart_transient,
    revalidate_for_dispatch, safe_restart_owner, settle_dispatched, wait_worker_stop,
    worker_stopped,
};

use akort_daemon_mission::scheduler::continue_forced_drains;

use crate::daemon::AkortDaemon;
use crate::error::issue_status;
use crate::state::ActiveAttempt;
use crate::storage::Tx;

impl AkortDaemon {
    /// Claimed agent outbox intents durably fenced as uncertain during recovery reconciliation.
    pub fn uncertain_outbox_intents(&self) -> BTreeMap<String, String> {
        self.read(|s| s.internal.uncertain_outbox_intents.clone())
    }

    /// Runs one exclusive reconciliation + drain pass; fails with `FailedPrecondition` if another worker or drain holds ownership.
    pub async fn drain_agent_outbox(
        &self,
        runner: &dyn AgentRunner,
    ) -> Result<AgentOutboxReport, Status> {
        self.drain_agent_outbox_gated(runner, Arc::new(OpenGate))
            .await
    }

    /// `drain_agent_outbox` that dispatches only agents `gate` reports `Ready`; blocked intents stay pending.
    pub async fn drain_agent_outbox_gated(
        &self,
        runner: &dyn AgentRunner,
        gate: Arc<dyn DispatchGate>,
    ) -> Result<AgentOutboxReport, Status> {
        self.active_outbox_workers
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                Status::failed_precondition(
                    "agent outbox drain is already owned by an active worker",
                )
            })?;
        let _guard = OutboxWorkerGuard {
            active: self.active_outbox_workers.clone(),
        };
        self.drain_agent_outbox_owned(runner, &gate).await
    }

    async fn drain_agent_outbox_owned(
        &self,
        runner: &dyn AgentRunner,
        gate: &Arc<dyn DispatchGate>,
    ) -> Result<AgentOutboxReport, Status> {
        let mut report = AgentOutboxReport::default();

        // Step 1: reconcile any previously claimed intents by stable intent_key before re-dispatching.
        let existing_claimed = self
            .host(load_claimed_agent_outbox)
            .await?
            .map_err(issue_status)?;
        for item in existing_claimed {
            let settlement = item.settlement();
            let intent_key = settlement.intent_key.clone();
            let claim_generation = settlement.claim_generation;
            if settlement.cancel {
                self.settle(move |tx| requeue_claim(tx, &intent_key, claim_generation))
                    .await?;
                continue;
            }
            if settlement.safe_restart {
                let unbegun = intent_key.clone();
                // Nothing is delivered before the begin tx records ownership, so an unbegun SafeRestart never ran.
                let requeued = self
                    .settle(move |tx| match safe_restart_owner(tx, &unbegun)? {
                        None => requeue_claim(tx, &unbegun, claim_generation),
                        Some(_) => Ok(false),
                    })
                    .await?;
                if requeued {
                    continue;
                }
            }
            match runner.reconcile(&intent_key).await {
                Ok(ReconcileOutcome::Confirmed(ack)) if !ack.runtime_ack_id.trim().is_empty() => {
                    self.acknowledged(runner, settlement, ack.active, &mut report)
                        .await?;
                }
                Ok(ReconcileOutcome::NotExecuted) if settlement.restart_turn.is_some() => {
                    let reason = "restart proven not executed".to_owned();
                    self.end_restart(settlement, reason, true, &mut report)
                        .await?;
                }
                Ok(ReconcileOutcome::NotExecuted) => {
                    self.settle(move |tx| requeue_claim(tx, &intent_key, claim_generation))
                        .await?;
                }
                Ok(ReconcileOutcome::Confirmed(_)) => {
                    let reason = "reconciliation returned empty runtime acknowledgment".to_owned();
                    if self
                        .settle(move |tx| fence_uncertain(tx, intent_key, claim_generation, reason))
                        .await?
                    {
                        report.uncertain += 1;
                    }
                }
                Ok(ReconcileOutcome::Uncertain(reason))
                | Err(
                    DispatchError::Permanent(reason)
                    | DispatchError::Rejected { detail: reason, .. },
                ) => {
                    if self
                        .settle(move |tx| fence_uncertain(tx, intent_key, claim_generation, reason))
                        .await?
                    {
                        report.uncertain += 1;
                    }
                }
                Err(DispatchError::NotExecuted(reason)) => {
                    self.end_restart(settlement, reason, false, &mut report)
                        .await?;
                }
                Err(DispatchError::Transient(_)) => {
                    report.retryable += 1;
                }
            }
        }

        // Step 1b: an Owner's resume of a held session runs the recovery transition once, ahead of the claims it unblocks.
        for agent_id in self.settle(owner_recovery_targets).await? {
            if let HeldRecovery::StillHeld { reason } = runner.recover_held(&agent_id).await {
                tracing::warn!(%agent_id, %reason, "owner resume left the session held; the request stays queued");
                report.retryable += 1;
            }
        }

        // Step 1c: a forced drain whose last delivery has ended moves its agents before their next Send is claimed.
        if let Err(error) = self.settle(continue_forced_drains).await {
            tracing::error!(%error, "a forced account drain could not go on; the next pass tries again");
            report.retryable += 1;
        }

        // Step 2: claim each intent in its own check_dispatch transaction; cold agents resume off this path.
        let mut claimed = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for (intent_key, agent_id, cancel) in self.settle(pending_agent_outbox).await? {
            if !cancel && (skipped.contains(&agent_id) || runner.quarantined(&agent_id)) {
                report.retryable += 1;
                continue;
            }
            let admission_open = gate.admission_open();
            let claiming = intent_key.clone();
            let block = match self
                .settle(move |tx| claim_intent(tx, &claiming, admission_open))
                .await?
            {
                IntentClaim::Claimed(item, auth) => {
                    claimed.push((item, auth));
                    continue;
                }
                IntentClaim::Gone => continue,
                IntentClaim::Stale => {
                    report.failed += 1;
                    continue;
                }
                // Polling (not `resume_cold`) surfaces a parked permanent refusal; otherwise it starts the resume.
                IntentClaim::Cold => {
                    match Arc::clone(gate).poll_dispatchable(agent_id.clone()).await {
                        DispatchPoll::Blocked(block) => block,
                        DispatchPoll::Ready | DispatchPoll::Pending => DispatchBlock::FenceMoved,
                    }
                }
                IntentClaim::Blocked(block) => block,
            };
            match block {
                DispatchBlock::ResumeRefused { reason } => {
                    if self
                        .settle(move |tx| refuse_intent(tx, &intent_key, reason))
                        .await?
                    {
                        gate.refusal_spent(&agent_id);
                        report.failed += 1;
                    }
                }
                block => {
                    tracing::debug!(%agent_id, ?block, "agent dispatch gated; intents stay pending");
                    skipped.push(agent_id);
                    report.retryable += 1;
                }
            }
        }
        report.claimed = claimed.len();
        for (item, auth) in claimed {
            let checked = self
                .settle(move |tx| revalidate_for_dispatch(tx, item, &auth))
                .await?;
            match checked {
                Ok(Some(item)) => self.dispatch_claimed(runner, *item, &mut report).await?,
                Ok(None) => {}
                Err(reason) => {
                    tracing::debug!(?reason, "dispatch fence moved after claim; intent requeued");
                    report.retryable += 1;
                }
            }
        }
        Ok(report)
    }

    /// Records a runtime acknowledgment; any dispatch the runtime now owns gets its terminal tracked.
    async fn acknowledged(
        &self,
        runner: &dyn AgentRunner,
        settlement: ClaimSettlement,
        active: Option<ActiveAttempt>,
        report: &mut AgentOutboxReport,
    ) -> Result<(), Status> {
        let intent_key = settlement.intent_key.clone();
        let dispatched = self
            .settle(move |tx| settle_dispatched(tx, settlement, active))
            .await?;
        if dispatched != Dispatched::Moved {
            runner.dispatched(&intent_key).await;
        }
        if dispatched == Dispatched::Settled {
            report.settled += 1;
        }
        Ok(())
    }

    /// Hands one claimed intent to the runner and settles, requeues or fails its claim by the outcome.
    async fn dispatch_claimed(
        &self,
        runner: &dyn AgentRunner,
        item: ClaimedAgentIntent,
        report: &mut AgentOutboxReport,
    ) -> Result<(), Status> {
        let settlement = item.settlement();
        let dispatch_result = match runner.dispatch(item.dispatch).await {
            Ok(ack) if !ack.runtime_ack_id.trim().is_empty() => Ok(ack),
            Ok(_) => Err(DispatchError::Permanent(
                "runner returned empty runtime acknowledgment".into(),
            )),
            Err(error) => Err(error),
        };
        match dispatch_result {
            Ok(ack) => {
                self.acknowledged(runner, settlement, ack.active, report)
                    .await?;
            }
            Err(DispatchError::Transient(_)) if settlement.started_turn.is_some() => {
                // The runtime may have accepted it: only reconcile's proof of non-execution may retry a Send.
                report.retryable += 1;
            }
            Err(DispatchError::Transient(_)) if settlement.safe_restart => {
                // A begun SafeRestart may have reached the provider, so it keeps its claim for reconcile.
                let (intent_key, claim_generation) =
                    (settlement.intent_key, settlement.claim_generation);
                self.settle(move |tx| match safe_restart_owner(tx, &intent_key)? {
                    None => requeue_claim(tx, &intent_key, claim_generation),
                    Some(_) => Ok(false),
                })
                .await?;
                report.retryable += 1;
            }
            Err(DispatchError::Transient(_)) if settlement.restart_turn.is_some() => {
                let (intent_key, claim_generation) =
                    (settlement.intent_key, settlement.claim_generation);
                self.settle(move |tx| restart_transient(tx, &intent_key, claim_generation))
                    .await?;
                report.retryable += 1;
            }
            Err(DispatchError::NotExecuted(reason)) if settlement.restart_turn.is_some() => {
                self.end_restart(settlement, reason, true, report).await?;
            }
            Err(
                DispatchError::Permanent(reason) | DispatchError::Rejected { detail: reason, .. },
            ) if settlement.restart_turn.is_some() => {
                self.end_restart(settlement, reason, false, report).await?;
            }
            Err(DispatchError::Transient(_)) => {
                let (intent_key, claim_generation) =
                    (settlement.intent_key, settlement.claim_generation);
                self.settle(move |tx| requeue_claim(tx, &intent_key, claim_generation))
                    .await?;
                report.retryable += 1;
            }
            Err(error) => {
                let (reason, shown) = match error {
                    DispatchError::Rejected { shown, detail } => (detail, Some(shown)),
                    DispatchError::Transient(reason)
                    | DispatchError::Permanent(reason)
                    | DispatchError::NotExecuted(reason) => (reason, None),
                };
                if self
                    .settle(move |tx| fail_dispatched(tx, settlement, reason, shown.as_deref()))
                    .await?
                {
                    report.failed += 1;
                }
            }
        }
        Ok(())
    }

    /// Fails or retries a restart that never ran; its released attempt may be gating queued Sends, so wake the worker.
    async fn end_restart(
        &self,
        settlement: ClaimSettlement,
        reason: String,
        retryable: bool,
        report: &mut AgentOutboxReport,
    ) -> Result<(), Status> {
        let end = self
            .settle(move |tx| fail_restart(tx, settlement, reason, retryable))
            .await?;
        end.count(report);
        if end != RestartEnd::Moved {
            self.outbox_notify.notify_one();
        }
        Ok(())
    }

    async fn settle<R: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection> + Send + 'static,
    ) -> Result<R, Status> {
        self.host(decide).await?.map_err(issue_status)
    }

    /// Resolves once the outbox worker is blocked, parked or in backoff, with no wake pending on its armed notify.
    pub async fn outbox_worker_parked(&self) {
        self.outbox_parked.notified().await;
    }

    /// Spawns the exclusive background outbox worker for this daemon; returns `None` if one is already active.
    pub fn spawn_agent_outbox_worker(
        self: &Arc<Self>,
        runner: Arc<dyn AgentRunner>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.active_outbox_workers
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(self.spawn_agent_outbox_worker_inner(
            runner,
            Arc::new(OpenGate),
            OutboxRetry::default(),
            None,
            None,
        ))
    }

    /// The gated worker with a caller-owned stop; the caller stops and joins it before storage closes.
    pub fn spawn_stoppable_gated_outbox_worker(
        self: &Arc<Self>,
        runner: Arc<dyn AgentRunner>,
        gate: Arc<dyn DispatchGate>,
        retry: OutboxRetry,
    ) -> Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> {
        self.active_outbox_workers
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = self.spawn_agent_outbox_worker_inner(runner, gate, retry, Some(stop_rx), None);
        Some((stop_tx, handle))
    }

    /// The stoppable worker that also drains forge and landing intents through `forge_client`, reading its token from `vault`.
    pub fn spawn_stoppable_outbox_worker_with_forge(
        self: &Arc<Self>,
        runner: Arc<dyn AgentRunner>,
        forge_client: Arc<dyn akort_daemon_plan_engine::pr_sync::ForgeClient>,
        vault: Arc<dyn crate::mesh::SecretVault>,
        retry: OutboxRetry,
    ) -> Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> {
        self.active_outbox_workers
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = self.spawn_agent_outbox_worker_inner(
            runner,
            Arc::new(OpenGate),
            retry,
            Some(stop_rx),
            Some((forge_client, vault)),
        );
        Some((stop_tx, handle))
    }

    /// `spawn_agent_outbox_worker` behind `gate` with an explicit retry backoff.
    pub fn spawn_gated_agent_outbox_worker(
        self: &Arc<Self>,
        runner: Arc<dyn AgentRunner>,
        gate: Arc<dyn DispatchGate>,
        retry: OutboxRetry,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.active_outbox_workers
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(self.spawn_agent_outbox_worker_inner(runner, gate, retry, None, None))
    }

    pub(crate) fn try_spawn_configured_outbox_worker(
        self: &Arc<Self>,
    ) -> Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> {
        self.spawn_configured_outbox_worker(Arc::new(OpenGate))
    }

    /// Spawns the configured runner's exclusive worker behind `gate`; `None` without a runner or if one is active.
    pub fn spawn_configured_outbox_worker(
        self: &Arc<Self>,
        gate: Arc<dyn DispatchGate>,
    ) -> Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> {
        let runner = self.agent_runner.clone()?;
        self.active_outbox_workers
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = self.spawn_agent_outbox_worker_inner(
            runner,
            gate,
            OutboxRetry::default(),
            Some(stop_rx),
            None,
        );
        Some((stop_tx, handle))
    }

    fn spawn_agent_outbox_worker_inner(
        self: &Arc<Self>,
        runner: Arc<dyn AgentRunner>,
        gate: Arc<dyn DispatchGate>,
        retry: OutboxRetry,
        mut local_stop: Option<watch::Receiver<bool>>,
        forge: Option<(
            Arc<dyn akort_daemon_plan_engine::pr_sync::ForgeClient>,
            Arc<dyn crate::mesh::SecretVault>,
        )>,
    ) -> tokio::task::JoinHandle<()> {
        let daemon = Arc::clone(self);
        let mut daemon_shutdown = self.shutdown_receiver();
        let guard = OutboxWorkerGuard {
            active: self.active_outbox_workers.clone(),
        };
        tokio::spawn(async move {
            let _guard = guard;
            if worker_stopped(&daemon_shutdown, &local_stop) {
                return;
            }
            let mut retry_delay: Option<Duration> = None;
            loop {
                if worker_stopped(&daemon_shutdown, &local_stop) {
                    break;
                }
                // Arm notify before draining so intents committed mid-drain are never missed.
                let notified = daemon.outbox_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let drained = tokio::select! {
                    biased;
                    _ = wait_worker_stop(&mut daemon_shutdown, &mut local_stop) => break,
                    result = daemon.drain_agent_outbox_owned(runner.as_ref(), &gate) => result,
                };
                let mut retryable = match drained {
                    Ok(report) => report.retryable > 0,
                    Err(status) => {
                        if worker_stopped(&daemon_shutdown, &local_stop) {
                            break;
                        }
                        tracing::warn!(%status, "agent outbox drain failed; retrying");
                        true
                    }
                };
                if worker_stopped(&daemon_shutdown, &local_stop) {
                    break;
                }
                let forge_drained = tokio::select! {
                    biased;
                    _ = wait_worker_stop(&mut daemon_shutdown, &mut local_stop) => break,
                    result = async {
                        match &forge {
                            Some((client, vault)) => {
                                crate::bound::forge_outbox::drain_forge_outbox(&daemon, client.as_ref(), vault.as_ref()).await
                            }
                            None => {
                                akort_daemon_plan_engine::pr_sync::wake_forge_outbox();
                                if crate::bound::forge_outbox::has_active_poller(&daemon) {
                                    Ok(Default::default())
                                } else {
                                    crate::bound::forge_outbox::drain_default_github_outbox(&daemon).await
                                }
                            }
                        }
                    } => result,
                };
                match forge_drained {
                    Ok(report) => retryable |= report.retryable > 0,
                    Err(status) => {
                        if worker_stopped(&daemon_shutdown, &local_stop) {
                            break;
                        }
                        tracing::warn!(%status, "forge outbox drain failed; retrying");
                        retryable = true;
                    }
                }
                retry_delay = retryable.then(|| retry.next(retry_delay));
                if worker_stopped(&daemon_shutdown, &local_stop) {
                    break;
                }
                // A wake that landed during the drain (or a stale permit) re-drains now; only a real block signals idle.
                let woken = tokio::select! {
                    biased;
                    _ = &mut notified => true,
                    _ = std::future::ready(()) => false,
                };
                if woken {
                    continue;
                }
                daemon.outbox_parked.notify_one();
                match retry_delay {
                    Some(delay) => {
                        tokio::select! {
                            biased;
                            _ = wait_worker_stop(&mut daemon_shutdown, &mut local_stop) => break,
                            _ = &mut notified => {}
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    None => {
                        tokio::select! {
                            biased;
                            _ = wait_worker_stop(&mut daemon_shutdown, &mut local_stop) => break,
                            _ = &mut notified => {}
                        }
                    }
                }
            }
        })
    }
}
