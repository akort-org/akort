use super::*;

impl Conn {
    pub(super) fn new(dir: &Path, writer: fifo::Sender, wiring: Wiring) -> Self {
        Self {
            dir: dir.to_owned(),
            writer: tokio::sync::Mutex::new(writer),
            pending: Mutex::default(),
            sessions: Mutex::default(),
            models: Mutex::default(),
            observations: Mutex::default(),
            observer: wiring.observer,
            permissions: wiring.permissions,
            broker_missing_logged: AtomicBool::new(false),
            closed: Mutex::default(),
            bindings_lock: FOLDER_LOCKS.of(dir),
        }
    }

    pub(super) async fn send(&self, message: &Value) -> Result<(), PoolError> {
        self.send_if(message, || true).await.map(|_| ())
    }

    /// Sends `message` if `wanted` still says so once the pipe is ours, so nothing written before it can have outdated it.
    pub(super) async fn send_if(
        &self,
        message: &Value,
        wanted: impl FnOnce() -> bool + Send,
    ) -> Result<bool, PoolError> {
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        let mut writer = self.writer.lock().await;
        if !wanted() {
            return Ok(false);
        }
        let written = async {
            writer.write_all(&line).await?;
            writer.flush().await
        };
        written
            .await
            .map(|()| true)
            .map_err(|error| PoolError::Launch(format!("acp: write to host: {error}")))
    }

    pub(super) async fn request(
        &self,
        id: String,
        call: Call,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PoolError> {
        let rx = self.start_request(&id, call, method, params).await?;
        let reply = match tokio::time::timeout(timeout, rx).await {
            Ok(answered) => answered
                .map_err(|_| PoolError::Launch(format!("acp: host closed during {method}")))?,
            Err(_) => {
                self.abandon(&id);
                return Err(PoolError::Launch(format!("acp: {method} timed out")));
            }
        };
        reply.outcome.map_err(|failure| failure.into_pool(method))
    }

    /// Registers the pending call and writes the request; the answer arrives on the returned receiver.
    pub(super) async fn start_request(
        &self,
        id: &str,
        call: Call,
        method: &str,
        params: Value,
    ) -> Result<oneshot::Receiver<Reply>, PoolError> {
        let (waiter, rx) = oneshot::channel();
        if let Call::Prompt { session_id } = &call {
            self.observations
                .lock()
                .insert(session_id.clone(), PromptObservation::default());
        }
        self.pending
            .lock()
            .insert(id.to_owned(), Pending { call, waiter });
        if let Some(reason) = self.closed.lock().clone() {
            self.abandon(id);
            return Err(PoolError::Launch(format!("acp: host closed: {reason}")));
        }
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(error) = self.send(&message).await {
            self.abandon(id);
            return Err(error);
        }
        Ok(rx)
    }

    /// Drops a request that will never be answered, with its prompt observation.
    fn abandon(&self, id: &str) {
        let removed = self.pending.lock().remove(id);
        if let Some(Pending {
            call: Call::Prompt { session_id },
            ..
        }) = removed
        {
            self.observations.lock().remove(&session_id);
        }
    }

    /// Whether `session_id` is one this connection created, loads or routes, so a stray update cannot grow `models`.
    fn knows_session(&self, session_id: &str) -> bool {
        self.models.lock().contains_key(session_id)
            || self.sessions.lock().contains_key(session_id)
            || self.pending.lock().values().any(|pending| {
                matches!(&pending.call, Call::SessionLoad { session_id: loading } if loading == session_id)
            })
    }

    /// Applies a `config_option_update` in wire order; a prompt whose output already ran is charged the new model too.
    pub(super) fn record_reported_model(&self, session_id: &str, update: &Value) {
        if !self.knows_session(session_id) {
            return;
        }
        let model = provider_model(update).unwrap_or_default();
        self.models
            .lock()
            .insert(session_id.to_owned(), model.clone());
        if let Some(observation) = self.observations.lock().get_mut(session_id)
            && !observation.models.is_empty()
        {
            observation.ran_under(&model);
        }
    }

    /// Charges agent output to the model `session_id` reports right now.
    pub(super) fn observe_output(&self, session_id: &str) {
        let current = self
            .models
            .lock()
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        if let Some(observation) = self.observations.lock().get_mut(session_id) {
            observation.ran_under(&current);
        }
    }

    /// Every model the finished prompt on `session_id` ran under; empty unless each output chunk and the final state name one.
    fn executed_models(&self, session_id: &str) -> Vec<String> {
        let current = self
            .models
            .lock()
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        let Some(mut observation) = self.observations.lock().remove(session_id) else {
            return Vec::new();
        };
        observation.ran_under(&current);
        match observation.saw_unattributed_output {
            true => Vec::new(),
            false => observation.models,
        }
    }

    /// Replaces `session_id`'s model with what `state` names, so a snapshot that omits the model withdraws it.
    pub(super) fn record_model(&self, session_id: &str, state: &Value) {
        self.models.lock().insert(
            session_id.to_owned(),
            provider_model(state).unwrap_or_default(),
        );
    }

    /// Applies an answer to session state in wire order; returns a prompt's executed models.
    pub(super) fn apply_reply(
        &self,
        call: &Call,
        outcome: &Result<Value, RpcFailure>,
    ) -> Vec<String> {
        match (call, outcome) {
            (Call::SessionNew, Ok(result)) => {
                if let Some(session_id) = result["sessionId"].as_str().filter(|id| !id.is_empty()) {
                    self.record_model(session_id, result);
                }
                Vec::new()
            }
            (Call::SessionLoad { session_id }, Ok(result)) => {
                self.record_model(session_id, result);
                Vec::new()
            }
            (Call::Prompt { session_id }, _) => self.executed_models(session_id),
            _ => Vec::new(),
        }
    }

    pub(super) fn session(&self, external_session_id: &str) -> Option<Arc<AcpSession>> {
        self.sessions.lock().get(external_session_id).cloned()
    }

    fn bindings_path(&self) -> PathBuf {
        self.dir.join(BINDINGS_FILE)
    }

    /// Every recorded binding. The file is written before the host's record, so a missing one is lost, not empty.
    pub(super) fn read_bindings(&self) -> Result<Vec<BindingRecord>, PoolError> {
        host_files::read(&self.bindings_path())
            .map_err(|error| PoolError::Launch(format!("acp: read bindings: {error}")))
            .and_then(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|error| PoolError::Launch(format!("acp: corrupt bindings: {error}")))
            })
    }

    /// Read-modify-fsync-rename of `bindings.json` under the lock all connections to the folder share.
    pub(super) fn update_bindings(
        &self,
        change: impl FnOnce(&mut Vec<BindingRecord>),
    ) -> Result<(), PoolError> {
        let _guard = self.bindings_lock.lock();
        let mut records = self.read_bindings()?;
        change(&mut records);
        let bytes = serde_json::to_vec(&records)
            .map_err(|error| PoolError::Launch(format!("acp: encode bindings: {error}")))?;
        write_durably(&self.bindings_path(), &bytes)
            .map_err(|error| PoolError::Launch(format!("acp: write bindings: {error}")))
    }

    /// Tags `token`'s binding with the session the agent created or loaded for it.
    pub(super) fn accept_binding(
        &self,
        token: &str,
        external_session_id: &str,
    ) -> Result<(), PoolError> {
        self.update_bindings(|records| {
            for record in records
                .iter_mut()
                .filter(|record| record.session_bind_token == token)
            {
                record.external_session_id = Some(external_session_id.to_owned());
            }
        })
    }

    pub(super) fn close(&self, reason: String) {
        *self.closed.lock() = Some(reason.clone());
        for (_, pending) in self.pending.lock().drain() {
            let _ = pending.waiter.send(Reply {
                outcome: Err(RpcFailure::Lost(reason.clone())),
                models: Vec::new(),
            });
        }
        self.observations.lock().clear();
    }
}

