use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use akort_daemon_kernel::state::SecretRef;
use bytes::Bytes;
use http::header::{ACCEPT, CONTENT_LENGTH, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{Method, Request, Uri};
use http_body_util::{BodyExt, Full};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};

use super::MAX_EXTERNAL_RESPONSE_BYTES;
use crate::mcp::McpError;
use crate::mcp_config::{ConfigValue, ExternalMcpTransport};

type PooledHttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// A transport with every value resolved to plain text, held only for spawn/connect.
pub(super) enum ResolvedTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    StreamableHttp {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

pub(super) fn is_plain_http_url(url: &str) -> bool {
    url.parse::<Uri>()
        .ok()
        .and_then(|uri| uri.scheme_str().map(|s| s.eq_ignore_ascii_case("http")))
        .unwrap_or_else(|| {
            url.trim_start()
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        })
}

fn parse_secret_ref(label: &str, raw: &str) -> Result<SecretRef, McpError> {
    match raw.split_once(':') {
        Some(("env", name)) if akort_daemon_plan_engine::pr_sync::is_valid_env_name(name) => {
            Ok(SecretRef::Env(name.to_owned()))
        }
        Some(("file", path)) if akort_proto::is_valid_secret_path(path) => {
            Ok(SecretRef::File(path.to_owned()))
        }
        _ => Err(McpError::InvalidArgument(format!(
            "{label}: secret_ref must be env:NAME or file:/absolute/path"
        ))),
    }
}

/// Resolves `env:NAME` and `file:/absolute/path` secrets without echoing raw or resolved values.
fn resolve_value(label: &str, value: &ConfigValue) -> Result<String, McpError> {
    match value {
        ConfigValue::Plain(value) => Ok(value.clone()),
        ConfigValue::SecretRef(raw) => {
            let secret = parse_secret_ref(label, raw)?;
            let resolved = akort_daemon_kernel::secret_ref::resolve(&secret)
                .map_err(|err| McpError::InvalidArgument(format!("{label}: {err}")))?;
            Ok(resolved.as_str().to_owned())
        }
    }
}

pub(super) fn resolve_transport_secrets(
    transport: &ExternalMcpTransport,
) -> Result<ResolvedTransport, McpError> {
    Ok(match transport {
        ExternalMcpTransport::Stdio { command, args, env } => ResolvedTransport::Stdio {
            command: command.clone(),
            args: args
                .iter()
                .enumerate()
                .map(|(i, v)| resolve_value(&format!("arg[{i}]"), v))
                .collect::<Result<_, _>>()?,
            env: env
                .iter()
                .map(|(k, v)| Ok((k.clone(), resolve_value(&format!("env {k:?}"), v)?)))
                .collect::<Result<BTreeMap<_, _>, McpError>>()?,
        },
        ExternalMcpTransport::StreamableHttp { url, headers } => {
            if is_plain_http_url(url)
                && let Some((header, _)) = headers
                    .iter()
                    .find(|(_, value)| matches!(value, ConfigValue::SecretRef(_)))
            {
                return Err(McpError::InvalidArgument(format!(
                    "header {header:?} cannot carry a secret over plain http; use https, or remove the secret header"
                )));
            }
            ResolvedTransport::StreamableHttp {
                url: url.clone(),
                headers: headers
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), resolve_value(&format!("header {k:?}"), v)?)))
                    .collect::<Result<BTreeMap<_, _>, McpError>>()?,
            }
        }
    })
}

#[derive(Debug, Clone)]
pub struct ExternalHttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Bytes>,
}

#[derive(Debug, Clone)]
pub struct ExternalHttpResponse {
    pub status: http::StatusCode,
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
}

pub type ExternalHttpFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ExternalHttpResponse, McpError>> + Send + 'a>>;

pub trait ExternalHttpClient: Send + Sync {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a>;
}

#[derive(Clone)]
pub struct HyperStreamableHttpClient {
    client: PooledHttpClient,
    tls_error: Option<String>,
}

