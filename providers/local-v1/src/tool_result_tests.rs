use super::*;

#[test]
fn attachments_readable_reports_provider_limitation() {
    let adapter = LocalOpenAiV1::new(LocalV1Config::default());
    let binding = SessionBinding::fresh(akort_providers::pool::Prepared::default());
    let launch = in_process_launch("sess-1".into(), &binding);
    assert_eq!(
        adapter.attachments_readable(&launch),
        Err("this provider cannot open attachments".into())
    );
}

#[cfg(unix)]
mod unix_tool_results {
    use std::convert::Infallible;

    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;

    use super::*;
    use akort_providers::agent_endpoint::{MCP_PROTOCOL_VERSION, MCP_SESSION_HEADER};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecordedEvent {
        ToolCall(ToolCallEvent),
        ToolResult(ToolResultEvent),
        Settled(TurnOutcome),
    }

    struct EventLog {
        events: Mutex<Vec<RecordedEvent>>,
        settled_tx: tokio::sync::watch::Sender<bool>,
    }

    impl EventLog {
        fn new() -> (Arc<Self>, tokio::sync::watch::Receiver<bool>) {
            let (settled_tx, settled_rx) = tokio::sync::watch::channel(false);
            (
                Arc::new(Self {
                    events: Mutex::new(Vec::new()),
                    settled_tx,
                }),
                settled_rx,
            )
        }
    }

