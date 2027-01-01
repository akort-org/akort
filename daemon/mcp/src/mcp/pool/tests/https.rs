use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_proto::v1;
use axum::Router;
use axum::extract::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use http::Method;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::mcp::pool::config::ExternalPoolConfig;
use crate::mcp::pool::http_worker::StreamableHttpWorker;
use crate::mcp::pool::registry::ExternalMcpPool;
use crate::mcp::pool::transport::{
    ExternalHttpClient, ExternalHttpRequest, HyperStreamableHttpClient, resolve_transport_secrets,
};
use crate::mcp_config::{
    ConfigValue, ExternalMcpServerConfig, ExternalMcpServerSpec, ExternalMcpTransport,
};

struct TestPki {
    ca_der: Vec<u8>,
    server: Arc<tokio_rustls::rustls::ServerConfig>,
}

// rustls deprecates the ring provider constructor only for lacking post-quantum groups.
#[allow(deprecated)]
fn test_pki() -> TestPki {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &ca)
        .unwrap();
    let server = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(leaf.der().to_vec())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )
    .unwrap();
    TestPki {
        ca_der: ca.der().to_vec(),
        server: Arc::new(server),
    }
}

async fn serve_tls(app: Router, pki: &TestPki) -> String {
    use hyper_util::rt::TokioIo;
    use tower::ServiceExt;

    let acceptor = tokio_rustls::TlsAcceptor::from(pki.server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("https://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let (acceptor, app) = (acceptor.clone(), app.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = hyper::service::service_fn(move |request| {
                    app.clone().oneshot(request.map(axum::body::Body::new))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    base_url
}

#[cfg(unix)]
fn write_secret_file(dir: &std::path::Path, name: &str, content: &str, mode: u32) -> String {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    std::fs::canonicalize(&path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn mcp_app(expected_auth: &'static str) -> Router {
    Router::new().route(
        "/mcp",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth != expected_auth {
                    return (StatusCode::UNAUTHORIZED, Json(json!({}))).into_response();
                }
                let id = body.get("id").cloned();
                let result = match body.get("method").and_then(Value::as_str) {
                    Some("initialize") => json!({}),
                    Some("notifications/initialized") => {
                        return (StatusCode::OK, Json(json!({}))).into_response();
                    }
                    Some("tools/list") => json!({
                        "tools": [{
                            "name": "ping",
                            "description": "tls ping tool",
                            "inputSchema": { "type": "object", "properties": {} }
                        }]
                    }),
                    _ => json!({}),
                };
                (
                    StatusCode::OK,
                    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                )
                    .into_response()
            },
        ),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn t23_https_loopback_extra_root_untrusted_and_from_daemon() {
    const SECRET: &str = "Bearer tls-loopback-secret-token-t23";
    let dir =
        akort_daemon_mission::harness::session_store::test_support::TempDir::new("mcp-https-t23");
    let secret_path = write_secret_file(&dir.0, "token.txt", SECRET, 0o600);
    let pki = test_pki();
    let base_url = serve_tls(mcp_app(SECRET), &pki).await;

    let spec = ExternalMcpServerSpec::new(
        "tls",
        ExternalMcpTransport::StreamableHttp {
            url: format!("{base_url}/mcp"),
            headers: BTreeMap::from([(
                "authorization".to_owned(),
                ConfigValue::SecretRef(format!("file:{secret_path}")),
            )]),
        },
        "cred",
        "ws",
    );

    let trusted = ExternalMcpPool::with_config(
        ExternalPoolConfig::new().with_extra_root_der(pki.ca_der.clone()),
    );
    trusted.register_server(spec.clone()).expect("register");
    let tools = trusted
        .list_tools_for_scope(&Actor::owner(), "cred", "ws")
        .await
        .expect("trusted extra root succeeds");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "ext__tls__ping");

    let untrusted = ExternalMcpPool::new();
    untrusted.register_server(spec).expect("register");
    let mut listing = untrusted
        .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
        .await;
    assert!(listing.tools.is_empty());
    let (_, err) = listing.skipped.pop().expect("untrusted CA fails");
    assert_eq!(err.code(), "INTERNAL");
    let rendered = err.to_string();
    assert!(!rendered.contains(SECRET), "{rendered}");
    assert!(
        !rendered.contains("tls-loopback-secret-token-t23"),
        "{rendered}"
    );

    let daemon_dir = dir.0.join("daemon");
    let daemon = AkortDaemon::open(DaemonConfig::new(&daemon_dir)).expect("open daemon");
    let daemon_config = ExternalPoolConfig::from_daemon(&daemon);
    assert!(daemon_config.extra_root_der().is_empty());
    daemon.shutdown();
}

#[tokio::test]
async fn t23_redirect_is_refused_naming_status() {
    let pki = test_pki();
    let app = Router::new().route(
        "/mcp",
        post(|| async {
            (
                StatusCode::FOUND,
                [("location", "https://example.com/other")],
            )
        }),
    );
    let base_url = serve_tls(app, &pki).await;

    let client = HyperStreamableHttpClient::with_extra_root_der(std::slice::from_ref(&pki.ca_der));
    let err = client
        .send(ExternalHttpRequest {
            method: Method::POST,
            url: format!("{base_url}/mcp"),
            headers: BTreeMap::new(),
            body: None,
        })
        .await
        .expect_err("redirect must be refused");
    assert_eq!(err.code(), "INTERNAL");
    let rendered = err.to_string();
    assert!(rendered.contains("302"), "{rendered}");
    assert!(rendered.contains("redirect"), "{rendered}");

    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new().with_extra_root_der(pki.ca_der.clone()),
    );
    pool.register_server(ExternalMcpServerSpec::new(
        "redir",
        ExternalMcpTransport::StreamableHttp {
            url: format!("{base_url}/mcp"),
            headers: BTreeMap::new(),
        },
        "cred",
        "ws",
    ))
    .expect("register");
    let mut listing = pool
        .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
        .await;
    let (_, worker_err) = listing.skipped.pop().expect("worker refuses redirect");
    assert!(worker_err.to_string().contains("302"), "{worker_err}");
}

#[cfg(unix)]
#[tokio::test]
async fn t23_file_secret_mode_0644_is_refused_without_echoing_secret() {
    const SECRET: &str = "super-secret-0644-value-never-echo";
    let dir =
        akort_daemon_mission::harness::session_store::test_support::TempDir::new("mcp-mode-0644");
    let secret_path = write_secret_file(&dir.0, "readable.txt", SECRET, 0o644);
    let pool = ExternalMcpPool::new();
    let err = pool
        .register_server(ExternalMcpServerSpec::new(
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
        .expect_err("0644 secret file must be refused");
    assert_eq!(err.code(), "INVALID_ARGUMENT");
    let rendered = err.to_string();
    assert!(rendered.contains("authorization"), "{rendered}");
    assert!(rendered.contains("644"), "{rendered}");
    assert!(!rendered.contains(SECRET), "{rendered}");
}

#[tokio::test]
async fn t46_http_with_secret_header_refused_new_stored_and_loopback_without_connecting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let accept_count = connections.clone();
    let server_task = tokio::spawn(async move {
        while let Ok((_stream, _)) = listener.accept().await {
            accept_count.fetch_add(1, Ordering::AcqRel);
        }
    });

    let url = format!("http://{addr}/mcp");
    let secret_ref = "file:/nonexistent/never-read-secret";

    let proto_err = ExternalMcpServerConfig::from_proto(&v1::McpServerConfig {
        transport: Some(v1::mcp_server_config::Transport::Http(
            v1::McpHttpTransport {
                url: url.clone(),
                headers: BTreeMap::from([(
                    "authorization".to_owned(),
                    v1::ConfigValue {
                        value: Some(v1::config_value::Value::SecretRef(secret_ref.to_owned())),
                    },
                )]),
            },
        )),
        allowed_roles: Vec::new(),
        require_tool_approval: false,
    })
    .expect_err("new http server with secret header refused");
    assert_eq!(proto_err.field, "config.http.headers[authorization]");
    assert!(
        proto_err
            .reason
            .contains("use https, or remove the secret header"),
        "{proto_err}"
    );
    assert!(!proto_err.to_string().contains("never-read-secret"));

    let stored_json = format!(
        r#"{{"transport":{{"kind":"streamable_http","url":"{url}","headers":{{"authorization":{{"secret_ref":"{secret_ref}"}}}}}}}}"#
    );
    let stored_err = ExternalMcpServerConfig::parse("stored", stored_json.as_bytes())
        .expect_err("stored http server with secret header refused");
    assert_eq!(stored_err.code(), "INVALID_ARGUMENT");
    assert!(
        stored_err
            .to_string()
            .contains("use https, or remove the secret header"),
        "{stored_err}"
    );

    let transport = ExternalMcpTransport::StreamableHttp {
        url: url.clone(),
        headers: BTreeMap::from([(
            "authorization".to_owned(),
            ConfigValue::SecretRef(secret_ref.to_owned()),
        )]),
    };
    let resolve_err = resolve_transport_secrets(&transport)
        .err()
        .expect("transport refuses http+secret before resolving secret");
    assert!(
        resolve_err
            .to_string()
            .contains("use https, or remove the secret header"),
        "{resolve_err}"
    );
    assert!(
        !resolve_err.to_string().contains("never-read-secret"),
        "{resolve_err}"
    );

    let connect_err = StreamableHttpWorker::connect(
        &url,
        &BTreeMap::from([(
            "authorization".to_owned(),
            "Bearer raw-never-sent".to_owned(),
        )]),
        &ExternalPoolConfig::new(),
    )
    .await
    .err()
    .expect("worker connect refuses http with headers before connecting");
    assert!(
        connect_err
            .to_string()
            .contains("use https, or remove the secret header"),
        "{connect_err}"
    );
    assert!(
        !connect_err.to_string().contains("raw-never-sent"),
        "{connect_err}"
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        connections.load(Ordering::Acquire),
        0,
        "loopback listener must see zero connections"
    );
    server_task.abort();
}

#[tokio::test]
async fn response_size_cap_is_enforced_while_reading() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bytes_sent = Arc::new(AtomicUsize::new(0));
    let sent_counter = bytes_sent.clone();
    let server_task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 1024];
        let _ = socket.read(&mut req_buf).await;
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        if socket.write_all(head).await.is_err() {
            return;
        }
        let chunk_payload = vec![b'a'; 64 * 1024];
        let chunk_head = format!("{:x}\r\n", chunk_payload.len());
        for _ in 0..1024 {
            if socket.write_all(chunk_head.as_bytes()).await.is_err()
                || socket.write_all(&chunk_payload).await.is_err()
                || socket.write_all(b"\r\n").await.is_err()
            {
                break;
            }
            sent_counter.fetch_add(chunk_payload.len(), Ordering::AcqRel);
        }
    });

    let err = HyperStreamableHttpClient::new()
        .send(ExternalHttpRequest {
            method: Method::POST,
            url: format!("http://{addr}/mcp"),
            headers: BTreeMap::new(),
            body: None,
        })
        .await
        .expect_err("response over 16 MiB must fail while reading");
    assert_eq!(err.code(), "INTERNAL");
    assert!(err.to_string().contains("16 MiB"), "{err}");

    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    let total_sent = bytes_sent.load(Ordering::Acquire);
    assert!(
        total_sent < 32 * 1024 * 1024,
        "client must stop reading near 16 MiB cap, server sent {total_sent} bytes"
    );
}

