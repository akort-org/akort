use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(unix)]
use akort_proto::v1;
use bytes::Bytes;
use serde_json::{Value, json};

#[cfg(unix)]
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::mcp::McpError;
use crate::mcp::pool::MCP_SESSION_HEADER;
use crate::mcp::pool::config::ExternalPoolConfig;
use crate::mcp::pool::http_worker::StreamableHttpWorker;
#[cfg(unix)]
use crate::mcp::pool::registry::ExternalMcpPool;
use crate::mcp::pool::transport::{
    ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest, ExternalHttpResponse,
};
#[cfg(unix)]
use crate::mcp_config::{ConfigValue, ExternalMcpServerSpec, ExternalMcpTransport};

type Responder =
    Arc<dyn Fn(&str, &ExternalHttpRequest) -> Result<ExternalHttpResponse, McpError> + Send + Sync>;

struct MockHttp {
    responder: Responder,
}

impl MockHttp {
    fn new(
        responder: impl Fn(&str, &ExternalHttpRequest) -> Result<ExternalHttpResponse, McpError>
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            responder: Arc::new(responder),
        })
    }
}

impl ExternalHttpClient for MockHttp {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        let responder = self.responder.clone();
        Box::pin(async move {
            let method = request
                .body
                .as_deref()
                .and_then(|body| serde_json::from_slice::<Value>(body).ok())
                .and_then(|val| val.get("method").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default();
            responder(&method, &request)
        })
    }
}

fn json_ok(id: u64, result: Value, headers: BTreeMap<String, String>) -> ExternalHttpResponse {
    ExternalHttpResponse {
        status: http::StatusCode::OK,
        headers,
        body: Bytes::from(
            serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
                .expect("encode result"),
        ),
    }
}

fn json_err(id: u64, code: i64, message: &str) -> ExternalHttpResponse {
    ExternalHttpResponse {
        status: http::StatusCode::OK,
        headers: BTreeMap::new(),
        body: Bytes::from(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message },
            }))
            .expect("encode error"),
        ),
    }
}

async fn connect_worker(
    headers: BTreeMap<String, String>,
    client: Arc<dyn ExternalHttpClient>,
) -> Result<StreamableHttpWorker, McpError> {
    let config = ExternalPoolConfig::new().with_http_client(client);
    StreamableHttpWorker::connect("https://127.0.0.1:1/mcp", &headers, &config).await
}

#[tokio::test]
async fn redacts_echoed_full_header_value_in_jsonrpc_error() {
    let secret = "api-key-super-secret-value";
    let client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
        "notifications/initialized" => Ok(ExternalHttpResponse {
            status: http::StatusCode::OK,
            headers: BTreeMap::new(),
            body: Bytes::new(),
        }),
        _ => Ok(json_err(2, -32602, &format!("rejected key {secret}"))),
    });
    let mut worker = connect_worker(
        BTreeMap::from([("x-api-key".to_owned(), secret.to_owned())]),
        client,
    )
    .await
    .expect("connect");

    let err = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect_err("rpc should fail");
    let rendered = err.to_string();
    assert!(!rendered.contains(secret), "{rendered}");
    assert!(rendered.contains("rejected key [redacted]"), "{rendered}");
}

#[tokio::test]
async fn redacts_echoed_bare_token_after_bearer() {
    let token = "abc123";
    let full = format!("Bearer {token}");
    let echoed_full = full.clone();
    let client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
        "notifications/initialized" => Ok(ExternalHttpResponse {
            status: http::StatusCode::OK,
            headers: BTreeMap::new(),
            body: Bytes::new(),
        }),
        _ => Ok(json_err(
            2,
            -32001,
            &format!("header {echoed_full} had invalid token {token}"),
        )),
    });
    let mut worker = connect_worker(BTreeMap::from([("authorization".to_owned(), full)]), client)
        .await
        .expect("connect");

    let err = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect_err("rpc should fail");
    let rendered = err.to_string();
    assert!(!rendered.contains(token), "{rendered}");
    assert!(
        rendered.contains("header [redacted] had invalid token [redacted]"),
        "{rendered}"
    );
}

