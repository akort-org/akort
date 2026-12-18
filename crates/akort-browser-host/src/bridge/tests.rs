use std::sync::Mutex as StdMutex;

use serde_json::json;
use tokio::io::{AsyncReadExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::*;
use crate::protocol::{BROWSER_TOOLS, MAX_FRAME_BYTES};

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Bind(Binding),
    Unbind(String),
    Invoke(ToolCall),
}

#[derive(Default)]
struct MockDaemon {
    connected: bool,
    calls: StdMutex<Vec<Call>>,
    bind_receipt: StdMutex<Option<Result<v1::Receipt, DaemonError>>>,
    hold_invokes: bool,
    invoke_started: Notify,
    huge_results: bool,
    reverse: StdMutex<Option<ReverseEnds>>,
}

/// The daemon's ends of the reverse channel the session opened.
struct ReverseEnds {
    to_host: mpsc::Sender<ReverseEvent>,
    from_host: mpsc::UnboundedReceiver<Value>,
}

impl ReverseEnds {
    async fn send(&self, frame: Value) {
        self.to_host.send(ReverseEvent::Frame(frame)).await.unwrap();
    }

    async fn recv(&mut self) -> Option<Value> {
        tokio::time::timeout(Duration::from_secs(5), self.from_host.recv())
            .await
            .expect("frame to daemon")
    }
}

impl MockDaemon {
    fn connected() -> Self {
        Self {
            connected: true,
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn reverse_ends(&self) -> ReverseEnds {
        self.reverse
            .lock()
            .unwrap()
            .take()
            .expect("session opened the reverse channel")
    }

    fn receipt(id: &str) -> v1::Receipt {
        v1::Receipt {
            client_request_id: "0190c0de-0000-7000-8000-000000000000".into(),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: 3,
            result: Some(v1::Ref {
                kind: "tab_binding".into(),
                id: id.into(),
                revision: 1,
                environment_id: "env-1".into(),
            }),
            ..Default::default()
        }
    }
}

impl BrowserDaemonClient for MockDaemon {
    async fn check_connected(&self) -> bool {
        self.connected
    }

    async fn bind_tab(&self, binding: Binding) -> Result<v1::Receipt, DaemonError> {
        self.calls.lock().unwrap().push(Call::Bind(binding));
        self.bind_receipt
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Ok(Self::receipt("bind-1")))
    }

    async fn unbind_tab(&self, binding_id: String) -> Result<v1::Receipt, DaemonError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Unbind(binding_id.clone()));
        if binding_id == "missing" {
            return Err(DaemonError::new(
                ErrorCode::NotBound,
                "unknown binding missing",
            ));
        }
        Ok(Self::receipt(&binding_id))
    }

    async fn invoke_browser_tool(
        &self,
        call: ToolCall,
    ) -> Result<v1::BrowserToolResponse, DaemonError> {
        use v1::browser_tool_response::Outcome;
        self.calls.lock().unwrap().push(Call::Invoke(call.clone()));
        self.invoke_started.notify_one();
        if self.hold_invokes {
            std::future::pending::<()>().await;
        }
        if self.huge_results {
            return Ok(v1::BrowserToolResponse {
                call_id: call.call_id,
                outcome: Some(Outcome::ResultJson(
                    json!({"text": "x".repeat(MAX_FRAME_BYTES)}).to_string(),
                )),
                attachments: Vec::new(),
            });
        }
        let args: Value = serde_json::from_str(&call.arguments_json).unwrap();
        let outcome = match args["mode"].as_str() {
            Some("approval") => Outcome::ApprovalRequest(v1::Ref {
                kind: "owner_request".into(),
                id: "req-1".into(),
                revision: 1,
                environment_id: "env-1".into(),
            }),
            Some("error") => Outcome::Error(v1::BrowserToolError {
                code: "selector_not_found".into(),
                message: "no match".into(),
            }),
            Some("fail") => {
                return Err(DaemonError::new(
                    ErrorCode::IdentityMismatch,
                    "document changed",
                ));
            }
            _ => Outcome::ResultJson(
                json!({"ok": true, "tool": crate::protocol::tool_name(call.tool)}).to_string(),
            ),
        };
        Ok(v1::BrowserToolResponse {
            call_id: call.call_id,
            outcome: Some(outcome),
            attachments: if args["mode"] == "shot" {
                vec![v1::Attachment {
                    id: "att-1".into(),
                    media_type: "image/png".into(),
                    byte_size: 10,
                    sha256: "ab".repeat(32),
                    name: "shot.png".into(),
                    width: Some(2),
                    height: Some(3),
                    artifact: None,
                }]
            } else {
                Vec::new()
            },
        })
    }

    fn open_reverse_channel(&self) -> Option<ReverseChannel> {
        let (to_host, incoming) = mpsc::channel(8);
        let (outgoing, from_host) = mpsc::unbounded_channel();
        *self.reverse.lock().unwrap() = Some(ReverseEnds { to_host, from_host });
        Some(ReverseChannel {
            incoming,
            outgoing,
            pump: None,
        })
    }
}

