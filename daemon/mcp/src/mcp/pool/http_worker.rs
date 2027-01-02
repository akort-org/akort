use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use akort_redact::{KnownValues, REDACTED};
use bytes::Bytes;
use http::Method;
use serde_json::{Value, json};

use super::config::ExternalPoolConfig;
use super::transport::{ExternalHttpClient, ExternalHttpRequest, is_plain_http_url};
use super::{MCP_PROTOCOL_VERSION, MCP_SESSION_HEADER};
use crate::mcp::McpError;

pub(super) struct StreamableHttpWorker {
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    http_client: Arc<dyn ExternalHttpClient>,
    next_id: AtomicU64,
}

impl StreamableHttpWorker {
    pub(super) async fn connect(
        url: &str,
        headers: &BTreeMap<String, String>,
        config: &ExternalPoolConfig,
    ) -> Result<Self, McpError> {
        if is_plain_http_url(url)
            && let Some((header, _)) = headers.iter().next()
        {
            return Err(McpError::InvalidArgument(format!(
                "header {header:?} cannot carry a secret over plain http; use https, or remove the secret header"
            )));
        }
        let mut worker = Self {
            url: url.to_owned(),
            headers: headers.clone(),
            session_id: None,
            http_client: config.http_client.clone(),
            next_id: AtomicU64::new(1),
        };
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "akortd",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = worker
            .rpc("initialize", init_params, config.rpc_timeout)
            .await?;
        worker
            .notify("notifications/initialized", json!({}), config.rpc_timeout)
            .await?;
        Ok(worker)
    }

    fn build_headers(&self) -> BTreeMap<String, String> {
        let mut headers = self.headers.clone();
        if let Some(sid) = &self.session_id {
            headers.insert(MCP_SESSION_HEADER.to_owned(), sid.clone());
        }
        headers
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), McpError> {
        self.notify_inner(method, params, timeout)
            .await
            .map_err(|err| self.redact_error(err))
    }

    async fn notify_inner(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), McpError> {
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))?;
        let req = ExternalHttpRequest {
            method: Method::POST,
            url: self.url.clone(),
            headers: self.build_headers(),
            body: Some(Bytes::from(body)),
        };
        let resp = tokio::time::timeout(timeout, self.http_client.send(req))
            .await
            .map_err(|_| McpError::Internal(format!("remote MCP timed out on {method}")))??;
        if resp.status.is_redirection() {
            return Err(McpError::Internal(format!(
                "remote MCP {method} returned redirect HTTP {}; redirects are not followed",
                resp.status
            )));
        }
        if !resp.status.is_success() {
            return Err(McpError::Internal(format!(
                "remote MCP {method} returned HTTP {}",
                resp.status
            )));
        }
        Ok(())
    }

    pub(super) async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        match self.rpc_inner(method, params, timeout).await {
            Ok(mut value) => {
                if value.get("isError").and_then(Value::as_bool) == Some(true) {
                    self.redact_value(&mut value);
                }
                Ok(value)
            }
            Err(err) => Err(self.redact_error(err)),
        }
    }

    async fn rpc_inner(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let req = ExternalHttpRequest {
            method: Method::POST,
            url: self.url.clone(),
            headers: self.build_headers(),
            body: Some(Bytes::from(body)),
        };
        let resp = tokio::time::timeout(timeout, self.http_client.send(req))
            .await
            .map_err(|_| McpError::Internal(format!("remote MCP timed out on {method}")))??;
        if let Some(sid) = resp.headers.get(MCP_SESSION_HEADER)
            && !sid.is_empty()
        {
            self.session_id = Some(sid.clone());
        }
        if resp.status.is_redirection() {
            return Err(McpError::Internal(format!(
                "remote MCP {method} returned redirect HTTP {}; redirects are not followed",
                resp.status
            )));
        }
        if resp.status == http::StatusCode::UNAUTHORIZED {
            return Err(McpError::Unauthenticated(
                "remote MCP server rejected credentials".into(),
            ));
        }
        if resp.status == http::StatusCode::FORBIDDEN {
            return Err(McpError::PermissionDenied(
                "remote MCP server denied request".into(),
            ));
        }
        if !resp.status.is_success() {
            return Err(McpError::Internal(format!(
                "remote MCP {method} failed with HTTP {}",
                resp.status
            )));
        }
        let content_type = resp
            .headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("application/json");
        let parsed = if content_type
            .to_ascii_lowercase()
            .starts_with("text/event-stream")
        {
            parse_sse_jsonrpc_response(&resp.body, id)?
        } else {
            serde_json::from_slice::<Value>(&resp.body).map_err(|err| {
                McpError::Internal(format!("remote MCP returned invalid JSON: {err}"))
            })?
        };
        extract_jsonrpc_result(parsed)
    }

    pub(super) async fn terminate(&mut self, timeout: Duration) {
        let Some(sid) = self.session_id.take() else {
            return;
        };
        let mut headers = self.headers.clone();
        headers.insert(MCP_SESSION_HEADER.to_owned(), sid);
        let req = ExternalHttpRequest {
            method: Method::DELETE,
            url: self.url.clone(),
            headers,
            body: None,
        };
        let _ = tokio::time::timeout(timeout, self.http_client.send(req)).await;
    }

    fn redact_error(&self, err: McpError) -> McpError {
        let redact = |msg: String| self.redact_text(&msg);
        match err {
            McpError::Unauthenticated(msg) => McpError::Unauthenticated(redact(msg)),
            McpError::PermissionDenied(msg) => McpError::PermissionDenied(redact(msg)),
            McpError::InvalidArgument(msg) => McpError::InvalidArgument(redact(msg)),
            McpError::NotFound(msg) => McpError::NotFound(redact(msg)),
            McpError::GateBlocked(msg) => McpError::GateBlocked(redact(msg)),
            McpError::Unsupported(msg) => McpError::Unsupported(redact(msg)),
            McpError::SnapshotExpired(msg) => McpError::SnapshotExpired(redact(msg)),
            McpError::Unavailable {
                message,
                client_request_id,
            } => McpError::Unavailable {
                message: redact(message),
                client_request_id,
            },
            McpError::Rejected { code, message } => McpError::Rejected {
                code,
                message: redact(message),
            },
            McpError::Internal(msg) => McpError::Internal(redact(msg)),
        }
    }

    fn redact_value(&self, value: &mut Value) {
        let secrets = self.sent_secrets();
        if secrets.is_empty() {
            return;
        }
        redact_json_value(value, &secrets, false);
    }

    /// What the requests carried: every header value and the session id.
    fn sent_secrets(&self) -> KnownValues {
        let mut secrets = KnownValues::default();
        for raw in self
            .headers
            .values()
            .map(String::as_str)
            .chain(self.session_id.as_deref())
        {
            secrets.add_header_value(raw);
        }
        secrets
    }

    fn redact_text(&self, text: &str) -> String {
        self.sent_secrets().redact(text).into_owned()
    }
}

