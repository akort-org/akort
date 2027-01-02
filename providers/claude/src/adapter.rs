use super::*;

impl ClaudeCli {
    async fn stop(
        &self,
        session: Arc<Session>,
        launch: &SessionLaunch,
    ) -> Result<TerminateOutcome, PoolError> {
        match &session.transport {
            SessionTransport::Direct { stdin, child } => {
                stdin.lock().await.take();
                let mut child = child.lock().await;
                let outcome = match tokio::time::timeout(self.config.eof_grace, child.wait()).await
                {
                    Ok(Ok(_)) => TerminateOutcome::NotRunning,
                    Ok(Err(error)) => {
                        return Err(PoolError::Signal(format!("claude: wait: {error}")));
                    }
                    Err(_) => {
                        let signalled = terminate_verified(self.host.as_ref(), launch)?;
                        if tokio::time::timeout(self.config.term_grace, child.wait())
                            .await
                            .is_err()
                        {
                            // The handle is unreaped, so its pid cannot have been reused.
                            tracing::warn!(session = %session.external_session_id, "claude ignored SIGTERM; killing");
                            child.kill().await.map_err(|error| {
                                PoolError::Signal(format!("claude: kill: {error}"))
                            })?;
                        }
                        signalled
                    }
                };
                drop(child);
                drain_io_tasks(&session, self.config.term_grace).await;
                Ok(outcome)
            }
            #[cfg(unix)]
            SessionTransport::Shim(shim) => self.stop_shim(&session, shim, launch).await,
        }
    }

    #[cfg(unix)]
    async fn stop_shim(
        &self,
        session: &Arc<Session>,
        shim: &Arc<ShimTransport>,
        launch: &SessionLaunch,
    ) -> Result<TerminateOutcome, PoolError> {
        let was_parked = shim.shutdown_if_parked();
        let mut exited_rx = shim.exited.subscribe();
        let mut broken = false;

        if shim
            .send_frame(&akort_shim::ClientFrame::CloseStdin)
            .await
            .is_err()
        {
            broken = true;
        }
        let mut observed_exit = if !broken {
            wait_shim_exit(&mut exited_rx, self.config.eof_grace).await
        } else {
            None
        };
        if !broken && observed_exit.is_none() {
            if shim
                .send_frame(&akort_shim::ClientFrame::Signal {
                    kind: akort_shim::SignalKind::Term,
                })
                .await
                .is_err()
            {
                broken = true;
            } else {
                observed_exit = wait_shim_exit(&mut exited_rx, self.config.term_grace).await;
            }
        }
        if !broken && observed_exit.is_none() {
            if shim
                .send_frame(&akort_shim::ClientFrame::AdminShutdown)
                .await
                .is_err()
            {
                broken = true;
            } else {
                observed_exit = wait_shim_exit(&mut exited_rx, self.config.term_grace).await;
            }
        }

        if let Some(ShimExit::Exited { seq, .. }) = observed_exit {
            // Unparked consumer tasks flush durably and send Ack; parked ones exited without acking.
            if was_parked {
                let _ = shim.send_frame(&akort_shim::ClientFrame::Ack { seq }).await;
            } else {
                drain_io_tasks(session, self.config.term_grace).await;
                let _ = shim.send_frame(&akort_shim::ClientFrame::Ack { seq }).await;
            }
        } else {
            if matches!(observed_exit, Some(ShimExit::Disconnected)) {
                broken = true;
            }
            session.abort_io_tasks();
        }

        let shim_exited = self.await_shim_process_exit(shim, launch).await;
        if !shim_exited && !broken {
            let _ = shim
                .send_frame(&akort_shim::ClientFrame::AdminShutdown)
                .await;
            if self.await_shim_process_exit(shim, launch).await {
                drain_io_tasks(session, self.config.term_grace).await;
                return Ok(TerminateOutcome::NotRunning);
            }
            broken = true;
        }
        if !shim_exited && broken {
            let fallback = terminate_verified(self.host.as_ref(), launch)?;
            if fallback == TerminateOutcome::NotRunning
                || self.await_shim_process_exit(shim, launch).await
            {
                drain_io_tasks(session, self.config.term_grace).await;
                return Ok(TerminateOutcome::NotRunning);
            }
            if let Some(child_mutex) = &shim.child {
                let mut child = child_mutex.lock().await;
                let _ = child.kill().await;
                let _ = child.wait().await;
                drain_io_tasks(session, self.config.term_grace).await;
                return Ok(TerminateOutcome::NotRunning);
            }
            drain_io_tasks(session, self.config.term_grace).await;
            return Ok(fallback);
        }
        drain_io_tasks(session, self.config.term_grace).await;
        Ok(TerminateOutcome::NotRunning)
    }

