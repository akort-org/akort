use super::host::{read_own_file, recorded_bindings_in_dir};
use super::*;

/// A free loopback port; never the egress forwarder's, which a sandbox's private netns already binds.
pub(super) fn free_port() -> Result<u16, PoolError> {
    for _ in 0..FREE_PORT_ATTEMPTS {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .map(|addr| addr.port())
            .map_err(|err| PoolError::Launch(format!("finding a free port: {err}")))?;
        if port != akort_daemon_containment::containment::EGRESS_FORWARDER_PORT {
            return Ok(port);
        }
    }
    Err(PoolError::Launch(
        "finding a free port: only the egress forwarder's was offered".into(),
    ))
}

pub(crate) fn create_private_dir(dir: &Path) -> Result<(), PoolError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .map_err(|err| launch_io_error(format!("creating {dir:?}"), &err))
}

/// The agent a contained host starts for, staged by the adapter before each `ensure` of its slot.
#[derive(Debug, Clone)]
pub(super) struct AgentHost {
    pub(super) account_key: String,
    pub(super) agent_id: String,
    /// Canonical; the only workspace the sandbox mounts.
    pub(super) worktree: PathBuf,
    pub(super) runtime_home: PathBuf,
    pub(super) account_home: Option<PathBuf>,
    /// The agent's canonical MCP socket; always set when an MCP bridge is configured, which points `mcp.akort` at it.
    pub(super) mcp_endpoint: Option<String>,
    pub(super) role: Option<CanonicalRole>,
    pub(super) folder_env: BTreeMap<String, String>,
}

/// Starts, reconnects and tracks bindings for `opencode serve` hosts.
pub struct OpenCodeLauncher {
    pub(super) config: OpenCodeConfig,
    pub(super) backend: Arc<dyn ServeBackend>,
    client: HttpClient,
    /// Serialises sidecar read-modify-writes, since detached unbinds bypass the supervisor's slot lock.
    sidecar: Mutex<()>,
    /// The agent each contained host slot starts for, by slot key.
    pub(super) staged: Mutex<BTreeMap<String, AgentHost>>,
    pub(super) oauth_leases: oauth_lease::OAuthLeaseTable,
}

impl OpenCodeLauncher {
    pub(super) fn new(config: OpenCodeConfig, backend: Arc<dyn ServeBackend>) -> Self {
        let oauth_leases = oauth_lease::OAuthLeaseTable::new(&config.state_dir);
        Self {
            config,
            backend,
            client: new_client(),
            sidecar: Mutex::new(()),
            staged: Mutex::new(BTreeMap::new()),
            oauth_leases,
        }
    }

    /// Every binding the sidecar in `dir` does not record as unbound.
    fn open_bindings_in_dir(&self, dir: &Path) -> Result<Vec<SessionBinding>, PoolError> {
        let _sidecar = self.sidecar.lock();
        Ok(recorded_bindings_in_dir(dir)?
            .into_iter()
            .filter(|stored| !stored.unbound)
            .map(SessionBinding::from)
            .collect())
    }

    pub(super) fn has_active_bindings(&self, dir: &Path) -> Result<bool, PoolError> {
        Ok(!self.open_bindings_in_dir(dir)?.is_empty())
    }

    pub(super) fn has_matching_binding(
        &self,
        dir: &Path,
        uri: &str,
        launch: &SessionLaunch,
    ) -> Result<bool, PoolError> {
        let _sidecar = self.sidecar.lock();
        Ok(read_bindings_in_dir(dir)?
            .iter()
            .any(|b| binding_matches_launch(b, uri, launch)))
    }