struct Harness {
    reader: ReadHalf<DuplexStream>,
    writer: Option<WriteHalf<DuplexStream>>,
    session: JoinHandle<()>,
}

impl Harness {
    fn start(daemon: Arc<MockDaemon>) -> Self {
        let (client, host) = tokio::io::duplex(4 * MAX_FRAME_BYTES);
        let (host_read, host_write) = tokio::io::split(host);
        let (reader, writer) = tokio::io::split(client);
        Self {
            reader,
            writer: Some(writer),
            session: tokio::spawn(run_session(daemon, host_read, host_write)),
        }
    }

    async fn started(daemon: Arc<MockDaemon>) -> Self {
        let mut harness = Self::start(daemon);
        harness.send(&hello()).await;
        assert_eq!(harness.recv().await["type"], "hello");
        harness
    }

    async fn send_raw(&mut self, bytes: &[u8]) {
        self.writer
            .as_mut()
            .unwrap()
            .write_all(bytes)
            .await
            .unwrap();
    }

    async fn send(&mut self, message: &Value) {
        let payload = serde_json::to_vec(message).unwrap();
        self.send_raw(&crate::protocol::encode_frame(&payload).unwrap())
            .await;
    }

    async fn recv(&mut self) -> Value {
        let read = async {
            let mut header = [0u8; 4];
            self.reader.read_exact(&mut header).await.unwrap();
            let mut payload = vec![0u8; u32::from_le_bytes(header) as usize];
            self.reader.read_exact(&mut payload).await.unwrap();
            serde_json::from_slice(&payload).unwrap()
        };
        tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("host reply")
    }

    async fn expect_closed(&mut self) {
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), self.reader.read(&mut byte))
            .await
            .expect("host closes");
        assert_eq!(read.unwrap(), 0, "host closed the stream");
    }

    async fn finish(mut self) {
        let mut writer = self.writer.take().unwrap();
        let _ = writer.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), self.session)
            .await
            .expect("session ends")
            .unwrap();
    }
}

fn hello() -> Value {
    json!({"v": 1, "id": "h", "type": "hello", "extension_version": "1.2.3", "browser": "chrome"})
}

fn identity(binding_id: Option<&str>) -> Value {
    let mut binding = json!({
        "actor_id": "agent-1",
        "mission_id": "m-1",
        "profile_id": "default",
        "tab_id": "7",
        "frame_id": "0",
        "document_id": "doc-1",
        "origin": "https://example.com",
        "attachment": "akort_tab_group",
    });
    if let Some(id) = binding_id {
        binding["binding_id"] = json!(id);
    }
    binding
}

fn invoke(id: &str, tool: &str, arguments: Value) -> Value {
    json!({"v": 1, "id": id, "type": "invoke", "call_id": format!("call-{id}"), "tool": tool,
        "arguments": arguments, "binding": identity(Some("bind-1"))})
}

#[tokio::test]
async fn hello_reports_host_version_and_daemon_state() {
    for connected in [true, false] {
        let daemon = Arc::new(MockDaemon {
            connected,
            ..MockDaemon::default()
        });
        let mut host = Harness::start(daemon);
        host.send(&hello()).await;
        assert_eq!(
            host.recv().await,
            json!({"v": 1, "id": "h", "type": "hello", "host_version": env!("CARGO_PKG_VERSION"),
                "protocol_version": 1, "daemon_connected": connected})
        );
        host.finish().await;
    }
}

