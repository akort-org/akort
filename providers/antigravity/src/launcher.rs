use super::*;

/// Spawns and reconnects FIFO-backed ACP hosts; the protocol half of [`SharedHostSupervisor`].
pub struct AcpLauncher {
    pub(super) config: AcpConfig,
    pub(super) process_host: Arc<dyn ProcessHost>,
    pub(super) observer: Option<Arc<dyn TurnObserver>>,
    /// The launch spec of a per-session slot's next start; shared hosts never inherit one agent's spec.
    pub(super) specs: Mutex<BTreeMap<String, LaunchSpec>>,
    /// `None` launches `config.binary` as it is, on whatever home the agent picks.
    pub(super) managed: Option<ManagedHosts>,
}

impl AcpLauncher {
    fn hosts_root(&self) -> Result<HostRoot, PoolError> {
        let adapter_key = self.config.adapter_key;
        let state_dir = self.config.state_dir.as_ref().ok_or_else(|| {
            PoolError::LaunchRefused(format!("{adapter_key}: state_dir is not configured"))
        })?;
        Ok(match &self.managed {
            Some(_) => HostRoot::sealed(state_dir, adapter_key),
            None => HostRoot::open(state_dir, adapter_key),
        })
    }

    /// The folder `uri` names, only when it is one of this launcher's own and its hosts may be used at all.
    pub(super) fn host_folder(&self, uri: &str) -> Result<HostFolder, PoolError> {
        if let Some(managed) = &self.managed {
            managed.check_isolation()?;
        }
        self.hosts_root()?
            .parse(uri)
            .ok_or_else(|| PoolError::Launch(format!("acp: foreign host uri {uri}")))
    }

    /// Opens both pipes and starts the reader; the agent's own read-write ends keep them open.
    fn connect_pipes(&self, dir: &Path) -> Result<(Arc<Conn>, JoinHandle<()>), PoolError> {
        let io = |what: &str, error: std::io::Error| {
            PoolError::Launch(format!("acp: open {what} at {}: {error}", dir.display()))
        };
        let writer =
            fifo::open_sender(&dir.join(STDIN_FIFO)).map_err(|error| io("stdin", error))?;
        let reader =
            fifo::open_receiver(&dir.join(STDOUT_FIFO)).map_err(|error| io("stdout", error))?;
        let conn = Arc::new(Conn {
            dir: dir.to_owned(),
            writer: tokio::sync::Mutex::new(writer),
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            models: Mutex::new(HashMap::new()),
            observations: Mutex::new(HashMap::new()),
            observer: self.observer.clone(),
            closed: Mutex::new(None),
            bindings_lock: FOLDER_LOCKS.of(dir),
        });
        let task = tokio::spawn(read_loop(conn.clone(), reader));
        Ok((conn, task))
    }