    pub(super) fn mark_binding_unbound_in_dir(
        &self,
        dir: &Path,
        uri: &str,
        launch: &SessionLaunch,
    ) -> Result<Option<bool>, PoolError> {
        let _sidecar = self.sidecar.lock();
        let mut bindings = read_bindings_in_dir(dir)?;
        let Some(idx) = bindings
            .iter()
            .position(|b| binding_matches_launch(b, uri, launch))
        else {
            return Ok(None);
        };
        if !bindings[idx].unbound {
            bindings[idx].unbound = true;
            let bytes = serde_json::to_vec(&bindings)
                .map_err(|err| PoolError::Launch(format!("encoding bindings: {err}")))?;
            write_durably(dir, BINDINGS_FILE, &bytes)?;
        }
        Ok(Some(bindings.iter().any(|b| !b.unbound)))
    }

    fn acquire_oauth_lease(
        &self,
        slot_key: &str,
        instance_id: &str,
        account_home: Option<&Path>,
        runtime_home: &Path,
    ) -> Result<Option<oauth_lease::OAuthLease>, PoolError> {
        let Some(acct_home) = account_home else {
            return Ok(None);
        };
        let Some(bytes) = home::read_account_auth_bytes(acct_home)? else {
            return Ok(None);
        };
        if !oauth_lease::auth_has_oauth(&bytes) {
            return Ok(None);
        }
        self.oauth_leases
            .acquire(
                self.backend.as_ref(),
                slot_key,
                instance_id,
                acct_home,
                runtime_home,
            )
            .map(Some)
    }

    pub(super) fn host(
        &self,
        endpoint: Endpoint,
        dir: PathBuf,
        password: &str,
    ) -> Result<OpenCodeHost, PoolError> {
        Ok(OpenCodeHost {
            endpoint,
            authorization: authorization(password)?,
            dir,
            pid: HostPid {
                pid: 0,
                start_identity: String::new(),
            },
            client: self.client.clone(),
            timeout: self.config.request_timeout,
            worktree: None,
            socket_dir: None,
            shared_runtime_home: None,
            oauth_lease: None,
        })
    }

    async fn identify(&self, host: &mut OpenCodeHost) -> Result<(), PoolError> {
        let pid = host.info_pid().await?;
        if let Endpoint::Unix(_) = host.endpoint {
            // A sandbox reports its namespace-local pid, so the launcher pid recorded at spawn is the identity.
            return match self.backend.is_alive(&host.pid) {
                true => Ok(()),
                false => Err(PoolError::Launch(format!(
                    "contained host pid {} is not running",
                    host.pid.pid
                ))),
            };
        }
        host.pid = self
            .backend
            .identify(pid)
            .ok_or_else(|| PoolError::Launch(format!("host pid {pid} is not running")))?;
        Ok(())
    }

