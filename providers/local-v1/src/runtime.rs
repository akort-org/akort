use super::*;

/// Marks its intent uncertain on drop unless disarmed, so a failed or abandoned POST can never read as unexecuted.
pub(super) struct InFlightPost<'a> {
    session: &'a Session,
    intent_key: &'a str,
    armed: bool,
}

impl<'a> InFlightPost<'a> {
    pub(super) fn new(session: &'a Session, intent_key: &'a str) -> Self {
        Self {
            session,
            intent_key,
            armed: true,
        }
    }

    /// The server answered with an HTTP status, or the request provably never left.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightPost<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut uncertain = self.session.uncertain.lock();
        if !uncertain.keys.iter().any(|key| key == self.intent_key) {
            uncertain.keys.push_back(self.intent_key.to_owned());
        }
        if uncertain.keys.len() > ACCEPTED_INTENTS_KEPT {
            uncertain.keys.pop_front();
            uncertain.overflowed = true;
        }
    }
}

/// Whether a failed POST may already have reached the server.
pub(super) enum PostFailure {
    NotSent(PoolError),
    MaybeSent(PoolError),
}

impl Session {
    pub(super) fn new(
        key: &SessionKey,
        identity: SampleSession,
        session_bind_token: String,
        model: Option<String>,
        mcp: Option<Arc<McpBinding>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            agent_id: key.agent_id.clone(),
            account_key: key.account_key.clone(),
            identity: Mutex::new(identity),
            session_bind_token: Mutex::new(session_bind_token),
            model,
            started: Instant::now(),
            state: tokio::sync::Mutex::new(SessionState {
                transcript: Vec::new(),
                accepted: VecDeque::new(),
                evicted_intents: false,
                cumulative_input_tokens: 0,
            }),
            uncertain: Mutex::new(UncertainIntents::default()),
            active: Mutex::new(None),
            terminated: tokio::sync::watch::channel(false).0,
            active_tasks: Mutex::new(Vec::new()),
            mcp: Mutex::new(mcp),
        })
    }

    pub(super) fn is_uncertain(&self, intent_key: &str) -> bool {
        self.uncertain
            .lock()
            .keys
            .iter()
            .any(|key| key == intent_key)
    }

    pub(super) fn cancel_active(&self, attempt: Option<&TurnAttempt>) {
        let mut active = self.active.lock();
        if let Some(turn) = active.as_mut()
            && attempt.is_none_or(|attempt| turn.attempt == *attempt)
            && let Some(cancel) = turn.cancel.take()
        {
            let _ = cancel.send(());
        }
    }
}

const UNBOUND_HISTORY_KEPT: usize = 256;

pub struct LocalOpenAiV1 {
    pub(super) config: LocalV1Config,
    pub(super) client: HttpClient,
    pub(super) tls_error: Option<String>,
    pub(super) endpoints: Option<Arc<dyn EndpointSource>>,
    pub(super) sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    /// Exact `(external_session_id, session_bind_token)` pairs already completely terminated by this adapter instance.
    unbound: Mutex<VecDeque<(String, String)>>,
    pub(super) observer: Option<Arc<dyn TurnObserver>>,
}

impl LocalOpenAiV1 {
    pub fn new(config: LocalV1Config) -> Self {
        let (tls, tls_error) = tls_client_config(&config.extra_root_certs_der);
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .build(connector);
        Self {
            config,
            client,
            tls_error,
            endpoints: None,
            sessions: Mutex::new(BTreeMap::new()),
            unbound: Mutex::new(VecDeque::new()),
            observer: None,
        }
    }

    pub(super) fn record_unbound(&self, external_session_id: String, session_bind_token: String) {
        let mut unbound = self.unbound.lock();
        let entry = (external_session_id, session_bind_token);
        if !unbound.contains(&entry) {
            unbound.push_back(entry);
            if unbound.len() > UNBOUND_HISTORY_KEPT {
                unbound.pop_front();
            }
        }
    }

