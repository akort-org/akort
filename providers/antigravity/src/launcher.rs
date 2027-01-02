use std::ffi::OsString;

use akort_daemon_containment::containment::without_accounts;
use akort_daemon_containment::resources::LaunchPrefix;

use super::*;

/// Spawns and reconnects FIFO-backed ACP hosts; the protocol half of [`SharedHostSupervisor`].
pub struct AcpLauncher {
    pub(super) config: AcpConfig,
    pub(super) process_host: Arc<dyn ProcessHost>,
    pub(super) wiring: Wiring,
    /// What each slot's next host is started for; shared hosts never inherit one agent's spec.
    pub(super) starts: Mutex<BTreeMap<String, NextStart>>,
    /// `None` launches `config.binary` as it is, on whatever home the agent picks.
    pub(super) managed: Option<ManagedHosts>,
    /// Only its placements matter here: a host's sandbox is bubblewrap's work for the keyring.
    pub(super) containment: ContainmentPolicy,
}

impl AcpLauncher {
    pub(super) fn state_dir(&self) -> Result<&Path, PoolError> {
        self.config.state_dir.as_deref().ok_or_else(|| {
            let adapter_key = self.config.adapter_key;
            PoolError::LaunchRefused(format!("{adapter_key}: state_dir is not configured"))
        })
    }

