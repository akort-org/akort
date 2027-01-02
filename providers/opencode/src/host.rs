use super::*;

/// Where akortd reaches one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Endpoint {
    /// `http://127.0.0.1:{port}`.
    Tcp(String),
    /// The `control.sock` in a contained host's instance dir.
    Unix(PathBuf),
}

impl Endpoint {
    pub(super) fn uri(&self, instance_id: &str) -> String {
        match self {
            Self::Tcp(base) => format!("{base}#{instance_id}"),
            Self::Unix(sock) => format!("unix://{}#{instance_id}", sock.display()),
        }
    }
}

/// A contained instance's directory name, short so its `control.sock` fits `sun_path`.
pub(super) fn instance_dir_name(instance_id: &str) -> String {
    digest_hex(&[instance_id])[..12].to_owned()
}

/// `http://127.0.0.1:{port}#{instance_id}` or `unix://{…/oc/<dir>/control.sock}#{instance_id}` split into its endpoint and instance id.
pub(super) fn parse_host_uri(uri: &str) -> Option<(Endpoint, String)> {
    let (base, instance) = uri.rsplit_once('#')?;
    let valid_instance = !instance.is_empty()
        && instance
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid_instance {
        return None;
    }
    if let Some(sock) = base.strip_prefix("unix://") {
        let sock = Path::new(sock);
        let dir = sock.parent()?;
        let valid = sock.is_absolute()
            && sock.components().all(|c| {
                matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            })
            && sock.file_name()? == CONTROL_SOCKET_FILE
            && dir.file_name()? == instance_dir_name(instance).as_str()
            && dir.parent()?.file_name()? == "oc";
        return valid.then(|| (Endpoint::Unix(sock.to_path_buf()), instance.to_owned()));
    }
    let parsed: Uri = base.parse().ok()?;
    let valid = parsed.scheme_str() == Some("http")
        && parsed.host() == Some("127.0.0.1")
        && parsed.port_u16().is_some();
    valid.then(|| {
        (
            Endpoint::Tcp(base.trim_end_matches('/').to_owned()),
            instance.to_owned(),
        )
    })
}

pub(super) fn digest_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex::encode(&hasher.finalize()[..16])
}

/// The session id a binding's first launch creates, so a retried create is idempotent host-side.
pub(super) fn session_id_for(binding: &SessionBinding) -> String {
    format!("ses_akort_{}", digest_hex(&[&binding.session_bind_token]))
}

/// The prompt id for `intent_key` in a session; opencode dedupes on it, so retries never replay input.
pub(super) fn message_id_for(external_session_id: &str, intent_key: &str) -> String {
    format!(
        "msg_akort_{}",
        digest_hex(&[external_session_id, intent_key])
    )
}

pub(super) fn session_title(agent_id: &str, binding: &SessionBinding) -> String {
    format!("akort {agent_id} {}", binding.session_bind_token)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredBinding {
    pub(super) resume_attempt_id: String,
    pub(super) session_gen: i64,
    pub(super) session_bind_token: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) control_channel_uri: Option<String>,
    /// Kept after an exact unbind as durable proof the binding was dropped.
    pub(super) unbound: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) external_session_id: Option<String>,
    /// Written before the session RPC, so that a reattach can check what the session runs with.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) effort: Option<String>,
}

impl StoredBinding {
    pub(super) fn is_open_for(&self, binding: &SessionBinding) -> bool {
        !self.unbound && SessionBinding::from(self.clone()) == *binding
    }
}

impl From<&SessionBinding> for StoredBinding {
    fn from(binding: &SessionBinding) -> Self {
        Self {
            resume_attempt_id: binding.resume_attempt_id.clone(),
            session_gen: binding.session_gen,
            session_bind_token: binding.session_bind_token.clone(),
            control_channel_uri: binding.control_channel_uri.clone(),
            unbound: false,
            external_session_id: None,
            effort: None,
        }
    }
}

impl From<StoredBinding> for SessionBinding {
    fn from(stored: StoredBinding) -> Self {
        Self {
            resume_attempt_id: stored.resume_attempt_id,
            session_gen: stored.session_gen,
            session_bind_token: stored.session_bind_token,
            control_channel_uri: stored.control_channel_uri,
        }
    }
}

