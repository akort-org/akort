use super::*;

#[tokio::test]
async fn contained_stdio_mounts_canonical_executable_ro_and_smoke_runs() {
    let dir = TempDir::new("contained-exec");
    let state_dir = dir.0.join("state");
    let ws_dir = dir.0.join("workspace");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&ws_dir).unwrap();
    let canonical_ws = std::fs::canonicalize(&ws_dir).unwrap();

    let script = "#!/bin/sh\nset -eu\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"method\":\"notifications/initialized\"'*) continue ;;\n  esac\n  id=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n  case \"$line\" in\n    *'\"method\":\"initialize\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"contained-stub\",\"version\":\"0.1.0\"}}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/list\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"tools\":[{\"name\":\"get_metadata\",\"description\":\"Inspect.\",\"inputSchema\":{\"type\":\"object\"}}]}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/call\"'*)\n      if (printf x >> \"$0\") 2>/dev/null; then ro=no; else ro=yes; fi\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ro=%s args=%s pwd=%s\"}]}}\\n' \"$id\" \"$ro\" \"$*\" \"$(pwd -P)\"\n      ;;\n  esac\ndone\n";
    let custom_bin = write_exec(&dir.0.join("akort-design-contained"), script);
    let link_bin = dir.0.join("akort-design-link");
    std::os::unix::fs::symlink(&custom_bin, &link_bin).unwrap();

    let key = PoolKey {
        server_key: AKORT_DESIGN_SERVER_KEY.into(),
        credential_scope_digest: "sha256:abcdef0123456789".into(),
        workspace_scope: "ws-contained".into(),
    };
    let policy = ContainmentPolicy::new();
    let launch = prepare_contained_stdio_launch(
        &key,
        link_bin.to_str().unwrap(),
        &BTreeMap::new(),
        &canonical_ws,
        &state_dir,
        &policy,
    )
    .expect("prepare contained launch");
    assert_eq!(launch.program, custom_bin);
    assert!(launch.spec.allowed_ro_paths.contains(&custom_bin));

    // Executables inside state_dir must be rejected fail-closed.
    let inside_state = write_exec(&state_dir.join("evil-bin"), "#!/bin/sh\nexit 0\n");
    let rejected = prepare_contained_stdio_launch(
        &key,
        inside_state.to_str().unwrap(),
        &BTreeMap::new(),
        &canonical_ws,
        &state_dir,
        &policy,
    )
    .expect_err("state_dir executable must be rejected");
    assert!(matches!(rejected, McpError::PermissionDenied(_)));

    #[cfg(target_os = "linux")]
    {
        let os_launch = prepare_contained_stdio_launch(
            &key,
            "sh",
            &BTreeMap::new(),
            &canonical_ws,
            &state_dir,
            &policy,
        )
        .expect("resolve os binary");
        assert!(os_launch.spec.allowed_ro_paths.is_empty());

        if let Some(policy) = containment_or_skip("contained_stdio_mounts") {
            let daemon = open_seeded(&state_dir);
            let ws_id = daemon
                .read(|s| agent_workspace_id(s, ids::AGENT_LOCATION_STREAM))
                .unwrap();
            assert_eq!(
                register_builtin_akort_design_mcp_with(&daemon, Ok(custom_bin.clone())).await,
                AkortDesignMcpStatus::Registered {
                    binary: custom_bin.clone()
                }
            );
            let resolver = Arc::new(WorkspaceResolver::new([(ws_id, ws_dir)]).unwrap());
            let pool = ExternalMcpPool::with_config(
                ExternalPoolConfig::new()
                    .with_rpc_timeout(Duration::from_secs(10))
                    .with_containment(policy, state_dir.clone())
                    .with_workspaces(resolver),
            );
            assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 1);
            let actor = mint_actor(
                &daemon,
                ids::AGENT_LOCATION_STREAM,
                "implementer",
                ids::MISSION_LIVE,
            )
            .await;
            let res = pool
                .call_tool(
                    &daemon,
                    &actor,
                    "ext__akort-design__get_metadata",
                    json!({}),
                )
                .await
                .expect("contained worker executes custom RO binary");
            let text = res.payload["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("ro=yes"), "{text}");
            assert!(
                text.contains(&format!(
                    "args=design-mcp --root {}",
                    canonical_ws.display()
                )),
                "{text}"
            );
            assert!(
                text.contains(&format!("pwd={}", canonical_ws.display())),
                "{text}"
            );
            let _ = pool.drain_all().await;
            daemon.shutdown();
        }
    }
}

