use super::*;

/// A generic ACP runtime; [`AntigravityAcp`] is its `antigravity` registration.
pub struct AcpRuntime {
    pub(super) supervisor: SharedHostSupervisor<AcpLauncher>,
    /// Live hosts by control channel URI, whichever supervisor slot owns them.
    hosts: Mutex<HashMap<String, Arc<AcpHost>>>,
    /// Whether agents of an account share a host: learned from the first handshake, never where launches are placed.
    multiplex: Mutex<Option<bool>>,
}

pub type AntigravityAcp = AcpRuntime;

impl AcpRuntime {
    pub fn new(host: Arc<dyn ProcessHost>, config: AcpConfig) -> Self {
        Self::build(
            host,
            config,
            None,
            ContainmentPolicy::new(),
            Wiring::default(),
        )
    }

    /// Launches every host on its account's verified home; `config.binary` is not used.
    pub fn managed(host: Arc<dyn ProcessHost>, config: AcpConfig, launch: ManagedLaunch) -> Self {
        let containment = ContainmentPolicy::new();
        Self::build(host, config, Some(launch), containment, Wiring::default())
    }

    fn build(
        process_host: Arc<dyn ProcessHost>,
        config: AcpConfig,
        managed: Option<ManagedLaunch>,
        containment: ContainmentPolicy,
        wiring: Wiring,
    ) -> Self {
        let multiplex = containment.places_launches().then_some(false);
        Self {
            supervisor: SharedHostSupervisor::new(AcpLauncher {
                config,
                process_host,
                wiring,
                starts: Mutex::new(BTreeMap::new()),
                managed: managed.map(ManagedHosts::new),
                containment,
            }),
            hosts: Mutex::new(HashMap::new()),
            multiplex: Mutex::new(multiplex),
        }
    }

    /// Where `policy` places launches, every agent gets a host of its own in its project's memory group.
    pub fn placed_by(self, policy: &ContainmentPolicy) -> Self {
        let wiring = self.supervisor.launcher().wiring.clone();
        self.rebuilt(policy.clone(), wiring)
    }

