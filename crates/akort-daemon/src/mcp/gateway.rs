use std::collections::{BTreeSet, HashMap};
use std::convert::Infallible;
use std::future::Future;
#[cfg(unix)]
use std::path::Path;
#[cfg(any(unix, test))]
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ORIGIN, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use parking_lot::RwLock;
use rand::TryRngCore;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::authz::ActorKind;
#[cfg(unix)]
use crate::containment::ensure_agent_socket_dir;
use crate::daemon::{Actor, AkortDaemon};
use crate::error::DaemonError;
use crate::mcp::McpError;
use crate::mcp::advisories::AdvisoryTracker;
use crate::mcp::auth::McpTokenAuthority;
use crate::mcp::catalog::{DELEGATE_CUSTOM_TOOL_NAME, McpTool, NextStep};
use crate::mcp::pool::{EXTERNAL_TOOL_PREFIX, ExternalMcpPool, parse_external_tool_name};
use crate::mcp::preamble::{DocHintSource, NoDocHints};
use crate::mcp::tools::next_step::{next_step_for, with_invariant_docs, with_nudge};
use crate::mcp::tools::{
    MCP_TOOL_PREFIX, ToolCallResult, dispatch_builtin_tool, list_configured_tools_for_actor,
    stamp_request_id,
};

pub const MCP_SOCKET_FILE: &str = "mcp.sock";
pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
pub const MCP_SESSION_HEADER: &str = "mcp-session-id";
pub const MCP_PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";
pub const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_SSE_KEEPALIVE_SECS: u64 = 15;

const SESSION_BROADCAST_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
pub struct McpGatewayConfig {
    pub allow_loopback_origins: bool,
    pub extra_allowed_origins: BTreeSet<String>,
    pub max_body_bytes: usize,
    pub sse_keepalive_interval: Duration,
}

impl Default for McpGatewayConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl McpGatewayConfig {
    pub fn new() -> Self {
        Self {
            allow_loopback_origins: true,
            extra_allowed_origins: BTreeSet::new(),
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            sse_keepalive_interval: Duration::from_secs(DEFAULT_SSE_KEEPALIVE_SECS),
        }
    }

    pub fn with_extra_allowed_origin(mut self, origin: impl Into<String>) -> Self {
        self.extra_allowed_origins.insert(origin.into());
        self
    }

    pub fn with_max_body_bytes(mut self, max_bytes: usize) -> Self {
        self.max_body_bytes = max_bytes.max(1024);
        self
    }

    pub fn with_sse_keepalive(mut self, interval: Duration) -> Self {
        self.sse_keepalive_interval = interval;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionOwner {
    pub principal: String,
    pub agent_id: String,
    pub token_id: String,
    pub mission_id: String,
    pub role_key: String,
}

impl SessionOwner {
    fn from_actor(actor: &Actor) -> Result<Self, McpError> {
        let ActorKind::Agent {
            token_id,
            agent_id,
            role_key,
            mission_id,
            ..
        } = &actor.kind
        else {
            return Err(McpError::Unauthenticated(
                "MCP gateway requires an authenticated agent bearer token".into(),
            ));
        };
        Ok(Self {
            principal: actor.principal.clone(),
            agent_id: agent_id.clone(),
            token_id: token_id.clone(),
            mission_id: mission_id.clone(),
            role_key: role_key.clone(),
        })
    }

    fn matches(&self, other: &Self) -> bool {
        self.principal == other.principal
            && self.agent_id == other.agent_id
            && self.token_id == other.token_id
            && self.mission_id == other.mission_id
            && self.role_key == other.role_key
    }
}

struct McpSession {
    owner: SessionOwner,
    events_tx: broadcast::Sender<(u64, String)>,
    next_event_id: AtomicU64,
    closed_tx: watch::Sender<bool>,
}

impl McpSession {
    fn new(owner: SessionOwner) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(SESSION_BROADCAST_CAPACITY);
        let (closed_tx, _) = watch::channel(false);
        Arc::new(Self {
            owner,
            events_tx,
            next_event_id: AtomicU64::new(1),
            closed_tx,
        })
    }

    fn push(&self, payload: Value) -> bool {
        let Ok(encoded) = serde_json::to_string(&payload) else {
            return false;
        };
        let id = self.next_event_id.fetch_add(1, Ordering::Relaxed);
        self.events_tx.send((id, encoded)).is_ok()
    }

    fn close(&self) {
        self.closed_tx.send_replace(true);
    }
}

pub struct McpGateway {
    daemon: Arc<AkortDaemon>,
    authority: Arc<McpTokenAuthority>,
    pool: Arc<ExternalMcpPool>,
    config: McpGatewayConfig,
    sessions: RwLock<HashMap<String, Arc<McpSession>>>,
    shutdown_tx: watch::Sender<bool>,
    advisories: Arc<AdvisoryTracker>,
    doc_hints: Arc<dyn DocHintSource>,
}

impl McpGateway {
    pub fn new(
        daemon: Arc<AkortDaemon>,
        authority: McpTokenAuthority,
        pool: ExternalMcpPool,
    ) -> Arc<Self> {
        Self::with_parts(
            daemon,
            Arc::new(authority),
            Arc::new(pool),
            McpGatewayConfig::new(),
        )
    }

