//! In-process OpenAI-compatible `/v1` streaming: a session is daemon state, never a child.
//!
//! A session is a message transcript keyed by `external_session_id`. Each turn POSTs the transcript to
//! `{base_url}/v1/chat/completions` with `stream=true`; HTTP 200 headers are the acceptance point and a
//! spawned task then reports the SSE stream to the [`TurnObserver`].
//!
//! The endpoint and bearer come from the session account's route ([`EndpointSource`], keyed explicitly by
//! account); without a source the single `LocalV1Config` endpoint is used. Routes speak `https://` over
//! rustls (ring provider, webpki roots plus `extra_root_certs_der`); `http://` is accepted only for a loopback
//! host so a bearer never crosses the network in clear. HTTP/1.1 keep-alive is pooled.
//!
//! With an agent MCP endpoint (`AKORT_MCP_SOCK`, or `state_dir`) and its `AKORT_AGENT_TOKEN`, each request carries the
//! agent's role-scoped gateway tools, and a response that calls them is answered in-turn: the adapter runs each call over
//! the agent's own socket, appends the `tool` results and re-POSTs, for at most `max_tool_rounds` rounds. Without an
//! endpoint, tool results arrive as ordinary user turn text, so an assistant message that made tool calls is followed by
//! placeholder `tool` messages to keep the transcript valid for strict servers.
//!
//! A turn's `replay` (committed transcript the session never saw) is appended ahead of the user text:
//! summary as `system`, agent messages as `assistant`, owner/coordinator messages as role-tagged `user`.
//! Sessions live only in daemon memory, so after a restart `reconcile_turn` reports `Unknown`.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use http::{Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use parking_lot::Mutex;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

use self::mcp_client::{McpBinding, Toolset, error_content};
use super::Observed;
use crate::Io;
use crate::containment::{ENV_AGENT_TOKEN, ENV_MCP_SOCK};
use crate::harness::agent_sockets::agent_mcp_endpoint;
use crate::harness::pool::{
    HandoffReplay, LaunchSpec, PoolError, ProbeOutcome, ProbeTarget, ReattachRefused, Reattached,
    ReplayRole, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    TerminateOutcome, ToolCallEvent, TurnAccepted, TurnAttempt, TurnObserver, TurnOutcome,
    TurnReconcile, TurnRequest, in_process_launch,
};
use crate::harness::{ProviderSignal, UNUSABLE_RETRY_AFTER_MS};
use crate::mcp::advisories::{CallUsage, SampleSession, UsageSample};
use crate::state::{AccountEndpoint, SecretRef};

const ACCEPTED_INTENTS_KEPT: usize = 256;
const TOOL_RESULT_PLACEHOLDER: &str =
    "The result of this tool call is delivered in the next user message.";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// A probe whose endpoint changed while it ran is stale; one re-probe of the new endpoint, then it fails closed.
const PROBE_ROUNDS: usize = 2;
const DEFAULT_MAX_TOOL_ROUNDS: usize = 16;
/// Caps a non-streaming `application/json` completion body.
const COMPLETION_JSON_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Resolution of a route's [`SecretRef`]; `file:` goes through one descriptor and fails closed.
pub mod secret_ref {
    #[cfg(unix)]
    use std::io::Read;

    #[cfg(unix)]
    use zeroize::Zeroize;
    use zeroize::Zeroizing;

    use super::SecretRef;

    const MAX_SECRET_BYTES: u64 = 64 * 1024;

    /// The secret text with trailing newlines trimmed; errors never carry secret bytes.
    pub fn resolve(secret: &SecretRef) -> Result<Zeroizing<String>, String> {
        match secret {
            SecretRef::Env(name) => match std::env::var(name) {
                Ok(value) => non_empty(Zeroizing::new(value), &format!("env var {name}")),
                Err(_) => Err(format!("secret env var {name} is not set")),
            },
            SecretRef::File(path) => read_file(path),
        }
    }

    fn non_empty(mut secret: Zeroizing<String>, origin: &str) -> Result<Zeroizing<String>, String> {
        let trimmed = secret.trim_end_matches(['\r', '\n']).len();
        secret.truncate(trimmed);
        if secret.is_empty() {
            return Err(format!("secret in {origin} is empty"));
        }
        if secret.chars().any(char::is_control) {
            return Err(format!("secret in {origin} contains control characters"));
        }
        Ok(secret)
    }

    /// The `fstat` fields a secret file is judged on.
    pub struct Stat {
        pub regular: bool,
        pub uid: u32,
        pub mode: u32,
        pub len: u64,
    }

    /// Regular file, owned by `euid`, no group/other access, within the size cap.
    pub fn check_stat(stat: &Stat, euid: u32) -> Result<(), String> {
        if !stat.regular {
            return Err("is not a regular file".into());
        }
        if stat.uid != euid {
            return Err("is not owned by the daemon user".into());
        }
        if stat.mode & 0o077 != 0 {
            return Err(format!(
                "must not be accessible by group or others (mode {:o})",
                stat.mode & 0o777
            ));
        }
        if stat.len > MAX_SECRET_BYTES {
            return Err(format!("exceeds {MAX_SECRET_BYTES} bytes"));
        }
        Ok(())
    }

    /// Walks `path` from `/` one `openat(O_NOFOLLOW)` at a time, so a symlink in any component fails the open.
    #[cfg(unix)]
    fn open_no_symlinks(path: &str) -> Result<std::fs::File, String> {
        use std::path::Component;

        use rustix::fs::{Mode, OFlags, openat};

        let path = std::path::Path::new(path);
        if !path.is_absolute() {
            return Err("must be an absolute path".into());
        }
        let names: Vec<_> = path
            .components()
            .skip(1)
            .map(|component| match component {
                Component::Normal(name) => Ok(name),
                _ => Err("must not contain `.` or `..` components"),
            })
            .collect::<Result<_, _>>()?;
        let (file_name, ancestors) = names.split_last().ok_or("must name a file")?;
        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = openat(rustix::fs::CWD, "/", dir_flags, Mode::empty())
            .map_err(|err| format!("cannot open /: {err}"))?;
        for name in ancestors {
            dir = openat(&dir, *name, dir_flags, Mode::empty())
                .map_err(|err| format!("cannot open directory {name:?} without symlinks: {err}"))?;
        }
        // O_NONBLOCK keeps a FIFO from blocking the open; the type check rejects it afterwards.
        let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        openat(&dir, *file_name, file_flags, Mode::empty())
            .map(std::fs::File::from)
            .map_err(|err| format!("cannot open file {file_name:?} without symlinks: {err}"))
    }

    /// Opens `path` without following a symlink in any component, then checks regular file, owner == euid, mode and size on that one descriptor and reads from it.
    #[cfg(unix)]
    pub fn read_file(path: &str) -> Result<Zeroizing<String>, String> {
        use std::os::unix::fs::MetadataExt;

        let mut file =
            open_no_symlinks(path).map_err(|reason| format!("secret file {path} {reason}"))?;
        let meta = file
            .metadata()
            .map_err(|err| format!("cannot stat secret file {path}: {err}"))?;
        let stat = Stat {
            regular: meta.is_file(),
            uid: meta.uid(),
            mode: meta.mode(),
            len: meta.len(),
        };
        check_stat(&stat, rustix::process::geteuid().as_raw())
            .map_err(|reason| format!("secret file {path} {reason}"))?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(meta.len() as usize + 1));
        (&mut file)
            .take(MAX_SECRET_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("cannot read secret file {path}: {err}"))?;
        if bytes.len() as u64 > MAX_SECRET_BYTES {
            return Err(format!(
                "secret file {path} exceeds {MAX_SECRET_BYTES} bytes"
            ));
        }
        let text = String::from_utf8(std::mem::take(&mut *bytes)).map_err(|err| {
            err.into_bytes().zeroize();
            format!("secret file {path} is not UTF-8")
        })?;
        non_empty(Zeroizing::new(text), &format!("file {path}"))
    }

    #[cfg(not(unix))]
    pub fn read_file(path: &str) -> Result<Zeroizing<String>, String> {
        Err(format!("secret file {path}: file secrets need a unix host"))
    }
}

/// An agent's MCP gateway session over its own socket or pipe: JSON-RPC over HTTP/1.1 `POST /mcp`, one connection per call.
mod mcp_client {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use bytes::Bytes;
    use http::header::{ACCEPT, AUTHORIZATION, CONNECTION, CONTENT_TYPE, HOST, HeaderValue};
    use http::{Method, Request};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper_util::rt::TokioIo;
    use parking_lot::Mutex;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    use zeroize::Zeroizing;

    use super::SseDecoder;
    use crate::mcp::gateway::{MCP_PROTOCOL_VERSION, MCP_SESSION_HEADER};

    const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
    const MAX_LIST_PAGES: usize = 32;
    /// OpenAI function names must match `^[a-zA-Z0-9_-]{1,64}$`.
    const NAME_MAX: usize = 64;
    const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

    /// A structured tool error the model can read as the `tool` message content.
    pub(super) fn error_content(code: &str, message: &str) -> String {
        json!({ "error": { "code": code, "message": message } }).to_string()
    }

    /// The gateway's tools as an OpenAI `tools` array, with a bijective map back from each function name.
    pub(super) struct Toolset {
        pub(super) openai: Vec<Value>,
        mcp_names: BTreeMap<String, String>,
    }

    impl Toolset {
        pub(super) fn new(tools: &[Value]) -> Self {
            let mut listed: Vec<(&str, &Value)> = tools
                .iter()
                .filter_map(|tool| {
                    let name = tool["name"].as_str().filter(|name| !name.is_empty())?;
                    Some((name, tool))
                })
                .collect();
            // Sorted, so which of two colliding names gets the suffix never depends on listing order.
            listed.sort_by_key(|(name, _)| *name);
            listed.dedup_by_key(|(name, _)| *name);
            let mut mcp_names = BTreeMap::new();
            let mut openai = Vec::with_capacity(listed.len());
            for (name, tool) in listed {
                let function = unique_function_name(name, &mcp_names);
                let parameters = tool
                    .get("inputSchema")
                    .filter(|schema| schema.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                openai.push(json!({
                    "type": "function",
                    "function": {
                        "name": function,
                        "description": tool["description"].as_str().unwrap_or_default(),
                        "parameters": parameters,
                    },
                }));
                mcp_names.insert(function, name.to_owned());
            }
            Self { openai, mcp_names }
        }

        pub(super) fn mcp_name(&self, function: &str) -> Option<&str> {
            self.mcp_names.get(function).map(String::as_str)
        }
    }