    /// Waits for the new host to answer `/api/info`, backing off between connection attempts. A host that only seems
    /// gone is `NeverRan` too, so the caller must prove its exit before it passes that on.
    async fn await_ready(&self, host: &mut OpenCodeHost) -> Result<(), PoolError> {
        let deadline = Instant::now() + self.config.startup_timeout;
        let mut backoff = Duration::from_millis(25);
        loop {
            if matches!(host.endpoint, Endpoint::Unix(_)) && !self.backend.is_alive(&host.pid) {
                return Err(PoolError::NeverRan(NotRun::NotReady("opencode")));
            }
            match self.identify(host).await {
                Ok(()) => return Ok(()),
                Err(err) if Instant::now() >= deadline => {
                    return Err(PoolError::Launch(format!(
                        "opencode serve not ready within {:?}: {err}",
                        self.config.startup_timeout
                    )));
                }
                Err(_) => {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_millis(500));
                }
            }
        }
    }

    /// A fresh daemon-private instance dir holding the host's password and empty sidecar; never mounted into any sandbox.
    fn new_instance(&self, instance_id: &str) -> Result<(PathBuf, String), PoolError> {
        let dir = self.config.state_dir.join(instance_id);
        create_private_dir(&dir)?;
        let password = hex::encode(rand::random::<[u8; 32]>());
        let written = write_durably(&dir, PASSWORD_FILE, password.as_bytes())
            .and_then(|()| write_durably(&dir, BINDINGS_FILE, b"[]"));
        if let Err(err) = written {
            remove_instance(&dir, None, None);
            return Err(err);
        }
        Ok((dir, password))
    }

    async fn start_shared(
        &self,
        account_key: &str,
        instance_id: &str,
    ) -> Result<StartedHost<Arc<OpenCodeHost>>, PoolError> {
        let (dir, password) = self.new_instance(instance_id)?;
        let mut shared_cleanup = None;
        let mut pending_lease: Option<oauth_lease::OAuthLease> = None;
        let started = async {
            let daemon_state_dir = self.config.daemon_state_dir();
            let account_home = home::resolve_account_home(daemon_state_dir, account_key, &[])?;
            if account_home.is_none() {
                tracing::warn!(
                    code = "opencode_account_home_missing",
                    account_key = %account_key,
                    "no registered local opencode account home; launching shared host with empty XDG runtime home"
                );
            }
            let (runtime_home, external_cleanup) = home::prepare_shared_runtime_home(
                self.config.daemon_state_dir.as_deref(),
                &dir,
                instance_id,
            )?;
            shared_cleanup = external_cleanup.clone();
            pending_lease = self.acquire_oauth_lease(
                account_key,
                instance_id,
                account_home.as_deref(),
                &runtime_home,
            )?;
            home::seed_runtime_credentials(account_home.as_deref(), &runtime_home)?;
            let port = free_port()?;
            let endpoint = Endpoint::Tcp(format!("http://127.0.0.1:{port}"));
            let control_channel_uri = endpoint.uri(instance_id);
            let mut host = self.host(endpoint, dir.clone(), &password)?;
            host.shared_runtime_home = external_cleanup;
            write_record(
                &dir,
                &HostRecord {
                    control_channel_uri: control_channel_uri.clone(),
                    account_key: account_key.to_owned(),
                    agent_id: None,
                    worktree: None,
                    launcher: None,
                    isolation_version: HOST_ISOLATION_VERSION,
                    runtime_home: runtime_home.clone(),
                    account_home,
                },
            )?;
            let mut env = self.config.env.clone();
            home::apply_isolated_env(&mut env, &runtime_home);
            let base = env.get(ENV_CONFIG_CONTENT).map(String::as_str);
            let content = config_content_with_policy(base, None, None)?;
            env.insert(ENV_CONFIG_CONTENT.into(), content);
            self.backend.start(&dir, port, &password, &env).await?;
            self.await_ready(&mut host).await?;
            if let Some(lease) = &pending_lease {
                self.oauth_leases.bind_pid(lease, &host.pid)?;
            }
            host.oauth_lease = pending_lease.take();
            Ok(StartedHost {
                handle: Arc::new(host),
                control_channel_uri,
            })
        };
        let started = started.await;
        if started.is_err() {
            if let Some(lease) = pending_lease.as_ref() {
                self.oauth_leases.abort_lease(lease);
            }
            remove_instance(&dir, None, shared_cleanup.as_deref());
        }
        started
    }

    /// One agent's host in its own sandbox; only its per-agent runtime home and socket dir are mounted into it.
    pub(super) async fn start_contained(
        &self,
        agent: &AgentHost,
        instance_id: &str,
    ) -> Result<StartedHost<Arc<OpenCodeHost>>, PoolError> {
        let (dir, password) = self.new_instance(instance_id)?;
        let slot_key = format!("{}\u{0}{}", agent.account_key, agent.agent_id);
        let mut pending_lease: Option<oauth_lease::OAuthLease> = None;
        let staged = async {
            pending_lease = self.acquire_oauth_lease(
                &slot_key,
                instance_id,
                agent.account_home.as_deref(),
                &agent.runtime_home,
            )?;
            home::seed_runtime_credentials(agent.account_home.as_deref(), &agent.runtime_home)?;
            let port = free_port()?;
            let mut env = self.config.env.clone();
            env.extend(agent.folder_env.iter().map(|(k, v)| (k.clone(), v.clone())));
            home::apply_isolated_env(&mut env, &agent.runtime_home);
            let mcp = self
                .config
                .mcp_bridge
                .as_ref()
                .zip(agent.mcp_endpoint.as_deref());
            let base = env.get(ENV_CONFIG_CONTENT).map(String::as_str);
            let content = config_content_with_policy(base, mcp, agent.role)?;
            env.insert(ENV_CONFIG_CONTENT.into(), content);
            let serve = AgentServe {
                agent_id: &agent.agent_id,
                instance_id,
                worktree: &agent.worktree,
                workdir: &dir,
                runtime_home: &agent.runtime_home,
                port,
                password: &password,
                env: &env,
                mcp_endpoint: agent.mcp_endpoint.as_deref(),
            };
            let listener = self.backend.start_for_agent(&serve).await?;
            Ok::<_, PoolError>((port, listener))
        };
        let (port, listener) = match staged.await {
            Ok(staged) => staged,
            Err(err) => {
                if let Some(lease) = pending_lease.as_ref() {
                    self.oauth_leases.abort_lease(lease);
                }
                remove_instance(&dir, None, None);
                return Err(err);
            }
        };
        let mut host = self.host(
            Endpoint::Tcp(format!("http://127.0.0.1:{port}")),
            dir.clone(),
            &password,
        )?;
        host.worktree = Some(agent.worktree.clone());
        let spawned = match listener {
            ServeListener::Tcp { pid } => pid,
            ServeListener::Unix { control_sock, pid } => {
                host.socket_dir = control_sock.parent().map(Path::to_path_buf);
                host.endpoint = Endpoint::Unix(control_sock);
                host.pid = pid.clone();
                Some(pid)
            }
        };
        let control_channel_uri = host.endpoint.uri(instance_id);
        let ready = async {
            if let (Some(lease), Some(pid)) = (&pending_lease, &spawned) {
                self.oauth_leases.bind_pid(lease, pid)?;
            }
            let record = HostRecord {
                control_channel_uri: control_channel_uri.clone(),
                account_key: agent.account_key.clone(),
                agent_id: Some(agent.agent_id.clone()),
                worktree: Some(agent.worktree.clone()),
                launcher: matches!(host.endpoint, Endpoint::Unix(_)).then(|| host.pid.clone()),
                isolation_version: HOST_ISOLATION_VERSION,
                runtime_home: agent.runtime_home.clone(),
                account_home: agent.account_home.clone(),
            };
            write_record(&dir, &record)?;
            self.await_ready(&mut host).await?;
            if let Some(lease) = &pending_lease {
                self.oauth_leases.bind_pid(lease, &host.pid)?;
            }
            Ok::<_, PoolError>(())
        };
        if let Err(err) = ready.await {
            let stopped = match &spawned {
                Some(pid) => self.backend.stop(pid).await,
                None => Err(PoolError::Unverified(
                    "opencode: host has no identity".into(),
                )),
            };
            if let Err(stop) = stopped {
                tracing::warn!(%stop, "an opencode host that never got ready may still run");
                return Err(PoolError::MayStillRun(spawned.map(|pid| StrayProcess {
                    pid: pid.pid,
                    start_identity: pid.start_identity,
                })));
            }
            if let Some(lease) = pending_lease.as_ref() {
                self.oauth_leases.abort_lease(lease);
            }
            remove_instance(&dir, host.socket_dir.as_deref(), None);
            return Err(err);
        }
        host.oauth_lease = pending_lease;
        Ok(StartedHost {
            handle: Arc::new(host),
            control_channel_uri,
        })
    }

    fn record_matches_owner(
        record: &HostRecord,
        uri: &str,
        account_key: &str,
        agent_id: Option<&str>,
    ) -> bool {
        record.control_channel_uri == uri
            && record.account_key == account_key
            && record.agent_id.as_deref() == agent_id
    }

    /// Whether `uri` names a host this daemon started for exactly this account and, per-agent, this agent.
    pub(super) fn owned_by(&self, uri: &str, account_key: &str, agent_id: Option<&str>) -> bool {
        let Some((_, instance_id)) = parse_host_uri(uri) else {
            return false;
        };
        read_record(&self.config.state_dir.join(instance_id))
            .is_ok_and(|record| Self::record_matches_owner(&record, uri, account_key, agent_id))
    }

    pub(super) fn verify_reattach_homes(
        &self,
        uri: &str,
        key: &SessionKey,
    ) -> Result<(), ReattachRefused> {
        let (_, instance_id) = parse_host_uri(uri).ok_or(ReattachRefused::Mismatch)?;
        let record = read_record(&self.config.state_dir.join(instance_id))
            .map_err(|_| ReattachRefused::Mismatch)?;
        let dsd = self.config.daemon_state_dir();
        if self.backend.uses_contained_launch() {
            let expected_runtime_home =
                home::expected_agent_runtime_home(dsd, &key.agent_id, &key.account_key)
                    .map_err(|_| ReattachRefused::Mismatch)?;
            let expected_account_home = home::resolve_account_home(dsd, &key.account_key, &[])
                .map_err(|_| ReattachRefused::Mismatch)?;
            if record.runtime_home != expected_runtime_home
                || record.account_home != expected_account_home
            {
                return Err(ReattachRefused::Mismatch);
            }
        } else {
            let expected_account_home = home::resolve_account_home(dsd, &key.account_key, &[])
                .map_err(|_| ReattachRefused::Mismatch)?;
            if record.account_home != expected_account_home {
                return Err(ReattachRefused::Mismatch);
            }
        }
        Ok(())
    }
}

