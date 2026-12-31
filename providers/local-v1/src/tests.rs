use super::*;

#[test]
fn sse_decoder_handles_split_chunks_crlf_and_multiline_data() {
    let mut sse = SseDecoder::default();
    assert!(sse.push(b"data: {\"a\"").is_empty());
    assert_eq!(sse.push(b":1}\r\n\r\n: ping\n"), vec!["{\"a\":1}"]);
    assert_eq!(
        sse.push(b"event: x\ndata: one\ndata:two\n\ndata: [DONE]\n\n"),
        vec!["one\ntwo", "[DONE]"]
    );
}

#[test]
fn turn_stream_assembles_interleaved_tool_calls_by_index() {
    let mut stream = TurnStream::default();
    for payload in [
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"read","arguments":"{\"p"}},{"index":1,"id":"c1","function":{"name":"write","arguments":""}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{\"q\":2}"}},{"index":0,"function":{"arguments":"\":1}"}}]}}]}"#,
    ] {
        assert_eq!(stream.apply(payload), (None, false));
    }
    assert_eq!(
        stream.apply(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
        (None, true)
    );
    let events = stream.tool_call_events("t").unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| (e.id.as_str(), e.name.as_str(), e.arguments_json.as_str()))
            .collect::<Vec<_>>(),
        vec![("c0", "read", "{\"p\":1}"), ("c1", "write", "{\"q\":2}")]
    );
}

#[test]
fn call_usage_reports_the_executed_model_never_the_requested_one() {
    let mut reported = TurnStream::default();
    reported.apply(
        r#"{"model":"other-model","choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
    );
    reported.apply(
        r#"{"model":"other-model","choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#,
    );
    let call = reported
        .call_usages("intent-1")
        .pop()
        .expect("usage reported");
    assert_eq!(
        (call.call_key.as_str(), call.model_key.as_str()),
        ("intent-1", "other-model")
    );
    assert_eq!((call.uncached_input_tokens, call.output_tokens), (7, 3));

    let mut model_only = TurnStream::default();
    model_only.apply(r#"{"model":"other-model","choices":[{"delta":{},"finish_reason":"stop"}]}"#);
    assert_eq!(
        model_only
            .call_usages("intent-1")
            .pop()
            .map(|call| call.model_key),
        Some("other-model".to_owned()),
        "a reported model is evidence even without usage"
    );

    let mut unreported = TurnStream::default();
    unreported.apply(r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#);
    assert_eq!(
        unreported
            .call_usages("intent-1")
            .pop()
            .map(|call| call.model_key),
        Some(String::new()),
        "an omitted model is reported empty, never as the requested model"
    );
    assert!(TurnStream::default().call_usages("intent-1").is_empty());
}

#[derive(Default)]
struct UsageLog(Mutex<Vec<UsageSample>>);

impl TurnObserver for UsageLog {
    fn on_usage<'a>(
        &'a self,
        _agent_id: &'a str,
        sample: UsageSample,
    ) -> akort_daemon_kernel::Io<'a, ()> {
        self.0.lock().push(sample);
        Box::pin(async {})
    }

    fn on_file_edit<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: u64,
    ) -> akort_daemon_kernel::Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(
        &'a self,
        _: &'a str,
        _: akort_daemon_kernel::usage::CommandSample,
    ) -> akort_daemon_kernel::Io<'a, ()> {
        Box::pin(async {})
    }
}

