use super::*;

#[tokio::test]
async fn t3_code_migration_creates_real_entities_and_removes_atomically() {
    let state = TempDir::new("import-w3a-state");
    let source = TempDir::new("import-w3a-src");
    let workspaces = TempDir::new("import-w3a-ws");
    let repo_dir = workspaces.0.join("repo-a");
    std::fs::create_dir_all(repo_dir.join(".git")).expect("git dir");
    let plain_dir = workspaces.0.join("plain-b");
    std::fs::create_dir_all(&plain_dir).expect("plain dir");
    let repo_root = canonical(&repo_dir);
    let plain_root = canonical(&plain_dir);
    let missing_root = workspaces
        .0
        .join("missing-c")
        .to_string_lossy()
        .into_owned();
    let root = seed_t3_dir(&source.0, &repo_root, &plain_root, &missing_root);

    let daemon = crate::domain_tests::open(DaemonConfig::new(&state.0)).expect("open daemon");
    daemon
        .host(move |tx| {
            tx.put(v1::Harness {
                r#ref: Some(tx.make_ref("harnesses", "claude", 1)),
                harness_key: "claude".into(),
                label: "Claude".into(),
                connection: Some(v1::HarnessConnection::Connected as i32),
                ..Default::default()
            });
            tx.put(v1::Model {
                r#ref: Some(tx.make_ref("models", "claude:claude-sonnet-4-6", 1)),
                harness_key: "claude".into(),
                model_key: "claude-sonnet-4-6".into(),
                label: "Sonnet 4.6".into(),
                ..Default::default()
            });
            tx.put(v1::Pool {
                r#ref: Some(tx.make_ref("pools", "default", 1)),
                pool_key: "default".into(),
                harness_key: "claude".into(),
                label: "Default".into(),
                ..Default::default()
            });
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", "acct-claude", 1)),
                harness_key: "claude".into(),
                label: "Claude Main".into(),
                health: Some(v1::AccountHealth::Healthy as i32),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                ..Default::default()
            });
            tx.internal().accounts.insert(
                "acct-claude".into(),
                crate::state::AccountMeta {
                    pool_key: "default".into(),
                    aimd_window: 4,
                    aimd_capacity: 4,
                    ..Default::default()
                },
            );
            crate::routing::accounts::register_source(
                tx,
                "claude",
                "acct-claude",
                "Claude Main",
                0,
                crate::routing::accounts::SourceBinding::OwnHome,
            )
            .expect("source");
            Ok(())
        })
        .await
        .expect("seed route")
        .expect("ok");

    let preview = daemon
        .submit(
            &owner(),
            v1::PreviewImportRequest {
                meta: cmd_meta(&daemon, 0),
                source_ref: ref_of("t3_code", &root),
            },
        )
        .await
        .expect("preview");
    assert_completed(&preview);
    let manifest_id = preview.result.expect("manifest ref").id;

    let (items, _) = crate::internal::store(&daemon)
        .read_sql({
            let manifest_id = manifest_id.clone();
            move |sql| list_items_with_cut(sql, &manifest_id, Some("owner"))
        })
        .await
        .expect("list items");
    assert!(items.iter().any(|(_, i)| {
        i.item_kind.as_deref() == Some("project")
            && i.title.as_deref() == Some("Repo Proj")
            && i.selected == Some(true)
    }));
    assert!(items.iter().any(|(_, i)| {
        i.item_kind.as_deref() == Some("thread")
            && i.title.as_deref() == Some("Fix auth")
            && i.message_count == Some(2)
    }));
    assert!(items.iter().any(|(_, i)| {
        i.item_kind.as_deref() == Some("mcp_server")
            && i.title.as_deref() == Some("my-github__tool")
    }));
    assert!(
        items
            .iter()
            .any(|(_, i)| i.item_kind.as_deref() == Some("preferences"))
    );
    // The server with `/` in its name and the one with a URL fragment share one marker, which names neither.
    let manual: Vec<_> = items
        .iter()
        .filter(|(_, i)| i.source_path == "settings:mcp_manual")
        .collect();
    assert_eq!(manual.len(), 1);
    assert_eq!(manual[0].1.title(), "2 MCP servers need manual setup");
    assert_eq!(
        manual[0].1.disposition(),
        v1::ImportItemDisposition::Skipped
    );
    assert!(!format!("{items:?}").contains("my/github"));

    // Unknown selected_item_id and DuplicatePolicy::Replace must fail cleanly.
    let bad_sel = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(&daemon, 1),
                manifest_ref: ref_of(MANIFESTS, &manifest_id),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: vec!["nonexistent".into()],
            },
        )
        .await
        .expect("bad sel");
    assert_eq!(
        bad_sel.issue.and_then(|i| i.code),
        Some(IssueCode::InvalidArgument as i32)
    );

    let replace = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(&daemon, 1),
                manifest_ref: ref_of(MANIFESTS, &manifest_id),
                duplicate_policy: Some(v1::DuplicatePolicy::Replace as i32),
                selected_item_ids: Vec::new(),
            },
        )
        .await
        .expect("replace");
    assert_eq!(
        replace.issue.and_then(|i| i.code),
        Some(IssueCode::Unsupported as i32)
    );

    // Live background write into snapshot dir must NOT break stage or commit.
    std::fs::write(source.0.join("live-bg.tmp"), "background write").expect("bg write");

    let staged = daemon
        .submit(
            &owner(),
            v1::StageImportRequest {
                meta: cmd_meta(&daemon, 1),
                manifest_ref: ref_of(MANIFESTS, &manifest_id),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: Vec::new(),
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
                manifest_ref: ref_of(MANIFESTS, &manifest_id),
            },
        )
        .await
        .expect("commit");
    assert_completed(&committed);
    let primary = committed.result.clone().expect("primary ref");
    assert_eq!(primary.kind, MISSIONS);

    // Verify projects & bindings.
    let (projects, missions, agents, pins, mcps) = daemon.read(|s| {
        (
            s.rows::<v1::Project>().clone(),
            s.rows::<v1::Mission>().clone(),
            s.rows::<v1::Agent>().clone(),
            s.rows::<v1::Pin>().clone(),
            s.rows::<v1::McpServer>().clone(),
        )
    });
    assert_eq!(projects.len(), 3);
    let repo_proj = projects
        .values()
        .find(|p| p.name == "Repo Proj")
        .expect("repo proj");
    assert_eq!(
        repo_proj.workspace_ref.as_ref().map(|w| w.kind.as_str()),
        Some(REPO_BINDING_KIND)
    );
    let dir_proj = projects
        .values()
        .find(|p| p.name == "Dir Proj")
        .expect("dir proj");
    assert_eq!(
        dir_proj.workspace_ref.as_ref().map(|w| w.kind.as_str()),
        Some(DIR_BINDING_KIND)
    );
    let gone_proj = projects
        .values()
        .find(|p| p.name == "Old Proj")
        .expect("gone proj");
    assert_eq!(
        gone_proj.workspace_ref.as_ref().map(|w| w.kind.as_str()),
        Some(IMPORTED_WORKSPACE_KIND)
    );

    // Verify missions, transcripts (including fail-closed redaction), lazy pinning, and MigratedThreadMeta.
    assert_eq!(missions.len(), 2);
    assert_eq!(agents.len(), 2);
    assert!(
        pins.is_empty(),
        "commit_snapshot must not eagerly pin migrated routes"
    );
    daemon.read(|s| {
        assert!(
            s.rows::<v1::RouteEvent>().is_empty(),
            "commit_snapshot must emit zero RouteEvents"
        );
    });
    let clean_mission = missions
        .values()
        .find(|m| m.title == "Fix auth")
        .expect("clean mission");
    assert!(!clean_mission.archived);
    let unparsed_mission = missions
        .values()
        .find(|m| m.title == "Leaked key thread")
        .expect("unparsed mission");
    assert!(!unparsed_mission.archived);

    let unparsed_thread_id = format!("thread-{}", unparsed_mission.root_id);
    let unparsed_texts: Vec<String> = daemon
        .transcript_rows(&unparsed_thread_id)
        .expect("rows")
        .iter()
        .filter_map(|t| match &t.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        unparsed_texts
            .iter()
            .any(|t| t == UNSCRUBBED_MIGRATION_REDACTED),
        "unparsed PEM turn must be replaced fail-closed: {unparsed_texts:?}"
    );
    assert!(
        unparsed_texts
            .iter()
            .all(|t| !t.contains("truncatedwithoutfooter")),
        "raw unparsed secret must never appear"
    );

    let clean_root = clean_mission.root_id.clone();
    let (mig_meta, prefs_meta, gh_cfg, repo_bound, gone_bound) = crate::internal::store(&daemon)
        .read_sql({
            let repo_id = repo_proj.r#ref.as_ref().unwrap().id.clone();
            let gone_id = gone_proj.r#ref.as_ref().unwrap().id.clone();
            move |sql| {
                Ok((
                    akort_daemon_mission::harness::session_store::read_migrated_thread_meta(
                        sql,
                        &clean_root,
                    ),
                    read_meta(sql, IMPORT_PREFERENCES_META_KEY)?,
                    read_meta(
                        sql,
                        &format!("{MCP_SERVER_CONFIG_META_PREFIX}my-github-tool"),
                    )?,
                    bound_root(sql, &repo_id).unwrap(),
                    bound_root(sql, &gone_id).unwrap(),
                ))
            }
        })
        .await
        .expect("sql checks");
    let mig = mig_meta.expect("migrated thread meta");
    assert_eq!(mig.source_flavor, "t3_code");
    assert_eq!(mig.source_thread_id, "t-clean");
    assert_eq!(mig.imported_through_ordinal, 2);
    assert!(prefs_meta.expect("prefs").contains("claude-opus-4-6"));
    assert!(repo_bound.is_some());
    assert!(gone_bound.is_none());

    // Valid MCP servers created disabled; broken URL server skipped gracefully.
    assert_eq!(mcps.len(), 2);
    assert_eq!(
        mcps["my-github-tool"].state,
        Some(v1::McpServerState::Disabled as i32)
    );
    assert_eq!(mcps["my-github-tool"].label, "my-github__tool");
    assert_eq!(mcps["linear"].transport_key, "streamable_http");
    let parsed_cfg =
        ExternalMcpServerConfig::parse("my-github-tool", gh_cfg.expect("gh cfg").as_bytes())
            .expect("parse persisted mcp cfg");
    assert!(parsed_cfg.require_tool_approval);

    // Atomic remove via primary mission ref undoes every created entity cleanly.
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
    daemon.read(|s| {
        assert!(s.rows::<v1::Project>().is_empty());
        assert!(s.rows::<v1::Mission>().is_empty());
        assert!(s.rows::<v1::Agent>().is_empty());
        assert!(s.rows::<v1::Pin>().is_empty());
        assert!(s.rows::<v1::McpServer>().is_empty());
        assert!(s.internal.agents.is_empty());
        assert!(s.internal.missions.is_empty());
    });
    for agent in agents.values() {
        let left = daemon.transcript_rows(&agent.thread_id).expect("rows");
        assert!(left.is_empty());
    }
    let (mig_after, prefs_after, cfg_after, gen_after) = crate::internal::store(&daemon)
        .read_sql({
            let clean_root = clean_mission.root_id.clone();
            move |sql| {
                Ok((
                    akort_daemon_mission::harness::session_store::read_migrated_thread_meta(
                        sql,
                        &clean_root,
                    ),
                    read_meta(sql, IMPORT_PREFERENCES_META_KEY)?,
                    read_meta(
                        sql,
                        &format!("{MCP_SERVER_CONFIG_META_PREFIX}my-github-tool"),
                    )?,
                    read_meta(
                        sql,
                        &format!("{MCP_SERVER_GENERATION_META_PREFIX}my-github-tool"),
                    )?,
                ))
            }
        })
        .await
        .expect("sql after remove");
    assert!(mig_after.is_none());
    assert!(
        prefs_after.is_none(),
        "remove_import clears import.preferences created by this import"
    );
    assert!(cfg_after.is_none());
    assert_eq!(gen_after.as_deref(), Some("2"));
    assert!(source.0.join("statev2.sqlite").is_file());
    daemon.shutdown();
}
