use super::*;

impl CodexLauncher {
    async fn start_host(
        &self,
        slot: &str,
        instance_id: &str,
    ) -> Result<StartedHost<CodexHost>, PoolError> {
        self.refuse_live_pin(&mut self.account_homes.lock(), slot)?;
        let context = self.contexts.lock().get(slot).cloned().ok_or_else(|| {
            PoolError::LaunchRefused(
                "codex: host slot has no launch context; refusing an unscoped host".into(),
            )
        })?;
        if self.config.egress_proxy && self.config.bridge_path.is_none() {
            return Err(PoolError::LaunchRefused(
                "codex: egress proxy requires a bridge_path; refusing a launch without egress control"
                    .into(),
            ));
        }
        let worktree = std::fs::canonicalize(&context.worktree).map_err(|error| {
            PoolError::LaunchRefused(format!(
                "codex: worktree {}: {error}",
                context.worktree.display()
            ))
        })?;
        let account_key = context.account_key.as_str();
        let daemon_state = self.config.daemon_state();
        let canonical_state = std::fs::canonicalize(&daemon_state)
            .map_err(|error| launch_error(ContainmentError::from(error)))?;
        let socket_dir = agent_home_dir(&canonical_state, &context.agent_id)
            .map_err(launch_error)?
            .join(HOSTS_DIR)
            .join(short_id(instance_id));
        let state_dir = std::path::absolute(&self.config.state_dir).map_err(|error| {
            PoolError::Launch(format!(
                "codex: state_dir {}: {error}",
                self.config.state_dir.display()
            ))
        })?;
        let meta = state_dir.join(instance_id);
        let codex_home = self
            .resolve_and_verify_account_home(account_key, slot, None, Some(&socket_dir))?
            .ok_or_else(|| {
                PoolError::LaunchRefused("codex: failed to resolve isolated CODEX_HOME".into())
            })?;
        // Only an admitted account gets the agent a home.
        ensure_agent_home_dir(&daemon_state, &context.agent_id).map_err(launch_error)?;
        let socket = socket_dir.join(SOCKET_FILE);
        if socket.as_os_str().len() > SUN_PATH_MAX {
            return Err(PoolError::LaunchRefused(format!(
                "codex: control socket path {} exceeds {SUN_PATH_MAX} bytes",
                socket.display()
            )));
        }
        let uri = host_uri(&socket, instance_id);
        let dirs = HostAddress::parse(&uri)
            .map(|address| HostDirs { address, meta })
            .ok_or_else(|| {
                PoolError::LaunchRefused(format!("codex: instance id {instance_id:?} is invalid"))
            })?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        for dir in [&socket_dir, &dirs.meta.join(BINDINGS_DIR)] {
            builder
                .create(dir)
                .map_err(|error| PoolError::Launch(format!("codex: {}: {error}", dir.display())))?;
        }
        if std::fs::symlink_metadata(&codex_home).is_err() {
            create_isolated_home(&daemon_state, &codex_home)?;
        }
        let extra_user_homes: Vec<&Path> = self
            .config
            .env
            .get("HOME")
            .map(|home| Path::new(home.as_str()))
            .into_iter()
            .collect();
        akort_daemon_routing::routing::accounts::verify_isolated_cli_home(
            &codex_home,
            &extra_user_homes,
        )
        .map_err(|reason| PoolError::LaunchRefused(format!("codex: {reason}")))?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dirs.meta.join(LOG_FILE))
            .map_err(|error| PoolError::Launch(format!("codex: opening log: {error}")))?;
        let log_err = log
            .try_clone()
            .map_err(|error| PoolError::Launch(format!("codex: opening log: {error}")))?;
        let mut args = vec![
            "app-server".to_owned(),
            "--listen".to_owned(),
            socket_uri(&socket),
        ];
        if let (Some(bridge), Some(endpoint)) = (&self.config.mcp_bridge, &context.mcp_sock) {
            args.extend([
                "-c".to_owned(),
                format!("mcp_servers.akort.command={}", json!(bridge.command)),
                "-c".to_owned(),
                format!(
                    "mcp_servers.akort.args={}",
                    json!(bridge_args(bridge, endpoint))
                ),
            ]);
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut sandbox = self.sandbox(&context, &daemon_state, &socket_dir, &codex_home)?;
        #[cfg(unix)]
        if let Some(shim_binary) = self.config.shim_binary.as_deref() {
            let supervisor = akort_providers::shim::inherit_shim_supervisor(
                shim_binary,
                &daemon_state,
                "codex",
                format!("codex:{}:{instance_id}", context.agent_id),
            )?;
            sandbox = sandbox.with_supervisor(supervisor);
        }
        let io = SpawnIo {
            stdin: Stdio::null(),
            stdout: log.into(),
            stderr: log_err.into(),
        };
        refuse_hidden_program(
            "codex",
            &self.config.containment,
            &sandbox,
            &self.config.binary,
        )?;
        let launched = spawn_contained(
            &self.config.containment,
            &sandbox,
            &self.config.binary,
            &args,
            io,
        )
        .map_err(launch_error)?
        .ready_async()
        .await
        .map_err(launch_error)?;
        let identity = launched
            .child
            .id()
            .and_then(|pid| ProcfsHost::start_identity(pid).map(|identity| (pid, identity)));
        let Some((pid, start_identity)) = identity else {
            launched.kill_process_group();
            let mut child = launched.child;
            let _ = child.wait().await;
            return Err(PoolError::Launch(
                "codex: app-server has no verifiable identity".into(),
            ));
        };
        let record = HostRecord {
            socket,
            pid,
            start_identity,
            account_key: account_key.to_owned(),
            codex_home: codex_home.clone(),
            agent_id: context.agent_id.clone(),
            contained: launched.mode == ContainmentMode::Contained,
            worktree,
        };
        tracing::info!(agent_id = %context.agent_id, pid, mode = ?launched.mode, "codex app-server launched");
        let pinned = {
            let mut homes = self.account_homes.lock();
            self.refuse_live_pin(&mut homes, slot).map(|()| {
                homes.insert(
                    slot.to_owned(),
                    PinnedHome::Live {
                        home: codex_home,
                        pid,
                        start_identity: record.start_identity.clone(),
                    },
                );
            })
        };
        if let Err(error) = pinned {
            launched.kill_process_group();
            let mut child = launched.child;
            let _ = child.wait().await;
            return Err(error);
        }
        let mut child = launched.child;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let ready = match serde_json::to_vec(&record) {
            Ok(bytes) => match write_durably(&dirs.meta, HOST_FILE, &bytes) {
                Ok(()) => self.await_ready(&dirs, &record).await,
                Err(error) => Err(error),
            },
            Err(error) => Err(PoolError::Launch(format!("codex: host record: {error}"))),
        };
        match ready {
            Ok(conn) => Ok(StartedHost {
                handle: CodexHost {
                    dirs,
                    conn,
                    contained: record.contained,
                    worktree: Some(record.worktree),
                },
                control_channel_uri: uri,
            }),
            Err(error) => match self.stop_proven(&record).await {
                Ok(()) => {
                    self.unpin(slot, Some(pid));
                    Err(error)
                }
                Err(stop) => {
                    tracing::warn!(%stop, %error, "a codex app-server that never became ready may still run; keeping its pin");
                    Err(PoolError::MayStillRun(Some(StrayProcess {
                        pid: record.pid,
                        start_identity: record.start_identity,
                    })))
                }
            },
        }
    }