#[tokio::test]
async fn f560_a_final_chunk_never_erases_an_earlier_substituted_model() {
    let mut stream = TurnStream::default();
    stream.apply(r#"{"model":"substituted-model","choices":[{"delta":{"content":"a"}}]}"#);
    stream.apply(r#"{"model":"authorized-model","choices":[{"delta":{"content":"b"},"finish_reason":"stop"}]}"#);
    stream.apply(r#"{"model":"authorized-model","choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#);
    let key = SessionKey {
        agent_id: "a1".into(),
        harness_key: "local-v1".into(),
        provider_key: "local".into(),
        account_key: "acct".into(),
    };
    let log = Arc::new(UsageLog::default());
    let (_cancel, cancel) = oneshot::channel();
    let (done_tx, _done_rx) = tokio::sync::watch::channel(false);
    let task = TurnTask {
        session: Session::new(&key, SampleSession::default(), String::new(), None, None),
        observer: Some(log.clone()),
        attempt: TurnAttempt {
            intent_key: "intent-1".into(),
            turn_id: "t1".into(),
            turn_generation: 1,
        },
        identity: SampleSession::default(),
        response: None,
        idle_timeout: Duration::from_secs(1),
        cancel,
        cancelled: false,
        tool_loop: None,
        _done: TurnDoneGuard(done_tx),
    };
    task.settle(stream, Vec::new(), TurnOutcome::Completed, None)
        .await;
    let calls: Vec<_> = log
        .0
        .lock()
        .iter()
        .filter_map(|sample| sample.call.clone())
        .map(|call| (call.call_key, call.model_key, call.output_tokens))
        .collect();
    assert_eq!(
        calls,
        vec![
            (
                "intent-1#model-1".to_owned(),
                "authorized-model".to_owned(),
                0
            ),
            ("intent-1".to_owned(), "substituted-model".to_owned(), 3),
        ],
        "both reported models reach on_attempt_usage"
    );
}

#[test]
fn mcp_tool_names_map_bijectively_onto_openai_function_names() {
    let long = format!("ext__{}", "x".repeat(80));
    let listed: Vec<Value> = [
        "akort.stage_update",
        "akort__stage_update",
        "akort.browser",
        "ext__srv__tool:v1",
        long.as_str(),
        "akort.browser",
    ]
    .iter()
    .map(|name| json!({ "name": name, "inputSchema": { "type": "object" } }))
    .chain([json!({ "description": "nameless" })])
    .collect();
    let tools = mcp_client::Toolset::new(&listed);
    let names: Vec<&str> = tools
        .openai
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names.len(),
        5,
        "duplicates and nameless tools are dropped: {names:?}"
    );
    for name in &names {
        assert!(
            (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "{name}"
        );
    }
    let mapped: std::collections::BTreeSet<&str> = names
        .iter()
        .map(|name| tools.mcp_name(name).unwrap())
        .collect();
    assert_eq!(
        mapped.len(),
        5,
        "every function name maps back to a distinct tool"
    );
    assert_eq!(
        tools.mcp_name("akort__stage_update"),
        Some("akort.stage_update")
    );
    assert_eq!(tools.mcp_name("akort__browser"), Some("akort.browser"));
    assert_eq!(
        tools.mcp_name("ext__srv__tool_v1"),
        Some("ext__srv__tool:v1")
    );
    let suffixed = names
        .iter()
        .find(|name| tools.mcp_name(name) == Some("akort__stage_update"))
        .unwrap();
    assert!(suffixed.starts_with("akort__stage_update-"), "{suffixed}");
    let truncated = names
        .iter()
        .find(|name| tools.mcp_name(name) == Some(long.as_str()))
        .unwrap();
    assert_eq!(truncated.len(), 64);
    assert_eq!(
        mcp_client::Toolset::new(&listed).openai,
        tools.openai,
        "deterministic"
    );
}

#[test]
fn a_non_streaming_completion_folds_like_its_stream() {
    let mut stream = TurnStream::default();
    let chunk = completion_as_chunk(json!({
        "model": "m",
        "choices": [{ "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": "thinking",
            "tool_calls": [
                { "id": "a", "type": "function", "function": { "name": "f", "arguments": "{}" } },
                { "id": "b", "type": "function", "function": { "name": "g", "arguments": "{\"x\":1}" } }
            ]
        }}],
        "usage": { "prompt_tokens": 3, "completion_tokens": 1 }
    }));
    assert_eq!(
        stream.apply(&chunk.to_string()),
        (Some("thinking".into()), true)
    );
    let events = stream.tool_call_events("t").unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| (e.id.as_str(), e.name.as_str()))
            .collect::<Vec<_>>(),
        vec![("a", "f"), ("b", "g")]
    );
    stream.next_round();
    stream.apply(
        &completion_as_chunk(json!({
            "choices": [{ "message": { "content": "done" } }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 2 }
        }))
        .to_string(),
    );
    assert!(stream.finished, "a missing finish_reason reads as stop");
    let total = stream.total_usage().unwrap();
    assert_eq!(
        (total.prompt, total.completion),
        (8, 3),
        "usage sums across rounds"
    );
    let latest = stream.latest_usage.unwrap();
    assert_eq!(
        (latest.prompt, latest.completion),
        (5, 2),
        "context is the last round's usage, not the sum"
    );
}

#[test]
fn nameless_tool_call_and_stream_errors_fail() {
    let mut stream = TurnStream::default();
    stream.apply(
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}"#,
    );
    assert!(stream.tool_call_events("t").is_err());
    stream.apply(r#"{"error":{"message":"overloaded"}}"#);
    assert_eq!(stream.error.as_deref(), Some("provider stream error"));
}

#[test]
fn status_classification_separates_transient_from_permanent() {
    let class = classify_status;
    assert!(matches!(
        class(StatusCode::TOO_MANY_REQUESTS),
        PoolError::Launch(_)
    ));
    assert!(matches!(
        class(StatusCode::REQUEST_TIMEOUT),
        PoolError::Launch(_)
    ));
    assert!(matches!(
        class(StatusCode::BAD_GATEWAY),
        PoolError::Launch(_)
    ));
    assert!(matches!(
        class(StatusCode::UNAUTHORIZED),
        PoolError::TurnRejected(_)
    ));
    assert!(matches!(
        class(StatusCode::NOT_FOUND),
        PoolError::TurnRejected(_)
    ));
}