    pub(super) fn was_unbound(&self, external_session_id: &str, session_bind_token: &str) -> bool {
        !session_bind_token.is_empty()
            && self
                .unbound
                .lock()
                .iter()
                .any(|(id, token)| id == external_session_id && token == session_bind_token)
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Routes each account to its own endpoint and secret; an account the source does not know is refused rather than sent to the config endpoint.
    pub fn with_endpoints(mut self, endpoints: Arc<dyn EndpointSource>) -> Self {
        self.endpoints = Some(endpoints);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.observer.as_ref()
    }

    pub(super) fn session(&self, external_session_id: &str) -> Result<Arc<Session>, PoolError> {
        self.sessions
            .lock()
            .get(external_session_id)
            .cloned()
            .ok_or_else(|| {
                PoolError::TurnRejected(format!("unknown local-v1 session {external_session_id}"))
            })
    }

    pub(super) async fn open_session(
        &self,
        external_session_id: String,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
        keep_existing: bool,
    ) -> Result<SessionLaunch, PoolError> {
        let mcp_target = self.mcp_target(key, spec)?;
        self.route(&key.account_key, None)?
            .auth
            .bearer()
            .await
            .map_err(PoolError::LaunchRefused)?;
        let launch = in_process_launch(external_session_id, binding);
        binding.check(RuntimeClass::InProcess, &launch)?;
        let identity = key.sample_session(binding.session_gen);
        let timeout = self.config.request_timeout;
        let bind = |(endpoint, bearer)| McpBinding::new(endpoint, bearer, timeout);
        let superseded = {
            let mut sessions = self.sessions.lock();
            match sessions.get(&launch.external_session_id) {
                Some(kept) if keep_existing => {
                    *kept.identity.lock() = identity;
                    *kept.session_bind_token.lock() = launch.session_bind_token.clone();
                    let mut slot = kept.mcp.lock();
                    let unchanged = match (slot.as_ref(), &mcp_target) {
                        (Some(bound), Some((endpoint, bearer))) => bound.serves(endpoint, bearer),
                        (None, None) => true,
                        _ => false,
                    };
                    match unchanged {
                        true => None,
                        false => std::mem::replace(&mut *slot, mcp_target.map(bind)),
                    }
                }
                _ => {
                    sessions.insert(
                        launch.external_session_id.clone(),
                        Session::new(
                            key,
                            identity,
                            launch.session_bind_token.clone(),
                            spec.model.clone(),
                            mcp_target.map(bind),
                        ),
                    );
                    None
                }
            }
        };
        if let Some(superseded) = superseded {
            tokio::spawn(async move { superseded.close().await });
        }
        Ok(launch)
    }

    /// The agent's MCP endpoint and bearer; an endpoint without a bearer is refused rather than run tool-less.
    fn mcp_target(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<Option<(String, Zeroizing<String>)>, PoolError> {
        let named = spec
            .env
            .get(ENV_MCP_SOCK)
            .map(|endpoint| endpoint.trim())
            .filter(|endpoint| !endpoint.is_empty());
        let endpoint = match named {
            Some(endpoint) => Some(endpoint.to_owned()),
            None => self
                .config
                .state_dir
                .as_deref()
                .map(|state_dir| agent_mcp_endpoint(state_dir, &key.agent_id))
                .transpose()?,
        };
        let Some(endpoint) = endpoint else {
            return Ok(None);
        };
        let bearer = spec
            .env
            .get(ENV_AGENT_TOKEN)
            .map(|bearer| bearer.trim())
            .filter(|bearer| !bearer.is_empty())
            .ok_or_else(|| {
                PoolError::LaunchRefused(format!(
                    "local-v1 MCP endpoint {endpoint} has no {ENV_AGENT_TOKEN}; its tools could not authenticate"
                ))
            })?;
        Ok(Some((endpoint, Zeroizing::new(bearer.to_owned()))))
    }
}

/// The streaming chat completion request; `tools` is attached only when the gateway lists any.
pub(super) fn completion_body(
    model: &str,
    messages: &[Value],
    tools: Option<&Toolset>,
) -> Result<Vec<u8>, PoolError> {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(tools) = tools.filter(|tools| !tools.openai.is_empty()) {
        body["tools"] = Value::Array(tools.openai.clone());
    }
    serde_json::to_vec(&body).map_err(|err| PoolError::Launch(format!("encoding request: {err}")))
}

pub(super) async fn post_completion(
    client: &HttpClient,
    route: &Route,
    body: Vec<u8>,
    timeout: Duration,
) -> Result<http::Response<Incoming>, PostFailure> {
    let not_sent = PostFailure::NotSent;
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(&route.completions)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "text/event-stream")
        .body(Full::new(Bytes::from(body)))
        .map_err(|err| not_sent(PoolError::Launch(format!("building request: {err}"))))?;
    if let Some(value) = route
        .auth
        .authorization()
        .await
        .map_err(|err| not_sent(PoolError::TurnRejected(err)))?
    {
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    match tokio::time::timeout(timeout, client.request(request)).await {
        Err(_) => Err(PostFailure::MaybeSent(PoolError::Launch(format!(
            "no response headers within {timeout:?}; the request may have been executed"
        )))),
        Ok(Err(err)) if err.is_connect() => Err(not_sent(PoolError::Launch(format!(
            "connect failed: {err}"
        )))),
        Ok(Err(err)) => Err(PostFailure::MaybeSent(PoolError::Launch(format!(
            "request failed after it may have been sent: {err}"
        )))),
        Ok(Ok(response)) => Ok(response),
    }
}

impl LocalOpenAiV1 {
    /// One unauthenticated `GET /v1/models`; an HTTP answer below 500 other than 429 proves the path, including a 401.
    pub(super) async fn probe_once(
        &self,
        models: &Uri,
        deadline: tokio::time::Instant,
    ) -> ProbeOutcome {
        let Ok(request) = Request::builder()
            .method(Method::GET)
            .uri(models)
            .body(Full::new(Bytes::new()))
        else {
            return ProbeOutcome::Unsupported;
        };
        match tokio::time::timeout_at(deadline, self.client.request(request)).await {
            Ok(Ok(response)) if akort_providers::probe::proves_path(response.status().as_u16()) => {
                ProbeOutcome::Reachable
            }
            _ => ProbeOutcome::Unreachable,
        }
    }
}

impl Observed for LocalOpenAiV1 {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        LocalOpenAiV1::with_observer(self, observer)
    }
}

/// The status alone: the response body is provider-controlled and may reflect the bearer.
pub(super) fn classify_status(status: StatusCode) -> PoolError {
    let detail = format!("HTTP {status}");
    if status.is_server_error()
        || matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
        )
    {
        PoolError::Launch(detail)
    } else {
        PoolError::TurnRejected(detail)
    }
}