    pub fn with_parts(
        daemon: Arc<AkortDaemon>,
        authority: Arc<McpTokenAuthority>,
        pool: Arc<ExternalMcpPool>,
        config: McpGatewayConfig,
    ) -> Arc<Self> {
        Self::with_seams(
            daemon,
            authority,
            pool,
            config,
            Arc::new(AdvisoryTracker::new()),
            Arc::new(NoDocHints),
        )
    }

    pub fn with_seams(
        daemon: Arc<AkortDaemon>,
        authority: Arc<McpTokenAuthority>,
        pool: Arc<ExternalMcpPool>,
        config: McpGatewayConfig,
        advisories: Arc<AdvisoryTracker>,
        doc_hints: Arc<dyn DocHintSource>,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        Arc::new(Self {
            daemon,
            authority,
            pool,
            config,
            sessions: RwLock::new(HashMap::new()),
            shutdown_tx,
            advisories,
            doc_hints,
        })
    }

    /// Usage/edit/command sink for advisories; harness adapters feed it via `record_*`.
    pub fn advisories(&self) -> &Arc<AdvisoryTracker> {
        &self.advisories
    }

    pub fn daemon(&self) -> &Arc<AkortDaemon> {
        &self.daemon
    }

    pub fn authority(&self) -> &Arc<McpTokenAuthority> {
        &self.authority
    }

    pub fn pool(&self) -> &Arc<ExternalMcpPool> {
        &self.pool
    }

    pub fn session_count(&self) -> usize {
        self.sessions.read().len()
    }

    pub fn push_session_notification(&self, session_id: &str, payload: Value) -> bool {
        self.sessions
            .read()
            .get(session_id)
            .is_some_and(|session| session.push(payload))
    }

    pub fn close_all_sse_streams(&self) {
        self.shutdown_tx.send_replace(true);
        let sessions: Vec<Arc<McpSession>> = self.sessions.read().values().cloned().collect();
        for session in sessions {
            session.close();
        }
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route(
                "/mcp",
                post(handle_post_mcp)
                    .get(handle_get_mcp)
                    .delete(handle_delete_mcp),
            )
            .layer(DefaultBodyLimit::max(self.config.max_body_bytes))
            .layer(middleware::from_fn_with_state(
                self.clone(),
                enforce_origin_middleware,
            ))
            .with_state(self.clone())
    }
}

pub fn is_allowed_loopback_origin(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("http://") else {
        return false;
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }
    let (host, port_opt) = if let Some(after_bracket) = rest.strip_prefix('[') {
        let Some((v6, tail)) = after_bracket.split_once(']') else {
            return false;
        };
        if v6 != "::1" {
            return false;
        }
        if tail.is_empty() {
            ("[::1]", None)
        } else if let Some(port_str) = tail.strip_prefix(':') {
            ("[::1]", Some(port_str))
        } else {
            return false;
        }
    } else if let Some((h, p)) = rest.split_once(':') {
        (h, Some(p))
    } else {
        (rest, None)
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return false;
    }
    match port_opt {
        None => true,
        Some(port_str) => {
            !port_str.is_empty()
                && port_str.bytes().all(|b| b.is_ascii_digit())
                && !port_str.starts_with('0')
                && port_str.parse::<u16>().is_ok()
        }
    }
}

pub fn validate_origin_header(
    headers: &HeaderMap,
    config: &McpGatewayConfig,
) -> Result<(), McpError> {
    let mut iter = headers.get_all(ORIGIN).iter();
    let Some(first) = iter.next() else {
        return Ok(());
    };
    if iter.next().is_some() {
        return Err(McpError::PermissionDenied(
            "multiple Origin headers are forbidden".into(),
        ));
    }
    let raw = first
        .to_str()
        .map_err(|_| McpError::PermissionDenied("malformed Origin header".into()))?;
    if config.extra_allowed_origins.contains(raw) {
        return Ok(());
    }
    if config.allow_loopback_origins && is_allowed_loopback_origin(raw) {
        return Ok(());
    }
    Err(McpError::PermissionDenied(format!(
        "Origin {raw:?} is not permitted by MCP gateway"
    )))
}

async fn enforce_origin_middleware(
    State(gateway): State<Arc<McpGateway>>,
    request: Request,
    next: Next,
) -> Response {
    if let Err(err) = validate_origin_header(request.headers(), &gateway.config) {
        return http_error_response(&err);
    }
    next.run(request).await
}

fn extract_bearer(headers: &HeaderMap) -> Result<&str, McpError> {
    let mut iter = headers.get_all(AUTHORIZATION).iter();
    let Some(first) = iter.next() else {
        return Err(McpError::Unauthenticated(
            "Authorization Bearer header is required".into(),
        ));
    };
    if iter.next().is_some() {
        return Err(McpError::Unauthenticated(
            "duplicate Authorization headers".into(),
        ));
    }
    let text = first
        .to_str()
        .map_err(|_| McpError::Unauthenticated("malformed Authorization header".into()))?;
    let token = text.strip_prefix("Bearer ").ok_or_else(|| {
        McpError::Unauthenticated("Authorization header must use Bearer scheme".into())
    })?;
    if token.is_empty() || token.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(McpError::Unauthenticated("malformed Bearer token".into()));
    }
    Ok(token)
}

