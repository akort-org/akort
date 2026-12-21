// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon::authz::CanonicalRole;
use akort_daemon::clock::ManualClock;
use akort_daemon::containment::ContainmentPolicy;
use akort_daemon::daemon::{Actor, AkortDaemon, DaemonConfig};
use akort_daemon::design::binary::{
    AKORT_DESIGN_BIN_ENV, AkortDesignBinaryResolution, BinaryResolutionSource,
    resolve_akort_design_binary_with,
};
use akort_daemon::docs::REPO_BINDING_KIND;
use akort_daemon::fixture::{at, ids};
use akort_daemon::harness::workspace::{DIR_BINDING_KIND, WorkspaceResolver, agent_workspace_id};
use akort_daemon::mcp::auth::{McpTokenAuthority, MintTokenSpec, next_pin_generation};
use akort_daemon::mcp::pool::{
    ExternalMcpPool, ExternalMcpServerConfig, ExternalPoolConfig, MAX_EXTERNAL_SCHEMA_TOKENS,
    MCP_SERVER_CONFIG_META_PREFIX, PoolKey, prepare_contained_stdio_launch,
};
use akort_daemon::mcp::presets::{
    AKORT_DESIGN_MAX_TOOLS, AKORT_DESIGN_RAW_SCHEMA_TOKEN_BUDGET, AKORT_DESIGN_READ_ONLY_TOOLS,
    AKORT_DESIGN_SCHEMA_TOKEN_BUDGET, AKORT_DESIGN_SERVER_KEY, AkortDesignMcpStatus,
    akort_design_server_config, register_builtin_akort_design_mcp_with,
};
use akort_daemon::mcp::tools::{
    MAX_COORDINATOR_SCHEMA_TOKENS, MAX_WORKER_SCHEMA_TOKENS, ToolDefinition,
    estimate_schema_tokens, list_tools_for_role,
};
use akort_daemon::mcp::{McpError, format_external_tool_name};
use akort_proto::v1;
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("akd-mcp-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_seeded(state_dir: &Path) -> Arc<AkortDaemon> {
    AkortDaemon::open(
        DaemonConfig::new(state_dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon")
}

fn write_exec(path: &Path, script: &str) -> PathBuf {
    std::fs::write(path, script).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::canonicalize(path).expect("canonical exec")
}

fn avail(path: &Path) -> AkortDesignBinaryResolution {
    AkortDesignBinaryResolution::Available {
        path: path.to_path_buf(),
        source: BinaryResolutionSource::EnvOverride,
    }
}

fn stub_mcp_script(spawn_log: &Path, calls_log: &Path) -> String {
    let entries = [
        ("get_metadata", "Inspect design metadata.", false),
        ("get_design_context", "Read node design context.", true),
        ("get_variable_defs", "List design variables.", false),
        ("get_screenshot", "Render node PNG screenshot.", true),
        ("get_code_connect_map", "Read code-connect map.", false),
        ("verify_design", "Verify design invariants.", false),
        ("mutate_design", "Mutate design (forbidden).", false),
    ];
    let tools = Value::Array(
        entries
            .into_iter()
            .map(|(name, desc, with_node)| {
                let props = if with_node {
                    json!({ "file": { "type": "string" }, "node_id": { "type": "string" } })
                } else {
                    json!({ "file": { "type": "string" } })
                };
                json!({
                    "name": name,
                    "description": desc,
                    "inputSchema": { "type": "object", "properties": props, "required": ["file"] }
                })
            })
            .collect(),
    );
    format!(
        "#!/bin/sh\nset -eu\nSPAWN_LOG='{spawn}'\nCALLS_LOG='{calls}'\nprintf 'ARGS=%s\\nPWD=%s\\n' \"$*\" \"$(pwd -P)\" >> \"$SPAWN_LOG\"\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"method\":\"notifications/initialized\"'*) continue ;;\n  esac\n  id=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n  case \"$line\" in\n    *'\"method\":\"initialize\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"akort-design-stub\",\"version\":\"0.1.0\"}}}}}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/list\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"tools\":{tools}}}}}\\n' \"$id\"\n      ;;\n    *'\"method\":\"tools/call\"'*)\n      tool=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"name\":\"\\([^\"]*\\)\".*/\\1/p')\n      printf '%s\\n' \"$tool\" >> \"$CALLS_LOG\"\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"tool=%s args=%s pwd=%s\"}}]}}}}\\n' \"$id\" \"$tool\" \"$*\" \"$(pwd -P)\"\n      ;;\n  esac\ndone\n",
        spawn = spawn_log.display(),
        calls = calls_log.display(),
    )
}

async fn mint_actor(daemon: &AkortDaemon, agent_id: &str, role: &str, mission_id: &str) -> Actor {
    let (aid, role_owned) = (agent_id.to_owned(), role.to_owned());
    let pin_generation = daemon
        .host(move |tx| {
            let generation = next_pin_generation(tx, &aid, 1)?;
            let pin_ref = tx.make_ref("pins", &aid, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: aid.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut agent) = tx.get::<v1::Agent>(&aid).cloned() {
                agent.role_key = role_owned;
                agent.pin_ref = Some(pin_ref);
                tx.put(agent);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("seed pin");
    let owner_epoch = daemon.read(|s| s.internal.missions[mission_id].owner_epoch);
    let authority = McpTokenAuthority::new().expect("token authority");
    let spec = MintTokenSpec {
        agent_id: agent_id.into(),
        role_key: role.into(),
        mission_id: mission_id.into(),
        owner_epoch,
        pin_generation,
    };
    let minted = authority
        .mint_agent_token(daemon, spec)
        .await
        .expect("mint");
    authority
        .verify_agent_token(daemon, minted.bearer())
        .await
        .expect("verify")
}

async fn committed_config(daemon: &AkortDaemon) -> Option<ExternalMcpServerConfig> {
    let key = format!("{MCP_SERVER_CONFIG_META_PREFIX}{AKORT_DESIGN_SERVER_KEY}");
    let raw = daemon
        .query_ledger(move |conn| {
            match conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
                r.get::<_, String>(0)
            }) {
                Ok(v) => Ok(Some(v)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
        .await
        .expect("query ledger");
    raw.map(|b| ExternalMcpServerConfig::parse(AKORT_DESIGN_SERVER_KEY, b.as_bytes()).unwrap())
}

fn mcp_action_req(env: &str, action: v1::McpServerAction) -> v1::SetMcpServerRequest {
    v1::SetMcpServerRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            device_id: "desktop-local".into(),
            target: Some(v1::Target {
                environment_id: env.to_owned(),
                entity_id: Some(AKORT_DESIGN_SERVER_KEY.into()),
                ..Default::default()
            }),
            expected_revision: 0,
        }),
        action: Some(action as i32),
        ..Default::default()
    }
}

fn disable_req(env: &str) -> v1::SetMcpServerRequest {
    mcp_action_req(env, v1::McpServerAction::Disable)
}

fn remove_req(env: &str) -> v1::SetMcpServerRequest {
    mcp_action_req(env, v1::McpServerAction::Remove)
}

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
async fn missing_binary_degrades_gracefully_with_no_broken_server_rows() {
    let dir = TempDir::new("missing-bin");
    let daemon = open_seeded(&dir.0.join("state"));

    let missing_env = dir.0.join("does-not-exist-akort-design");
    let status = register_builtin_akort_design_mcp_with(
        &daemon,
        resolve_akort_design_binary_with(missing_env.to_str(), None, None),
    )
    .await;
    assert!(matches!(
        &status,
        AkortDesignMcpStatus::Unavailable { reason }
            if reason.contains(AKORT_DESIGN_BIN_ENV) && reason.contains("does not exist")
    ));

    let empty_exe = dir.0.join("akortd");
    let status_path = register_builtin_akort_design_mcp_with(
        &daemon,
        resolve_akort_design_binary_with(None, Some(&empty_exe), Some(OsStr::new(""))),
    )
    .await;
    assert!(matches!(
        &status_path,
        AkortDesignMcpStatus::Unavailable { reason }
            if reason.contains("akort-design") && reason.contains(AKORT_DESIGN_BIN_ENV)
    ));

    assert!(daemon.read(|s| s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).is_none()));
    assert!(committed_config(&daemon).await.is_none());
    let pool = ExternalMcpPool::new();
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 0);
    daemon.shutdown();
}

#[tokio::test]
async fn registration_is_idempotent_and_respects_owner_disable_override() {
    let dir = TempDir::new("idempotent");
    let daemon = open_seeded(&dir.0.join("state"));
    let bin1 = write_exec(&dir.0.join("akort-design-1"), "#!/bin/sh\nexit 0\n");
    let bin2 = write_exec(&dir.0.join("akort-design-2"), "#!/bin/sh\nexit 0\n");
    let bin3 = write_exec(&dir.0.join("akort-design-3"), "#!/bin/sh\nexit 0\n");

    let first = register_builtin_akort_design_mcp_with(&daemon, avail(&bin1)).await;
    assert_eq!(
        first,
        AkortDesignMcpStatus::Registered {
            binary: bin1.clone()
        }
    );
    let rev1 = daemon
        .read(|s| {
            s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY)
                .and_then(|r| r.r#ref.as_ref())
                .map(|r| r.revision)
        })
        .unwrap();

    let repeat = register_builtin_akort_design_mcp_with(&daemon, avail(&bin1)).await;
    assert_eq!(repeat, AkortDesignMcpStatus::AlreadyConfigured);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY)
            .and_then(|r| r.r#ref.as_ref())
            .map(|r| r.revision)),
        Some(rev1)
    );

    let updated = register_builtin_akort_design_mcp_with(&daemon, avail(&bin2)).await;
    assert_eq!(
        updated,
        AkortDesignMcpStatus::Registered {
            binary: bin2.clone()
        }
    );
    let rev2 = daemon
        .read(|s| {
            s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY)
                .and_then(|r| r.r#ref.as_ref())
                .map(|r| r.revision)
        })
        .unwrap();
    assert!(rev2 > rev1);
    assert_eq!(
        committed_config(&daemon).await,
        Some(akort_design_server_config(&bin2))
    );

    let req = disable_req(daemon.environment_id());
    let receipt = daemon.submit(&Actor::owner(), req).await.expect("disable");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));

    let after = register_builtin_akort_design_mcp_with(&daemon, avail(&bin3)).await;
    assert_eq!(after, AkortDesignMcpStatus::AlreadyConfigured);
    let row = daemon
        .read(|s| s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).cloned())
        .expect("server row");
    assert_eq!(row.state, Some(v1::McpServerState::Disabled as i32));
    assert_eq!(
        committed_config(&daemon).await,
        Some(akort_design_server_config(&bin2))
    );
    let pool = ExternalMcpPool::new();
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 0);
    daemon.shutdown();
}

