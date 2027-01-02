use super::*;

pub struct OpenCodeServe {
    pub(super) supervisor: SharedHostSupervisor<OpenCodeLauncher>,
    pub(super) shared: Arc<Shared>,
    streams: Mutex<BTreeMap<String, AbortHandle>>,
    /// Serialises stream setup so one host never gets two event streams.
    stream_setup: tokio::sync::Mutex<()>,
    /// Serialises per-slot binding reservation against final OAuth host teardown.
    slot_lifecycle: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl OpenCodeServe {
    pub fn new(host: Arc<dyn ProcessHost>, config: OpenCodeConfig) -> Self {
        let backend = Arc::new(ProcessServe::with_config(config.clone(), host));
        Self::with_backend(config, backend)
    }

    /// An adapter whose host processes come from `backend`; everything above the OS process is real.
    pub fn with_backend(config: OpenCodeConfig, backend: Arc<dyn ServeBackend>) -> Self {
        Self {
            supervisor: SharedHostSupervisor::new(OpenCodeLauncher::new(config, backend)),
            shared: Arc::new(Shared::default()),
            streams: Mutex::new(BTreeMap::new()),
            stream_setup: tokio::sync::Mutex::new(()),
            slot_lifecycle: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("observer is attached before the adapter is shared")
            .observer = Some(observer);
        self
    }

    /// Without a broker every ask is rejected.
    pub fn with_permissions(mut self, permissions: Arc<dyn PermissionBroker>) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("the broker is attached before the adapter is shared")
            .permissions = Some(permissions);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.shared.observer.as_ref()
    }

    pub fn supervisor(&self) -> &SharedHostSupervisor<OpenCodeLauncher> {
        &self.supervisor
    }

    pub(super) fn slot(&self, external_session_id: &str) -> Result<Arc<SessionSlot>, PoolError> {
        self.shared
            .sessions
            .lock()
            .get(external_session_id)
            .cloned()
            .ok_or_else(|| {
                PoolError::TurnRejected(format!(
                    "opencode session {external_session_id} is not attached"
                ))
            })
    }

    pub(super) fn launcher(&self) -> &OpenCodeLauncher {
        self.supervisor.launcher()
    }

    /// The supervisor slot of `key`'s host: one per account, or one per agent so no two agents share a sandbox.
    pub(super) fn host_slot(&self, key: &SessionKey) -> String {
        match self.launcher().backend.uses_contained_launch() {
            true => agent_slot(&key.account_key, &key.agent_id),
            false => key.account_key.clone(),
        }
    }

    pub(super) fn host_slot_for_record(&self, record: &HostRecord) -> String {
        match (
            self.launcher().backend.uses_contained_launch(),
            record.agent_id.as_deref(),
        ) {
            (true, Some(agent_id)) => agent_slot(&record.account_key, agent_id),
            _ => record.account_key.clone(),
        }
    }

    pub(super) fn slot_lock(&self, slot_key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.slot_lifecycle
            .lock()
            .entry(slot_key.to_owned())
            .or_default()
            .clone()
    }

    pub(super) fn drop_stream(&self, uri: &str) {
        if let Some(abort) = self.streams.lock().remove(uri) {
            abort.abort();
        }
        self.shared.live_streams.lock().remove(uri);
    }

    /// Notes for whom the next host of `slot` starts: this agent, its account and `spec`'s folders.
    pub(super) fn stage(
        &self,
        slot: &str,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<(), PoolError> {
        let launcher = self.launcher();
        let daemon_state_dir = launcher.config.daemon_state_dir();
        if launcher.backend.uses_contained_launch() {
            let directory = launch_directory(spec)?;
            let worktree = std::fs::canonicalize(&directory).map_err(|err| {
                PoolError::LaunchRefused(format!("opencode session directory {directory}: {err}"))
            })?;
            let extra_user_homes: Vec<&Path> = spec
                .env
                .get("HOME")
                .map(|home| Path::new(home.as_str()))
                .into_iter()
                .collect();
            let account_home =
                home::resolve_account_home(daemon_state_dir, &key.account_key, &extra_user_homes)?;
            if account_home.is_none() {
                tracing::warn!(
                    code = "opencode_account_home_missing",
                    account_key = %key.account_key,
                    agent_id = %key.agent_id,
                    "no registered local opencode account home; launching with empty per-agent XDG runtime home"
                );
            }
            let runtime_home = home::prepare_agent_runtime_home(
                daemon_state_dir,
                &key.agent_id,
                &key.account_key,
                &extra_user_homes,
            )?;
            let mcp_endpoint = launcher.config.mcp_endpoint(&key.agent_id, &spec.env);
            let mcp_endpoint = match &launcher.config.mcp_bridge {
                Some(_) => Some(mcp_endpoint?),
                None => mcp_endpoint.ok(),
            };
            launcher.staged.lock().insert(
                slot.to_owned(),
                AgentHost {
                    account_key: key.account_key.clone(),
                    agent_id: key.agent_id.clone(),
                    worktree,
                    runtime_home,
                    account_home,
                    mcp_endpoint,
                    role: spec.role(),
                    folder_env: launch_folder_env(&spec.env),
                    checkout_dirs: checkout_mounts(&spec.env, daemon_state_dir)?,
                    start: HostStart::agent(spec)?,
                },
            );
            return Ok(());
        }
        if !checkout_mounts(&spec.env, daemon_state_dir)?.is_empty()
            && !launcher.backend.unsandboxed()
        {
            return Err(PoolError::LaunchRefused(format!(
                "opencode: this host is shared by several agents, so its sandbox cannot open the folders in {ENV_CHECKOUT_RW_DIRS} for one of them"
            )));
        }
        launcher
            .staged_accounts
            .lock()
            .insert(slot.to_owned(), spec.account);
        Ok(())
    }

    /// The `akort` MCP server body a launch registers; fails closed when a bridge is configured without endpoint or bearer.
    pub(super) fn mcp_server(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<Option<Value>, PoolError> {
        let config = &self.launcher().config;
        let Some(bridge) = &config.mcp_bridge else {
            return Ok(None);
        };
        let endpoint = config.mcp_endpoint(&key.agent_id, &spec.env)?;
        let bearer = spec
            .env
            .get(ENV_AGENT_TOKEN)
            .map(|bearer| bearer.trim())
            .filter(|bearer| !bearer.is_empty())
            .ok_or_else(|| {
                PoolError::LaunchRefused(format!(
                    "opencode: MCP bridge configured but the launch carries no {ENV_AGENT_TOKEN}"
                ))
            })?;
        Ok(Some(json!({ "config": {
            "type": "local",
            "command": bridge_command(bridge, &endpoint),
            "environment": { (ENV_AGENT_TOKEN): bearer },
            "enabled": true,
        }})))
    }

    /// The current host for `key`, refusing a binding prepared for any other host.
    pub(super) async fn bound_host(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
    ) -> Result<Arc<HostInstance<Arc<OpenCodeHost>>>, PoolError> {
        let slot = self.host_slot(key);
        let slot_lock = self.slot_lock(&slot);
        let _guard = slot_lock.lock().await;
        self.supervisor
            .reserve_binding(&slot, binding, &spec.ticket)
            .await?;
        self.stage(&slot, key, spec)?;
        let instance = self.supervisor.ensure(&slot).await?;
        if binding.control_channel_uri.as_deref() != Some(&instance.control_channel_uri) {
            self.after_unbind(&slot, &instance.control_channel_uri, false)
                .await;
            return Err(PoolError::BindingMismatch(
                "host was replaced during launch".into(),
            ));
        }
        match self.stale(&instance, spec)? {
            None => Ok(instance),
            Some(reason) => Err(PoolError::LaunchRefused(format!(
                "opencode: the agent's folders changed since its host was started: {reason}"
            ))),
        }
    }

    /// Subscribes to the host's event stream before any prompt, so no turn event can precede it.
    pub(super) async fn ensure_stream(
        &self,
        instance: &Arc<HostInstance<Arc<OpenCodeHost>>>,
    ) -> Result<(), PoolError> {
        let _setup = self.stream_setup.lock().await;
        let uri = instance.control_channel_uri.clone();
        if self.shared.live_streams.lock().contains_key(&uri) {
            return Ok(());
        }
        let host = &instance.handle;
        let request = host
            .request_builder(Method::GET, "/api/event")
            .header(ACCEPT, "text/event-stream")
            .body(Full::new(Bytes::new()))
            .map_err(|err| PoolError::Launch(format!("building request: {err}")))?;
        let response = tokio::time::timeout(host.timeout, host.send(request))
            .await
            .map_err(|_| PoolError::Launch("event stream did not open".into()))?
            .map_err(|err| PoolError::Launch(format!("event stream: {err}")))?;
        if response.status() != StatusCode::OK {
            return Err(PoolError::Launch(format!(
                "event stream: HTTP {}",
                response.status()
            )));
        }
        let shared = self.shared.clone();
        let stream = shared
            .next_stream
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        shared.live_streams.lock().insert(uri.clone(), stream);
        let task = tokio::spawn(pump_events(shared, uri.clone(), stream, response));
        self.streams.lock().insert(uri.clone(), task.abort_handle());
        self.shared.reconcile_host(&uri);
        Ok(())
    }

    /// Refuses a reattach whose record cannot be read, or whose session runs with another effort than it says or past our rules.
    pub(super) async fn verify_session(
        &self,
        host: &OpenCodeHost,
        binding: &SessionBinding,
        external_session_id: &str,
    ) -> Result<(), ReattachRefused> {
        let recorded = self
            .launcher()
            .recorded_effort(host, binding)
            .map_err(|error| {
                tracing::warn!(code = "opencode_reattach_record_unusable", session = external_session_id, %error, "a session whose binding record cannot be used is not reattached");
                ReattachRefused::Mismatch
            })?;
        let session = host.session(external_session_id).await.map_err(|error| {
            tracing::warn!(code = "opencode_reattach_session_unreadable", session = external_session_id, %error, "a session the host does not show is not reattached");
            ReattachRefused::Mismatch
        })?;
        let session = session.unwrap_or_default();
        let running = session["model"]["variant"].as_str();
        if running != recorded.as_deref() {
            tracing::warn!(
                code = "opencode_reattach_effort_differs",
                session = external_session_id,
                recorded = recorded.as_deref(),
                running,
                "a session that runs with another effort than recorded is not reattached"
            );
            return Err(ReattachRefused::Mismatch);
        }
        let taken = host.take_up(external_session_id, session).await;
        taken.map(drop).map_err(|error| {
            tracing::warn!(code = "opencode_reattach_past_rules", session = external_session_id, error = %error.shown("opencode"), "a session that may work past the allowed tools is not reattached");
            ReattachRefused::Mismatch
        })
    }

    pub(super) fn register(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        instance: Arc<HostInstance<Arc<OpenCodeHost>>>,
        external_session_id: &str,
        permissions: Permissions,
    ) -> SessionLaunch {
        let slot = Arc::new(SessionSlot {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(binding.session_gen),
            host_slot: self.host_slot(key),
            binding: binding.clone(),
            host: instance,
            started: Instant::now(),
            turn: Mutex::new(TurnState::default()),
            delivering: tokio::sync::Mutex::new(()),
            permissions,
        });
        let replaced = self
            .shared
            .sessions
            .lock()
            .insert(external_session_id.to_owned(), slot);
        if let Some(replaced) = replaced {
            replaced.permissions.retire();
        }
        SessionLaunch {
            pid: None,
            start_identity: None,
            external_session_id: external_session_id.to_owned(),
            control_channel_uri: binding.control_channel_uri.clone(),
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: None,
        }
    }

    pub(super) async fn host_for(
        &self,
        launch: &SessionLaunch,
    ) -> Result<(Arc<SessionSlot>, Arc<OpenCodeHost>), PoolError> {
        let slot = self.slot(&launch.external_session_id)?;
        if launch.control_channel_uri.as_deref() != Some(&slot.host.control_channel_uri) {
            return Err(PoolError::BindingMismatch(
                "launch names another host".into(),
            ));
        }
        let host = slot.host.handle.clone();
        Ok((slot, host))
    }
}

impl Drop for OpenCodeServe {
    fn drop(&mut self) {
        for stream in self.streams.lock().values() {
            stream.abort();
        }
        self.shared.retire_permissions();
    }
}