#[tokio::test]
async fn calls_before_hello_are_not_bound() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::start(Arc::clone(&daemon));
    host.send(&invoke("1", "navigate", json!({}))).await;
    let reply = host.recv().await;
    assert_eq!(reply["code"], "not_bound");
    assert_eq!(reply["id"], "1");
    assert_eq!(reply["binding"]["binding_id"], "bind-1");
    assert!(daemon.calls().is_empty());
    host.finish().await;
}

#[tokio::test]
async fn bind_forwards_and_echoes_daemon_binding_id() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    host.send(&json!({"v": 1, "id": "2", "type": "bind", "binding": identity(None)}))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["type"], "result");
    assert_eq!(reply["id"], "2");
    assert_eq!(reply["outcome"], "ok");
    assert_eq!(reply["binding"]["binding_id"], "bind-1");
    assert_eq!(reply["binding"]["external_origin_approval"], "not_required");
    assert_eq!(reply["receipt"]["binding_id"], "bind-1");
    assert_eq!(
        reply["receipt"]["result"],
        json!({"kind": "tab_binding", "id": "bind-1", "revision": 1, "environment_id": "env-1"})
    );
    assert_eq!(reply["receipt"]["phase"], "completed");
    let Call::Bind(sent) = &daemon.calls()[0] else {
        panic!("expected bind")
    };
    assert_eq!(sent.binding_id, None);
    assert_eq!(sent.origin, "https://example.com");
    host.finish().await;
}

#[tokio::test]
async fn bind_rejections_map_to_protocol_errors() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;

    let mut decided = identity(None);
    decided["external_origin_approval"] = json!("approved");
    host.send(&json!({"v": 1, "id": "3", "type": "bind", "binding": decided}))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["code"], "invalid_binding");
    assert!(reply.get("binding").is_none());

    let mut extra = identity(None);
    extra["url"] = json!("https://example.com/x");
    host.send(&json!({"v": 1, "id": "4", "type": "bind", "binding": extra}))
        .await;
    assert_eq!(host.recv().await["code"], "invalid_binding");

    let mut rejected = MockDaemon::receipt("");
    rejected.phase = Some(v1::ReceiptPhase::Rejected as i32);
    rejected.issue = Some(v1::Issue {
        code: Some(v1::IssueCode::PermissionDenied as i32),
        ..Default::default()
    });
    *daemon.bind_receipt.lock().unwrap() = Some(Ok(rejected));
    host.send(&json!({"v": 1, "id": "5", "type": "bind", "binding": identity(None)}))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["code"], "approval_denied");
    assert_eq!(reply["binding"]["actor_id"], "agent-1");

    *daemon.bind_receipt.lock().unwrap() = Some(Err(DaemonError::new(
        ErrorCode::DaemonUnavailable,
        "socket missing",
    )));
    host.send(&json!({"v": 1, "id": "6", "type": "bind", "binding": identity(None)}))
        .await;
    assert_eq!(host.recv().await["code"], "daemon_unavailable");

    *daemon.bind_receipt.lock().unwrap() = Some(Ok(MockDaemon::receipt("")));
    host.send(&json!({"v": 1, "id": "7", "type": "bind", "binding": identity(None)}))
        .await;
    assert_eq!(host.recv().await["code"], "internal");
    assert_eq!(daemon.calls().len(), 3);
    host.finish().await;
}

#[tokio::test]
async fn unbind_forwards_and_reports_receipts() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    host.send(&json!({"v": 1, "id": "3", "type": "unbind", "binding_id": "bind-1"}))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["outcome"], "ok");
    assert_eq!(reply["receipt"]["binding_id"], "bind-1");
    host.send(&json!({"v": 1, "id": "4", "type": "unbind", "binding_id": "missing"}))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["code"], "not_bound");
    assert_eq!(reply["id"], "4");
    assert_eq!(
        daemon.calls(),
        [
            Call::Unbind("bind-1".into()),
            Call::Unbind("missing".into())
        ]
    );
    host.finish().await;
}