    pub fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        let mut wiring = self.supervisor.launcher().wiring.clone();
        wiring.observer = Some(observer);
        self.rewired(wiring)
    }

    /// Without a broker, every permission ask is rejected.
    pub fn with_permissions(self, permissions: Arc<dyn PermissionBroker>) -> Self {
        let mut wiring = self.supervisor.launcher().wiring.clone();
        wiring.permissions = Some(permissions);
        self.rewired(wiring)
    }

    fn rewired(self, wiring: Wiring) -> Self {
        let containment = self.supervisor.launcher().containment.clone();
        self.rebuilt(containment, wiring)
    }

    fn rebuilt(self, containment: ContainmentPolicy, wiring: Wiring) -> Self {
        let launcher = self.supervisor.launcher();
        Self::build(
            launcher.process_host.clone(),
            launcher.config.clone(),
            launcher.managed.as_ref().map(ManagedHosts::launch).cloned(),
            containment,
            wiring,
        )
    }

    /// The sink its event stream reports turn events to.
    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.supervisor.launcher().wiring.observer.as_ref()
    }

    /// Whom its sessions ask before a tool call runs.
    pub fn permissions(&self) -> Option<&Arc<dyn PermissionBroker>> {
        self.supervisor.launcher().wiring.permissions.as_ref()
    }

    fn config(&self) -> &AcpConfig {
        &self.supervisor.launcher().config
    }

    /// The account's shared slot probes an unknown binary; once it is known not to multiplex, each session gets its own.
    fn slot_for(&self, key: &SessionKey) -> String {
        match *self.multiplex.lock() {
            Some(false) => session_slot(key),
            _ => shared_slot(&key.account_key),
        }
    }

    /// The supervisor slot named by a host URI, only if it is one `key` may own.
    pub(super) fn slot_of(&self, key: &SessionKey, uri: &str) -> Option<String> {
        let slot = self.supervisor.launcher().host_folder(uri).ok()?.slot;
        (slot == shared_slot(&key.account_key) || slot == session_slot(key)).then_some(slot)
    }

    fn host(&self, uri: Option<&str>) -> Result<Arc<AcpHost>, PoolError> {
        uri.and_then(|uri| self.hosts.lock().get(uri).cloned())
            .ok_or_else(|| PoolError::BindingMismatch("acp: binding names no live host".into()))
    }

    fn session_of(
        &self,
        launch: &SessionLaunch,
    ) -> Result<(Arc<AcpHost>, Arc<AcpSession>), PoolError> {
        let host = self.host(launch.control_channel_uri.as_deref())?;
        if let Some(reason) = host.conn.closed.lock().clone() {
            return Err(PoolError::Launch(format!("acp: host closed: {reason}")));
        }
        let session = host
            .conn
            .session(&launch.external_session_id)
            .ok_or_else(|| {
                PoolError::TurnRejected(format!(
                    "acp: session {} is not live in this daemon",
                    launch.external_session_id
                ))
            })?;
        Ok((host, session))
    }

    /// Starts routing `external_session_id`; its model is the reader's, recorded in wire order.
    fn register(
        &self,
        host: &AcpHost,
        agent_id: &str,
        external_session_id: &str,
        session_gen: i64,
        identity: SampleSession,
    ) {
        let mut sessions = host.conn.sessions.lock();
        if sessions.contains_key(external_session_id) {
            return;
        }
        let (session, rx) = AcpSession::new(agent_id, external_session_id, session_gen, identity);
        sessions.insert(external_session_id.to_owned(), session.clone());
        host.tasks
            .lock()
            .push(tokio::spawn(pump(host.conn.clone(), session, rx)));
    }

    fn session_params(&self, key: &SessionKey, spec: &LaunchSpec) -> Result<Value, PoolError> {
        if !spec.cwd.is_absolute() {
            return Err(PoolError::LaunchRefused(format!(
                "acp: session cwd {} is not absolute",
                spec.cwd.display()
            )));
        }
        let config = self.config();
        let mcp_servers = match &config.mcp_bridge {
            None => json!([]),
            Some(bridge) => {
                let refused = |reason: &str| {
                    PoolError::LaunchRefused(format!("acp: {reason}; refusing an MCP-less session"))
                };
                let endpoint = match spec
                    .env
                    .get(ENV_MCP_SOCK)
                    .map(|endpoint| endpoint.trim())
                    .filter(|endpoint| !endpoint.is_empty())
                {
                    Some(endpoint) => endpoint.to_owned(),
                    None => {
                        let state_dir = config
                            .state_dir
                            .as_deref()
                            .ok_or_else(|| refused("no MCP endpoint and no daemon state_dir"))?;
                        agent_mcp_endpoint(state_dir, &key.agent_id)
                            .map_err(|error| refused(&error.to_string()))?
                    }
                };
                let bearer = spec
                    .env
                    .get(ENV_AGENT_TOKEN)
                    .map(|bearer| bearer.trim())
                    .filter(|bearer| !bearer.is_empty())
                    .ok_or_else(|| refused("launch carries no agent bearer"))?;
                let mut args = bridge.args.clone();
                args.push(endpoint);
                json!([{
                    "name": "akort",
                    "command": bridge.command,
                    "args": args,
                    "env": [{ "name": ENV_AGENT_TOKEN, "value": bearer }],
                }])
            }
        };
        Ok(json!({ "cwd": spec.cwd, "mcpServers": mcp_servers }))
    }

    /// The slot's host, replaced first if it was started on other folders than `spec` names now.
    async fn ensure_fitting(
        &self,
        slot: &str,
        spec: &LaunchSpec,
    ) -> Result<Arc<HostInstance<Arc<AcpHost>>>, PoolError> {
        let mut instance = self.supervisor.ensure(slot).await?;
        if instance.handle.record.launch.older_login(spec) {
            let uri = &instance.control_channel_uri;
            let retired = self.supervisor.retire_if_idle(slot, uri).await?;
            if retired == Retired::Busy {
                tracing::warn!(
                    code = "antigravity_host_on_older_login",
                    slot,
                    uri,
                    "acp: joining a host started under an older login, because it still has open sessions"
                );
            } else {
                self.hosts.lock().remove(uri);
                tracing::info!(
                    slot,
                    uri,
                    ?retired,
                    "acp: replacing an idle host started under an older login"
                );
                instance = self.supervisor.ensure(slot).await?;
            }
        }
        let Some(reason) = instance.handle.record.launch.stale_for(spec)? else {
            return Ok(instance);
        };
        let uri = &instance.control_channel_uri;
        let retired = self.supervisor.retire_if_idle(slot, uri).await?;
        if retired == Retired::Busy {
            return Err(PoolError::LaunchRefused(format!(
                "acp: this agent's host still has an open session and does not fit this launch: {reason}"
            )));
        }
        self.hosts.lock().remove(uri);
        tracing::info!(slot, uri, reason, ?retired, "acp: replacing an idle host");
        let instance = self.supervisor.ensure(slot).await?;
        match instance.handle.record.launch.stale_for(spec)? {
            None => Ok(instance),
            Some(reason) => Err(PoolError::Launch(format!(
                "acp: the agent's folders changed while its host was replaced: {reason}"
            ))),
        }
    }

    async fn reserve(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
    ) -> Result<Arc<AcpHost>, PoolError> {
        let host = self.host(binding.control_channel_uri.as_deref())?;
        let slot = self.slot_of(key, &host.uri()).ok_or_else(|| {
            PoolError::BindingMismatch("acp: host belongs to another session".into())
        })?;
        if !host.capabilities().multiplex_sessions {
            let held = host.conn.read_bindings()?;
            if held.iter().any(|record| {
                record.external_session_id.is_some()
                    && record.session_bind_token != binding.session_bind_token
            }) {
                return Err(PoolError::BindingMismatch(
                    "acp: a single-session host already holds a session".into(),
                ));
            }
        }
        self.supervisor
            .reserve_binding(&slot, binding, &spec.ticket)
            .await?;
        Ok(host)
    }
}

