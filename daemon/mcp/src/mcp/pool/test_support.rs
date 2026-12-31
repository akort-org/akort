use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use http::Method;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::MCP_SESSION_HEADER;
use super::config::ExternalPoolConfig;
use super::registry::ExternalMcpPool;
use super::transport::{
    ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest, ExternalHttpResponse,
};
use crate::daemon::Actor;
use crate::mcp_config::{ExternalMcpServerSpec, ExternalMcpTransport};

#[derive(Default)]
pub(crate) struct FakeHttp {
    pub(crate) terminations: AtomicUsize,
    pub(crate) terminated: Notify,
}

impl ExternalHttpClient for FakeHttp {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        Box::pin(async move {
            let mut headers = BTreeMap::new();
            let mut body = Bytes::new();
            if request.method == Method::DELETE {
                self.terminations.fetch_add(1, Ordering::AcqRel);
                self.terminated.notify_one();
            } else if let Some(sent) = request.body.as_deref() {
                let sent: Value = serde_json::from_slice(sent)?;
                let result = match sent["method"].as_str() {
                    Some("initialize") => {
                        headers.insert(MCP_SESSION_HEADER.to_owned(), "session-1".to_owned());
                        Some(json!({}))
                    }
                    Some("tools/list") => Some(json!({ "tools": [] })),
                    _ => None,
                };
                if let Some(result) = result {
                    body = Bytes::from(serde_json::to_vec(
                        &json!({ "jsonrpc": "2.0", "id": sent["id"], "result": result }),
                    )?);
                }
            }
            Ok(ExternalHttpResponse {
                status: http::StatusCode::OK,
                headers,
                body,
            })
        })
    }
}

pub(crate) fn live_pool() -> (Arc<ExternalMcpPool>, Arc<FakeHttp>) {
    let fake = Arc::new(FakeHttp::default());
    let pool =
        ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
    (Arc::new(pool), fake)
}

pub(crate) async fn start_worker(pool: &ExternalMcpPool, server_key: &str) {
    pool.register_server(ExternalMcpServerSpec::new(
        server_key,
        ExternalMcpTransport::StreamableHttp {
            url: format!("http://127.0.0.1:1/{server_key}"),
            headers: BTreeMap::new(),
        },
        "cred",
        "ws",
    ))
    .expect("register");
    pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
        .await
        .expect("list tools starts the worker");
}