    /// `.` becomes `__` and any other character outside `[a-zA-Z0-9_-]` becomes `_`.
    pub(super) fn sanitized_function_name(mcp_name: &str) -> String {
        let mut name = String::with_capacity(mcp_name.len() + 8);
        for ch in mcp_name.chars() {
            match ch {
                '.' => name.push_str("__"),
                ch if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' => name.push(ch),
                _ => name.push('_'),
            }
        }
        name
    }

    /// The sanitized name, or (when too long or taken) a truncation plus a deterministic hash suffix that is free.
    pub(super) fn unique_function_name(mcp_name: &str, taken: &BTreeMap<String, String>) -> String {
        let base = sanitized_function_name(mcp_name);
        if base.len() <= NAME_MAX && !taken.contains_key(&base) {
            return base;
        }
        let mut salt = 0u32;
        loop {
            let mut input = mcp_name.as_bytes().to_vec();
            input.extend_from_slice(&salt.to_le_bytes());
            let suffix: String = Sha256::digest(&input)
                .iter()
                .take(4)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            // `base` is ASCII, so any byte index is a char boundary.
            let keep = base.len().min(NAME_MAX - suffix.len() - 1);
            let name = format!("{}-{suffix}", &base[..keep]);
            if !taken.contains_key(&name) {
                return name;
            }
            salt += 1;
        }
    }

    /// The content of a `tools/call` result: its text parts (other parts as JSON), marked when `isError`.
    fn result_content(result: &Value) -> String {
        let parts: Vec<String> = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .map(
                |part| match (part["type"].as_str(), part["text"].as_str()) {
                    (Some("text"), Some(text)) => text.to_owned(),
                    _ => part.to_string(),
                },
            )
            .collect();
        let text = if parts.is_empty() {
            result
                .get("structuredContent")
                .unwrap_or(result)
                .to_string()
        } else {
            parts.join("\n")
        };
        if result["isError"] == json!(true) {
            format!("Tool call failed: {text}")
        } else {
            text
        }
    }

    struct Reply {
        session_id: Option<String>,
        message: Option<Value>,
    }

    /// Aborts the HTTP connection driver however the exchange ends.
    struct AbortOnDrop(tokio::task::JoinHandle<()>);

    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    pub(super) struct McpBinding {
        endpoint: String,
        bearer: Zeroizing<String>,
        timeout: Duration,
        next_id: AtomicU64,
        session_id: Mutex<Option<String>>,
        /// The gateway answers `listChanged: false`, so one listing serves the whole session.
        tools: tokio::sync::Mutex<Option<Arc<Toolset>>>,
    }

    impl McpBinding {
        pub(super) fn new(
            endpoint: String,
            bearer: Zeroizing<String>,
            timeout: Duration,
        ) -> Arc<Self> {
            Arc::new(Self {
                endpoint,
                bearer,
                timeout,
                next_id: AtomicU64::new(1),
                session_id: Mutex::new(None),
                tools: tokio::sync::Mutex::new(None),
            })
        }

        pub(super) fn serves(&self, endpoint: &str, bearer: &str) -> bool {
            self.endpoint == endpoint && bool::from(self.bearer.as_bytes().ct_eq(bearer.as_bytes()))
        }

        /// Opens the MCP session and lists its tools on first use.
        pub(super) async fn toolset(&self) -> Result<Arc<Toolset>, String> {
            let mut cached = self.tools.lock().await;
            if let Some(tools) = cached.as_ref() {
                return Ok(tools.clone());
            }
            // A session without a cached listing never finished its handshake (failed or interrupted): start over.
            self.close().await;
            let reply = self
                .rpc(
                    "initialize",
                    json!({
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {},
                        "clientInfo": { "name": "akortd-local-v1", "version": env!("CARGO_PKG_VERSION") },
                    }),
                )
                .await?;
            result_of(reply.message, "initialize")?;
            let session_id = reply
                .session_id
                .ok_or("the MCP gateway minted no Mcp-Session-Id")?;
            *self.session_id.lock() = Some(session_id);
            self.send(
                Method::POST,
                Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
                None,
            )
            .await?;
            let mut tools = Vec::new();
            let mut cursor: Option<String> = None;
            for _ in 0..MAX_LIST_PAGES {
                let params = cursor
                    .take()
                    .map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
                let result =
                    result_of(self.rpc("tools/list", params).await?.message, "tools/list")?;
                tools.extend(result["tools"].as_array().into_iter().flatten().cloned());
                cursor = result["nextCursor"]
                    .as_str()
                    .filter(|cursor| !cursor.is_empty())
                    .map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            if cursor.is_some() {
                return Err(format!(
                    "MCP tools/list did not end within {MAX_LIST_PAGES} pages"
                ));
            }
            let toolset = Arc::new(Toolset::new(&tools));
            *cached = Some(toolset.clone());
            Ok(toolset)
        }

        /// The `tool` message content for one call; every failure is a structured error, never a hang.
        pub(super) async fn call_tool(&self, name: &str, arguments: Value) -> String {
            let reply = self
                .rpc(
                    "tools/call",
                    json!({ "name": name, "arguments": arguments }),
                )
                .await;
            match reply.map(|reply| reply.message) {
                Ok(Some(message)) => match message.get("error") {
                    Some(error) => json!({ "error": error }).to_string(),
                    None => result_content(&message["result"]),
                },
                Ok(None) => error_content("TRANSPORT", "the MCP gateway sent no response"),
                Err(error) => error_content(
                    "TRANSPORT",
                    &format!("the tool call may or may not have run: {error}"),
                ),
            }
        }

        /// Best-effort, bounded `DELETE /mcp` of an opened session.
        pub(super) async fn close(&self) {
            if self.session_id.lock().is_none() {
                return;
            }
            let _ =
                tokio::time::timeout(CLOSE_TIMEOUT, self.send(Method::DELETE, None, None)).await;
            *self.session_id.lock() = None;
        }

        async fn rpc(&self, method: &str, params: Value) -> Result<Reply, String> {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            self.send(Method::POST, Some(request), Some(id)).await
        }

        async fn send(
            &self,
            method: Method,
            body: Option<Value>,
            id: Option<u64>,
        ) -> Result<Reply, String> {
            tokio::time::timeout(self.timeout, self.exchange(method, body, id))
                .await
                .map_err(|_| format!("no MCP answer within {:?}", self.timeout))?
        }

        async fn exchange(
            &self,
            method: Method,
            body: Option<Value>,
            id: Option<u64>,
        ) -> Result<Reply, String> {
            let io = connect(&self.endpoint)
                .await
                .map_err(|err| format!("cannot reach the agent MCP endpoint: {err}"))?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake::<_, Full<Bytes>>(TokioIo::new(io))
                    .await
                    .map_err(|err| format!("MCP handshake failed: {err}"))?;
            let _driver = AbortOnDrop(tokio::spawn(async move {
                let _ = connection.await;
            }));
            let mut request = Request::builder()
                .method(method)
                .uri("/mcp")
                .header(HOST, "localhost")
                .header(ACCEPT, "application/json, text/event-stream")
                .header(CONNECTION, "close");
            if body.is_some() {
                request = request.header(CONTENT_TYPE, "application/json");
            }
            if let Some(session_id) = self.session_id.lock().clone() {
                request = request.header(MCP_SESSION_HEADER, session_id);
            }
            let mut line = Zeroizing::new(String::with_capacity(self.bearer.len() + 7));
            line.push_str("Bearer ");
            line.push_str(&self.bearer);
            let mut authorization = HeaderValue::from_str(&line)
                .map_err(|_| "the agent bearer is not a valid header value".to_owned())?;
            authorization.set_sensitive(true);
            let payload = body.map(|body| body.to_string()).unwrap_or_default();
            let mut request = request
                .body(Full::new(Bytes::from(payload)))
                .map_err(|err| format!("building MCP request: {err}"))?;
            request.headers_mut().insert(AUTHORIZATION, authorization);
            let response = sender
                .send_request(request)
                .await
                .map_err(|err| format!("MCP request failed: {err}"))?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("the MCP gateway answered HTTP {status}"));
            }
            let session_id = response
                .headers()
                .get(MCP_SESSION_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let event_stream = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    value
                        .trim_start()
                        .to_ascii_lowercase()
                        .starts_with("text/event-stream")
                });
            let message = match id {
                Some(id) => Some(read_message(response.into_body(), event_stream, id).await?),
                None => None,
            };
            Ok(Reply {
                session_id,
                message,
            })
        }
    }

    fn result_of(message: Option<Value>, method: &str) -> Result<Value, String> {
        let mut message = message.ok_or_else(|| format!("MCP {method} sent no response"))?;
        if let Some(error) = message.get("error") {
            return Err(format!("MCP {method} failed: {error}"));
        }
        Ok(message["result"].take())
    }

    /// The JSON-RPC response answering `id`, from a JSON body or the first matching SSE event.
    async fn read_message(
        mut body: Incoming,
        event_stream: bool,
        id: u64,
    ) -> Result<Value, String> {
        let mut sse = SseDecoder::default();
        let mut buffer = Vec::new();
        let mut total = 0usize;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|err| format!("MCP response read failed: {err}"))?;
            let Ok(data) = frame.into_data() else {
                continue;
            };
            total += data.len();
            if total > MAX_RESPONSE_BYTES {
                return Err(format!("MCP response exceeds {MAX_RESPONSE_BYTES} bytes"));
            }
            if !event_stream {
                buffer.extend_from_slice(&data);
                continue;
            }
            for payload in sse.push(&data) {
                if let Ok(message) = serde_json::from_str::<Value>(&payload)
                    && message["id"] == json!(id)
                {
                    return Ok(message);
                }
            }
        }
        if event_stream {
            return Err("MCP event stream ended without the response".into());
        }
        let message: Value = serde_json::from_slice(&buffer)
            .map_err(|err| format!("malformed MCP response: {err}"))?;
        if message["id"] != json!(id) {
            return Err("MCP response id does not match the request".into());
        }
        Ok(message)
    }

    #[cfg(unix)]
    async fn connect(endpoint: &str) -> std::io::Result<tokio::net::UnixStream> {
        tokio::net::UnixStream::connect(endpoint).await
    }

    #[cfg(windows)]
    async fn connect(
        endpoint: &str,
    ) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
        use tokio::net::windows::named_pipe::ClientOptions;
        const ERROR_PIPE_BUSY: i32 = 231;
        for _ in 0..16 {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(client),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the agent MCP pipe stayed busy",
        ))
    }

    #[cfg(not(any(unix, windows)))]
    async fn connect(_endpoint: &str) -> std::io::Result<tokio::io::DuplexStream> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "agent MCP endpoints need Unix or Windows",
        ))
    }
}

