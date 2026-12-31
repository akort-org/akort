use super::*;

#[tokio::test]
async fn docs_reads_target_the_project_and_reject_bad_input_before_transport() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());
    let page = v1::PageRequest {
        page_size: 10,
        page_token: "t1".into(),
    };

    store
        .docs_index("proj-1", Some(v1::DocKind::Runbook), page.clone())
        .await
        .unwrap();
    let request: v1::DocsIndexRequest = last_decoded(&state, "docs_index");
    let window = request.window.unwrap();
    let scoped = window.target.unwrap();
    assert_eq!(scoped.project_id.as_deref(), Some("proj-1"));
    assert_eq!(scoped.environment_id, target().environment_id);
    assert_eq!(window.page, Some(page.clone()));
    assert_eq!(request.kind, Some(v1::DocKind::Runbook as i32));
    store
        .docs_index("", None, v1::PageRequest::default())
        .await
        .unwrap();
    let request: v1::DocsIndexRequest = last_decoded(&state, "docs_index");
    assert_eq!(request.kind, None);
    assert_eq!(
        request.window.unwrap().target.unwrap().project_id,
        None,
        "an empty project id leaves the environment scope"
    );

    state.responses.lock().docs_for_files = Some(Ok(v1::DocsForFilesResponse {
        rows: vec![v1::DocMeta::default()],
        truncated: true,
    }));
    let hit = store
        .docs_for_files("proj-1", vec!["src/a.rs".into()])
        .await
        .unwrap();
    assert!(hit.truncated);
    let request: v1::DocsForFilesRequest = last_decoded(&state, "docs_for_files");
    assert_eq!(request.paths, ["src/a.rs"]);
    assert_eq!(
        request.target.unwrap().project_id.as_deref(),
        Some("proj-1")
    );

    store
        .docs_search("proj-1", "locks", Some(v1::DocKind::Decision), page.clone())
        .await
        .unwrap();
    let request: v1::DocsSearchRequest = last_decoded(&state, "docs_search");
    assert_eq!(request.query, "locks");
    assert_eq!(request.kind, Some(v1::DocKind::Decision as i32));
    assert_eq!(request.window.unwrap().page, Some(page.clone()));

    store
        .docs_read("proj-1", "doc-1", false, Some("Intro".into()))
        .await
        .unwrap();
    let request: v1::DocsReadRequest = last_decoded(&state, "docs_read");
    assert_eq!(request.doc_id, "doc-1");
    assert_eq!(request.section.as_deref(), Some("Intro"));
    assert_eq!(
        request.target.unwrap().project_id.as_deref(),
        Some("proj-1")
    );
    store
        .docs_read("proj-1", "doc-1", true, None)
        .await
        .unwrap();
    assert!(last_decoded::<v1::DocsReadRequest>(&state, "docs_read").toc_only);

    store.docs_list_stale("proj-1", page).await.unwrap();
    let request: v1::DocsListStaleRequest = last_decoded(&state, "docs_list_stale");
    assert_eq!(
        request
            .window
            .unwrap()
            .target
            .unwrap()
            .project_id
            .as_deref(),
        Some("proj-1")
    );

    let counts = |state: &MockState| {
        [
            "docs_for_files",
            "docs_search",
            "docs_read",
            "docs_list_stale",
        ]
        .map(|m| state.call_count(m))
    };
    store.docs_for_files("proj-1", vec![]).await.unwrap();
    let request: v1::DocsForFilesRequest = last_decoded(&state, "docs_for_files");
    assert!(
        request.paths.is_empty(),
        "an empty path list reaches the daemon as the invariant-docs query"
    );
    let before = counts(&state);
    assert!(
        store
            .docs_for_files("proj-1", vec![" ".into()])
            .await
            .is_err()
    );
    assert!(
        store
            .docs_for_files("proj-1", vec!["a".into(), " ".into()])
            .await
            .is_err()
    );
    assert!(
        store
            .docs_search("proj-1", " ", None, v1::PageRequest::default())
            .await
            .is_err()
    );
    assert!(store.docs_read("proj-1", "", false, None).await.is_err());
    assert!(
        store
            .docs_read("proj-1", "doc-1", true, Some("Intro".into()))
            .await
            .is_err()
    );
    assert_eq!(counts(&state), before, "nothing reached the transport");
    store.close();
}