    fn spawn_agent(&self, folder: &HostFolder) -> Result<AgentProcess, PoolError> {
        let HostFolder { slot, path: dir } = folder;
        let io = |what: &str, error: std::io::Error| {
            PoolError::Launch(format!("acp: {what} in {}: {error}", dir.display()))
        };
        let isolated = match &self.managed {
            Some(managed) => Some(managed.command(slot, &self.config)?),
            None => None,
        };
        let binary = isolated
            .as_ref()
            .map_or(&self.config.binary, |isolated| &isolated.binary);
        self.hosts_root()?.create(folder)?;
        for name in [STDIN_FIFO, STDOUT_FIFO] {
            fifo::create(&dir.join(name)).map_err(|error| io("mkfifo", error))?;
        }
        let read_write = |name: &str| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join(name))
        };
        let stdin = read_write(STDIN_FIFO).map_err(|error| io("open stdin", error))?;
        let stdout = read_write(STDOUT_FIFO).map_err(|error| io("open stdout", error))?;
        let stderr = std::fs::File::create(dir.join(STDERR_FILE))
            .map_err(|error| io("create stderr", error))?;
        // Before the process exists, so no crash leaves a running host without its set.
        write_durably(&dir.join(BINDINGS_FILE), b"[]")
            .map_err(|error| io("write bindings", error))?;
        let spec = self.specs.lock().get(slot).cloned();
        let cwd = spec
            .as_ref()
            .map(|spec| spec.cwd.as_path())
            .filter(|cwd| cwd.is_absolute())
            .unwrap_or(dir);
        let mut command = tokio::process::Command::new(binary);
        command
            .envs(&self.config.env)
            .envs(spec.iter().flat_map(|spec| &spec.env))
            .env_remove(ENV_AGENT_TOKEN)
            .current_dir(cwd)
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .kill_on_drop(false);
        #[cfg(unix)]
        command.process_group(0);
        let spawned = match &isolated {
            Some(isolated) => AgentProcess::spawn_wrapped(command, &isolated.args),
            None => {
                command.args(&self.config.args);
                AgentProcess::spawn(command)
            }
        };
        spawned.map_err(|error| {
            let message = format!("acp: spawn {}: {error}", binary.display());
            match error.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                    PoolError::LaunchRefused(message)
                }
                _ => PoolError::Launch(message),
            }
        })
    }

    async fn start_in(&self, folder: &HostFolder) -> Result<Arc<AcpHost>, PoolError> {
        let dir = &folder.path;
        let mut child = self.spawn_agent(folder).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(dir);
        })?;
        let identified = child.identify(self.config.request_timeout).await;
        let connected = match &identified {
            Ok(_) => self.connect_pipes(dir),
            Err(error) => Err(error.clone()),
        };
        let handshake = match &connected {
            Ok((conn, _)) => self.handshake(conn).await,
            Err(error) => Err(error.clone()),
        };
        let recorded = handshake.and_then(|capabilities| {
            let (pid, start_identity) = identified?;
            let record = HostRecord {
                pid,
                start_identity,
                capabilities,
            };
            let bytes = serde_json::to_vec(&record)
                .map_err(|error| PoolError::Launch(format!("acp: encode host record: {error}")))?;
            write_durably(&dir.join(HOST_FILE), &bytes)
                .map_err(|error| PoolError::Launch(format!("acp: write host record: {error}")))?;
            Ok(record)
        });
        match (recorded, connected) {
            (Ok(record), Ok((conn, task))) => Ok(Arc::new(AcpHost {
                dir: dir.to_owned(),
                record,
                conn,
                child: Mutex::new(Some(child)),
                tasks: Mutex::new(vec![task]),
            })),
            (Err(error), connected) => {
                if let Ok((conn, task)) = connected {
                    conn.close("host failed to start".into());
                    task.abort();
                }
                let (host, grace) = (self.process_host.clone(), self.config.term_grace);
                let error = child
                    .abort(error, &dir.join(STDERR_FILE), host, grace)
                    .await;
                if !matches!(error, PoolError::MayStillRun(_)) {
                    let _ = std::fs::remove_dir_all(dir);
                }
                Err(error)
            }
            (Ok(_), Err(error)) => Err(error),
        }
    }

    async fn handshake(&self, conn: &Conn) -> Result<AcpCapabilities, PoolError> {
        let result = conn
            .request(
                request_id("init", "host"),
                Call::Other,
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                    },
                }),
                self.config.request_timeout,
            )
            .await?;
        if result.get("protocolVersion").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
            return Err(PoolError::LaunchRefused(format!(
                "acp: unsupported protocolVersion {:?}",
                result.get("protocolVersion")
            )));
        }
        let agent = &result["agentCapabilities"];
        Ok(AcpCapabilities {
            load_session: agent["loadSession"].as_bool().unwrap_or(false),
            multiplex_sessions: agent["_meta"]["multiplexSessions"]
                .as_bool()
                .unwrap_or(false),
        })
    }

    /// SIGTERMs the identity-verified agent, then SIGKILLs a child of ours that outlives `term_grace`; Ok only once its exit is confirmed.
    async fn stop_host(&self, host: &AcpHost) -> Result<(), PoolError> {
        host.conn.close("host stopped".into());
        let launch = SessionLaunch {
            pid: Some(host.record.pid),
            start_identity: Some(host.record.start_identity.clone()),
            ..in_process_launch("host".into(), &SessionBinding::fresh(Prepared::default()))
        };
        let signaled = terminate_verified(self.process_host.as_ref(), &launch)?;
        let child = host.child.lock().take();
        let agent = HostProof {
            host: self.process_host.clone(),
            pid: host.record.pid,
            start_identity: host.record.start_identity.clone(),
            grace: self.config.term_grace,
        };
        let exited = match child {
            Some(child) => child.stop(agent).await,
            None => signaled == TerminateOutcome::NotRunning || agent.exited().await,
        };
        if !exited {
            return Err(PoolError::Unverified(format!(
                "acp: host pid {} did not exit after SIGTERM",
                host.record.pid
            )));
        }
        let _ = std::fs::remove_dir_all(&host.dir);
        Ok(())
    }
}

