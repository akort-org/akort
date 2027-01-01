use super::*;

/// One mapping of the gate's decision on a claimed turn, before and after its session is prepared.
fn decided(outcome: Reserved) -> Result<DispatchedGovernance, DispatchError> {
    match outcome {
        Reserved::Admitted(governance) => Ok(*governance),
        Reserved::Blocked(block) => Err(block_error(block)),
        Reserved::Moved(why) => Err(DispatchError::Transient(format!(
            "moved to another account: {why}"
        ))),
        Reserved::Refused(why) => Err(gate_error(why)),
    }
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

    pub(super) fn restarter<'a>(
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
    pub(super) async fn release_reserved(&self, agent_id: &str, intent_key: &str) {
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
    pub(super) async fn requeue_undelivered(&self, intent: &AgentDispatch) {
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

    pub(super) fn adapter(&self, key: &SessionKey) -> Option<Arc<dyn RuntimeAdapter>> {
        self.adapters.get(&key.harness_key).cloned()
    }

    /// Reserves `attempt` on the warm session only if the live governance gate admits it (F219/F228); a turn refused
    /// because its account is closed moves its agent instead, and one whose process runs on an older login is requeued. Every outcome is one writer tx.
    async fn reserve_admitted(
        &self,
        auth: &store::DispatchAuthorization,
        warm: &Warm,
        claim: &OutboxClaim,
        attempt: ActiveAttempt,
        warm_reuse: bool,
        serving: ServingLogin,
    ) -> Result<DispatchedGovernance, DispatchError> {
        let (key, launch) = (&warm.key, &warm.launch);
        let reserved = attempt.clone();
        let reservation = self
            .launcher
            .reservation(auth, key, warm.session_gen, launch, claim, attempt, None)
            .map_err(block_error)?;
        let kind = match warm_reuse {
            true => DispatchKind::WarmReuse,
            false => DispatchKind::FreshLaunch,
        };
        let outcome = store::write(&self.daemon, move |tx| {
            let outcome = reserve_admitted_in_tx(tx, &reservation, serving, kind)?;
            if let Reserved::Admitted(governance) = &outcome {
                governance.store_in_tx(tx, &reserved)?;
            }
            Ok(outcome)
        })
        .await;
        match outcome {
            Ok(outcome) => decided(outcome),
            Err(StoreError::Blocked(block)) => Err(block_error(block)),
            Err(error) => Err(DispatchError::Transient(format!(
                "delivery not reserved: {error}"
            ))),
        }
    }

    /// F519: the `Restarter` probes governance after its claim and origin checks and spends approvals only in the seed tx.
    pub(super) async fn restart(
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
    pub(super) async fn warm<P: Send + 'static>(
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

    /// The warm session this Send would use, launched or woken if needed; nobody has looked at its login yet.
    pub(super) async fn session_for_delivery(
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
    pub(super) async fn deliver(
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
        self.leave_closed(auth, &claim).await?;
        let (expected_gen, warm_reuse) = match self
            .prepare_session_for_delivery(&key, authorized, auth, &claim, origin)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                let refused = self.refused_before_delivery(auth, &claim, &key, error);
                return Err(refused.await.into());
            }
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
        // Held until this delivery ends, so the folder named in the text stays the one that was written.
        let (text, _turn_files) = crate::turn_attachments::attach(
            &self.daemon,
            adapter.as_ref(),
            &warm.launch,
            intent,
            text,
        )
        .await
        .map_err(DispatchError::NotExecuted)?;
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
        let serving = ServingLogin::of(adapter.as_ref(), &warm.launch);
        let governance = self
            .reserve_admitted(auth, &warm, &claim, reserved.clone(), warm_reuse, serving)
            .await?;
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
            Err(PoolError::NeverRan(reason)) => Err(self
                .session_ended(auth, &claim, &delivery, authorized, reason)
                .await),
            Err(error) => Err(self
                .rejected(&intent.agent_id, claim, auth.pin_gen, error, delivery)
                .await),
        }
    }

    /// A session found over before it took this turn is let go. One that was warm already is relaunched, once per Send;
    /// one launched for this Send, or over again, fails it with the reason.
    async fn session_ended(
        &self,
        auth: &DispatchAuthorization,
        claim: &OutboxClaim,
        ended: &Delivery,
        was_warm: bool,
        reason: NotRun,
    ) -> Failed {
        self.release_reserved(&auth.agent_id, &claim.intent_key)
            .await;
        if let Err(error) = self
            .launcher
            .release_ended(&ended.key, ended.session_gen, reason.clone())
            .await
        {
            return DispatchError::Transient(format!("ended session not released: {error}")).into();
        }
        let first = self.relaunched.lock().insert(claim.intent_key.clone());
        if was_warm && first {
            return DispatchError::Transient(format!("relaunching an ended session: {reason}"))
                .into();
        }
        let error = DispatchError::NotExecuted(reason.to_string());
        self.refused_before_delivery(auth, claim, &ended.key, error)
            .await
            .into()
    }

    /// Before a session is prepared for it, a turn whose account is closed moves its agent or is refused, as at the gate.
    async fn leave_closed(
        &self,
        auth: &DispatchAuthorization,
        claim: &OutboxClaim,
    ) -> Result<(), DispatchError> {
        let (auth, claim) = (auth.clone(), claim.clone());
        let left = store::write(&self.daemon, move |tx| {
            leave_closed_in_tx(tx, &auth, &claim)
        })
        .await
        .map_err(|error| DispatchError::Transient(format!("account not judged: {error}")))?;
        match left {
            Some(left) => decided(left).map(drop),
            None => Ok(()),
        }
    }

    /// What a turn that never reached its runtime ends as. Behind a held session it stays queued; with nothing left
    /// running on `key` its account is judged again, since a closed one may be why; anything else keeps `error`.
    async fn refused_before_delivery(
        &self,
        auth: &DispatchAuthorization,
        claim: &OutboxClaim,
        key: &SessionKey,
        error: DispatchError,
    ) -> DispatchError {
        enum After {
            Held,
            Kept,
            Left(Reserved),
        }
        let (DispatchError::Permanent(reason)
        | DispatchError::NotExecuted(reason)
        | DispatchError::Rejected { detail: reason, .. }) = &error
        else {
            return error;
        };
        let (auth, claim, target) = (auth.clone(), claim.clone(), key.clone());
        let after = store::write(&self.daemon, move |tx| {
            if store::agent_has_session_recovery_hold(tx, &auth.agent_id)? {
                return Ok(After::Held);
            }
            let unsettled = store::load(tx.sql, &target)?.is_some_and(|handle| {
                matches!(
                    handle.state,
                    HandleState::Resuming | HandleState::Hibernating
                )
            });
            if unsettled {
                return Ok(After::Kept);
            }
            let left = leave_closed_in_tx(tx, &auth, &claim)?;
            Ok(left.map_or(After::Kept, After::Left))
        })
        .await;
        match after {
            Ok(After::Kept) => error,
            Ok(After::Held) => DispatchError::Transient(format!("session held: {reason}")),
            Ok(After::Left(left)) => {
                tracing::warn!(code = "launch_refused_on_closed_account", agent_id = %key.agent_id, account_id = %key.account_key, %reason, "the account closed before the turn reached its runtime");
                decided(left).err().unwrap_or(error)
            }
            Err(unread) => {
                tracing::warn!(agent_id = %key.agent_id, %unread, %reason, "a refused turn could not be judged; it stays queued");
                DispatchError::Transient(format!("session held: {reason}"))
            }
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
        let signal = crate::outage::of_dispatched_login(
            &self.ledger,
            &delivery.attempt.intent_key,
            (**signal).clone(),
        );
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
    pub(super) async fn commit_accepted(&self, delivery: &Delivery) -> Result<(), DispatchError> {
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
}

#[cfg(all(test, unix))]
mod attachment_tests;
