use super::models::session_model;
use super::*;

pub(super) async fn pump_events(
    shared: Arc<Shared>,
    uri: String,
    stream: u64,
    mut response: http::Response<Incoming>,
) {
    let mut sse = SseDecoder::default();
    while let Some(Ok(frame)) = response.body_mut().frame().await {
        let Ok(data) = frame.into_data() else {
            continue;
        };
        for payload in sse.push(&data) {
            shared.dispatch(stream, &payload).await;
        }
    }
    shared.stream_lost(&uri, stream).await;
}

pub(super) fn launch_directory(spec: &LaunchSpec) -> Result<String, PoolError> {
    if !spec.cwd.is_absolute() || !spec.cwd.is_dir() {
        return Err(PoolError::LaunchRefused(format!(
            "opencode session directory {:?} must be an existing absolute directory",
            spec.cwd
        )));
    }
    spec.cwd
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| PoolError::LaunchRefused("session directory is not UTF-8".into()))
}

/// The committed transcript a replacement session never saw, as a preamble to the turn text.
fn replay_preamble(replay: &HandoffReplay) -> String {
    let mut text = format!(
        "[Earlier conversation (transcript {}..={}) you have not seen]\n",
        replay.covered_from, replay.covered_to
    );
    if let Some(summary) = &replay.summary {
        text.push_str(&format!("Summary: {summary}\n"));
    }
    for message in &replay.messages {
        text.push_str(&format!("[{}] {}\n", message.role, message.text));
    }
    text.push_str("[End of earlier conversation]\n\n");
    text
}

impl Observed for OpenCodeServe {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        OpenCodeServe::with_observer(self, observer)
    }
}