#[tokio::test]
async fn docs_commands_bind_the_outbox_and_settle_receipts() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());

    let receipt =
        done(store.docs_upsert("proj-1", "domain/overview.md", b"# Overview".to_vec(), 2)).await;
    let request: v1::DocsUpsertRequest = last_decoded(&state, "docs_upsert");
    let meta = request.meta.clone().unwrap();
    assert!(!meta.client_request_id.is_empty());
    assert_eq!(receipt.client_request_id, meta.client_request_id);
    assert_eq!(meta.device_id, DEVICE);
    assert_eq!(meta.target.unwrap().project_id.as_deref(), Some("proj-1"));
    assert_eq!(request.rel_path, "domain/overview.md");
    assert_eq!(request.body, b"# Overview");
    assert_eq!(request.expected_revision, 2);

    done(store.docs_mark_verified("proj-1", "doc-1", "abcdef1")).await;
    let request: v1::DocsMarkVerifiedRequest = last_decoded(&state, "docs_mark_verified");
    assert_eq!(
        (request.doc_id.as_str(), request.commit.as_str()),
        ("doc-1", "abcdef1")
    );
    assert_eq!(
        request.meta.unwrap().target.unwrap().project_id.as_deref(),
        Some("proj-1")
    );

    done(store.docs_rebuild_index("proj-1")).await;
    let request: v1::DocsRebuildIndexRequest = last_decoded(&state, "docs_rebuild_index");
    assert_eq!(
        request.meta.unwrap().target.unwrap().project_id.as_deref(),
        Some("proj-1")
    );

    done(store.set_project_repo("proj-1", "/srv/repo")).await;
    let request: v1::SetProjectRepoRequest = last_decoded(&state, "set_project_repo");
    assert_eq!(
        (request.project_id.as_str(), request.repo_root.as_str()),
        ("proj-1", "/srv/repo")
    );
    assert!(store.snapshot().pending.is_empty(), "receipts settled");

    let sent = |state: &MockState| {
        [
            "docs_upsert",
            "docs_mark_verified",
            "docs_rebuild_index",
            "set_project_repo",
        ]
        .map(|m| state.call_count(m))
    };
    let before = sent(&state);
    assert!(
        store
            .docs_upsert("proj-1", "../x.md", vec![], 0)
            .await
            .is_err()
    );
    assert!(
        store
            .docs_upsert("proj-1", "notes.txt", vec![], 0)
            .await
            .is_err()
    );
    assert!(
        store
            .docs_upsert("proj-1", "a.md", vec![0; 64 * 1024 + 1], 0)
            .await
            .is_err()
    );
    assert!(
        store
            .docs_mark_verified("proj-1", "doc/1", "abcdef1")
            .await
            .is_err()
    );
    assert!(
        store
            .docs_mark_verified("proj-1", "doc-1", "xyz")
            .await
            .is_err()
    );
    assert!(store.set_project_repo("", "/srv/repo").await.is_err());
    assert!(store.set_project_repo("proj-1", " ").await.is_err());
    assert_eq!(
        sent(&state),
        before,
        "invalid commands never reach the outbox"
    );
    assert!(store.snapshot().pending.is_empty());
    store.close();
}

#[tokio::test]
async fn upload_artifact_carries_thread_and_mission_scope() {
    let (client, state) = mock_with_state();
    state.responses.lock().upload_artifact = Some(Ok(v1::UploadArtifactResponse {
        artifact_ref: ref_of("artifacts", "art-1", 1),
        sha256: digest(),
        size_bytes: 2,
    }));
    let store = AkortStore::new(client, scope());

    let uploaded = store
        .upload_artifact(
            "text/plain",
            "a.txt",
            b"hi".to_vec(),
            Some(THREAD_COORDINATOR.into()),
            Some(MISSION_LIVE.into()),
        )
        .await
        .unwrap();
    assert_eq!(rid_of(&uploaded.artifact_ref), "art-1");
    let request: v1::UploadArtifactRequest = last_decoded(&state, "upload_artifact");
    let scoped = request.target.unwrap();
    assert_eq!(scoped.environment_id, target().environment_id);
    assert_eq!(scoped.thread_id.as_deref(), Some(THREAD_COORDINATOR));
    assert_eq!(scoped.mission_id.as_deref(), Some(MISSION_LIVE));
    assert_eq!(request.thread_id.as_deref(), Some(THREAD_COORDINATOR));
    assert_eq!(request.data, b"hi");

    store
        .upload_artifact("text/plain", "b.txt", vec![], None, None)
        .await
        .unwrap();
    let request: v1::UploadArtifactRequest = last_decoded(&state, "upload_artifact");
    assert_eq!(request.target.unwrap().thread_id, None);

    store
        .upload_artifact("text/plain", "", vec![1], None, None)
        .await
        .unwrap();
    let request: v1::UploadArtifactRequest = last_decoded(&state, "upload_artifact");
    assert_eq!(request.filename, "", "an anonymous upload is accepted");

    let before = state.call_count("upload_artifact");
    assert!(
        store
            .upload_artifact("nonsense", "a.txt", vec![], None, None)
            .await
            .is_err()
    );
    for bad in ["../a.txt", "a/b", "a\\b", "a\nb", &"n".repeat(513)] {
        assert!(
            store
                .upload_artifact("text/plain", bad, vec![], None, None)
                .await
                .is_err(),
            "name {bad:?}"
        );
    }
    assert_eq!(state.call_count("upload_artifact"), before);
    store.close();
}