impl HostLauncher for AcpLauncher {
    type Handle = Arc<AcpHost>;

    fn start<'a>(
        &'a self,
        slot: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<Arc<AcpHost>>, PoolError>> {
        Box::pin(async move {
            fifo::supported()?;
            let folder = self.hosts_root()?.folder(slot, instance_id);
            let host = self.start_in(&folder).await?;
            Ok(StartedHost {
                control_channel_uri: host.uri(),
                handle: host,
            })
        })
    }

    fn connect<'a>(&'a self, uri: &'a str) -> Io<'a, Result<Arc<AcpHost>, PoolError>> {
        Box::pin(async move {
            fifo::supported()?;
            let folder = self.host_folder(uri)?;
            self.hosts_root()?.check(&folder)?;
            let dir = folder.path;
            let record: HostRecord = host_files::read(&dir.join(HOST_FILE))
                .map_err(|error| PoolError::Launch(format!("acp: read host record: {error}")))
                .and_then(|bytes| {
                    serde_json::from_slice(&bytes).map_err(|error| {
                        PoolError::Launch(format!("acp: corrupt host record: {error}"))
                    })
                })?;
            if self
                .process_host
                .inspect(record.pid, &record.start_identity)
                != Liveness::Alive
            {
                return Err(PoolError::Launch(format!("acp: no live host at {uri}")));
            }
            let (conn, task) = self.connect_pipes(&dir)?;
            Ok(Arc::new(AcpHost {
                dir,
                record,
                conn,
                child: Mutex::new(None),
                tasks: Mutex::new(vec![task]),
            }))
        })
    }

    fn is_alive(&self, handle: &Arc<AcpHost>) -> bool {
        if handle.conn.closed.lock().is_some() {
            return false;
        }
        let (host, record) = (self.process_host.as_ref(), &handle.record);
        match handle.child.lock().as_mut() {
            Some(child) => child.is_running(host, record.pid, &record.start_identity),
            None => host.inspect(record.pid, &record.start_identity) == Liveness::Alive,
        }
    }

    fn stop<'a>(&'a self, handle: &'a Arc<AcpHost>) -> Io<'a, Result<(), PoolError>> {
        Box::pin(self.stop_host(handle))
    }

    fn write_binding<'a>(
        &'a self,
        handle: &'a Arc<AcpHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.conn.update_bindings(|records| {
                records.retain(|record| record.session_bind_token != binding.session_bind_token);
                records.push(BindingRecord::of(binding));
            })
        })
    }

    /// `bindings.json` is akortd's own record and ACP has no session close, so a missing token proves nothing.
    fn lookup<'a>(
        &'a self,
        handle: &'a Arc<AcpHost>,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .conn
                .read_bindings()?
                .iter()
                .find(|record| record.session_bind_token == binding.session_bind_token)
                .map_or(HostLookup::Unknown, |record| {
                    HostLookup::Held(record.host_binding())
                }))
        })
    }

    /// An unbind deletes its record, so every record left is open.
    fn open_bindings<'a>(
        &'a self,
        handle: &'a Arc<AcpHost>,
    ) -> Io<'a, Result<Vec<SessionBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .conn
                .read_bindings()?
                .iter()
                .map(|record| record.host_binding().binding)
                .collect())
        })
    }

    fn remove_binding<'a>(
        &'a self,
        handle: &'a Arc<AcpHost>,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.conn.update_bindings(|records| {
                records.retain(|record| record.session_bind_token != binding.session_bind_token);
            })
        })
    }
}
