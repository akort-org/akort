use akort_providers::cli_login::CliLogin;
use akort_providers::cli_probe::{CliProbe, DEADLINE, Step};
use akort_providers::lowest_version;
use akort_providers::pool::Ended;

use super::*;

mod start;

/// Starts one contained `codex app-server --listen unix://…` per agent, in its own process group.
pub struct CodexLauncher {
    pub(super) config: CodexConfig,
    pub(super) host: Arc<dyn ProcessHost>,
    /// Verified `CODEX_HOME` per host slot.
    pub(super) account_homes: Mutex<HashMap<String, PinnedHome>>,
    /// Set by `prepare` before `ensure`, so `start` knows the one agent its sandbox holds.
    pub(super) contexts: Mutex<HashMap<String, HostContext>>,
}

/// What lets Codex work past Akort, where `config/read` shows it, and the one answer that confirms it is off; only the command line outranks home and repository.
const KEPT_OFF: [(&str, &str, &str); 3] = [
    ("agents.enabled", "/config/agents/enabled", "false"),
    ("features.goals", "/config/features/goals", "false"),
    // Codex leaves its value out and names what set it: our command line, unless something overrules us.
    (
        "tools.experimental_request_user_input.enabled",
        "/origins/tools.experimental_request_user_input.enabled/name/type",
        r#""sessionFlags""#,
    ),
];

/// The names of [`KEPT_OFF`], and that no project is trusted, for the record of a host that was started so.
pub(super) fn kept_off() -> Vec<String> {
    let settings = KEPT_OFF.iter().map(|(setting, ..)| *setting);
    let all = settings.chain(["trusted projects"]);
    all.map(str::to_owned).collect()
}

/// The settings of [`KEPT_OFF`] that the host does not confirm as off; nothing else of its answer leaves here.
async fn not_kept_off(conn: &Conn) -> Result<Vec<&'static str>, RpcError> {
    let config = match conn.request("config/read", json!({})).await {
        Ok(config) => config,
        // It cannot say what is in force, so nothing is.
        Err(RpcError::Rejected(..)) => Value::Null,
        Err(error) => return Err(error),
    };
    Ok(unconfirmed(&config))
}

/// The settings of [`KEPT_OFF`] for which `config` does not hold exactly the answer that confirms them.
pub(super) fn unconfirmed(config: &Value) -> Vec<&'static str> {
    KEPT_OFF
        .iter()
        .filter(|(_, at, off)| config.pointer(at).map(Value::to_string).as_deref() != Some(*off))
        .map(|(setting, ..)| *setting)
        .collect()
}

/// Refuses a new host that does not confirm [`KEPT_OFF`].
async fn ensure_kept_off(conn: &Conn) -> Result<(), PoolError> {
    let on = not_kept_off(conn)
        .await
        .map_err(|error| error.into_pool("config/read"))?;
    if on.is_empty() {
        return Ok(());
    }
    let version = match conn.version() {
        Some((major, minor, patch)) => format!("{major}.{minor}.{patch}"),
        None => "(version unknown)".to_owned(),
    };
    Err(PoolError::LaunchRefused(format!(
        "Codex {version} does not keep {} off. It could work past Akort or ask where nobody sees it, so this \
         agent was not started. Look for an update of Akort.",
        on.join(" and ")
    )))
}

impl CodexLauncher {
    pub(super) fn new(config: CodexConfig, host: Arc<dyn ProcessHost>) -> Self {
        Self {
            config,
            host,
            account_homes: Mutex::new(HashMap::new()),
            contexts: Mutex::new(HashMap::new()),
        }
    }

    /// The agent's `mcp.sock`, from the launch or its state-dir layout; `None` only when no bridge needs it and it is absent.
    fn mcp_sock(&self, key: &SessionKey, spec: &LaunchSpec) -> Result<Option<PathBuf>, PoolError> {
        let endpoint = match spec
            .env
            .get(ENV_MCP_SOCK)
            .map(|endpoint| endpoint.trim())
            .filter(|endpoint| !endpoint.is_empty())
        {
            Some(endpoint) => PathBuf::from(endpoint),
            None => PathBuf::from(agent_mcp_endpoint(
                &self.config.daemon_state(),
                &key.agent_id,
            )?),
        };
        let endpoint = canonical_socket(&endpoint);
        match (endpoint.exists(), &self.config.mcp_bridge) {
            (true, _) => Ok(Some(endpoint)),
            (false, None) => Ok(None),
            (false, Some(_)) => Err(PoolError::LaunchRefused(format!(
                "codex: agent MCP socket {} is missing; refusing an MCP-less host",
                endpoint.display()
            ))),
        }
    }

