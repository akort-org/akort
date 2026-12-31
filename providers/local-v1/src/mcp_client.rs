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
use akort_providers::agent_endpoint::{MCP_PROTOCOL_VERSION, MCP_SESSION_HEADER};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_LIST_PAGES: usize = 32;
/// OpenAI function names must match `^[a-zA-Z0-9_-]{1,64}$`.
const NAME_MAX: usize = 64;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// The `tool` message content paired with whether the call succeeded, carried from where error replies are built.
pub(super) struct ToolReply {
    pub(super) succeeded: bool,
    pub(super) content: String,
}

impl ToolReply {
    pub(super) fn err(content: String) -> Self {
        Self {
            succeeded: false,
            content,
        }
    }
}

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
fn result_content(result: &Value) -> ToolReply {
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
        ToolReply::err(format!("Tool call failed: {text}"))
    } else {
        ToolReply {
            succeeded: true,
            content: text,
        }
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
    pub(super) fn new(endpoint: String, bearer: Zeroizing<String>, timeout: Duration) -> Arc<Self> {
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
            let result = result_of(self.rpc("tools/list", params).await?.message, "tools/list")?;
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
    pub(super) async fn call_tool(&self, name: &str, arguments: Value) -> ToolReply {
        let reply = self
            .rpc(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        match reply.map(|reply| reply.message) {
            Ok(Some(message)) => match message.get("error") {
                Some(error) => ToolReply::err(json!({ "error": error }).to_string()),
                None => result_content(&message["result"]),
            },
            Ok(None) => ToolReply::err(error_content(
                "TRANSPORT",
                "the MCP gateway sent no response",
            )),
            Err(error) => ToolReply::err(error_content(
                "TRANSPORT",
                &format!("the tool call may or may not have run: {error}"),
            )),
        }
    }

    /// Best-effort, bounded `DELETE /mcp` of an opened session.
    pub(super) async fn close(&self) {
        if self.session_id.lock().is_none() {
            return;
        }
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.send(Method::DELETE, None, None)).await;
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
async fn read_message(mut body: Incoming, event_stream: bool, id: u64) -> Result<Value, String> {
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
    let message: Value =
        serde_json::from_slice(&buffer).map_err(|err| format!("malformed MCP response: {err}"))?;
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
