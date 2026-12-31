use super::*;

/// Spawns the real `opencode` binary per agent through [`spawn_contained`].
pub struct ProcessServe {
    config: OpenCodeConfig,
    host: Arc<dyn ProcessHost>,
}

impl ProcessServe {
    pub fn new(binary: PathBuf, host: Arc<dyn ProcessHost>) -> Self {
        Self::with_config(
            OpenCodeConfig {
                binary,
                ..OpenCodeConfig::default()
            },
            host,
        )
    }

    pub fn with_config(config: OpenCodeConfig, host: Arc<dyn ProcessHost>) -> Self {
        Self { config, host }
    }

    /// The sandbox for `serve`'s host: its worktree, its control-socket dir, its MCP socket and egress when configured.
    pub(super) fn sandbox(
        &self,
        serve: &AgentServe<'_>,
        programs: &[&Path],
        socket_dir: Option<&Path>,
    ) -> Result<WorkerSandboxSpec, PoolError> {
        let config = &self.config;
        let sock_dir = ensure_agent_socket_dir(config.daemon_state_dir(), serve.agent_id)
            .map_err(launch_error)?;
        let mut sandbox = WorkerSandboxSpec::new(serve.agent_id, serve.worktree, &sock_dir)
            .with_allow_uncontained_local_workers(
                config.containment.allow_uncontained_local_workers,
            )
            .with_rw_path(serve.runtime_home);
        if let Some(socket_dir) = socket_dir {
            sandbox = sandbox.with_rw_path(socket_dir);
        }
        #[cfg(unix)]
        {
            let mcp_sock = mcp_sock(serve, &sock_dir);
            if mcp_sock.exists() {
                sandbox = sandbox.with_mcp_sock_path(&mcp_sock);
            } else if config.mcp_bridge.is_some() {
                return Err(PoolError::LaunchRefused(format!(
                    "opencode: MCP bridge configured but {} is missing",
                    mcp_sock.display()
                )));
            }
        }
        if config.egress_proxy {
            let bridge = config.bridge_path.as_ref().ok_or_else(|| {
                PoolError::LaunchRefused(
                    "opencode: egress proxy requires a bridge_path; refusing a launch without egress control"
                        .into(),
                )
            })?;
            sandbox = sandbox
                .with_network_mode(NetworkMode::EgressProxy {
                    egress_sock_path: sock_dir.join(EGRESS_SOCKET_FILE),
                })
                .with_egress_forwarder(bridge);
        }
        let mut sanitized_env = serve.env.clone();
        home::apply_isolated_env(&mut sanitized_env, serve.runtime_home);
        for dir in serve.checkout_dirs {
            sandbox = sandbox.with_allowed_rw_path(dir);
        }
        for (name, value) in sanitized_env {
            if name != ENV_AGENT_TOKEN && name != ENV_SERVER_PASSWORD {
                if name == ENV_FOLDERS_MANIFEST {
                    sandbox = sandbox.with_ro_state_file(&value);
                }
                sandbox = sandbox.with_extra_env(name, value);
            }
        }
        for program in programs {
            if !is_os_ro_mounted(program, config.daemon_state_dir()) {
                sandbox = sandbox.with_allowed_ro_path(*program);
            }
        }
        Ok(sandbox)
    }