impl RuntimeAdapter for OpenCodeServe {
    fn adapter_key(&self) -> &'static str {
        "opencode"
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::Multiplexed
    }

    /// Ensures the reconnectable host; its URI is persisted before any session RPC.
    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            self.retire_leftovers(&key.account_key).await;
            let slot_lock = self.slot_lock(&self.host_slot(key));
            let _guard = slot_lock.lock().await;
            let instance = self.host_for_launch(key, spec).await?;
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
        Box::pin(async move {
            let launched = async {
                let directory = launch_directory(spec)?;
                let model = session_model(spec, &Value::Null)?;
                let mcp = self.mcp_server(key, spec)?;
                let instance = self.bound_host(key, spec, binding).await?;
                instance.handle.admits(&directory)?;
                self.launcher()
                    .record_effort(&instance.handle, binding, spec.effort.as_deref())?;
                self.ensure_stream(&instance).await?;
                let host = &instance.handle;
                host.ensure_rules(&directory, spec.role()).await?;
                if let Some(server) = &mcp {
                    host.register_mcp(&directory, server).await?;
                }
                let mut body = json!({
                    "id": session_id_for(binding),
                    "agent": SESSION_AGENT,
                    "title": session_title(&key.agent_id, binding),
                    "metadata": { "akort": akort_tag(&key.agent_id, binding) },
                    "location": { "directory": directory },
                });
                if let Some(model) = model {
                    body["model"] = model;
                }
                let created = instance
                    .handle
                    .call(Method::POST, "/api/session", Some(&body))
                    .await?
                    .launch_ok("create session")?;
                let session = &created["data"];
                if !tag_matches(session, binding) {
                    return Err(PoolError::BindingMismatch(
                        "host returned a session not tagged with this binding".into(),
                    ));
                }
                instance.handle.ensure_ours(session).await?;
                let external_session_id = session["id"]
                    .as_str()
                    .ok_or_else(|| PoolError::Launch("created session has no id".into()))?;
                let launch = self.register(
                    key,
                    binding,
                    instance,
                    external_session_id,
                    Permissions::opened(),
                );
                binding.check(RuntimeClass::Multiplexed, &launch)?;
                Ok(launch)
            };
            let launched = launched.await;
            self.settle_launch(key, binding, launched).await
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
            let launched = async {
                let directory = launch_directory(spec)?;
                let mcp = self.mcp_server(key, spec)?;
                let instance = self.bound_host(key, spec, binding).await?;
                instance.handle.admits(&directory)?;
                self.ensure_stream(&instance).await?;
                let host = &instance.handle;
                host.ensure_rules(&directory, spec.role()).await?;
                let session = host.session(external_session_id).await?.ok_or_else(|| {
                    PoolError::LaunchRefused(format!("host has no session {external_session_id}"))
                })?;
                if session["location"]["directory"] != directory.as_str() {
                    return Err(PoolError::LaunchRefused(format!(
                        "session {external_session_id} lives in {} not {directory}",
                        session["location"]["directory"]
                    )));
                }
                host.ensure_resting(external_session_id).await?;
                let mut session = host.take_up(external_session_id, session).await?;
                if let Some(server) = &mcp {
                    host.register_mcp(&directory, server).await?;
                }
                let model = session_model(spec, &session["model"])?;
                self.launcher()
                    .record_effort(host, binding, spec.effort.as_deref())?;
                if let Some(model) = model.filter(|model| *model != session["model"]) {
                    host.call(
                        Method::POST,
                        &format!("/api/session/{external_session_id}/model"),
                        Some(&json!({ "model": model })),
                    )
                    .await?
                    .launch_ok("set session model")?;
                }
                let mut metadata = match session["metadata"].take() {
                    Value::Object(map) => map,
                    _ => serde_json::Map::new(),
                };
                metadata.insert("akort".into(), akort_tag(&key.agent_id, binding));
                let patch = json!({
                    "title": session_title(&key.agent_id, binding),
                    "metadata": metadata,
                });
                host.call(
                    Method::PATCH,
                    &format!("/api/session/{external_session_id}"),
                    Some(&patch),
                )
                .await?
                .launch_ok("tag session")?;
                let launch = self.register(
                    key,
                    binding,
                    instance,
                    external_session_id,
                    Permissions::opened(),
                );
                let slot = self.slot(external_session_id)?;
                self.shared.reconcile(external_session_id, &slot);
                binding.check(RuntimeClass::Multiplexed, &launch)?;
                Ok(launch)
            };
            let launched = launched.await;
            self.settle_launch(key, binding, launched).await
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            let slot = self.host_slot(key);
            let slot_lock = self.slot_lock(&slot);
            let _guard = slot_lock.lock().await;
            let launcher = self.launcher();
            if let Some(uri) = binding.control_channel_uri.as_deref() {
                let agent_id = launcher
                    .backend
                    .uses_contained_launch()
                    .then_some(key.agent_id.as_str());
                if !launcher.owned_by(uri, &key.account_key, agent_id) {
                    return Err(ReattachRefused::Mismatch);
                }
                // A host that was stopped since no longer answers, but its records still do.
                if launcher.recorded_host(uri).is_ok_and(|(dir, _)| {
                    launcher.recorded_unbind(&dir, |held| {
                        SessionBinding::from(held.clone()) == *binding
                    })
                }) {
                    return Err(ReattachRefused::Absent);
                }
                launcher.verify_reattach_homes(uri, key)?;
            }
            let target = self.supervisor.reattach(&slot, binding).await?;
            let session_id = &target.external_session_id;
            self.verify_session(&target.instance.handle, binding, session_id)
                .await?;
            self.ensure_stream(&target.instance)
                .await
                .map_err(|_| ReattachRefused::Mismatch)?;
            let launch = self.register(
                key,
                binding,
                target.instance,
                session_id,
                Permissions::reattached(),
            );
            let slot = self
                .slot(session_id)
                .map_err(|_| ReattachRefused::Mismatch)?;
            self.shared.reconcile(session_id, &slot);
            Ok(Reattached {
                launch,
                session_gen: binding.session_gen,
            })
        })
    }

    /// Unbinds the session and interrupts its turn; a host that served only this agent, or holds an OAuth lease, stops with its last session.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let maybe_slot = self
                .shared
                .sessions
                .lock()
                .get(&launch.external_session_id)
                .cloned();
            let Some(slot) = maybe_slot else {
                return self.terminate_unattached(launch).await;
            };
            let slot_lock = self.slot_lock(&slot.host_slot);
            let _guard = slot_lock.lock().await;
            if let Some(effect) = slot.settle_now(TurnOutcome::Cancelled) {
                let path = format!("/api/session/{}/interrupt", launch.external_session_id);
                if let Err(err) = slot.host.handle.call(Method::POST, &path, None).await {
                    tracing::warn!(%err, "could not interrupt a terminated opencode session");
                }
                self.shared.report(&slot.agent_id, effect).await;
            }
            let unbound = self
                .supervisor
                .unbind(&slot.host_slot, &slot.binding, &launch.external_session_id)
                .await?;
            if !unbound {
                return Err(PoolError::BindingMismatch(format!(
                    "opencode: no host proof that binding {} is gone",
                    slot.binding.session_bind_token
                )));
            }
            self.shared
                .sessions
                .lock()
                .remove(&launch.external_session_id);
            slot.permissions.retire();
            let (uri, oauth) = (
                &slot.host.control_channel_uri,
                slot.host.handle.oauth_lease.is_some(),
            );
            Ok(self.after_unbind(&slot.host_slot, uri, oauth).await)
        })
    }

    fn attachments_readable(&self, launch: &SessionLaunch) -> Result<(), String> {
        self.launcher().attachments_visible_to(launch)
    }

    fn launched_account(&self, launch: &SessionLaunch) -> Option<AccountStamp> {
        self.launcher().account_of(launch)
    }

    fn replays_turn_output(&self) -> bool {
        false
    }

    fn records_launched_account(&self) -> bool {
        true
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let (slot, host) = self.host_for(launch).await?;
            let _delivering = slot.delivering.lock().await;
            let intent_key = &turn.attempt.intent_key;
            if let Some(accepted) = slot.accepted(intent_key) {
                return Ok(accepted);
            }
            let session_id = &launch.external_session_id;
            let message_id = message_id_for(session_id, intent_key);
            let accepted = TurnAccepted {
                runtime_ack_id: message_id.clone(),
            };
            if host.holds_message(session_id, &message_id).await? {
                slot.remember(intent_key, &accepted);
                return Ok(accepted);
            }
            {
                let mut state = slot.turn.lock();
                if let Some(active) = &state.active {
                    return Err(PoolError::Launch(format!(
                        "session busy: turn {} is still running",
                        active.attempt.turn_id
                    )));
                }
                state.active = Some(ActiveTurn {
                    attempt: turn.attempt.clone(),
                    message_id: message_id.clone(),
                    delivered: false,
                    speculative: false,
                    stream: None,
                });
            }
            let delivered = async {
                self.ensure_stream(&slot.host).await?;
                if let Some(session) = host.session(session_id).await? {
                    host.take_up(session_id, session).await?;
                }
                if slot.permissions.decide() {
                    self.shared.reconcile(session_id, &slot);
                }
                let text = match &turn.replay {
                    Some(replay) => format!("{}{}", replay_preamble(replay), turn.text),
                    None => turn.text.clone(),
                };
                let body = json!({
                    "id": message_id,
                    "text": text,
                    "metadata": { "akort": {
                        "intent_key": intent_key,
                        "turn_id": turn.attempt.turn_id,
                        "turn_generation": turn.attempt.turn_generation,
                    }},
                });
                host.call(
                    Method::POST,
                    &format!("/api/session/{session_id}/prompt"),
                    Some(&body),
                )
                .await?
                .turn_ok("prompt")
            };
            if let Err(err) = delivered.await {
                let mut state = slot.turn.lock();
                if state
                    .active
                    .as_ref()
                    .is_some_and(|active| active.attempt == turn.attempt)
                {
                    state.active = None;
                }
                return Err(err);
            }
            slot.remember(intent_key, &accepted);
            Ok(accepted)
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            let (slot, host) = match self.host_for(launch).await {
                Ok(found) => found,
                Err(err) => return TurnReconcile::Unknown(err.to_string()),
            };
            if let Some(accepted) = slot.accepted(intent_key) {
                return TurnReconcile::Accepted(accepted);
            }
            let message_id = message_id_for(&launch.external_session_id, intent_key);
            match host
                .holds_message(&launch.external_session_id, &message_id)
                .await
            {
                Ok(true) => TurnReconcile::Accepted(TurnAccepted {
                    runtime_ack_id: message_id,
                }),
                Ok(false) => TurnReconcile::NotExecuted,
                Err(err) => TurnReconcile::Unknown(err.to_string()),
            }
        })
    }

    /// Drops the prompt if still queued, else interrupts; `session.execution.interrupted` then settles it.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let (slot, host) = self.host_for(launch).await?;
            let _delivering = slot.delivering.lock().await;
            let Some((message_id, delivered)) = slot
                .turn
                .lock()
                .active
                .as_ref()
                .filter(|active| active.attempt == *attempt)
                .map(|active| (active.message_id.clone(), active.delivered))
            else {
                return Ok(());
            };
            let session_id = &launch.external_session_id;
            if !delivered {
                let dropped = host
                    .call(
                        Method::DELETE,
                        &format!("/api/session/{session_id}/inbox/{message_id}"),
                        None,
                    )
                    .await?;
                if dropped.status.is_success() {
                    if let Some(effect) = slot.settle_now(TurnOutcome::Cancelled) {
                        self.shared.report(&slot.agent_id, effect).await;
                    }
                    return Ok(());
                }
            }
            host.call(
                Method::POST,
                &format!("/api/session/{session_id}/interrupt"),
                None,
            )
            .await?
            .turn_ok("interrupt")?;
            Ok(())
        })
    }

    /// The message id is the provider's identity of the turn, known once this adapter has accepted the attempt.
    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move {
            let slot = self.slot(&launch.external_session_id).ok()?;
            slot.accepted(&attempt.intent_key)
                .map(|accepted| accepted.runtime_ack_id)
        })
    }

    /// Re-adopts a prompt the host proves is queued or in its running turn, bound to the event stream generation it was proven on, or settles one its idle marker closed. Until proven the turn is speculative and reports nothing; a stream lost meanwhile discards it and the call is refused.
    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session_id = &launch.external_session_id;
            let message_id = message_id_for(session_id, &attempt.intent_key);
            if provider_turn_id != Some(message_id.as_str()) {
                return Err(PoolError::BindingMismatch(
                    "opencode: the provider turn id does not name this attempt".into(),
                ));
            }
            let (slot, host) = self.host_for(launch).await?;
            let _delivering = slot.delivering.lock().await;
            let already_accepted = slot.accepted(&attempt.intent_key).is_some();
            let unproven = |what: &str| PoolError::Launch(format!("opencode: {what}"));
            let uri = &slot.host.control_channel_uri;
            let stream = self.shared.live_streams.lock().get(uri).copied();
            {
                let mut state = slot.turn.lock();
                match &state.active {
                    Some(active)
                        if active.attempt == *attempt
                            && active.message_id == message_id
                            && !active.speculative =>
                    {
                        return Ok(());
                    }
                    Some(_) => {
                        return Err(PoolError::BindingMismatch(format!(
                            "opencode: another turn is already tracked for {session_id}"
                        )));
                    }
                    None if already_accepted => return Ok(()),
                    None => {
                        let Some(stream) = stream else {
                            return Err(unproven("the event stream is not attached to this host"));
                        };
                        state.active = Some(ActiveTurn {
                            attempt: attempt.clone(),
                            message_id: message_id.clone(),
                            delivered: false,
                            speculative: true,
                            stream: Some(stream),
                        });
                    }
                }
            }
            let stream = stream.expect("a speculative turn is only installed on a live stream");
            let still_ours = |turn: &TurnState| {
                turn.active
                    .as_ref()
                    .is_some_and(|active| active.attempt == *attempt)
            };
            let adopted: Result<PromptState, PoolError> = async {
                let mut last = None;
                for _ in 0..ADOPTION_PROBES {
                    match host.prompt_state(session_id, &message_id).await? {
                        PromptState::Absent => {
                            return Err(PoolError::TurnRejected(format!(
                                "opencode: the host holds no prompt {message_id}"
                            )));
                        }
                        PromptState::Open { active: false } => {
                            return Err(unproven(
                                "the host shows no execution running the open turn",
                            ));
                        }
                        state => last = Some(state),
                    }
                }
                let last = last.expect("at least one probe ran");
                // The one promotion step: nothing was reported before it, and it only happens on the stream generation every probe ran against.
                let delivered = !matches!(last, PromptState::Queued);
                let promoted = self
                    .shared
                    .promote(&slot, attempt, stream, delivered, || {});
                match promoted {
                    true => Ok(last),
                    false => Err(unproven(
                        "the event stream was lost while the turn was being adopted",
                    )),
                }
            }
            .await;
            match adopted {
                Ok(last) => {
                    slot.remember(
                        &attempt.intent_key,
                        &TurnAccepted {
                            runtime_ack_id: message_id,
                        },
                    );
                    // Events between the last probe and promotion were not heard, so one more look settles what they would have.
                    let confirmed = host
                        .prompt_state(session_id, &message_id_for(session_id, &attempt.intent_key))
                        .await
                        .ok();
                    if matches!(
                        confirmed,
                        Some(PromptState::Open { .. } | PromptState::Closed(_))
                    ) && let Some(active) = slot.turn.lock().active.as_mut()
                    {
                        active.delivered = true;
                    }
                    let closing = match (last, confirmed) {
                        (PromptState::Closed(marker), _)
                        | (_, Some(PromptState::Closed(marker))) => Some(marker),
                        _ => None,
                    };
                    if let Some(marker) = closing
                        && let Some(effect) =
                            slot.settle_attempt(attempt, marker.outcome, marker.signal)
                    {
                        self.shared.report(&slot.agent_id, effect).await;
                    }
                    self.shared.reconcile(session_id, &slot);
                    Ok(())
                }
                Err(error) => {
                    let mut state = slot.turn.lock();
                    if still_ours(&state) {
                        state.active = None;
                    }
                    Err(error)
                }
            }
        })
    }

    /// Drops a prompt only while the host proves it still queued, and calls one terminal only when its own idle marker exists. opencode has no prompt-scoped interrupt, so a running prompt is `Unknown` rather than risk interrupting a successor.
    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let session_id = &launch.external_session_id;
            if provider_turn_id != message_id_for(session_id, &attempt.intent_key) {
                return CancelOutcome::Unknown;
            }
            let Ok((slot, host)) = self.host_for(launch).await else {
                return CancelOutcome::Unknown;
            };
            let _delivering = slot.delivering.lock().await;
            match host.prompt_state(session_id, provider_turn_id).await {
                Ok(PromptState::Closed(_)) => CancelOutcome::AlreadyTerminal,
                Ok(PromptState::Queued) => {
                    // Dropping an item the host already delivered is a no-op that still succeeds, so only a re-read proves it.
                    let path = format!("/api/session/{session_id}/inbox/{provider_turn_id}");
                    let dropped = host.call(Method::DELETE, &path, None).await;
                    if !dropped.is_ok_and(|dropped| dropped.status.is_success()) {
                        return CancelOutcome::Unknown;
                    }
                    match host.prompt_state(session_id, provider_turn_id).await {
                        Ok(PromptState::Absent) => {
                            if let Some(effect) =
                                slot.settle_attempt(attempt, TurnOutcome::Cancelled, None)
                            {
                                self.shared.report(&slot.agent_id, effect).await;
                            }
                            CancelOutcome::Cancelled
                        }
                        Ok(PromptState::Closed(_)) => CancelOutcome::AlreadyTerminal,
                        _ => CancelOutcome::Unknown,
                    }
                }
                _ => CancelOutcome::Unknown,
            }
        })
    }
}