async fn authenticate_http(
    gateway: &McpGateway,
    headers: &HeaderMap,
) -> Result<(Actor, SessionOwner), McpError> {
    let bearer = extract_bearer(headers)?;
    let actor = gateway
        .authority
        .verify_agent_token(&gateway.daemon, bearer)
        .await?;
    let owner = SessionOwner::from_actor(&actor)?;
    Ok((actor, owner))
}

fn extract_session_id_header(headers: &HeaderMap) -> Result<Option<&str>, McpError> {
    let mut iter = headers.get_all(MCP_SESSION_HEADER).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(McpError::InvalidArgument(
            "duplicate Mcp-Session-Id headers".into(),
        ));
    }
    let sid = first
        .to_str()
        .map_err(|_| McpError::InvalidArgument("malformed Mcp-Session-Id header".into()))?;
    if sid.is_empty() || !sid.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(McpError::InvalidArgument(
            "Mcp-Session-Id must be non-empty visible ASCII".into(),
        ));
    }
    Ok(Some(sid))
}

fn verify_session(
    gateway: &McpGateway,
    headers: &HeaderMap,
    caller_owner: &SessionOwner,
    required: bool,
) -> Result<Option<(String, Arc<McpSession>)>, McpError> {
    let Some(sid) = extract_session_id_header(headers)? else {
        if required {
            return Err(McpError::InvalidArgument(
                "Mcp-Session-Id header is required".into(),
            ));
        }
        return Ok(None);
    };
    let session = gateway
        .sessions
        .read()
        .get(sid)
        .cloned()
        .ok_or_else(|| McpError::NotFound("unknown or closed Mcp-Session-Id".into()))?;
    if !session.owner.matches(caller_owner) {
        return Err(McpError::PermissionDenied(
            "Mcp-Session-Id is bound to a different principal or agent".into(),
        ));
    }
    Ok(Some((sid.to_owned(), session)))
}

fn mint_session_id() -> Result<String, McpError> {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|err| McpError::Internal(format!("os csprng failed: {err}")))?;
    Ok(hex::encode(bytes))
}

fn http_error_response(err: &McpError) -> Response {
    let status = err.http_status();
    let body = json!({
        "jsonrpc": "2.0",
        "id": Value::Null,
        "error": {
            "code": err.jsonrpc_code(),
            "message": err.to_string(),
            "data": { "akort_code": err.code() }
        }
    });
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"akort-mcp\""),
        );
    }
    (status, headers, body.to_string()).into_response()
}

fn jsonrpc_ok_response(id: Value, result: Value, session_id: Option<&str>) -> Response {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        HeaderName::from_static(MCP_PROTOCOL_VERSION_HEADER),
        HeaderValue::from_static(MCP_PROTOCOL_VERSION),
    );
    if let Some(sid) = session_id
        && let Ok(val) = HeaderValue::from_str(sid)
    {
        headers.insert(HeaderName::from_static(MCP_SESSION_HEADER), val);
    }
    (StatusCode::OK, headers, body.to_string()).into_response()
}

fn jsonrpc_err_response(
    status: StatusCode,
    id: Value,
    code: i32,
    message: &str,
    akort_code: Option<&str>,
    session_id: Option<&str>,
) -> Response {
    let error = match akort_code {
        Some(ac) => json!({
            "code": code,
            "message": message,
            "data": { "akort_code": ac },
        }),
        None => json!({
            "code": code,
            "message": message,
        }),
    };
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error,
    });
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        HeaderName::from_static(MCP_PROTOCOL_VERSION_HEADER),
        HeaderValue::from_static(MCP_PROTOCOL_VERSION),
    );
    if let Some(sid) = session_id
        && let Ok(val) = HeaderValue::from_str(sid)
    {
        headers.insert(HeaderName::from_static(MCP_SESSION_HEADER), val);
    }
    (status, headers, body.to_string()).into_response()
}

