use super::*;

#[tokio::test]
async fn duplicate_projects_and_mcp_reuse_under_skip_and_disambiguate_under_keep_both() {
    let state = TempDir::new("import-w3a-dup-state");
    let source = TempDir::new("import-w3a-dup-src");
    let workspaces = TempDir::new("import-w3a-dup-ws");
    let repo_dir = workspaces.0.join("repo-a");
    std::fs::create_dir_all(repo_dir.join(".git")).expect("git");
    let plain_dir = workspaces.0.join("plain-b");
    std::fs::create_dir_all(&plain_dir).expect("plain");
    let repo_root = std::fs::canonicalize(&repo_dir)
        .expect("canon")
        .to_string_lossy()
        .into_owned();
    let plain_root = std::fs::canonicalize(&plain_dir)
        .expect("canon")
        .to_string_lossy()
        .into_owned();
    let missing_root = workspaces.0.join("missing").to_string_lossy().into_owned();
    let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

    let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open");
    // Pre-create an Akort project bound to repo_root and an existing MCP server `linear`.
    let existing_project_id = {
        let repo_root_c = repo_root.clone();
        daemon
            .host(move |tx| {
                let id = crate::projects::next_project_id(tx);
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref(PROJECTS, &id, 1)),
                    name: "Existing Repo".into(),
                    workspace_ref: Some(tx.make_ref(REPO_BINDING_KIND, &repo_root_c, 0)),
                    created_at: Some(ts(tx.now)),
                    settings: None,
                });
                bind_repo(tx, &id, &repo_root_c)?;
                tx.put(v1::McpServer {
                    r#ref: Some(tx.make_ref(MCP_SERVERS, "linear", 1)),
                    server_key: "linear".into(),
                    label: "linear".into(),
                    transport_key: "streamable_http".into(),
                    state: Some(v1::McpServerState::Enabled as i32),
                    tool_count: 0,
                    config_ref: Some(tx.make_ref("mcp_server_config", "linear", 1)),
                });
                Ok(id)
            })
            .await
            .expect("host")
            .expect("ok")
    };

    let p1 = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(&daemon, 0),
                source_ref: ref_of("t3_code", &root),
            },
        )
        .await
        .expect("preview")
        .result
        .expect("ref")
        .id;

    let items = crate::internal::store(&daemon)
        .read_sql({
            let p1 = p1.clone();
            move |sql| list_items(sql, &p1, Some("owner"))
        })
        .await
        .expect("items");
    let p_repo_item = items
        .iter()
        .find(|(_, i)| i.title.as_deref() == Some("Repo Proj"))
        .expect("p-repo item");
    assert_eq!(
        p_repo_item.1.disposition,
        Some(v1::ImportItemDisposition::Duplicate as i32)
    );
    let linear_item = items
        .iter()
        .find(|(_, i)| i.title.as_deref() == Some("linear"))
        .expect("linear item");
    assert_eq!(
        linear_item.1.disposition,
        Some(v1::ImportItemDisposition::Duplicate as i32)
    );

    // Stage with Skip and select only the thread under p-repo: it must attach to existing_project_id.
    let clean_thread_path = items
        .iter()
        .find(|(_, i)| i.title.as_deref() == Some("Fix auth"))
        .expect("thread item")
        .1
        .source_path
        .clone();
    let staged = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(&daemon, 1),
                manifest_ref: ref_of(MANIFESTS, &p1),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: vec![clean_thread_path.clone()],
            },
        )
        .await
        .expect("stage");
    assert_completed(&staged);
    let committed = daemon
        .submit(
            &owner(),
            v1::CommitImportRequest {
                meta: cmd_meta(&daemon, 2),
                manifest_ref: ref_of(MANIFESTS, &p1),
            },
        )
        .await
        .expect("commit");
    assert_completed(&committed);
    let mission_ref = committed.result.expect("mission ref");
    daemon.read(|s| {
        let m = s.get::<v1::Mission>(&mission_ref.id).expect("mission");
        assert_eq!(m.project_id, existing_project_id);
        assert_eq!(s.rows::<v1::Project>().len(), 1);
    });

    // Removing via imports/<id> deletes the mission but keeps existing_project_id and linear intact.
    let removed = daemon
        .submit(
            &owner(),
            v1::RemoveImportRequest {
                meta: cmd_meta(&daemon, 3),
                copy_ref: ref_of(MANIFESTS, &p1),
            },
        )
        .await
        .expect("remove by manifest");
    assert_completed(&removed);
    daemon.read(|s| {
        assert!(s.rows::<v1::Mission>().is_empty());
        assert!(s.get::<v1::Project>(&existing_project_id).is_some());
        assert!(s.get::<v1::McpServer>("linear").is_some());
    });

    // KeepBoth disambiguates linear -> linear-2 and allows removing only the new copy.
    let p2 = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(&daemon, 0),
                source_ref: ref_of("t3_code", &root),
            },
        )
        .await
        .expect("preview 2")
        .result
        .expect("ref")
        .id;
    let linear_path = linear_item.1.source_path.clone();
    let st2 = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(&daemon, 1),
                manifest_ref: ref_of(MANIFESTS, &p2),
                duplicate_policy: Some(v1::DuplicatePolicy::KeepBoth as i32),
                selected_item_ids: vec![linear_path],
            },
        )
        .await
        .expect("stage 2");
    assert_completed(&st2);
    let c2 = daemon
        .submit(
            &owner(),
            v1::CommitImportRequest {
                meta: cmd_meta(&daemon, 2),
                manifest_ref: ref_of(MANIFESTS, &p2),
            },
        )
        .await
        .expect("commit 2");
    assert_completed(&c2);
    let linear2_ref = c2.result.expect("mcp ref");
    assert_eq!(
        (linear2_ref.kind.as_str(), linear2_ref.id.as_str()),
        (MCP_SERVERS, "linear-2")
    );
    let rm2 = daemon
        .submit(
            &owner(),
            v1::RemoveImportRequest {
                meta: cmd_meta(&daemon, 3),
                copy_ref: Some(linear2_ref),
            },
        )
        .await
        .expect("remove linear-2");
    assert_completed(&rm2);
    daemon.read(|s| {
        assert!(s.get::<v1::McpServer>("linear").is_some());
        assert!(s.get::<v1::McpServer>("linear-2").is_none());
    });
    daemon.shutdown();
}

