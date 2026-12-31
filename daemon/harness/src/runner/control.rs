use super::*;

impl PoolRunner {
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

    pub(super) async fn record_acceptance(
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
    pub(super) async fn resolve_stop_cancel(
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
    pub(super) async fn recover_exited(&self, key: &SessionKey, pass: HeldPass) {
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
    pub(super) async fn cancel_stopped(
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
    pub(super) async fn send_now(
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
        let (text, _turn_files) = crate::turn_attachments::attach(
            &self.daemon,
            adapter.as_ref(),
            &launch,
            intent,
            text.to_owned(),
        )
        .await
        .map_err(DispatchError::Permanent)?;
        let fence = self.steer_fence(intent, open.pin_generation).await?;
        if let Some(fence) = fence {
            return Err(DispatchError::Permanent(format!(
                "steer fenced before injection: {fence:?}"
            )));
        }
        adapter
            .steer_turn(&launch, &turn_of(&open), &text)
            .await
            .map_err(dispatch_error)?;
        Ok(DispatchAck::new(format!("steer:{}", intent.intent_key)))
    }

    /// SafeRestart: cancel the open attempt and stay Transient until it settles, then start the steer turn at gen+1.
    pub(super) async fn safe_restart(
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
            self.check_files_before_cancel(intent, &open).await?;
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

    /// Places the files of a restarting steer while the old turn still runs, so one that cannot be opened interrupts nothing.
    async fn check_files_before_cancel(
        &self,
        intent: &AgentDispatch,
        open: &ActiveAttempt,
    ) -> Result<(), DispatchError> {
        if intent.attachments.is_empty() {
            return Ok(());
        }
        let key = session_key_of(&intent.agent_id, open);
        let Some(adapter) = self.adapter(&key) else {
            return Ok(());
        };
        let Binding::Live(launch) = self.binding_of(&key, open, adapter.as_ref()).await? else {
            return Ok(());
        };
        crate::turn_attachments::attach(
            &self.daemon,
            adapter.as_ref(),
            &launch,
            intent,
            String::new(),
        )
        .await
        .map(drop)
        .map_err(DispatchError::NotExecuted)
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
    pub(super) async fn tracked(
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

    pub(super) async fn reconcile_delivered(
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