#[derive(Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

async fn handle_post_mcp(
    State(gateway): State<Arc<McpGateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(err) = validate_origin_header(&headers, &gateway.config) {
        return http_error_response(&err);
    }
    let (actor, owner) = match authenticate_http(&gateway, &headers).await {
        Ok(pair) => pair,
        Err(err) => return http_error_response(&err),
    };

    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(err) => {
            return jsonrpc_err_response(
                StatusCode::BAD_REQUEST,
                Value::Null,
                -32700,
                &format!("parse error: {err}"),
                Some("INVALID_ARGUMENT"),
                None,
            );
        }
    };
    if req.jsonrpc != "2.0" {
        return jsonrpc_err_response(
            StatusCode::BAD_REQUEST,
            req.id.unwrap_or(Value::Null),
            -32600,
            "jsonrpc version must be \"2.0\"",
            Some("INVALID_ARGUMENT"),
            None,
        );
    }

    let existing_session = match verify_session(&gateway, &headers, &owner, false) {
        Ok(found) => found,
        Err(err) => return http_error_response(&err),
    };
    let existing_sid = existing_session.as_ref().map(|(sid, _)| sid.as_str());

    match req.method.as_str() {
        "initialize" => {
            let sid = match mint_session_id() {
                Ok(sid) => sid,
                Err(err) => return http_error_response(&err),
            };
            gateway
                .sessions
                .write()
                .insert(sid.clone(), McpSession::new(owner));
            let result = json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                },
                "serverInfo": {
                    "name": "akortd",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            });
            jsonrpc_ok_response(req.id.unwrap_or(Value::Null), result, Some(&sid))
        }
        "notifications/initialized" => {
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(
                HeaderName::from_static(MCP_PROTOCOL_VERSION_HEADER),
                HeaderValue::from_static(MCP_PROTOCOL_VERSION),
            );
            if let Some(sid) = existing_sid
                && let Ok(val) = HeaderValue::from_str(sid)
            {
                resp_headers.insert(HeaderName::from_static(MCP_SESSION_HEADER), val);
            }
            (StatusCode::ACCEPTED, resp_headers).into_response()
        }
        "ping" => jsonrpc_ok_response(req.id.unwrap_or(Value::Null), json!({}), existing_sid),
        "tools/list" => {
            let id = req.id.unwrap_or(Value::Null);
            let mut tools = match list_configured_tools_for_actor(&gateway.daemon, &actor).await {
                Ok(list) => list,
                Err(err) => {
                    return jsonrpc_err_response(
                        StatusCode::OK,
                        id,
                        err.jsonrpc_code(),
                        &err.to_string(),
                        Some(err.code()),
                        existing_sid,
                    );
                }
            };
            tools.extend(
                gateway
                    .pool
                    .list_tools_for_actor(&gateway.daemon, &actor)
                    .await,
            );
            jsonrpc_ok_response(id, json!({ "tools": tools }), existing_sid)
        }
        "tools/call" => {
            let id = req.id.unwrap_or(Value::Null);
            let (name, arguments) = match parse_tool_call(&req.params) {
                Ok(call) => call,
                Err(err) => {
                    return jsonrpc_err_response(
                        StatusCode::OK,
                        id,
                        -32602,
                        &err.to_string(),
                        Some(err.code()),
                        existing_sid,
                    );
                }
            };
            if is_external_tool_name(&name)
                && let Err(err) = gateway.ensure_external_tool_advertised(&actor, &name).await
            {
                return jsonrpc_err_response(
                    StatusCode::OK,
                    id,
                    -32602,
                    &err.to_string(),
                    Some(err.code()),
                    existing_sid,
                );
            }
            let mut arguments = arguments;
            let (call_res, request_id) = if name.starts_with(MCP_TOOL_PREFIX) {
                let request_id = stamp_request_id(&mut arguments);
                let res = dispatch_builtin_tool(&gateway.daemon, &actor, &name, arguments).await;
                (res, request_id)
            } else {
                let minted = akort_proto::new_request_id();
                let res = gateway
                    .pool
                    .call_tool_in_session(
                        &gateway.daemon,
                        &actor,
                        &name,
                        arguments,
                        existing_sid,
                        Some(&minted),
                    )
                    .await;
                (res, Some(minted))
            };
            gateway.observe_tool_call(&owner).await;
            let step = gateway.next_step(&actor, &owner, &name, &call_res).await;
            let result = tool_call_result(&name, call_res, request_id.as_deref(), &step);
            jsonrpc_ok_response(id, result, existing_sid)
        }
        other => match req.id {
            None => StatusCode::ACCEPTED.into_response(),
            Some(id) => jsonrpc_err_response(
                StatusCode::OK,
                id,
                -32601,
                &format!("method not found: {other}"),
                Some("NOT_FOUND"),
                existing_sid,
            ),
        },
    }
}