pub(super) fn write_record(dir: &Path, record: &HostRecord) -> Result<(), PoolError> {
    let bytes = serde_json::to_vec(record)
        .map_err(|err| PoolError::Launch(format!("encoding host record: {err}")))?;
    write_durably(dir, HOST_FILE, &bytes)
}

/// Reads a host's record, refusing one that is incomplete or of another isolation version.
pub(super) fn read_record(dir: &Path) -> Result<HostRecord, PoolError> {
    let bytes = read_own_file(dir, HOST_FILE)?
        .ok_or_else(|| PoolError::Launch(format!("no host record in {}", dir.display())))?;
    serde_json::from_slice::<HostRecord>(&bytes)
        .map_err(|err| err.to_string())
        .and_then(|record| match record.isolation_version {
            HOST_ISOLATION_VERSION if record.agent_id.is_some() && record.worktree.is_none() => {
                Err("per-agent host names no worktree".to_owned())
            }
            HOST_ISOLATION_VERSION => Ok(record),
            found => Err(format!(
                "isolation version {found}, expected {HOST_ISOLATION_VERSION}"
            )),
        })
        .map_err(|reason| {
            tracing::warn!(
                code = "opencode_host_record_refused",
                dir = %dir.display(),
                %reason,
                "refusing an opencode host whose record is not usable"
            );
            PoolError::Launch(format!(
                "unusable host record in {}: {reason}",
                dir.display()
            ))
        })
}

