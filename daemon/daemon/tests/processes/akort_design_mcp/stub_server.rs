use super::*;

fn assert_builtin_role_budgets_unchanged() {
    use CanonicalRole as R;
    let (c, w) = (MAX_COORDINATOR_SCHEMA_TOKENS, MAX_WORKER_SCHEMA_TOKENS);
    for (role, count, cap) in [
        (R::Root, 23, c),
        (R::SubCoordinator, 22, c),
        (R::Lead, 27, c),
        (R::Implementer, 11, w),
        (R::HighReasoningImplementer, 11, w),
        (R::Fanout, 11, w),
        (R::Researcher, 8, w),
        (R::Reviewer, 12, w),
        (R::SpecReviewer, 9, w),
        (R::Tester, 11, w),
        (R::Watcher, 7, w),
    ] {
        let builtin = list_tools_for_role(role);
        assert_eq!(builtin.len(), count, "role {}", role.as_str());
        assert!(estimate_schema_tokens(&builtin) <= cap);
    }
}

async fn assert_root_rejected(
    cfg: &ExternalMcpServerConfig,
    resolver: WorkspaceResolver,
    ws_scope: &str,
    sentinel: &Path,
) {
    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(Duration::from_secs(5))
            .with_workspaces(Arc::new(resolver)),
    );
    let spec = cfg.to_spec(AKORT_DESIGN_SERVER_KEY, ws_scope);
    let cred = spec.credential_scope_digest.clone();
    pool.register_server(spec).unwrap();
    let listing = pool
        .list_tools_for_scope_reporting(&Actor::owner(), &cred, ws_scope)
        .await;
    assert!(listing.tools.is_empty() && listing.skipped.len() == 1);
    assert!(matches!(
        &listing.skipped[0].1,
        McpError::Unsupported(m) if m.contains("--root") && m.contains(ws_scope)
    ));
    assert!(!sentinel.exists(), "must never spawn without valid root");
}