#[tokio::test]
async fn managed_preset_cleaned_up_on_invalid_env_and_blank_env_fails_closed() {
    let dir = TempDir::new("preset-invalid-env");
    let daemon = open_seeded(&dir.0.join("state"));
    let bin_dir = dir.0.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let bin1 = write_exec(&bin_dir.join("akort-design"), "#!/bin/sh\nexit 0\n");
    let exe = bin_dir.join("akortd");

    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, avail(&bin1)).await,
        AkortDesignMcpStatus::Registered {
            binary: bin1.clone()
        }
    );
    let rev1 = daemon
        .read(|s| {
            s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY)
                .and_then(|r| r.r#ref.as_ref())
                .map(|r| r.revision)
        })
        .unwrap();
    let pool = ExternalMcpPool::new();
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 1);

    // Blank AKORT_DESIGN_BIN must fail closed instead of falling back to sibling/PATH.
    let blank_res =
        resolve_akort_design_binary_with(Some(""), Some(&exe), Some(bin_dir.as_os_str()));
    assert_eq!(
        blank_res,
        AkortDesignBinaryResolution::Unavailable {
            reason: format!("{AKORT_DESIGN_BIN_ENV} is set but empty"),
        }
    );
    let cleanup = register_builtin_akort_design_mcp_with(&daemon, blank_res).await;
    assert!(matches!(
        cleanup,
        AkortDesignMcpStatus::Unavailable { reason } if reason.contains("set but empty")
    ));
    assert!(daemon.read(|s| s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).is_none()));
    assert!(committed_config(&daemon).await.is_none());
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 0);

    let bin2 = write_exec(&dir.0.join("akort-design-2"), "#!/bin/sh\nexit 0\n");
    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, avail(&bin2)).await,
        AkortDesignMcpStatus::Registered {
            binary: bin2.clone()
        }
    );
    let rev_after = daemon
        .read(|s| {
            s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY)
                .and_then(|r| r.r#ref.as_ref())
                .map(|r| r.revision)
        })
        .unwrap();
    assert!(rev_after > rev1 + 1);
    daemon.shutdown();
}