/// Removes a host's private instance dir, control-socket dir, and any external shared runtime home.
fn remove_instance(
    dir: &Path,
    socket_dir: Option<&Path>,
    shared_runtime_home: Option<&Path>,
) -> Option<std::io::Error> {
    std::iter::once(dir)
        .chain(socket_dir)
        .chain(shared_runtime_home)
        .filter_map(|dir| std::fs::remove_dir_all(dir).err())
        .find(|err| err.kind() != std::io::ErrorKind::NotFound)
}

pub(super) fn cleanup_host_instance(
    dir: &Path,
    socket_dir: Option<&Path>,
    shared_runtime_home: Option<&Path>,
    preserve_runtime_home: Option<&Path>,
) -> Option<std::io::Error> {
    let keep_dir = preserve_runtime_home.is_some_and(|rt| rt.starts_with(dir));
    let keep_shared = preserve_runtime_home
        .is_some_and(|rt| shared_runtime_home.is_some_and(|shared| rt.starts_with(shared)));
    if keep_dir {
        return socket_dir
            .and_then(|d| std::fs::remove_dir_all(d).err())
            .filter(|err| err.kind() != std::io::ErrorKind::NotFound);
    }
    remove_instance(
        dir,
        socket_dir,
        (!keep_shared).then_some(shared_runtime_home).flatten(),
    )
}

