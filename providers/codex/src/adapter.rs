use super::*;

impl RuntimeAdapter for CodexAppServer {
    fn adapter_key(&self) -> &'static str {
        "codex"
    }

    fn probe<'a>(
        &'a self,
        target: &'a akort_providers::pool::ProbeTarget,
    ) -> Io<'a, akort_providers::pool::ProbeOutcome> {
        Box::pin(akort_providers::probe::probe_fixed_base(
            target,
            CODEX_API_BASE,
        ))
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::Multiplexed
    }

    /// Ensures the agent's contained, reconnectable host; its URI is persisted before any session RPC.
    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            transport::supported()?;
            let slot = host_slot(&key.account_key, &key.agent_id);
            let launcher = self.supervisor.launcher();
            launcher.resolve_and_verify_account_home(
                &key.account_key,
                &slot,
                Some(&spec.env),
                None,
            )?;
            let context = launcher.host_context(key, spec)?;
            launcher.contexts.lock().insert(slot.clone(), context);
            let instance = self.supervisor.ensure(&slot).await?;
            instance.handle.check_cwd(&spec.cwd)?;
            Ok(Prepared {
                control_channel_uri: Some(instance.control_channel_uri.clone()),
            })
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(self.open(key, spec, binding, None))
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(self.open(key, spec, binding, Some(external_session_id)))
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(self.reattach_live(key, binding))
    }

    /// Unbinds the session only; the agent's host keeps serving its other sessions.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let owned = self.sessions.lock().remove(&launch.session_bind_token);
            let Some(session) = owned else {
                // Detached teardown masks connect errors as unproven, so a host without the transport says so first.
                transport::supported()?;
                let launcher = self.supervisor.launcher();
                if let Some(uri) = launch.control_channel_uri.as_deref()
                    && let Ok(dirs) = launcher.locate(uri)
                    && matches!(
                        launcher.verify_reattach_dir(&dirs, None),
                        Err(PoolError::LaunchRefused(_))
                    )
                {
                    return launcher
                        .retire_detached_unverified_binding(
                            uri,
                            &launch.session_bind_token,
                            &launch.external_session_id,
                        )
                        .await;
                }
                return terminate_detached(&self.supervisor, launch, "codex").await;
            };
            self.detach(&session, "codex session terminated");
            let pump = session.pump.lock().take();
            if let Some(pump) = pump {
                let _ = pump.await;
            }
            let conn = &session.instance.handle.conn;
            let unsubscribe = json!({ "threadId": session.core.thread_id });
            if let Err(error) = conn.request("thread/unsubscribe", unsubscribe).await {
                tracing::debug!(?error, "codex thread/unsubscribe failed");
            }
            match self
                .supervisor
                .unbind(&session.slot, &session.binding, &session.core.thread_id)
                .await?
            {
                true => Ok(TerminateOutcome::NotRunning),
                false => Err(PoolError::BindingMismatch(format!(
                    "codex: no host proof that binding {} is gone",
                    session.binding.session_bind_token
                ))),
            }
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let turn = turn.clone();
            // Detached so a dropped caller cannot leave a sent but unrecorded turn.
            tokio::spawn(deliver(session, turn))
                .await
                .map_err(|error| PoolError::Launch(format!("codex: delivery task: {error}")))?
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            let Ok(session) = self.session(launch) else {
                return TurnReconcile::Unknown(format!(
                    "codex session {} is not live in this daemon",
                    launch.external_session_id
                ));
            };
            let _delivery = session.delivery.lock().await;
            let book = session.core.book.lock();
            if let Some(delivered) = book.delivered.get(intent_key) {
                return TurnReconcile::Accepted(delivered.accepted.clone());
            }
            if book.uncertain.contains(intent_key) {
                return TurnReconcile::Unknown("codex turn/start answer was lost".into());
            }
            match session.fresh {
                true => TurnReconcile::NotExecuted,
                false => TurnReconcile::Unknown(
                    "codex session was resumed or reattached; earlier deliveries are not visible"
                        .into(),
                ),
            }
        })
    }

    /// Sends `turn/interrupt` for the attempt's codex turn; it settles `Cancelled` when codex reports it interrupted.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let turn_id = {
                let _delivery = session.delivery.lock().await;
                let mut book = session.core.book.lock();
                match book.delivered.get_mut(&attempt.intent_key) {
                    Some(delivered) if delivered.attempt == *attempt => {
                        delivered.cancel_requested = true;
                        delivered.turn_id.clone()
                    }
                    _ => return Ok(()),
                }
            };
            let interrupt = json!({ "threadId": session.core.thread_id, "turnId": turn_id });
            let refused = session
                .instance
                .handle
                .conn
                .request("turn/interrupt", interrupt)
                .await
                .err();
            match refused {
                None => Ok(()),
                Some(RpcError::Rejected(..)) if settled(&session.core, &attempt.intent_key) => {
                    Ok(())
                }
                Some(error) => Err(error.into_pool("turn/interrupt")),
            }
        })
    }

    /// Injects `text` into the attempt's running codex turn with `turn/steer`, on a host at or above the pinned version.
    fn steer_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let conn = &session.instance.handle.conn;
            if !matches!((self.steer_since, conn.version()), (Some(pin), Some(host)) if host >= pin)
            {
                return Err(PoolError::Unsupported("steer_turn"));
            }
            let turn_id = {
                let _delivery = session.delivery.lock().await;
                let book = session.core.book.lock();
                match book.delivered.get(&attempt.intent_key) {
                    Some(delivered) if delivered.attempt == *attempt && !delivered.settled => {
                        delivered.turn_id.clone()
                    }
                    _ => {
                        return Err(PoolError::TurnRejected(
                            "codex: the attempt is not a running turn".into(),
                        ));
                    }
                }
            };
            let steer = json!({
                "threadId": session.core.thread_id,
                "expectedTurnId": turn_id,
                "input": [{ "type": "text", "text": text }],
            });
            let answered = conn
                .request("turn/steer", steer)
                .await
                .map_err(|error| error.into_pool("turn/steer"))?;
            match str_at(&answered, "/turnId") == Some(turn_id.as_str()) {
                true => Ok(()),
                false => Err(PoolError::Launch(
                    "codex: turn/steer answered for another turn".into(),
                )),
            }
        })
    }

    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move {
            let session = self.session(launch).ok()?;
            let book = session.core.book.lock();
            book.delivered
                .get(&attempt.intent_key)
                .filter(|delivered| delivered.attempt == *attempt)
                .map(|delivered| delivered.turn_id.clone())
        })
    }

    /// Adopts the persisted `provider_turn_id` into a reattached session: a turn still running settles through the pump, one that already ended is reported now.
    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let Some(turn_id) = provider_turn_id else {
                return Err(PoolError::Unsupported(
                    "resume_tracking without a provider turn id",
                ));
            };
            let _delivery = session.delivery.lock().await;
            if let Some(delivered) = session.core.book.lock().delivered.get(&attempt.intent_key) {
                return match delivered.attempt == *attempt && delivered.turn_id == turn_id {
                    true => Ok(()),
                    false => Err(PoolError::BindingMismatch(format!(
                        "codex: {} already tracks another turn",
                        attempt.intent_key
                    ))),
                };
            }
            let conn = &session.instance.handle.conn;
            let turn = find_turn(conn, &session.core.thread_id, turn_id)
                .await
                .map_err(|error| error.into_pool("thread/turns/list"))?
                .ok_or_else(|| {
                    PoolError::Launch(format!("codex: the thread has no turn {turn_id}"))
                })?;
            let Some(status) = turn_status(&turn) else {
                return Err(PoolError::Launch(format!(
                    "codex: turn {turn_id} has no known status"
                )));
            };
            let ended = status != TurnStatus::InProgress;
            {
                let mut book = session.core.book.lock();
                if let Some(reason) = &book.closed {
                    return Err(PoolError::Launch(format!(
                        "codex: session closed: {reason}"
                    )));
                }
                book.delivered.insert(
                    attempt.intent_key.clone(),
                    Delivered {
                        attempt: attempt.clone(),
                        accepted: TurnAccepted {
                            runtime_ack_id: ack_id(&session.core.thread_id, turn_id),
                        },
                        turn_id: turn_id.to_owned(),
                        cancel_requested: false,
                        settled: ended,
                    },
                );
                if !ended
                    && !session
                        .events
                        .control(Inbound::Claim(turn_id.to_owned(), attempt.clone()))
                {
                    book.delivered.remove(&attempt.intent_key);
                    return Err(PoolError::Launch("codex session closed".into()));
                }
            }
            if let Some(outcome) = turn_outcome(&turn, false)
                && let Some(observer) = &session.observer
            {
                let agent_id = &session.core.agent_id;
                if let Some(signal) = turn_signal(&turn) {
                    observer.on_provider_error(agent_id, attempt, signal).await;
                }
                observer.on_turn_settled(agent_id, attempt, outcome).await;
            }
            Ok(())
        })
    }

    /// Interrupts `provider_turn_id` only after the thread proves it is running; an unproven turn is never reported as cancelled.
    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let Ok(session) = self.session(launch) else {
                return CancelOutcome::Unknown;
            };
            {
                let _delivery = session.delivery.lock().await;
                let mut book = session.core.book.lock();
                if let Some(delivered) = book.delivered.get_mut(&attempt.intent_key) {
                    if delivered.attempt != *attempt || delivered.turn_id != provider_turn_id {
                        return CancelOutcome::Unknown;
                    }
                    if delivered.settled {
                        return CancelOutcome::AlreadyTerminal;
                    }
                    delivered.cancel_requested = true;
                }
            }
            let conn = &session.instance.handle.conn;
            let thread_id = &session.core.thread_id;
            let running = |turn: Result<Option<Value>, RpcError>| match turn {
                Ok(Some(turn)) => turn_status(&turn).map(|status| status == TurnStatus::InProgress),
                _ => None,
            };
            match running(find_turn(conn, thread_id, provider_turn_id).await) {
                Some(true) => {}
                Some(false) => return CancelOutcome::AlreadyTerminal,
                None => return CancelOutcome::Unknown,
            }
            let interrupt = json!({ "threadId": thread_id, "turnId": provider_turn_id });
            match conn.request("turn/interrupt", interrupt).await {
                Ok(_) => CancelOutcome::Cancelled,
                Err(_) => match running(find_turn(conn, thread_id, provider_turn_id).await) {
                    Some(false) => CancelOutcome::AlreadyTerminal,
                    _ => CancelOutcome::Unknown,
                },
            }
        })
    }
}