impl std::fmt::Debug for HyperStreamableHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HyperStreamableHttpClient")
            .field("has_tls_error", &self.tls_error.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for HyperStreamableHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HyperStreamableHttpClient {
    pub fn new() -> Self {
        Self::build(&[])
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_extra_root_der(extra_root_der: &[Vec<u8>]) -> Self {
        Self::build(extra_root_der)
    }

    fn build(extra_root_der: &[Vec<u8>]) -> Self {
        let (tls, tls_error) = akort_daemon_kernel::net::tls_client_config(extra_root_der);
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .build(connector);
        Self { client, tls_error }
    }
}

impl ExternalHttpClient for HyperStreamableHttpClient {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        Box::pin(async move {
            if let Some(err) = &self.tls_error {
                return Err(McpError::Internal(format!(
                    "remote MCP TLS config error: {err}"
                )));
            }
            let uri: Uri = request.url.parse().map_err(|err| {
                McpError::InvalidArgument(format!("invalid remote MCP url: {err}"))
            })?;
            match uri.scheme_str() {
                Some("http" | "https") => {}
                other => {
                    return Err(McpError::InvalidArgument(format!(
                        "unsupported remote MCP scheme {other:?}"
                    )));
                }
            }
            if uri.authority().is_none() {
                return Err(McpError::InvalidArgument(
                    "remote MCP url missing authority".into(),
                ));
            }

            let mut builder = Request::builder()
                .method(request.method)
                .uri(uri)
                .header(ACCEPT, "application/json, text/event-stream");
            for (k, v) in &request.headers {
                let name = HeaderName::from_bytes(k.as_bytes()).map_err(|err| {
                    McpError::InvalidArgument(format!("invalid header name {k:?}: {err}"))
                })?;
                let val = HeaderValue::from_str(v).map_err(|err| {
                    McpError::InvalidArgument(format!("invalid header value for {k:?}: {err}"))
                })?;
                builder = builder.header(name, val);
            }
            let http_req = match request.body {
                Some(bytes) => builder
                    .header(CONTENT_TYPE, "application/json")
                    .body(Full::new(bytes))
                    .map_err(|err| {
                        McpError::Internal(format!("build remote MCP request: {err}"))
                    })?,
                None => builder.body(Full::new(Bytes::new())).map_err(|err| {
                    McpError::Internal(format!("build remote MCP request: {err}"))
                })?,
            };
            let resp =
                self.client.request(http_req).await.map_err(|err| {
                    McpError::Internal(format!("remote MCP request failed: {err}"))
                })?;
            let status = resp.status();
            if status.is_redirection() {
                return Err(McpError::Internal(format!(
                    "remote MCP server returned redirect HTTP {status}; redirects are not followed"
                )));
            }
            if let Some(len) = resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                && len > MAX_EXTERNAL_RESPONSE_BYTES as u64
            {
                return Err(McpError::Internal(format!(
                    "remote MCP response Content-Length {len} exceeded 16 MiB bound"
                )));
            }
            let mut headers = BTreeMap::new();
            for (name, val) in resp.headers() {
                if let Ok(text) = val.to_str() {
                    headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
                }
            }
            let mut body_bytes = Vec::new();
            let mut body = resp.into_body();
            while let Some(frame_res) = body.frame().await {
                let frame = frame_res.map_err(|err| {
                    McpError::Internal(format!("read remote MCP response body: {err}"))
                })?;
                if let Some(chunk) = frame.data_ref() {
                    if body_bytes.len().saturating_add(chunk.len()) > MAX_EXTERNAL_RESPONSE_BYTES {
                        return Err(McpError::Internal(
                            "remote MCP response exceeded 16 MiB bound".into(),
                        ));
                    }
                    body_bytes.extend_from_slice(chunk);
                }
            }
            Ok(ExternalHttpResponse {
                status,
                headers,
                body: Bytes::from(body_bytes),
            })
        })
    }
}