/// The agent of OpenCode that every session of ours runs as.
pub(crate) const SESSION_AGENT: &str = "build";

/// What an agent may use. A tool that is not named here is off, also one that a later OpenCode brings.
pub(crate) const OPENCODE_TOOLS: &[&str] = &[
    "read",
    "glob",
    "grep",
    "shell",
    "webfetch",
    "websearch",
    "skill",
];
/// OpenCode has one rule for `edit`, `write` and `patch`.
pub(crate) const OPENCODE_WRITE_TOOLS: &[&str] = &["edit"];

/// The rules [`SESSION_AGENT`] runs under, in order: the last one that fits decides. A change needs a new [`HOST_ISOLATION_VERSION`].
pub fn opencode_rules(role: Option<CanonicalRole>) -> Vec<Value> {
    let rule = |action: &str, resource: &str, effect: &str| json!({ "action": action, "resource": resource, "effect": effect });
    let read_only = role.is_some_and(role_is_read_only);
    let writes = OPENCODE_WRITE_TOOLS.iter().filter(|_| !read_only);
    let mut rules = vec![rule("*", "*", "deny")];
    for tool in OPENCODE_TOOLS.iter().chain(writes) {
        rules.push(rule(tool, "*", "allow"));
    }
    rules.extend([
        // By name, not origin: another server's `akort_…` tool passes too, but a repository's plugins run inside OpenCode anyway, and there the sandbox is the border.
        rule(&format!("{MCP_SERVER_NAME}_*"), "*", "allow"),
        // The sandbox decides on paths outside the worktree. The rest is OpenCode's own, which the first rule takes away.
        rule("external_directory", "*", "allow"),
        rule("read", "*.env", "ask"),
        rule("read", "*.env.*", "ask"),
        rule("read", "*.env.example", "allow"),
    ]);
    rules
}