/// The route endpoint of an account, keyed explicitly by the account; `None` means the account has no route.
pub trait EndpointSource: Send + Sync {
    fn endpoint(&self, account_key: &str) -> Option<AccountEndpoint>;

    /// Bumped on every route change of `account_key`, so a probe can tell A→B→A from no change; back it with `AccountMeta.probe_epoch` or a route counter.
    fn route_epoch(&self, _account_key: &str) -> u64 {
        0
    }
}

/// A fixed account → endpoint map, such as the one built from the daemon's `--route-endpoint` flags.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaticEndpoints(pub BTreeMap<String, AccountEndpoint>);

impl EndpointSource for StaticEndpoints {
    fn endpoint(&self, account_key: &str) -> Option<AccountEndpoint> {
        self.0.get(account_key).cloned()
    }
}

/// A bearer secret that never prints: `Debug` is redacted and the bytes are zeroed on drop.
#[derive(Clone)]
pub struct ApiKey(Zeroizing<String>);

impl ApiKey {
    pub fn new(secret: impl Into<String>) -> Self {
        Self(Zeroizing::new(secret.into()))
    }
}

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

impl PartialEq for ApiKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_bytes().ct_eq(other.0.as_bytes()).into()
    }
}

impl Eq for ApiKey {}

/// Where the bearer token comes from; `Env` is read at each request so rotation needs no restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeySource {
    Env(String),
    Secret(ApiKey),
}

impl ApiKeySource {
    fn resolve(&self) -> Result<Option<Zeroizing<String>>, String> {
        let secret = match self {
            Self::Secret(key) => key.0.clone(),
            Self::Env(name) => match std::env::var(name) {
                Ok(value) => Zeroizing::new(value),
                Err(_) => return Err(format!("api key env var {name} is not set")),
            },
        };
        Ok((!secret.is_empty()).then_some(secret))
    }
}

/// Endpoint settings for the in-process `/v1` client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalV1Config {
    /// Endpoint used only when no [`EndpointSource`] is installed: `https://host[:port]` (or loopback `http://`), optionally with a path prefix; the adapter appends `/v1/chat/completions`.
    pub base_url: String,
    /// Used when the launch spec names no model.
    pub model: String,
    /// Bearer for the `base_url` endpoint; a route's own `secret` replaces it.
    pub api_key: Option<ApiKeySource>,
    /// Bounds the wait for response headers and each gap between stream frames.
    pub request_timeout: Duration,
    /// DER certificates trusted in addition to the webpki roots, such as a private CA.
    pub extra_root_certs_der: Vec<Vec<u8>>,
    /// Resolves an agent's MCP endpoint when the launch env carries no `AKORT_MCP_SOCK`; `None` leaves such a session tool-less.
    pub state_dir: Option<PathBuf>,
    /// Gateway tool rounds one turn may run before it fails; `0` attaches no tools at all.
    pub max_tool_rounds: usize,
}

impl Default for LocalV1Config {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8000".into(),
            model: "default".into(),
            api_key: None,
            request_timeout: Duration::from_secs(120),
            extra_root_certs_der: Vec::new(),
            state_dir: None,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
        }
    }
}

type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// A rustls client config over the webpki roots plus `extra_der`; the error names the first unusable extra root.
// rustls deprecates the ring provider constructor only for lacking post-quantum groups, which ring cannot offer.
#[allow(deprecated)]
pub(crate) fn tls_client_config(extra_der: &[Vec<u8>]) -> (rustls::ClientConfig, Option<String>) {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut error = None;
    for (index, der) in extra_der.iter().enumerate() {
        if let Err(err) = roots.add(rustls::pki_types::CertificateDer::from(der.clone())) {
            error.get_or_insert(format!(
                "extra root certificate #{index} is unusable: {err}"
            ));
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring supports the default protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    (config, error)
}

/// The URLs and bearer source one account's turns use.
struct Route {
    completions: Uri,
    models: Uri,
    epoch: u64,
    auth: RouteAuth,
}

enum RouteAuth {
    Anonymous,
    Config(ApiKeySource),
    Ref(SecretRef),
}

impl RouteAuth {
    /// The bearer, re-read on every call so rotation needs no restart.
    async fn bearer(&self) -> Result<Option<Zeroizing<String>>, String> {
        match self {
            Self::Anonymous => Ok(None),
            Self::Config(source) => source.resolve(),
            Self::Ref(secret @ SecretRef::Env(_)) => secret_ref::resolve(secret).map(Some),
            Self::Ref(secret @ SecretRef::File(_)) => {
                let secret = secret.clone();
                tokio::task::spawn_blocking(move || secret_ref::resolve(&secret).map(Some))
                    .await
                    .map_err(|err| format!("secret read aborted: {err}"))?
            }
        }
    }
}

/// `base` with `/v1/{leaf}` appended; only `https`, or `http` to a loopback IP literal, with a well-formed port and no userinfo, query or fragment.
pub(crate) fn route_uri(base: &str, leaf: &str) -> Result<Uri, String> {
    if base.contains(['#', '?']) {
        return Err("endpoint url must not carry a fragment or query".into());
    }
    let base = base.trim_end_matches('/');
    let uri: Uri = format!("{base}/v1/{leaf}")
        .parse()
        .map_err(|err| format!("invalid endpoint url: {err}"))?;
    let authority = uri
        .authority()
        .ok_or_else(|| "endpoint url has no host".to_owned())?;
    if authority.as_str().contains('@') {
        return Err("endpoint url must not carry userinfo".into());
    }
    let host = authority.host();
    let port = &authority.as_str()[host.len()..];
    let port_ok = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            digits.bytes().all(|byte| byte.is_ascii_digit())
                && digits.parse::<u16>().is_ok_and(|port| port != 0)
        });
    if !port_ok {
        return Err("endpoint url has a malformed port".into());
    }
    // A name can resolve to a non-loopback address, so only an IP literal proves loopback.
    let loopback = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    match uri.scheme_str() {
        Some("https") => Ok(uri),
        Some("http") if loopback => Ok(uri),
        _ => Err("endpoint url must be https:// (http:// only for a loopback host)".into()),
    }
}

struct SessionState {
    transcript: Vec<Value>,
    accepted: VecDeque<(String, TurnAccepted)>,
    evicted_intents: bool,
    cumulative_input_tokens: u64,
}

/// Stays in `Session::active` until the turn settles so a cancelled turn's partial reply lands before the next turn starts.
struct ActiveTurn {
    attempt: TurnAttempt,
    cancel: Option<oneshot::Sender<()>>,
}

/// Intents whose request may have reached the server without an HTTP reply; never resent, never provably unexecuted.
#[derive(Default)]
struct UncertainIntents {
    keys: VecDeque<String>,
    overflowed: bool,
}

struct Session {
    agent_id: String,
    account_key: String,
    /// The binding the session was last opened under; a turn keeps the one it was delivered under.
    identity: Mutex<SampleSession>,
    session_bind_token: Mutex<String>,
    model: Option<String>,
    started: Instant,
    state: tokio::sync::Mutex<SessionState>,
    uncertain: Mutex<UncertainIntents>,
    active: Mutex<Option<ActiveTurn>>,
    /// Signals `true` via `send_replace(true)` when `terminate` closes this binding, persisting even with 0 subscribers.
    terminated: tokio::sync::watch::Sender<bool>,
    /// Completion receivers for all spawned `TurnTask`s (including earlier tasks still running observer callbacks).
    active_tasks: Mutex<Vec<tokio::sync::watch::Receiver<bool>>>,
    /// The agent's gateway endpoint and bearer from its latest launch; `None` runs the session without MCP tools.
    mcp: Mutex<Option<Arc<McpBinding>>>,
}

/// Marks its intent uncertain on drop unless disarmed, so a failed or abandoned POST can never read as unexecuted.
struct InFlightPost<'a> {
    session: &'a Session,
    intent_key: &'a str,
    armed: bool,
}

impl<'a> InFlightPost<'a> {
    fn new(session: &'a Session, intent_key: &'a str) -> Self {
        Self {
            session,
            intent_key,
            armed: true,
        }
    }