    /// SIGTERMs the identity-verified host; `NotRunning` only once its exit is proven, else what the signal did.
    async fn signal_and_prove(&self, record: &HostRecord) -> Result<TerminateOutcome, PoolError> {
        let signalled = self.signal(record)?;
        if signalled == TerminateOutcome::NotRunning {
            return Ok(signalled);
        }
        let proof = HostProof {
            host: self.host.clone(),
            pid: record.pid,
            start_identity: record.start_identity.clone(),
            grace: self.config.exit_grace,
        };
        Ok(match proof.exited().await {
            true => TerminateOutcome::NotRunning,
            false => signalled,
        })
    }

    /// Like [`Self::signal_and_prove`], but an exit it cannot prove is an error.
    async fn stop_proven(&self, record: &HostRecord) -> Result<(), PoolError> {
        match self.signal_and_prove(record).await? {
            TerminateOutcome::NotRunning => Ok(()),
            _ => Err(PoolError::Unverified(format!(
                "codex: app-server pid {} did not exit after SIGTERM",
                record.pid
            ))),
        }
    }
}

impl HostLauncher for CodexLauncher {
    type Handle = CodexHost;

    /// `slot` is [`host_slot`]: the host is started for the one agent `prepare` recorded under it.
    fn start<'a>(
        &'a self,
        slot: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<CodexHost>, PoolError>> {
        Box::pin(async move {
            transport::supported()?;
            let started = self.start_host(slot, instance_id).await;
            if started.is_err() {
                self.unpin(slot, None);
            }
            started
        })
    }