#[tokio::test]
async fn send_with_attachments_validates_refs_before_anything_is_staged() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());
    let artifact = ref_of("artifacts", "art-1", 1).unwrap();
    let message = ref_of("staged", "msg-1", 1).unwrap();

    let receipt = done(store.send_with_attachments(
        THREAD_COORDINATOR,
        message.clone(),
        vec![artifact.clone()],
    ))
    .await;
    let request: v1::SendRequest = last_decoded(&state, "send");
    let meta = request.meta.clone().unwrap();
    assert_eq!(receipt.client_request_id, meta.client_request_id);
    assert_eq!(
        meta.target.unwrap().thread_id.as_deref(),
        Some(THREAD_COORDINATOR)
    );
    assert_eq!(rid_of(&request.message_ref), "msg-1");
    assert_eq!(request.attachment_refs, vec![artifact.clone()]);

    assert!(
        store
            .send_with_attachments("", message.clone(), vec![artifact.clone()])
            .await
            .is_err()
    );
    assert!(
        store
            .send_with_attachments(
                THREAD_COORDINATOR,
                message.clone(),
                vec![artifact.clone(), artifact.clone()]
            )
            .await
            .is_err()
    );
    assert_eq!(state.call_count("send"), 1);

    done(store.send_message_with_attachments(
        THREAD_COORDINATOR,
        "look at this",
        vec![artifact.clone()],
    ))
    .await;
    assert_eq!(
        state.call_count("stage_batch"),
        1,
        "the body is staged once"
    );
    let request: v1::SendRequest = last_decoded(&state, "send");
    assert!(!rid_of(&request.message_ref).is_empty());
    assert_eq!(request.attachment_refs, vec![artifact.clone()]);

    let imports = ref_of("imports", "imp-1", 1).unwrap();
    assert!(
        store
            .send_message_with_attachments(THREAD_COORDINATOR, "x", vec![imports])
            .await
            .is_err()
    );
    assert!(
        store
            .send_message_with_attachments("", "x", vec![artifact.clone()])
            .await
            .is_err()
    );
    assert!(
        store
            .send_message_with_attachments(
                THREAD_COORDINATOR,
                "x",
                vec![artifact.clone(), artifact]
            )
            .await
            .is_err()
    );
    assert_eq!(
        state.call_count("stage_batch"),
        1,
        "bad refs never stage an orphan body"
    );
    assert_eq!(state.call_count("send"), 2);
    assert!(store.snapshot().pending.is_empty());
    store.close();
}

#[tokio::test]
async fn register_push_token_registers_and_unregisters_devices() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());

    done(store.register_push_token(
        "phone-1",
        "ios",
        "apns-token",
        None,
        Some("app.akort".into()),
        false,
    ))
    .await;
    let request: v1::RegisterPushTokenRequest = last_decoded(&state, "register_push_token");
    assert_eq!(
        (
            request.device_id.as_str(),
            request.platform.as_str(),
            request.token.as_str()
        ),
        ("phone-1", "ios", "apns-token")
    );
    assert_eq!(request.topic.as_deref(), Some("app.akort"));
    assert!(!request.unregister);
    assert!(!request.meta.unwrap().client_request_id.is_empty());

    done(store.register_push_token(
        "phone-2",
        "android",
        "fcm-token",
        Some("https://push.example".into()),
        None,
        false,
    ))
    .await;
    let request: v1::RegisterPushTokenRequest = last_decoded(&state, "register_push_token");
    assert_eq!(request.platform, "android");
    assert_eq!(request.endpoint.as_deref(), Some("https://push.example"));

    done(store.register_push_token("phone-1", "", "", None, None, true)).await;
    assert!(last_decoded::<v1::RegisterPushTokenRequest>(&state, "register_push_token").unregister);

    assert!(
        store
            .register_push_token("phone-1", "windows", "tok", None, None, false)
            .await
            .is_err()
    );
    assert!(
        store
            .register_push_token("phone-1", "ios", "", None, None, false)
            .await
            .is_err()
    );
    assert!(
        store
            .register_push_token("", "ios", "tok", None, None, false)
            .await
            .is_err()
    );
    assert_eq!(state.call_count("register_push_token"), 3);
    assert!(store.snapshot().pending.is_empty());
    store.close();
}

