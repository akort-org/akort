use super::*;

fn ref_ids<'a>(refs: impl Iterator<Item = Option<&'a v1::Ref>>) -> Vec<String> {
    refs.map(|r| r.map(|r| r.id.clone()).unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn markers_changes_and_hunks_list_real_rows_within_scope() {
    let dir = TestDir::new("rpc-matrix-pr-projections");
    let live = Live::start(open_seeded(&dir, clock())).await;
    live.daemon
        .host(|tx| {
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "transcript-marker-matrix", 1)),
                thread_id: ids::THREAD_MAP_VIEW.into(),
                turn_id: "turn-marker".into(),
                ordinal: 9_000,
                body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
                    marker_id: "marker-matrix".into(),
                    label: "Checkpoint".into(),
                })),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("marker");
    host_sql(
        &live.daemon,
        "INSERT INTO pr_changes (file_id, pr_id, path, old_path, change_kind, additions, deletions, hunk_count, revision, updated_at_ms) VALUES
           ('file-193-a', 'pr-193', 'src/tiles/cache.rs', NULL, 'modified', 12, 3, 1, 2, 0),
           ('file-92-a', 'pr-92', 'src/export.rs', 'src/old_export.rs', 'renamed', 1, 1, 1, 1, 0);
         INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, revision, updated_at_ms) VALUES
           ('hunk-193-a', 'file-193-a', 'pr-193', 0, 10, 3, 10, 12, 'artifacts', 'artifact-hunk', 1, 0),
           ('hunk-92-a', 'file-92-a', 'pr-92', 0, 1, 1, 1, 1, '', '', 1, 0);",
    )
    .await;

    let markers = live
        .missions(&live.owner())
        .list_markers(v1::ListMarkersRequest {
            window: thread_window(Some(ids::THREAD_MAP_VIEW), None),
        })
        .await
        .expect("owner lists markers")
        .into_inner()
        .rows;
    assert_eq!(markers.len(), 1, "{markers:?}");
    assert_eq!(markers[0].label, "Checkpoint");
    assert_eq!(markers[0].ordinal, 9_000);
    assert_eq!(
        markers[0].r#ref.as_ref().map(|r| r.id.as_str()),
        Some("marker-matrix")
    );
    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    let foreign_markers = live
        .missions(&foreign.caller)
        .list_markers(v1::ListMarkersRequest { window: win() })
        .await
        .map(|r| r.into_inner().rows)
        .unwrap_or_default();
    assert!(
        foreign_markers
            .iter()
            .all(|m| m.thread_id != ids::THREAD_MAP_VIEW),
        "{foreign_markers:?}"
    );

    let mut owner_pr = PrServiceClient::with_interceptor(live.channel.clone(), live.owner());
    let changes = owner_pr
        .list_changes(v1::ListChangesRequest {
            window: win(),
            pr_id: String::new(),
        })
        .await
        .expect("owner changes")
        .into_inner();
    assert_eq!(
        ref_ids(changes.rows.iter().map(|f| f.r#ref.as_ref())),
        vec!["file-193-a", "file-92-a"]
    );
    let renamed = &changes.rows[1];
    assert_eq!(renamed.change, Some(v1::FileChangeKind::Renamed as i32));
    assert_eq!(renamed.old_path.as_deref(), Some("src/old_export.rs"));
    assert!(changes.at.is_some() && changes.page.is_some());
    let one_pr = owner_pr
        .list_changes(v1::ListChangesRequest {
            window: win(),
            pr_id: ids::PR_193.into(),
        })
        .await
        .expect("owner pr changes")
        .into_inner();
    assert_eq!(
        ref_ids(one_pr.rows.iter().map(|f| f.r#ref.as_ref())),
        vec!["file-193-a"]
    );
    assert_eq!(one_pr.rows[0].r#ref.as_ref().map(|r| r.revision), Some(2));

    let hunks = owner_pr
        .list_hunks(v1::ListHunksRequest {
            window: win(),
            file_id: "file-193-a".into(),
        })
        .await
        .expect("owner hunks")
        .into_inner();
    assert_eq!(
        ref_ids(hunks.rows.iter().map(|h| h.r#ref.as_ref())),
        vec!["hunk-193-a"]
    );
    assert_eq!((hunks.rows[0].old_start, hunks.rows[0].new_lines), (10, 12));
    assert_eq!(
        hunks.rows[0].body_ref.as_ref().map(|r| r.id.as_str()),
        Some("artifact-hunk")
    );
    let all_hunks = owner_pr
        .list_hunks(v1::ListHunksRequest {
            window: win(),
            file_id: String::new(),
        })
        .await
        .expect("all hunks")
        .into_inner();
    assert_eq!(all_hunks.rows.len(), 2);
    assert!(
        all_hunks
            .rows
            .iter()
            .find(|h| h.file_id == "file-92-a")
            .is_some_and(|h| h.body_ref.is_none())
    );

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent_pr =
        PrServiceClient::with_interceptor(live.channel.clone(), coordinator.caller.clone());
    let agent_changes = agent_pr
        .list_changes(v1::ListChangesRequest {
            window: win(),
            pr_id: String::new(),
        })
        .await
        .expect("agent changes")
        .into_inner();
    assert_eq!(
        ref_ids(agent_changes.rows.iter().map(|f| f.r#ref.as_ref())),
        vec!["file-193-a"],
        "a laneless PR stays hidden from agents"
    );
    let agent_hunks = agent_pr
        .list_hunks(v1::ListHunksRequest {
            window: win(),
            file_id: String::new(),
        })
        .await
        .expect("agent hunks")
        .into_inner();
    assert_eq!(
        ref_ids(agent_hunks.rows.iter().map(|h| h.r#ref.as_ref())),
        vec!["hunk-193-a"]
    );
    live.shutdown().await;
}

fn agent_mission_of(daemon: &AkortDaemon, agent_id: &str) -> String {
    daemon
        .read(|s| {
            s.internal
                .agents
                .get(agent_id)
                .map(|m| m.mission_id.clone())
        })
        .expect("seeded agent mission")
}

#[tokio::test]
async fn upload_artifact_lifts_the_grpc_cap_and_refuses_degenerate_media_and_scope() {
    let dir = TestDir::new("rpc-matrix-upload-edges");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let big: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let uploaded = upload_ok(&live, &big).await;
    assert_eq!(uploaded.size_bytes, big.len() as u64);
    let artifact_id = uploaded.artifact_ref.expect("artifact ref").id;
    let (fetched, sha) = fetch_bytes(&live, &artifact_id).await;
    assert_eq!(fetched.len(), big.len());
    assert!(fetched == big, "5 MiB upload round-trips byte for byte");
    assert_eq!(sha, sha256_hex(&big));

    let empty = upload_ok(&live, &[]).await;
    let (fetched, _) = fetch_bytes(&live, &empty.artifact_ref.expect("empty ref").id).await;
    assert!(fetched.is_empty());

    let mut artifacts = ArtifactServiceClient::with_interceptor(live.channel.clone(), live.owner());
    for media_type in [
        "/",
        "text/",
        "/plain",
        "text/plain ",
        " text/plain",
        "text /plain",
        "text/plain/extra",
        MANIFEST_MEDIA_TYPE,
    ] {
        assert_code(
            artifacts
                .upload_artifact(upload(media_type, "a.txt", b"x".to_vec()))
                .await,
            Code::InvalidArgument,
            &format!("media_type {media_type:?}"),
        );
    }

    let foreign_mission = agent_mission_of(&live.daemon, SR_ROOT);
    assert_ne!(foreign_mission, ids::MISSION_LIVE);
    let scoped = |mission: Option<&str>, target_mission: Option<&str>| v1::UploadArtifactRequest {
        mission_id: mission.map(str::to_owned),
        target: Some(v1::Target {
            mission_id: target_mission.map(str::to_owned),
            ..local()
        }),
        ..upload("text/plain", "a.txt", b"x".to_vec())
    };
    assert_code(
        artifacts
            .upload_artifact(scoped(Some(ids::MISSION_LIVE), Some(&foreign_mission)))
            .await,
        Code::InvalidArgument,
        "mission_id disagrees with target.mission_id",
    );
    let mut threaded = upload("text/plain", "a.txt", b"x".to_vec());
    threaded.thread_id = Some(ids::THREAD_COORDINATOR.into());
    threaded.target = Some(v1::Target {
        thread_id: Some("thread-other".into()),
        ..local()
    });
    assert_code(
        artifacts.upload_artifact(threaded).await,
        Code::InvalidArgument,
        "thread_id disagrees with target.thread_id",
    );

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent_artifacts =
        ArtifactServiceClient::with_interceptor(live.channel.clone(), coordinator.caller.clone());
    agent_artifacts
        .upload_artifact(scoped(Some(""), Some(ids::MISSION_LIVE)))
        .await
        .expect("agent uploads into its own mission");
    assert_code(
        agent_artifacts
            .upload_artifact(scoped(Some(""), Some(&foreign_mission)))
            .await,
        Code::PermissionDenied,
        "empty mission_id no longer masks a foreign target.mission_id",
    );
    live.shutdown().await;
}

async fn agent_stage_body(live: &Live, agent: &Agent, text: &str) -> v1::Ref {
    live.missions(&agent.caller)
        .stage_batch(v1::StageBatchRequest {
            meta: agent.meta(coordinator_target()),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
            chunk: text.as_bytes().to_vec(),
            final_chunk: true,
        })
        .await
        .expect("agent stages")
        .into_inner()
        .result
        .expect("staged ref")
}

async fn put_artifact(daemon: &AkortDaemon, id: &'static str, author: &'static str) -> v1::Ref {
    daemon
        .host(move |tx| {
            let artifact_ref = tx.make_ref("artifacts", id, 1);
            tx.put(v1::Artifact {
                r#ref: Some(artifact_ref.clone()),
                source_revision: format!("{id}.txt"),
                digest: format!("sha256:{}", sha256_hex(id.as_bytes())),
                media_type: "text/plain".into(),
                size_bytes: id.len() as u64,
                author_id: author.into(),
            });
            Ok(artifact_ref)
        })
        .await
        .expect("host")
        .expect("artifact")
}

#[tokio::test]
async fn send_with_attachments_refuses_unreadable_duplicate_and_offhost_refs() {
    let dir = TestDir::new("rpc-matrix-send-attachment-scope");
    let live = Live::start(open_seeded(&dir, clock())).await;
    idle_coordinator(&live.daemon).await;
    let owner_ref = upload_ok(&live, b"owner-only bytes")
        .await
        .artifact_ref
        .expect("owner artifact");
    let foreign_ref = put_artifact(&live.daemon, "artifact-foreign", SR_ROOT).await;
    let own_ref = put_artifact(&live.daemon, "artifact-own", ids::AGENT_COORDINATOR).await;
    let send =
        |meta: Option<v1::CommandMeta>, message_ref: v1::Ref, refs: Vec<v1::Ref>| v1::SendRequest {
            meta,
            message_ref: Some(message_ref),
            attachment_refs: refs,
            ..Default::default()
        };
    let before = thread_items(&live.daemon);

    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent = live.missions(&coordinator.caller);
    let missing = v1::Ref {
        kind: "artifacts".into(),
        id: "artifact-missing".into(),
        ..Default::default()
    };
    for (reference, what) in [
        (owner_ref.clone(), "owner artifact"),
        (foreign_ref, "cross-mission artifact"),
        (missing, "missing artifact answers like an unreadable one"),
    ] {
        let body = agent_stage_body(&live, &coordinator, what).await;
        let outcome = agent
            .send(send(
                coordinator.meta(coordinator_target()),
                body,
                vec![reference],
            ))
            .await
            .expect("agent send answers with a receipt")
            .into_inner();
        assert_eq!(
            phase(&outcome),
            v1::ReceiptPhase::Rejected,
            "{what}: {outcome:?}"
        );
        assert_eq!(
            issue(&outcome),
            Some(v1::IssueCode::PermissionDenied),
            "{what}"
        );
    }
    assert_eq!(thread_items(&live.daemon), before);

    let mut owner = live.missions(&live.owner());
    let offhost = v1::Ref {
        environment_id: "env-elsewhere".into(),
        ..owner_ref.clone()
    };
    let too_many: Vec<v1::Ref> = (0..=akort_proto::MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| v1::Ref {
            id: format!("artifact-{i}"),
            ..owner_ref.clone()
        })
        .collect();
    for (refs, what) in [
        (vec![offhost], "non-local environment_id"),
        (
            vec![owner_ref.clone(), owner_ref.clone()],
            "duplicate attachment refs",
        ),
        (too_many, "more than MAX_ATTACHMENTS_PER_ITEM refs"),
    ] {
        let body = stage_body(&live, what).await;
        assert_refused(
            owner
                .send(send(meta(coordinator_target(), 0), body, refs))
                .await,
            v1::IssueCode::InvalidArgument,
            what,
        );
    }
    assert_eq!(thread_items(&live.daemon), before);
    assert_eq!(
        count(&live.daemon, "SELECT COUNT(*) FROM transcript_attachments"),
        0
    );

    let body = agent_stage_body(&live, &coordinator, "agent attaches its own artifact").await;
    let receipt = agent
        .send(send(
            coordinator.meta(coordinator_target()),
            body,
            vec![own_ref],
        ))
        .await
        .expect("agent send")
        .into_inner();
    assert_accepted(&receipt);
    assert_eq!(thread_items(&live.daemon), before + 1);
    live.shutdown().await;
}

#[tokio::test]
async fn register_push_token_binds_a_device_to_its_own_slot() {
    let dir = TestDir::new("rpc-matrix-push-token-binding");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let request =
        |meta: Option<v1::CommandMeta>, device: &str, token: &str| v1::RegisterPushTokenRequest {
            meta,
            device_id: device.into(),
            platform: "ios".into(),
            token: token.into(),
            endpoint: Some("https://relay.example.test/cap-secret-path".into()),
            topic: Some("dev.akort.app".into()),
            unregister: false,
        };
    let phone_meta = || {
        meta(local(), 0).map(|mut m| {
            m.device_id = ids::DEVICE_PHONE.into();
            m
        })
    };
    let token_of = |device: &str| -> Option<String> {
        query_one(
            &live.daemon,
            "SELECT token_ciphertext_or_opaque FROM push_tokens WHERE device_id = ?1",
            [device],
        )
    };
    let mut owner = EnvironmentServiceClient::with_interceptor(live.channel.clone(), live.owner());
    let mut phone =
        EnvironmentServiceClient::with_interceptor(live.channel.clone(), Caller::phone());

    let owner_request = request(meta(local(), 0), ids::DEVICE_PHONE, "owner-push-secret");
    let owner_request_id = owner_request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let registered = owner
        .register_push_token(owner_request)
        .await
        .expect("owner registers the phone slot")
        .into_inner();
    assert_eq!(
        phase(&registered),
        v1::ReceiptPhase::Completed,
        "{registered:?}"
    );
    let ledger: Vec<u8> = query_one(
        &live.daemon,
        "SELECT request FROM receipts WHERE client_request_id = ?1",
        [&owner_request_id],
    )
    .expect("receipt row");
    for secret in [&b"owner-push-secret"[..], b"cap-secret-path"] {
        assert!(
            !ledger.windows(secret.len()).any(|w| w == secret),
            "the ledger never stores {}",
            String::from_utf8_lossy(secret)
        );
    }

    assert_refused(
        phone
            .register_push_token(request(phone_meta(), "device-other", "hijack"))
            .await,
        v1::IssueCode::PermissionDenied,
        "device registers another device's slot",
    );
    assert_eq!(token_of("device-other"), None);

    let updated = phone
        .register_push_token(request(
            phone_meta(),
            ids::DEVICE_PHONE,
            "phone-push-secret",
        ))
        .await
        .expect("phone updates its own slot")
        .into_inner();
    assert_eq!(phase(&updated), v1::ReceiptPhase::Completed, "{updated:?}");
    assert_eq!(
        token_of(ids::DEVICE_PHONE).as_deref(),
        Some("phone-push-secret")
    );

    let unregister = |device: &str| v1::RegisterPushTokenRequest {
        platform: String::new(),
        token: String::new(),
        unregister: true,
        ..request(phone_meta(), device, "")
    };
    owner
        .register_push_token(request(meta(local(), 0), "device-other", "owner-other"))
        .await
        .expect("owner registers another slot");
    assert_refused(
        phone.register_push_token(unregister("device-other")).await,
        v1::IssueCode::PermissionDenied,
        "device unregisters another device's slot",
    );
    assert_eq!(token_of("device-other").as_deref(), Some("owner-other"));
    let removed = phone
        .register_push_token(unregister(ids::DEVICE_PHONE))
        .await
        .expect("phone unregisters its own slot")
        .into_inner();
    assert_eq!(phase(&removed), v1::ReceiptPhase::Completed, "{removed:?}");
    assert_eq!(token_of(ids::DEVICE_PHONE), None);
    live.shutdown().await;
}

fn page_window(page_token: String) -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(local()),
        page: Some(v1::PageRequest {
            page_size: 1,
            page_token,
        }),
        ..Default::default()
    })
}

#[tokio::test]
async fn changes_and_hunks_page_one_row_at_a_time_without_dropping_prefix_siblings() {
    let dir = TestDir::new("rpc-matrix-pr-paging");
    let live = Live::start(open_seeded(&dir, clock())).await;
    host_sql(
        &live.daemon,
        "INSERT INTO pr_changes (file_id, pr_id, path, old_path, change_kind, additions, deletions, hunk_count, revision, updated_at_ms) VALUES
           ('f-1', 'pr-193', 'README', NULL, 'modified', 1, 0, 2, 1, 0),
           ('f-1-a', 'pr-193', 'README.md', NULL, 'modified', 1, 0, 1, 1, 0),
           ('file-readme-dir', 'pr-193', 'README/x', NULL, 'added', 1, 0, 1, 1, 0);
         INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, revision, updated_at_ms) VALUES
           ('hunk-f1-0', 'f-1', 'pr-193', 0, 1, 1, 1, 1, '', '', 1, 0),
           ('hunk-f1-1', 'f-1', 'pr-193', 1, 5, 1, 5, 1, '', '', 1, 0),
           ('hunk-f1a-0', 'f-1-a', 'pr-193', 0, 1, 1, 1, 1, '', '', 1, 0);",
    )
    .await;
    let mut pr = PrServiceClient::with_interceptor(live.channel.clone(), live.owner());

    let (mut files, mut token) = (Vec::new(), String::new());
    for _ in 0..64 {
        let page = pr
            .list_changes(v1::ListChangesRequest {
                window: page_window(token),
                pr_id: ids::PR_193.into(),
            })
            .await
            .expect("changes page")
            .into_inner();
        assert!(page.rows.len() <= 1);
        files.extend(page.rows.iter().map(|f| f.path.clone()));
        let info = page.page.expect("page info");
        if !info.has_more {
            break;
        }
        token = info.next_page_token;
    }
    let expected_files: Option<i64> = query_one(
        &live.daemon,
        "SELECT COUNT(*) FROM pr_changes WHERE pr_id = ?1",
        [ids::PR_193],
    );
    assert_eq!(
        files.len() as i64,
        expected_files.expect("count"),
        "{files:?}"
    );
    let readmes: Vec<&str> = files
        .iter()
        .map(String::as_str)
        .filter(|p| p.starts_with("README"))
        .collect();
    assert_eq!(readmes, ["README", "README.md", "README/x"]);

    let (mut hunks, mut token) = (Vec::new(), String::new());
    for _ in 0..64 {
        let page = pr
            .list_hunks(v1::ListHunksRequest {
                window: page_window(token),
                file_id: String::new(),
            })
            .await
            .expect("hunks page")
            .into_inner();
        assert!(page.rows.len() <= 1);
        hunks.extend(ref_ids(page.rows.iter().map(|h| h.r#ref.as_ref())));
        let info = page.page.expect("page info");
        if !info.has_more {
            break;
        }
        token = info.next_page_token;
    }
    let expected_hunks: Option<i64> = query_one(&live.daemon, "SELECT COUNT(*) FROM pr_hunks", []);
    assert_eq!(
        hunks.len() as i64,
        expected_hunks.expect("count"),
        "{hunks:?}"
    );
    let ours: Vec<&str> = hunks
        .iter()
        .map(String::as_str)
        .filter(|id| id.starts_with("hunk-f1"))
        .collect();
    assert_eq!(ours, ["hunk-f1-0", "hunk-f1-1", "hunk-f1a-0"]);
    live.shutdown().await;
}

#[tokio::test]
async fn project_service_rpcs_enforce_owner_phone_and_agent_authz() {
    let dir = TestDir::new("rpc-matrix-project-service-authz");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let project_target = v1::Target {
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..local()
    };
    let phone_meta = |target: v1::Target, expected_revision: u64| {
        meta(target, expected_revision).map(|mut m| {
            m.device_id = ids::DEVICE_PHONE.into();
            m
        })
    };

    // Owner succeeds on all 5 ProjectService RPCs.
    let mut owner_proj = live.projects(&live.owner());
    let got = owner_proj
        .get_project(v1::GetProjectRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("owner GetProject")
        .into_inner();
    let rev = got
        .project
        .as_ref()
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.revision)
        .expect("project rev");
    let listed = owner_proj
        .list_projects(v1::ListProjectRecordsRequest {
            window: win(),
            archive_filter: Some(v1::ProjectArchiveFilter::All as i32),
        })
        .await
        .expect("owner ListProjects")
        .into_inner();
    assert!(!listed.rows.is_empty());
    let _fav = owner_proj
        .get_project_favicon(v1::GetProjectFaviconRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("owner GetProjectFavicon");
    let upserted = owner_proj
        .upsert_project(v1::UpsertProjectRequest {
            meta: meta(local(), 0),
            name: "Matrix Project".into(),
            workspace_ref: None,
            settings: None,
        })
        .await
        .expect("owner UpsertProject")
        .into_inner();
    assert_accepted(&upserted);
    let updated = owner_proj
        .update_project(v1::UpdateProjectRequest {
            meta: meta(project_target.clone(), rev),
            archived: Some(false),
            ..Default::default()
        })
        .await
        .expect("owner UpdateProject")
        .into_inner();
    assert_accepted(&updated);
    let rev = updated.revision;

    // Phone reads and edits non-fs metadata, but is denied host-fs mutations.
    let mut phone_proj = live.projects(&Caller::phone());
    phone_proj
        .get_project(v1::GetProjectRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("phone GetProject");
    phone_proj
        .list_projects(v1::ListProjectRecordsRequest {
            window: win(),
            archive_filter: None,
        })
        .await
        .expect("phone ListProjects");
    phone_proj
        .get_project_favicon(v1::GetProjectFaviconRequest {
            target: Some(project_target.clone()),
        })
        .await
        .expect("phone GetProjectFavicon");
    let phone_ok = phone_proj
        .update_project(v1::UpdateProjectRequest {
            meta: phone_meta(project_target.clone(), rev),
            archived: Some(true),
            ..Default::default()
        })
        .await
        .expect("phone non-fs UpdateProject")
        .into_inner();
    assert_accepted(&phone_ok);
    assert_code(
        phone_proj
            .update_project(v1::UpdateProjectRequest {
                meta: phone_meta(project_target.clone(), phone_ok.revision),
                set_tracked_folders: true,
                tracked_folders: vec![],
                ..Default::default()
            })
            .await,
        Code::PermissionDenied,
        "phone UpdateProject with set_tracked_folders",
    );
    assert_code(
        phone_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(local(), 0),
                name: "Phone WS".into(),
                workspace_ref: Some(v1::Ref {
                    kind: "workspaces".into(),
                    id: "ws-1".into(),
                    ..Default::default()
                }),
                settings: None,
            })
            .await,
        Code::PermissionDenied,
        "phone UpsertProject with workspace_ref",
    );
    assert_code(
        phone_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(local(), 0),
                name: "Phone Folders".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![v1::TrackedFolder {
                        path: "/tmp".into(),
                        name: "tmp".into(),
                    }],
                    ..Default::default()
                }),
            })
            .await,
        Code::PermissionDenied,
        "phone UpsertProject with tracked_folders",
    );
    assert_code(
        phone_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: phone_meta(project_target.clone(), phone_ok.revision),
                name: "Phone Clear Settings".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![],
                    ..Default::default()
                }),
            })
            .await,
        Code::PermissionDenied,
        "phone UpsertProject with empty settings must be denied",
    );

    assert_code(
        phone_proj
            .open_folder(v1::OpenFolderRequest {
                meta: phone_meta(local(), 0),
                path: "/tmp".into(),
            })
            .await,
        Code::PermissionDenied,
        "phone OpenFolder",
    );

    // No caller names a folder binding, and a stored one that was never admitted serves no bytes.
    let unadmitted_dir = TestDir::new("rpc-matrix-unadmitted-fav");
    let unadmitted_path = akort_daemon_kernel::fsutil::strip_windows_verbatim(
        &std::fs::canonicalize(unadmitted_dir.path()).unwrap(),
    );
    std::fs::write(unadmitted_path.join("favicon.svg"), b"<svg>secret</svg>").unwrap();
    let binding = v1::Ref {
        kind: "dir_binding".into(),
        id: unadmitted_path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let bind = |meta: Option<v1::CommandMeta>| v1::UpsertProjectRequest {
        meta,
        name: "Unadmitted".into(),
        workspace_ref: Some(binding.clone()),
        settings: None,
    };
    let project_count = || live.daemon.read(|s| s.rows::<v1::Project>().len());
    let before = project_count();
    assert_code(
        phone_proj
            .upsert_project(bind(phone_meta(local(), 0)))
            .await,
        Code::PermissionDenied,
        "phone UpsertProject with an unadmitted dir_binding",
    );
    assert_refused(
        owner_proj.upsert_project(bind(meta(local(), 0))).await,
        v1::IssueCode::InvalidArgument,
        "owner UpsertProject with an unadmitted dir_binding",
    );
    assert_eq!(
        project_count(),
        before,
        "a refused binding stores no project"
    );
    let stored = binding.clone();
    live.daemon
        .host(move |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", "project-unadmitted", 1)),
                name: "Unadmitted".into(),
                workspace_ref: Some(stored),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("store the unadmitted binding");
    let favicon = phone_proj
        .get_project_favicon(v1::GetProjectFaviconRequest {
            target: Some(v1::Target {
                project_id: Some("project-unadmitted".into()),
                ..local()
            }),
        })
        .await
        .expect("phone GetProjectFavicon on unadmitted dir_binding")
        .into_inner();
    assert!(
        !favicon.found && favicon.data.is_empty(),
        "unadmitted dir_binding must never serve favicon bytes"
    );

    // Agent is denied on all 6 ProjectService RPCs.
    let agent = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let mut agent_proj = live.projects(&agent.caller);
    assert_code(
        agent_proj
            .get_project(v1::GetProjectRequest {
                target: Some(project_target.clone()),
            })
            .await,
        Code::PermissionDenied,
        "agent GetProject",
    );
    assert_code(
        agent_proj
            .list_projects(v1::ListProjectRecordsRequest {
                window: win(),
                archive_filter: None,
            })
            .await,
        Code::PermissionDenied,
        "agent ListProjects",
    );
    assert_code(
        agent_proj
            .get_project_favicon(v1::GetProjectFaviconRequest {
                target: Some(project_target.clone()),
            })
            .await,
        Code::PermissionDenied,
        "agent GetProjectFavicon",
    );
    assert_code(
        agent_proj
            .upsert_project(v1::UpsertProjectRequest {
                meta: agent.meta(local()),
                name: "Agent Proj".into(),
                workspace_ref: None,
                settings: None,
            })
            .await,
        Code::PermissionDenied,
        "agent UpsertProject",
    );
    assert_code(
        agent_proj
            .update_project(v1::UpdateProjectRequest {
                meta: agent.meta(project_target),
                archived: Some(false),
                ..Default::default()
            })
            .await,
        Code::PermissionDenied,
        "agent UpdateProject",
    );
    assert_code(
        agent_proj
            .open_folder(v1::OpenFolderRequest {
                meta: agent.meta(local()),
                path: "/tmp".into(),
            })
            .await,
        Code::PermissionDenied,
        "agent OpenFolder",
    );
    live.shutdown().await;
}