    fn connect<'a>(&'a self, uri: &'a str) -> Io<'a, Result<CodexHost, PoolError>> {
        Box::pin(async move {
            transport::supported()?;
            let dirs = self.locate(uri)?;
            let record = self.verify_reattach_dir(&dirs, None)?;
            let conn = Conn::open(
                &dirs.address.socket,
                self.config.request_timeout,
                self.config.ingress(),
            )
            .await
            .map_err(|error| PoolError::Launch(format!("codex: {error}")))?;
            Ok(CodexHost {
                dirs,
                conn,
                contained: record.contained,
                worktree: Some(record.worktree),
            })
        })
    }

    fn is_alive(&self, handle: &CodexHost) -> bool {
        handle.conn.is_open()
    }

    fn stop<'a>(&'a self, handle: &'a CodexHost) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.conn.close("codex host stopped");
            let record = Self::record_of(&handle.dirs.meta)?;
            self.stop_proven(&record).await?;
            self.retire_pin(&record.slot(), record.pid);
            // The instance dir stays: its records are the durable proof of exit and unbinds.
            if let Err(error) = std::fs::remove_dir_all(handle.dirs.address.socket_dir())
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "codex: could not remove a stopped host's socket dir");
            }
            Ok(())
        })
    }

    fn write_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.write_record(&BindingRecord {
                resume_attempt_id: binding.resume_attempt_id.clone(),
                session_gen: binding.session_gen,
                session_bind_token: binding.session_bind_token.clone(),
                control_channel_uri: binding.control_channel_uri.clone(),
                thread_id: None,
                unbound: false,
            })
        })
    }

    /// Only a live binding record is ever held; its thread counts once loaded in the live host, and an unconfirmed one is matched against unconfirmed loaded threads' `threadSource` tags.
    fn lookup<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>> {
        Box::pin(handle.lookup_binding(binding))
    }

    fn stored_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .read_record(session_bind_token)?
                .map(|record| DurableBinding {
                    binding: record.binding(),
                    unbound: record.unbound,
                }))
        })
    }

    fn open_bindings<'a>(
        &'a self,
        handle: &'a CodexHost,
    ) -> Io<'a, Result<Vec<SessionBinding>, PoolError>> {
        Box::pin(async move { handle.open_bindings() })
    }

    fn remove_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let thread_id = handle
                .read_record(&binding.session_bind_token)?
                .and_then(|record| record.thread_id);
            handle.write_record(&BindingRecord {
                resume_attempt_id: binding.resume_attempt_id.clone(),
                session_gen: binding.session_gen,
                session_bind_token: binding.session_bind_token.clone(),
                control_channel_uri: binding.control_channel_uri.clone(),
                thread_id,
                unbound: true,
            })
        })
    }
}
