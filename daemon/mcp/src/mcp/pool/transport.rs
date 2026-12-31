use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;
use http::header::{ACCEPT, CONNECTION, CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use http::{Method, Request, Uri};
use http_body_util::{BodyExt, Empty, Full};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use super::MAX_EXTERNAL_RESPONSE_BYTES;
use crate::mcp::McpError;
use crate::mcp_config::{ConfigValue, ExternalMcpTransport};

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

/// Fails closed on any `secret_ref` because akortd has no secret store yet.
fn resolve_value(value: &ConfigValue) -> Result<String, McpError> {
    match value {
        ConfigValue::Plain(value) => Ok(value.clone()),
        ConfigValue::SecretRef(_) => Err(McpError::Unsupported(
            "secret store not available until Wave 3C/08".into(),
        )),
    }
}

pub(super) fn resolve_transport_secrets(
    transport: &ExternalMcpTransport,
) -> Result<ResolvedTransport, McpError> {
    let resolve_map = |map: &BTreeMap<String, ConfigValue>| {
        map.iter()
            .map(|(k, v)| Ok((k.clone(), resolve_value(v)?)))
            .collect::<Result<BTreeMap<_, _>, McpError>>()
    };
    Ok(match transport {
        ExternalMcpTransport::Stdio { command, args, env } => ResolvedTransport::Stdio {
            command: command.clone(),
            args: args.iter().map(resolve_value).collect::<Result<_, _>>()?,
            env: resolve_map(env)?,
        },
        ExternalMcpTransport::StreamableHttp { url, headers } => {
            ResolvedTransport::StreamableHttp {
                url: url.clone(),
                headers: resolve_map(headers)?,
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

#[derive(Debug, Default)]
pub struct HyperStreamableHttpClient;

impl ExternalHttpClient for HyperStreamableHttpClient {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        Box::pin(async move {
            let uri: Uri = request.url.parse().map_err(|err| {
                McpError::InvalidArgument(format!("invalid remote MCP url: {err}"))
            })?;
            match uri.scheme_str() {
                Some("http") => {}
                Some("https") => {
                    return Err(McpError::Unsupported(
                        "https external MCP servers require a TLS-capable ExternalHttpClient"
                            .into(),
                    ));
                }
                other => {
                    return Err(McpError::InvalidArgument(format!(
                        "unsupported remote MCP scheme {other:?}"
                    )));
                }
            }
            let authority = uri.authority().ok_or_else(|| {
                McpError::InvalidArgument("remote MCP url missing authority".into())
            })?;
            let host = authority.host();
            let port = authority.port_u16().unwrap_or(80);
            let stream = TcpStream::connect((host, port))
                .await
                .map_err(|err| McpError::Internal(format!("remote MCP connect failed: {err}")))?;
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|err| {
                    McpError::Internal(format!("remote MCP HTTP handshake failed: {err}"))
                })?;
            tokio::spawn(async move {
                let _ = conn.await;
            });

            let path = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
            let mut builder = Request::builder().method(request.method).uri(path);
            let host_header = if authority.port_u16().is_some() {
                format!("{host}:{port}")
            } else {
                host.to_owned()
            };
            builder = builder
                .header(HOST, host_header)
                .header(CONNECTION, "close")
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
                    .body(Full::new(bytes).map_err(|never| match never {}).boxed())
                    .map_err(|err| {
                        McpError::Internal(format!("build remote MCP request: {err}"))
                    })?,
                None => builder
                    .body(
                        Empty::<Bytes>::new()
                            .map_err(|never| match never {})
                            .boxed(),
                    )
                    .map_err(|err| {
                        McpError::Internal(format!("build remote MCP request: {err}"))
                    })?,
            };
            let resp = sender
                .send_request(http_req)
                .await
                .map_err(|err| McpError::Internal(format!("remote MCP request failed: {err}")))?;
            let status = resp.status();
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
                    if body_bytes.len() + chunk.len() > MAX_EXTERNAL_RESPONSE_BYTES {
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