/// Field names are the server's own text only below `structuredContent` and `_meta`; elsewhere they belong to the protocol.
fn redact_json_value(value: &mut Value, secrets: &KnownValues, names: bool) {
    match value {
        Value::String(text) => *text = secrets.redact(text).into_owned(),
        Value::Array(items) => {
            for item in items {
                redact_json_value(item, secrets, names);
            }
        }
        Value::Object(map) => {
            let mut names_collide = false;
            for (name, mut val) in std::mem::take(map) {
                redact_json_value(
                    &mut val,
                    secrets,
                    names || matches!(name.as_str(), "structuredContent" | "_meta"),
                );
                let shown = match names {
                    true => secrets.redact(&name).into_owned(),
                    false => name,
                };
                names_collide |= map.insert(shown, val).is_some();
            }
            // An invented name that tells the fields apart could itself spell a secret.
            if names_collide {
                map.clear();
                map.insert(REDACTED.to_owned(), REDACTED.into());
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn parse_sse_jsonrpc_response(body: &[u8], expected_id: u64) -> Result<Value, McpError> {
    let text = std::str::from_utf8(body)
        .map_err(|err| McpError::Internal(format!("remote MCP SSE invalid UTF-8: {err}")))?;
    let mut data_lines: Vec<&str> = Vec::new();
    let mut fallback: Option<Value> = None;
    for line in text.lines().chain(std::iter::once("")) {
        let clean = line.strip_suffix('\r').unwrap_or(line);
        if clean.is_empty() {
            if !data_lines.is_empty() {
                let joined = data_lines.join("\n");
                data_lines.clear();
                if let Ok(parsed) = serde_json::from_str::<Value>(&joined) {
                    if parsed.get("id").and_then(Value::as_u64) == Some(expected_id) {
                        return Ok(parsed);
                    }
                    fallback = Some(parsed);
                }
            }
            continue;
        }
        if let Some(rest) = clean.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    fallback.ok_or_else(|| {
        McpError::Internal("remote MCP SSE stream contained no JSON-RPC response".into())
    })
}

pub(super) fn extract_jsonrpc_result(msg: Value) -> Result<Value, McpError> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("external MCP server returned JSON-RPC error")
            .to_owned();
        return Err(match code {
            -32001 => McpError::Unauthenticated(message),
            -32003 => McpError::PermissionDenied(message),
            -32601 => McpError::NotFound(message),
            -32602 => McpError::InvalidArgument(message),
            _ => McpError::Internal(format!("external MCP error ({code}): {message}")),
        });
    }
    msg.get("result")
        .cloned()
        .ok_or_else(|| McpError::Internal("external MCP response missing result".into()))
}
