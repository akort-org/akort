use super::*;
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