impl McpGateway {
    /// Resolves against the named server only; that server's own listing failure is left to dispatch as `isError`.
    async fn ensure_external_tool_advertised(
        &self,
        actor: &Actor,
        name: &str,
    ) -> Result<(), McpError> {
        let (server_key, _) = parse_external_tool_name(name)?;
        match self
            .pool
            .list_tools_for_server(&self.daemon, actor, server_key)
            .await
        {
            Ok(Some(tools)) if tools.iter().any(|tool| tool.name == name) => Ok(()),
            Ok(_) => Err(McpError::InvalidArgument(format!("unknown tool {name:?}"))),
            Err(_) => Ok(()),
        }
    }

    async fn observe_tool_call(&self, owner: &SessionOwner) {
        let Some(role) = super::pool::resolve_role_class(&self.daemon, &owner.role_key).await
        else {
            return;
        };
        let Some(trigger) = self.advisories.record_tool_call(&owner.agent_id, role) else {
            return;
        };
        if let Err(err) = self.advisories.deliver(&self.daemon, &trigger).await {
            tracing::warn!(agent_id = %owner.agent_id, %err, "advisory delivery failed");
        }
    }

    async fn next_step(
        &self,
        actor: &Actor,
        owner: &SessionOwner,
        tool_name: &str,
        call_res: &Result<ToolCallResult, McpError>,
    ) -> NextStep {
        let tool = McpTool::from_name(tool_name);
        let outcome = call_res.as_ref().map(|res| &res.payload);
        let step = next_step_for(&self.daemon, actor, tool, outcome)
            .await
            .unwrap_or_else(|err| NextStep {
                hint: format!("next_step unavailable: {}", err.code()),
                ..NextStep::default()
            });
        let step = match self.advisories.take_nudge(&owner.agent_id) {
            Some(nudge) => with_nudge(&self.daemon, actor, step, &nudge).await,
            None => step,
        };
        with_invariant_docs(step, &self.doc_hints.matching_doc_ids(&owner.agent_id, &[]))
    }
}

/// MCP 2025-11-25: malformed params or an unknown tool name is a protocol (JSON-RPC) error.
fn parse_tool_call(params: &Value) -> Result<(String, Value), McpError> {
    let params = params.as_object().ok_or_else(|| {
        McpError::InvalidArgument("tools/call params must be a JSON object".into())
    })?;
    let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
        McpError::InvalidArgument("tools/call requires string params.name".into())
    })?;
    let arguments = match params.get("arguments") {
        None => json!({}),
        Some(args @ Value::Object(_)) => args.clone(),
        Some(_) => {
            return Err(McpError::InvalidArgument(
                "tools/call params.arguments must be a JSON object when present".into(),
            ));
        }
    };
    if !is_known_builtin_name(name) && !is_external_tool_name(name) {
        return Err(McpError::InvalidArgument(format!("unknown tool {name:?}")));
    }
    Ok((name.to_owned(), arguments))
}

fn is_known_builtin_name(name: &str) -> bool {
    McpTool::from_name(name).is_some() || name == DELEGATE_CUSTOM_TOOL_NAME
}

fn is_external_tool_name(name: &str) -> bool {
    name.starts_with(EXTERNAL_TOOL_PREFIX) && parse_external_tool_name(name).is_ok()
}

/// Every `tools/call` outcome is a tool result carrying `next_step` in `structuredContent`.
fn tool_call_result(
    tool_name: &str,
    call_res: Result<ToolCallResult, McpError>,
    request_id: Option<&str>,
    step: &NextStep,
) -> Value {
    let step = serde_json::to_value(step).unwrap_or(Value::Null);
    let (mut structured, is_error, meta) = match call_res {
        Ok(res) => {
            let structured = match res.payload {
                Value::Object(map) => map,
                other => Map::from_iter([("result".to_owned(), other)]),
            };
            let meta = json!({
                "tool_name": res.tool_name,
                "client_request_id": res.client_request_id,
                "spilled": res.spilled,
                "artifact_ref": res.artifact_ref,
            });
            (structured, res.is_error, meta)
        }
        Err(err) => {
            let client_request_id = request_id.or_else(|| err.retry_request_id());
            let error = json!({
                "code": err.code(),
                "jsonrpc_code": err.jsonrpc_code(),
                "message": err.to_string(),
                "client_request_id": client_request_id,
            });
            let meta = json!({ "tool_name": tool_name, "client_request_id": client_request_id });
            (Map::from_iter([("error".to_owned(), error)]), true, meta)
        }
    };
    structured.insert("next_step".to_owned(), step);
    let structured = Value::Object(structured);
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".into());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": is_error,
        "_meta": meta,
    })
}