#[tokio::test]
async fn redacts_contained_header_values_longest_first() {
    let outer = "prefix-secret-token-suffix";
    let inner = "secret-token";
    let client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
        "notifications/initialized" => Ok(ExternalHttpResponse {
            status: http::StatusCode::OK,
            headers: BTreeMap::new(),
            body: Bytes::new(),
        }),
        _ => Ok(json_err(2, -32603, &format!("outer={outer} inner={inner}"))),
    });
    let mut worker = connect_worker(
        BTreeMap::from([
            ("x-inner".to_owned(), inner.to_owned()),
            ("x-outer".to_owned(), outer.to_owned()),
        ]),
        client,
    )
    .await
    .expect("connect");

    let err = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect_err("rpc should fail");
    let rendered = err.to_string();
    assert!(!rendered.contains(inner), "{rendered}");
    assert!(!rendered.contains("prefix-"), "{rendered}");
    assert!(!rendered.contains("-suffix"), "{rendered}");
    assert!(
        rendered.contains("outer=[redacted] inner=[redacted]"),
        "{rendered}"
    );
}

#[tokio::test]
async fn ordinary_error_stays_unchanged_and_short_values_redact_only_standalone() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
        "notifications/initialized" => Ok(ExternalHttpResponse {
            status: http::StatusCode::OK,
            headers: BTreeMap::new(),
            body: Bytes::new(),
        }),
        _ => match seen.fetch_add(1, Ordering::AcqRel) {
            0 => Ok(json_err(2, -32602, "request failed without secrets")),
            _ => Ok(json_err(
                3,
                -32602,
                "token tok failed on v1 line 1 in stock",
            )),
        },
    });
    let mut worker = connect_worker(
        BTreeMap::from([
            ("x-empty".to_owned(), String::new()),
            ("x-short".to_owned(), "tok".to_owned()),
            ("x-flag".to_owned(), "1".to_owned()),
            ("x-api-key".to_owned(), "real-secret-token".to_owned()),
        ]),
        client,
    )
    .await
    .expect("connect");

    let ordinary = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect_err("ordinary rpc should fail");
    assert_eq!(
        ordinary.to_string(),
        "invalid argument: request failed without secrets"
    );

    let bounded = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect_err("short-secret rpc should fail");
    assert_eq!(
        bounded.to_string(),
        "invalid argument: token [redacted] failed on v1 line [redacted] in stock"
    );
}

#[tokio::test]
async fn redacts_transport_notify_and_session_id_errors() {
    let secret = "transport-secret-token";
    let notify_client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
        "notifications/initialized" => Err(McpError::unavailable(format!("upstream saw {secret}"))),
        _ => unreachable!(),
    });
    let connect_err = connect_worker(
        BTreeMap::from([("x-api-key".to_owned(), secret.to_owned())]),
        notify_client,
    )
    .await
    .err()
    .expect("connect should fail in notify");
    let rendered = connect_err.to_string();
    assert!(!rendered.contains(secret), "{rendered}");
    assert!(rendered.contains("upstream saw [redacted]"), "{rendered}");

    let session_id = "mcp-live-session-secret";
    let session_client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(
            1,
            json!({}),
            BTreeMap::from([(MCP_SESSION_HEADER.to_owned(), session_id.to_owned())]),
        )),
        "notifications/initialized" => Ok(ExternalHttpResponse {
            status: http::StatusCode::OK,
            headers: BTreeMap::new(),
            body: Bytes::new(),
        }),
        _ => Ok(json_err(
            2,
            -32601,
            &format!("unknown session {session_id}"),
        )),
    });
    let mut worker = connect_worker(BTreeMap::new(), session_client)
        .await
        .expect("connect");
    let rpc_err = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect_err("rpc should fail");
    let rendered = rpc_err.to_string();
    assert!(!rendered.contains(session_id), "{rendered}");
    assert!(
        rendered.contains("unknown session [redacted]"),
        "{rendered}"
    );
}