#[tokio::test]
async fn invoke_covers_all_sixteen_tools() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    for (index, (name, _)) in BROWSER_TOOLS.iter().enumerate() {
        let id = index.to_string();
        host.send(&invoke(&id, name, json!({"index": index}))).await;
        let reply = host.recv().await;
        assert_eq!(reply["id"], id.as_str());
        assert_eq!(reply["outcome"], "ok", "{name}");
        assert_eq!(reply["call_id"], format!("call-{id}"));
        assert_eq!(reply["result"], json!({"ok": true, "tool": name}));
        assert_eq!(reply["binding"], identity(Some("bind-1")));
    }
    let tools: Vec<v1::BrowserTool> = daemon
        .calls()
        .into_iter()
        .map(|call| match call {
            Call::Invoke(call) => {
                assert_eq!(call.binding.id(), "bind-1");
                call.tool
            }
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let expected: Vec<v1::BrowserTool> = BROWSER_TOOLS.iter().map(|(_, tool)| *tool).collect();
    assert_eq!(tools, expected);
    host.finish().await;
}

#[tokio::test]
async fn invoke_maps_every_daemon_outcome() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;

    host.send(&invoke("a", "navigate", json!({"mode": "approval"})))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["outcome"], "approval_request");
    assert_eq!(
        reply["approval_request"],
        json!({"kind": "owner_request", "id": "req-1", "revision": 1, "environment_id": "env-1"})
    );
    assert_eq!(reply["binding"]["binding_id"], "bind-1");

    host.send(&invoke("e", "find", json!({"mode": "error"})))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["outcome"], "error");
    assert_eq!(
        reply["error"],
        json!({"code": "selector_not_found", "message": "no match"})
    );

    host.send(&invoke("f", "computer", json!({"mode": "fail"})))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["code"], "identity_mismatch");
    assert_eq!(reply["binding"]["binding_id"], "bind-1");

    host.send(&invoke("s", "screenshot", json!({"mode": "shot"})))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["attachments"][0]["media_type"], "image/png");
    assert_eq!(reply["attachments"][0]["width"], 2);

    host.send(&invoke("u", "teleport", json!({}))).await;
    let reply = host.recv().await;
    assert_eq!(reply["code"], "tool_unavailable");
    assert_eq!(reply["id"], "u");
    host.finish().await;
}

#[test]
fn invoke_reply_rejects_mismatched_or_malformed_daemon_answers() {
    let binding =
        Binding::parse(&identity(Some("b")), crate::protocol::BindingMode::Bound).unwrap();
    let response = |call_id: &str, outcome| v1::BrowserToolResponse {
        call_id: call_id.into(),
        outcome,
        attachments: Vec::new(),
    };
    use v1::browser_tool_response::Outcome;
    let other = invoke_reply(
        "1",
        "c",
        &binding,
        response("x", Some(Outcome::ResultJson("{}".into()))),
    );
    assert_eq!(other["code"], "internal");
    let garbage = invoke_reply(
        "1",
        "c",
        &binding,
        response("c", Some(Outcome::ResultJson("{".into()))),
    );
    assert_eq!(garbage["code"], "internal");
    let empty = invoke_reply("1", "c", &binding, response("", None));
    assert_eq!(empty["code"], "internal");
    let null = invoke_reply(
        "1",
        "c",
        &binding,
        response("", Some(Outcome::ResultJson("null".into()))),
    );
    assert_eq!(null["outcome"], "ok");
    assert_eq!(null["result"], Value::Null);
}

#[tokio::test]
async fn stop_aborts_in_flight_invocations_for_the_binding() {
    let daemon = Arc::new(MockDaemon {
        connected: true,
        hold_invokes: true,
        ..MockDaemon::default()
    });
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    let started = daemon.invoke_started.notified();
    host.send(&invoke("9", "navigate", json!({}))).await;
    started.await;
    host.send(&json!({"v": 1, "type": "stop", "binding": identity(Some("bind-1"))}))
        .await;
    let aborted = host.recv().await;
    assert_eq!(aborted["type"], "error");
    assert_eq!(aborted["code"], "stopped");
    assert_eq!(aborted["id"], "9");
    assert_eq!(aborted["binding"]["binding_id"], "bind-1");
    let ack = host.recv().await;
    assert_eq!(
        ack,
        json!({"v": 1, "id": null, "type": "result", "outcome": "ok", "stopped": true,
            "binding": identity(Some("bind-1"))})
    );

    host.send(&json!({"v": 1, "id": "s2", "type": "stop", "binding": identity(Some("bind-1"))}))
        .await;
    let ack = host.recv().await;
    assert_eq!(ack["id"], "s2");
    assert_eq!(ack["stopped"], true);
    host.finish().await;
}

