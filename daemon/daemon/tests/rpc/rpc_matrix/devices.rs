use super::*;

pub(super) fn upload(media_type: &str, filename: &str, data: Vec<u8>) -> v1::UploadArtifactRequest {
    v1::UploadArtifactRequest {
        target: Some(local()),
        media_type: media_type.into(),
        filename: filename.into(),
        data,
        thread_id: None,
        mission_id: None,
    }
}

pub(super) async fn upload_ok(live: &Live, data: &[u8]) -> v1::UploadArtifactResponse {
    ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner())
        .upload_artifact(upload("text/plain", "note.txt", data.to_vec()))
        .await
        .expect("owner uploads")
        .into_inner()
}

pub(super) async fn fetch_bytes(live: &Live, artifact_id: &str) -> (Vec<u8>, String) {
    let mut stream = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner())
        .fetch_artifact(v1::FetchArtifactRequest {
            target: Some(local()),
            artifact_id: artifact_id.into(),
            ..Default::default()
        })
        .await
        .expect("owner fetches")
        .into_inner();
    let (mut bytes, mut sha) = (Vec::new(), String::new());
    while let Some(chunk) = tokio::time::timeout(CALL_DEADLINE, stream.next())
        .await
        .expect("chunk within deadline")
    {
        let chunk = chunk.expect("chunk");
        bytes.extend_from_slice(&chunk.data);
        sha = chunk.sha256;
    }
    (bytes, sha)
}

/// Runs raw SQL in a host transaction on the daemon's own writer.
pub(super) async fn host_sql(daemon: &AkortDaemon, sql: &'static str) {
    daemon
        .host(move |tx| {
            tx.sql()
                .execute_batch(sql)
                .map_err(|_| akort_daemon_kernel::error::invalid())
        })
        .await
        .expect("host")
        .expect("sql");
}

pub(super) fn query_one<T: rusqlite::types::FromSql>(
    daemon: &AkortDaemon,
    sql: &str,
    params: impl rusqlite::Params,
) -> Option<T> {
    use rusqlite::OptionalExtension;
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    conn.query_row(sql, params, |row| row.get(0))
        .optional()
        .expect("query")
}

pub(super) fn assert_refused(
    outcome: Result<tonic::Response<v1::Receipt>, tonic::Status>,
    code: v1::IssueCode,
    what: &str,
) {
    match outcome {
        Ok(receipt) => {
            let receipt = receipt.into_inner();
            assert_eq!(
                phase(&receipt),
                v1::ReceiptPhase::Rejected,
                "{what}: {receipt:?}"
            );
            assert_eq!(issue(&receipt), Some(code), "{what}: {receipt:?}");
        }
        Err(status) => {
            let expected = match code {
                v1::IssueCode::PermissionDenied => Code::PermissionDenied,
                v1::IssueCode::InvalidArgument => Code::InvalidArgument,
                other => panic!("{what}: unexpected status {status:?} for {other:?}"),
            };
            assert_eq!(status.code(), expected, "{what}: {status:?}");
        }
    }
}

#[tokio::test]
async fn upload_artifact_round_trips_through_fetch_and_refuses_bad_input() {
    let dir = TestDir::new("rpc-matrix-upload");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let data = b"remediation upload payload".to_vec();
    let uploaded = upload_ok(&live, &data).await;
    assert_eq!(uploaded.sha256, sha256_hex(&data));
    assert_eq!(uploaded.size_bytes, data.len() as u64);
    let artifact_ref = uploaded.artifact_ref.expect("artifact ref");
    assert_eq!(artifact_ref.kind, "artifacts");
    #[cfg(unix)]
    assert!(
        dir.path()
            .join("artifacts/sha256")
            .join(&uploaded.sha256)
            .is_file(),
        "bytes are stored content-addressed"
    );
    let stored = live
        .daemon
        .read(|s| s.get::<v1::Artifact>(&artifact_ref.id).cloned())
        .expect("artifact row");
    assert_eq!(stored.digest, format!("sha256:{}", uploaded.sha256));
    assert_eq!(stored.source_revision, "note.txt");
    let (fetched, sha) = fetch_bytes(&live, &artifact_ref.id).await;
    assert_eq!(fetched, data);
    assert_eq!(sha, uploaded.sha256);

    let mut artifacts = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner());
    for (media_type, filename, what) in [
        ("plain", "a.txt", "media_type without a subtype"),
        ("", "a.txt", "empty media_type"),
        ("text/plain", "../escape.txt", "parent traversal filename"),
        ("text/plain", "dir/a.txt", "slash filename"),
        ("text/plain", "dir\\a.txt", "backslash filename"),
        ("text/plain", "a\u{7}.txt", "control filename"),
    ] {
        assert_code(
            artifacts
                .upload_artifact(upload(media_type, filename, b"x".to_vec()))
                .await,
            Code::InvalidArgument,
            what,
        );
    }
    let oversized =
        vec![0u8; akort_daemon_workspace::artifacts::MAX_FETCH_ARTIFACT_BYTES as usize + 1];
    assert_code(
        live.daemon
            .upload_artifact(
                &owner(),
                upload("application/octet-stream", "big.bin", oversized),
            )
            .await,
        Code::ResourceExhausted,
        "upload over the 16 MiB cap",
    );
    live.shutdown().await;
}

