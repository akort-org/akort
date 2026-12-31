use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::Method;
use serde_json::{Value, json};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::pool::MCP_SESSION_HEADER;
use crate::mcp::pool::config::ExternalPoolConfig;
use crate::mcp::pool::registry::ExternalMcpPool;
use crate::mcp::pool::transport::{
    ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest, ExternalHttpResponse,
};
use crate::mcp_config::{ExternalMcpServerSpec, ExternalMcpTransport};

#[derive(Default)]
struct HangingDeleteHttp;

impl ExternalHttpClient for HangingDeleteHttp {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        Box::pin(async move {
            if request.method == Method::DELETE {
                std::future::pending::<()>().await;
            }
            let mut headers = BTreeMap::new();
            let mut body = Bytes::new();
            if let Some(sent) = request.body.as_deref() {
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

#[tokio::test]
async fn shutdown_terminates_stalled_http_backends_concurrently_by_one_deadline() {
    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new().with_http_client(Arc::new(HangingDeleteHttp)),
    );
    for server_key in ["one", "two", "three", "four"] {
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
    }
    pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
        .await
        .expect("all backends connect");
    assert_eq!(pool.active_pool_keys().len(), 4);

    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    pool.shutdown(deadline).await;
    assert!(
        tokio::time::Instant::now() < deadline + Duration::from_millis(100),
        "stalled session DELETEs share one deadline instead of stacking per backend"
    );
    assert!(pool.active_pool_keys().is_empty());
}

const STALL_AFTER_INIT: &str =
    r#"echo $$ > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; exec sleep 1000"#;
const STALL_AFTER_LIST: &str = r#"echo $$ > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]}}\n'; read l; echo received > "$2"; exec sleep 1000"#;

fn stalled_spec(script: &str, pid_file: &Path, received_fifo: &Path) -> ExternalMcpServerSpec {
    ExternalMcpServerSpec::new(
        "stall",
        ExternalMcpTransport::Stdio {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                pid_file.display().to_string().into(),
                received_fifo.display().to_string().into(),
            ],
            env: BTreeMap::new(),
        },
        "cred",
        "ws",
    )
}

fn worker_pid_from(pid_file: &Path) -> u32 {
    std::fs::read_to_string(pid_file)
        .expect("worker wrote its pid")
        .trim()
        .parse()
        .expect("pid")
}

fn process_gone(pid: u32) -> bool {
    !Path::new(&format!("/proc/{pid}")).exists()
}

#[tokio::test]
async fn stalled_stdio_worker_rpc_times_out_within_bound_and_is_killed() {
    let dir = akort_daemon_mission::harness::session_store::test_support::TempDir::new(
        "mcp-stall-timeout",
    );
    let pid_file = dir.0.join("worker.pid");
    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new().with_rpc_timeout(Duration::from_millis(300)),
    );
    pool.register_server(stalled_spec(
        STALL_AFTER_INIT,
        &pid_file,
        &dir.0.join("unused"),
    ))
    .expect("register");

    let started = tokio::time::Instant::now();
    let (_, err) = pool
        .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
        .await
        .skipped
        .pop()
        .expect("a worker that stops reading must time out");
    assert_eq!(err.code(), "INTERNAL");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(process_gone(worker_pid_from(&pid_file)));
}

#[tokio::test]
async fn shutdown_cancels_in_flight_call_and_reaps_stalled_worker_by_deadline() {
    let dir = akort_daemon_mission::harness::session_store::test_support::TempDir::new(
        "mcp-stall-shutdown",
    );
    let pid_file = dir.0.join("worker.pid");
    let received_fifo = dir.0.join("received.fifo");
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(&received_fifo)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo.success());
    let daemon = AkortDaemon::open(crate::daemon::DaemonConfig::new(dir.0.join("daemon")))
        .expect("open daemon");
    let pool = Arc::new(ExternalMcpPool::new());
    pool.register_server(stalled_spec(STALL_AFTER_LIST, &pid_file, &received_fifo))
        .expect("register");
    pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
        .await
        .expect("handshake and tools/list succeed");
    let pid = worker_pid_from(&pid_file);

    let call = tokio::spawn({
        let pool = pool.clone();
        let daemon = daemon.clone();
        async move {
            pool.call_tool_for_scope(
                &daemon,
                &Actor::owner(),
                "cred",
                "ws",
                "ext__stall__lookup",
                json!({}),
            )
            .await
        }
    });
    let received = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::fs::read_to_string(&received_fifo),
    )
    .await
    .expect("stalled worker received tools/call")
    .expect("read fifo");
    assert_eq!(received.trim(), "received");
    assert!(
        !call.is_finished(),
        "call must be blocked awaiting the stalled worker"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    assert_eq!(pool.shutdown(deadline).await, 1);
    assert!(tokio::time::Instant::now() <= deadline);
    assert!(process_gone(pid));
    let err = tokio::time::timeout(Duration::from_secs(1), call)
        .await
        .expect("in-flight call returns promptly")
        .expect("join")
        .expect_err("in-flight call is cancelled");
    assert_eq!(err.code(), "GATE_BLOCKED");

    assert!(pool.is_shutting_down());
    let (_, rejected) = pool
        .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
        .await
        .skipped
        .pop()
        .expect("admissions are rejected after shutdown");
    assert_eq!(rejected.code(), "GATE_BLOCKED");
    daemon.shutdown();
}