#[tokio::test]
async fn stdio_roundtrip_enforces_read_only_allowlist_workspace_root_and_schema_budgets() {
    let dir = TempDir::new("roundtrip");
    let ws_dir = dir.0.join("workspace");
    std::fs::create_dir_all(&ws_dir).expect("workspace");
    let canonical_ws = std::fs::canonicalize(&ws_dir).expect("canonical");
    let (spawn_log, calls_log) = (dir.0.join("spawn.log"), dir.0.join("calls.log"));
    let stub = write_exec(
        &dir.0.join("akort-design"),
        &stub_mcp_script(&spawn_log, &calls_log),
    );

    let daemon = open_seeded(&dir.0.join("state"));
    let ws_id = daemon
        .read(|s| agent_workspace_id(s, ids::AGENT_LOCATION_STREAM))
        .expect("agent workspace");
    let reg = register_builtin_akort_design_mcp_with(&daemon, Ok(stub.clone())).await;
    assert_eq!(reg, AkortDesignMcpStatus::Registered { binary: stub });

    let resolver = Arc::new(WorkspaceResolver::new([(ws_id, ws_dir)]).unwrap());
    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(Duration::from_secs(10))
            .with_workspaces(resolver),
    );
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 1);

    let aid = ids::AGENT_LOCATION_STREAM;
    let actor = mint_actor(&daemon, aid, "implementer", ids::MISSION_LIVE).await;
    let listed = pool.list_tools_for_actor(&daemon, &actor).await;
    assert_eq!(listed.len(), AKORT_DESIGN_MAX_TOOLS);

    let expected_names: BTreeSet<String> = AKORT_DESIGN_READ_ONLY_TOOLS
        .into_iter()
        .map(|n| format_external_tool_name(AKORT_DESIGN_SERVER_KEY, n).unwrap())
        .collect();
    let actual_names: BTreeSet<String> = listed.iter().map(|t| t.name.clone()).collect();
    assert_eq!(actual_names, expected_names);

    let prefix = format!("ext__{AKORT_DESIGN_SERVER_KEY}__");
    let raw_defs: Vec<ToolDefinition> = listed
        .iter()
        .map(|t| ToolDefinition {
            name: t.name.strip_prefix(&prefix).unwrap().to_owned(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
        })
        .collect();
    assert!(estimate_schema_tokens(&raw_defs) <= 900);
    let prefixed = estimate_schema_tokens(&listed);
    const { assert!(AKORT_DESIGN_SCHEMA_TOKEN_BUDGET <= MAX_EXTERNAL_SCHEMA_TOKENS) };
    assert!(prefixed <= AKORT_DESIGN_SCHEMA_TOKEN_BUDGET);
    assert_builtin_role_budgets_unchanged();

    let expected_args = format!("design-mcp --root {}", canonical_ws.display());
    let spawn_txt = std::fs::read_to_string(&spawn_log).expect("spawn log");
    assert!(spawn_txt.contains(&format!("ARGS={expected_args}\n")));
    assert!(spawn_txt.contains(&format!("PWD={}\n", canonical_ws.display())));

    let ok_call = pool
        .call_tool(
            &daemon,
            &actor,
            "ext__akort-design__get_metadata",
            json!({ "file": "a.akd" }),
        )
        .await
        .expect("get_metadata");
    let text = ok_call.payload["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("tool=get_metadata") && text.contains(&format!("args={expected_args}")));
    assert!(text.contains(&format!("pwd={}", canonical_ws.display())));

    let denied = pool
        .call_tool(
            &daemon,
            &actor,
            "ext__akort-design__mutate_design",
            json!({ "file": "a.akd" }),
        )
        .await
        .expect_err("mutate_design denied");
    assert!(matches!(denied, McpError::PermissionDenied(_)));
    let calls = std::fs::read_to_string(&calls_log).expect("calls log");
    assert_eq!(calls.lines().collect::<Vec<_>>(), vec!["get_metadata"]);

    let watcher = mint_actor(&daemon, ids::AGENT_PR_WATCH, "watcher", ids::MISSION_LIVE).await;
    assert!(
        pool.list_tools_for_actor(&daemon, &watcher)
            .await
            .is_empty()
    );
    let w_err = pool
        .call_tool(
            &daemon,
            &watcher,
            "ext__akort-design__get_metadata",
            json!({}),
        )
        .await
        .expect_err("watcher denied");
    assert!(matches!(w_err, McpError::PermissionDenied(_)));

    let _ = pool.drain_all().await;
    daemon.shutdown();
}

#[tokio::test]
async fn root_escape_prevented_when_workspace_is_missing_or_unresolvable() {
    let dir = TempDir::new("root-escape");
    let sentinel = dir.0.join("spawned.sentinel");
    let stub = write_exec(
        &dir.0.join("akort-design"),
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", sentinel.display()),
    );

    let cfg = akort_design_server_config(&stub);
    assert!(matches!(
        cfg.to_spec(AKORT_DESIGN_SERVER_KEY, "   ").validate(),
        Err(McpError::InvalidArgument(_))
    ));

    assert_root_rejected(
        &cfg,
        WorkspaceResolver::new([]).unwrap(),
        "ws-unresolvable",
        &sentinel,
    )
    .await;

    let drifted_ws = dir.0.join("drifted-ws");
    std::fs::create_dir_all(&drifted_ws).unwrap();
    let resolver = WorkspaceResolver::new([("ws-drifted".into(), drifted_ws.clone())]).unwrap();
    std::fs::remove_dir(&drifted_ws).unwrap();
    assert_root_rejected(&cfg, resolver, "ws-drifted", &sentinel).await;
}

fn single_tool_budget_stub(description: &str) -> String {
    let tools = json!([{
        "name": "get_metadata",
        "description": description,
        "inputSchema": { "type": "object" }
    }]);
    format!(
        "#!/bin/sh\nset -eu\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"method\":\"notifications/initialized\"'*) continue ;;\n  esac\n  id=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n  case \"$line\" in\n    *'\"method\":\"initialize\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"budget-stub\",\"version\":\"0.1.0\"}}}}}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/list\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"tools\":{tools}}}}}\\n' \"$id\"\n      ;;\n  esac\ndone\n",
    )
}

#[tokio::test]
async fn raw_tool_schema_budget_enforces_exact_900_token_boundary() {
    let dir = TempDir::new("raw-budget");
    let ws_dir = dir.0.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();

    let base_def = ToolDefinition {
        name: "get_metadata".into(),
        description: String::new(),
        input_schema: json!({ "type": "object" }),
    };
    let base_bytes = serde_json::to_string(&[base_def]).unwrap().len();
    let pad_900 = AKORT_DESIGN_RAW_SCHEMA_TOKEN_BUDGET * 4 - base_bytes;
    let desc_900 = "a".repeat(pad_900);
    let desc_901 = "a".repeat(pad_900 + 1);
    assert_eq!(
        estimate_schema_tokens(&[ToolDefinition {
            name: "get_metadata".into(),
            description: desc_900.clone(),
            input_schema: json!({ "type": "object" }),
        }]),
        900
    );
    assert_eq!(
        estimate_schema_tokens(&[ToolDefinition {
            name: "get_metadata".into(),
            description: desc_901.clone(),
            input_schema: json!({ "type": "object" }),
        }]),
        901
    );
    // Prefixed 901-token raw schema stays <= 950 prefixed tokens, proving raw budget is enforced.
    assert!(
        estimate_schema_tokens(&[ToolDefinition {
            name: "ext__akort-design__get_metadata".into(),
            description: desc_901.clone(),
            input_schema: json!({ "type": "object" }),
        }]) <= AKORT_DESIGN_SCHEMA_TOKEN_BUDGET
    );

    let bin_ok = write_exec(&dir.0.join("akd-900"), &single_tool_budget_stub(&desc_900));
    let bin_over = write_exec(&dir.0.join("akd-901"), &single_tool_budget_stub(&desc_901));

    let resolver = Arc::new(WorkspaceResolver::new([("ws-b".into(), ws_dir)]).unwrap());
    let pool_ok = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(Duration::from_secs(10))
            .with_workspaces(resolver.clone()),
    );
    let spec_ok = akort_design_server_config(&bin_ok).to_spec(AKORT_DESIGN_SERVER_KEY, "ws-b");
    let cred_ok = spec_ok.credential_scope_digest.clone();
    pool_ok.register_server(spec_ok).unwrap();
    let ok_listing = pool_ok
        .list_tools_for_scope_reporting(&Actor::owner(), &cred_ok, "ws-b")
        .await;
    assert_eq!(ok_listing.tools.len(), 1);
    assert!(ok_listing.skipped.is_empty());
    let _ = pool_ok.drain_all().await;

    let pool_over = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(Duration::from_secs(10))
            .with_workspaces(resolver),
    );
    let spec_over = akort_design_server_config(&bin_over).to_spec(AKORT_DESIGN_SERVER_KEY, "ws-b");
    let cred_over = spec_over.credential_scope_digest.clone();
    pool_over.register_server(spec_over).unwrap();
    let over_listing = pool_over
        .list_tools_for_scope_reporting(&Actor::owner(), &cred_over, "ws-b")
        .await;
    assert!(over_listing.tools.is_empty());
    assert_eq!(over_listing.skipped.len(), 1);
    assert!(matches!(
        &over_listing.skipped[0].1,
        McpError::InvalidArgument(msg) if msg.contains("raw schema") && msg.contains("900")
    ));
    let _ = pool_over.drain_all().await;
}
