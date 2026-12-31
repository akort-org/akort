use super::*;

pub(super) struct DetachedHost<'a> {
    pub(super) uri: &'a str,
    pub(super) endpoint: Endpoint,
    pub(super) instance_id: String,
    pub(super) dir: PathBuf,
    pub(super) record: HostRecord,
    pub(super) host_slot: String,
}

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
            true => format!("{}\u{0}{}", key.account_key, key.agent_id),
            false => key.account_key.clone(),
        }
    }

    pub(super) fn host_slot_for_record(&self, record: &HostRecord) -> String {
        match (
            self.launcher().backend.uses_contained_launch(),
            record.agent_id.as_deref(),
        ) {
            (true, Some(agent_id)) => format!("{}\u{0}{}", record.account_key, agent_id),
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

    async fn finish_stopped_detached_oauth(
        &self,
        host: &DetachedHost<'_>,
        lease: &oauth_lease::OAuthLease,
    ) -> Result<(), PoolError> {
        let rt_home = host.record.runtime_home.as_path();
        let removed = self
            .supervisor
            .remove_if_uri(&host.host_slot, host.uri)
            .await?;
        if !removed {
            let outcome = self.launcher().oauth_leases.release_after_stop(lease)?;
            let socket_dir = match &host.endpoint {
                Endpoint::Unix(sock) => sock.parent(),
                Endpoint::Tcp(_) => None,
            };
            let shared_rt = host
                .record
                .agent_id
                .is_none()
                .then_some(rt_home)
                .filter(|rt| !rt.starts_with(&host.dir));
            let preserve_rt = (outcome == oauth_lease::WriteBackOutcome::DeferredReloginActive)
                .then_some(rt_home);
            let _ = cleanup_host_instance(&host.dir, socket_dir, shared_rt, preserve_rt);
        }
        self.drop_stream(host.uri);
        Ok(())
    }

    /// Completes detached unbind and OAuth write-back directly when durable records prove the host already exited.
    pub(super) async fn try_terminate_exited_detached(
        &self,
        host: &DetachedHost<'_>,
        launch: &SessionLaunch,
    ) -> Result<Option<TerminateOutcome>, PoolError> {
        let launcher = self.launcher();
        if !launcher.has_matching_binding(&host.dir, host.uri, launch)? {
            return Ok(None);
        }
        let oauth_record = match &host.record.account_home {
            Some(acct_home) => launcher.oauth_leases.lease_record_for_runtime(
                acct_home,
                &host.record.runtime_home,
                &host.instance_id,
                host.record.launcher.as_ref(),
            )?,
            None => None,
        };
        let pid = host
            .record
            .launcher
            .as_ref()
            .or_else(|| oauth_record.as_ref().and_then(|(_, pid)| pid.as_ref()));
        let Some(pid) = pid else {
            return Ok(None);
        };
        if !matches!(
            launcher.backend.liveness(pid),
            Liveness::Exited | Liveness::Reused
        ) {
            return Ok(None);
        }
        let Some(has_active_bindings) =
            launcher.mark_binding_unbound_in_dir(&host.dir, host.uri, launch)?
        else {
            return Ok(None);
        };
        let has_in_memory = self
            .shared
            .sessions
            .lock()
            .values()
            .any(|other| other.host.control_channel_uri == host.uri);
        if !has_in_memory && !has_active_bindings {
            if let Some((lease, _)) = oauth_record {
                self.finish_stopped_detached_oauth(host, &lease).await?;
            } else {
                self.drop_stream(host.uri);
            }
        }
        Ok(Some(TerminateOutcome::NotRunning))
    }

    /// Stops and releases an OAuth-leased host after detached unbind when no active sessions or bindings remain.
    pub(super) async fn release_detached_oauth_host(
        &self,
        host: &DetachedHost<'_>,
    ) -> Result<(), PoolError> {
        let Some(acct_home) = &host.record.account_home else {
            return Ok(());
        };
        let has_in_memory = self
            .shared
            .sessions
            .lock()
            .values()
            .any(|other| other.host.control_channel_uri == host.uri);
        if has_in_memory || self.launcher().has_active_bindings(&host.dir)? {
            return Ok(());
        }
        match self.launcher().connect(host.uri).await {
            Ok(handle) => {
                if handle.oauth_lease.is_some() {
                    if !self
                        .supervisor
                        .remove_if_uri(&host.host_slot, host.uri)
                        .await?
                    {
                        self.launcher().stop(&handle).await?;
                    }
                    self.drop_stream(host.uri);
                }
                Ok(())
            }
            Err(connect_err) => {
                let Some((lease, lease_pid)) =
                    self.launcher().oauth_leases.lease_record_for_runtime(
                        acct_home,
                        &host.record.runtime_home,
                        &host.instance_id,
                        host.record.launcher.as_ref(),
                    )?
                else {
                    return Ok(());
                };
                let pid = host
                    .record
                    .launcher
                    .as_ref()
                    .or(lease_pid.as_ref())
                    .ok_or_else(|| {
                        PoolError::Unverified(format!(
                            "opencode: detached OAuth host unreachable ({connect_err}) without verifiable PID"
                        ))
                    })?;
                match self.launcher().backend.liveness(pid) {
                    Liveness::Exited | Liveness::Reused => {}
                    Liveness::Alive => self.launcher().backend.stop(pid).await?,
                    Liveness::Unknown => {
                        return Err(PoolError::Unverified(format!(
                            "opencode: cannot prove detached OAuth host pid {} exited",
                            pid.pid
                        )));
                    }
                }
                self.finish_stopped_detached_oauth(host, &lease).await
            }
        }
    }

    /// `key`'s live host; a contained one that must start does so for this agent and `spec`'s workspace.
    pub(super) async fn ensure_host(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<Arc<HostInstance<Arc<OpenCodeHost>>>, PoolError> {
        let slot = self.host_slot(key);
        let launcher = self.launcher();
        if launcher.backend.uses_contained_launch() {
            let directory = launch_directory(spec)?;
            let worktree = std::fs::canonicalize(&directory).map_err(|err| {
                PoolError::LaunchRefused(format!("opencode session directory {directory}: {err}"))
            })?;
            let daemon_state_dir = launcher.config.daemon_state_dir();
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
                slot.clone(),
                AgentHost {
                    account_key: key.account_key.clone(),
                    agent_id: key.agent_id.clone(),
                    worktree,
                    runtime_home,
                    account_home,
                    mcp_endpoint,
                    role: spec.role(),
                    folder_env: launch_folder_env(&spec.env),
                },
            );
        }
        self.supervisor.ensure(&slot).await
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
        self.supervisor.reserve_binding(&slot, binding).await?;
        let instance = self.ensure_host(key, spec).await?;
        if binding.control_channel_uri.as_deref() != Some(&instance.control_channel_uri) {
            return Err(PoolError::BindingMismatch(
                "host was replaced during launch".into(),
            ));
        }
        Ok(instance)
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
        self.streams.lock().insert(uri, task.abort_handle());
        Ok(())
    }

    pub(super) fn register(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        instance: Arc<HostInstance<Arc<OpenCodeHost>>>,
        external_session_id: &str,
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
        });
        self.shared
            .sessions
            .lock()
            .insert(external_session_id.to_owned(), slot);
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
    }
}