fn accept_allows_sse(headers: &HeaderMap) -> bool {
    let Some(accept) = headers.get(ACCEPT) else {
        return true;
    };
    let Ok(text) = accept.to_str() else {
        return false;
    };
    text.split(',').any(|part| {
        let media = part.split(';').next().unwrap_or("").trim();
        media.eq_ignore_ascii_case("text/event-stream")
            || media == "*/*"
            || media.eq_ignore_ascii_case("text/*")
    })
}

async fn handle_get_mcp(State(gateway): State<Arc<McpGateway>>, headers: HeaderMap) -> Response {
    if let Err(err) = validate_origin_header(&headers, &gateway.config) {
        return http_error_response(&err);
    }
    let (_actor, owner) = match authenticate_http(&gateway, &headers).await {
        Ok(pair) => pair,
        Err(err) => return http_error_response(&err),
    };
    let Some((sid, session)) = (match verify_session(&gateway, &headers, &owner, true) {
        Ok(found) => found,
        Err(err) => return http_error_response(&err),
    }) else {
        return http_error_response(&McpError::InvalidArgument(
            "Mcp-Session-Id header is required".into(),
        ));
    };
    if !accept_allows_sse(&headers) {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }

    let mut broadcast_rx = session.events_tx.subscribe();
    let mut closed_rx = session.closed_tx.subscribe();
    let mut shutdown_rx = gateway.shutdown_tx.subscribe();
    let keepalive_interval = gateway.config.sse_keepalive_interval;
    let (tx, rx) = mpsc::channel::<Result<SseEvent, Infallible>>(32);

    tokio::spawn(async move {
        if *closed_rx.borrow() || *shutdown_rx.borrow() {
            return;
        }
        if tx
            .send(Ok(SseEvent::default().id("0").comment("akort-mcp-ready")))
            .await
            .is_err()
        {
            return;
        }
        loop {
            tokio::select! {
                () = tx.closed() => break,
                changed = closed_rx.changed() => {
                    if changed.is_err() || *closed_rx.borrow() {
                        break;
                    }
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                recv = broadcast_rx.recv() => {
                    match recv {
                        Ok((event_id, payload)) => {
                            let ev = SseEvent::default().id(event_id.to_string()).data(payload);
                            if tx.send(Ok(ev)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                () = tokio::time::sleep(keepalive_interval) => {
                    if tx.send(Ok(SseEvent::default().comment("keepalive"))).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp_headers.insert(
        HeaderName::from_static(MCP_PROTOCOL_VERSION_HEADER),
        HeaderValue::from_static(MCP_PROTOCOL_VERSION),
    );
    if let Ok(val) = HeaderValue::from_str(&sid) {
        resp_headers.insert(HeaderName::from_static(MCP_SESSION_HEADER), val);
    }
    (resp_headers, Sse::new(ReceiverStream::new(rx))).into_response()
}

async fn handle_delete_mcp(State(gateway): State<Arc<McpGateway>>, headers: HeaderMap) -> Response {
    if let Err(err) = validate_origin_header(&headers, &gateway.config) {
        return http_error_response(&err);
    }
    let (_actor, owner) = match authenticate_http(&gateway, &headers).await {
        Ok(pair) => pair,
        Err(err) => return http_error_response(&err),
    };
    let Some((sid, _)) = (match verify_session(&gateway, &headers, &owner, true) {
        Ok(found) => found,
        Err(err) => return http_error_response(&err),
    }) else {
        return http_error_response(&McpError::InvalidArgument(
            "Mcp-Session-Id header is required".into(),
        ));
    };
    if let Some(session) = gateway.sessions.write().remove(&sid) {
        session.close();
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(unix)]
pub async fn bind_mcp_uds(socket_path: &Path) -> Result<tokio::net::UnixListener, DaemonError> {
    crate::server::bind_uds(socket_path).await
}

#[cfg(unix)]
pub async fn bind_agent_mcp_uds(
    state_dir: &Path,
    agent_id: &str,
) -> Result<(PathBuf, tokio::net::UnixListener), DaemonError> {
    let dir = ensure_agent_socket_dir(state_dir, agent_id)
        .map_err(|err| DaemonError::Invalid(err.to_string()))?;
    let socket_path = dir.join(MCP_SOCKET_FILE);
    let listener = bind_mcp_uds(&socket_path).await?;
    Ok((socket_path, listener))
}

#[cfg(unix)]
pub async fn serve_mcp_uds_with_shutdown(
    listener: tokio::net::UnixListener,
    gateway: Arc<McpGateway>,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), DaemonError> {
    let (graceful_tx, graceful_rx) = tokio::sync::oneshot::channel::<()>();
    let router = gateway.router();
    let mut server_fut = pin!(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = graceful_rx.await;
            })
            .await
    });
    let served = tokio::select! {
        res = &mut server_fut => res,
        () = shutdown => {
            gateway.close_all_sse_streams();
            let _ = graceful_tx.send(());
            server_fut.await
        }
    };
    served?;
    Ok(())
}

pub async fn serve_mcp_tcp_with_shutdown(
    listener: tokio::net::TcpListener,
    gateway: Arc<McpGateway>,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), DaemonError> {
    let addr = listener.local_addr()?;
    if !addr.ip().to_canonical().is_loopback() {
        return Err(DaemonError::InsecureListener(addr));
    }
    let (graceful_tx, graceful_rx) = tokio::sync::oneshot::channel::<()>();
    let router = gateway.router();
    let mut server_fut = pin!(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = graceful_rx.await;
            })
            .await
    });
    let served = tokio::select! {
        res = &mut server_fut => res,
        () = shutdown => {
            gateway.close_all_sse_streams();
            let _ = graceful_tx.send(());
            server_fut.await
        }
    };
    served?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Harness {
        dir: PathBuf,
        daemon: Arc<AkortDaemon>,
        gateway: Arc<McpGateway>,
        worker: String,
        lead: String,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.daemon.shutdown();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn harness() -> Harness {
        use crate::clock::ManualClock;
        use crate::daemon::DaemonConfig;
        use crate::fixture::{at, ids};
        use crate::mcp::auth::MintTokenSpec;

        let dir = std::env::temp_dir().join(format!("akort-gateway-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let authority = McpTokenAuthority::new().expect("authority");
        let mut bearers = Vec::new();
        for (agent_id, role_key) in [("agent-w001", "implementer"), (ids::AGENT_EVENTS, "lead")] {
            let minted = authority
                .mint_agent_token(
                    &daemon,
                    MintTokenSpec {
                        agent_id: agent_id.into(),
                        role_key: role_key.into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch: 1,
                        pin_generation: 1,
                    },
                )
                .await
                .expect("mint");
            bearers.push(minted.bearer().to_owned());
        }
        let gateway = McpGateway::new(daemon.clone(), authority, ExternalMcpPool::new());
        let lead = bearers.pop().expect("lead");
        let worker = bearers.pop().expect("worker");
        Harness {
            dir,
            daemon,
            gateway,
            worker,
            lead,
        }
    }

    async fn post_rpc(gateway: &Arc<McpGateway>, bearer: &str, body: Value) -> Value {
        use tower::ServiceExt;
        let request = axum::http::Request::post("/mcp")
            .header(AUTHORIZATION, format!("Bearer {bearer}"))
            .header(CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request");
        let response = gateway.router().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("json")
    }

    async fn list_tool_names(gateway: &Arc<McpGateway>, bearer: &str) -> Vec<String> {
        let body = post_rpc(
            gateway,
            bearer,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        )
        .await;
        body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list result: {body}"))
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_owned())
            .collect()
    }

    async fn call(gateway: &Arc<McpGateway>, bearer: &str, params: Value) -> Value {
        post_rpc(
            gateway,
            bearer,
            json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": params }),
        )
        .await
    }

    #[tokio::test]
    async fn tools_list_applies_update_role_narrowing_and_mounts_delegate_custom() {
        use crate::harness::ROLE_CONFIG_META_PREFIX;

        let h = harness().await;
        let lead_before = list_tool_names(&h.gateway, &h.lead).await;
        assert!(!lead_before.iter().any(|n| n == DELEGATE_CUSTOM_TOOL_NAME));
        assert!(list_tool_names(&h.gateway, &h.worker).await.len() > 1);

        h.daemon
            .host(|tx| {
                for (role, config) in [
                    (
                        "implementer",
                        r#"{"allowed_builtin_tools":["akort.stage_update"]}"#,
                    ),
                    ("auditor", "{}"),
                ] {
                    crate::storage::set_meta(
                        tx.sql,
                        &format!("{ROLE_CONFIG_META_PREFIX}{role}"),
                        config,
                    )
                    .map_err(|_| crate::error::issue(akort_proto::v1::IssueCode::Unsupported))?;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("write role config");

        assert_eq!(
            list_tool_names(&h.gateway, &h.worker).await,
            ["akort.stage_update"]
        );
        let lead_after = list_tool_names(&h.gateway, &h.lead).await;
        assert!(
            lead_after.iter().any(|n| n == DELEGATE_CUSTOM_TOOL_NAME),
            "{lead_after:?}"
        );
        assert_eq!(lead_after.len(), lead_before.len() + 1);
    }

    #[tokio::test]
    async fn tools_call_splits_protocol_errors_from_tool_execution_errors() {
        let h = harness().await;
        for params in [
            json!([]),
            json!({}),
            json!({ "name": 3 }),
            json!({ "name": "akort.no_such_tool" }),
            json!({ "name": "bogus" }),
            json!({ "name": "ext__" }),
            json!({ "name": "akort.stage_update", "arguments": [] }),
        ] {
            let body = call(&h.gateway, &h.worker, params.clone()).await;
            assert_eq!(body["error"]["code"], json!(-32602), "{params}: {body}");
            assert!(body.get("result").is_none(), "{params}: {body}");
        }

        let bad_args = call(
            &h.gateway,
            &h.worker,
            json!({ "name": "akort.stage_update", "arguments": {} }),
        )
        .await;
        let result = &bad_args["result"];
        assert!(bad_args.get("error").is_none(), "{bad_args}");
        assert_eq!(result["isError"], json!(true));
        assert_eq!(
            result["structuredContent"]["error"]["code"],
            json!("INVALID_ARGUMENT")
        );
        let hint = result["structuredContent"]["next_step"]["hint"]
            .as_str()
            .expect("next_step");
        assert!(hint.starts_with("INVALID_ARGUMENT"), "{hint}");

        let denied = call(
            &h.gateway,
            &h.worker,
            json!({ "name": "akort.spawn_lead", "arguments": { "task": "x" } }),
        )
        .await;
        assert!(denied.get("error").is_none(), "{denied}");
        assert_eq!(denied["result"]["isError"], json!(true));
        assert!(
            denied["result"]["structuredContent"]["next_step"]["hint"].is_string(),
            "{denied}"
        );
    }

    #[test]
    fn next_step_is_attached_to_success_and_error_tool_results() {
        let step = NextStep {
            hint: "ready plan_node_ids: lane-a".into(),
            recommended_tool: Some("akort.plan_manage".into()),
            recommended_args: Some(json!({ "action": "run_ready" })),
        };
        let ok = tool_call_result(
            "akort.plan_manage",
            Ok(ToolCallResult {
                tool_name: "akort.plan_manage".into(),
                client_request_id: "req-1".into(),
                is_error: false,
                spilled: false,
                artifact_ref: None,
                payload: json!({ "rows": [] }),
            }),
            None,
            &step,
        );
        assert_eq!(ok["isError"], json!(false));
        assert_eq!(ok["structuredContent"]["rows"], json!([]));
        assert_eq!(
            ok["structuredContent"]["next_step"],
            serde_json::to_value(&step).unwrap()
        );
        let text = ok["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            ok["structuredContent"]
        );

        let rejected = || {
            Err(McpError::from_issue_code(
                akort_proto::v1::IssueCode::SliceTooLarge,
                "command rejected",
            ))
        };
        let err = tool_call_result("akort.implement", rejected(), None, &step);
        assert_eq!(err["isError"], json!(true));
        assert_eq!(
            err["structuredContent"]["error"]["code"],
            json!("SLICE_TOO_LARGE")
        );
        assert_eq!(
            err["structuredContent"]["next_step"]["hint"],
            json!(step.hint)
        );
        assert_eq!(err["_meta"]["tool_name"], json!("akort.implement"));
        let again = tool_call_result("akort.implement", rejected(), None, &step);
        assert_eq!(again.to_string(), err.to_string(), "byte-stable");
    }

    #[test]
    fn origin_validation_allows_only_strict_loopback_origins() {
        let cfg = McpGatewayConfig::new();
        for good in [
            "http://127.0.0.1",
            "http://127.0.0.1:1234",
            "http://localhost",
            "http://localhost:8080",
            "http://[::1]",
            "http://[::1]:65535",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_str(good).expect("header"));
            validate_origin_header(&headers, &cfg)
                .unwrap_or_else(|e| panic!("expected {good:?} to be allowed, got {e}"));
        }

        for bad in [
            "https://evil.example",
            "http://evil.example",
            "https://127.0.0.1:1234",
            "null",
            "",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "http://127.0.0.1@evil.example",
            "http://127.0.0.1:1234/path",
            "http://127.0.0.1:0",
            "http://127.0.0.1:01234",
            "http://127.0.0.1:99999",
            "http://[::1]extra",
            "http://[::2]:8080",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_str(bad).expect("header"));
            let err = validate_origin_header(&headers, &cfg)
                .expect_err(&format!("expected {bad:?} to be forbidden"));
            assert_eq!(err.http_status(), StatusCode::FORBIDDEN);
        }

        let absent = HeaderMap::new();
        validate_origin_header(&absent, &cfg).expect("missing Origin allowed");
    }
}