    impl TurnObserver for EventLog {
        fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(
            &'a self,
            _: &'a str,
            _: akort_daemon_kernel::usage::CommandSample,
        ) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_tool_call<'a>(
            &'a self,
            _: &'a str,
            _: &'a TurnAttempt,
            call: ToolCallEvent,
        ) -> Io<'a, ()> {
            self.events.lock().push(RecordedEvent::ToolCall(call));
            Box::pin(async {})
        }

        fn on_tool_result<'a>(
            &'a self,
            _: &'a str,
            _: &'a TurnAttempt,
            result: ToolResultEvent,
        ) -> Io<'a, ()> {
            self.events.lock().push(RecordedEvent::ToolResult(result));
            Box::pin(async {})
        }

        fn on_turn_settled<'a>(
            &'a self,
            _: &'a str,
            _: &'a TurnAttempt,
            outcome: TurnOutcome,
        ) -> Io<'a, ()> {
            self.events.lock().push(RecordedEvent::Settled(outcome));
            self.settled_tx.send_replace(true);
            Box::pin(async {})
        }
    }

    struct AbortTask(tokio::task::JoinHandle<()>);

    impl Drop for AbortTask {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    struct SocketFile(PathBuf);

    impl Drop for SocketFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    async fn spawn_openai_server(
        responses: Vec<Value>,
    ) -> (String, Arc<Mutex<Vec<Value>>>, AbortTask) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let queue = Arc::clone(&queue);
                let captured = Arc::clone(&captured);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: http::Request<Incoming>| {
                        let queue = Arc::clone(&queue);
                        let captured = Arc::clone(&captured);
                        async move {
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: Value = serde_json::from_slice(&bytes).unwrap();
                            captured.lock().push(parsed);
                            let reply = queue.lock().pop_front().unwrap_or_else(|| {
                                json!({
                                    "model": "test-model",
                                    "choices": [{
                                        "finish_reason": "stop",
                                        "message": { "role": "assistant", "content": "done" }
                                    }]
                                })
                            });
                            let body = Bytes::from(reply.to_string());
                            Ok::<_, Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(body))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        (format!("http://{addr}/v1"), requests, AbortTask(task))
    }

    async fn spawn_mcp_server(
        hang_entered: Option<tokio::sync::watch::Sender<bool>>,
    ) -> (SocketFile, AbortTask) {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let path = std::env::temp_dir().join(format!("aklv1-{}.sock", &id[id.len() - 10..]));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hang_entered = hang_entered.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: http::Request<Incoming>| {
                        let hang_entered = hang_entered.clone();
                        async move {
                            if req.method() == Method::DELETE {
                                return Ok::<_, Infallible>(
                                    http::Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::new()))
                                        .unwrap(),
                                );
                            }
                            let bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let body: Value = serde_json::from_slice(&bytes).unwrap();
                            let method = body["method"].as_str().unwrap_or_default();
                            let rpc_id = body.get("id").cloned();
                            let response = match method {
                                "initialize" => json!({
                                    "jsonrpc": "2.0",
                                    "id": rpc_id,
                                    "result": {
                                        "protocolVersion": MCP_PROTOCOL_VERSION,
                                        "capabilities": {},
                                    }
                                }),
                                "notifications/initialized" => {
                                    return Ok(http::Response::builder()
                                        .status(StatusCode::ACCEPTED)
                                        .body(Full::new(Bytes::new()))
                                        .unwrap());
                                }
                                "tools/list" => json!({
                                    "jsonrpc": "2.0",
                                    "id": rpc_id,
                                    "result": {
                                        "tools": [
                                            { "name": "echo", "inputSchema": { "type": "object" } },
                                            { "name": "fail", "inputSchema": { "type": "object" } },
                                            { "name": "rpc_err", "inputSchema": { "type": "object" } },
                                            { "name": "hang", "inputSchema": { "type": "object" } },
                                        ]
                                    }
                                }),
                                "tools/call" => {
                                    let name = body["params"]["name"].as_str().unwrap_or_default();
                                    let args = &body["params"]["arguments"];
                                    match name {
                                        "echo" => json!({
                                            "jsonrpc": "2.0",
                                            "id": rpc_id,
                                            "result": {
                                                "content": [{
                                                    "type": "text",
                                                    "text": format!("echo: {}", args["text"].as_str().unwrap_or(""))
                                                }]
                                            }
                                        }),
                                        "fail" => json!({
                                            "jsonrpc": "2.0",
                                            "id": rpc_id,
                                            "result": {
                                                "isError": true,
                                                "content": [{ "type": "text", "text": "boom" }]
                                            }
                                        }),
                                        "rpc_err" => json!({
                                            "jsonrpc": "2.0",
                                            "id": rpc_id,
                                            "error": { "code": -32603, "message": "denied" }
                                        }),
                                        "hang" => {
                                            if let Some(entered) = hang_entered {
                                                entered.send_replace(true);
                                            }
                                            tokio::time::sleep(Duration::from_secs(30)).await;
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": rpc_id,
                                                "result": { "content": [{ "type": "text", "text": "late" }] }
                                            })
                                        }
                                        other => json!({
                                            "jsonrpc": "2.0",
                                            "id": rpc_id,
                                            "error": { "code": -32601, "message": format!("unknown {other}") }
                                        }),
                                    }
                                }
                                other => json!({
                                    "jsonrpc": "2.0",
                                    "id": rpc_id,
                                    "error": { "code": -32601, "message": format!("unsupported {other}") }
                                }),
                            };
                            Ok(http::Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .header(MCP_SESSION_HEADER, "mcp-sess-1")
                                .body(Full::new(Bytes::from(response.to_string())))
                                .unwrap())
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        (SocketFile(path), AbortTask(task))
    }

    #[tokio::test]
    async fn t25_tool_results_report_once_per_call_for_success_failure_and_refusal() {
        let (base_url, requests, _openai) = spawn_openai_server(vec![
            json!({
                "model": "test-model",
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            { "id": "c-ok", "type": "function", "function": { "name": "echo", "arguments": "{\"text\":\"hello\"}" } },
                            { "id": "c-fail", "type": "function", "function": { "name": "fail", "arguments": "{}" } },
                            { "id": "c-rpc", "type": "function", "function": { "name": "rpc_err", "arguments": "{}" } },
                            { "id": "c-unknown", "type": "function", "function": { "name": "no_such_tool", "arguments": "{}" } },
                            { "id": "c-bad-args", "type": "function", "function": { "name": "echo", "arguments": "not-json" } }
                        ]
                    }
                }]
            }),
            json!({
                "model": "test-model",
                "choices": [{
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "finished" }
                }]
            }),
        ])
        .await;
        let (mcp_sock, _mcp) = spawn_mcp_server(None).await;
        let (log, mut settled_rx) = EventLog::new();
        let adapter = LocalOpenAiV1::new(LocalV1Config {
            base_url: Some(base_url),
            model: "test-model".into(),
            request_timeout: Duration::from_secs(5),
            ..LocalV1Config::default()
        })
        .with_observer(log.clone());
        let key = SessionKey {
            agent_id: "agent-t25".into(),
            harness_key: "local-v1".into(),
            provider_key: "openai".into(),
            account_key: "acct".into(),
        };
        let spec = LaunchSpec {
            cwd: std::env::temp_dir(),
            model: Some("test-model".into()),
            env: [
                (ENV_MCP_SOCK.to_owned(), mcp_sock.0.display().to_string()),
                (ENV_AGENT_TOKEN.to_owned(), "tok-t25".to_owned()),
            ]
            .into(),
            ..LaunchSpec::default()
        };
        let binding = SessionBinding {
            resume_attempt_id: "launch:t25".into(),
            session_gen: 1,
            session_bind_token: "bind-t25".into(),
            control_channel_uri: None,
        };
        let launch = adapter.spawn(&key, &spec, &binding).await.unwrap();
        let turn = TurnRequest {
            attempt: TurnAttempt {
                intent_key: "intent-t25".into(),
                turn_id: "turn-t25".into(),
                turn_generation: 1,
            },
            thread_id: "thread-t25".into(),
            text: "run tools".into(),
            replay: None,
        };
        adapter.deliver_turn(&launch, &turn).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), settled_rx.wait_for(|&done| done))
            .await
            .expect("turn settled within timeout")
            .unwrap();

        let events = log.events.lock().clone();
        let settled_idx = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::Settled(TurnOutcome::Completed)))
            .expect("turn settled as Completed");
        let results: Vec<ToolResultEvent> = events
            .iter()
            .filter_map(|event| match event {
                RecordedEvent::ToolResult(result) => Some(result.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            vec![
                ToolResultEvent {
                    id: "c-ok".into(),
                    succeeded: true,
                    output: "echo: hello".into(),
                },
                ToolResultEvent {
                    id: "c-fail".into(),
                    succeeded: false,
                    output: "Tool call failed: boom".into(),
                },
                ToolResultEvent {
                    id: "c-rpc".into(),
                    succeeded: false,
                    output: json!({ "error": { "code": -32603, "message": "denied" } }).to_string(),
                },
                ToolResultEvent {
                    id: "c-unknown".into(),
                    succeeded: false,
                    output: error_content(
                        "UNKNOWN_TOOL",
                        "no tool named \"no_such_tool\" is available"
                    ),
                },
                ToolResultEvent {
                    id: "c-bad-args".into(),
                    succeeded: false,
                    output: error_content(
                        "INVALID_ARGUMENTS",
                        "tool arguments must be a JSON object"
                    ),
                },
            ]
        );
        for result in &results {
            let call_idx = events
                .iter()
                .position(
                    |event| matches!(event, RecordedEvent::ToolCall(call) if call.id == result.id),
                )
                .expect("matching tool call recorded");
            let result_idx = events
                .iter()
                .position(
                    |event| matches!(event, RecordedEvent::ToolResult(r) if r.id == result.id),
                )
                .expect("matching tool result recorded");
            assert!(call_idx < result_idx && result_idx < settled_idx);
        }

        let captured = requests.lock();
        assert_eq!(captured.len(), 2);
        let tool_messages: Vec<(String, String)> = captured[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|msg| msg["role"] == "tool")
            .map(|msg| {
                (
                    msg["tool_call_id"].as_str().unwrap().to_owned(),
                    msg["content"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        let expected_messages: Vec<(String, String)> = results
            .iter()
            .map(|r| (r.id.clone(), r.output.clone()))
            .collect();
        assert_eq!(tool_messages, expected_messages);
    }

    #[tokio::test]
    async fn cancelled_tool_call_reports_no_tool_result() {
        let (base_url, _requests, _openai) = spawn_openai_server(vec![json!({
            "model": "test-model",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        { "id": "c-hang", "type": "function", "function": { "name": "hang", "arguments": "{}" } },
                        { "id": "c-after", "type": "function", "function": { "name": "echo", "arguments": "{\"text\":\"skip\"}" } }
                    ]
                }
            }]
        })])
        .await;
        let (hang_tx, mut hang_rx) = tokio::sync::watch::channel(false);
        let (mcp_sock, _mcp) = spawn_mcp_server(Some(hang_tx)).await;
        let (log, mut settled_rx) = EventLog::new();
        let adapter = LocalOpenAiV1::new(LocalV1Config {
            base_url: Some(base_url),
            model: "test-model".into(),
            request_timeout: Duration::from_secs(5),
            ..LocalV1Config::default()
        })
        .with_observer(log.clone());
        let key = SessionKey {
            agent_id: "agent-cancel".into(),
            harness_key: "local-v1".into(),
            provider_key: "openai".into(),
            account_key: "acct".into(),
        };
        let spec = LaunchSpec {
            cwd: std::env::temp_dir(),
            model: Some("test-model".into()),
            env: [
                (ENV_MCP_SOCK.to_owned(), mcp_sock.0.display().to_string()),
                (ENV_AGENT_TOKEN.to_owned(), "tok-cancel".to_owned()),
            ]
            .into(),
            ..LaunchSpec::default()
        };
        let binding = SessionBinding {
            resume_attempt_id: "launch:cancel".into(),
            session_gen: 1,
            session_bind_token: "bind-cancel".into(),
            control_channel_uri: None,
        };
        let launch = adapter.spawn(&key, &spec, &binding).await.unwrap();
        let attempt = TurnAttempt {
            intent_key: "intent-cancel".into(),
            turn_id: "turn-cancel".into(),
            turn_generation: 1,
        };
        let turn = TurnRequest {
            attempt: attempt.clone(),
            thread_id: "thread-cancel".into(),
            text: "start hanging tool".into(),
            replay: None,
        };
        adapter.deliver_turn(&launch, &turn).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), hang_rx.wait_for(|&entered| entered))
            .await
            .expect("hang tool started")
            .unwrap();
        adapter.cancel_turn(&launch, &attempt).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), settled_rx.wait_for(|&done| done))
            .await
            .expect("cancelled turn settled")
            .unwrap();

        let events = log.events.lock().clone();
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, RecordedEvent::ToolResult(_))),
            "cancelled calls must report no tool result: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RecordedEvent::Settled(TurnOutcome::Cancelled))),
            "turn must settle as Cancelled: {events:?}"
        );
    }
}