pub(super) fn binding_matches_launch(
    stored: &StoredBinding,
    uri: &str,
    launch: &SessionLaunch,
) -> bool {
    stored.control_channel_uri.as_deref() == Some(uri)
        && stored.session_bind_token == launch.session_bind_token
        && stored
            .external_session_id
            .as_deref()
            .is_none_or(|id| id == launch.external_session_id)
}

impl HostLauncher for OpenCodeLauncher {
    type Handle = Arc<OpenCodeHost>;

    fn start<'a>(
        &'a self,
        slot_key: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<Arc<OpenCodeHost>>, PoolError>> {
        Box::pin(async move {
            if !self.backend.uses_contained_launch() {
                return self.start_shared(slot_key, instance_id).await;
            }
            let agent = self.staged.lock().get(slot_key).cloned().ok_or_else(|| {
                PoolError::LaunchRefused(format!("opencode: no agent staged for host {slot_key}"))
            })?;
            self.start_contained(&agent, instance_id).await
        })
    }

    /// Trusts only the daemon-private record, which must name this exact URI; a control socket must sit in its agent's home.
    fn connect<'a>(
        &'a self,
        control_channel_uri: &'a str,
    ) -> Io<'a, Result<Arc<OpenCodeHost>, PoolError>> {
        Box::pin(async move {
            let (endpoint, instance_id) = parse_host_uri(control_channel_uri).ok_or_else(|| {
                PoolError::Launch(format!("not an opencode host uri: {control_channel_uri}"))
            })?;
            let dir = self.config.state_dir.join(&instance_id);
            let record = read_record(&dir)?;
            if record.control_channel_uri != control_channel_uri {
                return Err(PoolError::Launch(format!(
                    "host instance {instance_id} answers at another endpoint"
                )));
            }
            let password = read_own_file(&dir, PASSWORD_FILE)?
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| {
                    PoolError::Launch(format!(
                        "host instance {instance_id} has no usable password"
                    ))
                })?;
            let mut host = self.host(endpoint, dir.clone(), password.trim())?;
            host.worktree = record.worktree;
            if record.agent_id.is_none() && !record.runtime_home.starts_with(&dir) {
                host.shared_runtime_home = Some(record.runtime_home.clone());
            }
            if let Endpoint::Unix(sock) = &host.endpoint {
                let agent_id = record.agent_id.as_deref().ok_or_else(|| {
                    PoolError::Launch(format!("contained host {instance_id} names no agent"))
                })?;
                let home = std::fs::canonicalize(self.config.daemon_state_dir())
                    .map_err(|err| PoolError::Launch(format!("daemon state dir: {err}")))
                    .and_then(|state| agent_home_dir(&state, agent_id).map_err(launch_error))?;
                if !sock.starts_with(&home) {
                    return Err(PoolError::Launch(format!(
                        "control socket {} is not in agent {agent_id}'s home",
                        sock.display()
                    )));
                }
                host.socket_dir = sock.parent().map(Path::to_path_buf);
                host.pid = record.launcher.ok_or_else(|| {
                    PoolError::Launch(format!("contained host {instance_id} has no launcher pid"))
                })?;
            }
            self.identify(&mut host).await?;
            if let Some(acct_home) = &record.account_home {
                host.oauth_lease = self.oauth_leases.lease_for_reattached(
                    acct_home,
                    &record.runtime_home,
                    &instance_id,
                    &host.pid,
                )?;
            }
            Ok(Arc::new(host))
        })
    }

    fn is_alive(&self, handle: &Arc<OpenCodeHost>) -> bool {
        self.backend.is_alive(&handle.pid)
    }

    fn stop<'a>(&'a self, handle: &'a Arc<OpenCodeHost>) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            // `is_alive` folds an unprovable liveness into false, so only the backend's stop may prove exit.
            self.backend.stop(&handle.pid).await?;
            let preserve_rt = match &handle.oauth_lease {
                Some(lease) => {
                    let outcome = self.oauth_leases.release_after_stop(lease)?;
                    (outcome == oauth_lease::WriteBackOutcome::DeferredReloginActive)
                        .then_some(lease.runtime_home.as_path())
                }
                None => None,
            };
            match cleanup_host_instance(
                &handle.dir,
                handle.socket_dir.as_deref(),
                handle.shared_runtime_home.as_deref(),
                preserve_rt,
            ) {
                Some(err) => Err(PoolError::Launch(format!("removing host directory: {err}"))),
                None => Ok(()),
            }
        })
    }

    fn write_binding<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let stored = StoredBinding::from(binding);
            let _sidecar = self.sidecar.lock();
            let mut held = handle.recorded_bindings()?;
            if held.contains(&stored) {
                return Ok(());
            }
            held.retain(|held| held.session_bind_token != stored.session_bind_token);
            held.push(stored);
            handle.write_bindings(&held)
        })
    }

    /// Only a live sidecar binding is ever held; the live host then names the session tagged with it.
    fn lookup<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>> {
        Box::pin(async move {
            if read_record(&handle.dir).is_err() {
                return Ok(HostLookup::Unknown);
            }
            let token = &binding.session_bind_token;
            let Some(stored) = handle
                .read_bindings()?
                .into_iter()
                .find(|stored| stored.session_bind_token == *token && !stored.unbound)
            else {
                return Ok(HostLookup::Unknown);
            };
            let path = format!("/api/session?limit=50&search={}", token.replace(':', "%3A"));
            let found = handle
                .call(Method::GET, &path, None)
                .await?
                .ok("search sessions")?;
            let sessions = found["data"].as_array().ok_or_else(|| {
                PoolError::Launch("opencode: session search reply has no data list".into())
            })?;
            let binding = SessionBinding::from(stored);
            let external_session_id = sessions
                .iter()
                .find(|session| tag_matches(session, &binding))
                .and_then(|session| session["id"].as_str().map(str::to_owned));
            Ok(HostLookup::Held(HostBinding {
                binding,
                external_session_id,
            }))
        })
    }

    fn stored_binding<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .read_bindings()?
                .into_iter()
                .find(|stored| stored.session_bind_token == session_bind_token)
                .map(|stored| DurableBinding {
                    unbound: stored.unbound,
                    binding: stored.into(),
                }))
        })
    }

    fn open_bindings<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
    ) -> Io<'a, Result<Vec<SessionBinding>, PoolError>> {
        Box::pin(async move { self.open_bindings_in_dir(&handle.dir) })
    }

    fn remove_binding<'a>(
        &'a self,
        handle: &'a Arc<OpenCodeHost>,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let _sidecar = self.sidecar.lock();
            let mut held = handle.recorded_bindings()?;
            held.retain(|held| held.session_bind_token != binding.session_bind_token);
            held.push(StoredBinding {
                unbound: true,
                ..StoredBinding::from(binding)
            });
            handle.write_bindings(&held)
        })
    }
}

#[cfg(test)]
#[path = "open_bindings_tests.rs"]
mod open_bindings_tests;