impl AcpRuntime {
    /// After an unbind: an idle host that no later launch joins would hold its memory for nothing.
    async fn end_unjoinable(&self, slot: &str, host: &AcpHost) -> TerminateOutcome {
        let places = self.supervisor.launcher().containment.places_launches();
        if host.record.launch.is_shared() && !places {
            return TerminateOutcome::Unbound;
        }
        let uri = host.uri();
        match self.supervisor.retire_if_idle(slot, &uri).await {
            Ok(Retired::Stopped) => {
                self.hosts.lock().remove(&uri);
                TerminateOutcome::NotRunning
            }
            Ok(Retired::Busy | Retired::NotCurrent) => TerminateOutcome::Unbound,
            Err(error) => {
                tracing::warn!(code = "antigravity_idle_host_not_stopped", slot, uri, %error, "acp: the session is over, but its host may still run");
                TerminateOutcome::Unbound
            }
        }
    }
}

impl Observed for AcpRuntime {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        AcpRuntime::with_observer(self, observer)
    }
}

impl RuntimeAdapter for AcpRuntime {
    fn adapter_key(&self) -> &'static str {
        self.config().adapter_key
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::Multiplexed
    }

    /// Ensures the session's reconnectable host; its URI is persisted before any session RPC.
    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            let slot = self.slot_for(key);
            if let Some(managed) = &self.supervisor.launcher().managed {
                managed.admit(&slot, self.config(), key, spec)?;
            }
            let next = match slot == shared_slot(&key.account_key) {
                true => {
                    // Joining counts as a launch too: this agent's session runs outside every memory group.
                    self.supervisor.launcher().place(&key.agent_id)?;
                    NextStart::Account(spec.account)
                }
                false => NextStart::Agent {
                    agent_id: key.agent_id.clone(),
                    spec: Box::new(spec.clone()),
                },
            };
            let starts = &self.supervisor.launcher().starts;
            starts.lock().insert(slot.clone(), next);
            let instance = self.ensure_fitting(&slot, spec).await?;
            let host = instance.handle.clone();
            host.cancel_earlier_prompts(self.config().cancel_deadline)
                .await?;
            self.multiplex
                .lock()
                .get_or_insert(host.capabilities().multiplex_sessions);
            self.hosts
                .lock()
                .insert(instance.control_channel_uri.clone(), host);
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
            let mut params = self.session_params(key, spec)?;
            let host = self.reserve(key, spec, binding).await?;
            let token = &binding.session_bind_token;
            params["_meta"] = json!({ META_BIND_TOKEN: token });
            let result = host
                .conn
                .request(
                    request_id("new", token),
                    Call::SessionNew,
                    "session/new",
                    params,
                    self.config().request_timeout,
                )
                .await?;
            let external = result["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    PoolError::Launch("acp: session/new returned no sessionId".into())
                })?;
            host.conn.accept_binding(token, external)?;
            self.register(
                &host,
                &key.agent_id,
                external,
                binding.session_gen,
                key.sample_session(binding.session_gen),
            );
            Ok(in_process_launch(external.to_owned(), binding))
        })
    }

    /// Native `session/load` when negotiated; otherwise refuses before any RPC so the daemon replays a handoff.
    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let host = self.host(binding.control_channel_uri.as_deref())?;
            if !host.capabilities().load_session {
                return Err(PoolError::ResumeUnsupported(format!(
                    "{}: agent did not negotiate loadSession",
                    self.adapter_key()
                )));
            }
            let mut params = self.session_params(key, spec)?;
            self.reserve(key, spec, binding).await?;
            let token = &binding.session_bind_token;
            params["sessionId"] = json!(external_session_id);
            params["_meta"] = json!({ META_BIND_TOKEN: token });
            host.conn
                .request(
                    request_id("load", token),
                    Call::SessionLoad {
                        session_id: external_session_id.to_owned(),
                    },
                    "session/load",
                    params,
                    self.config().request_timeout,
                )
                .await?;
            host.conn.accept_binding(token, external_session_id)?;
            self.register(
                &host,
                &key.agent_id,
                external_session_id,
                binding.session_gen,
                key.sample_session(binding.session_gen),
            );
            Ok(in_process_launch(external_session_id.to_owned(), binding))
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            let uri = binding
                .control_channel_uri
                .as_deref()
                .ok_or(ReattachRefused::NotReconnectable)?;
            let slot = self.slot_of(key, uri).ok_or(ReattachRefused::Mismatch)?;
            let target = self.supervisor.reattach(&slot, binding).await?;
            let host = target.instance.handle.clone();
            if let Err(error) = host
                .cancel_earlier_prompts(self.config().cancel_deadline)
                .await
            {
                tracing::error!(code = "acp_reconnect_cancel_failed", uri, %error, "acp: not reattaching to a host whose earlier prompts could not be cancelled");
                return Err(ReattachRefused::Mismatch);
            }
            self.multiplex
                .lock()
                .get_or_insert(host.capabilities().multiplex_sessions);
            self.hosts.lock().insert(uri.to_owned(), host.clone());
            let (agent_id, external) = (&key.agent_id, &target.external_session_id);
            host.adopt(agent_id, external, binding.session_gen, || {
                let identity = key.sample_session(binding.session_gen);
                self.register(&host, agent_id, external, binding.session_gen, identity);
            })
            .await;
            Ok(Reattached {
                launch: in_process_launch(target.external_session_id, binding),
                session_gen: binding.session_gen,
            })
        })
    }

    /// Stops a single-session host and confirms its exit (`NotRunning`); on a multiplexing host only unbinds (`Unbound`), since ACP has no session close, and then stops the host if nobody else will join it.
    /// Local records alone prove nothing, so a session whose exact binding this akortd cannot drop is an error, never `NotRunning`.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let unproven = || {
                PoolError::BindingMismatch(format!(
                    "acp: no live binding {} to drop",
                    launch.session_bind_token
                ))
            };
            let host = launch
                .control_channel_uri
                .as_deref()
                .and_then(|uri| self.hosts.lock().get(uri).cloned())
                .ok_or_else(unproven)?;
            let folder = self.supervisor.launcher().host_folder(&host.uri());
            let slot = folder.map_err(|_| unproven())?.slot;
            let session = host
                .conn
                .sessions
                .lock()
                .remove(&launch.external_session_id);
            host.conn.models.lock().remove(&launch.external_session_id);
            if let Some(session) = &session {
                settle_all(&host.conn, session, TurnOutcome::Cancelled).await;
            }
            if !host.capabilities().multiplex_sessions {
                self.hosts.lock().remove(&host.uri());
                return match self.supervisor.remove(&slot).await? {
                    true => Ok(TerminateOutcome::NotRunning),
                    false => Err(unproven()),
                };
            }
            let held = host
                .conn
                .read_bindings()?
                .iter()
                .find(|record| {
                    !record.unbound && record.session_bind_token == launch.session_bind_token
                })
                .map(BindingRecord::host_binding);
            let unbound = match held {
                Some(held) => {
                    self.supervisor
                        .unbind(&slot, &held.binding, &launch.external_session_id)
                        .await?
                }
                None => false,
            };
            match unbound {
                true => Ok(self.end_unjoinable(&slot, &host).await),
                false => Err(unproven()),
            }
        })
    }

    fn attachments_readable(&self, launch: &SessionLaunch) -> Result<(), String> {
        let (host, session) = self
            .session_of(launch)
            .map_err(|error| format!("restart this agent to open attachments: {error}"))?;
        let state_dir = self.supervisor.launcher().state_dir();
        let state_dir = state_dir.map_err(|error| error.to_string())?;
        let started = &host.record.launch;
        started.attachments_readable(state_dir, &session.agent_id)
    }

    /// On a host shared by an account these are the host's own numbers, because the login was read by that process.
    fn launched_account(&self, launch: &SessionLaunch) -> Option<AccountStamp> {
        let host = self.host(launch.control_channel_uri.as_deref()).ok()?;
        host.record.launch.account()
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
            let (_, session) = self.session_of(launch)?;
            let mut book = session.book.lock();
            if let Some(delivered) = book.delivered.get(&turn.attempt.intent_key) {
                return Ok(delivered.accepted.clone());
            }
            let accepted = TurnAccepted {
                runtime_ack_id: format!(
                    "acp:{}:{}",
                    session.external_session_id,
                    uuid::Uuid::now_v7()
                ),
            };
            let prompt_id = request_id("prompt", &turn.attempt.intent_key);
            session
                .prompts
                .send(Prompt {
                    attempt: turn.attempt.clone(),
                    id: prompt_id.clone(),
                    blocks: prompt_blocks(turn),
                })
                .map_err(|_| PoolError::Launch("acp: session pump stopped".into()))?;
            book.queue.push_back(Queued {
                attempt: turn.attempt.clone(),
                cancel_requested: false,
            });
            book.delivered.insert(
                turn.attempt.intent_key.clone(),
                Delivered {
                    attempt: turn.attempt.clone(),
                    accepted: accepted.clone(),
                    prompt_id,
                    evidence: None,
                },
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
            let Ok((_, session)) = self.session_of(launch) else {
                return TurnReconcile::Unknown(format!(
                    "acp session {} is not live in this daemon",
                    launch.external_session_id
                ));
            };
            match session.book.lock().delivered.get(intent_key) {
                Some(delivered) => TurnReconcile::Accepted(delivered.accepted.clone()),
                None => TurnReconcile::Unknown(format!(
                    "acp session {} has no record of {intent_key}, and ACP cannot report which prompts an agent received",
                    launch.external_session_id
                )),
            }
        })
    }

    /// A queued attempt settles `Cancelled` without running; the running one gets `session/cancel` and settles when its prompt answers.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let (host, session) = self.session_of(launch)?;
            let deadline = Instant::now() + self.config().cancel_deadline;
            request_cancel(&host.conn, &session, attempt, deadline)
                .await
                .map(|_| ())
        })
    }

    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move {
            let (_, session) = self.session_of(launch).ok()?;
            let book = session.book.lock();
            book.delivered
                .get(&attempt.intent_key)
                .filter(|delivered| delivered.attempt == *attempt)
                .map(|delivered| delivered.prompt_id.clone())
        })
    }

    /// ACP cannot be asked about a prompt, so only a prompt this daemon delivered is tracked; one from before a restart is refused.
    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let (_, session) = self.session_of(launch)?;
            let Some(prompt_id) = provider_turn_id else {
                return Err(PoolError::Unsupported(
                    "resume_tracking without a provider turn id",
                ));
            };
            match session.book.lock().delivered.get(&attempt.intent_key) {
                Some(delivered)
                    if delivered.attempt == *attempt && delivered.prompt_id == prompt_id =>
                {
                    Ok(())
                }
                Some(_) => Err(PoolError::BindingMismatch(format!(
                    "acp: {} already tracks another prompt",
                    attempt.intent_key
                ))),
                None => Err(PoolError::Unsupported(
                    "acp cannot prove a prompt delivered before this daemon started",
                )),
            }
        })
    }

    /// Cancels only a prompt this daemon delivered under `provider_turn_id`, and reports it done only once the agent's own answer to that prompt arrived within the deadline; transport loss and anything else is `Unknown`.
    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let Ok((host, session)) = self.session_of(launch) else {
                return CancelOutcome::Unknown;
            };
            let known = session
                .book
                .lock()
                .delivered
                .get(&attempt.intent_key)
                .is_some_and(|delivered| {
                    delivered.attempt == *attempt && delivered.prompt_id == provider_turn_id
                });
            if !known {
                return CancelOutcome::Unknown;
            }
            let verdict = |evidence: Option<Evidence>| match evidence {
                Some(Evidence::Provider(TurnOutcome::Cancelled)) => CancelOutcome::Cancelled,
                Some(Evidence::Provider(_) | Evidence::NeverSent) => CancelOutcome::AlreadyTerminal,
                Some(Evidence::Unproven) | None => CancelOutcome::Unknown,
            };
            let deadline = Instant::now() + self.config().cancel_deadline;
            match request_cancel(&host.conn, &session, attempt, deadline).await {
                Ok(CancelStep::Dropped) => CancelOutcome::Cancelled,
                Ok(CancelStep::Signalled) => {
                    verdict(settled_evidence(&session, &attempt.intent_key, deadline).await)
                }
                Ok(CancelStep::Gone) => match recorded_evidence(&session, &attempt.intent_key) {
                    Some(Evidence::Provider(_) | Evidence::NeverSent) => {
                        CancelOutcome::AlreadyTerminal
                    }
                    Some(Evidence::Unproven) | None => CancelOutcome::Unknown,
                },
                Err(_) => CancelOutcome::Unknown,
            }
        })
    }
}

