use super::*;

#[tokio::test]
async fn tracked_folder_only_project_launches_akort_design_mcp() {
    let dir = TempDir::new("tracked-only-mcp");
    let tracked_dir = dir.0.join("tracked-repo");
    std::fs::create_dir_all(&tracked_dir).unwrap();
    let canon_tracked = std::fs::canonicalize(&tracked_dir).unwrap();
    let tracked_str = canon_tracked.to_string_lossy().into_owned();

    let (spawn_log, calls_log) = (dir.0.join("spawn.log"), dir.0.join("calls.log"));
    let stub = write_exec(
        &dir.0.join("akort-design"),
        &stub_mcp_script(&spawn_log, &calls_log),
    );
    let daemon = open_seeded(&dir.0.join("state"));
    daemon
        .host(move |tx| {
            let pid = "proj-tracked-only".to_owned();
            let mid = "mission-tracked-only".to_owned();
            let aid = "agent-tracked-only".to_owned();
            let settings = v1::ProjectSettings {
                tracked_folders: vec![v1::TrackedFolder {
                    path: tracked_str,
                    name: "tracked".into(),
                }],
                ..Default::default()
            };
            akort_daemon_workspace::projects::write_project_settings(
                tx.sql, &pid, &settings, tx.now,
            )
            .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", &pid, 1)),
                name: pid.clone(),
                workspace_ref: None,
                created_at: None,
                settings: Some(settings),
            });
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: pid,
                title: mid.clone(),
                owner_epoch: 1,
                ..Default::default()
            });
            tx.internal().missions.insert(
                mid.clone(),
                akort_daemon_kernel::state::MissionMeta {
                    owner_epoch: 1,
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &aid, 1)),
                role_key: "implementer".into(),
                ..Default::default()
            });
            tx.internal().agents.insert(
                aid,
                akort_daemon_kernel::state::AgentMeta {
                    mission_id: mid,
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed tracked-only project");

    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, Ok(stub.clone())).await,
        AkortDesignMcpStatus::Registered { binary: stub }
    );
    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(Duration::from_secs(10))
            .with_workspaces(Arc::new(WorkspaceResolver::new([]).unwrap())),
    );
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 1);

    let actor = mint_actor(
        &daemon,
        "agent-tracked-only",
        "implementer",
        "mission-tracked-only",
    )
    .await;
    let tools = pool.list_tools_for_actor(&daemon, &actor).await;
    assert_eq!(tools.len(), AKORT_DESIGN_MAX_TOOLS);
    let res = pool
        .call_tool(
            &daemon,
            &actor,
            "ext__akort-design__get_metadata",
            json!({ "file": "a.akd" }),
        )
        .await
        .expect("call tool on tracked-folder-only project");
    let text = res.payload["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!(
            "args=design-mcp --root {}",
            canon_tracked.display()
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("pwd={}", canon_tracked.display())),
        "{text}"
    );
    let _ = pool.drain_all().await;
    daemon.shutdown();
}

#[tokio::test]
async fn mission_selected_repo_overrides_legacy_binding_and_isolates_pool_scopes() {
    let dir = TempDir::new("multirepo-mcp");
    let legacy_dir = dir.0.join("legacy-repo");
    let selected_dir = dir.0.join("selected-repo");
    std::fs::create_dir_all(legacy_dir.join(".git")).unwrap();
    std::fs::create_dir_all(&selected_dir).unwrap();
    let canon_legacy = std::fs::canonicalize(&legacy_dir).unwrap();
    let canon_selected = std::fs::canonicalize(&selected_dir).unwrap();
    let legacy_str = canon_legacy.to_string_lossy().into_owned();
    let selected_str = canon_selected.to_string_lossy().into_owned();

    let (spawn_log, calls_log) = (dir.0.join("spawn.log"), dir.0.join("calls.log"));
    let stub = write_exec(
        &dir.0.join("akort-design"),
        &stub_mcp_script(&spawn_log, &calls_log),
    );
    let daemon = open_seeded(&dir.0.join("state"));
    daemon
        .host(move |tx| {
            let pid = "proj-multi".to_owned();
            let settings = v1::ProjectSettings {
                tracked_folders: vec![
                    v1::TrackedFolder {
                        path: legacy_str.clone(),
                        name: "legacy".into(),
                    },
                    v1::TrackedFolder {
                        path: selected_str.clone(),
                        name: "selected".into(),
                    },
                ],
                ..Default::default()
            };
            akort_daemon_workspace::projects::write_project_settings(tx.sql, &pid, &settings, tx.now)
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", &pid, 1)),
                name: pid.clone(),
                workspace_ref: Some(tx.make_ref(REPO_BINDING_KIND, &legacy_str, 0)),
                created_at: None,
                settings: Some(settings),
            });
            tx.sql
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![pid, legacy_str, "2026-12-21T00:00:00Z"],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            for (mid, aid, targets) in [
                ("mission-legacy", "agent-legacy", Vec::new()),
                ("mission-selected", "agent-selected", vec![selected_str]),
            ] {
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", mid, 1)),
                    project_id: pid.clone(),
                    title: mid.into(),
                    target_folders: targets.clone(),
                    owner_epoch: 1,
                    ..Default::default()
                });
                tx.internal().missions.insert(
                    mid.into(),
                    akort_daemon_kernel::state::MissionMeta {
                        owner_epoch: 1,
                        target_folders: targets,
                        ..Default::default()
                    },
                );
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", aid, 1)),
                    role_key: "implementer".into(),
                    ..Default::default()
                });
                tx.internal().agents.insert(
                    aid.into(),
                    akort_daemon_kernel::state::AgentMeta {
                        mission_id: mid.into(),
                        ..Default::default()
                    },
                );
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed multirepo project");

    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, Ok(stub.clone())).await,
        AkortDesignMcpStatus::Registered { binary: stub }
    );
    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(Duration::from_secs(10))
            .with_workspaces(Arc::new(WorkspaceResolver::new([]).unwrap())),
    );
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 1);

    let scope_legacy = pool.agent_scope("agent-legacy").expect("legacy scope");
    let scope_selected = pool.agent_scope("agent-selected").expect("selected scope");
    assert_ne!(scope_legacy.workspace_scope, scope_selected.workspace_scope);

    for (aid, mid, expected_root) in [
        ("agent-selected", "mission-selected", &canon_selected),
        ("agent-legacy", "mission-legacy", &canon_legacy),
    ] {
        let actor = mint_actor(&daemon, aid, "implementer", mid).await;
        let tools = pool.list_tools_for_actor(&daemon, &actor).await;
        assert_eq!(tools.len(), AKORT_DESIGN_MAX_TOOLS);
        let res = pool
            .call_tool(
                &daemon,
                &actor,
                "ext__akort-design__get_metadata",
                json!({ "file": "a.akd" }),
            )
            .await
            .expect("call tool on multirepo mission");
        let text = res.payload["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains(&format!(
                "args=design-mcp --root {}",
                expected_root.display()
            )),
            "{aid}: {text}"
        );
        assert!(
            text.contains(&format!("pwd={}", expected_root.display())),
            "{aid}: {text}"
        );
    }

    let _ = pool.drain_all().await;
    daemon.shutdown();
}