pub(super) fn akort_tag(agent_id: &str, binding: &SessionBinding) -> Value {
    json!({
        "agent_id": agent_id,
        "resume_attempt_id": binding.resume_attempt_id,
        "session_gen": binding.session_gen,
        "session_bind_token": binding.session_bind_token,
    })
}

pub(super) fn tag_matches(session: &Value, binding: &SessionBinding) -> bool {
    let tag = &session["metadata"]["akort"];
    tag["session_bind_token"] == binding.session_bind_token.as_str()
        && tag["session_gen"] == binding.session_gen
        && tag["resume_attempt_id"] == binding.resume_attempt_id.as_str()
}

/// An authenticated connection to one host instance.
pub struct OpenCodeHost {
    pub(super) endpoint: Endpoint,
    pub(super) authorization: HeaderValue,
    pub(super) dir: PathBuf,
    pub(super) pid: HostPid,
    pub(super) client: HttpClient,
    pub(super) timeout: Duration,
    /// A contained host sees only this workspace; `None` for a shared host.
    pub(super) worktree: Option<PathBuf>,
    /// The sandbox-writable dir holding only `control.sock`, removed with the host.
    pub(super) socket_dir: Option<PathBuf>,
    /// Shared-backend runtime home stored outside `dir`, removed when the host stops.
    pub(super) shared_runtime_home: Option<PathBuf>,
    /// Active single-owner OAuth refresh lease synced back and released on host stop.
    pub(super) oauth_lease: Option<oauth_lease::OAuthLease>,
}

/// What the daemon-private instance dir records about a host, so a reconnect can prove whose it is and where it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HostRecord {
    pub(super) control_channel_uri: String,
    pub(super) account_key: String,
    /// The one agent a per-agent host serves; `None` for an account-shared host.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) agent_id: Option<String>,
    /// Always set for a per-agent host.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) worktree: Option<PathBuf>,
    /// The process that a stop signals: the sandbox launcher behind a control socket, else the host itself once it answered.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) launcher: Option<HostPid>,
    pub(super) isolation_version: u32,
    pub(super) runtime_home: PathBuf,
    /// `null` for an account without a registered home; a record that omits it is refused.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) account_home: Option<PathBuf>,
    pub(super) start: HostStart,
}

/// Where a prompt sits on the host: in history (`Delivered`), waiting in the inbox, or unknown to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageState {
    Delivered { created_ms: Option<u64> },
    Queued,
    Absent,
}

/// An execution's end as the host recorded it in the session's messages.
#[derive(Debug, Clone)]
pub(super) struct IdleMarker {
    created_ms: u64,
    pub(super) outcome: TurnOutcome,
    pub(super) signal: Option<ProviderSignal>,
}

/// What the host proves about one prompt's turn.
#[derive(Debug, Clone)]
pub(super) enum PromptState {
    Absent,
    Queued,
    /// Delivered with no idle marker after it, so it belongs to the host's open turn; `active` is whether an execution is running.
    Open {
        active: bool,
    },
    Closed(IdleMarker),
}

const IDLE_MARKER_PAGES: usize = 64;

/// The first OpenCode that offers Akort's tools when tools are allowed by name.
const LOWEST_VERSION: Version = Version([2, 3, 0]);

/// The `2.6.7` that a host's version starts with. Nothing else of it is ever shown, as a host could send its password there.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version([u32; 3]);