    fn hosts_root(&self) -> Result<HostRoot, PoolError> {
        let adapter_key = self.config.adapter_key;
        let state_dir = self.state_dir()?;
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

    /// The folder and the durable record of the host at `uri`, whether or not it still runs.
    fn recorded(&self, uri: &str) -> Result<(PathBuf, HostRecord), PoolError> {
        let folder = self.host_folder(uri)?;
        self.hosts_root()?.check(&folder)?;
        let bytes = host_files::read(&folder.path.join(HOST_FILE))
            .map_err(|error| PoolError::Launch(format!("acp: read host record: {error}")))?;
        let record = serde_json::from_slice(&bytes)
            .map_err(|error| PoolError::Launch(format!("acp: corrupt host record: {error}")))?;
        Ok((folder.path, record))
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
        let conn = Arc::new(Conn::new(dir, writer, self.wiring.clone()));
        let task = tokio::spawn(read_loop(conn.clone(), reader));
        Ok((conn, task))
    }

    /// Takes `agent_id`'s place under its launch permit; an agent without one is refused.
    pub(super) fn place(&self, agent_id: &str) -> Result<Option<LaunchPrefix>, PoolError> {
        self.containment
            .launch_prefix(agent_id)
            .map_err(|error| contained_launch_error(self.config.adapter_key, error))
    }

    /// Where the host started for `next` goes; one for a whole account belongs to no project, so it has no place.
    fn place_of(&self, next: Option<&NextStart>) -> Result<Option<LaunchPrefix>, PoolError> {
        match next {
            Some(NextStart::Agent { agent_id, .. }) => self.place(agent_id),
            Some(NextStart::Account(_)) | None if self.containment.places_launches() => {
                Err(PoolError::LaunchRefused(format!(
                    "{}: a host shared by an account would escape the memory limits of its agents' projects",
                    self.config.adapter_key
                )))
            }
            Some(NextStart::Account(_)) | None => Ok(None),
        }
    }

    fn spawn_agent(&self, folder: &HostFolder) -> Result<(AgentProcess, HostStart), PoolError> {
        let HostFolder { slot, path: dir } = folder;
        let io = |what: &str, error: std::io::Error| {
            PoolError::Launch(format!("acp: {what} in {}: {error}", dir.display()))
        };
        let (isolated, hidden) = match &self.managed {
            Some(managed) => {
                let (command, hidden) = managed.command(slot, &self.config)?;
                (Some(command), hidden)
            }
            None => (None, Vec::new()),
        };
        let next = self.starts.lock().get(slot).cloned();
        let launch = HostStart::capture(next.as_ref(), self.state_dir()?, hidden)?;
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
        let spec = match &next {
            Some(NextStart::Agent { spec, .. }) => Some(spec),
            Some(NextStart::Account(_)) | None => None,
        };
        let cwd = spec.map_or(dir.as_path(), |spec| spec.cwd.as_path());
        let prefix = self.place_of(next.as_ref())?;
        let argv = prefix.iter().flat_map(|prefix| &prefix.argv);
        let mut argv = argv.map(OsString::as_os_str).chain([binary.as_os_str()]);
        let mut command = tokio::process::Command::new(argv.next().unwrap_or(binary.as_os_str()));
        command
            .args(argv)
            .env_clear()
            .envs(without_accounts())
            .envs(&self.config.env)
            .envs(spec.iter().flat_map(|spec| &spec.env))
            .env_remove(ENV_AGENT_TOKEN)
            .envs(prefix.iter().flat_map(|prefix| prefix.env.clone()))
            .current_dir(cwd)
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .kill_on_drop(false);
        #[cfg(unix)]
        command.process_group(0);
        let spawned = match &isolated {
            Some(isolated) => {
                AgentProcess::spawn_wrapped(command, &isolated.args, prefix.is_some())
            }
            None => {
                command.args(&self.config.args);
                AgentProcess::spawn(command)
            }
        };
        let process = spawned.map_err(|error| {
            let message = format!("acp: spawn {}: {error}", binary.display());
            match error.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                    PoolError::LaunchRefused(message)
                }
                _ => PoolError::Launch(message),
            }
        })?;
        Ok((process, launch))
    }

    async fn start_in(&self, folder: &HostFolder) -> Result<Arc<AcpHost>, PoolError> {
        let dir = &folder.path;
        let (mut child, launch) = self.spawn_agent(folder).inspect_err(|_| {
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
                launch,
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
                recovery: None,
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
            let (dir, record) = self.recorded(uri)?;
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
                recovery: Some(Recovery::default()),
                tasks: Mutex::new(vec![task]),
            }))
        })
    }

    fn proven_gone<'a>(&'a self, uri: &'a str) -> Io<'a, Result<bool, PoolError>> {
        Box::pin(async move {
            let (_, record) = self.recorded(uri)?;
            Ok(matches!(
                self.process_host
                    .inspect(record.pid, &record.start_identity),
                Liveness::Exited | Liveness::Reused
            ))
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
            let mut revives = false;
            handle.conn.update_bindings(|records| {
                let token = &binding.session_bind_token;
                let held = records
                    .iter()
                    .find(|record| record.session_bind_token == *token);
                revives = held.is_some_and(|held| held.unbound);
                // The same binding again keeps its record, and with it the session.
                if revives || held.is_some_and(|held| held.host_binding().binding == *binding) {
                    return;
                }
                records.retain(|record| record.session_bind_token != *token);
                records.push(BindingRecord::of(binding));
            })?;
            match revives {
                true => Err(PoolError::BindingMismatch(
                    "acp: the host already unbound this binding".into(),
                )),
                false => Ok(()),
            }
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
                .filter(|record| !record.unbound)
                .find(|record| record.session_bind_token == binding.session_bind_token)
                .map_or(HostLookup::Unknown, |record| {
                    HostLookup::Held(record.host_binding())
                }))
        })
    }

    fn stored_binding<'a>(
        &'a self,
        handle: &'a Arc<AcpHost>,
        session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .conn
                .read_bindings()?
                .iter()
                .find(|record| record.session_bind_token == session_bind_token)
                .map(|record| DurableBinding {
                    binding: record.host_binding().binding,
                    unbound: record.unbound,
                }))
        })
    }

    fn open_bindings<'a>(
        &'a self,
        handle: &'a Arc<AcpHost>,
    ) -> Io<'a, Result<Vec<SessionBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .conn
                .read_bindings()?
                .iter()
                .filter(|record| !record.unbound)
                .map(|record| record.host_binding().binding)
                .collect())
        })
    }

    /// Leaves an `unbound` tombstone, which lasts as long as the host's folder.
    fn remove_binding<'a>(
        &'a self,
        handle: &'a Arc<AcpHost>,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let mut marked = false;
            handle.conn.update_bindings(|records| {
                let held = records
                    .iter_mut()
                    .find(|record| record.host_binding().binding == *binding);
                if let Some(held) = held {
                    held.unbound = true;
                    marked = true;
                }
            })?;
            match marked {
                true => Ok(()),
                false => Err(PoolError::BindingMismatch(
                    "acp: the host has no record of the binding to unbind".into(),
                )),
            }
        })
    }
}

#[cfg(all(test, unix))]
#[path = "host_binding_tests.rs"]
mod tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "launcher_env_tests.rs"]
mod env_tests;