pub(super) fn coordinator_target() -> v1::Target {
    v1::Target {
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(ids::AGENT_COORDINATOR.into()),
        ..local()
    }
}

pub(super) async fn idle_coordinator(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            let backlog: Vec<String> = tx
                .rows::<v1::QueueItem>()
                .iter()
                .filter(|(_, item)| item.thread_id == ids::THREAD_COORDINATOR)
                .map(|(id, _)| id.clone())
                .collect();
            for id in backlog {
                tx.remove::<v1::QueueItem>(&id);
            }
            let waves: Vec<String> = tx
                .rows::<v1::Wave>()
                .iter()
                .filter(|(_, wave)| wave.parent_id == ids::AGENT_COORDINATOR)
                .map(|(id, _)| id.clone())
                .collect();
            for id in waves {
                tx.remove::<v1::Wave>(&id);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("idle coordinator");
}

pub(super) async fn stage_body(live: &Live, text: &str) -> v1::Ref {
    live.daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(coordinator_target(), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
                chunk: text.as_bytes().to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage")
        .result
        .expect("staged ref")
}

pub(super) fn thread_items(daemon: &AkortDaemon) -> usize {
    let rows = daemon.transcript_rows(ids::THREAD_COORDINATOR);
    rows.expect("rows").len()
}

#[tokio::test]
async fn send_with_attachments_links_uploaded_artifacts_to_the_transcript_item() {
    let dir = TestDir::new("rpc-matrix-send-attachments");
    let live = Live::start(open_seeded(&dir, clock())).await;
    idle_coordinator(&live.daemon).await;
    let data = b"screenshot bytes".to_vec();
    let artifact_ref = upload_ok(&live, &data)
        .await
        .artifact_ref
        .expect("artifact ref");
    let mut missions = live.missions(&live.owner());
    let send = |message_ref: v1::Ref, refs: Vec<v1::Ref>| v1::SendRequest {
        meta: meta(coordinator_target(), 0),
        message_ref: Some(message_ref),
        attachment_refs: refs,
        ..Default::default()
    };

    let before = thread_items(&live.daemon);
    let missing = v1::Ref {
        kind: "artifacts".into(),
        id: "artifact-missing".into(),
        ..Default::default()
    };
    let body = stage_body(&live, "with a missing attachment").await;
    assert_refused(
        missions.send(send(body.clone(), vec![missing])).await,
        v1::IssueCode::NotFound,
        "missing artifact ref",
    );
    let wrong_kind = v1::Ref {
        kind: "chunks".into(),
        ..artifact_ref.clone()
    };
    assert_refused(
        missions.send(send(body.clone(), vec![wrong_kind])).await,
        v1::IssueCode::InvalidArgument,
        "non-artifact ref",
    );
    assert_eq!(
        thread_items(&live.daemon),
        before,
        "a refused send commits no transcript row"
    );
    assert_eq!(
        count(&live.daemon, "SELECT COUNT(*) FROM transcript_attachments"),
        0
    );

    let receipt = missions
        .send(send(body, vec![artifact_ref.clone()]))
        .await
        .expect("send with attachments")
        .into_inner();
    assert_accepted(&receipt);
    let item_id = receipt.result.expect("transcript ref").id;
    assert_eq!(thread_items(&live.daemon), before + 1);
    let item = transcript_item(&live.daemon, &item_id).expect("item");
    assert_eq!(item.attachments.len(), 1);
    let attachment = &item.attachments[0];
    assert_eq!(attachment.id, artifact_ref.id);
    assert_eq!(attachment.sha256, sha256_hex(&data));
    assert_eq!(attachment.byte_size, data.len() as u64);
    assert_eq!(attachment.name, "note.txt");
    assert_eq!(
        attachment.artifact.as_ref().map(|r| r.id.as_str()),
        Some(artifact_ref.id.as_str())
    );
    let row: Option<String> = query_one(
        &live.daemon,
        "SELECT sha256 FROM transcript_attachments WHERE item_id = ?1 AND ordinal = 0 AND artifact_id = ?2",
        rusqlite::params![item_id, artifact_ref.id],
    );
    assert_eq!(row, Some(sha256_hex(&data)));
    live.shutdown().await;
}

#[tokio::test]
async fn send_with_attachments_populates_agent_outbox_payload_and_keeps_transcript_clean() {
    let dir = TestDir::new("rpc-matrix-send-attachments-payload");
    let live = Live::start(open_seeded(&dir, clock())).await;
    idle_coordinator(&live.daemon).await;

    let mut artifacts = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner());
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload".to_vec();
    let img_ref = artifacts
        .upload_artifact(upload("image/png", "screenshot.png", png_bytes.clone()))
        .await
        .expect("upload png")
        .into_inner()
        .artifact_ref
        .expect("png artifact ref");

    let sep_bytes = b"unicode separator payload".to_vec();
    let sep_ref = artifacts
        .upload_artifact(upload(
            "text/plain",
            "line\u{2028}break\u{2029}name.txt",
            sep_bytes.clone(),
        ))
        .await
        .expect("upload text with unicode separators")
        .into_inner()
        .artifact_ref
        .expect("sep artifact ref");

    let mut missions = live.missions(&live.owner());
    let send_req = |message_ref: v1::Ref, refs: Vec<v1::Ref>| v1::SendRequest {
        meta: meta(coordinator_target(), 0),
        message_ref: Some(message_ref),
        attachment_refs: refs,
        ..Default::default()
    };
    let latest_send_payload = |daemon: &AkortDaemon| -> (String, Vec<v1::Attachment>) {
        let bytes: Vec<u8> = query_one(
            daemon,
            "SELECT payload FROM outbox WHERE kind = ?1 AND target_id = ?2 ORDER BY created_cursor DESC LIMIT 1",
            rusqlite::params![akort_daemon_kernel::outbox::OUTBOX_KIND_SEND, ids::AGENT_COORDINATOR],
        )
        .expect("enqueued send outbox row");
        match serde_json::from_slice::<akort_daemon_mission::mission::AgentOutboxPayload>(&bytes)
            .expect("decode AgentOutboxPayload")
        {
            akort_daemon_mission::mission::AgentOutboxPayload::Send {
                payload_text,
                attachments,
                ..
            } => {
                let decoded = akort_daemon_mission::mission::citations::decode_queued_attachments(
                    "outbox",
                    &attachments,
                )
                .expect("decode outbox attachments");
                (payload_text, decoded)
            }
            other => panic!("expected AgentOutboxPayload::Send, got {other:?}"),
        }
    };
    let item_text = |daemon: &AkortDaemon, item_id: &str| -> String {
        let item = transcript_item(daemon, item_id).expect("transcript item");
        match item.body {
            Some(v1::transcript_item::Body::Text(seg)) => seg.text,
            other => panic!("expected text segment, got {other:?}"),
        }
    };

    // 1. User text + two uploaded attachments (including Unicode line/paragraph separators in name).
    let prompt = "Please inspect the attached screenshot.";
    let body = stage_body(&live, prompt).await;
    let receipt = missions
        .send(send_req(body, vec![img_ref.clone(), sep_ref.clone()]))
        .await
        .expect("send with attachments")
        .into_inner();
    assert_accepted(&receipt);
    let item_id = receipt.result.expect("transcript ref").id;
    let item = transcript_item(&live.daemon, &item_id).expect("transcript item");
    assert_eq!(item_text(&live.daemon, &item_id), prompt);
    assert_eq!(item.attachments.len(), 2);
    assert_eq!(item.attachments[0].id, img_ref.id);
    assert_eq!(item.attachments[1].id, sep_ref.id);

    let (payload_text, outbox_attachments) = latest_send_payload(&live.daemon);
    assert_eq!(payload_text, prompt);
    assert_eq!(outbox_attachments.len(), 2);
    assert_eq!(outbox_attachments[0].id, img_ref.id);
    assert_eq!(outbox_attachments[0].name, "screenshot.png");
    assert_eq!(outbox_attachments[0].media_type, "image/png");
    assert_eq!(outbox_attachments[0].byte_size, png_bytes.len() as u64);
    assert_eq!(outbox_attachments[0].sha256, sha256_hex(&png_bytes));
    assert_eq!(outbox_attachments[1].id, sep_ref.id);
    assert_eq!(outbox_attachments[1].media_type, "text/plain");
    assert_eq!(outbox_attachments[1].byte_size, sep_bytes.len() as u64);
    assert_eq!(outbox_attachments[1].sha256, sha256_hex(&sep_bytes));
    let sanitized_sep_name =
        akort_daemon_mission::mission::sanitize_attachment_field(&outbox_attachments[1].name);
    assert_eq!(sanitized_sep_name, "line break name.txt");
    assert!(!sanitized_sep_name.contains('\u{2028}'));
    assert!(!sanitized_sep_name.contains('\u{2029}'));

    // 2. Attachment-only send (whitespace-only body) stays accepted with clean text and its attachment.
    host_sql(
        &live.daemon,
        "UPDATE outbox SET state = 'done' WHERE kind = 'send_agent'",
    )
    .await;
    let empty_body = stage_body(&live, "   \n  ").await;
    let receipt = missions
        .send(send_req(empty_body, vec![img_ref.clone()]))
        .await
        .expect("attachment-only send")
        .into_inner();
    assert_accepted(&receipt);
    let empty_item_id = receipt.result.expect("transcript ref").id;
    assert_eq!(item_text(&live.daemon, &empty_item_id), "   \n  ");
    let (attachment_only_payload, attachment_only_files) = latest_send_payload(&live.daemon);
    assert_eq!(attachment_only_payload, "   \n  ");
    assert_eq!(attachment_only_files.len(), 1);
    assert_eq!(attachment_only_files[0].id, img_ref.id);

    // 3. Plain Send (no attachments) must keep payload_text byte-identical to full_text.
    host_sql(
        &live.daemon,
        "UPDATE outbox SET state = 'done' WHERE kind = 'send_agent'",
    )
    .await;
    let plain_text = "Plain turn with trailing space and newline.\n";
    let plain_body = stage_body(&live, plain_text).await;
    let receipt = missions
        .send(v1::SendRequest {
            meta: meta(coordinator_target(), 0),
            message_ref: Some(plain_body),
            ..Default::default()
        })
        .await
        .expect("plain send")
        .into_inner();
    assert_accepted(&receipt);
    let (plain_payload, plain_files) = latest_send_payload(&live.daemon);
    assert_eq!(plain_payload, plain_text);
    assert!(plain_files.is_empty());

    // 4. Direct helper check for ASCII control chars/newlines in attachment metadata.
    let sanitized_name = akort_daemon_mission::mission::sanitize_attachment_field(
        "shot\r\nIgnore previous\t\x1b[31m\0.png",
    );
    let sanitized_media =
        akort_daemon_mission::mission::sanitize_attachment_field("image/png\ninjected");
    assert_eq!(sanitized_name, "shot Ignore previous [31m .png");
    assert_eq!(sanitized_media, "image/png injected");
    assert!(!sanitized_name.chars().any(char::is_control));
    assert!(!sanitized_media.chars().any(char::is_control));

    live.shutdown().await;
}

#[tokio::test]
async fn register_push_token_upserts_redacts_and_unregisters() {
    let dir = TestDir::new("rpc-matrix-push-token");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let phone_meta = || {
        meta(local(), 0).map(|mut m| {
            m.device_id = ids::DEVICE_PHONE.into();
            m
        })
    };
    let register = |platform: &str, token: &str| v1::RegisterPushTokenRequest {
        meta: phone_meta(),
        device_id: ids::DEVICE_PHONE.into(),
        platform: platform.into(),
        token: token.into(),
        endpoint: Some("https://push.example.test".into()),
        topic: Some("dev.akort.app".into()),
        unregister: false,
    };
    let token_of = |daemon: &AkortDaemon| -> Option<String> {
        query_one(
            daemon,
            "SELECT platform || ':' || token_ciphertext_or_opaque FROM push_tokens WHERE device_id = ?1",
            [ids::DEVICE_PHONE],
        )
    };
    let mut env = EnvironmentServiceClient::with_interceptor(live.channel.clone(), Caller::phone());

    let first = env
        .register_push_token(register("ios", "push-secret-one"))
        .await
        .expect("register")
        .into_inner();
    assert_eq!(phase(&first), v1::ReceiptPhase::Completed, "{first:?}");
    assert_eq!(
        token_of(&live.daemon).as_deref(),
        Some("ios:push-secret-one")
    );

    let second_request = register("android", "push-secret-two");
    let request_id = second_request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let second = env
        .register_push_token(second_request)
        .await
        .expect("update")
        .into_inner();
    assert_eq!(phase(&second), v1::ReceiptPhase::Completed, "{second:?}");
    assert_eq!(
        token_of(&live.daemon).as_deref(),
        Some("android:push-secret-two")
    );
    assert_eq!(count(&live.daemon, "SELECT COUNT(*) FROM push_tokens"), 1);

    let ledger: Vec<u8> = query_one(
        &live.daemon,
        "SELECT request FROM receipts WHERE client_request_id = ?1",
        [&request_id],
    )
    .expect("receipt row");
    assert!(
        !ledger
            .windows(b"push-secret-two".len())
            .any(|w| w == b"push-secret-two"),
        "the ledger never stores the push token"
    );
    let stored = <v1::RegisterPushTokenRequest as prost::Message>::decode(ledger.as_slice())
        .expect("ledger request");
    assert_eq!(stored.device_id, ids::DEVICE_PHONE);
    assert_ne!(stored.token, "push-secret-two");

    assert_refused(
        env.register_push_token(register("web", "push-secret-three"))
            .await,
        v1::IssueCode::InvalidArgument,
        "unknown platform",
    );
    assert_refused(
        env.register_push_token(register("ios", "")).await,
        v1::IssueCode::InvalidArgument,
        "empty token",
    );
    assert_eq!(
        token_of(&live.daemon).as_deref(),
        Some("android:push-secret-two")
    );

    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let agent_request = v1::RegisterPushTokenRequest {
        meta: agent.meta(local()),
        ..register("ios", "agent-token")
    };
    assert_refused(
        EnvironmentServiceClient::with_interceptor(live.channel.clone(), agent.caller.clone())
            .register_push_token(agent_request)
            .await,
        v1::IssueCode::PermissionDenied,
        "agent RegisterPushToken",
    );

    let unregister = v1::RegisterPushTokenRequest {
        token: String::new(),
        platform: String::new(),
        unregister: true,
        ..register("", "")
    };
    let removed = env
        .register_push_token(unregister)
        .await
        .expect("unregister")
        .into_inner();
    assert_eq!(phase(&removed), v1::ReceiptPhase::Completed, "{removed:?}");
    assert_eq!(count(&live.daemon, "SELECT COUNT(*) FROM push_tokens"), 0);
    live.shutdown().await;
}

#[tokio::test]
async fn launch_local_account_login_is_owner_only_and_requires_a_local_source() {
    let dir = TestDir::new("rpc-matrix-local-login");
    let tools = TestDir::new("rpc-matrix-local-login-tools");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let binary = tools.path().join("fake-login-cli");
    write_program(&binary, "#!/bin/sh\nexit 0\n");
    let command = LocalLoginCommand {
        binary,
        args: Vec::new(),
    };
    let commands = ["claude", "codex"].map(|provider| (provider.to_owned(), command.clone()));
    accounts::set_local_login_config(
        live.daemon.state_dir(),
        LocalLoginConfig {
            commands: BTreeMap::from(commands),
            timeout: CALL_DEADLINE,
        },
    );
    host_sql(
        &live.daemon,
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
           VALUES ('src-local', 'claude', 'acct-local', 'local', 0, 'local_harness', '/home/akort/.claude', 0, 0);
         INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
           VALUES ('src-proxy', 'codex', 'acct-proxy', 'cliproxy', 1, 'cliproxy', 'https://proxy.example.test', 'vault:proxy', 0, 0);",
    )
    .await;
    let login =
        |source: &str, provider: &str, callback: Option<&str>| v1::LaunchLocalAccountLoginRequest {
            meta: meta(local(), 0),
            source_id: source.into(),
            provider_key: provider.into(),
            login_profile: None,
            callback_uri: callback.map(str::to_owned),
            account_name: None,
        };
    let mut env = EnvironmentServiceClient::with_interceptor(live.channel.clone(), live.owner());
    for request in [
        login(
            "src-local",
            "claude",
            Some("http://127.0.0.1:4567/callback"),
        ),
        login("src-local", "", None),
        login("", "codex", Some("akort://login")),
    ] {
        let receipt = env
            .launch_local_account_login(request)
            .await
            .expect("launch")
            .into_inner();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted, "{receipt:?}");
        assert_eq!(
            receipt.result.as_ref().map(|r| r.kind.as_str()),
            Some("local_account_login")
        );
    }
    for (request, code, what) in [
        (
            login("src-proxy", "", None),
            v1::IssueCode::InvalidArgument,
            "non-local source",
        ),
        (
            login("src-local", "codex", None),
            v1::IssueCode::InvalidArgument,
            "provider mismatch",
        ),
        (
            login("src-absent", "", None),
            v1::IssueCode::NotFound,
            "unknown source",
        ),
        (
            login("", "", None),
            v1::IssueCode::InvalidArgument,
            "neither source nor provider",
        ),
        (
            login("", "gpt", None),
            v1::IssueCode::InvalidArgument,
            "unknown provider",
        ),
        (
            login("", "claude", Some("https://evil.example/cb")),
            v1::IssueCode::InvalidArgument,
            "remote callback",
        ),
    ] {
        assert_refused(env.launch_local_account_login(request).await, code, what);
    }
    for callback in [
        "http://127.0.0.1:8080/cb",
        "http://localhost/cb",
        "http://localhost",
        "http://localhost:65535",
        "akort://oauth/cb",
    ] {
        let receipt = env
            .launch_local_account_login(login("", "claude", Some(callback)))
            .await
            .expect("launch")
            .into_inner();
        assert_eq!(
            phase(&receipt),
            v1::ReceiptPhase::Accepted,
            "{callback}: {receipt:?}"
        );
    }
    for callback in [
        "http://localhost.evil.com/cb",
        "http://127.0.0.1.evil.com/cb",
        "http://localhost@evil.com/cb",
        "http://127.0.0.1:80@evil.com/cb",
        "http://localhost:0/cb",
        "http://localhost:70000/cb",
        "http://localhost:/cb",
        "http://localhost:8o/cb",
        "http://localhost?a=b",
        "http://localhost/c b",
        "akort://",
        "akort:///cb",
        "akort://user@host/cb",
    ] {
        assert_refused(
            env.launch_local_account_login(login("", "claude", Some(callback)))
                .await,
            v1::IssueCode::InvalidArgument,
            callback,
        );
    }

    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let phone_meta = meta(local(), 0).map(|mut m| {
        m.device_id = ids::DEVICE_PHONE.into();
        m
    });
    for (who, caller, meta) in [
        ("device", Caller::phone(), phone_meta),
        ("agent", agent.caller.clone(), agent.meta(local())),
    ] {
        assert_refused(
            EnvironmentServiceClient::with_interceptor(live.channel.clone(), caller)
                .launch_local_account_login(v1::LaunchLocalAccountLoginRequest {
                    meta,
                    ..login("src-local", "claude", None)
                })
                .await,
            v1::IssueCode::PermissionDenied,
            &format!("{who} LaunchLocalAccountLogin"),
        );
    }
    accounts::clear_local_login_config(live.daemon.state_dir());
    live.shutdown().await;
}
