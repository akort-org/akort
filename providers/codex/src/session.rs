use super::*;

pub(crate) mod project;

pub(super) struct Delivered {
    pub(super) attempt: TurnAttempt,
    pub(super) accepted: TurnAccepted,
    pub(super) turn_id: String,
    pub(super) cancel_requested: bool,
    /// Reported to the observer; an interrupt refused after this is a benign race, not a rejection.
    pub(super) settled: bool,
}

#[derive(Default)]
pub(super) struct Book {
    pub(super) delivered: BTreeMap<String, Delivered>,
    /// `turn/start` was sent but its answer lost; the host may be running these.
    pub(super) uncertain: BTreeSet<String>,
    pub(super) closed: Option<String>,
}

/// The part of a session its event pump needs; it holds no host reference, so a dropped adapter frees the host.
pub(super) struct Core {
    pub(super) agent_id: String,
    /// The binding's own identity; every usage sample carries it, never the live session's.
    pub(super) identity: SampleSession,
    pub(super) model: Mutex<String>,
    /// The thread's cumulative `total.totalTokens` last counted; a snapshot that does not advance it repeats a call already counted.
    pub(super) counted_total: Mutex<u64>,
    /// What proves the host process gone when the control socket closes.
    pub(super) host: Option<HostProof>,
    /// Bytes of events for unclaimed turns held back; older ones are dropped past it.
    pub(super) orphan_bytes_max: usize,
    pub(super) thread_id: String,
    pub(super) book: Mutex<Book>,
    pub(super) own_turns: Arc<AtomicU32>,
}

/// One codex thread bound to an akort session, keyed in [`CodexAppServer`] by its `session_bind_token`.
pub(super) struct Session {
    pub(super) core: Arc<Core>,
    /// The [`host_slot`] of the agent host this session lives on.
    pub(super) slot: String,
    pub(super) binding: SessionBinding,
    pub(super) instance: Arc<HostInstance<CodexHost>>,
    pub(super) events: Arc<Inbox>,
    pub(super) observer: Option<Arc<dyn TurnObserver>>,
    /// Created by this daemon, so it cannot hold a turn this daemon did not deliver.
    pub(super) fresh: bool,
    /// Sent with every `turn/start`; `None` leaves the choice to codex.
    pub(super) effort: Option<String>,
    /// Serialises `turn/start` per session so a retried intent is never sent twice.
    pub(super) delivery: tokio::sync::Mutex<()>,
    pub(super) pump: Mutex<Option<JoinHandle<()>>>,
}

/// What a session is built from once its thread is known.
struct OpenedThread {
    thread_id: String,
    fresh: bool,
    effort: Option<String>,
    counted: u64,
}

impl Session {
    fn launch(&self) -> SessionLaunch {
        in_process_launch(self.core.thread_id.clone(), &self.binding)
    }
}

pub struct CodexAppServer {
    pub(super) supervisor: SharedHostSupervisor<CodexLauncher>,
    pub(super) observer: Option<Arc<dyn TurnObserver>>,
    pub(super) sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    pub(super) steer_since: Option<Version>,
}