/// `<kind>:<nonce>:<token>`, so a response read by a later daemon still names the binding it served.
pub(super) fn request_id(kind: &str, token: &str) -> String {
    format!("{kind}:{}:{token}", uuid::Uuid::now_v7().simple())
}

/// Which host a session runs on: the account's shared host, or its own per-session host.
pub(super) fn shared_slot(account_key: &str) -> String {
    format!("shared-{}", hex::encode(account_key))
}

pub(super) fn session_slot(key: &SessionKey) -> String {
    format!(
        "session-{}-{}",
        hex::encode(&key.account_key),
        hex::encode(&key.agent_id)
    )
}

/// Routes responses, answers agent requests and forwards the running turn's updates, in stream order.
pub(super) async fn read_loop(conn: Arc<Conn>, reader: fifo::Receiver) {
    let mut lines = BufReader::new(reader).lines();
    let reason = loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    tracing::warn!(dir = %conn.dir.display(), "acp: skipping a non-JSON line");
                    continue;
                };
                handle_message(&conn, message).await;
            }
            Ok(None) => break "host closed its stdout".to_owned(),
            Err(error) => break format!("host read failed: {error}"),
        }
    };
    // Closing wakes each session's pump, which alone settles its running and queued prompts; settling here could outrun an error it already received.
    conn.close(reason);
    conn.sessions.lock().clear();
    conn.models.lock().clear();
}

pub(super) async fn handle_message(conn: &Arc<Conn>, message: Value) {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned();
    match (method, id) {
        (Some(method), Some(id)) => {
            answer_agent_request(conn, method, id, &message["params"]).await
        }
        (Some("session/update"), None) => forward_update(conn, &message["params"]).await,
        (Some(_), None) => {}
        (None, Some(id)) => {
            let key = match &id {
                Value::String(id) => id.clone(),
                other => other.to_string(),
            };
            let outcome = match message.get("error") {
                Some(error) => Err(RpcFailure::Rejected(error.clone())),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let pending = conn.pending.lock().remove(&key);
            match pending {
                Some(Pending { call, waiter }) => {
                    let models = conn.apply_reply(&call, &outcome);
                    let _ = waiter.send(Reply { outcome, models });
                }
                None => adopt_orphan_response(conn, &key, outcome),
            }
        }
        (None, None) => {}
    }
}

/// A `session/new` or `session/load` answered after the daemon that sent it died still proves its binding's session.
fn adopt_orphan_response(conn: &Conn, id: &str, outcome: Result<Value, RpcFailure>) {
    let mut parts = id.splitn(3, ':');
    let (Some("new"), Some(_nonce), Some(token)) = (parts.next(), parts.next(), parts.next())
    else {
        return;
    };
    let Ok(result) = outcome else {
        return;
    };
    let Some(external) = result["sessionId"].as_str().filter(|id| !id.is_empty()) else {
        return;
    };
    conn.record_model(external, &result);
    if let Err(error) = conn.accept_binding(token, external) {
        tracing::warn!(%error, "acp: could not record an orphaned session/new");
    }
}

/// Serves permission requests only; everything else is method-not-found.
async fn answer_agent_request(conn: &Arc<Conn>, method: &str, id: Value, params: &Value) {
    if method == "session/request_permission" {
        return permissions::on_request(conn, id, params).await;
    }
    let reply = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32601, "message": format!("akort does not serve {method}") },
    });
    if let Err(error) = conn.send(&reply).await {
        tracing::warn!(method, %error, "acp: could not answer an agent request");
    }
}