#[test]
fn retry_after_keeps_absent_apart_from_unusable() {
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let header = |value: &str| {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_str(value).unwrap(),
        );
        retry_after_ms(&headers, now)
    };
    assert_eq!(retry_after_ms(&http::HeaderMap::new(), now), None);
    assert_eq!(header("30"), Some(30_000));
    assert_eq!(
        header("Fri, 15 Jan 2027 08:00:20 GMT"),
        Some(20_000),
        "an HTTP-date is a wait too"
    );
    for unusable in ["18446744073709551616", "soon", "-5", ""] {
        assert_eq!(
            header(unusable),
            Some(UNUSABLE_RETRY_AFTER_MS),
            "{unusable:?}"
        );
    }
}

#[test]
fn api_key_never_prints() {
    let config = LocalV1Config {
        api_key: Some(ApiKeySource::Secret(ApiKey::new("sk-hunter2"))),
        ..LocalV1Config::default()
    };
    assert!(!format!("{config:?}").contains("hunter2"));
}

#[test]
fn dangling_tool_calls_get_placeholder_results() {
    let mut transcript = vec![
        json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content":"","tool_calls":[{"id":"c0"},{"id":"c1"}]}),
    ];
    answer_dangling_tool_calls(&mut transcript);
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[3]["tool_call_id"], "c1");
    answer_dangling_tool_calls(&mut transcript);
    assert_eq!(transcript.len(), 4);
}

#[tokio::test]
async fn terminate_persists_close_flag_with_zero_subscribers_before_delivery_acquires_state() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let post_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits = Arc::clone(&post_hits);
    let server = tokio::spawn(async move {
        while let Ok((_stream, _)) = listener.accept().await {
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let adapter = Arc::new(LocalOpenAiV1::new(LocalV1Config {
        base_url: Some(format!("http://{addr}/v1")),
        model: "test-model".into(),
        ..LocalV1Config::default()
    }));
    let key = SessionKey {
        agent_id: "agent-pre-sub".into(),
        harness_key: "local-v1".into(),
        provider_key: "openai".into(),
        account_key: "acct".into(),
    };
    let spec = LaunchSpec {
        cwd: std::env::temp_dir(),
        model: Some("test-model".into()),
        ..LaunchSpec::default()
    };
    let binding = SessionBinding {
        resume_attempt_id: "launch:pre-sub".into(),
        session_gen: 1,
        session_bind_token: "tok-pre-sub".into(),
        control_channel_uri: None,
    };
    let launch = adapter.spawn(&key, &spec, &binding).await.unwrap();
    let session = adapter.session(&launch.external_session_id).unwrap();

    // Hold `session.state` so both `deliver_turn` (after fetching `Arc<Session>`) and `terminate` queue on it,
    // exercising the exact pre-subscription interval where `session.terminated` has zero watch receivers.
    let state_guard = session.state.lock().await;
    assert_eq!(session.terminated.receiver_count(), 0);

    let deliver_adapter = Arc::clone(&adapter);
    let deliver_launch = launch.clone();
    let deliver_task = tokio::spawn(async move {
        let turn = TurnRequest {
            attempt: TurnAttempt {
                intent_key: "send:pre-sub:1".into(),
                turn_id: "turn-pre-sub".into(),
                turn_generation: 1,
            },
            thread_id: "th-pre-sub".into(),
            text: "hello before terminate".into(),
            replay: None,
        };
        deliver_adapter.deliver_turn(&deliver_launch, &turn).await
    });

    // Wait until `deliver_turn` has cloned `Arc<Session>` (strong_count >= 3: map + test + deliver_turn).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while Arc::strong_count(&session) < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "deliver_turn never cloned Arc<Session>"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(session.terminated.receiver_count(), 0);

    let term_adapter = Arc::clone(&adapter);
    let term_launch = launch.clone();
    let term_task = tokio::spawn(async move { term_adapter.terminate(&term_launch).await });

    // Wait until `terminate` has removed the session and persisted `terminated = true` with 0 subscribers.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !*session.terminated.borrow() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "terminate never persisted close flag with zero subscribers"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(session.terminated.receiver_count(), 0);

    // Release the state lock: `deliver_turn` must observe `terminated == true` and reject without POSTing.
    drop(state_guard);
    assert_eq!(term_task.await.unwrap().unwrap(), TerminateOutcome::Unbound);
    let deliver_result = deliver_task.await.unwrap();
    assert!(
        matches!(deliver_result, Err(PoolError::TurnRejected(_))),
        "expected TurnRejected after pre-subscription terminate, got {deliver_result:?}"
    );
    assert_eq!(
        post_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "deliver_turn must never issue an HTTP POST after pre-subscription terminate"
    );
    server.abort();
}