impl CodexAppServer {
    pub fn new(host: Arc<dyn ProcessHost>, config: CodexConfig) -> Self {
        let steer_since = config.steer_since;
        Self {
            supervisor: SharedHostSupervisor::new(CodexLauncher::new(config, host)),
            observer: None,
            sessions: Mutex::new(BTreeMap::new()),
            steer_since,
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.observer.as_ref()
    }

    pub(super) fn session(&self, launch: &SessionLaunch) -> Result<Arc<Session>, PoolError> {
        self.sessions
            .lock()
            .get(&launch.session_bind_token)
            .filter(|session| session.core.thread_id == launch.external_session_id)
            .cloned()
            .ok_or_else(|| {
                PoolError::Launch(format!(
                    "codex: no live session for {}",
                    launch.external_session_id
                ))
            })
    }

    /// How the host behind `launch` was started, if this adapter holds its session.
    pub fn containment_mode(&self, launch: &SessionLaunch) -> Option<ContainmentMode> {
        self.session(launch)
            .ok()
            .map(|session| match session.instance.handle.contained {
                true => ContainmentMode::Contained,
                false => ContainmentMode::UncontainedOverride,
            })
    }

    /// The agent's current host, which must be the one `binding` was prepared on.
    async fn bound_host(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
    ) -> Result<Arc<HostInstance<CodexHost>>, PoolError> {
        let slot = host_slot(&key.account_key, &key.agent_id);
        self.supervisor
            .reserve_binding(&slot, binding, &spec.ticket)
            .await?;
        let instance = self.supervisor.ensure(&slot).await?;
        if binding.control_channel_uri.as_deref() != Some(&instance.control_channel_uri) {
            return Err(PoolError::BindingMismatch(
                "codex host was replaced after prepare".into(),
            ));
        }
        Ok(instance)
    }

    /// Creates or loads a thread under `binding`; `resume` names the thread to load.
    pub(super) async fn open(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
        resume: Option<&str>,
    ) -> Result<SessionLaunch, PoolError> {
        transport::supported()?;
        let launcher = self.supervisor.launcher();
        launcher.resolve_and_verify_account_home(
            &key.account_key,
            &host_slot(&key.account_key, &key.agent_id),
            Some(&spec.env),
            None,
        )?;
        let mcp_config = launcher.thread_mcp_config(key, spec)?;
        let instance = self.bound_host(key, spec, binding).await?;
        instance.handle.check_cwd(&spec.cwd)?;
        project::ensure_no_settings_count(&instance.handle.conn, &spec.cwd).await?;
        let mut params = json!({ "cwd": spec.cwd, "approvalPolicy": "never" });
        if let Some(model) = &spec.model {
            params["model"] = json!(model);
        }
        params["config"] = thread_config(mcp_config, spec.role());
        if instance.handle.contained {
            params["sandbox"] = json!("danger-full-access");
        }
        let method = match resume {
            Some(thread_id) => {
                params["threadId"] = json!(thread_id);
                params["excludeTurns"] = json!(true);
                "thread/resume"
            }
            None => {
                params["threadSource"] = json!(bind_tag(&binding.session_bind_token));
                params["ephemeral"] = json!(false);
                // A conversation keeps them, also when it is resumed or compacted.
                if let Some(text) = project::instructions(&instance.handle.conn, &spec.cwd).await {
                    params["developerInstructions"] = json!(text);
                }
                "thread/start"
            }
        };
        let bindings = instance.handle.bindings();
        bindings.update(binding, |record| record.effort.clone_from(&spec.effort))?;
        let opened = match instance.handle.conn.request(method, params).await {
            Ok(opened) => opened,
            // An error can follow thread creation, so the binding stays held for reattach to judge.
            Err(error) => return Err(error.into_pool(method)),
        };
        let thread_id = str_at(&opened, "/thread/id")
            .filter(|id| resume.is_none_or(|wanted| wanted == *id))
            .ok_or_else(|| {
                PoolError::BindingMismatch(format!("codex {method} returned another thread"))
            })?
            .to_owned();
        match bindings.update(binding, |record| record.thread_id = Some(thread_id.clone())) {
            Ok(()) => {}
            // Deleted or unbound during the session RPC.
            Err(error @ PoolError::BindingMismatch(_)) => return Err(error),
            Err(error) => {
                tracing::warn!(%error, "codex binding left unconfirmed; reattach falls back to its tag");
            }
        }
        if resume.is_some()
            && spec.effort.is_none()
            && let Some(effort) = str_at(&opened, "/reasoningEffort")
        {
            tracing::warn!(
                code = "codex_resumed_effort_not_reset",
                ?key,
                effort,
                "the launch names no reasoning effort and codex cannot clear one, so the thread keeps its own"
            );
        }
        let counted = self.counted_before(key, &thread_id).await;
        let thread = OpenedThread {
            thread_id,
            fresh: resume.is_none(),
            effort: spec.effort.clone(),
            counted,
        };
        let session = self.attach(key, binding, instance, thread)?;
        if let Some(model) = str_at(&opened, "/model") {
            *session.core.model.lock() = model.to_owned();
        }
        Ok(session.launch())
    }

    /// The thread total already counted: the committed watermark, or a live session's own count when its settle has not committed yet.
    async fn counted_before(&self, key: &SessionKey, thread_id: &str) -> u64 {
        let committed = match &self.observer {
            Some(observer) => observer.thread_watermark(&key.account_key, thread_id).await,
            None => 0,
        };
        let live = self
            .sessions
            .lock()
            .values()
            .filter(|session| session.core.thread_id == thread_id)
            .map(|session| *session.core.counted_total.lock())
            .max()
            .unwrap_or(0);
        committed.max(live)
    }

    fn attach(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        instance: Arc<HostInstance<CodexHost>>,
        thread: OpenedThread,
    ) -> Result<Arc<Session>, PoolError> {
        let OpenedThread {
            thread_id,
            fresh,
            effort,
            counted,
        } = thread;
        let events = Inbox::new(instance.handle.conn.space.clone());
        if !instance.handle.conn.route(&thread_id, events.clone()) {
            return Err(PoolError::Launch("codex host connection closed".into()));
        }
        let launcher = self.supervisor.launcher();
        let host = CodexLauncher::record_of(&instance.handle.dirs.meta)
            .ok()
            .map(|record| HostProof {
                host: launcher.host.clone(),
                pid: record.pid,
                start_identity: record.start_identity,
                grace: launcher.config.exit_grace,
            });
        let core = Arc::new(Core {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(binding.session_gen),
            model: Mutex::new(String::new()),
            counted_total: Mutex::new(counted),
            host,
            orphan_bytes_max: launcher.config.ingress().spill,
            thread_id,
            book: Mutex::new(Book::default()),
            own_turns: instance.handle.conn.own_turns.clone(),
        });
        let pump = tokio::spawn(pump(core.clone(), events.clone(), self.observer.clone()));
        let session = Arc::new(Session {
            core,
            slot: host_slot(&key.account_key, &key.agent_id),
            binding: binding.clone(),
            instance,
            events,
            observer: self.observer.clone(),
            fresh,
            effort,
            delivery: tokio::sync::Mutex::new(()),
            pump: Mutex::new(Some(pump)),
        });
        let replaced = self
            .sessions
            .lock()
            .insert(binding.session_bind_token.clone(), session.clone());
        if let Some(pump) = replaced.and_then(|replaced| replaced.pump.lock().take()) {
            pump.abort();
        }
        Ok(session)
    }

    /// Stops routing a session's events and settles whatever it still had in flight.
    pub(super) fn detach(&self, session: &Session, reason: &str) {
        let conn = &session.instance.handle.conn;
        if conn.unroute(&session.core.thread_id).is_some() {
            session.events.control(Inbound::Closed {
                reason: reason.to_owned(),
                remote: false,
            });
        }
    }

    /// `None` when the host at `dirs` verifies for `key`; else `Absent` once `binding` is provably gone there, `Mismatch` otherwise.
    fn unverified(
        &self,
        dirs: &HostDirs,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Option<ReattachRefused> {
        let launcher = self.supervisor.launcher();
        let error = launcher.verify_reattach_dir(dirs, Some(key)).err()?;
        let gone = launcher.unverified_binding_gone(&dirs.meta, &key.account_key, binding);
        tracing::warn!(?key, %error, gone, "codex host failed reattach verification");
        Some(match gone {
            true => ReattachRefused::Absent,
            false => ReattachRefused::Mismatch,
        })
    }

    pub(super) async fn reattach_live(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Result<Reattached, ReattachRefused> {
        let existing = self
            .sessions
            .lock()
            .get(&binding.session_bind_token)
            .cloned();
        if let Some(session) = existing {
            if session.binding != *binding {
                return Err(ReattachRefused::Mismatch);
            }
            if let Some(refused) = self.unverified(&session.instance.handle.dirs, key, binding) {
                self.sessions.lock().remove(&binding.session_bind_token);
                return Err(refused);
            }
            if session.instance.handle.conn.is_open() {
                return Ok(Reattached {
                    launch: session.launch(),
                    session_gen: binding.session_gen,
                });
            }
            self.sessions.lock().remove(&binding.session_bind_token);
        }
        if let Some(uri) = binding.control_channel_uri.as_deref() {
            let launcher = self.supervisor.launcher();
            let dirs = launcher.locate(uri).map_err(|error| {
                tracing::warn!(?key, %error, "codex host could not be located for reattach");
                ReattachRefused::Mismatch
            })?;
            if let Some(refused) = self.unverified(&dirs, key, binding) {
                return Err(refused);
            }
            // A host retired after the unbind no longer answers, but its record still does.
            match Bindings(&dirs.meta).unbound(binding) {
                Ok(true) => return Err(ReattachRefused::Absent),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(code = "codex_binding_record_unreadable", ?key, %error, "a session whose binding record cannot be read is not reattached");
                    return Err(ReattachRefused::Mismatch);
                }
            }
        }
        let target = self
            .supervisor
            .reattach(&host_slot(&key.account_key, &key.agent_id), binding)
            .await?;
        let conn = target.instance.handle.conn.clone();
        // Codex may have unloaded an idle conversation since the look-up; the call below would load it anew, with its settings.
        // One with a running turn stays loaded, and is taken up in any case, so that its turn can be followed and stopped.
        let thread_id = target.external_session_id.as_str();
        if let Some(worktree) = &target.instance.handle.worktree
            && project::ensure_no_settings_count(&conn, worktree)
                .await
                .is_err()
            && project::runs_a_turn(&conn, thread_id).await == Some(false)
        {
            let bindings = target.instance.handle.bindings();
            return Err(match bindings.unbind(binding, Some(thread_id)) {
                Ok(()) => ReattachRefused::Absent,
                Err(error) => {
                    tracing::warn!(code = "codex_binding_not_dropped", ?key, %error, "a conversation that may not be taken up stays bound");
                    ReattachRefused::Mismatch
                }
            });
        }
        let counted = self.counted_before(key, &target.external_session_id).await;
        let effort = match target.instance.handle.bindings().open_record(binding) {
            Ok(record) => record.effort,
            Err(error) => {
                tracing::warn!(code = "codex_reattach_record_unusable", ?key, %error, "a session whose binding record cannot be used is not reattached");
                return Err(ReattachRefused::Mismatch);
            }
        };
        let thread = OpenedThread {
            thread_id: target.external_session_id.clone(),
            fresh: false,
            effort,
            counted,
        };
        let session = self
            .attach(key, binding, target.instance, thread)
            .map_err(|_| ReattachRefused::Mismatch)?;
        // A new connection only sees a loaded thread's events once it resumes (subscribes to) it.
        let mut subscribe = json!({ "threadId": target.external_session_id, "excludeTurns": true });
        if session.instance.handle.contained {
            subscribe["sandbox"] = json!("danger-full-access");
        }
        let subscribed = conn
            .request("thread/resume", subscribe)
            .await
            .ok()
            .filter(|resumed| {
                str_at(resumed, "/thread/id") == Some(target.external_session_id.as_str())
            });
        let Some(subscribed) = subscribed else {
            self.sessions.lock().remove(&binding.session_bind_token);
            self.detach(&session, "codex reattach could not subscribe");
            return Err(ReattachRefused::Mismatch);
        };
        if let Some(model) = str_at(&subscribed, "/model") {
            model.clone_into(&mut session.core.model.lock());
        }
        // A detached terminate takes no slot lock: its unbind is seen here, or it finds the session published above.
        if let Err(error) = session.instance.handle.bindings().open_record(binding) {
            tracing::warn!(code = "codex_reattach_raced_unbind", ?key, %error, "the binding was unbound during its reattach");
            self.sessions.lock().remove(&binding.session_bind_token);
            self.detach(&session, "codex binding was unbound during reattach");
            let unbound = session.instance.handle.bindings().unbound(binding);
            return Err(match unbound {
                Ok(true) => ReattachRefused::Absent,
                _ => ReattachRefused::Mismatch,
            });
        }
        Ok(Reattached {
            launch: session.launch(),
            session_gen: binding.session_gen,
        })
    }
}

impl Observed for CodexAppServer {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        CodexAppServer::with_observer(self, observer)
    }
}

/// The provider path an account without its own route endpoint is probed on.
pub const CODEX_API_BASE: &str = "https://api.openai.com";

pub(super) fn thread_config(mcp_config: Option<Value>, role: Option<CanonicalRole>) -> Value {
    let mut config = match mcp_config {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    for feature in codex_disabled_features(role) {
        config.insert(feature.into(), json!(false));
    }
    Value::Object(config)
}