impl Version {
    fn read(text: &str) -> Option<Self> {
        let (major, rest) = text.split_once('.')?;
        let (minor, rest) = rest.split_once('.')?;
        let end = rest.find(|c: char| !c.is_ascii_digit());
        let number = |group: &str| {
            let plain = (1..=5).contains(&group.len()) && group.bytes().all(|b| b.is_ascii_digit());
            group.parse::<u32>().ok().filter(|_| plain)
        };
        let patch = &rest[..end.unwrap_or(rest.len())];
        Some(Self([number(major)?, number(minor)?, number(patch)?]))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self([major, minor, patch]) = self;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// What a host says about itself.
pub(super) struct HostInfo {
    pub(super) pid: u32,
    version: Version,
}

/// Reads of a reattached prompt's state taken, all while it is still speculative, before it is promoted.
pub(super) const ADOPTION_PROBES: usize = 3;

/// A millisecond timestamp the host sent as a JSON number.
fn millis(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().filter(|ms| *ms >= 0.0).map(|ms| ms as u64))
}

/// Whether the last rule for everything begins exactly `wanted`, with only more that forbid behind it: the last rule that fits decides.
fn keeps_to(rules: &Value, wanted: &[Value]) -> bool {
    let rules = rules.as_array().map(Vec::as_slice).unwrap_or_default();
    let everything = |rule: &Value| rule["action"] == "*" && rule["resource"] == "*";
    let last = rules.iter().rposition(everything).unwrap_or(0);
    let more = rules[last..].strip_prefix(wanted);
    more.is_some_and(|more| more.iter().all(|rule| rule["effect"] == "deny"))
}

/// Whether a conversation runs as [`SESSION_AGENT`] and has no rules of its own, which OpenCode would put behind the agent's.
fn runs_as_ours(session: &Value) -> bool {
    let own = &session["permissions"];
    let none = own.is_null() || own.as_array().is_some_and(Vec::is_empty);
    session["agent"] == SESSION_AGENT && none
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
pub(super) fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The outcome and provider evidence of a failed execution's `error`.
pub(super) fn failure(error: &Value) -> (TurnOutcome, Option<ProviderSignal>) {
    let message = error["message"]
        .as_str()
        .map_or_else(|| error.to_string(), str::to_owned);
    (TurnOutcome::Failed(message), failure_signal(error))
}

pub(crate) struct HttpReply {
    pub(crate) status: StatusCode,
    pub(crate) body: Bytes,
}

impl HttpReply {
    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub(super) fn ok(self, what: &str) -> Result<Value, PoolError> {
        self.classified(what, PoolError::Launch)
    }

    /// Like [`Self::ok`] for session launch RPCs, where a 4xx is a permanent launch refusal the thread quotes; no error holds the body.
    pub(super) fn launch_ok(self, what: &str) -> Result<Value, PoolError> {
        let answered = format!("{what}: HTTP {}", self.status);
        self.classified(what, PoolError::LaunchRefused)
            .map_err(|error| match error {
                PoolError::LaunchRefused(_) => PoolError::LaunchRefused(answered),
                PoolError::Launch(_) => PoolError::Launch(answered),
                error => error,
            })
    }

    /// Like [`Self::ok`] for turn-time RPCs, where a 4xx is a permanent turn rejection.
    pub(super) fn turn_ok(self, what: &str) -> Result<Value, PoolError> {
        self.classified(what, PoolError::TurnRejected)
    }

    fn classified(
        self,
        what: &str,
        client_error: fn(String) -> PoolError,
    ) -> Result<Value, PoolError> {
        if self.status.is_success() {
            return Ok(self.json());
        }
        let snippet: String = String::from_utf8_lossy(&self.body)
            .chars()
            .take(300)
            .collect();
        let detail = format!("{what}: HTTP {}: {snippet}", self.status);
        let retryable = self.status.is_server_error()
            || matches!(
                self.status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
            );
        Err(if retryable {
            PoolError::Launch(detail)
        } else {
            client_error(detail)
        })
    }
}

pub(super) fn authorization(password: &str) -> Result<HeaderValue, PoolError> {
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("{BASIC_USER}:{password}"));
    let mut value = HeaderValue::from_str(&format!("Basic {encoded}"))
        .map_err(|_| PoolError::Launch("host password is not a valid header value".into()))?;
    value.set_sensitive(true);
    Ok(value)
}

impl OpenCodeHost {
    pub(super) fn request_builder(&self, method: Method, path: &str) -> http::request::Builder {
        let builder = match &self.endpoint {
            Endpoint::Tcp(base) => Request::builder().uri(format!("{base}{path}")),
            Endpoint::Unix(_) => Request::builder().uri(path).header(HOST, "localhost"),
        };
        builder
            .method(method)
            .header(AUTHORIZATION, self.authorization.clone())
    }

