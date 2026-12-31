use super::*;

impl ClaudeCli {
    pub(super) async fn launch(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
        resume: Option<&str>,
    ) -> Result<SessionLaunch, PoolError> {
        let config = &self.config;
        let state_dir = config.state_dir.as_deref().ok_or_else(|| {
            PoolError::LaunchRefused("claude: no daemon state_dir configured".into())
        })?;
        let bridge = config.mcp_bridge.as_ref().ok_or_else(|| {
            PoolError::LaunchRefused(
                "claude: no MCP bridge configured; refusing an MCP-less session".into(),
            )
        })?;
        let egress_bridge = match (config.egress_proxy, config.bridge_path.as_ref()) {
            (true, None) => {
                return Err(PoolError::LaunchRefused(
                    "claude: egress proxy requires a bridge_path; refusing a launch without egress control"
                        .into(),
                ));
            }
            (true, Some(path)) => Some(path),
            (false, _) => None,
        };
        let sock_dir = agent_socket_dir(state_dir, &key.agent_id).map_err(launch_error)?;
        let mcp_sock = sock_dir.join(MCP_SOCKET_FILE);
        let extra_user_homes: Vec<&Path> = spec
            .env
            .get("HOME")
            .map(|home| Path::new(home.as_str()))
            .into_iter()
            .collect();
        let explicit_home = spec
            .env
            .get(ENV_CLAUDE_CONFIG_DIR)
            .map(|dir| Path::new(dir.as_str()));
        let claude_home =
            match akort_daemon_routing::routing::accounts::resolve_and_verify_launch_home(
                state_dir,
                "claude",
                &key.account_key,
                explicit_home,
                &extra_user_homes,
            )
            .map_err(|reason| PoolError::LaunchRefused(format!("claude: {reason}")))?
            {
                Some(resolved) => resolved,
                None => {
                    // claude keeps its session store under CLAUDE_CONFIG_DIR; it must outlive the process for `--resume`.
                    let home =
                        ensure_agent_home_dir(state_dir, &key.agent_id).map_err(launch_error)?;
                    akort_daemon_routing::routing::accounts::verify_isolated_cli_home(
                        &home,
                        &extra_user_homes,
                    )
                    .map_err(|reason| PoolError::LaunchRefused(format!("claude: {reason}")))?;
                    home
                }
            };
        let external_session_id =
            resume.map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned);
        let args = launch_args(
            config,
            bridge,
            &mcp_sock,
            spec,
            resume,
            &external_session_id,
        );

        let sandbox = build_sandbox_spec(
            config,
            key,
            spec,
            &sock_dir,
            &mcp_sock,
            &claude_home,
            egress_bridge.map(PathBuf::as_path),
        );

        refuse_hidden_program("claude", &config.containment, &sandbox, &config.binary)?;

        #[cfg(unix)]
        if let Some(shim_binary) = config.shim_binary.as_deref() {
            return self
                .launch_via_shim(
                    key,
                    binding,
                    resume.is_some(),
                    state_dir,
                    shim_binary,
                    external_session_id,
                    sandbox,
                    &args,
                )
                .await;
        }