/// Chat messages priming a replacement session: the summary as `system`, then the transcript in order.
pub(super) fn replay_messages(replay: &HandoffReplay) -> Vec<Value> {
    let summary = replay.summary.iter().map(|summary| {
        json!({
            "role": "system",
            "content": format!(
                "Summary of the earlier conversation (transcript {}..={}):\n{summary}",
                replay.covered_from, replay.covered_to
            ),
        })
    });
    let messages = replay.messages.iter().map(|message| match message.role {
        ReplayRole::Agent => json!({ "role": "assistant", "content": message.text }),
        ReplayRole::System => json!({ "role": "system", "content": message.text }),
        role @ (ReplayRole::Owner | ReplayRole::Coordinator) => {
            json!({ "role": "user", "content": format!("[{role}] {}", message.text) })
        }
    });
    summary.chain(messages).collect()
}

/// Placeholder `tool` replies for tool calls the last assistant message left unanswered.
pub(super) fn answer_dangling_tool_calls(transcript: &mut Vec<Value>) {
    let Some(last) = transcript.last() else {
        return;
    };
    if last["role"] != "assistant" {
        return;
    }
    let ids: Vec<String> = last["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|call| call["id"].as_str().map(str::to_owned))
        .collect();
    for id in ids {
        transcript.push(json!({
            "role": "tool",
            "tool_call_id": id,
            "content": TOOL_RESULT_PLACEHOLDER,
        }));
    }
}