#[tokio::test]
async fn launch_local_account_login_by_source_or_provider() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());

    done(store.launch_local_account_login("src-1", "", None, None)).await;
    let request: v1::LaunchLocalAccountLoginRequest =
        last_decoded(&state, "launch_local_account_login");
    assert_eq!(request.source_id, "src-1");
    assert!(request.provider_key.is_empty());

    done(store.launch_local_account_login(
        "",
        "claude",
        Some("work".into()),
        Some("http://127.0.0.1:1/cb".into()),
    ))
    .await;
    let request: v1::LaunchLocalAccountLoginRequest =
        last_decoded(&state, "launch_local_account_login");
    assert_eq!(request.provider_key, "claude");
    assert_eq!(request.login_profile.as_deref(), Some("work"));
    assert_eq!(
        request.callback_uri.as_deref(),
        Some("http://127.0.0.1:1/cb")
    );
    assert!(!request.meta.unwrap().client_request_id.is_empty());

    assert!(
        store
            .launch_local_account_login("", "", None, None)
            .await
            .is_err()
    );
    assert!(
        store
            .launch_local_account_login("", "nope", None, None)
            .await
            .is_err()
    );
    assert_eq!(request.account_name, None);
    assert_eq!(state.call_count("launch_local_account_login"), 2);

    done(store.launch_named_account_login("codex", "Client work")).await;
    let request: v1::LaunchLocalAccountLoginRequest =
        last_decoded(&state, "launch_local_account_login");
    assert_eq!(request.account_name.as_deref(), Some("Client work"));
    assert_eq!(request.provider_key, "codex");
    assert!(request.source_id.is_empty());
    for (provider, name) in [("codex", "a/b"), ("codex", " "), ("", "Work")] {
        let refused = store.launch_named_account_login(provider, name).await;
        assert!(matches!(refused, Err(ClientError::InvalidArgument(_))));
    }
    assert_eq!(state.call_count("launch_local_account_login"), 3);
    store.close();
}

#[tokio::test]
async fn mint_bridge_token_carries_a_fresh_identity_and_validates_input() {
    let (client, state) = mock_with_state();
    state.responses.lock().mint_bridge_token = Some(Ok(v1::MintBridgeTokenResponse {
        token_id: "tok-1".into(),
        token_path: "/tmp/tok-1".into(),
        ..Default::default()
    }));
    let store = AkortStore::new(client, scope());

    let minted = store
        .mint_bridge_token("profile-1", Some(60))
        .await
        .unwrap();
    assert_eq!(minted.token_id, "tok-1");
    store.mint_bridge_token("profile-1", None).await.unwrap();
    let requests: Vec<v1::MintBridgeTokenRequest> = state
        .recorded("mint_bridge_token")
        .iter()
        .map(|p| decode(p))
        .collect();
    assert_eq!(requests.len(), 2);
    let meta = requests[0].meta.clone().unwrap();
    assert!(!meta.client_request_id.is_empty());
    assert_eq!(meta.device_id, DEVICE);
    assert_eq!(meta.target.unwrap().environment_id, target().environment_id);
    assert_eq!(meta.expected_revision, 0);
    assert_eq!(requests[0].profile_id, "profile-1");
    assert_eq!(requests[0].ttl_secs, Some(60));
    assert_eq!(requests[1].ttl_secs, None);
    assert_ne!(
        requests[1].meta.as_ref().unwrap().client_request_id,
        meta.client_request_id,
        "every mint is a distinct request"
    );

    assert!(store.mint_bridge_token("", Some(60)).await.is_err());
    assert!(
        store
            .mint_bridge_token("bad:profile", Some(60))
            .await
            .is_err()
    );
    assert!(store.mint_bridge_token("profile-1", Some(0)).await.is_err());
    assert_eq!(state.call_count("mint_bridge_token"), 2);
    store.close();
}