    /// The server answered with an HTTP status, or the request provably never left.
    fn disarm(&mut self) {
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
enum PostFailure {
    NotSent(PoolError),
    MaybeSent(PoolError),
}

impl Session {
    fn new(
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

    fn is_uncertain(&self, intent_key: &str) -> bool {
        self.uncertain
            .lock()
            .keys
            .iter()
            .any(|key| key == intent_key)
    }

    fn cancel_active(&self, attempt: Option<&TurnAttempt>) {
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
    config: LocalV1Config,
    client: HttpClient,
    tls_error: Option<String>,
    endpoints: Option<Arc<dyn EndpointSource>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    /// Exact `(external_session_id, session_bind_token)` pairs already completely terminated by this adapter instance.
    unbound: Mutex<VecDeque<(String, String)>>,
    observer: Option<Arc<dyn TurnObserver>>,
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

    fn record_unbound(&self, external_session_id: String, session_bind_token: String) {
        let mut unbound = self.unbound.lock();
        let entry = (external_session_id, session_bind_token);
        if !unbound.contains(&entry) {
            unbound.push_back(entry);
            if unbound.len() > UNBOUND_HISTORY_KEPT {
                unbound.pop_front();
            }
        }
    }

    fn was_unbound(&self, external_session_id: &str, session_bind_token: &str) -> bool {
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

    fn route(&self, account_key: &str) -> Result<Route, PoolError> {
        let refused = |message: String| PoolError::LaunchRefused(format!("local-v1 {message}"));
        if let Some(message) = &self.tls_error {
            return Err(refused(message.clone()));
        }
        let epoch = self
            .endpoints
            .as_ref()
            .map_or(0, |endpoints| endpoints.route_epoch(account_key));
        let (base, auth) = match &self.endpoints {
            Some(endpoints) => {
                let endpoint = endpoints.endpoint(account_key).ok_or_else(|| {
                    refused(format!("account {account_key} has no route endpoint"))
                })?;
                let auth = endpoint.secret.map_or(RouteAuth::Anonymous, RouteAuth::Ref);
                (endpoint.url, auth)
            }
            None => {
                let auth = self
                    .config
                    .api_key
                    .clone()
                    .map_or(RouteAuth::Anonymous, RouteAuth::Config);
                (self.config.base_url.clone(), auth)
            }
        };
        Ok(Route {
            completions: route_uri(&base, "chat/completions").map_err(&refused)?,
            models: route_uri(&base, "models").map_err(&refused)?,
            epoch,
            auth,
        })
    }

    fn session(&self, external_session_id: &str) -> Result<Arc<Session>, PoolError> {
        self.sessions
            .lock()
            .get(external_session_id)
            .cloned()
            .ok_or_else(|| {
                PoolError::TurnRejected(format!("unknown local-v1 session {external_session_id}"))
            })
    }

    async fn open_session(
        &self,
        external_session_id: String,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
        keep_existing: bool,
    ) -> Result<SessionLaunch, PoolError> {
        let mcp_target = self.mcp_target(key, spec)?;
        self.route(&key.account_key)?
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
fn completion_body(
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

async fn post_completion(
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
    if let Some(secret) = route
        .auth
        .bearer()
        .await
        .map_err(|err| not_sent(PoolError::TurnRejected(err)))?
    {
        let mut line = Zeroizing::new(String::with_capacity(secret.len() + 7));
        line.push_str("Bearer ");
        line.push_str(&secret);
        drop(secret);
        // hyper keeps its own copy of the header value, which cannot be zeroized.
        let mut value = HeaderValue::from_str(&line).map_err(|_| {
            not_sent(PoolError::TurnRejected(
                "api key is not a valid header value".into(),
            ))
        })?;
        value.set_sensitive(true);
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
    async fn probe_once(&self, models: &Uri, deadline: tokio::time::Instant) -> ProbeOutcome {
        let Ok(request) = Request::builder()
            .method(Method::GET)
            .uri(models)
            .body(Full::new(Bytes::new()))
        else {
            return ProbeOutcome::Unsupported;
        };
        match tokio::time::timeout_at(deadline, self.client.request(request)).await {
            Ok(Ok(response)) if crate::harness::outage::proves_path(response.status().as_u16()) => {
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
fn classify_status(status: StatusCode) -> PoolError {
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
fn replay_messages(replay: &HandoffReplay) -> Vec<Value> {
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
fn answer_dangling_tool_calls(transcript: &mut Vec<Value>) {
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

/// Incremental SSE decoder yielding each event's joined `data:` payload.
#[derive(Default)]
struct SseDecoder {
    buffer: Vec<u8>,
    data: Vec<String>,
}

impl SseDecoder {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=newline).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
                continue;
            }
            let line = String::from_utf8_lossy(&line);
            if let Some(rest) = line.strip_prefix("data") {
                let rest = rest.strip_prefix(':').unwrap_or(rest);
                self.data
                    .push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
            }
        }
        events
    }
}

#[derive(Default)]
struct ToolCallAssembly {
    id: String,
    name: String,
    arguments: String,
}

/// An OpenAI-compatible `usage` object; `prompt` includes `cached`, `completion` includes `reasoning`.
#[derive(Clone, Copy, Default)]
struct StreamUsage {
    prompt: u64,
    completion: u64,
    cached: u64,
    reasoning: u64,
}

impl StreamUsage {
    fn plus(self, other: Self) -> Self {
        Self {
            prompt: self.prompt.saturating_add(other.prompt),
            completion: self.completion.saturating_add(other.completion),
            cached: self.cached.saturating_add(other.cached),
            reasoning: self.reasoning.saturating_add(other.reasoning),
        }
    }
}

/// A non-streaming `chat.completion` body as one stream chunk: `message` becomes `delta`, tool calls get their index.
fn completion_as_chunk(mut completion: Value) -> Value {
    let Some(choice) = completion
        .get_mut("choices")
        .and_then(|choices| choices.get_mut(0))
        .and_then(Value::as_object_mut)
    else {
        return completion;
    };
    let mut message = choice.remove("message").unwrap_or(Value::Null);
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            if let Some(call) = call.as_object_mut() {
                call.insert("index".into(), json!(index));
            }
        }
    }
    if !choice.get("finish_reason").is_some_and(Value::is_string) {
        choice.insert("finish_reason".into(), json!("stop"));
    }
    choice.insert("delta".into(), message);
    completion
}

#[derive(Default)]
struct TurnStream {
    text: String,
    tool_calls: BTreeMap<u64, ToolCallAssembly>,
    finished: bool,
    done: bool,
    /// The current round's usage; earlier tool rounds are folded into `prior_usage`.
    usage: Option<StreamUsage>,
    prior_usage: Option<StreamUsage>,
    /// The last usage any round reported: the size of the context the model last saw, never a sum across rounds.
    latest_usage: Option<StreamUsage>,
    round: u32,
    /// Every distinct `model` the server reported executing, in first-seen order; never the requested model.
    reported_models: Vec<String>,
    error: Option<String>,
    error_signal: Option<ProviderSignal>,
}

/// The only provider-error reasons local-v1 reports; fixed codes, so provider text never reaches evidence or logs.
#[derive(Clone, Copy)]
enum ErrorReason {
    Credential,
    UnknownModel,
    RateLimited,
    ServerError,
}

impl ErrorReason {
    fn code(self) -> &'static str {
        match self {
            Self::Credential => "local-v1:credential-rejected",
            Self::UnknownModel => "local-v1:unknown-model",
            Self::RateLimited => "local-v1:rate-limited",
            Self::ServerError => "local-v1:server-error",
        }
    }
}

/// Classifies an in-stream `error` object into a fixed reason and its status; the object's text is only matched, never copied.
fn stream_error_reason(error: &Value) -> Option<(ErrorReason, u16)> {
    let tag = format!(
        "{} {}",
        error["type"].as_str().unwrap_or_default(),
        error["code"].as_str().unwrap_or_default()
    )
    .to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| tag.contains(needle));
    let status = [&error["status"], &error["code"]]
        .into_iter()
        .find_map(|value| value.as_u64())
        .and_then(|status| u16::try_from(status).ok());
    if matches!(status, Some(401 | 403)) || has(&["invalid_api_key", "authentication"]) {
        Some((ErrorReason::Credential, status.unwrap_or(401)))
    } else if has(&["model_not_found"]) {
        Some((ErrorReason::UnknownModel, status.unwrap_or(404)))
    } else if status == Some(429) || has(&["rate_limit", "insufficient_quota"]) {
        Some((ErrorReason::RateLimited, 429))
    } else if let Some(status) = status.filter(|status| (500..600).contains(status)) {
        Some((ErrorReason::ServerError, status))
    } else if has(&["server_error", "overloaded"]) {
        Some((ErrorReason::ServerError, 500))
    } else {
        None
    }
}

fn stream_error_signal(reason: ErrorReason, status: u16) -> ProviderSignal {
    ProviderSignal {
        http_status: Some(status),
        credential_rejected: matches!(reason, ErrorReason::Credential),
        unknown_model: matches!(reason, ErrorReason::UnknownModel),
        reason_code: reason.code().to_owned(),
        ..ProviderSignal::default()
    }
}

/// Evidence of a rejected request, from its status and `Retry-After` (delta seconds) only: the body may reflect the bearer.
fn rejection_signal(response: &http::Response<Incoming>) -> Option<ProviderSignal> {
    let status = response.status().as_u16();
    if status != 429 && !(500..600).contains(&status) {
        return None;
    }
    Some(ProviderSignal {
        http_status: Some(status),
        retry_after_ms: retry_after_ms(response.headers(), chrono::Utc::now()),
        reason_code: format!("local-v1:http_{status}"),
        ..ProviderSignal::default()
    })
}

/// `Retry-After` as delta-seconds or an HTTP-date; a header that is present but unusable is never read as absent.
fn retry_after_ms(headers: &http::HeaderMap, now: chrono::DateTime<chrono::Utc>) -> Option<u64> {
    let value = headers.get(http::header::RETRY_AFTER)?;
    let Some(text) = value.to_str().ok().map(str::trim) else {
        return Some(UNUSABLE_RETRY_AFTER_MS);
    };
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(
            text.parse::<u64>()
                .map_or(UNUSABLE_RETRY_AFTER_MS, |seconds| {
                    seconds.saturating_mul(1_000)
                }),
        );
    }
    match chrono::DateTime::parse_from_rfc2822(text) {
        Ok(at) => Some(u64::try_from((at.to_utc() - now).num_milliseconds()).unwrap_or(0)),
        Err(_) => Some(UNUSABLE_RETRY_AFTER_MS),
    }
}

/// A transport failure of an accepted stream: nothing the provider said, so only the network class applies.
fn network_signal(reason: &str) -> ProviderSignal {
    ProviderSignal {
        network_failure: true,
        reason_code: format!("local-v1:{reason}"),
        ..ProviderSignal::default()
    }
}

impl TurnStream {
    /// Starts the response to a tool round: usage and reported models carry over, the round's reply does not.
    fn next_round(&mut self) {
        self.prior_usage = self.total_usage();
        self.usage = None;
        self.text.clear();
        self.tool_calls.clear();
        self.finished = false;
        self.done = false;
        self.round += 1;
    }

    fn total_usage(&self) -> Option<StreamUsage> {
        match (self.prior_usage, self.usage) {
            (Some(prior), Some(round)) => Some(prior.plus(round)),
            (prior, round) => prior.or(round),
        }
    }

    /// Folds one SSE payload in; returns the text delta and whether tool calls just became final.
    fn apply(&mut self, payload: &str) -> (Option<String>, bool) {
        if payload.trim() == "[DONE]" {
            self.done = true;
            return (None, false);
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
            self.error = Some("malformed stream chunk".into());
            return (None, false);
        };
        if let Some(error) = chunk.get("error") {
            let reason = stream_error_reason(error);
            self.error_signal = reason.map(|(reason, status)| stream_error_signal(reason, status));
            self.error = Some(match reason {
                Some((reason, status)) => format!("provider error {status} ({})", reason.code()),
                None => "provider stream error".into(),
            });
            return (None, false);
        }
        if let Some(model) = chunk
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            && !self.reported_models.iter().any(|seen| seen == model)
        {
            self.reported_models.push(model.to_owned());
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            let tokens =
                |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
            self.usage = Some(StreamUsage {
                prompt: tokens("/prompt_tokens"),
                completion: tokens("/completion_tokens"),
                cached: tokens("/prompt_tokens_details/cached_tokens"),
                reasoning: tokens("/completion_tokens_details/reasoning_tokens"),
            });
            self.latest_usage = self.usage;
        }
        let Some(choice) = chunk["choices"].get(0) else {
            return (None, false);
        };
        let delta = &choice["delta"];
        let text = delta["content"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        if let Some(text) = &text {
            self.text.push_str(text);
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let entry = self
                .tool_calls
                .entry(call["index"].as_u64().unwrap_or(0))
                .or_default();
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                entry.id = id.to_owned();
            }
            if let Some(name) = call["function"]["name"].as_str() {
                entry.name.push_str(name);
            }
            if let Some(arguments) = call["function"]["arguments"].as_str() {
                entry.arguments.push_str(arguments);
            }
        }
        let finishes = choice["finish_reason"].as_str().is_some() && !self.finished;
        if finishes {
            self.finished = true;
        }
        (text, finishes)
    }

    /// The attempt's call evidence, primary (with tokens, first reported model or empty) last; each further model a
    /// zero-token call so a final chunk never erases an earlier substitution (F560). Empty without usage or a model.
    fn call_usages(&self, call_key: &str) -> Vec<CallUsage> {
        let usage = self.total_usage();
        if usage.is_none() && self.reported_models.is_empty() {
            return Vec::new();
        }
        let usage = usage.unwrap_or_default();
        let mut calls: Vec<CallUsage> = self
            .reported_models
            .iter()
            .enumerate()
            .skip(1)
            .map(|(index, model)| CallUsage {
                call_key: format!("{call_key}#model-{index}"),
                model_key: model.clone(),
                ..CallUsage::default()
            })
            .collect();
        calls.push(CallUsage {
            call_key: call_key.to_owned(),
            model_key: self.reported_models.first().cloned().unwrap_or_default(),
            uncached_input_tokens: usage.prompt.saturating_sub(usage.cached),
            cached_read_tokens: usage.cached,
            output_tokens: usage.completion,
            reasoning_tokens: usage.reasoning,
            ..CallUsage::default()
        });
        calls
    }

    fn tool_call_events(&self, turn_id: &str) -> Result<Vec<ToolCallEvent>, String> {
        self.tool_calls
            .iter()
            .map(|(index, call)| {
                if call.name.is_empty() {
                    return Err(format!("tool call at index {index} has no name"));
                }
                Ok(ToolCallEvent {
                    id: match (call.id.is_empty(), self.round) {
                        (false, _) => call.id.clone(),
                        (true, 0) => format!("call_{turn_id}_{index}"),
                        (true, round) => format!("call_{turn_id}_r{round}_{index}"),
                    },
                    name: call.name.clone(),
                    arguments_json: if call.arguments.is_empty() {
                        "{}".into()
                    } else {
                        call.arguments.clone()
                    },
                })
            })
            .collect()
    }

    fn assistant_message(&self, tool_calls: &[ToolCallEvent]) -> Option<Value> {
        if self.text.is_empty() && tool_calls.is_empty() {
            return None;
        }
        let mut message = json!({ "role": "assistant", "content": self.text });
        if !tool_calls.is_empty() {
            message["tool_calls"] = tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": { "name": call.name, "arguments": call.arguments_json },
                    })
                })
                .collect();
        }
        Some(message)
    }
}

/// Signals `true` on drop so `terminate` waits until the stream task and all observer callbacks finish (even on panic).
struct TurnDoneGuard(tokio::sync::watch::Sender<bool>);

impl Drop for TurnDoneGuard {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// What a turn needs to answer its own MCP tool calls and re-POST; absent when the session has no MCP binding.
struct ToolLoop {
    client: HttpClient,
    route: Route,
    model: String,
    binding: Arc<McpBinding>,
    tools: Arc<Toolset>,
    max_rounds: usize,
    timeout: Duration,
}

impl ToolLoop {
    /// The `tool` message content answering `call`; an unknown name or non-object arguments never reach the gateway.
    async fn run(&self, call: &ToolCallEvent) -> String {
        let Some(name) = self.tools.mcp_name(&call.name) else {
            return error_content(
                "UNKNOWN_TOOL",
                &format!("no tool named {:?} is available", call.name),
            );
        };
        match serde_json::from_str::<Value>(&call.arguments_json) {
            Ok(arguments @ Value::Object(_)) => self.binding.call_tool(name, arguments).await,
            _ => error_content("INVALID_ARGUMENTS", "tool arguments must be a JSON object"),
        }
    }
}

/// How a round of the turn ended when it did not hand back tool calls to run.
type RoundEnd = (TurnOutcome, Option<ProviderSignal>);

struct TurnTask {
    session: Arc<Session>,
    observer: Option<Arc<dyn TurnObserver>>,
    attempt: TurnAttempt,
    identity: SampleSession,
    response: Option<http::Response<Incoming>>,
    idle_timeout: Duration,
    cancel: oneshot::Receiver<()>,
    /// Set once `cancel` resolved, so it is never polled again.
    cancelled: bool,
    tool_loop: Option<ToolLoop>,
    _done: TurnDoneGuard,
}

impl TurnTask {
    async fn run(mut self) {
        let mut stream = TurnStream::default();
        let mut response = self.response.take().expect("turn task runs once");
        let tool_loop = self.tool_loop.take();
        let mut rounds = 0;
        loop {
            let (outcome, signal, tool_events) = self
                .read_round(response, &mut stream, tool_loop.as_ref())
                .await;
            let Some(tool_loop) = tool_loop
                .as_ref()
                .filter(|_| outcome == TurnOutcome::Completed && !tool_events.is_empty())
            else {
                return self.settle(stream, tool_events, outcome, signal).await;
            };
            if rounds >= tool_loop.max_rounds {
                let outcome = TurnOutcome::Failed(format!(
                    "the model kept calling tools past the {} tool round cap",
                    tool_loop.max_rounds
                ));
                return self.settle(stream, tool_events, outcome, None).await;
            }
            rounds += 1;
            let messages = self.run_tools(tool_loop, &stream, &tool_events).await;
            stream.next_round();
            if self.cancel_requested() {
                return self
                    .settle(stream, Vec::new(), TurnOutcome::Cancelled, None)
                    .await;
            }
            response = match self.post_round(tool_loop, &messages).await {
                Ok(response) => response,
                Err((outcome, signal)) => {
                    return self.settle(stream, Vec::new(), outcome, signal).await;
                }
            };
        }
    }

    fn cancel_requested(&mut self) -> bool {
        if !self.cancelled {
            self.cancelled = !matches!(
                self.cancel.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            );
        }
        self.cancelled || *self.session.terminated.borrow()
    }

    /// Runs the round's calls in order and records them with every result, so a cancel midway leaves a valid transcript.
    async fn run_tools(
        &mut self,
        tool_loop: &ToolLoop,
        stream: &TurnStream,
        tool_events: &[ToolCallEvent],
    ) -> Vec<Value> {
        let mut results = Vec::with_capacity(tool_events.len());
        for event in tool_events {
            let content = if self.cancel_requested() {
                error_content("CANCELLED", "the turn was cancelled before this tool ran")
            } else {
                tokio::select! {
                    biased;
                    _ = &mut self.cancel => {
                        self.cancelled = true;
                        error_content("CANCELLED", "the turn was cancelled while this tool ran; it may or may not have taken effect")
                    }
                    content = tool_loop.run(event) => content,
                }
            };
            results.push(json!({ "role": "tool", "tool_call_id": event.id, "content": content }));
        }
        let mut state = self.session.state.lock().await;
        state
            .transcript
            .extend(stream.assistant_message(tool_events));
        state.transcript.extend(results);
        state.transcript.clone()
    }

    /// The follow-up POST of a tool round; the intent is already accepted, so a failure settles the turn instead of marking it uncertain.
    async fn post_round(
        &mut self,
        tool_loop: &ToolLoop,
        messages: &[Value],
    ) -> Result<http::Response<Incoming>, RoundEnd> {
        let body = completion_body(&tool_loop.model, messages, Some(&tool_loop.tools))
            .map_err(|err| (TurnOutcome::Failed(err.to_string()), None))?;
        let posted = tokio::select! {
            biased;
            _ = &mut self.cancel => {
                self.cancelled = true;
                return Err((TurnOutcome::Cancelled, None));
            }
            posted = post_completion(&tool_loop.client, &tool_loop.route, body, tool_loop.timeout) => posted,
        };
        let response = match posted {
            Ok(response) => response,
            Err(PostFailure::NotSent(err) | PostFailure::MaybeSent(err)) => {
                return Err((
                    TurnOutcome::Failed(format!("tool round request failed: {err}")),
                    Some(network_signal("tool-round-post-failed")),
                ));
            }
        };
        if response.status() != StatusCode::OK {
            let signal = rejection_signal(&response);
            let error = classify_status(response.status());
            return Err((
                TurnOutcome::Failed(format!("tool round rejected: {error}")),
                signal,
            ));
        }
        Ok(response)
    }

    /// Reads one response, SSE or a non-streaming JSON completion, reporting text and tool calls as they become final.
    async fn read_round(
        &mut self,
        mut response: http::Response<Incoming>,
        stream: &mut TurnStream,
        tool_loop: Option<&ToolLoop>,
    ) -> (TurnOutcome, Option<ProviderSignal>, Vec<ToolCallEvent>) {
        let mut tool_events = Vec::new();
        let json_body = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("application/json")
            });
        let ended = if json_body {
            self.read_json(response.into_body(), stream, tool_loop, &mut tool_events)
                .await
        } else {
            self.read_sse(response.body_mut(), stream, tool_loop, &mut tool_events)
                .await
        };
        let (outcome, signal) = match ended {
            Err(end) => end,
            Ok(()) if !stream.finished => (
                TurnOutcome::Failed("stream ended before a finish reason".into()),
                Some(network_signal("stream-truncated")),
            ),
            Ok(()) => (TurnOutcome::Completed, None),
        };
        (outcome, signal, tool_events)
    }

    async fn read_sse(
        &mut self,
        body: &mut Incoming,
        stream: &mut TurnStream,
        tool_loop: Option<&ToolLoop>,
        tool_events: &mut Vec<ToolCallEvent>,
    ) -> Result<(), RoundEnd> {
        let mut sse = SseDecoder::default();
        loop {
            let frame = tokio::select! {
                biased;
                _ = &mut self.cancel => {
                    self.cancelled = true;
                    return Err((TurnOutcome::Cancelled, None));
                }
                frame = tokio::time::timeout(self.idle_timeout, body.frame()) => frame,
            };
            let data = match frame {
                Err(_) => {
                    return Err((
                        TurnOutcome::Failed(format!("stream stalled for {:?}", self.idle_timeout)),
                        Some(network_signal("stream-stalled")),
                    ));
                }
                Ok(None) => return Ok(()),
                Ok(Some(Err(err))) => {
                    return Err((
                        TurnOutcome::Failed(format!("stream read failed: {err}")),
                        Some(network_signal("stream-read-failed")),
                    ));
                }
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => data,
                    Err(_) => continue,
                },
            };
            for payload in sse.push(&data) {
                self.fold(stream, &payload, tool_loop, tool_events).await?;
                if stream.done {
                    return Ok(());
                }
            }
        }
    }

    async fn read_json(
        &mut self,
        body: Incoming,
        stream: &mut TurnStream,
        tool_loop: Option<&ToolLoop>,
        tool_events: &mut Vec<ToolCallEvent>,
    ) -> Result<(), RoundEnd> {
        let collected = tokio::select! {
            biased;
            _ = &mut self.cancel => {
                self.cancelled = true;
                return Err((TurnOutcome::Cancelled, None));
            }
            collected = tokio::time::timeout(
                self.idle_timeout,
                Limited::new(body, COMPLETION_JSON_MAX_BYTES).collect(),
            ) => collected,
        };
        let bytes = match collected {
            Err(_) => {
                return Err((
                    TurnOutcome::Failed(format!("response stalled for {:?}", self.idle_timeout)),
                    Some(network_signal("stream-stalled")),
                ));
            }
            Ok(Err(err)) => {
                return Err((
                    TurnOutcome::Failed(format!("response read failed: {err}")),
                    Some(network_signal("stream-read-failed")),
                ));
            }
            Ok(Ok(collected)) => collected.to_bytes(),
        };
        let chunk = match serde_json::from_slice::<Value>(&bytes) {
            Ok(completion) => completion_as_chunk(completion).to_string(),
            Err(_) => {
                return Err((
                    TurnOutcome::Failed("malformed completion body".into()),
                    None,
                ));
            }
        };
        self.fold(stream, &chunk, tool_loop, tool_events).await?;
        stream.done = true;
        Ok(())
    }

    /// Folds one payload in and reports it; tool calls are reported under their MCP name when the gateway serves them.
    async fn fold(
        &self,
        stream: &mut TurnStream,
        payload: &str,
        tool_loop: Option<&ToolLoop>,
        tool_events: &mut Vec<ToolCallEvent>,
    ) -> Result<(), RoundEnd> {
        let agent_id = &self.session.agent_id;
        let (text, finishes) = stream.apply(payload);
        if let Some(error) = stream.error.take() {
            return Err((TurnOutcome::Failed(error), stream.error_signal.take()));
        }
        if let (Some(text), Some(observer)) = (text, &self.observer) {
            observer.on_text(agent_id, &self.attempt, &text).await;
        }
        if finishes {
            let events = stream
                .tool_call_events(&self.attempt.turn_id)
                .map_err(|error| (TurnOutcome::Failed(error), None))?;
            if let Some(observer) = &self.observer {
                for event in &events {
                    let mut seen = event.clone();
                    if let Some(name) =
                        tool_loop.and_then(|tools| tools.tools.mcp_name(&event.name))
                    {
                        seen.name = name.to_owned();
                    }
                    observer.on_tool_call(agent_id, &self.attempt, seen).await;
                }
            }
            *tool_events = events;
        }
        Ok(())
    }

    async fn settle(
        &self,
        stream: TurnStream,
        tool_events: Vec<ToolCallEvent>,
        outcome: TurnOutcome,
        signal: Option<ProviderSignal>,
    ) {
        let usage = stream.total_usage();
        let context = stream.latest_usage.unwrap_or_default();
        let (cumulative, elapsed) = {
            let mut state = self.session.state.lock().await;
            if let Some(message) = stream.assistant_message(&tool_events) {
                state.transcript.push(message);
            }
            if let Some(usage) = usage {
                state.cumulative_input_tokens += usage.prompt;
            }
            (
                state.cumulative_input_tokens,
                self.session.started.elapsed(),
            )
        };
        {
            let mut active = self.session.active.lock();
            if active
                .as_ref()
                .is_some_and(|turn| turn.attempt == self.attempt)
            {
                *active = None;
            }
        }
        let Some(observer) = &self.observer else {
            return;
        };
        let agent_id = &self.session.agent_id;
        for call in stream.call_usages(&self.attempt.intent_key) {
            observer
                .on_attempt_usage(
                    agent_id,
                    &self.attempt,
                    UsageSample {
                        context_tokens: context.prompt + context.completion,
                        cumulative_input_tokens: cumulative,
                        elapsed,
                        session: Some(self.identity.clone()),
                        call: Some(call),
                    },
                )
                .await;
        }
        if let Some(signal) = signal {
            observer
                .on_provider_error(agent_id, &self.attempt, signal)
                .await;
        }
        observer
            .on_turn_settled(agent_id, &self.attempt, outcome)
            .await;
    }
}

impl RuntimeAdapter for LocalOpenAiV1 {
    fn adapter_key(&self) -> &'static str {
        "local-v1"
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::InProcess
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.open_session(uuid::Uuid::now_v7().to_string(), key, spec, binding, false)
                .await
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.open_session(external_session_id.to_owned(), key, spec, binding, true)
                .await
        })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a SessionKey,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async { Err(ReattachRefused::NotReconnectable) })
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let removed = {
                let mut sessions = self.sessions.lock();
                let owned = !launch.session_bind_token.is_empty()
                    && sessions
                        .get(&launch.external_session_id)
                        .is_some_and(|session| {
                            *session.session_bind_token.lock() == launch.session_bind_token
                        });
                match owned {
                    true => sessions.remove(&launch.external_session_id),
                    false => None,
                }
            };
            let Some(session) = removed else {
                return Ok(
                    if self.was_unbound(&launch.external_session_id, &launch.session_bind_token) {
                        TerminateOutcome::Unbound
                    } else {
                        TerminateOutcome::NotRunning
                    },
                );
            };
            // Persist `true` even with zero active subscribers so a delivery already holding `Arc<Session>` sees it.
            session.terminated.send_replace(true);
            session.cancel_active(None);
            let pending_tasks = {
                let _fence = session.state.lock().await;
                session.cancel_active(None);
                std::mem::take(&mut *session.active_tasks.lock())
            };
            for mut done_rx in pending_tasks {
                let _ = done_rx.wait_for(|&finished| finished).await;
            }
            let binding = session.mcp.lock().take();
            if let Some(binding) = binding {
                binding.close().await;
            }
            self.record_unbound(
                launch.external_session_id.clone(),
                launch.session_bind_token.clone(),
            );
            Ok(TerminateOutcome::Unbound)
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let attempt = &turn.attempt;
            let session = self.session(&launch.external_session_id)?;
            if !launch.session_bind_token.is_empty()
                && *session.session_bind_token.lock() != launch.session_bind_token
            {
                return Err(PoolError::TurnRejected(format!(
                    "local-v1 session {} bind token mismatch",
                    launch.external_session_id
                )));
            }
            let route = self.route(&session.account_key)?;
            let mut state = session.state.lock().await;
            if *session.terminated.borrow() {
                return Err(PoolError::TurnRejected(format!(
                    "local-v1 session {} has been terminated",
                    launch.external_session_id
                )));
            }
            if let Some((_, accepted)) = state
                .accepted
                .iter()
                .find(|(intent_key, _)| *intent_key == attempt.intent_key)
            {
                return Ok(accepted.clone());
            }
            if session.is_uncertain(&attempt.intent_key) {
                return Err(PoolError::Launch(format!(
                    "intent {} may already have been executed by the server; not resending",
                    attempt.intent_key
                )));
            }
            if let Some(active) = session.active.lock().as_ref() {
                return Err(PoolError::Launch(format!(
                    "session busy: turn {} is still streaming",
                    active.attempt.turn_id
                )));
            }
            let mut pending = state.transcript.clone();
            answer_dangling_tool_calls(&mut pending);
            if let Some(replay) = &turn.replay {
                pending.extend(replay_messages(replay));
            }
            pending.push(json!({ "role": "user", "content": turn.text }));
            let model = session
                .model
                .clone()
                .unwrap_or_else(|| self.config.model.clone());
            let binding = session
                .mcp
                .lock()
                .clone()
                .filter(|_| self.config.max_tool_rounds > 0);
            let mut term_rx = session.terminated.subscribe();
            let tools = match &binding {
                // Listed before the POST, so a gateway failure or terminate leaves the intent provably unsent.
                Some(binding) => Some(tokio::select! {
                    biased;
                    _ = term_rx.wait_for(|&closed| closed) => {
                        return Err(PoolError::TurnRejected(format!(
                            "local-v1 session {} terminated while listing MCP tools",
                            launch.external_session_id
                        )));
                    }
                    listed = binding.toolset() => listed.map_err(|err| {
                        PoolError::Launch(format!("local-v1 MCP tools unavailable: {err}"))
                    })?,
                }),
                None => None,
            };
            let body = completion_body(&model, &pending, tools.as_deref())?;

            let mut in_flight = InFlightPost::new(&session, &attempt.intent_key);
            let response = tokio::select! {
                biased;
                _ = term_rx.wait_for(|&closed| closed) => {
                    return Err(PoolError::TurnRejected(format!(
                        "local-v1 session {} terminated while awaiting response",
                        launch.external_session_id
                    )));
                }
                posted = post_completion(&self.client, &route, body, self.config.request_timeout) => match posted {
                    Ok(response) => response,
                    Err(PostFailure::NotSent(err)) => {
                        in_flight.disarm();
                        return Err(err);
                    }
                    Err(PostFailure::MaybeSent(err)) => return Err(err),
                }
            };
            in_flight.disarm();
            drop(in_flight);
            if *session.terminated.borrow() {
                return Err(PoolError::TurnRejected(format!(
                    "local-v1 session {} terminated before stream start",
                    launch.external_session_id
                )));
            }
            if response.status() != StatusCode::OK {
                // A non-200 answer to the POST is the server refusing it before any stream: proven never run.
                let error = classify_status(response.status());
                return Err(match rejection_signal(&response) {
                    Some(signal) => PoolError::Refused {
                        error: Box::new(error),
                        signal: Box::new(signal),
                    },
                    None => error,
                });
            }

            let accepted = TurnAccepted {
                runtime_ack_id: format!("local-v1:{}", uuid::Uuid::now_v7()),
            };
            state.transcript = pending;
            state
                .accepted
                .push_back((attempt.intent_key.clone(), accepted.clone()));
            if state.accepted.len() > ACCEPTED_INTENTS_KEPT {
                state.accepted.pop_front();
                state.evicted_intents = true;
            }
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            *session.active.lock() = Some(ActiveTurn {
                attempt: attempt.clone(),
                cancel: Some(cancel_tx),
            });
            {
                let mut tasks = session.active_tasks.lock();
                tasks.retain(|rx| !*rx.borrow());
                tasks.push(done_rx);
            }
            drop(state);
            let identity = session.identity.lock().clone();
            let tool_loop = binding.zip(tools).map(|(binding, tools)| ToolLoop {
                client: self.client.clone(),
                route,
                model,
                binding,
                tools,
                max_rounds: self.config.max_tool_rounds,
                timeout: self.config.request_timeout,
            });
            tokio::spawn(
                TurnTask {
                    session,
                    observer: self.observer.clone(),
                    attempt: attempt.clone(),
                    identity,
                    response: Some(response),
                    idle_timeout: self.config.request_timeout,
                    cancel: cancel_rx,
                    cancelled: false,
                    tool_loop,
                    _done: TurnDoneGuard(done_tx),
                }
                .run(),
            );
            Ok(accepted)
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            let Ok(session) = self.session(&launch.external_session_id) else {
                return TurnReconcile::Unknown(format!(
                    "session {} is not resident (daemon restarted or terminated)",
                    launch.external_session_id
                ));
            };
            let state = session.state.lock().await;
            match state.accepted.iter().find(|(key, _)| key == intent_key) {
                Some((_, accepted)) => TurnReconcile::Accepted(accepted.clone()),
                None if session.is_uncertain(intent_key) => TurnReconcile::Unknown(
                    "the request may have reached the server before its response was lost".into(),
                ),
                None if state.evicted_intents || session.uncertain.lock().overflowed => {
                    TurnReconcile::Unknown(
                        "accepted-intent history was trimmed; cannot prove the intent never ran"
                            .into(),
                    )
                }
                None => TurnReconcile::NotExecuted,
            }
        })
    }

    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            if let Ok(session) = self.session(&launch.external_session_id) {
                // Waits for an in-flight deliver_turn so a cancel cannot slip in before its acceptance.
                let _accepting = session.state.lock().await;
                session.cancel_active(Some(attempt));
            }
            Ok(())
        })
    }

    fn probe<'a>(&'a self, target: &'a ProbeTarget) -> Io<'a, ProbeOutcome> {
        let account_key = target.account_key.as_str();
        Box::pin(async move {
            let deadline =
                tokio::time::Instant::now() + self.config.request_timeout.min(PROBE_TIMEOUT);
            if let Some(endpoint) = &target.endpoint {
                // The snapshot's endpoint is the one proven, through this adapter's TLS roots and URL policy.
                if self.tls_error.is_some() {
                    return ProbeOutcome::Unsupported;
                }
                return match route_uri(&endpoint.url, "models") {
                    Ok(models) => self.probe_once(&models, deadline).await,
                    Err(_) => ProbeOutcome::Unsupported,
                };
            }
            let target = || {
                self.route(account_key)
                    .ok()
                    .map(|route| (route.models, route.epoch))
            };
            for _ in 0..PROBE_ROUNDS {
                let Some(before) = target() else {
                    return ProbeOutcome::Unsupported;
                };
                let outcome = self.probe_once(&before.0, deadline).await;
                // A route that moved (even A→B→A) while the probe ran makes its answer stale.
                if target().is_some_and(|now| now == before) {
                    return outcome;
                }
            }
            ProbeOutcome::Unreachable
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_decoder_handles_split_chunks_crlf_and_multiline_data() {
        let mut sse = SseDecoder::default();
        assert!(sse.push(b"data: {\"a\"").is_empty());
        assert_eq!(sse.push(b":1}\r\n\r\n: ping\n"), vec!["{\"a\":1}"]);
        assert_eq!(
            sse.push(b"event: x\ndata: one\ndata:two\n\ndata: [DONE]\n\n"),
            vec!["one\ntwo", "[DONE]"]
        );
    }

    #[test]
    fn turn_stream_assembles_interleaved_tool_calls_by_index() {
        let mut stream = TurnStream::default();
        for payload in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"read","arguments":"{\"p"}},{"index":1,"id":"c1","function":{"name":"write","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{\"q\":2}"}},{"index":0,"function":{"arguments":"\":1}"}}]}}]}"#,
        ] {
            assert_eq!(stream.apply(payload), (None, false));
        }
        assert_eq!(
            stream.apply(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
            (None, true)
        );
        let events = stream.tool_call_events("t").unwrap();
        assert_eq!(
            events
                .iter()
                .map(|e| (e.id.as_str(), e.name.as_str(), e.arguments_json.as_str()))
                .collect::<Vec<_>>(),
            vec![("c0", "read", "{\"p\":1}"), ("c1", "write", "{\"q\":2}")]
        );
    }

    #[test]
    fn call_usage_reports_the_executed_model_never_the_requested_one() {
        let mut reported = TurnStream::default();
        reported.apply(
            r#"{"model":"other-model","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        );
        reported.apply(r#"{"model":"other-model","choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#);
        let call = reported
            .call_usages("intent-1")
            .pop()
            .expect("usage reported");
        assert_eq!(
            (call.call_key.as_str(), call.model_key.as_str()),
            ("intent-1", "other-model")
        );
        assert_eq!((call.uncached_input_tokens, call.output_tokens), (7, 3));

        let mut model_only = TurnStream::default();
        model_only
            .apply(r#"{"model":"other-model","choices":[{"delta":{},"finish_reason":"stop"}]}"#);
        assert_eq!(
            model_only
                .call_usages("intent-1")
                .pop()
                .map(|call| call.model_key),
            Some("other-model".to_owned()),
            "a reported model is evidence even without usage"
        );

        let mut unreported = TurnStream::default();
        unreported.apply(r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#);
        assert_eq!(
            unreported
                .call_usages("intent-1")
                .pop()
                .map(|call| call.model_key),
            Some(String::new()),
            "an omitted model is reported empty, never as the requested model"
        );
        assert!(TurnStream::default().call_usages("intent-1").is_empty());
    }

    #[derive(Default)]
    struct UsageLog(Mutex<Vec<UsageSample>>);

    impl TurnObserver for UsageLog {
        fn on_usage<'a>(&'a self, _agent_id: &'a str, sample: UsageSample) -> crate::Io<'a, ()> {
            self.0.lock().push(sample);
            Box::pin(async {})
        }

        fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> crate::Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(
            &'a self,
            _: &'a str,
            _: crate::mcp::advisories::CommandSample,
        ) -> crate::Io<'a, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn f560_a_final_chunk_never_erases_an_earlier_substituted_model() {
        let mut stream = TurnStream::default();
        stream.apply(r#"{"model":"substituted-model","choices":[{"delta":{"content":"a"}}]}"#);
        stream.apply(r#"{"model":"authorized-model","choices":[{"delta":{"content":"b"},"finish_reason":"stop"}]}"#);
        stream.apply(r#"{"model":"authorized-model","choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#);
        let key = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let log = Arc::new(UsageLog::default());
        let (_cancel, cancel) = oneshot::channel();
        let (done_tx, _done_rx) = tokio::sync::watch::channel(false);
        let task = TurnTask {
            session: Session::new(&key, SampleSession::default(), String::new(), None, None),
            observer: Some(log.clone()),
            attempt: TurnAttempt {
                intent_key: "intent-1".into(),
                turn_id: "t1".into(),
                turn_generation: 1,
            },
            identity: SampleSession::default(),
            response: None,
            idle_timeout: Duration::from_secs(1),
            cancel,
            cancelled: false,
            tool_loop: None,
            _done: TurnDoneGuard(done_tx),
        };
        task.settle(stream, Vec::new(), TurnOutcome::Completed, None)
            .await;
        let calls: Vec<_> = log
            .0
            .lock()
            .iter()
            .filter_map(|sample| sample.call.clone())
            .map(|call| (call.call_key, call.model_key, call.output_tokens))
            .collect();
        assert_eq!(
            calls,
            vec![
                (
                    "intent-1#model-1".to_owned(),
                    "authorized-model".to_owned(),
                    0
                ),
                ("intent-1".to_owned(), "substituted-model".to_owned(), 3),
            ],
            "both reported models reach on_attempt_usage"
        );
    }

    #[test]
    fn mcp_tool_names_map_bijectively_onto_openai_function_names() {
        let long = format!("ext__{}", "x".repeat(80));
        let listed: Vec<Value> = [
            "akort.stage_update",
            "akort__stage_update",
            "akort.browser",
            "ext__srv__tool:v1",
            long.as_str(),
            "akort.browser",
        ]
        .iter()
        .map(|name| json!({ "name": name, "inputSchema": { "type": "object" } }))
        .chain([json!({ "description": "nameless" })])
        .collect();
        let tools = mcp_client::Toolset::new(&listed);
        let names: Vec<&str> = tools
            .openai
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names.len(),
            5,
            "duplicates and nameless tools are dropped: {names:?}"
        );
        for name in &names {
            assert!(
                (1..=64).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "{name}"
            );
        }
        let mapped: std::collections::BTreeSet<&str> = names
            .iter()
            .map(|name| tools.mcp_name(name).unwrap())
            .collect();
        assert_eq!(
            mapped.len(),
            5,
            "every function name maps back to a distinct tool"
        );
        assert_eq!(
            tools.mcp_name("akort__stage_update"),
            Some("akort.stage_update")
        );
        assert_eq!(tools.mcp_name("akort__browser"), Some("akort.browser"));
        assert_eq!(
            tools.mcp_name("ext__srv__tool_v1"),
            Some("ext__srv__tool:v1")
        );
        let suffixed = names
            .iter()
            .find(|name| tools.mcp_name(name) == Some("akort__stage_update"))
            .unwrap();
        assert!(suffixed.starts_with("akort__stage_update-"), "{suffixed}");
        let truncated = names
            .iter()
            .find(|name| tools.mcp_name(name) == Some(long.as_str()))
            .unwrap();
        assert_eq!(truncated.len(), 64);
        assert_eq!(
            mcp_client::Toolset::new(&listed).openai,
            tools.openai,
            "deterministic"
        );
    }

    #[test]
    fn a_non_streaming_completion_folds_like_its_stream() {
        let mut stream = TurnStream::default();
        let chunk = completion_as_chunk(json!({
            "model": "m",
            "choices": [{ "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": "thinking",
                "tool_calls": [
                    { "id": "a", "type": "function", "function": { "name": "f", "arguments": "{}" } },
                    { "id": "b", "type": "function", "function": { "name": "g", "arguments": "{\"x\":1}" } }
                ]
            }}],
            "usage": { "prompt_tokens": 3, "completion_tokens": 1 }
        }));
        assert_eq!(
            stream.apply(&chunk.to_string()),
            (Some("thinking".into()), true)
        );
        let events = stream.tool_call_events("t").unwrap();
        assert_eq!(
            events
                .iter()
                .map(|e| (e.id.as_str(), e.name.as_str()))
                .collect::<Vec<_>>(),
            vec![("a", "f"), ("b", "g")]
        );
        stream.next_round();
        stream.apply(
            &completion_as_chunk(json!({
                "choices": [{ "message": { "content": "done" } }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 2 }
            }))
            .to_string(),
        );
        assert!(stream.finished, "a missing finish_reason reads as stop");
        let total = stream.total_usage().unwrap();
        assert_eq!(
            (total.prompt, total.completion),
            (8, 3),
            "usage sums across rounds"
        );
        let latest = stream.latest_usage.unwrap();
        assert_eq!(
            (latest.prompt, latest.completion),
            (5, 2),
            "context is the last round's usage, not the sum"
        );
    }

    #[test]
    fn nameless_tool_call_and_stream_errors_fail() {
        let mut stream = TurnStream::default();
        stream.apply(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}"#,
        );
        assert!(stream.tool_call_events("t").is_err());
        stream.apply(r#"{"error":{"message":"overloaded"}}"#);
        assert_eq!(stream.error.as_deref(), Some("provider stream error"));
    }

    #[test]
    fn status_classification_separates_transient_from_permanent() {
        let class = classify_status;
        assert!(matches!(
            class(StatusCode::TOO_MANY_REQUESTS),
            PoolError::Launch(_)
        ));
        assert!(matches!(
            class(StatusCode::REQUEST_TIMEOUT),
            PoolError::Launch(_)
        ));
        assert!(matches!(
            class(StatusCode::BAD_GATEWAY),
            PoolError::Launch(_)
        ));
        assert!(matches!(
            class(StatusCode::UNAUTHORIZED),
            PoolError::TurnRejected(_)
        ));
        assert!(matches!(
            class(StatusCode::NOT_FOUND),
            PoolError::TurnRejected(_)
        ));
    }

    #[test]
    fn retry_after_keeps_absent_apart_from_unusable() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let header = |value: &str| {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::RETRY_AFTER,
                http::HeaderValue::from_str(value).unwrap(),
            );
            retry_after_ms(&headers, now)
        };
        assert_eq!(retry_after_ms(&http::HeaderMap::new(), now), None);
        assert_eq!(header("30"), Some(30_000));
        assert_eq!(
            header("Fri, 15 Jan 2027 08:00:20 GMT"),
            Some(20_000),
            "an HTTP-date is a wait too"
        );
        for unusable in ["18446744073709551616", "soon", "-5", ""] {
            assert_eq!(
                header(unusable),
                Some(UNUSABLE_RETRY_AFTER_MS),
                "{unusable:?}"
            );
        }
    }

    #[test]
    fn api_key_never_prints() {
        let config = LocalV1Config {
            api_key: Some(ApiKeySource::Secret(ApiKey::new("sk-hunter2"))),
            ..LocalV1Config::default()
        };
        assert!(!format!("{config:?}").contains("hunter2"));
    }

    #[test]
    fn dangling_tool_calls_get_placeholder_results() {
        let mut transcript = vec![
            json!({"role":"user","content":"hi"}),
            json!({"role":"assistant","content":"","tool_calls":[{"id":"c0"},{"id":"c1"}]}),
        ];
        answer_dangling_tool_calls(&mut transcript);
        assert_eq!(transcript.len(), 4);
        assert_eq!(transcript[3]["tool_call_id"], "c1");
        answer_dangling_tool_calls(&mut transcript);
        assert_eq!(transcript.len(), 4);
    }

    #[tokio::test]
    async fn terminate_persists_close_flag_with_zero_subscribers_before_delivery_acquires_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let post_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits = Arc::clone(&post_hits);
        let server = tokio::spawn(async move {
            while let Ok((_stream, _)) = listener.accept().await {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let adapter = Arc::new(LocalOpenAiV1::new(LocalV1Config {
            base_url: format!("http://{addr}/v1"),
            model: "test-model".into(),
            ..LocalV1Config::default()
        }));
        let key = SessionKey {
            agent_id: "agent-pre-sub".into(),
            harness_key: "local-v1".into(),
            provider_key: "openai".into(),
            account_key: "acct".into(),
        };
        let spec = LaunchSpec {
            cwd: std::env::temp_dir(),
            model: Some("test-model".into()),
            ..LaunchSpec::default()
        };
        let binding = SessionBinding {
            resume_attempt_id: "launch:pre-sub".into(),
            session_gen: 1,
            session_bind_token: "tok-pre-sub".into(),
            control_channel_uri: None,
        };
        let launch = adapter.spawn(&key, &spec, &binding).await.unwrap();
        let session = adapter.session(&launch.external_session_id).unwrap();

        // Hold `session.state` so both `deliver_turn` (after fetching `Arc<Session>`) and `terminate` queue on it,
        // exercising the exact pre-subscription interval where `session.terminated` has zero watch receivers.
        let state_guard = session.state.lock().await;
        assert_eq!(session.terminated.receiver_count(), 0);

        let deliver_adapter = Arc::clone(&adapter);
        let deliver_launch = launch.clone();
        let deliver_task = tokio::spawn(async move {
            let turn = TurnRequest {
                attempt: TurnAttempt {
                    intent_key: "send:pre-sub:1".into(),
                    turn_id: "turn-pre-sub".into(),
                    turn_generation: 1,
                },
                thread_id: "th-pre-sub".into(),
                text: "hello before terminate".into(),
                replay: None,
            };
            deliver_adapter.deliver_turn(&deliver_launch, &turn).await
        });

        // Wait until `deliver_turn` has cloned `Arc<Session>` (strong_count >= 3: map + test + deliver_turn).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&session) < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "deliver_turn never cloned Arc<Session>"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(session.terminated.receiver_count(), 0);

        let term_adapter = Arc::clone(&adapter);
        let term_launch = launch.clone();
        let term_task = tokio::spawn(async move { term_adapter.terminate(&term_launch).await });

        // Wait until `terminate` has removed the session and persisted `terminated = true` with 0 subscribers.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !*session.terminated.borrow() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "terminate never persisted close flag with zero subscribers"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(session.terminated.receiver_count(), 0);

        // Release the state lock: `deliver_turn` must observe `terminated == true` and reject without POSTing.
        drop(state_guard);
        assert_eq!(term_task.await.unwrap().unwrap(), TerminateOutcome::Unbound);
        let deliver_result = deliver_task.await.unwrap();
        assert!(
            matches!(deliver_result, Err(PoolError::TurnRejected(_))),
            "expected TurnRejected after pre-subscription terminate, got {deliver_result:?}"
        );
        assert_eq!(
            post_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "deliver_turn must never issue an HTTP POST after pre-subscription terminate"
        );
        server.abort();
    }
}