#[tokio::test]
async fn invalidating_events_revoke_the_binding_without_replying() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    for (event, binding_id) in [
        ("tab_changed", "b-changed"),
        ("tab_closed", "b-closed"),
        ("stopped", "b-stopped"),
        ("approval_updated", "b-approval"),
    ] {
        host.send(&json!({"v": 1, "type": "event", "event": event,
            "binding": identity(Some(binding_id)), "detail": {"reason": "test"}}))
            .await;
    }
    host.send(&json!({"v": 1, "type": "event", "event": "tab_closed", "binding": identity(Some("missing"))}))
        .await;
    host.send(&json!({"v": 1, "type": "event", "event": "boom", "binding": identity(Some("x"))}))
        .await;
    assert_eq!(host.recv().await["code"], "bad_json");
    host.finish().await;
    let mut revoked: Vec<Call> = daemon.calls();
    revoked.sort_by_key(|call| format!("{call:?}"));
    assert_eq!(
        revoked,
        [
            Call::Unbind("b-changed".into()),
            Call::Unbind("b-closed".into()),
            Call::Unbind("b-stopped".into()),
            Call::Unbind("missing".into()),
        ]
    );
}

#[tokio::test]
async fn malformed_frames_are_recoverable_bad_json() {
    let mut host = Harness::started(Arc::new(MockDaemon::connected())).await;
    host.send_raw(&[0, 0, 0, 0]).await;
    assert_eq!(host.recv().await["code"], "bad_json");
    host.send_raw(&[2, 0, 0, 0, 0xff, 0xfe]).await;
    assert_eq!(host.recv().await["code"], "bad_json");
    host.send_raw(&[3, 0, 0, 0, b'{', b'{', b'}']).await;
    assert_eq!(host.recv().await["code"], "bad_json");
    host.send(&json!({"v": 1, "id": "x", "type": "unbind", "binding_id": "b", "extra": true}))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["code"], "bad_json");
    assert_eq!(reply["id"], "x");
    host.send(&json!({"v": 1, "id": "y", "type": "teleport"}))
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["code"], "unknown_type");
    assert_eq!(reply["id"], "y");
    host.send(&json!({"v": 1, "id": "r", "type": "result", "outcome": "ok", "stopped": true}))
        .await;
    host.send(&hello()).await;
    assert_eq!(host.recv().await["type"], "hello");
    host.finish().await;
}

#[tokio::test]
async fn oversized_frame_replies_and_closes() {
    let mut host = Harness::started(Arc::new(MockDaemon::connected())).await;
    host.send_raw(&(MAX_FRAME_BYTES as u32 + 1).to_le_bytes())
        .await;
    let reply = host.recv().await;
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["code"], "frame_too_large");
    host.expect_closed().await;
    host.finish().await;
}

#[tokio::test]
async fn frame_of_exactly_max_bytes_is_accepted() {
    let mut host = Harness::start(Arc::new(MockDaemon::connected()));
    let mut message = hello();
    let base = serde_json::to_vec(&message).unwrap().len();
    message["extension_version"] = json!("1".repeat(MAX_FRAME_BYTES - base + 5));
    let payload = serde_json::to_vec(&message).unwrap();
    assert_eq!(payload.len(), MAX_FRAME_BYTES);
    host.send(&message).await;
    assert_eq!(host.recv().await["type"], "hello");
    host.finish().await;
}