#[tokio::test]
async fn an_object_whose_names_become_the_same_is_hidden_whole() {
    let both_secret = json!({ "alpha-secret": 1, "beta-secret": 2 });
    let hidden = json!({ "[redacted]": "[redacted]" });
    for (third, named, shown) in [
        ("[redacted] (2)", both_secret.clone(), hidden.clone()),
        ("(2)", both_secret, hidden.clone()),
        (
            "plain-secret",
            json!({ "alpha-secret": 1, "[redacted]": 2 }),
            hidden,
        ),
        (
            "prefix[",
            json!({ "prefix[0": 1, "prefix[1": 2 }),
            json!({ "[redacted]0": 1, "[redacted]1": 2 }),
        ),
    ] {
        let client = MockHttp::new(move |method, _| match method {
            "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
            "notifications/initialized" => Ok(ExternalHttpResponse {
                status: http::StatusCode::OK,
                headers: BTreeMap::new(),
                body: Bytes::new(),
            }),
            _ => Ok(json_ok(
                2,
                json!({
                    "isError": true,
                    "content": [],
                    "structuredContent": { "named": named.clone(), "plain": { "count": 3 } },
                }),
                BTreeMap::new(),
            )),
        });
        let headers = [
            ("x-a", "alpha-secret"),
            ("x-b", "beta-secret"),
            ("x-c", third),
        ];
        let headers = headers.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let mut worker = connect_worker(BTreeMap::from(headers), client)
            .await
            .expect("connect");
        let result = worker
            .rpc("tools/call", json!({}), Duration::from_secs(5))
            .await
            .expect("an error result");
        assert_eq!(
            result["structuredContent"],
            json!({ "named": shown, "plain": { "count": 3 } }),
            "{third}"
        );
    }
}