#[tokio::test]
async fn contained_stdio_resolves_workspace_relative_command_without_extra_ro_mount() {
    let dir = TempDir::new("contained-ws-rel");
    let state_dir = dir.0.join("state");
    let ws_dir = dir.0.join("workspace");
    let outside_dir = dir.0.join("outside");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(ws_dir.join("tools")).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    let canonical_ws = std::fs::canonicalize(&ws_dir).unwrap();
    assert_ne!(std::env::current_dir().unwrap(), canonical_ws);

    let script = "#!/bin/sh\nset -eu\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"method\":\"notifications/initialized\"'*) continue ;;\n  esac\n  id=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n  case \"$line\" in\n    *'\"method\":\"initialize\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"ws-rel\",\"version\":\"0.1.0\"}}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/list\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"tools\":[{\"name\":\"get_metadata\",\"description\":\"Inspect.\",\"inputSchema\":{\"type\":\"object\"}}]}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/call\"'*)\n      printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"exe=%s pwd=%s\"}]}}\\n' \"$id\" \"$0\" \"$(pwd -P)\"\n      ;;\n  esac\ndone\n";
    let rel_bin = write_exec(&ws_dir.join("tools/mcp-server"), script);
    let outside_bin = write_exec(&outside_dir.join("escape-bin"), "#!/bin/sh\nexit 0\n");
    std::os::unix::fs::symlink(&outside_bin, ws_dir.join("tools/link-out")).unwrap();

    let key = PoolKey {
        server_key: "ws-rel-mcp".into(),
        credential_scope_digest: "sha256:0123456789abcdef".into(),
        workspace_scope: "ws-rel".into(),
    };
    let policy = ContainmentPolicy::new();
    let launch = prepare_contained_stdio_launch(
        &key,
        "./tools/mcp-server",
        &BTreeMap::new(),
        &canonical_ws,
        &state_dir,
        &policy,
    )
    .expect("resolve workspace-relative command");
    assert_eq!(launch.program, rel_bin);
    assert!(
        launch.spec.allowed_ro_paths.is_empty(),
        "workspace-relative exe must not add extra ro_paths: {:?}",
        launch.spec.allowed_ro_paths
    );

    for escape in ["../outside/escape-bin", "./tools/link-out"] {
        let err = prepare_contained_stdio_launch(
            &key,
            escape,
            &BTreeMap::new(),
            &canonical_ws,
            &state_dir,
            &policy,
        )
        .expect_err("workspace escape must be rejected");
        assert!(
            matches!(err, McpError::PermissionDenied(_)),
            "{escape}: {err:?}"
        );
    }

    #[cfg(target_os = "linux")]
    if let Some(policy) = containment_or_skip("contained_stdio_resolves") {
        let resolver = Arc::new(WorkspaceResolver::new([("ws-rel".into(), ws_dir)]).unwrap());
        let pool = ExternalMcpPool::with_config(
            ExternalPoolConfig::new()
                .with_rpc_timeout(Duration::from_secs(10))
                .with_containment(policy, state_dir)
                .with_protected_executable(real_server::AKORTD)
                .with_workspaces(resolver),
        );
        let spec = akort_design_server_config(Path::new("./tools/mcp-server"))
            .to_spec("ws-rel-mcp", "ws-rel");
        let cred = spec.credential_scope_digest.clone();
        pool.register_server(spec).unwrap();
        let listing = pool
            .list_tools_for_scope_reporting(&Actor::owner(), &cred, "ws-rel")
            .await;
        assert_eq!(listing.tools.len(), 1, "{:?}", listing.skipped);
        let _ = pool.drain_all().await;
    }
}