async fn seed_bound_project_agent(
    daemon: &AkortDaemon,
    project_id: &str,
    mission_id: &str,
    agent_id: &str,
    binding_kind: &str,
    bound_dir: &Path,
) {
    let canonical = std::fs::canonicalize(bound_dir).expect("canonical bound dir");
    let canonical_str = canonical.to_string_lossy().into_owned();
    let (pid, mid, aid, kind) = (
        project_id.to_owned(),
        mission_id.to_owned(),
        agent_id.to_owned(),
        binding_kind.to_owned(),
    );
    daemon
        .host(move |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", &pid, 1)),
                name: pid.clone(),
                workspace_ref: Some(tx.make_ref(&kind, &canonical_str, 0)),
                created_at: None,
                settings: None,
            });
            tx.sql
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![pid, canonical_str, "2026-12-21T00:00:00Z"],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: pid.clone(),
                title: mid.clone(),
                owner_epoch: 1,
                ..Default::default()
            });
            tx.internal().missions.insert(
                mid.clone(),
                akort_daemon_kernel::state::MissionMeta {
                    owner_epoch: 1,
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &aid, 1)),
                role_key: "implementer".into(),
                ..Default::default()
            });
            tx.internal().agents.insert(
                aid,
                akort_daemon_kernel::state::AgentMeta {
                    mission_id: mid,
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed bound project");
}

#[tokio::test]
async fn persisted_dir_and_repo_bindings_resolve_with_empty_workspace_resolver() {
    let dir = TempDir::new("bound-projects");
    let dir_bound = dir.0.join("dir-bound-project");
    let repo_bound = dir.0.join("repo-bound-project");
    std::fs::create_dir_all(&dir_bound).unwrap();
    std::fs::create_dir_all(repo_bound.join(".git")).unwrap();
    let canon_dir = std::fs::canonicalize(&dir_bound).unwrap();
    let canon_repo = std::fs::canonicalize(&repo_bound).unwrap();

    let (spawn_log, calls_log) = (dir.0.join("spawn.log"), dir.0.join("calls.log"));
    let stub = write_exec(
        &dir.0.join("akort-design"),
        &stub_mcp_script(&spawn_log, &calls_log),
    );
    let daemon = open_seeded(&dir.0.join("state"));
    seed_bound_project_agent(
        &daemon,
        "proj-dir",
        "mission-dir",
        "agent-dir",
        DIR_BINDING_KIND,
        &canon_dir,
    )
    .await;
    seed_bound_project_agent(
        &daemon,
        "proj-repo",
        "mission-repo",
        "agent-repo",
        REPO_BINDING_KIND,
        &canon_repo,
    )
    .await;

    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, Ok(stub.clone())).await,
        AkortDesignMcpStatus::Registered { binary: stub }
    );

    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(Duration::from_secs(10))
            .with_workspaces(Arc::new(WorkspaceResolver::new([]).unwrap())),
    );
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 1);

    for (aid, mid, expected_root) in [
        ("agent-dir", "mission-dir", &canon_dir),
        ("agent-repo", "mission-repo", &canon_repo),
    ] {
        let actor = mint_actor(&daemon, aid, "implementer", mid).await;
        let tools = pool.list_tools_for_actor(&daemon, &actor).await;
        assert_eq!(tools.len(), AKORT_DESIGN_MAX_TOOLS);
        let res = pool
            .call_tool(
                &daemon,
                &actor,
                "ext__akort-design__get_metadata",
                json!({ "file": "a.akd" }),
            )
            .await
            .expect("call tool on bound project");
        let text = res.payload["content"][0]["text"].as_str().unwrap();
        let expected_args = format!("design-mcp --root {}", expected_root.display());
        assert!(text.contains(&format!("args={expected_args}")), "{text}");
        assert!(
            text.contains(&format!("pwd={}", expected_root.display())),
            "{text}"
        );
    }

    let _ = pool.drain_all().await;
    daemon.shutdown();
}