    #[cfg(unix)]
    async fn await_shim_process_exit(&self, shim: &ShimTransport, launch: &SessionLaunch) -> bool {
        if let Some(child_mutex) = &shim.child {
            let mut child = child_mutex.lock().await;
            return matches!(
                tokio::time::timeout(self.config.term_grace, child.wait()).await,
                Ok(Ok(_))
            );
        }
        if let (Some(pid), Some(start_identity)) = (launch.pid, launch.start_identity.as_ref()) {
            let proof = HostProof {
                host: self.host.clone(),
                pid,
                start_identity: start_identity.clone(),
                grace: self.config.term_grace,
            };
            return proof.exited().await;
        }
        false
    }
}

impl Observed for ClaudeCli {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        ClaudeCli::with_observer(self, observer)
    }
}

/// The provider path an account without its own route endpoint is probed on.
pub const CLAUDE_API_BASE: &str = "https://api.anthropic.com";

impl RuntimeAdapter for ClaudeCli {
    fn adapter_key(&self) -> &'static str {
        "claude"
    }

    fn probe<'a>(
        &'a self,
        target: &'a akort_providers::pool::ProbeTarget,
    ) -> Io<'a, akort_providers::pool::ProbeOutcome> {
        let base = match &target.endpoint {
            Some(endpoint) => endpoint.url.as_str(),
            None => CLAUDE_API_BASE,
        };
        Box::pin(akort_providers::probe::probe_base(base))
    }

    fn attachments_readable(&self, launch: &SessionLaunch) -> Result<(), String> {
        self.attachments_visible_to(launch)
    }

    fn launched_account(
        &self,
        launch: &SessionLaunch,
    ) -> Option<akort_providers::pool::AccountStamp> {
        self.launched(launch)?.account
    }

    fn replays_turn_output(&self) -> bool {
        true
    }

    fn records_launched_account(&self) -> bool {
        true
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::PerSessionSubprocess
    }

    /// Contained only while bubblewrap works now; `launch_contained` refuses a scope join it cannot honour.
    fn launch_contract(&self) -> akort_providers::pool::LaunchContract {
        match akort_daemon_containment::containment::probe_containment_available(
            &self.config.containment,
        ) {
            Ok(_) => akort_providers::pool::LaunchContract::Contained,
            Err(_) => akort_providers::pool::LaunchContract::Uncovered,
        }
    }

    fn reconnectable(&self) -> bool {
        #[cfg(unix)]
        {
            self.shim_config().is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn prepare<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some((_, state_dir)) = self.shim_config() {
                ensure_shims_dir(state_dir, "claude")?;
                let shim_id = akort_shim::ShimId::new();
                akort_shim::socket_path(state_dir, &shim_id)
                    .map_err(|err| PoolError::LaunchRefused(format!("claude: {err}")))?;
                return Ok(Prepared {
                    control_channel_uri: Some(akort_shim::shim_uri(&shim_id)),
                });
            }
            Ok(Prepared::default())
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move { self.launch(key, spec, binding, None).await })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.launch(key, spec, binding, Some(external_session_id))
                .await
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            #[cfg(not(unix))]
            {
                let _ = (key, binding);
                Err(ReattachRefused::NotReconnectable)
            }
            #[cfg(unix)]
            {
                let Some((_, state_dir)) = self.shim_config() else {
                    return Err(ReattachRefused::NotReconnectable);
                };
                let Some(uri) = binding.control_channel_uri.as_deref() else {
                    return Err(ReattachRefused::Mismatch);
                };
                let Ok(shim_id) = akort_shim::parse_shim_uri(uri) else {
                    return Err(ReattachRefused::Mismatch);
                };
                let Ok(socket) = akort_shim::socket_path(state_dir, &shim_id) else {
                    return Err(ReattachRefused::Mismatch);
                };
                let (client, welcome) = match tokio::time::timeout(
                    SHIM_CONNECT_TIMEOUT,
                    akort_shim::client::ShimClient::connect(&socket, &binding.session_bind_token),
                )
                .await
                {
                    Ok(Ok(connected)) => connected,
                    Ok(Err(akort_shim::ShimError::Io(io)))
                        if io.kind() == std::io::ErrorKind::NotFound =>
                    {
                        return Err(ReattachRefused::Absent);
                    }
                    Ok(Err(_)) | Err(_) => return Err(ReattachRefused::Mismatch),
                };
                if welcome.version != akort_shim::PROTOCOL_VERSION
                    || welcome.mode != akort_shim::StdioMode::Pipe
                    || !akort_shim::ct_eq_token(&welcome.bind_token, &binding.session_bind_token)
                    || welcome.label.is_empty()
                {
                    return Err(ReattachRefused::Mismatch);
                }
                let earlier = EarlierInput::of(&welcome);
                let external_session_id = welcome.label;
                let launch = SessionLaunch {
                    pid: Some(welcome.shim_pid),
                    start_identity: ProcfsHost::start_identity(welcome.shim_pid),
                    external_session_id: external_session_id.clone(),
                    control_channel_uri: binding.control_channel_uri.clone(),
                    session_bind_token: binding.session_bind_token.clone(),
                    process_group_token: own_process_group(welcome.shim_pid),
                };
                let session = build_shim_session(
                    key,
                    binding.session_gen,
                    external_session_id,
                    self.config.binary.clone(),
                    client,
                    None,
                    None,
                    ReaderGate::Parked,
                    earlier,
                    self.wiring(),
                );
                if let Some(previous) = self
                    .sessions
                    .lock()
                    .insert(binding.session_bind_token.clone(), session)
                {
                    previous.abort_io_tasks();
                }
                tracing::info!(
                    agent_id = %key.agent_id,
                    session = %launch.external_session_id,
                    shim_pid = welcome.shim_pid,
                    "claude session reattached via shim"
                );
                Ok(Reattached {
                    launch,
                    session_gen: binding.session_gen,
                })
            }
        })
    }

    /// Stdin EOF, then a verified SIGTERM after `eof_grace`; a launch this adapter does not own is only signalled.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let owned = self.sessions.lock().remove(&launch.session_bind_token);
            let outcome = match owned {
                Some(session) => {
                    session.permissions.retire();
                    self.stop(session, launch).await
                }
                None => terminate_verified(self.host.as_ref(), launch),
            };
            if matches!(
                outcome,
                Ok(TerminateOutcome::NotRunning | TerminateOutcome::Unbound)
            ) {
                self.forget_launch(launch);
            }
            outcome
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let line = user_message(turn, &session.message_id(&turn.attempt.intent_key));
            let attempt = turn.attempt.clone();
            // Detached so a dropped caller cannot leave a half-written line or an unrecorded delivery.
            tokio::spawn(async move {
                match &session.transport {
                    SessionTransport::Direct { stdin, .. } => {
                        let mut stdin = stdin.clone().lock_owned().await;
                        match session.enqueue(&attempt) {
                            Enqueued::Queued => {}
                            Enqueued::Delivered(accepted) => return Ok(accepted),
                            Enqueued::Unproven => {
                                return Err(session
                                    .unacknowledged(&attempt, "already written once")
                                    .await);
                            }
                            Enqueued::Closed => return Err(session.unwritten(&attempt).await),
                        }
                        let mut taken = 0;
                        let written = match stdin.as_mut() {
                            Some(pipe) => write_counted(pipe, &line, &mut taken).await,
                            None => Err(std::io::ErrorKind::BrokenPipe.into()),
                        };
                        match written {
                            Ok(()) => Ok(session.delivered(&attempt.intent_key)),
                            Err(_) if taken == 0 => Err(session.unwritten(&attempt).await),
                            Err(error) => Err(session
                                .unacknowledged(&attempt, &format!("stdin write: {error}"))
                                .await),
                        }
                    }
                    #[cfg(unix)]
                    SessionTransport::Shim(shim) => {
                        shim.arm();
                        let _stdin_guard = shim.stdin_lock.clone().lock_owned().await;
                        match session.enqueue(&attempt) {
                            Enqueued::Queued => {}
                            Enqueued::Delivered(accepted) => return Ok(accepted),
                            Enqueued::Unproven => {
                                return Err(session
                                    .unacknowledged(&attempt, "already written once")
                                    .await);
                            }
                            Enqueued::Closed => return Err(session.unwritten(&attempt).await),
                        }
                        let sent = shim.send_stdin(attempt.intent_key.clone(), line).await;
                        match sent {
                            Ok(_duplicate) => Ok(session.delivered(&attempt.intent_key)),
                            Err(unsent) if unsent.unwritten => {
                                Err(session.unwritten(&attempt).await)
                            }
                            // The exit may be reported before the ack of a write claude already read.
                            Err(unsent) => {
                                Err(session.unacknowledged(&attempt, &unsent.reason).await)
                            }
                        }
                    }
                }
            })
            .await
            .map_err(|error| PoolError::Launch(format!("claude: delivery task: {error}")))?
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
                    "claude session {} is not live in this daemon",
                    launch.external_session_id
                ));
            };
            let started = async { session.not_started().await.is_none() };
            {
                let book = session.book.lock();
                if let Some(accepted) = book.delivered.get(intent_key) {
                    return TurnReconcile::Accepted(accepted.clone());
                }
                if !book.unproven.contains(intent_key) {
                    return TurnReconcile::NotExecuted;
                }
            }
            match started.await {
                true => TurnReconcile::Unknown(
                    "claude may have read the message: its write was never acknowledged".into(),
                ),
                false => TurnReconcile::NotExecuted,
            }
        })
    }

    /// Sends a stream-json `interrupt` once the turn is the one claude is running; it settles `Cancelled`.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let running = {
                let mut book = session.book.lock();
                let Some(index) = book
                    .queue
                    .iter()
                    .position(|queued| queued.attempt == *attempt)
                else {
                    return Ok(());
                };
                book.queue[index].cancel_requested = true;
                index == 0
            };
            if running {
                send_interrupt(&session).await?;
            }
            Ok(())
        })
    }

    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        _provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            #[cfg(not(unix))]
            let _ = attempt;
            let session = self.session(launch)?;
            match &session.transport {
                SessionTransport::Direct { .. } => Err(PoolError::Unsupported("resume_tracking")),
                #[cfg(unix)]
                SessionTransport::Shim(shim) => {
                    {
                        let mut book = session.book.lock();
                        if !book.delivered.contains_key(&attempt.intent_key) {
                            return Err(PoolError::TurnRejected(format!(
                                "claude: attempt {} was not delivered to session {}",
                                attempt.intent_key, session.external_session_id
                            )));
                        }
                        if let Some(reason) = &book.closed {
                            return Err(PoolError::Launch(format!(
                                "claude: session closed: {reason}"
                            )));
                        }
                        if !book
                            .queue
                            .iter()
                            .any(|queued| queued.attempt.intent_key == attempt.intent_key)
                        {
                            book.queue.push_front(Queued {
                                attempt: attempt.clone(),
                                cancel_requested: false,
                                evidence: Evidence::default(),
                                reported_models: Vec::new(),
                                tools: ToolCalls::resumed(),
                            });
                        }
                    }
                    let shim = shim.clone();
                    // Detached so a dropped caller cannot leave the turn tracked and its reader parked.
                    tokio::spawn(async move {
                        recover(&session).await;
                        shim.arm();
                    })
                    .await
                    .map_err(|error| PoolError::Launch(format!("claude: recovery task: {error}")))
                }
            }
        })
    }
}