#[tokio::test]
async fn unsupported_version_replies_and_closes() {
    let mut host = Harness::start(Arc::new(MockDaemon::connected()));
    host.send(
        &json!({"v": 2, "id": "h", "type": "hello", "extension_version": "1", "browser": "chrome"}),
    )
    .await;
    let reply = host.recv().await;
    assert_eq!(reply["code"], "unsupported_version");
    assert_eq!(reply["id"], "h");
    host.expect_closed().await;
    host.finish().await;
}

fn daemon_invoke(id: &str, binding_id: &str) -> Value {
    json!({"v": 1, "id": id, "type": "invoke", "call_id": format!("dcall-{id}"), "tool": "read_page",
        "arguments": {"filter": "all"}, "binding": identity(Some(binding_id))})
}

#[tokio::test]
async fn daemon_invoke_reaches_the_extension_and_its_result_reaches_the_daemon() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    let mut reverse = daemon.reverse_ends();
    reverse.send(daemon_invoke("r1", "bind-1")).await;
    assert_eq!(host.recv().await, daemon_invoke("r1", "bind-1"));

    let result = json!({"v": 1, "id": "r1", "type": "result", "call_id": "dcall-r1", "outcome": "ok",
        "result": {"text": "page"}, "binding": identity(Some("bind-1"))});
    host.send(&result).await;
    assert_eq!(reverse.recv().await.unwrap(), result);

    reverse.send(daemon_invoke("r2", "bind-1")).await;
    assert_eq!(host.recv().await["id"], "r2");
    host.send(&json!({"v": 1, "id": "r2", "type": "result", "call_id": "other", "outcome": "ok", "result": 1}))
        .await;
    host.send(&json!({"v": 1, "id": "zz", "type": "result", "outcome": "ok", "result": 1}))
        .await;
    let error = json!({"v": 1, "id": "r2", "type": "error", "code": "identity_mismatch", "message": "navigated"});
    host.send(&error).await;
    assert_eq!(
        reverse.recv().await.unwrap(),
        error,
        "mismatched and unknown replies are not forwarded"
    );

    host.send(&json!({"v": 1, "id": "bad", "type": "result", "outcome": "ok"}))
        .await;
    let rejected = host.recv().await;
    assert_eq!(rejected["code"], "bad_json");
    assert_eq!(rejected["id"], "bad");

    reverse.send(json!({"v": 1, "id": "h", "type": "hello", "extension_version": "1", "browser": "chrome"})).await;
    assert_eq!(reverse.recv().await.unwrap()["code"], "unknown_type");
    reverse
        .send(json!({"v": 1, "id": "x", "type": "invoke"}))
        .await;
    let malformed = reverse.recv().await.unwrap();
    assert_eq!(malformed["code"], "bad_json");
    assert_eq!(malformed["id"], "x");
    host.finish().await;
    assert_eq!(
        reverse.recv().await,
        None,
        "reverse channel closed with the session"
    );
}

#[tokio::test]
async fn extension_stop_fails_in_flight_daemon_invokes_as_stopped() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    let mut reverse = daemon.reverse_ends();
    reverse.send(daemon_invoke("r1", "bind-1")).await;
    reverse.send(daemon_invoke("r2", "bind-other")).await;
    assert_eq!(host.recv().await["id"], "r1");
    assert_eq!(host.recv().await["id"], "r2");

    host.send(&json!({"v": 1, "id": "s", "type": "stop", "binding": identity(Some("bind-1"))}))
        .await;
    let stopped = reverse.recv().await.unwrap();
    assert_eq!(stopped["type"], "error");
    assert_eq!(stopped["code"], "stopped");
    assert_eq!(stopped["id"], "r1");
    assert_eq!(stopped["binding"]["binding_id"], "bind-1");
    let ack = host.recv().await;
    assert_eq!(ack["id"], "s");
    assert_eq!(ack["stopped"], true);

    host.send(&json!({"v": 1, "id": "r1", "type": "result", "outcome": "ok", "result": 1}))
        .await;
    let late = json!({"v": 1, "id": "r2", "type": "result", "outcome": "ok", "result": 2});
    host.send(&late).await;
    assert_eq!(
        reverse.recv().await.unwrap(),
        late,
        "the stopped call's late result is dropped"
    );

    reverse
        .send(json!({"v": 1, "type": "stop", "binding": identity(Some("bind-1"))}))
        .await;
    assert_eq!(host.recv().await["type"], "stop");
    host.finish().await;
}