    /// Spawns `serve`'s host: behind `socket_dir/control.sock` in a bwrap sandbox, or on loopback when uncontained.
    async fn launch(
        &self,
        serve: &AgentServe<'_>,
        socket_dir: Option<&Path>,
    ) -> Result<ServeListener, PoolError> {
        let config = &self.config;
        #[cfg(target_os = "linux")]
        let binary = resolve_program(&config.binary)?;
        #[cfg(not(target_os = "linux"))]
        let (binary, child_path) = akort_providers::cli_path::resolve_launch_binary(
            "opencode",
            &config.binary,
            config.search_path.as_deref(),
        )
        .map_err(PoolError::LaunchRefused)?;
        let port = serve.port.to_string();
        let serve_args = ["serve", "--hostname", "127.0.0.1", "--port", &port];
        let (program, args, control_sock, mut sandbox) = match socket_dir {
            Some(socket_dir) => {
                let bridge = config
                    .bridge_path
                    .clone()
                    .or_else(|| config.mcp_bridge.as_ref().map(|b| PathBuf::from(&b.command)))
                    .ok_or_else(|| {
                        PoolError::LaunchRefused(
                            "opencode contained launch requires akort-mcp-bridge for --unshare-net control channel"
                                .into(),
                        )
                    })?;
                let bridge = resolve_program(&bridge)?;
                let mut programs = vec![bridge.as_path()];
                let mcp_command = config
                    .mcp_bridge
                    .as_ref()
                    .map(|b| resolve_program(Path::new(&b.command)))
                    .transpose()?;
                programs.extend(mcp_command.as_deref());
                let control_sock = socket_dir.join(CONTROL_SOCKET_FILE);
                if control_sock.as_os_str().len() > SUN_PATH_MAX {
                    return Err(PoolError::LaunchRefused(format!(
                        "opencode: control socket {} exceeds {SUN_PATH_MAX} bytes",
                        control_sock.display()
                    )));
                }
                let sandbox = self
                    .sandbox(serve, &programs, Some(socket_dir))?
                    .with_cli_program(&binary)
                    .with_inherited_fd(password_pipe(serve.password)?);
                let mut args: Vec<std::ffi::OsString> = vec![
                    "ingress-exec".into(),
                    control_sock.clone().into(),
                    format!("127.0.0.1:{port}").into(),
                    "--".into(),
                    "/bin/sh".into(),
                    "-c".into(),
                    PASSWORD_EXEC.into(),
                    "sh".into(),
                    binary.clone().into(),
                ];
                args.extend(serve_args.iter().map(Into::into));
                (bridge, args, Some(control_sock), sandbox)
            }
            None => {
                let sandbox = self
                    .sandbox(serve, &[], None)?
                    .with_cli_program(&binary)
                    .with_extra_env(ENV_SERVER_PASSWORD, serve.password);
                let args = serve_args.iter().map(Into::into).collect();
                (binary.clone(), args, None, sandbox)
            }
        };
        #[cfg(not(target_os = "linux"))]
        if let Some(path) = child_path {
            sandbox = sandbox.with_extra_env("PATH", path);
        }
        #[cfg(unix)]
        if let Some(shim_binary) = config.shim_binary.as_deref() {
            let supervisor = akort_providers::shim::inherit_shim_supervisor(
                shim_binary,
                config.daemon_state_dir(),
                "opencode",
                format!("opencode:{}:{}", serve.agent_id, serve.instance_id),
            )?;
            sandbox = sandbox.with_supervisor(supervisor);
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(serve.workdir.join(SERVE_LOG_FILE))
            .map_err(|err| PoolError::Launch(format!("opening serve log: {err}")))?;
        let log_err = log
            .try_clone()
            .map_err(|err| PoolError::Launch(format!("opening serve log: {err}")))?;
        let io = SpawnIo {
            stdin: std::process::Stdio::null(),
            stdout: log.into(),
            stderr: log_err.into(),
        };
        refuse_hidden_program("opencode", &config.containment, &sandbox, &binary)?;
        let launched = spawn_contained(&config.containment, &sandbox, &program, &args, io)
            .map_err(launch_error)?
            .ready_async()
            .await
            .map_err(launch_error)?;
        let identity = launched.child.id().and_then(|pid| self.identify(pid));
        if control_sock.is_some() && identity.is_none() {
            launched.kill_process_group();
        }
        let mut child = launched.child;
        let listener = match (control_sock, identity) {
            (None, pid) => ServeListener::Tcp { pid },
            (Some(control_sock), Some(pid)) => ServeListener::Unix { control_sock, pid },
            (Some(_), None) => {
                return Err(match child.wait().await {
                    Ok(_) => PoolError::Launch(
                        "opencode: contained host has no verifiable identity".into(),
                    ),
                    Err(_) => PoolError::MayStillRun(None),
                });
            }
        };
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(listener)
    }
}

#[cfg(unix)]
fn mcp_sock(serve: &AgentServe<'_>, sock_dir: &Path) -> PathBuf {
    serve.mcp_endpoint.map_or_else(
        || sock_dir.join(akort_providers::agent_endpoint::MCP_SOCKET_FILE),
        PathBuf::from,
    )
}

/// A pipe already holding `password` and its EOF, for the sandbox's fd 9.
#[cfg(unix)]
fn password_pipe(
    password: &str,
) -> Result<akort_daemon_containment::containment::OwnedHandle, PoolError> {
    use std::io::Write;
    let fail = |err: std::io::Error| PoolError::Launch(format!("opencode: password pipe: {err}"));
    let (read, mut write) = std::io::pipe().map_err(fail)?;
    write
        .write_all(format!("{password}\n").as_bytes())
        .map_err(fail)?;
    drop(write);
    Ok(read.into())
}

#[cfg(not(unix))]
fn password_pipe(
    _password: &str,
) -> Result<akort_daemon_containment::containment::OwnedHandle, PoolError> {
    Err(PoolError::LaunchRefused(
        "opencode: sandboxed hosts are unsupported on this platform".into(),
    ))
}

/// `program` as an absolute canonical path, searching the daemon's `PATH` for a bare name.
pub(super) fn resolve_program(program: &Path) -> Result<PathBuf, PoolError> {
    let bare = program.components().count() == 1 && !program.is_absolute();
    let found = match bare {
        false => program.to_path_buf(),
        true => std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join(program))
                    .find(|candidate| candidate.is_file())
            })
            .unwrap_or_else(|| program.to_path_buf()),
    };
    std::fs::canonicalize(&found)
        .map_err(|err| launch_io_error(format!("spawning {found:?}"), &err))
}

