// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(unix)]

use crate::common;
#[path = "akort_design_mcp/contained.rs"]
mod contained;
#[path = "akort_design_mcp/multirepo.rs"]
mod multirepo;
#[path = "akort_design_mcp/real_server.rs"]
mod real_server;
#[path = "akort_design_mcp/stub_server.rs"]
mod stub_server;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_authz::agent_tokens::next_pin_generation;
use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_authz::mcp_config::{
    ExternalMcpServerConfig, MAX_EXTERNAL_SCHEMA_TOKENS, MCP_SERVER_CONFIG_META_PREFIX, PoolKey,
};
use akort_daemon_authz::mcp_error::McpError;
use akort_daemon_containment::containment::{ContainmentPolicy, probe_containment_available};
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_mcp::mcp::auth::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_mcp::mcp::format_external_tool_name;
use akort_daemon_mcp::mcp::pool::{
    ExternalMcpPool, ExternalPoolConfig, prepare_contained_stdio_launch,
};
use akort_daemon_mcp::mcp::presets::{
    AKORT_DESIGN_MAX_TOOLS, AKORT_DESIGN_RAW_SCHEMA_TOKEN_BUDGET, AKORT_DESIGN_READ_ONLY_TOOLS,
    AKORT_DESIGN_SCHEMA_TOKEN_BUDGET, AkortDesignMcpStatus, akort_design_server_config,
    register_builtin_akort_design_mcp_with,
};
use akort_daemon_mcp::mcp::tools::{
    MAX_COORDINATOR_SCHEMA_TOKENS, MAX_WORKER_SCHEMA_TOKENS, ToolDefinition,
    estimate_schema_tokens, list_tools_for_role,
};
use akort_daemon_mission::preset_provenance::AKORT_DESIGN_SERVER_KEY;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::{at, ids};
use akort_daemon_workspace::docs::REPO_BINDING_KIND;
use akort_daemon_workspace::harness::workspace::{
    DIR_BINDING_KIND, WorkspaceResolver, agent_workspace_id,
};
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
    common::write_program(path, script);
    std::fs::canonicalize(path).expect("canonical exec")
}

/// The policy for a real contained launch, or a logged skip.
pub(super) fn containment_or_skip(test: &str) -> Option<ContainmentPolicy> {
    let policy = ContainmentPolicy::new();
    match probe_containment_available(&policy) {
        Ok(_) => Some(policy),
        Err(error) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "akort_design_mcp {test}: bwrap containment unavailable: {error}"
            ));
            None
        }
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

#[tokio::test]
async fn registration_is_idempotent_and_respects_owner_disable_override() {
    let dir = TempDir::new("idempotent");
    let daemon = open_seeded(&dir.0.join("state"));
    let bin1 = write_exec(&dir.0.join("akort-design-1"), "#!/bin/sh\nexit 0\n");
    let bin2 = write_exec(&dir.0.join("akort-design-2"), "#!/bin/sh\nexit 0\n");
    let bin3 = write_exec(&dir.0.join("akort-design-3"), "#!/bin/sh\nexit 0\n");

    let first = register_builtin_akort_design_mcp_with(&daemon, Ok(bin1.clone())).await;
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

    let repeat = register_builtin_akort_design_mcp_with(&daemon, Ok(bin1.clone())).await;
    assert_eq!(repeat, AkortDesignMcpStatus::AlreadyConfigured);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY)
            .and_then(|r| r.r#ref.as_ref())
            .map(|r| r.revision)),
        Some(rev1)
    );

    let updated = register_builtin_akort_design_mcp_with(&daemon, Ok(bin2.clone())).await;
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

    let after = register_builtin_akort_design_mcp_with(&daemon, Ok(bin3.clone())).await;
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
async fn managed_preset_is_removed_while_unavailable_and_returns_with_a_newer_revision() {
    let dir = TempDir::new("preset-unavailable");
    let daemon = open_seeded(&dir.0.join("state"));
    let bin1 = write_exec(&dir.0.join("akort-design-1"), "#!/bin/sh\nexit 0\n");

    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, Ok(bin1.clone())).await,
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

    let gone = Err("staged for the test".to_owned());
    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, gone).await,
        AkortDesignMcpStatus::Unavailable {
            reason: "staged for the test".to_owned()
        }
    );
    assert!(daemon.read(|s| s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).is_none()));
    assert!(committed_config(&daemon).await.is_none());
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 0);

    let bin2 = write_exec(&dir.0.join("akort-design-2"), "#!/bin/sh\nexit 0\n");
    assert_eq!(
        register_builtin_akort_design_mcp_with(&daemon, Ok(bin2.clone())).await,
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
        register_builtin_akort_design_mcp_with(&daemon, Ok(bin1.clone())).await,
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

    let after = register_builtin_akort_design_mcp_with(&daemon, Ok(bin1.clone())).await;
    assert_eq!(after, AkortDesignMcpStatus::AlreadyConfigured);
    assert!(daemon.read(|s| s.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).is_none()));
    assert!(committed_config(&daemon).await.is_none());
    let pool = ExternalMcpPool::new();
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 0);
    daemon.shutdown();
}