/// What a cancel did to its attempt.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CancelStep {
    /// No longer queued: it already settled.
    Gone,
    /// Still waiting behind the running prompt, so it is settled here and never sent.
    Dropped,
    /// The running prompt, which now has a `session/cancel` in flight.
    Signalled,
}

/// Flags `attempt` cancelled and, if it is the running prompt, writes `session/cancel`. The progression guard travels with the write, so no prompt can start or finish until the notification is on the wire, even if this call gives up at `deadline`. Its open asks end with it: no decision is written after the cancel.
pub(super) async fn request_cancel(
    conn: &Arc<Conn>,
    session: &AcpSession,
    attempt: &TurnAttempt,
    deadline: Instant,
) -> Result<CancelStep, PoolError> {
    let late = |what: &str| PoolError::Launch(format!("acp: {what} past the cancel deadline"));
    let progress = tokio::time::timeout_at(deadline, Arc::clone(&session.progress).lock_owned())
        .await
        .map_err(|_| late("waiting for the session to progress"))?;
    let (step, asks) = {
        let mut book = session.book.lock();
        let Some(queued) = book
            .queue
            .iter_mut()
            .find(|queued| queued.attempt == *attempt)
        else {
            return Ok(CancelStep::Gone);
        };
        queued.cancel_requested = true;
        match book.running.as_ref() == Some(attempt) {
            true => (CancelStep::Signalled, permissions::take_open(&mut book)),
            false => (CancelStep::Dropped, Vec::new()),
        }
    };
    match step {
        CancelStep::Signalled => {
            // A write cut off midway would corrupt the stream, so it runs detached and only the wait is bounded.
            permissions::close_cards_of(conn, &asks);
            let conn = conn.clone();
            let notification = cancel_notification(&session.external_session_id);
            let write = tokio::spawn(async move {
                let _fence = progress;
                conn.send(&notification).await?;
                permissions::answer_cancelled(&conn, asks);
                Ok::<(), PoolError>(())
            });
            tokio::time::timeout_at(deadline, write)
                .await
                .map_err(|_| late("writing the cancel"))?
                .map_err(|error| PoolError::Launch(format!("acp: cancel write: {error}")))??;
        }
        _ => {
            let settled_now = finish(conn, session, attempt, Evidence::NeverSent);
            drop(progress);
            if !settled_now {
                return Ok(CancelStep::Gone);
            }
            announce(conn, session, attempt, TurnOutcome::Cancelled).await;
        }
    }
    Ok(step)
}

fn recorded_evidence(session: &AcpSession, intent_key: &str) -> Option<Evidence> {
    session
        .book
        .lock()
        .delivered
        .get(intent_key)
        .and_then(|delivered| delivered.evidence.clone())
}

/// How the attempt settled, or `None` if that takes longer than `deadline`.
async fn settled_evidence(
    session: &AcpSession,
    intent_key: &str,
    deadline: Instant,
) -> Option<Evidence> {
    let settled = async {
        loop {
            let notified = session.settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(evidence) = recorded_evidence(session, intent_key) {
                return evidence;
            }
            notified.await;
        }
    };
    tokio::time::timeout_at(deadline, settled).await.ok()
}

#[cfg(all(test, unix))]
#[path = "host_reuse_tests.rs"]
mod reuse_tests;