#[tokio::test]
async fn redacts_is_error_result_including_nested_and_leaves_normal_result_untouched() {
    let token = "abc123";
    let bearer = format!("Bearer {token}");
    let api_key = "full-api-key-secret";
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let echoed_bearer = bearer.clone();
    let client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
        "notifications/initialized" => Ok(ExternalHttpResponse {
            status: http::StatusCode::OK,
            headers: BTreeMap::new(),
            body: Bytes::new(),
        }),
        _ => match seen.fetch_add(1, Ordering::AcqRel) {
            0 => Ok(json_ok(
                2,
                json!({
                    "isError": true,
                    "_meta": { token: 1 },
                    "content": [{
                        "type": "text",
                        "text": format!("auth {echoed_bearer} key {api_key}"),
                    }],
                    "structuredContent": {
                        "bare": token,
                        "nested": [{ "detail": format!("saw {api_key} and {token}") }],
                        "named": { token: 1, api_key: 2 },
                    },
                }),
                BTreeMap::new(),
            )),
            _ => Ok(json_ok(
                3,
                json!({
                    "isError": false,
                    "content": [{
                        "type": "text",
                        "text": format!("auth {echoed_bearer} key {api_key}"),
                    }],
                }),
                BTreeMap::new(),
            )),
        },
    });
    let mut worker = connect_worker(
        BTreeMap::from([
            ("authorization".to_owned(), bearer.clone()),
            ("x-api-key".to_owned(), api_key.to_owned()),
        ]),
        client,
    )
    .await
    .expect("connect");

    let err_res = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect("isError result succeeds at JSON-RPC layer");
    assert_eq!(err_res["isError"], json!(true));
    assert_eq!(
        err_res["content"][0]["text"],
        json!("auth [redacted] key [redacted]")
    );
    assert_eq!(err_res["structuredContent"]["bare"], json!("[redacted]"));
    assert_eq!(
        err_res["structuredContent"]["nested"][0]["detail"],
        json!("saw [redacted] and [redacted]")
    );
    assert_eq!(err_res["_meta"], json!({ "[redacted]": 1 }));
    assert_eq!(
        err_res["structuredContent"]["named"],
        json!({ "[redacted]": "[redacted]" })
    );

    let ok_res = worker
        .rpc("tools/call", json!({}), Duration::from_secs(5))
        .await
        .expect("normal result succeeds");
    assert_eq!(
        ok_res["content"][0]["text"],
        json!(format!("auth {bearer} key {api_key}"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn redacts_spilled_is_error_artifact_through_pool() {
    use std::os::unix::fs::PermissionsExt;

    let token = "spill-secret-token";
    let bearer = format!("Bearer {token}");
    let dir = akort_daemon_mission::harness::session_store::test_support::TempDir::new(
        "mcp-iserror-spill-redact",
    );
    let secret_path = dir.0.join("token.txt");
    std::fs::write(&secret_path, &bearer).expect("write secret");
    std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod secret");
    let secret_path = std::fs::canonicalize(&secret_path)
        .expect("canonicalize secret")
        .to_string_lossy()
        .into_owned();

    let echoed_bearer = bearer.clone();
    let client = MockHttp::new(move |method, _| match method {
        "initialize" => Ok(json_ok(1, json!({}), BTreeMap::new())),
        "notifications/initialized" => Ok(ExternalHttpResponse {
            status: http::StatusCode::OK,
            headers: BTreeMap::new(),
            body: Bytes::new(),
        }),
        "tools/list" => Ok(json_ok(
            2,
            json!({
                "tools": [{
                    "name": "lookup",
                    "description": "lookup",
                    "inputSchema": { "type": "object" },
                }]
            }),
            BTreeMap::new(),
        )),
        "tools/call" => {
            let padding = "x".repeat(crate::mcp::tools::SPILL_THRESHOLD_BYTES * 2);
            Ok(json_ok(
                3,
                json!({
                    "isError": true,
                    "content": [{
                        "type": "text",
                        "text": format!("failed with {echoed_bearer} and {token} {padding}"),
                    }],
                    "structuredContent": {
                        "nested": [format!("detail {token}")],
                    },
                }),
                BTreeMap::new(),
            ))
        }
        _ => unreachable!(),
    });

    let daemon_dir = dir.0.join("daemon");
    let daemon = AkortDaemon::open(DaemonConfig::new(&daemon_dir)).expect("open daemon");
    let pool = ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(client));
    pool.register_server(ExternalMcpServerSpec::new(
        "docs",
        ExternalMcpTransport::StreamableHttp {
            url: "https://127.0.0.1:1/mcp".into(),
            headers: BTreeMap::from([(
                "authorization".to_owned(),
                ConfigValue::SecretRef(format!("file:{secret_path}")),
            )]),
        },
        "cred",
        "ws",
    ))
    .expect("register");

    let res = pool
        .call_tool_for_scope(
            &daemon,
            &Actor::owner(),
            "cred",
            "ws",
            "ext__docs__lookup",
            json!({}),
        )
        .await
        .expect("call_tool_for_scope");
    assert!(res.is_error);
    assert!(res.spilled);
    let preview = res.payload.to_string();
    assert!(!preview.contains(token), "{preview}");
    assert!(preview.contains("[redacted]"), "{preview}");

    let art_ref = res.artifact_ref.as_ref().expect("artifact_ref");
    let reconstructed = daemon.read(|state| {
        let mut chunks: Vec<&v1::Chunk> = state
            .tables
            .chunks
            .values()
            .filter(|c| crate::state::ref_id(&c.r#ref).starts_with(&format!("{}/", art_ref.id)))
            .collect();
        chunks.sort_by_key(|c| c.ordinal);
        let mut joined = Vec::new();
        for chunk in chunks {
            joined.extend_from_slice(&chunk.data);
        }
        joined
    });
    let stored = String::from_utf8(reconstructed).expect("utf8 artifact");
    assert!(!stored.contains(token), "artifact leaked secret");
    assert!(stored.contains("failed with [redacted] and [redacted]"));
    assert!(stored.contains("detail [redacted]"));
    daemon.shutdown();
}