        let io = SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
        };
        let contained = launch_contained(&config.containment, &sandbox, &config.binary, &args, io)
            .map_err(launch_error)?;
        let mut child = contained.child;
        let identity = child
            .id()
            .and_then(|pid| ProcfsHost::start_identity(pid).map(|identity| (pid, identity)));
        let Some((pid, start_identity)) = identity else {
            let _ = child.start_kill();
            return Err(PoolError::Launch(
                "claude: launched process has no verifiable identity".into(),
            ));
        };
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.start_kill();
            return Err(PoolError::Launch("claude: stdio pipes missing".into()));
        };

        let launch = SessionLaunch {
            pid: Some(pid),
            start_identity: Some(start_identity),
            external_session_id: external_session_id.clone(),
            control_channel_uri: None,
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: own_process_group(pid),
        };
        let session = Arc::new(Session {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(binding.session_gen),
            model: Mutex::new(String::new()),
            external_session_id,
            program: config.binary.clone(),
            transport: SessionTransport::Direct {
                stdin: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
                child: Box::new(tokio::sync::Mutex::new(child)),
            },
            book: Mutex::new(TurnBook::default()),
            io_tasks: Mutex::new(Vec::new()),
            mode: Some(contained.mode),
            last_words: watch::Sender::default(),
        });
        let reader = tokio::spawn(read_stream(session.clone(), stdout, self.observer.clone()));
        let drain = tokio::spawn(drain_stderr(session.clone(), stderr));
        session.io_tasks.lock().extend([reader, drain]);
        tracing::info!(
            agent_id = %key.agent_id,
            session = %launch.external_session_id,
            resumed = resume.is_some(),
            mode = ?contained.mode,
            "claude session launched"
        );
        self.sessions
            .lock()
            .insert(launch.session_bind_token.clone(), session);
        Ok(launch)
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    async fn launch_via_shim(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        resumed: bool,
        state_dir: &Path,
        shim_binary: &Path,
        external_session_id: String,
        sandbox: WorkerSandboxSpec,
        args: &[String],
    ) -> Result<SessionLaunch, PoolError> {
        let shims_dir = ensure_shims_dir(state_dir, "claude")?;
        let (shim_id, control_channel_uri) = match binding.control_channel_uri.as_deref() {
            Some(uri) => (
                akort_shim::parse_shim_uri(uri)
                    .map_err(|err| PoolError::LaunchRefused(format!("claude: {err}")))?,
                Some(uri.to_owned()),
            ),
            None => {
                let id = akort_shim::ShimId::new();
                let uri = akort_shim::shim_uri(&id);
                (id, Some(uri))
            }
        };
        let socket = akort_shim::socket_path(state_dir, &shim_id)
            .map_err(|err| PoolError::LaunchRefused(format!("claude: {err}")))?;
        let stderr_log = shims_dir.join(format!("{}.log", shim_id.as_str()));
        let resolved_shim = resolve_shim_binary(shim_binary, "claude")?;
        let shim_cmd = akort_shim::ShimCommand {
            binary: resolved_shim,
            socket: socket.clone(),
            bind_token: binding.session_bind_token.clone(),
            label: external_session_id.clone(),
            stdio: akort_shim::StdioMode::Pipe,
            orphan_timeout: Some(akort_shim::DEFAULT_ORPHAN_TIMEOUT),
            ring_bytes: akort_shim::DEFAULT_RING_BYTES,
            stderr_log: Some(stderr_log.clone()),
        };
        let sandbox = sandbox.with_supervisor(shim_cmd.argv());
        let io = SpawnIo {
            stdin: Stdio::null(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        let mut contained = spawn_contained(
            &self.config.containment,
            &sandbox,
            &self.config.binary,
            args,
            io,
        )
        .map_err(launch_error)?
        .ready_async()
        .await
        .map_err(launch_error)?;
        let identity = contained
            .child
            .id()
            .and_then(|pid| ProcfsHost::start_identity(pid).map(|identity| (pid, identity)));
        let Some((pid, start_identity)) = identity else {
            contained.kill_process_group();
            let _ = contained.child.wait().await;
            return Err(PoolError::Launch(
                "claude: launched shim has no verifiable identity".into(),
            ));
        };

        let (client, welcome) = match connect_shim_with_retry(
            &socket,
            &binding.session_bind_token,
            &mut contained.child,
        )
        .await
        {
            Ok(connected) => connected,
            Err(error) => {
                contained.kill_process_group();
                let exited = contained.child.wait().await.is_ok();
                return Err(match (exited, error) {
                    (false, _) => PoolError::MayStillRun(Some(StrayProcess {
                        pid,
                        start_identity,
                    })),
                    (true, PoolError::Launch(_)) => PoolError::NeverRan(NotRun::ExitedUnready {
                        adapter: "claude",
                        log: stderr_log,
                    }),
                    (true, error) => error,
                });
            }
        };
        let welcome_valid = welcome.version == akort_shim::PROTOCOL_VERSION
            && welcome.mode == akort_shim::StdioMode::Pipe
            && welcome.shim_pid == pid
            && akort_shim::ct_eq_token(&welcome.bind_token, &binding.session_bind_token)
            && welcome.label == external_session_id;
        if !welcome_valid {
            drop(client);
            contained.kill_process_group();
            let _ = contained.child.wait().await;
            return Err(PoolError::BindingMismatch(
                "claude: shim Welcome pid, token, or label mismatch".into(),
            ));
        }

        let launch = SessionLaunch {
            pid: Some(pid),
            start_identity: Some(start_identity),
            external_session_id: external_session_id.clone(),
            control_channel_uri,
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: own_process_group(pid),
        };
        let session = build_shim_session(
            key,
            binding.session_gen,
            external_session_id,
            self.config.binary.clone(),
            client,
            Some(contained.child),
            Some(contained.mode),
            ReaderGate::Armed,
            BTreeMap::new(),
            self.observer.clone(),
        );
        tracing::info!(
            agent_id = %key.agent_id,
            session = %launch.external_session_id,
            shim_pid = pid,
            resumed,
            mode = ?contained.mode,
            "claude session launched via shim"
        );
        self.sessions
            .lock()
            .insert(launch.session_bind_token.clone(), session);
        Ok(launch)
    }
}

pub(super) fn build_sandbox_spec(
    config: &ClaudeConfig,
    key: &SessionKey,
    spec: &LaunchSpec,
    sock_dir: &Path,
    mcp_sock: &Path,
    claude_home: &Path,
    egress_bridge: Option<&Path>,
) -> WorkerSandboxSpec {
    let mut sandbox = WorkerSandboxSpec::new(&key.agent_id, &spec.cwd, sock_dir)
        .with_mcp_sock_path(mcp_sock)
        .with_allow_uncontained_local_workers(config.containment.allow_uncontained_local_workers);
    if let Some(bridge) = egress_bridge {
        sandbox = sandbox
            .with_network_mode(NetworkMode::EgressProxy {
                egress_sock_path: sock_dir.join(EGRESS_SOCKET_FILE),
            })
            .with_egress_forwarder(bridge);
    }
    for (name, value) in &spec.env {
        sandbox = match name.as_str() {
            ENV_AGENT_TOKEN => sandbox.with_agent_bearer_token(value.clone()),
            ENV_CLAUDE_CONFIG_DIR => sandbox,
            ENV_FOLDERS_MANIFEST => sandbox
                .with_ro_state_file(value.clone())
                .with_extra_env(name.clone(), value.clone()),
            _ => sandbox.with_extra_env(name.clone(), value.clone()),
        };
    }
    sandbox
        .with_cli_program(&config.binary)
        .with_scope_join(spec.scope_join.clone())
        .with_rw_path(claude_home)
        .with_extra_env(ENV_CLAUDE_CONFIG_DIR, claude_home.to_string_lossy())
}

fn launch_error(error: ContainmentError) -> PoolError {
    contained_launch_error("claude", error)
}

pub(super) fn launch_args(
    config: &ClaudeConfig,
    bridge: &McpBridge,
    mcp_sock: &std::path::Path,
    spec: &LaunchSpec,
    resume: Option<&str>,
    external_session_id: &str,
) -> Vec<String> {
    let mut bridge_args = bridge.args.clone();
    bridge_args.push(mcp_sock.to_string_lossy().into_owned());
    let mcp_config = json!({
        "mcpServers": {
            "akort": { "type": "stdio", "command": bridge.command, "args": bridge_args }
        }
    });
    let mut args: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--strict-mcp-config",
        "--mcp-config",
    ]
    .map(str::to_owned)
    .into();
    args.push(mcp_config.to_string());
    args.extend([
        "--disallowedTools".to_owned(),
        claude_disallowed_tools_arg(spec.role()),
    ]);
    if let Some(model) = &spec.model {
        args.extend(["--model".to_owned(), model.clone()]);
    }
    // A pre-assigned id makes the session id known at spawn; the init event must then confirm it.
    let session_flag = if resume.is_some() {
        "--resume"
    } else {
        "--session-id"
    };
    args.extend([session_flag.to_owned(), external_session_id.to_owned()]);
    args.extend(config.extra_args.iter().cloned());
    args
}

pub(crate) const CLAUDE_COMPETING_ORCHESTRATION_TOOLS: &[&str] = &[
    "Agent",
    "Task",
    "TaskCreate",
    "TaskUpdate",
    "TaskList",
    "TaskGet",
    "TaskOutput",
    "TaskStop",
    "TodoWrite",
    "EnterPlanMode",
    "ExitPlanMode",
    "EnterWorktree",
    "ExitWorktree",
    "CronCreate",
    "CronDelete",
    "CronList",
    "ScheduleWakeup",
    "RemoteTrigger",
    "SendMessage",
    "TeamCreate",
    "TeamDelete",
];
pub(crate) const CLAUDE_WRITE_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

pub fn claude_disallowed_tools(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut tools = CLAUDE_COMPETING_ORCHESTRATION_TOOLS.to_vec();
    if role.is_some_and(role_is_read_only) {
        tools.extend_from_slice(CLAUDE_WRITE_TOOLS);
    }
    tools
}

pub fn claude_disallowed_tools_arg(role: Option<CanonicalRole>) -> String {
    claude_disallowed_tools(role).join(",")
}