#[tokio::test]
async fn owner_removal_preserved_across_restart() {
    let dir = TempDir::new("owner-remove");
    let daemon = open_seeded(&dir.0.join("state"));
    let bin1 = write_exec(&dir.0.join("akort-design"), "#!/bin/sh\nexit 0\n");

    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, avail(&bin1)).await,
        AkortDesignMcpStatus::Registered {
            binary: bin1.clone()
        }
    );
    let receipt = daemon
        .submit(&Actor::owner(), remove_req(daemon.environment_id()))
        .await
        .expect("remove");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert!(daemon.read(|s| s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).is_none()));

    let after = register_builtin_akort_design_mcp_with(&daemon, avail(&bin1)).await;
    assert_eq!(after, AkortDesignMcpStatus::AlreadyConfigured);
    assert!(daemon.read(|s| s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).is_none()));
    assert!(committed_config(&daemon).await.is_none());
    let pool = ExternalMcpPool::new();
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 0);
    daemon.shutdown();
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
    let reg = register_builtin_akort_design_mcp_with(&daemon, avail(&stub)).await;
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

    let expected_args = format!("mcp --root {}", canonical_ws.display());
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
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: pid.clone(),
                title: mid.clone(),
                ..Default::default()
            });
            tx.internal().missions.insert(
                mid.clone(),
                akort_daemon::state::MissionMeta {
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
                akort_daemon::state::AgentMeta {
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
        register_builtin_akort_design_mcp_with(&daemon, avail(&stub)).await,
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
        let expected_args = format!("mcp --root {}", expected_root.display());
        assert!(text.contains(&format!("args={expected_args}")), "{text}");
        assert!(
            text.contains(&format!("pwd={}", expected_root.display())),
            "{text}"
        );
    }

    let _ = pool.drain_all().await;
    daemon.shutdown();
}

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

        if akort_daemon::containment::probe_containment_available(&policy).is_ok() {
            let daemon = open_seeded(&state_dir);
            let ws_id = daemon
                .read(|s| agent_workspace_id(s, ids::AGENT_LOCATION_STREAM))
                .unwrap();
            assert_eq!(
                register_builtin_akort_design_mcp_with(&daemon, avail(&custom_bin)).await,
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
                text.contains(&format!("args=mcp --root {}", canonical_ws.display())),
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
    if akort_daemon::containment::probe_containment_available(&policy).is_ok() {
        let resolver = Arc::new(WorkspaceResolver::new([("ws-rel".into(), ws_dir)]).unwrap());
        let pool = ExternalMcpPool::with_config(
            ExternalPoolConfig::new()
                .with_rpc_timeout(Duration::from_secs(10))
                .with_containment(policy, state_dir)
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
            akort_daemon::projects::write_project_settings(tx.sql, &pid, &settings, tx.now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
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
                ..Default::default()
            });
            tx.internal().missions.insert(
                mid.clone(),
                akort_daemon::state::MissionMeta {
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
                akort_daemon::state::AgentMeta {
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
        register_builtin_akort_design_mcp_with(&daemon, avail(&stub)).await,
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
        text.contains(&format!("args=mcp --root {}", canon_tracked.display())),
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
            akort_daemon::projects::write_project_settings(tx.sql, &pid, &settings, tx.now)
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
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
                .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))?;
            for (mid, aid, targets) in [
                ("mission-legacy", "agent-legacy", Vec::new()),
                ("mission-selected", "agent-selected", vec![selected_str]),
            ] {
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", mid, 1)),
                    project_id: pid.clone(),
                    title: mid.into(),
                    target_folders: targets.clone(),
                    ..Default::default()
                });
                tx.internal().missions.insert(
                    mid.into(),
                    akort_daemon::state::MissionMeta {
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
                    akort_daemon::state::AgentMeta {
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
        register_builtin_akort_design_mcp_with(&daemon, avail(&stub)).await,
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
            text.contains(&format!("args=mcp --root {}", expected_root.display())),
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