    /// One HTTP/1.1 exchange; over the control socket each request takes its own connection.
    pub(super) async fn send(
        &self,
        request: Request<Full<Bytes>>,
    ) -> Result<http::Response<Incoming>, String> {
        match &self.endpoint {
            Endpoint::Tcp(_) => self
                .client
                .request(request)
                .await
                .map_err(|err| err.to_string()),
            #[cfg(unix)]
            Endpoint::Unix(sock) => {
                let stream = tokio::net::UnixStream::connect(sock)
                    .await
                    .map_err(|err| format!("connecting the control socket: {err}"))?;
                let (mut sender, connection) =
                    hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                        .await
                        .map_err(|err| err.to_string())?;
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                sender
                    .send_request(request)
                    .await
                    .map_err(|err| err.to_string())
            }
            #[cfg(not(unix))]
            Endpoint::Unix(_) => {
                Err("Unix control sockets are unsupported on this platform".into())
            }
        }
    }

    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<HttpReply, PoolError> {
        let bytes = match body {
            Some(body) => Bytes::from(
                serde_json::to_vec(body)
                    .map_err(|err| PoolError::Launch(format!("encoding request: {err}")))?,
            ),
            None => Bytes::new(),
        };
        let request = self
            .request_builder(method, path)
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(bytes))
            .map_err(|err| PoolError::Launch(format!("building request: {err}")))?;
        let exchange = async {
            let response = self
                .send(request)
                .await
                .map_err(|err| PoolError::Launch(format!("request failed: {err}")))?;
            let status = response.status();
            let body = http_body_util::Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|err| PoolError::Launch(format!("reading response: {err}")))?
                .to_bytes();
            Ok(HttpReply { status, body })
        };
        let timeout = self.timeout;
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| PoolError::Launch(format!("no response within {timeout:?}")))?
    }

    /// Registers the agent's `akort` MCP server for sessions in `directory`; no error quotes the host's answer, the folder or the token.
    pub(super) async fn register_mcp(
        &self,
        directory: &str,
        server: &Value,
    ) -> Result<(), PoolError> {
        // `location[directory]`: every 2.x refuses a plain `location`, and takes any other key for its own folder.
        let path = format!(
            "/api/experimental/mcp/{MCP_SERVER_NAME}?location%5Bdirectory%5D={}",
            query_escape(directory)
        );
        let reply = self.call(Method::PUT, &path, Some(server)).await?;
        let status = reply.status;
        match reply.launch_ok("register akort MCP server") {
            Ok(_) => return Ok(()),
            Err(PoolError::LaunchRefused(_)) => {}
            Err(error) => return Err(error),
        }
        Err(PoolError::LaunchRefused(format!(
            "{} did not take Akort's tools (HTTP {}), so the agent was not started. \
             The two may not fit each other: look for an update of Akort and of OpenCode.",
            self.named().await,
            status.as_u16()
        )))
    }

    /// The host's name and version for a refusal.
    async fn named(&self) -> String {
        match self.info().await {
            Ok(info) => format!("OpenCode {}", info.version),
            Err(error) => {
                tracing::warn!(code = "opencode_version_unknown", error = %error.shown("opencode"), "a host whose launch is refused does not tell its version");
                "OpenCode (version unknown)".to_owned()
            }
        }
    }

    /// Refuses a launch unless the host itself says that its agent runs under our rules in `directory`; no error quotes a rule.
    pub(super) async fn ensure_rules(
        &self,
        directory: &str,
        role: Option<CanonicalRole>,
    ) -> Result<(), PoolError> {
        let folder = query_escape(directory);
        let path = format!("/api/agent?location%5Bdirectory%5D={folder}");
        let reply = self.call(Method::GET, &path, None).await?;
        let agents = match reply.launch_ok("list agents") {
            Ok(agents) => agents,
            Err(PoolError::LaunchRefused(_)) => Value::Null,
            Err(error) => return Err(error),
        };
        let wanted = opencode_rules(role);
        let agents = agents["data"].as_array().into_iter().flatten();
        let mut ours = agents
            .filter(|agent| agent["id"] == SESSION_AGENT)
            .peekable();
        if ours.peek().is_some() && ours.all(|agent| keeps_to(&agent["permissions"], &wanted)) {
            return Ok(());
        }
        Err(self.works_past_us().await)
    }

    async fn works_past_us(&self) -> PoolError {
        PoolError::LaunchRefused(format!(
            "{} does not keep to the tools that Akort allows and could work past it, so the agent was not started. \
             Look for an update of Akort.",
            self.named().await
        ))
    }

    /// Refuses a conversation that was just made, unless the host says that it runs under our rules alone.
    pub(super) async fn ensure_ours(&self, session: &Value) -> Result<(), PoolError> {
        match runs_as_ours(session) {
            true => Ok(()),
            false => Err(self.works_past_us().await),
        }
    }

    /// The one step before a conversation is used again: one that left our rules is set back while it rests, and read once more.
    pub(super) async fn take_up(&self, id: &str, session: Value) -> Result<Value, PoolError> {
        if runs_as_ours(&session) {
            return Ok(session);
        }
        self.ensure_resting(id).await?;
        let path = format!("/api/session/{id}");
        // A 204 proves nothing: OpenCode takes any name, so only the reading back does.
        for (method, path, change) in [
            (
                Method::POST,
                format!("{path}/agent"),
                json!({ "agent": SESSION_AGENT }),
            ),
            (Method::PATCH, path, json!({ "permissions": [] })),
        ] {
            let reply = self.call(method, &path, Some(&change)).await?;
            match reply.launch_ok("set back a session") {
                Ok(_) => {}
                Err(PoolError::LaunchRefused(_)) => return Err(self.works_past_us().await),
                Err(error) => return Err(error),
            }
        }
        let session = self.session(id).await?.unwrap_or_default();
        self.ensure_ours(&session).await?;
        Ok(session)
    }

    /// Nothing is changed in a conversation whose turn still runs.
    pub(super) async fn ensure_resting(&self, id: &str) -> Result<(), PoolError> {
        match self.session_active(id).await? {
            false => Ok(()),
            true => Err(PoolError::LaunchRefused(
                "OpenCode is still working in this conversation, so it was not taken up again. Send the message again."
                    .into(),
            )),
        }
    }

    /// Refuses a session directory a contained host cannot see.
    pub(super) fn admits(&self, directory: &str) -> Result<(), PoolError> {
        let Some(worktree) = &self.worktree else {
            return Ok(());
        };
        let canonical = std::fs::canonicalize(directory).map_err(|err| {
            PoolError::LaunchRefused(format!("opencode session directory {directory}: {err}"))
        })?;
        match canonical.starts_with(worktree) {
            true => Ok(()),
            false => Err(PoolError::LaunchRefused(format!(
                "opencode: session directory {directory} is outside the agent host's worktree {}",
                worktree.display()
            ))),
        }
    }

    /// Refuses an OpenCode older than [`LOWEST_VERSION`]: 2.0.0 to 2.0.5 answer 404, and 1.x sends its web page for any address.
    pub(super) async fn info(&self) -> Result<HostInfo, PoolError> {
        let reply = self.call(Method::GET, "/api/info", None).await?;
        let info = match reply.status {
            StatusCode::NOT_FOUND => Value::Null,
            status if status.is_success() => reply.json(),
            status => return Err(PoolError::Launch(format!("info: HTTP {status}"))),
        };
        let version = info["version"].as_str().and_then(Version::read);
        let version = version.filter(|version| *version >= LOWEST_VERSION);
        let pid = info["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok());
        let (Some(version), Some(pid)) = (version, pid) else {
            return Err(PoolError::LaunchRefused(format!(
                "Akort needs OpenCode {LOWEST_VERSION} or newer. The installed program is older, or it is not OpenCode. Install \
                 OpenCode 2, for example with `npm i -g @opencode/cli@latest` (the package opencode-ai stays at 1.x), then \
                 send again."
            )));
        };
        Ok(HostInfo { pid, version })
    }

    pub(super) async fn session(&self, session_id: &str) -> Result<Option<Value>, PoolError> {
        let reply = self
            .call(Method::GET, &format!("/api/session/{session_id}"), None)
            .await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(reply.ok("get session")?["data"].take()))
    }

    /// Whether the host holds the prompt `message_id`, delivered or still queued in the inbox.
    pub(super) async fn holds_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<bool, PoolError> {
        let state = self.message_state(session_id, message_id).await?;
        Ok(state != MessageState::Absent)
    }

    /// Where the prompt sits; `Absent` only when history, inbox and history again all miss, since delivery moves a prompt from the inbox to history.
    async fn message_state(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<MessageState, PoolError> {
        let delivered = self.history_state(session_id, message_id).await?;
        if delivered != MessageState::Absent {
            return Ok(delivered);
        }
        let inbox = self
            .call(
                Method::GET,
                &format!("/api/session/{session_id}/inbox"),
                None,
            )
            .await?
            .turn_ok("get inbox")?;
        let items = inbox["data"]
            .as_array()
            .ok_or_else(|| PoolError::Launch("host inbox is not a list".into()))?;
        let mut queued = false;
        for item in items {
            let id = item["id"]
                .as_str()
                .ok_or_else(|| PoolError::Launch("host inbox item has no id".into()))?;
            queued |= id == message_id;
        }
        if queued {
            return Ok(MessageState::Queued);
        }
        self.history_state(session_id, message_id).await
    }

    async fn history_state(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<MessageState, PoolError> {
        let reply = self
            .call(
                Method::GET,
                &format!("/api/session/{session_id}/message/{message_id}"),
                None,
            )
            .await?;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok(MessageState::Absent);
        }
        let message = reply.turn_ok("get message")?;
        let data = &message["data"];
        if data["id"] != message_id {
            return Err(PoolError::Launch(
                "host answered for another message".into(),
            ));
        }
        Ok(MessageState::Delivered {
            created_ms: millis(&data["time"]["created"]),
        })
    }

    /// Every idle marker of the session: the host writes one when an execution ends, and a prompt belongs to the turn that the first marker after it closes.
    async fn idle_markers(&self, session_id: &str) -> Result<Vec<IdleMarker>, PoolError> {
        let malformed = |what: &str| PoolError::Launch(format!("host idle marker {what}"));
        let mut markers = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..IDLE_MARKER_PAGES {
            let mut path = format!("/api/session/{session_id}/message?type=idle");
            if let Some(cursor) = &cursor {
                path.push_str("&cursor=");
                path.push_str(&query_escape(cursor));
            }
            let page = self
                .call(Method::GET, &path, None)
                .await?
                .ok("list idle markers")?;
            let items = page["data"]
                .as_array()
                .ok_or_else(|| PoolError::Launch("host message list is not a list".into()))?;
            for item in items.iter().filter(|item| item["type"] == "idle") {
                let created_ms = millis(&item["time"]["created"])
                    .ok_or_else(|| malformed("has no creation time"))?;
                let (outcome, signal) = match item["outcome"].as_str() {
                    Some("succeeded") => (TurnOutcome::Completed, None),
                    Some("interrupted") => (TurnOutcome::Cancelled, None),
                    Some("failed") => failure(&item["error"]),
                    _ => return Err(malformed("has no known outcome")),
                };
                markers.push(IdleMarker {
                    created_ms,
                    outcome,
                    signal,
                });
            }
            match &page["cursor"]["next"] {
                Value::Null => return Ok(markers),
                Value::String(next) => cursor = Some(next.clone()),
                _ => return Err(malformed("page cursor is not a string")),
            }
        }
        Err(PoolError::Launch(
            "host has more idle markers than akort reads".into(),
        ))
    }

    /// What the host proves about one prompt: queued, running as part of the open turn, or closed by an idle marker after it.
    pub(super) async fn prompt_state(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<PromptState, PoolError> {
        let created_ms = match self.message_state(session_id, message_id).await? {
            MessageState::Absent => return Ok(PromptState::Absent),
            MessageState::Queued => return Ok(PromptState::Queued),
            MessageState::Delivered { created_ms } => created_ms
                .ok_or_else(|| PoolError::Launch("host message has no creation time".into()))?,
        };
        let closing = self
            .idle_markers(session_id)
            .await?
            .into_iter()
            .filter(|marker| marker.created_ms > created_ms)
            .min_by_key(|marker| marker.created_ms);
        match closing {
            Some(marker) => Ok(PromptState::Closed(marker)),
            None => Ok(PromptState::Open {
                active: self.session_active(session_id).await?,
            }),
        }
    }

    /// Whether the host's agent is running `session_id` right now; a session it omits is idle.
    async fn session_active(&self, session_id: &str) -> Result<bool, PoolError> {
        let active = self
            .call(Method::GET, "/api/session/active", None)
            .await?
            .ok("active sessions")?;
        active["data"]
            .as_object()
            .map(|sessions| sessions.contains_key(session_id))
            .ok_or_else(|| PoolError::Launch("host active-session list is not an object".into()))
    }

    pub(super) fn read_bindings(&self) -> Result<Vec<StoredBinding>, PoolError> {
        read_bindings_in_dir(&self.dir)
    }

    /// The set a rewrite starts from; a missing one is never recreated without the bindings it held.
    pub(super) fn recorded_bindings(&self) -> Result<Vec<StoredBinding>, PoolError> {
        recorded_bindings_in_dir(&self.dir)
    }

    pub(super) fn write_bindings(&self, bindings: &[StoredBinding]) -> Result<(), PoolError> {
        let bytes = serde_json::to_vec(bindings)
            .map_err(|err| PoolError::Launch(format!("encoding bindings: {err}")))?;
        write_durably(&self.dir, BINDINGS_FILE, &bytes)
    }
}

/// A daemon-private file in the pinned `dir`, never through a link nor waiting on a FIFO; `None` when it is missing. Unbounded, as its writer is: akortd must be able to read back all it wrote.
#[cfg(unix)]
pub(super) fn read_own_file(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, PoolError> {
    use akort_providers::private_dir::{open_pinned_private_dir, read_private_file_at};
    use std::os::fd::AsFd;

    let failed = |err: &dyn std::fmt::Display| {
        PoolError::Launch(format!("reading {name} in {}: {err}", dir.display()))
    };
    let base = std::path::absolute(dir).map_err(|err| failed(&err))?;
    let pinned = open_pinned_private_dir(&base, &[], false).map_err(|err| failed(&err))?;
    match pinned {
        Some(pinned) => {
            read_private_file_at(pinned.as_fd(), name, u64::MAX).map_err(|err| failed(&err))
        }
        None => Ok(None),
    }
}

/// No host starts without Unix private folders, so no link or FIFO of a sandbox can be here.
#[cfg(not(unix))]
pub(super) fn read_own_file(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, PoolError> {
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(PoolError::Launch(format!(
            "reading {name} in {}: {err}",
            dir.display()
        ))),
    }
}

fn read_sidecar(dir: &Path) -> Result<Option<Vec<StoredBinding>>, PoolError> {
    read_own_file(dir, BINDINGS_FILE)?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|err| PoolError::Launch(format!("corrupt binding sidecar: {err}")))
        })
        .transpose()
}

/// For lookups of one token, where a missing sidecar just proves nothing about it.
pub(super) fn read_bindings_in_dir(dir: &Path) -> Result<Vec<StoredBinding>, PoolError> {
    Ok(read_sidecar(dir)?.unwrap_or_else(|| {
        tracing::warn!(
            code = "opencode_binding_sidecar_missing",
            dir = %dir.display(),
            "an opencode host has no binding sidecar; its bindings are unknown"
        );
        Vec::new()
    }))
}

/// The whole set; every host gets its sidecar before it starts, so a missing one is lost, not empty.
pub(super) fn recorded_bindings_in_dir(dir: &Path) -> Result<Vec<StoredBinding>, PoolError> {
    read_sidecar(dir)?.ok_or_else(|| {
        PoolError::Unverified(format!(
            "opencode: binding sidecar missing in {}",
            dir.display()
        ))
    })
}

/// Writes `name` in `dir` atomically through an exclusive, no-follow temp file.
pub(super) fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), PoolError> {
    akort_daemon_kernel::ipc::write_private_file(dir, name, bytes)
        .map(drop)
        .map_err(|err| PoolError::Launch(format!("writing {name}: {err}")))
}
