use super::*;

impl RuntimeAdapter for LocalOpenAiV1 {
    fn adapter_key(&self) -> &'static str {
        "local-v1"
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::InProcess
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.open_session(uuid::Uuid::now_v7().to_string(), key, spec, binding, false)
                .await
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.open_session(external_session_id.to_owned(), key, spec, binding, true)
                .await
        })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a SessionKey,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async { Err(ReattachRefused::NotReconnectable) })
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let removed = {
                let mut sessions = self.sessions.lock();
                let owned = !launch.session_bind_token.is_empty()
                    && sessions
                        .get(&launch.external_session_id)
                        .is_some_and(|session| {
                            *session.session_bind_token.lock() == launch.session_bind_token
                        });
                match owned {
                    true => sessions.remove(&launch.external_session_id),
                    false => None,
                }
            };
            let Some(session) = removed else {
                return Ok(
                    if self.was_unbound(&launch.external_session_id, &launch.session_bind_token) {
                        TerminateOutcome::Unbound
                    } else {
                        TerminateOutcome::NotRunning
                    },
                );
            };
            // Persist `true` even with zero active subscribers so a delivery already holding `Arc<Session>` sees it.
            session.terminated.send_replace(true);
            session.cancel_active(None);
            let pending_tasks = {
                let _fence = session.state.lock().await;
                session.cancel_active(None);
                std::mem::take(&mut *session.active_tasks.lock())
            };
            for mut done_rx in pending_tasks {
                let _ = done_rx.wait_for(|&finished| finished).await;
            }
            let binding = session.mcp.lock().take();
            if let Some(binding) = binding {
                binding.close().await;
            }
            self.record_unbound(
                launch.external_session_id.clone(),
                launch.session_bind_token.clone(),
            );
            Ok(TerminateOutcome::Unbound)
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let attempt = &turn.attempt;
            let session = self.session(&launch.external_session_id)?;
            if !launch.session_bind_token.is_empty()
                && *session.session_bind_token.lock() != launch.session_bind_token
            {
                return Err(PoolError::TurnRejected(format!(
                    "local-v1 session {} bind token mismatch",
                    launch.external_session_id
                )));
            }
            let route = self.route(&session.account_key, Some(&attempt.intent_key))?;
            let mut state = session.state.lock().await;
            if *session.terminated.borrow() {
                return Err(PoolError::TurnRejected(format!(
                    "local-v1 session {} has been terminated",
                    launch.external_session_id
                )));
            }
            if let Some((_, accepted)) = state
                .accepted
                .iter()
                .find(|(intent_key, _)| *intent_key == attempt.intent_key)
            {
                return Ok(accepted.clone());
            }
            if session.is_uncertain(&attempt.intent_key) {
                return Err(PoolError::Launch(format!(
                    "intent {} may already have been executed by the server; not resending",
                    attempt.intent_key
                )));
            }
            if let Some(active) = session.active.lock().as_ref() {
                return Err(PoolError::Launch(format!(
                    "session busy: turn {} is still streaming",
                    active.attempt.turn_id
                )));
            }
            let mut pending = state.transcript.clone();
            answer_dangling_tool_calls(&mut pending);
            if let Some(replay) = &turn.replay {
                pending.extend(replay_messages(replay));
            }
            pending.push(json!({ "role": "user", "content": turn.text }));
            let model = session
                .model
                .clone()
                .unwrap_or_else(|| self.config.model.clone());
            let binding = session
                .mcp
                .lock()
                .clone()
                .filter(|_| self.config.max_tool_rounds > 0);
            let mut term_rx = session.terminated.subscribe();
            let tools = match &binding {
                // Listed before the POST, so a gateway failure or terminate leaves the intent provably unsent.
                Some(binding) => Some(tokio::select! {
                    biased;
                    _ = term_rx.wait_for(|&closed| closed) => {
                        return Err(PoolError::TurnRejected(format!(
                            "local-v1 session {} terminated while listing MCP tools",
                            launch.external_session_id
                        )));
                    }
                    listed = binding.toolset() => listed.map_err(|err| {
                        PoolError::Launch(format!("local-v1 MCP tools unavailable: {err}"))
                    })?,
                }),
                None => None,
            };
            let body = completion_body(&model, &pending, tools.as_deref())?;

            let mut in_flight = InFlightPost::new(&session, &attempt.intent_key);
            let response = tokio::select! {
                biased;
                _ = term_rx.wait_for(|&closed| closed) => {
                    return Err(PoolError::TurnRejected(format!(
                        "local-v1 session {} terminated while awaiting response",
                        launch.external_session_id
                    )));
                }
                posted = post_completion(&self.client, &route, body, self.config.request_timeout) => match posted {
                    Ok(response) => response,
                    Err(PostFailure::NotSent(err)) => {
                        in_flight.disarm();
                        return Err(err);
                    }
                    Err(PostFailure::MaybeSent(err)) => return Err(err),
                }
            };
            in_flight.disarm();
            drop(in_flight);
            if *session.terminated.borrow() {
                return Err(PoolError::TurnRejected(format!(
                    "local-v1 session {} terminated before stream start",
                    launch.external_session_id
                )));
            }
            if response.status() != StatusCode::OK {
                // A non-200 answer to the POST is the server refusing it before any stream: proven never run.
                let error = classify_status(response.status());
                return Err(match rejection_signal(&response) {
                    Some(signal) => PoolError::Refused {
                        error: Box::new(error),
                        signal,
                    },
                    None => error,
                });
            }

            let accepted = TurnAccepted {
                runtime_ack_id: format!("local-v1:{}", uuid::Uuid::now_v7()),
            };
            state.transcript = pending;
            state
                .accepted
                .push_back((attempt.intent_key.clone(), accepted.clone()));
            if state.accepted.len() > ACCEPTED_INTENTS_KEPT {
                state.accepted.pop_front();
                state.evicted_intents = true;
            }
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            *session.active.lock() = Some(ActiveTurn {
                attempt: attempt.clone(),
                cancel: Some(cancel_tx),
            });
            {
                let mut tasks = session.active_tasks.lock();
                tasks.retain(|rx| !*rx.borrow());
                tasks.push(done_rx);
            }
            drop(state);
            let identity = session.identity.lock().clone();
            let tool_loop = binding.zip(tools).map(|(binding, tools)| ToolLoop {
                client: self.client.clone(),
                route,
                model,
                binding,
                tools,
                max_rounds: self.config.max_tool_rounds,
                timeout: self.config.request_timeout,
            });
            tokio::spawn(
                TurnTask {
                    session,
                    observer: self.observer.clone(),
                    attempt: attempt.clone(),
                    identity,
                    response: Some(response),
                    idle_timeout: self.config.request_timeout,
                    cancel: cancel_rx,
                    cancelled: false,
                    tool_loop,
                    _done: TurnDoneGuard(done_tx),
                }
                .run(),
            );
            Ok(accepted)
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            let Ok(session) = self.session(&launch.external_session_id) else {
                return TurnReconcile::Unknown(format!(
                    "session {} is not resident (daemon restarted or terminated)",
                    launch.external_session_id
                ));
            };
            let state = session.state.lock().await;
            match state.accepted.iter().find(|(key, _)| key == intent_key) {
                Some((_, accepted)) => TurnReconcile::Accepted(accepted.clone()),
                None if session.is_uncertain(intent_key) => TurnReconcile::Unknown(
                    "the request may have reached the server before its response was lost".into(),
                ),
                None if state.evicted_intents || session.uncertain.lock().overflowed => {
                    TurnReconcile::Unknown(
                        "accepted-intent history was trimmed; cannot prove the intent never ran"
                            .into(),
                    )
                }
                None => TurnReconcile::NotExecuted,
            }
        })
    }

    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            if let Ok(session) = self.session(&launch.external_session_id) {
                // Waits for an in-flight deliver_turn so a cancel cannot slip in before its acceptance.
                let _accepting = session.state.lock().await;
                session.cancel_active(Some(attempt));
            }
            Ok(())
        })
    }

    fn attachments_readable(&self, _launch: &SessionLaunch) -> Result<(), String> {
        Err("this provider cannot open attachments".into())
    }

    fn probe<'a>(&'a self, target: &'a ProbeTarget) -> Io<'a, ProbeOutcome> {
        let account_key = target.account_key.as_str();
        Box::pin(async move {
            let deadline =
                tokio::time::Instant::now() + self.config.request_timeout.min(PROBE_TIMEOUT);
            if let Some(endpoint) = &target.endpoint {
                // The snapshot's endpoint is the one proven, through this adapter's TLS roots and URL policy.
                if self.tls_error.is_some() {
                    return ProbeOutcome::Unsupported;
                }
                return match local_v1_uri(&endpoint.url, "models") {
                    Ok(models) => self.probe_once(&models, deadline).await,
                    Err(_) => ProbeOutcome::Unsupported,
                };
            }
            let target = || self.probe_route(account_key);
            for _ in 0..PROBE_ROUNDS {
                let Some(before) = target() else {
                    return ProbeOutcome::Unsupported;
                };
                let outcome = self.probe_once(&before.0, deadline).await;
                // A route that moved (even A→B→A) while the probe ran makes its answer stale.
                if target().is_some_and(|now| now == before) {
                    return outcome;
                }
            }
            ProbeOutcome::Unreachable
        })
    }
}
