#![cfg(windows)]

use std::process::Stdio;
use std::time::Duration;

use akort_daemon::v1;
use akort_daemon::v1::environment_service_client::EnvironmentServiceClient;
use tonic::metadata::MetadataValue;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

struct StateDir(std::path::PathBuf);

impl Drop for StateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn daemon_loopback_requires_session_token_and_serves_desktop_owner_reads() {
    let state_dir = StateDir(
        std::env::temp_dir().join(format!("akortd-windows-loopback-{}", uuid::Uuid::now_v7())),
    );
    std::fs::create_dir_all(&state_dir.0).expect("create isolated daemon state");
    let mut child = Command::new(env!("CARGO_BIN_EXE_akortd"))
        .arg("--state-dir")
        .arg(&state_dir.0)
        .args(["--listen", "127.0.0.1:0", "--seed-atlas"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("start akortd");
    let mut stdout = BufReader::new(child.stdout.take().expect("daemon stdout")).lines();
    let ready = tokio::time::timeout(Duration::from_secs(20), stdout.next_line())
        .await
        .expect("timed out waiting for akortd")
        .expect("read daemon readiness")
        .expect("akortd exited before readiness");
    let addr = ready
        .split_whitespace()
        .find_map(|part| part.strip_prefix("listen="))
        .expect("daemon readiness announces bound loopback address");
    let token_path = state_dir.0.join(akort_daemon::daemon::SESSION_TOKEN_FILE);

    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("loopback endpoint")
        .connect()
        .await
        .expect("connect to daemon");
    let mut unauthenticated = EnvironmentServiceClient::new(channel.clone());
    let rejected = unauthenticated
        .list_environments(v1::ListEnvironmentsRequest::default())
        .await
        .expect_err("loopback RPC without credentials must fail closed");
    assert_eq!(rejected.code(), tonic::Code::Unauthenticated);

    let token = std::fs::read_to_string(&token_path).expect("read daemon session token");
    let mut request = tonic::Request::new(v1::ListEnvironmentsRequest::default());
    request
        .metadata_mut()
        .insert("x-akort-actor", MetadataValue::from_static("owner"));
    request.metadata_mut().insert(
        "x-akort-device",
        MetadataValue::from_static("desktop-local"),
    );
    request.metadata_mut().insert(
        akort_daemon::server::CREDENTIAL_HEADER,
        token.trim().parse().expect("session token metadata"),
    );
    let environments = EnvironmentServiceClient::new(channel)
        .list_environments(request)
        .await
        .expect("desktop-equivalent authenticated owner read")
        .into_inner();
    assert!(
        !environments.rows.is_empty(),
        "seeded owner read returned no rows"
    );

    child.kill().await.expect("stop test daemon");
}

#[tokio::test]
async fn fresh_local_chat_keeps_two_turns_on_its_original_provider_after_edit() {
    use akort_client::{AkortStore, BackendMode, Collection, DeviceScope, InterestSpec};
    use axum::{Json, Router, extract::State, http::header, routing::post};
    use serde_json::Value;

    use tokio::sync::mpsc;

    const MOCK_API_KEY: &str = "local-test-only";

    async fn completions(
        State(requests): State<mpsc::UnboundedSender<Value>>,
        headers: axum::http::HeaderMap,
        Json(request): Json<Value>,
    ) -> ([(header::HeaderName, &'static str); 1], String) {
        assert_eq!(
            headers[header::AUTHORIZATION].to_str().unwrap(),
            format!("Bearer {MOCK_API_KEY}")
        );
        let reply =
            match request["messages"].as_array().unwrap().last().unwrap()["content"].as_str() {
                Some("First question") => "First answer",
                Some("Follow-up question") => "Follow-up answer",
                _ => panic!("unexpected mock provider prompt"),
            };
        requests.send(request).unwrap();
        let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":null}]});
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!(
                "data: {delta}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
            ),
        )
    }

    let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", provider.local_addr().unwrap());
    let (requests, mut received) = mpsc::unbounded_channel();
    let provider_task = tokio::spawn(async move {
        axum::serve(
            provider,
            Router::new()
                .route("/v1/chat/completions", post(completions))
                .with_state(requests),
        )
        .await
        .unwrap();
    });
    let root =
        StateDir(std::env::temp_dir().join(format!("akort-local-chat-{}", uuid::Uuid::now_v7())));
    let state = root.0.join("state");
    let workspace = root.0.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_akortd"))
        .arg("--state-dir")
        .arg(&state)
        .env("AKORT_LOCAL_V1_API_KEY", MOCK_API_KEY)
        .env("AKORT_LOCAL_V1_API_KEY_ENDPOINT", &endpoint)
        .arg("--local-chat-workspace")
        .arg(&workspace)
        .args(["--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(Duration::from_secs(15), stdout.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let addr = ready
        .split_whitespace()
        .find_map(|part| part.strip_prefix("listen="))
        .unwrap();
    let channel = BackendMode::Grpc {
        endpoint: format!("grpc://{addr}"),
    }
    .connect_with_token_file(Some(&state.join("session.token")), "owner", "desktop-local")
    .await
    .unwrap();
    let client = channel.client;
    let environments = client
        .list_environments(v1::ListEnvironmentsRequest::default())
        .await
        .unwrap();
    let environment_id = environments.at.unwrap().environment_id;
    let store = AkortStore::new(
        client,
        DeviceScope {
            environment_id: environment_id.clone(),
            principal_id: "owner".into(),
            device_id: "desktop-local".into(),
        },
    );
    store.open_environment_interest();
    store.start();
    let snapshot = tokio::time::timeout(
        Duration::from_secs(10),
        store.wait_for(|s| s.projects.values().any(|p| p.name == "Local Chat")),
    )
    .await
    .expect("fresh Local Chat project in the shared store")
    .unwrap();
    let project_id = snapshot
        .projects
        .iter()
        .find(|(_, p)| p.name == "Local Chat")
        .unwrap()
        .0
        .clone();
    let target = v1::Target {
        environment_id: environment_id.clone(),
        ..Default::default()
    };
    let interest = |id: &str, collection, target| InterestSpec {
        interest_id: id.into(),
        collection,
        target,
        filter: String::new(),
        page_size: 100,
    };
    store.open_interest(interest(
        "local-chat-routing",
        Collection::Routing,
        target.clone(),
    ));
    let config = v1::LocalV1ProviderConfig {
        endpoint: endpoint.clone(),
        model: "mock-model".into(),
        use_daemon_api_key: true,
    };
    let complete = Some(v1::ReceiptPhase::Completed as i32);
    let saved = store.configure_local_v1(config.clone()).await.unwrap();
    assert_eq!(saved.phase, complete, "{saved:?}");
    tokio::time::timeout(
        Duration::from_secs(10),
        store.wait_for(move |snapshot| {
            snapshot
                .harnesses
                .get("local-v1")
                .and_then(|h| h.local_v1_config.as_ref())
                == Some(&config)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let route = v1::RouteTarget {
        environment_id: environment_id.clone(),
        harness_key: "local-v1".into(),
        model_key: "mock-model".into(),
        pool_key: "local-v1".into(),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    };
    let created = store
        .create_mission(
            &project_id,
            "",
            Some("Mock conversation".into()),
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::SharedCheckout,
            Some(route),
        )
        .await
        .unwrap();
    assert_eq!(created.phase, complete, "{created:?}");
    let mission_id = created.result.unwrap().id;
    let mission_key = mission_id.clone();
    let snapshot = tokio::time::timeout(
        Duration::from_secs(10),
        store.wait_for(move |s| s.missions.contains_key(&mission_key)),
    )
    .await
    .unwrap()
    .unwrap();
    let root_id = snapshot.missions[&mission_id].root_id.clone();
    let scoped = v1::Target {
        mission_id: Some(mission_id),
        ..target
    };
    store.open_interest(interest(
        "local-chat-agents",
        Collection::Agents,
        v1::Target {
            entity_id: Some(root_id.clone()),
            ..scoped.clone()
        },
    ));
    let agent_key = root_id.clone();
    let snapshot = tokio::time::timeout(
        Duration::from_secs(10),
        store.wait_for(move |s| s.agents.contains_key(&agent_key)),
    )
    .await
    .unwrap()
    .unwrap();
    let thread_id = snapshot.agents[&root_id].thread_id.clone();
    store.open_interest(interest(
        "local-chat-transcript",
        Collection::Transcript,
        v1::Target {
            thread_id: Some(thread_id.clone()),
            ..scoped
        },
    ));
    let wait_reply = |text: &'static str| {
        store.wait_for(move |s| s.transcript.values().any(|item| {
        matches!(item.body.as_ref(), Some(v1::transcript_item::Body::Text(segment)) if segment.text == text)
    }))
    };

    let sent = store
        .send_message(&thread_id, "First question")
        .await
        .unwrap();
    assert_ne!(
        sent.phase,
        Some(v1::ReceiptPhase::Rejected as i32),
        "{sent:?}"
    );
    let first = tokio::time::timeout(Duration::from_secs(15), received.recv())
        .await
        .expect("first provider request")
        .unwrap();
    assert_eq!(first["model"], "mock-model");
    tokio::time::timeout(Duration::from_secs(15), wait_reply("First answer"))
        .await
        .expect("first reply in shared store")
        .unwrap();

    let edit = v1::LocalV1ProviderConfig {
        endpoint: "http://127.0.0.1:1".into(),
        model: "new-model".into(),
        use_daemon_api_key: false,
    };
    let rejection = Some(v1::ReceiptPhase::Rejected as i32);
    let rejected = store
        .configure_local_v1(v1::LocalV1ProviderConfig {
            use_daemon_api_key: true,
            ..edit.clone()
        })
        .await
        .unwrap();
    assert_eq!(rejected.phase, rejection);
    let stale = store.configure_local_v1_at(edit.clone(), 0).await.unwrap();
    assert_eq!(stale.phase, rejection);
    let saved = store.configure_local_v1(edit.clone()).await.unwrap();
    assert_eq!(saved.phase, complete, "{saved:?}");
    tokio::time::timeout(
        Duration::from_secs(10),
        store.wait_for(move |s| {
            s.harnesses
                .get("local-v1")
                .and_then(|h| h.local_v1_config.as_ref())
                == Some(&edit)
        }),
    )
    .await
    .unwrap()
    .unwrap();

    let sent = store
        .send_message(&thread_id, "Follow-up question")
        .await
        .unwrap();
    assert_ne!(
        sent.phase,
        Some(v1::ReceiptPhase::Rejected as i32),
        "{sent:?}"
    );
    let second = tokio::time::timeout(Duration::from_secs(15), received.recv())
        .await
        .expect("follow-up at original provider")
        .unwrap();
    assert_eq!(second["model"], "mock-model");
    let transcript = second["messages"].as_array().unwrap();
    assert!(
        transcript
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"] == "First answer")
    );
    assert_eq!(transcript.last().unwrap()["content"], "Follow-up question");
    tokio::time::timeout(Duration::from_secs(15), wait_reply("Follow-up answer"))
        .await
        .expect("follow-up reply in shared store")
        .unwrap();
    child.kill().await.unwrap();
    provider_task.abort();
}
