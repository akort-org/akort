use super::*;
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::session::QuotaWindowKind;

/// A connection with no agent behind it; the returned receiver keeps its stdin pipe writable.
fn bare_conn() -> (Arc<Conn>, fifo::Receiver, PathBuf) {
    let dir = std::env::temp_dir().join(format!("akort-acp-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    fifo::create(&dir.join(STDIN_FIFO)).unwrap();
    let drain = fifo::open_receiver(&dir.join(STDIN_FIFO)).unwrap();
    let writer = fifo::open_sender(&dir.join(STDIN_FIFO)).unwrap();
    let conn = Arc::new(Conn {
        dir: dir.clone(),
        writer: tokio::sync::Mutex::new(writer),
        pending: Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()),
        models: Mutex::new(HashMap::new()),
        observations: Mutex::new(HashMap::new()),
        observer: None,
        closed: Mutex::new(None),
        bindings_lock: FOLDER_LOCKS.of(&dir),
    });
    (conn, drain, dir)
}

fn update(session_id: &str, body: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": "session/update",
            "params": { "sessionId": session_id, "update": body } })
}

fn set_model(session_id: &str, model: Option<&str>) -> Value {
    let options = model.map_or_else(Vec::new, |model| {
        vec![json!({ "id": "model", "category": "model", "type": "select", "currentValue": model })]
    });
    update(
        session_id,
        json!({ "sessionUpdate": "config_option_update", "configOptions": options }),
    )
}

fn output(session_id: &str, kind: &str) -> Value {
    update(
        session_id,
        json!({ "sessionUpdate": kind, "content": { "type": "text", "text": "x" } }),
    )
}