    pub(super) fn host_context(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<HostContext, PoolError> {
        Ok(HostContext {
            account_key: key.account_key.clone(),
            agent_id: key.agent_id.clone(),
            rw_dirs: checkout_mounts(&spec.env, &self.config.daemon_state())?,
            start: host_start(spec),
            mcp_sock: self.mcp_sock(key, spec)?,
            bearer: spec
                .env
                .get(ENV_AGENT_TOKEN)
                .map(|bearer| bearer.trim())
                .filter(|bearer| !bearer.is_empty())
                .map(|bearer| Zeroizing::new(bearer.to_owned())),
            folder_env: launch_folder_env(&spec.env),
        })
    }

    /// The `mcp_servers.akort` overrides a thread is opened with; `None` without a bridge, refused without a bearer.
    pub(super) fn thread_mcp_config(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<Option<Value>, PoolError> {
        let Some(bridge) = &self.config.mcp_bridge else {
            return Ok(None);
        };
        let bearer = spec
            .env
            .get(ENV_AGENT_TOKEN)
            .map(|bearer| bearer.trim())
            .filter(|bearer| !bearer.is_empty())
            .ok_or_else(|| {
                PoolError::LaunchRefused(
                    "codex: launch carries no agent bearer; refusing an MCP-less session".into(),
                )
            })?;
        let endpoint = self.mcp_sock(key, spec)?.ok_or_else(|| {
            PoolError::LaunchRefused(
                "codex: no agent MCP socket; refusing an MCP-less session".into(),
            )
        })?;
        Ok(Some(json!({
            "mcp_servers.akort.command": bridge.command,
            "mcp_servers.akort.args": bridge_args(bridge, &endpoint),
            "mcp_servers.akort.env": { ENV_AGENT_TOKEN: bearer },
        })))
    }

    /// The bubblewrap spec of `context`'s host: its worktree, socket-only dir, `CODEX_HOME`, sockets and programs.
    /// The daemon-private instance dir is never part of it.
    pub(super) fn sandbox(
        &self,
        context: &HostContext,
        daemon_state: &Path,
        socket_dir: &Path,
        codex_home: &Path,
    ) -> Result<WorkerSandboxSpec, PoolError> {
        let config = &self.config;
        let sock_dir =
            ensure_agent_socket_dir(daemon_state, &context.agent_id).map_err(launch_error)?;
        let codex_home = std::fs::canonicalize(codex_home).map_err(|error| {
            PoolError::Launch(format!("codex: {}: {error}", codex_home.display()))
        })?;
        let codex_home = codex_home.as_path();
        let mut sandbox = WorkerSandboxSpec::new(&context.agent_id, &context.start.cwd, &sock_dir)
            .with_allow_uncontained_local_workers(
                config.containment.allow_uncontained_local_workers,
            )
            .with_rw_path(socket_dir);
        if let Some(mcp_sock) = &context.mcp_sock {
            sandbox = sandbox.with_mcp_sock_path(mcp_sock);
        }
        match (config.egress_proxy, &config.bridge_path) {
            (true, None) => {
                return Err(PoolError::LaunchRefused(
                    "codex: egress proxy requires a bridge_path; refusing a launch without egress control"
                        .into(),
                ));
            }
            (true, Some(bridge)) => {
                sandbox = sandbox
                    .with_network_mode(NetworkMode::EgressProxy {
                        egress_sock_path: sock_dir.join(EGRESS_SOCKET_FILE),
                    })
                    .with_egress_forwarder(bridge);
            }
            (false, _) => {}
        }
        sandbox = match state_owned_home(daemon_state, &context.agent_id, codex_home) {
            true => sandbox.with_rw_path(codex_home),
            false => sandbox.with_allowed_rw_path(codex_home),
        };
        for dir in &context.rw_dirs {
            sandbox = sandbox.with_allowed_rw_path(dir);
        }
        let bridge = config
            .mcp_bridge
            .as_ref()
            .map(|bridge| Path::new(&bridge.command));
        sandbox = sandbox.with_cli_program(&config.binary);
        if let Some(bridge) = bridge.and_then(resolve_program)
            && !is_os_ro_mounted(&bridge, daemon_state)
        {
            sandbox = sandbox.with_allowed_ro_path(bridge);
        }
        for (name, value) in config.env.iter().chain(&context.folder_env) {
            if name != ENV_AGENT_TOKEN && name != ENV_CODEX_HOME {
                if name == ENV_FOLDERS_MANIFEST {
                    sandbox = sandbox.with_ro_state_file(value.clone());
                }
                sandbox = sandbox.with_extra_env(name.clone(), value.clone());
            }
        }
        if let Some(bearer) = &context.bearer {
            sandbox = sandbox.with_agent_bearer_token(bearer.as_str());
        }
        Ok(sandbox.with_extra_env(ENV_CODEX_HOME, codex_home.to_string_lossy()))
    }

    /// Locates `uri`'s host, whose records are in `state_dir/<instance_id>`.
    pub(super) fn locate(&self, uri: &str) -> Result<HostDirs, PoolError> {
        let address = HostAddress::parse(uri)
            .ok_or_else(|| PoolError::Launch(format!("codex: not a codex host URI: {uri}")))?;
        let state_dir = std::path::absolute(&self.config.state_dir).map_err(|error| {
            PoolError::Launch(format!(
                "codex: state_dir {}: {error}",
                self.config.state_dir.display()
            ))
        })?;
        let meta = state_dir.join(&address.instance_id);
        Ok(HostDirs { address, meta })
    }

    /// Refuses a socket dir that is not `agent-home/<agent_id>/cx/<id>` for the agent its record names.
    fn verify_host_dir(&self, dir: &Path, agent_id: &str) -> Result<(), PoolError> {
        let refused = || {
            PoolError::LaunchRefused(format!(
                "codex: host dir {} is not inside agent {agent_id}'s home",
                dir.display()
            ))
        };
        let hosts = agent_home_dir(&self.config.daemon_state(), agent_id)
            .map_err(|_| refused())?
            .join(HOSTS_DIR);
        let parent = dir.parent().map(std::fs::canonicalize);
        match (parent, std::fs::canonicalize(hosts)) {
            (Some(Ok(parent)), Ok(hosts)) if parent == hosts => Ok(()),
            _ => Err(refused()),
        }
    }

    /// `account_key`'s pin after demoting a `Live` pin whose host provably exited.
    fn current_pin(
        &self,
        homes: &mut HashMap<String, PinnedHome>,
        account_key: &str,
    ) -> Option<PinnedHome> {
        if let Some(PinnedHome::Live {
            home,
            pid,
            start_identity,
        }) = homes.get(account_key)
            && matches!(
                self.host.inspect(*pid, start_identity),
                Liveness::Exited | Liveness::Reused
            )
        {
            let home = PinnedHome::Prepared(home.clone());
            homes.insert(account_key.to_owned(), home);
        }
        homes.get(account_key).cloned()
    }

    /// Demotes `account_key`'s `Live` pin for exactly `pid` once that host is stopped.
    fn retire_pin(&self, account_key: &str, pid: u32) {
        let mut homes = self.account_homes.lock();
        if let Some(PinnedHome::Live {
            home, pid: live, ..
        }) = homes.get(account_key)
            && *live == pid
        {
            let home = PinnedHome::Prepared(home.clone());
            homes.insert(account_key.to_owned(), home);
        }
    }

    /// Drops `account_key`'s `Prepared` pin (`pid: None`) or its `Live` pin for exactly `pid`.
    fn unpin(&self, account_key: &str, pid: Option<u32>) {
        let mut homes = self.account_homes.lock();
        let matches = match (homes.get(account_key), pid) {
            (Some(PinnedHome::Prepared(_)), None) => true,
            (Some(PinnedHome::Live { pid: live, .. }), Some(pid)) => *live == pid,
            _ => false,
        };
        if matches {
            homes.remove(account_key);
        }
    }

    /// Refuses while `account_key`'s `Live` pin names a host not yet proven exited, so a start never overwrites it.
    pub(super) fn refuse_live_pin(
        &self,
        homes: &mut HashMap<String, PinnedHome>,
        account_key: &str,
    ) -> Result<(), PoolError> {
        match self.current_pin(homes, account_key) {
            Some(PinnedHome::Live { .. }) => Err(PoolError::Launch(
                "codex: waiting for previous live-pinned host to exit".into(),
            )),
            Some(PinnedHome::Prepared(_)) | None => Ok(()),
        }
    }

    /// Pins `account_key` to the verified live host `record` unless another live host already holds the pin.
    fn pin_live(&self, record: &HostRecord, home: &Path) {
        let mut homes = self.account_homes.lock();
        let slot = record.slot();
        if !matches!(
            self.current_pin(&mut homes, &slot),
            Some(PinnedHome::Live { .. })
        ) {
            homes.insert(
                slot,
                PinnedHome::Live {
                    home: home.to_path_buf(),
                    pid: record.pid,
                    start_identity: record.start_identity.clone(),
                },
            );
        }
    }

    /// `account_key`'s verified home for the host in `slot`, pinned per slot so one host never serves two homes.
    pub(super) fn resolve_and_verify_account_home(
        &self,
        account_key: &str,
        slot: &str,
        spec_env: Option<&BTreeMap<String, String>>,
        extra_path: Option<&Path>,
    ) -> Result<Option<PathBuf>, PoolError> {
        let env_homes: Vec<&str> = [
            self.config.env.get("HOME").map(String::as_str),
            spec_env.and_then(|env| env.get("HOME").map(String::as_str)),
        ]
        .into_iter()
        .flatten()
        .collect();
        let extra_user_homes: Vec<&Path> = env_homes.iter().map(|home| Path::new(*home)).collect();
        let refused = |reason: String| PoolError::LaunchRefused(format!("codex: {reason}"));
        let verify = |path: &Path| {
            akort_daemon_routing::routing::accounts::verify_isolated_cli_home(
                path,
                &extra_user_homes,
            )
            .map_err(refused)
        };
        let abs_state_dir = std::path::absolute(&self.config.state_dir).map_err(|error| {
            refused(format!(
                "state_dir {} does not resolve: {error}",
                self.config.state_dir.display()
            ))
        })?;
        verify(&abs_state_dir)?;
        if let Some(dir) = extra_path {
            let abs = std::path::absolute(dir).map_err(|error| {
                refused(format!(
                    "instance dir {} does not resolve: {error}",
                    dir.display()
                ))
            })?;
            verify(&abs)?;
        }

        let spec_home = spec_env.and_then(|env| env.get(ENV_CODEX_HOME));
        let cfg_home = self.config.env.get(ENV_CODEX_HOME);
        if let (Some(spec_home), Some(cfg_home)) = (spec_home, cfg_home)
            && spec_home != cfg_home
        {
            return Err(PoolError::LaunchRefused(
                "codex: launch spec CODEX_HOME conflicts with adapter config".into(),
            ));
        }
        let pinned = {
            let mut homes = self.account_homes.lock();
            self.current_pin(&mut homes, slot)
        };
        let pinned_home = match pinned {
            Some(PinnedHome::Live { home, .. }) => Some(home),
            Some(PinnedHome::Prepared(home)) if extra_path.is_some() => Some(home),
            Some(PinnedHome::Prepared(_)) | None => None,
        };
        let explicit = spec_home.or(cfg_home).map(PathBuf::from).or(pinned_home);

        let daemon_state = self.config.daemon_state();
        if std::fs::symlink_metadata(&daemon_state).is_err() {
            std::fs::create_dir_all(&daemon_state).map_err(|error| {
                refused(format!("state dir {}: {error}", daemon_state.display()))
            })?;
        }
        let resolved = akort_daemon_routing::routing::accounts::resolve_and_verify_launch_home(
            &daemon_state,
            "codex",
            account_key,
            explicit.as_deref(),
            &extra_user_homes,
        )
        .map_err(refused)?;
        let effective_home = match resolved {
            Some(home) => Some(home),
            None => match extra_path {
                Some(socket_dir) => {
                    let fallback = fallback_codex_home(socket_dir).map_err(|error| {
                        refused(format!(
                            "instance dir {} does not resolve: {error}",
                            socket_dir.display()
                        ))
                    })?;
                    verify(&fallback)?;
                    Some(fallback)
                }
                None => None,
            },
        };
        if let Some(effective_home) = &effective_home {
            let mut homes = self.account_homes.lock();
            match self.current_pin(&mut homes, slot) {
                Some(PinnedHome::Live { home, .. }) if home != *effective_home => {
                    return Err(PoolError::LaunchRefused(
                        "codex: account host is already bound to a different CODEX_HOME".into(),
                    ));
                }
                Some(PinnedHome::Live { .. }) => {}
                Some(PinnedHome::Prepared(_)) | None if extra_path.is_none() => {
                    homes.insert(
                        slot.to_owned(),
                        PinnedHome::Prepared(effective_home.clone()),
                    );
                }
                Some(PinnedHome::Prepared(_)) | None => {}
            }
        }
        Ok(effective_home)
    }

    pub(super) fn record_of(dir: &Path) -> Result<HostRecord, PoolError> {
        let unusable = |error: &dyn std::fmt::Display| {
            PoolError::Unverified(format!("codex host record: {error}"))
        };
        let bytes = super::host::RecordDir::open(dir, &[])
            .and_then(|dir| dir.map_or(Ok(None), |dir| dir.read(HOST_FILE)))
            .map_err(|error| unusable(&error))?
            .ok_or_else(|| unusable(&format!("none in {}", dir.display())))?;
        serde_json::from_slice(&bytes).map_err(|error| unusable(&error))
    }

    /// The record of the host at `dirs` that verifies for `expected`'s account and agent, or for its own record's when `None`.
    pub(super) fn verify_reattach_dir(
        &self,
        dirs: &HostDirs,
        expected: Option<&SessionKey>,
    ) -> Result<HostRecord, PoolError> {
        let record = Self::record_of(&dirs.meta)?;
        if let Some(expected) = expected
            && record.account_key != expected.account_key
        {
            return Err(PoolError::LaunchRefused(
                "codex: host record belongs to a different account".into(),
            ));
        }
        if expected.is_some_and(|expected| expected.agent_id != record.agent_id) {
            return Err(PoolError::LaunchRefused(
                "codex: host record belongs to a different agent".into(),
            ));
        }
        if record.socket != dirs.address.socket {
            return Err(PoolError::LaunchRefused(
                "codex: host record names another control socket".into(),
            ));
        }
        let socket_dir = dirs.address.socket_dir();
        self.verify_host_dir(socket_dir, &record.agent_id)?;
        let expected_home = self
            .resolve_and_verify_account_home(
                &record.account_key,
                &record.slot(),
                None,
                Some(socket_dir),
            )?
            .ok_or_else(|| {
                PoolError::LaunchRefused("codex: failed to resolve isolated CODEX_HOME".into())
            })?;
        if record.codex_home != expected_home {
            return Err(PoolError::LaunchRefused(
                "codex: host CODEX_HOME does not match the account's verified home".into(),
            ));
        }
        let extra_user_homes: Vec<&Path> = self
            .config
            .env
            .get("HOME")
            .map(|home| Path::new(home.as_str()))
            .into_iter()
            .collect();
        akort_daemon_routing::routing::accounts::verify_isolated_cli_home(
            &record.codex_home,
            &extra_user_homes,
        )
        .map_err(|reason| PoolError::LaunchRefused(format!("codex: {reason}")))?;
        if self.host.inspect(record.pid, &record.start_identity) == Liveness::Alive {
            self.pin_live(&record, &record.codex_home);
        }
        Ok(record)
    }

    pub(super) fn host_exited(&self, record: &HostRecord) -> bool {
        matches!(
            self.host.inspect(record.pid, &record.start_identity),
            Liveness::Exited | Liveness::Reused
        )
    }

    /// For a host that fails reattach verification: whether `account_key`'s `binding` on it is provably gone, by the
    /// host's exit or the exact binding's durable unbind.
    pub(super) fn unverified_binding_gone(
        &self,
        dir: &Path,
        account_key: &str,
        binding: &SessionBinding,
    ) -> bool {
        let Ok(record) = Self::record_of(dir) else {
            return false;
        };
        if record.account_key != account_key {
            return false;
        }
        self.host_exited(&record)
            || Bindings(dir).unbound(binding).unwrap_or_else(|error| {
                tracing::warn!(code = "codex_binding_record_unreadable", %error, "an unreadable binding record proves nothing gone");
                false
            })
    }

    /// Detached teardown on a host that fails reattach verification: the exact binding is durably unbound over a
    /// teardown-only connection that is never published into the supervisor.
    pub(super) async fn retire_detached_unverified_binding(
        &self,
        uri: &str,
        session_bind_token: &str,
        external_session_id: &str,
    ) -> Result<TerminateOutcome, PoolError> {
        transport::supported()?;
        let unproven = |detail: &str| {
            PoolError::BindingMismatch(format!(
                "codex: no host proof that binding {session_bind_token} is gone: {detail}"
            ))
        };
        let dirs = self.locate(uri)?;
        let record = Self::record_of(&dirs.meta)?;
        if self.host_exited(&record) {
            return Ok(TerminateOutcome::NotRunning);
        }
        let stored = Bindings(&dirs.meta)
            .read(session_bind_token)?
            .filter(|stored| {
                stored.session_bind_token == session_bind_token
                    && stored.control_channel_uri.as_deref() == Some(uri)
            })
            .ok_or_else(|| {
                PoolError::Unverified(format!(
                    "codex: no binding record for {session_bind_token} on {uri}"
                ))
            })?;
        if stored
            .thread_id
            .as_deref()
            .is_some_and(|thread_id| thread_id != external_session_id)
        {
            return Err(unproven("the binding names another thread"));
        }
        if stored.unbound {
            return Ok(TerminateOutcome::Unbound);
        }
        let conn = Conn::open(
            &dirs.address.socket,
            self.config.request_timeout,
            self.config.ingress(),
        )
        .await
        .map_err(|error| PoolError::Launch(format!("codex: {error}")))?;
        unbind_over_teardown_conn(
            CodexHost::teardown(dirs, conn),
            &stored.binding(),
            external_session_id,
        )
        .await
    }

    fn signal(&self, record: &HostRecord) -> Result<TerminateOutcome, PoolError> {
        let leader = SessionLaunch {
            pid: Some(record.pid),
            start_identity: Some(record.start_identity.clone()),
            external_session_id: String::new(),
            control_channel_uri: None,
            session_bind_token: String::new(),
            process_group_token: None,
        };
        terminate_verified(self.host.as_ref(), &leader)
    }

    /// A Codex below the lowest version ends at once, because it does not know every setting of Akort's. So its version is asked only then, in a home of its own.
    async fn ensure_new_enough(&self, launched: &Path) -> Result<(), PoolError> {
        let probe = CliProbe {
            cli: CliLogin {
                harness_key: "codex",
                product: "Codex",
                args: &[],
                binary: launched.to_owned(),
                search_path: self.config.search_path.clone(),
            },
            args: &["--version"],
            home_env: ENV_CODEX_HOME,
            deadline: DEADLINE,
        };
        // Only "codex-cli 0.180.0"; a banner before it is passed over.
        let version = |line: &[u8]| {
            let line = String::from_utf8_lossy(line);
            let told = line.trim_end().strip_prefix("codex-cli ");
            let told = told.filter(|told| lowest_version::Version::read(told).is_some());
            told.map_or(Step::Skip, |told| Step::Done(told.to_owned()))
        };
        let (program, needed) = ("Codex", lowest_version::CODEX);
        match probe.run(Vec::new(), version).await {
            Ok(version) if lowest_version::reached(&version, needed) => Ok(()),
            Ok(_) => {
                let why = Ended::TooOld { program, needed };
                Err(PoolError::LaunchRefused(why.to_string()))
            }
            Err(error) => {
                tracing::warn!(code = "codex_version_unknown", %error, "a codex that did not start does not tell its version");
                Ok(())
            }
        }
    }

    async fn await_ready(
        &self,
        dirs: &HostDirs,
        record: &HostRecord,
        launched: Option<&Path>,
    ) -> Result<Arc<Conn>, PoolError> {
        let deadline = Instant::now() + self.config.startup_timeout;
        let mut delay = Duration::from_millis(10);
        loop {
            let last = match Conn::open(
                &dirs.address.socket,
                self.config.request_timeout,
                self.config.ingress(),
            )
            .await
            {
                Ok(conn) => return ensure_kept_off(&conn).await.map(|()| conn),
                Err(error) => error,
            };
            if self.host.inspect(record.pid, &record.start_identity) != Liveness::Alive {
                // An end that is not proven says nothing about the version.
                if let (true, Some(launched)) = (self.host_exited(record), launched) {
                    self.ensure_new_enough(launched).await?;
                }
                return Err(PoolError::NeverRan(NotRun::ExitedUnready {
                    adapter: "codex",
                    log: dirs.meta.join(LOG_FILE),
                }));
            }
            if Instant::now() >= deadline {
                return Err(PoolError::Launch(format!(
                    "codex app-server not ready after {:?}: {last}",
                    self.config.startup_timeout
                )));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(250));
        }
    }
}