#[tokio::test]
async fn extension_disconnect_fails_pending_daemon_invokes() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    let mut reverse = daemon.reverse_ends();
    reverse.send(daemon_invoke("r1", "bind-1")).await;
    assert_eq!(host.recv().await["id"], "r1");
    host.finish().await;
    let failed = reverse.recv().await.unwrap();
    assert_eq!(failed["type"], "error");
    assert_eq!(failed["id"], "r1");
    assert_eq!(failed["code"], "stopped");
    assert_eq!(reverse.recv().await, None);
}

#[tokio::test]
async fn reverse_connection_reset_unwinds_page_side_calls() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    let mut reverse = daemon.reverse_ends();
    reverse.send(daemon_invoke("r1", "bind-1")).await;
    reverse.send(daemon_invoke("r2", "bind-1")).await;
    assert_eq!(host.recv().await["id"], "r1");
    assert_eq!(host.recv().await["id"], "r2");
    reverse.to_host.send(ReverseEvent::Reset).await.unwrap();
    assert_eq!(
        host.recv().await,
        json!({"v": 1, "type": "stop", "binding": identity(Some("bind-1"))})
    );
    host.send(&json!({"v": 1, "id": "r1", "type": "result", "outcome": "ok", "result": 1}))
        .await;
    host.finish().await;
    assert_eq!(
        reverse.recv().await,
        None,
        "nothing left pending after the reset"
    );
}

#[tokio::test]
async fn disconnect_revokes_bindings_the_extension_never_unbound() {
    let daemon = Arc::new(MockDaemon::connected());
    let mut host = Harness::started(Arc::clone(&daemon)).await;
    host.send(&json!({"v": 1, "id": "b1", "type": "bind", "binding": identity(None)}))
        .await;
    assert_eq!(host.recv().await["binding"]["binding_id"], "bind-1");
    for (id, assigned) in [("b2", "bind-2"), ("b3", "bind-3")] {
        *daemon.bind_receipt.lock().unwrap() = Some(Ok(MockDaemon::receipt(assigned)));
        host.send(&json!({"v": 1, "id": id, "type": "bind", "binding": identity(None)}))
            .await;
        assert_eq!(host.recv().await["binding"]["binding_id"], assigned);
    }
    let mut rejected = MockDaemon::receipt("bind-4");
    rejected.phase = Some(v1::ReceiptPhase::Rejected as i32);
    *daemon.bind_receipt.lock().unwrap() = Some(Ok(rejected));
    host.send(&json!({"v": 1, "id": "b4", "type": "bind", "binding": identity(None)}))
        .await;
    assert_eq!(host.recv().await["type"], "error");

    host.send(&json!({"v": 1, "id": "u", "type": "unbind", "binding_id": "bind-2"}))
        .await;
    assert_eq!(host.recv().await["outcome"], "ok");
    host.send(&json!({"v": 1, "type": "event", "event": "tab_closed", "binding": identity(Some("bind-3"))}))
        .await;
    host.finish().await;

    let unbinds: Vec<String> = daemon
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Unbind(id) => Some(id),
            _ => None,
        })
        .collect();
    let mut sorted = unbinds.clone();
    sorted.sort();
    assert_eq!(sorted, ["bind-1", "bind-2", "bind-3"], "{unbinds:?}");
}

#[tokio::test]
async fn oversized_outgoing_reply_answers_frame_too_large_and_closes() {
    let daemon = Arc::new(MockDaemon {
        connected: true,
        huge_results: true,
        ..MockDaemon::default()
    });
    let mut host = Harness::started(daemon).await;
    host.send(&invoke("big", "get_page_text", json!({}))).await;
    let reply = host.recv().await;
    assert_eq!(
        reply,
        json!({"v": 1, "id": "big", "type": "error", "code": "frame_too_large",
            "message": format!("outgoing frame exceeds {MAX_FRAME_BYTES} bytes")})
    );
    host.expect_closed().await;
    tokio::time::timeout(Duration::from_secs(5), host.session)
        .await
        .expect("session ends without stdin EOF")
        .unwrap();
}