#[tokio::test]
async fn config_updates_for_unknown_sessions_never_grow_models() {
    let (conn, _drain, dir) = bare_conn();
    handle_message(&conn, set_model("bogus", Some("m"))).await;
    assert!(conn.models.lock().is_empty());

    conn.pending.lock().insert(
        "load:1".into(),
        Pending {
            call: Call::SessionLoad {
                session_id: "loading".into(),
            },
            waiter: oneshot::channel().0,
        },
    );
    handle_message(&conn, set_model("loading", Some("m1"))).await;
    conn.apply_reply(&Call::SessionNew, &Ok(json!({ "sessionId": "created" })));
    handle_message(&conn, set_model("created", Some("m2"))).await;
    handle_message(&conn, set_model("bogus-2", Some("m3"))).await;
    let models = conn.models.lock().clone();
    assert_eq!(
        models,
        HashMap::from([
            ("loading".to_owned(), "m1".to_owned()),
            ("created".to_owned(), "m2".to_owned()),
        ])
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// Runs one prompt on a session that starts on `initial`, feeding `during` before its reply, and returns the reply's models.
async fn prompt_models(initial: Option<&str>, during: Vec<Value>) -> Vec<String> {
    let (conn, _drain, dir) = bare_conn();
    conn.record_model(
        "s",
        &initial.map_or_else(
            || json!({}),
            |model| json!({ "models": { "currentModelId": model } }),
        ),
    );
    let rx = conn
        .start_request(
            "prompt:1",
            Call::Prompt {
                session_id: "s".into(),
            },
            "session/prompt",
            json!({}),
        )
        .await
        .unwrap();
    for message in during {
        handle_message(&conn, message).await;
    }
    handle_message(
        &conn,
        json!({ "jsonrpc": "2.0", "id": "prompt:1", "result": { "stopReason": "end_turn" } }),
    )
    .await;
    let models = rx.await.unwrap().models;
    assert!(conn.observations.lock().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
    models
}

#[tokio::test]
async fn a_prompt_reports_every_model_its_output_ran_under_in_wire_order() {
    assert_eq!(
        prompt_models(
            Some("m1"),
            vec![
                output("s", "agent_message_chunk"),
                set_model("s", Some("m2")),
                output("s", "tool_call"),
            ],
        )
        .await,
        ["m1", "m2"]
    );
    assert_eq!(
        prompt_models(
            Some("m1"),
            vec![
                set_model("s", Some("m2")),
                output("s", "agent_thought_chunk")
            ],
        )
        .await,
        ["m2"]
    );
    assert_eq!(prompt_models(Some("m1"), vec![]).await, ["m1"]);
    assert_eq!(
        prompt_models(Some("m1"), vec![output("other", "agent_message_chunk")]).await,
        ["m1"]
    );
}

#[tokio::test]
async fn a_prompt_with_any_unattributed_output_reports_no_model() {
    let cases = [
        (
            Some("m1"),
            vec![set_model("s", None), output("s", "agent_message_chunk")],
        ),
        (
            Some("m1"),
            vec![output("s", "tool_call_update"), set_model("s", None)],
        ),
        (
            Some("m1"),
            vec![
                output("s", "agent_message_chunk"),
                set_model("s", None),
                set_model("s", Some("m2")),
            ],
        ),
        (None, vec![output("s", "agent_message_chunk")]),
        (None, vec![]),
    ];
    for (initial, during) in cases {
        assert_eq!(prompt_models(initial, during).await, Vec::<String>::new());
    }
}

#[test]
fn host_uris_round_trip_and_slots_are_scoped_to_their_key() {
    let config = AcpConfig {
        state_dir: Some("/state".into()),
        ..AcpConfig::default()
    };
    let runtime = AcpRuntime::new(Arc::new(ProcfsHost), config);
    let key = SessionKey {
        agent_id: "agent/1".into(),
        harness_key: "h".into(),
        provider_key: "p".into(),
        account_key: "acct:a".into(),
    };
    let other = SessionKey {
        agent_id: "agent-2".into(),
        ..key.clone()
    };
    let root = PathBuf::from("/state/acp-hosts/antigravity");
    let shared = uri_of(&root.join(shared_slot("acct:a")).join("i1"));
    let own = uri_of(&root.join(session_slot(&key)).join("i2"));
    assert_eq!(runtime.slot_of(&key, &shared), Some(shared_slot("acct:a")));
    assert_eq!(runtime.slot_of(&key, &own), Some(session_slot(&key)));
    assert_eq!(runtime.slot_of(&other, &own), None);
    assert_eq!(runtime.slot_of(&key, "uds:///run/x.sock"), None);
}

#[test]
fn orphaned_session_new_ids_carry_their_bind_token() {
    let id = request_id("new", "bind:0190-abc:x");
    let parts: Vec<_> = id.splitn(3, ':').collect();
    assert_eq!((parts[0], parts[2]), ("new", "bind:0190-abc:x"));
}

#[test]
fn waits_are_read_after_in_or_after() {
    let hour = 3_600_000;
    assert_eq!(
        wait_ms("Try again in 2 hours 5 minutes."),
        Some(2 * hour + 300_000)
    );
    assert_eq!(wait_ms("Please retry in 1.5s."), Some(1_500));
    assert_eq!(wait_ms("retry after 20s with 3 attempts"), Some(20_000));
    assert_eq!(wait_ms("resets at 5:00 PM"), None);
    assert_eq!(wait_ms("quota exceeded"), None);
}

#[test]
fn provider_failures_classify_through_the_shared_classifier() {
    use akort_proto::v1::ErrorClass;
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let signal = |status, tag, message, retry_after_ms| {
        provider_signal(
            &Failure {
                source: "test",
                status,
                tag,
                message,
                retry_after_ms,
            },
            now,
        )
    };
    let class =
        |signal: Option<ProviderSignal>| signal.map(|s| akort_providers::descriptor::classify(&s));

    let weekly = signal(Some(429), "", "usage limit reached", Some(3 * 86_400_000)).unwrap();
    assert_eq!(
        weekly.resets_at,
        Some(now + chrono::Duration::days(3)),
        "{weekly:?}"
    );
    assert_eq!(weekly.quota_window, Some(QuotaWindowKind::Weekly));
    assert_eq!(
        akort_providers::descriptor::classify(&weekly),
        ErrorClass::MacroQuotaExhausted
    );
    let cooldown = signal(None, "RESOURCE_EXHAUSTED", "quota", Some(20_000)).unwrap();
    assert_eq!(cooldown.retry_after_ms, Some(20_000));
    assert_eq!(
        akort_providers::descriptor::classify(&cooldown),
        ErrorClass::MicroRateLimit
    );
    assert_eq!(
        class(signal(Some(429), "", "slow down", None)),
        Some(ErrorClass::MicroRateLimit)
    );
    assert_eq!(
        class(signal(Some(401), "", "bad key", None)),
        Some(ErrorClass::FatalConfig)
    );
    assert_eq!(
        class(signal(None, "UNAUTHENTICATED", "", None)),
        Some(ErrorClass::FatalConfig)
    );
    assert_eq!(
        class(signal(Some(503), "", "", None)),
        Some(ErrorClass::ProviderOutage)
    );
    assert_eq!(
        class(signal(None, "", "model is overloaded", None)),
        Some(ErrorClass::ProviderOutage)
    );
    assert_eq!(
        class(signal(None, "", "connect ECONNREFUSED 1.2.3.4:443", None)),
        Some(ErrorClass::TransientNetwork)
    );
    assert_eq!(
        class(signal(None, "", "model_not_found", None)),
        Some(ErrorClass::FatalConfig)
    );
    assert_eq!(signal(Some(400), "", "malformed request", None), None);
    assert_eq!(
        signal(Some(500), "", "", None).unwrap().reason_code,
        "test:500"
    );
}

#[test]
fn rpc_errors_expose_status_tag_and_retry_hints() {
    let signal = rpc_signal(&json!({
        "code": -32000,
        "message": "quota exhausted, retry in 20s",
        "data": { "status": "RESOURCE_EXHAUSTED", "httpStatus": 429 },
    }))
    .unwrap();
    assert_eq!(signal.http_status, Some(429));
    assert_eq!(signal.retry_after_ms, Some(20_000));
    assert_eq!(signal.reason_code, "acp:RESOURCE_EXHAUSTED");
    let delayed = rpc_signal(&json!({
        "code": 429,
        "message": "rate limited",
        "data": { "retryDelay": "34s" },
    }))
    .unwrap();
    assert_eq!(delayed.retry_after_ms, Some(34_000));
    assert!(rpc_signal(&json!({ "code": -32602, "message": "invalid params" })).is_none());
}

#[test]
fn provider_model_reads_the_model_select_option_then_the_legacy_model_state() {
    let select = |key: &str, kind: &str, value: &str| json!({ "id": "x", key: "model", "type": kind, "currentValue": value });
    let config = |options: Vec<Value>| json!({ "configOptions": options });
    assert_eq!(
        provider_model(&config(vec![
            json!({ "id": "model", "type": "select", "currentValue": " gemini-3-pro " })
        ])),
        Some("gemini-3-pro".into())
    );
    assert_eq!(
        provider_model(&config(vec![select("category", "select", "by-category")])),
        Some("by-category".into())
    );
    assert_eq!(
        provider_model(&config(vec![
            json!({ "id": "mode", "category": "mode", "type": "select", "currentValue": "ask" }),
            json!({ "id": "model", "type": "boolean", "currentValue": "not-a-select" }),
        ])),
        None
    );
    assert_eq!(
        provider_model(&json!({
            "configOptions": [{ "id": "model", "type": "select", "currentValue": "configured" }],
            "models": { "currentModelId": "legacy" },
        })),
        Some("configured".into())
    );
    assert_eq!(
        provider_model(&json!({
            "configOptions": [{ "id": "model", "type": "select", "currentValue": "   " }],
            "models": { "currentModelId": "legacy" },
        })),
        Some("legacy".into())
    );
    assert_eq!(
        provider_model(&json!({ "models": { "currentModelId": "legacy" } })),
        Some("legacy".into())
    );
    assert_eq!(
        provider_model(&json!({ "models": { "currentModelId": "" } })),
        None
    );
    assert_eq!(provider_model(&json!({ "sessionId": "s" })), None);
    assert_eq!(provider_model(&Value::Null), None);
}

#[tokio::test]
async fn prepare_refuses_without_a_state_dir() {
    let runtime = AcpRuntime::new(Arc::new(ProcfsHost), AcpConfig::default());
    let key = SessionKey {
        agent_id: "a".into(),
        harness_key: "h".into(),
        provider_key: "p".into(),
        account_key: "acct".into(),
    };
    let refused = runtime.prepare(&key, &LaunchSpec::default()).await;
    #[cfg(unix)]
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    #[cfg(not(unix))]
    assert!(
        matches!(refused, Err(PoolError::Unsupported(_))),
        "{refused:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_created_fifo_carries_a_line_from_sender_to_receiver() {
    let dir = std::env::temp_dir().join(format!("akort-acp-fifo-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pipe");
    fifo::create(&path).unwrap();
    assert!(
        fifo::create(&path).is_err(),
        "a second mkfifo must not clobber"
    );
    let receiver = fifo::open_receiver(&path).unwrap();
    let mut sender = fifo::open_sender(&path).unwrap();
    sender.write_all(b"ping\n").await.unwrap();
    sender.flush().await.unwrap();
    let line = BufReader::new(receiver).lines().next_line().await.unwrap();
    assert_eq!(line.as_deref(), Some("ping"));
    std::fs::remove_dir_all(&dir).unwrap();
}