pub(crate) fn launch_error(error: ContainmentError) -> PoolError {
    contained_launch_error("opencode", error)
}

impl ServeBackend for ProcessServe {
    fn start<'a>(
        &'a self,
        _workdir: &'a Path,
        _port: u16,
        _password: &'a str,
        _env: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async {
            Err(PoolError::LaunchRefused(
                "opencode: a contained host is only launched for one agent".into(),
            ))
        })
    }

    fn uses_contained_launch(&self) -> bool {
        true
    }

    fn unsandboxed(&self) -> bool {
        probe_containment_available(&self.config.containment).is_err()
    }

    /// The sandbox mounts that folder only when it grants both sockets, and both lie in it.
    fn shows_socket_dir(&self, serve: &AgentServe<'_>) -> bool {
        if self.unsandboxed() {
            return true;
        }
        #[cfg(unix)]
        if self.config.egress_proxy
            && let Ok(sock_dir) =
                ensure_agent_socket_dir(self.config.daemon_state_dir(), serve.agent_id)
        {
            let mcp_sock = mcp_sock(serve, &sock_dir);
            let folder = |path: &Path| std::fs::canonicalize(path).ok();
            return mcp_sock.exists() && mcp_sock.parent().and_then(folder) == folder(&sock_dir);
        }
        #[cfg(not(unix))]
        let _ = serve;
        false
    }

    fn start_for_agent<'a>(
        &'a self,
        serve: &'a AgentServe<'a>,
    ) -> Io<'a, Result<ServeListener, PoolError>> {
        Box::pin(async move {
            // `--unshare-net` hides the sandbox's loopback, so its port is reached through a socket in a dir of its own.
            let ingress = cfg!(target_os = "linux")
                && probe_containment_available(&self.config.containment).is_ok();
            if !ingress {
                return self.launch(serve, None).await;
            }
            let socket_dir = ensure_agent_home_dir(self.config.daemon_state_dir(), serve.agent_id)
                .map_err(launch_error)?
                .join("oc")
                .join(instance_dir_name(serve.instance_id));
            create_private_dir(&socket_dir)?;
            let launched = self.launch(serve, Some(&socket_dir)).await;
            if launched.is_err() {
                let _ = std::fs::remove_dir_all(&socket_dir);
            }
            launched
        })
    }

    fn identify(&self, pid: u32) -> Option<HostPid> {
        let start_identity = ProcfsHost::start_identity(pid)?;
        Some(HostPid {
            pid,
            start_identity,
        })
    }

    fn is_alive(&self, pid: &HostPid) -> bool {
        self.liveness(pid) == Liveness::Alive
    }

    fn liveness(&self, pid: &HostPid) -> Liveness {
        self.host.inspect(pid.pid, &pid.start_identity)
    }

    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let host_process = SessionLaunch {
                pid: Some(pid.pid),
                start_identity: Some(pid.start_identity.clone()),
                external_session_id: String::new(),
                control_channel_uri: None,
                session_bind_token: String::new(),
                process_group_token: None,
            };
            if terminate_verified(self.host.as_ref(), &host_process)?
                == TerminateOutcome::NotRunning
            {
                return Ok(());
            }
            let proof = HostProof {
                host: self.host.clone(),
                pid: pid.pid,
                start_identity: pid.start_identity.clone(),
                grace: STOP_GRACE,
            };
            match proof.exited().await {
                true => Ok(()),
                false => Err(PoolError::Unverified(format!(
                    "opencode: serve pid {} did not exit after SIGTERM",
                    pid.pid
                ))),
            }
        })
    }
}

pub(super) type HttpClient = Client<HttpConnector, Full<Bytes>>;

pub(super) fn new_client() -> HttpClient {
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .build(HttpConnector::new())
}

/// ENOENT/EACCES cannot be fixed by retrying, so they refuse the launch; other I/O errors are transient.
pub(super) fn launch_io_error(what: String, err: &std::io::Error) -> PoolError {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    let detail = format!("opencode: {what}: {err}");
    match err.kind() {
        NotFound | PermissionDenied => PoolError::LaunchRefused(detail),
        _ => PoolError::Launch(detail),
    }
}