#[tokio::test]
async fn remote_harness_commit_leaves_routes_unpinned_and_preserves_existing_preferences() {
    let state = TempDir::new("import-remote-state");
    let source = TempDir::new("import-remote-src");
    let workspaces = TempDir::new("import-remote-ws");
    let repo_dir = workspaces.0.join("repo-a");
    std::fs::create_dir_all(repo_dir.join(".git")).expect("git");
    let plain_dir = workspaces.0.join("plain-b");
    std::fs::create_dir_all(&plain_dir).expect("plain");
    let repo_root = std::fs::canonicalize(&repo_dir)
        .expect("canon")
        .to_string_lossy()
        .into_owned();
    let plain_root = std::fs::canonicalize(&plain_dir)
        .expect("canon")
        .to_string_lossy()
        .into_owned();
    let missing_root = workspaces.0.join("missing").to_string_lossy().into_owned();
    let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

    let daemon = AkortDaemon::open(DaemonConfig::new(&state.0)).expect("open");
    let existing_prefs = "{\"import_id\":\"import-earlier\",\"default_model\":\"keep-me\"}";
    daemon
        .host(move |tx| {
            set_meta(tx.sql(), IMPORT_PREFERENCES_META_KEY, existing_prefs)
                .expect("seed existing prefs");
            tx.put(v1::Harness {
                r#ref: Some(tx.make_ref("harnesses", "claude", 1)),
                harness_key: "claude".into(),
                label: "Remote Claude".into(),
                connection: Some(v1::HarnessConnection::Connected as i32),
                ..Default::default()
            });
            tx.put(v1::Model {
                r#ref: Some(v1::Ref {
                    kind: "models".into(),
                    id: "claude:claude-sonnet-4-6".into(),
                    environment_id: "env-remote-peer".into(),
                    revision: 1,
                }),
                harness_key: "claude".into(),
                model_key: "claude-sonnet-4-6".into(),
                label: "Remote Sonnet".into(),
                ..Default::default()
            });
            tx.put(v1::Pool {
                r#ref: Some(tx.make_ref("pools", "remote-pool", 1)),
                pool_key: "remote-pool".into(),
                harness_key: "claude".into(),
                label: "Remote".into(),
                ..Default::default()
            });
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", "acct-remote", 1)),
                harness_key: "claude".into(),
                label: "Remote Account".into(),
                health: Some(v1::AccountHealth::Healthy as i32),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                ..Default::default()
            });
            tx.internal().accounts.insert(
                "acct-remote".into(),
                crate::state::AccountMeta {
                    pool_key: "remote-pool".into(),
                    aimd_window: 4,
                    aimd_capacity: 4,
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .expect("host")
        .expect("ok");

    let id = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(&daemon, 0),
                source_ref: ref_of("t3_code", &root),
            },
        )
        .await
        .expect("preview")
        .result
        .expect("ref")
        .id;
    assert_completed(
        &daemon
            .submit(
                &owner(),
                v1::StageImportRequest {
                    meta: cmd_meta(&daemon, 1),
                    manifest_ref: ref_of(MANIFESTS, &id),
                    duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                    selected_item_ids: Vec::new(),
                },
            )
            .await
            .expect("stage"),
    );
    let committed = daemon
        .submit(
            &owner(),
            v1::CommitImportRequest {
                meta: cmd_meta(&daemon, 2),
                manifest_ref: ref_of(MANIFESTS, &id),
            },
        )
        .await
        .expect("commit");
    assert_completed(&committed);
    let primary = committed.result.expect("primary ref");

    daemon.read(|s| {
        assert!(s.rows::<v1::Pin>().is_empty());
        assert!(s.rows::<v1::RouteEvent>().is_empty());
        assert_eq!(s.internal.accounts["acct-remote"].launches_in_window, 0);
    });
    let (slot_outbox, prefs_during) = crate::internal::store(&daemon)
        .read_sql(|sql| {
            let count: i64 = sql.query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind = 'inference_slot_reserve'",
                [],
                |row| row.get(0),
            )?;
            Ok((count, read_meta(sql, IMPORT_PREFERENCES_META_KEY)?))
        })
        .await
        .expect("sql check");
    assert_eq!(slot_outbox, 0);
    assert_eq!(prefs_during.as_deref(), Some(existing_prefs));

    let removed = daemon
        .submit(
            &owner(),
            v1::RemoveImportRequest {
                meta: cmd_meta(&daemon, 3),
                copy_ref: Some(primary),
            },
        )
        .await
        .expect("remove");
    assert_completed(&removed);
    let prefs_after = crate::internal::store(&daemon)
        .read_sql(|sql| read_meta(sql, IMPORT_PREFERENCES_META_KEY))
        .await
        .expect("prefs after");
    assert_eq!(prefs_after.as_deref(), Some(existing_prefs));
    daemon.shutdown();
}