#[test]
fn bad_secret_ref_forms_are_refused_naming_env_and_file_without_echoing_value() {
    let pool = ExternalMcpPool::new();
    for bad in [
        "raw-pasted-token",
        "env:",
        "env:1BAD",
        "env:BAD-NAME",
        "file:relative/secret",
        "file:/tmp/../etc/passwd",
        "vault:secret-id",
    ] {
        let err = pool
            .register_server(ExternalMcpServerSpec::new(
                "docs",
                ExternalMcpTransport::StreamableHttp {
                    url: "https://127.0.0.1:1/mcp".into(),
                    headers: BTreeMap::from([(
                        "x-api-key".to_owned(),
                        ConfigValue::SecretRef(bad.to_owned()),
                    )]),
                },
                "cred",
                "ws",
            ))
            .expect_err("bad secret_ref form must be refused");
        assert_eq!(err.code(), "INVALID_ARGUMENT");
        let rendered = err.to_string();
        assert!(rendered.contains("x-api-key"), "{rendered}");
        assert!(rendered.contains("env:NAME"), "{rendered}");
        assert!(rendered.contains("file:/absolute/path"), "{rendered}");
        // The hint itself says `env:NAME`.
        let echoed = rendered.replace("env:NAME", "");
        assert!(!echoed.contains(bad), "{rendered}");
    }

    let unset_err = pool
        .register_server(ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::StreamableHttp {
                url: "https://127.0.0.1:1/mcp".into(),
                headers: BTreeMap::from([(
                    "authorization".to_owned(),
                    ConfigValue::SecretRef("env:AKORT_TEST_UNSET_MCP_SECRET_N8".to_owned()),
                )]),
            },
            "cred",
            "ws",
        ))
        .expect_err("unset env var fails via kernel secret_ref::resolve");
    assert_eq!(unset_err.code(), "INVALID_ARGUMENT");
    assert!(
        unset_err.to_string().contains("authorization"),
        "{unset_err}"
    );
    assert!(unset_err.to_string().contains("is not set"), "{unset_err}");
}
