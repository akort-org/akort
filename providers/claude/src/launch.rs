use super::*;

use akort_providers::launch_env::checkout_rw_dirs;

use crate::launched::{Launched, settings_place};
#[cfg(unix)]
use crate::launched::{RecordFile, remove, sweep_leftovers};
use crate::models::EFFORT_LEVELS;
use crate::upstream::{check_account, write_settings};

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
        ensure_known_effort(spec)?;
        let rw_dirs = checkout_rw_dirs(&spec.env)
            .map_err(|reason| PoolError::LaunchRefused(format!("claude: {reason}")))?;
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
            .map_err(|reason| PoolError::LaunchRefused(format!("claude: {reason}")))
            .and_then(|home| {
                // Before a home or a key file is made for an account that may not launch.
                check_account(state_dir, key, spec.upstream.as_deref()).map(|()| home)
            })? {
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
        // An earlier build wrote the settings there, where every agent of the account can.
        #[cfg(unix)]
        remove(&claude_home, "akort-upstream.json");
        let external_session_id =
            resume.map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned);
        let uri = binding.control_channel_uri.as_ref();
        let (folder, name) = settings_place(state_dir, uri.unwrap_or(&external_session_id));
        let settings = spec
            .upstream
            .as_deref()
            .map(|grant| write_settings(&folder.join(name), grant))
            .transpose()?;
        let args = launch_args(
            config,
            bridge,
            &sock_dir,
            spec,
            settings.as_deref(),
            resume,
            &external_session_id,
        );

        #[cfg(target_os = "linux")]
        let binary = config.binary.clone();
        #[cfg(not(target_os = "linux"))]
        let (binary, child_path) = akort_providers::cli_path::resolve_launch_binary(
            "claude",
            &config.binary,
            config.search_path.as_deref(),
        )
        .map_err(PoolError::LaunchRefused)?;

        let mut sandbox = build_sandbox_spec(
            config,
            key,
            spec,
            &sock_dir,
            &mcp_sock,
            &claude_home,
            egress_bridge.map(PathBuf::as_path),
        );
        #[cfg(not(target_os = "linux"))]
        {
            sandbox = sandbox.with_cli_program(&binary);
            if let Some(path) = child_path {
                sandbox = sandbox.with_extra_env("PATH", path);
            }
        }

        sandbox = settings
            .into_iter()
            .fold(sandbox, |sandbox, file| sandbox.with_ro_state_file(file));
        for dir in rw_dirs {
            sandbox = sandbox.with_allowed_rw_path(dir);
        }
        // Reads the folders before containment does, so an unusable one is refused by its variable's name.
        #[cfg(unix)]
        let record =
            akort_providers::launch_record::LaunchRecord::capture(spec, self.socket_dir_visible())?;

        refuse_hidden_program("claude", &config.containment, &sandbox, &binary)?;

        #[cfg(unix)]
        if let Some(shim_binary) = config.shim_binary.as_deref() {
            return self
                .launch_via_shim(
                    key,
                    spec,
                    binding,
                    resume.is_some(),
                    state_dir,
                    shim_binary,
                    &binary,
                    external_session_id,
                    sandbox,
                    &args,
                    record,
                )
                .await;
        }

        let io = SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
        };
        check_account(state_dir, key, spec.upstream.as_deref())?;
        let contained = launch_contained(&config.containment, &sandbox, &binary, &args, io)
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
            program: binary,
            transport: SessionTransport::Direct {
                stdin: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
                child: Box::new(tokio::sync::Mutex::new(child)),
            },
            book: Mutex::new(TurnBook::default()),
            io_tasks: Mutex::new(Vec::new()),
            mode: Some(contained.mode),
            last_words: watch::Sender::default(),
            permissions: Permissions::new(self.wiring(), binding.session_gen),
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
        self.remember_direct(
            &launch,
            Launched {
                attachments_readable: visible_in(config, contained.mode),
                account: spec.account,
            },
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
        spec: &LaunchSpec,
        binding: &SessionBinding,
        resumed: bool,
        state_dir: &Path,
        shim_binary: &Path,
        binary: &Path,
        external_session_id: String,
        sandbox: WorkerSandboxSpec,
        args: &[String],
        record: akort_providers::launch_record::LaunchRecord,
    ) -> Result<SessionLaunch, PoolError> {
        let shims_dir = ensure_shims_dir(state_dir, "claude")?;
        sweep_leftovers(&shims_dir);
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
        let mut record = RecordFile::write(&shims_dir, &shim_id, record)?;
        check_account(state_dir, key, spec.upstream.as_deref())?;
        let mut contained = spawn_contained(&self.config.containment, &sandbox, binary, args, io)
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
                    (false, _) => {
                        record.keep();
                        PoolError::MayStillRun(Some(StrayProcess {
                            pid,
                            start_identity,
                        }))
                    }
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
        if let Err(error) =
            record.set_attachments_readable(visible_in(&self.config, contained.mode))
        {
            drop(client);
            contained.kill_process_group();
            let _ = contained.child.wait().await;
            return Err(error);
        }
        record.keep();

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
            binary.to_path_buf(),
            client,
            Some(contained.child),
            Some(contained.mode),
            ReaderGate::Armed,
            EarlierInput::default(),
            self.wiring(),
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

/// [`ClaudeCli::socket_dir_visible`], from how the session was in fact contained.
fn visible_in(config: &ClaudeConfig, mode: ContainmentMode) -> bool {
    config.egress_proxy || mode == ContainmentMode::UncontainedOverride
}

/// The CLI only warns about a level it does not know and runs with its default instead.
fn ensure_known_effort(spec: &LaunchSpec) -> Result<(), PoolError> {
    match spec.effort.as_deref() {
        Some(level) if !EFFORT_LEVELS.contains(&level) => Err(PoolError::LaunchRefused(format!(
            "claude: unknown reasoning effort {level:?}; it must be one of {}",
            EFFORT_LEVELS.join(", ")
        ))),
        _ => Ok(()),
    }
}

/// A project's instructions still count: with [`ENV_ADDED_FOLDER_TEXTS`] claude reads `CLAUDE.md` and the rules of an added
/// folder. Without a `CLAUDE.md` it is `AGENTS.md`, as in claude itself.
fn project_texts(project: &Path) -> Vec<String> {
    let mut args = Vec::new();
    let own = ["CLAUDE.md", ".claude/CLAUDE.md", ".claude/rules"];
    if all_inside(project, &own) {
        args.push("--add-dir".to_owned());
        args.push(project.to_string_lossy().into_owned());
    }
    let agents = project.join("AGENTS.md");
    if !own[..2].iter().any(|text| project.join(text).is_file())
        && all_inside(project, &["AGENTS.md"])
        && agents.is_file()
    {
        args.extend([
            "--append-system-prompt-file".to_owned(),
            agents.to_string_lossy().into_owned(),
        ]);
    }
    args
}

const MAX_TEXT_BYTES: u64 = 1024 * 1024;
/// Bounds the look into a folder of rules, a link that leads in a circle included.
const MAX_TEXTS: usize = 1000;

/// Whether `texts` and all that lies in them are, links resolved, folders or files of a sensible size inside the project; missing ones don't count. Only a program that already runs in the project could swap one before claude reads it.
fn all_inside(project: &Path, texts: &[&str]) -> bool {
    let root = project.canonicalize().ok();
    let mut left: Vec<_> = texts.iter().map(|text| project.join(text)).collect();
    let mut seen = 0;
    while let Some(text) = left.pop() {
        let missing = |error: std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
        if text.symlink_metadata().is_err_and(missing) {
            continue;
        }
        seen += 1;
        let real = text.canonicalize().unwrap_or_default();
        let inside = root.as_ref().is_some_and(|root| real.starts_with(root));
        let fits = |found: std::fs::Metadata| {
            found.is_dir() || found.len() <= MAX_TEXT_BYTES && found.is_file()
        };
        let list = |all: std::fs::ReadDir| all.take(MAX_TEXTS).collect::<Result<Vec<_>, _>>();
        let entries = text.read_dir().and_then(list);
        let whole = entries.is_ok() || real.is_file();
        if !(inside && whole && real.metadata().is_ok_and(fits) && seen + left.len() <= MAX_TEXTS) {
            tracing::warn!(code = "claude_project_text_refused", path = %text.display(), "the project's instructions are not handed in: not a readable file or folder inside the project, too large, or too many");
            return false;
        }
        left.extend(entries.into_iter().flatten().map(|entry| entry.path()));
    }
    true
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
        .with_extra_env(ENV_ADDED_FOLDER_TEXTS, "1")
}

fn launch_error(error: ContainmentError) -> PoolError {
    contained_launch_error("claude", error)
}

const ENV_ADDED_FOLDER_TEXTS: &str = "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD";
/// The agent's attachments, inside its socket folder.
const ATTACHMENTS_DIR: &str = "attachments";

pub(super) fn launch_args(
    config: &ClaudeConfig,
    bridge: &McpBridge,
    sock_dir: &Path,
    spec: &LaunchSpec,
    settings: Option<&Path>,
    resume: Option<&str>,
    external_session_id: &str,
) -> Vec<String> {
    let mut bridge_args = bridge.args.clone();
    bridge_args.push(
        sock_dir
            .join(MCP_SOCKET_FILE)
            .to_string_lossy()
            .into_owned(),
    );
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
    args.extend(
        [
            "--permission-mode",
            "manual",
            "--permission-prompt-tool",
            "stdio",
            "--allowedTools",
            "mcp__akort",
        ]
        .map(str::to_owned),
    );
    // The CLI accepts a folder that does not exist yet.
    args.extend([
        "--add-dir".to_owned(),
        sock_dir
            .join(ATTACHMENTS_DIR)
            .to_string_lossy()
            .into_owned(),
    ]);
    // No file of settings counts, neither the project's nor the one in the account's folder, which an agent can write. Akort's
    // own settings come with `--settings`.
    args.push("--setting-sources=".to_owned());
    args.extend(project_texts(&spec.cwd));
    if let Some(settings) = settings {
        args.extend([
            "--settings".to_owned(),
            settings.to_string_lossy().into_owned(),
        ]);
    }
    if let Some(model) = &spec.model {
        args.extend(["--model".to_owned(), model.clone()]);
    }
    if let Some(effort) = &spec.effort {
        args.extend(["--effort".to_owned(), effort.clone()]);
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
    "AskUserQuestion",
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

#[cfg(all(test, unix))]
#[path = "launch_tests.rs"]
mod tests;
