// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_proto::v1;

use crate::daemon::AkortDaemon;
use crate::design::binary::{
    AkortDesignBinaryResolution, canonical_executable_file, resolve_akort_design_binary,
};
use crate::harness::MCP_SERVER_GENERATION_META_PREFIX;
use crate::mcp::pool::{
    ConfigValue, ExternalMcpServerConfig, ExternalMcpTransport, MCP_SERVER_CONFIG_META_PREFIX,
};

pub const AKORT_DESIGN_SERVER_KEY: &str = "akort-design";
pub const MCP_BUILTIN_PRESET_META_PREFIX: &str = "mcp_builtin_preset:";
pub const PRESET_PROVENANCE_MANAGED: &str = "managed";
pub const PRESET_PROVENANCE_OWNER_MANAGED: &str = "owner_managed";
pub const PRESET_PROVENANCE_OWNER_REMOVED: &str = "owner_removed";

pub const AKORT_DESIGN_READ_ONLY_TOOLS: [&str; 6] = [
    "get_metadata",
    "get_design_context",
    "get_variable_defs",
    "get_screenshot",
    "get_code_connect_map",
    "verify_design",
];

pub const AKORT_DESIGN_MAX_TOOLS: usize = 6;
pub const AKORT_DESIGN_RAW_SCHEMA_TOKEN_BUDGET: usize = 900;

// 6 tools stay <= 900 raw tokens plus ~29 tokens for the ext__akort-design__ prefix.
pub const AKORT_DESIGN_SCHEMA_TOKEN_BUDGET: usize = 950;

pub const AKORT_DESIGN_WORKSPACE_ROOT_FLAG: &str = "--root";

pub const AKORT_DESIGN_ALLOWED_ROLES: [&str; 9] = [
    "root",
    "sub_coordinator",
    "lead",
    "implementer",
    "high_reasoning_implementer",
    "researcher",
    "reviewer",
    "spec_reviewer",
    "tester",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AkortDesignMcpStatus {
    Registered { binary: PathBuf },
    AlreadyConfigured,
    Unavailable { reason: String },
}

pub fn akort_design_server_config(binary_path: &Path) -> ExternalMcpServerConfig {
    ExternalMcpServerConfig {
        transport: ExternalMcpTransport::Stdio {
            command: binary_path.to_string_lossy().into_owned(),
            args: vec![ConfigValue::Plain("mcp".into())],
            env: BTreeMap::new(),
        },
        allowed_roles: Some(
            AKORT_DESIGN_ALLOWED_ROLES
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ),
        require_tool_approval: false,
        allowed_tools: Some(
            AKORT_DESIGN_READ_ONLY_TOOLS
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ),
        workspace_root_flag: Some(AKORT_DESIGN_WORKSPACE_ROOT_FLAG.into()),
        max_tools: Some(AKORT_DESIGN_MAX_TOOLS),
        raw_tool_budget_tokens: Some(AKORT_DESIGN_RAW_SCHEMA_TOKEN_BUDGET),
        tool_budget_tokens: Some(AKORT_DESIGN_SCHEMA_TOKEN_BUDGET),
    }
}

pub(crate) fn record_builtin_preset_owner_action(
    sql: &rusqlite::Connection,
    server_key: &str,
    removed: bool,
) -> Result<(), crate::error::DaemonError> {
    if server_key != AKORT_DESIGN_SERVER_KEY {
        return Ok(());
    }
    let meta_key = format!("{MCP_BUILTIN_PRESET_META_PREFIX}{server_key}");
    let state = if removed {
        PRESET_PROVENANCE_OWNER_REMOVED
    } else {
        PRESET_PROVENANCE_OWNER_MANAGED
    };
    crate::storage::set_meta(sql, &meta_key, state)
}

pub async fn register_builtin_akort_design_mcp(daemon: &AkortDaemon) -> AkortDesignMcpStatus {
    register_builtin_akort_design_mcp_with(daemon, resolve_akort_design_binary()).await
}

fn prepare_preset_payload(
    resolution: AkortDesignBinaryResolution,
) -> Result<(PathBuf, String, String), String> {
    let raw_binary = match resolution {
        AkortDesignBinaryResolution::Available { path, .. } => path,
        AkortDesignBinaryResolution::Unavailable { reason } => return Err(reason),
    };
    let binary = canonical_executable_file(&raw_binary)
        .map_err(|reason| format!("built-in {AKORT_DESIGN_SERVER_KEY} binary invalid: {reason}"))?;
    let config = akort_design_server_config(&binary);
    let encoded = serde_json::to_string(&config)
        .map_err(|err| format!("serialize built-in {AKORT_DESIGN_SERVER_KEY} config: {err}"))?;
    ExternalMcpServerConfig::parse(AKORT_DESIGN_SERVER_KEY, encoded.as_bytes())
        .map_err(|err| format!("validate built-in {AKORT_DESIGN_SERVER_KEY} config: {err}"))?;
    let transport_key = config.transport_key().to_owned();
    Ok((binary, encoded, transport_key))
}

pub async fn register_builtin_akort_design_mcp_with(
    daemon: &AkortDaemon,
    resolution: AkortDesignBinaryResolution,
) -> AkortDesignMcpStatus {
    let desired = prepare_preset_payload(resolution);
    if let Err(reason) = &desired {
        tracing::info!(
            server_key = AKORT_DESIGN_SERVER_KEY,
            %reason,
            "built-in akort-design MCP preset unavailable"
        );
    }

    // Commit the same row and meta layout as harness::set_mcp_server so reconcile, fences and claims share one state machine.
    let committed = daemon
        .host(move |tx| {
            let preset_meta_key =
                format!("{MCP_BUILTIN_PRESET_META_PREFIX}{AKORT_DESIGN_SERVER_KEY}");
            let config_meta_key =
                format!("{MCP_SERVER_CONFIG_META_PREFIX}{AKORT_DESIGN_SERVER_KEY}");
            let generation_meta_key =
                format!("{MCP_SERVER_GENERATION_META_PREFIX}{AKORT_DESIGN_SERVER_KEY}");
            let provenance = crate::storage::read_meta(tx.sql, &preset_meta_key)
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            let existing = tx.get::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY).cloned();

            match provenance.as_deref() {
                Some(PRESET_PROVENANCE_OWNER_REMOVED | PRESET_PROVENANCE_OWNER_MANAGED) => {
                    return Ok(AkortDesignMcpStatus::AlreadyConfigured);
                }
                None if existing.is_some() => {
                    return Ok(AkortDesignMcpStatus::AlreadyConfigured);
                }
                Some(other) if other != PRESET_PROVENANCE_MANAGED => {
                    tracing::warn!(
                        server_key = AKORT_DESIGN_SERVER_KEY,
                        provenance = other,
                        "unrecognized built-in MCP preset provenance; leaving row untouched"
                    );
                    return Ok(AkortDesignMcpStatus::AlreadyConfigured);
                }
                _ => {}
            }

            let generation_floor = crate::storage::read_meta(tx.sql, &generation_meta_key)
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0);

            match (existing, desired) {
                (Some(removed), Err(reason)) => {
                    let current_rev = removed.r#ref.as_ref().map_or(0, |r| r.revision);
                    let rev = current_rev.max(generation_floor) + 1;
                    tx.remove::<v1::McpServer>(AKORT_DESIGN_SERVER_KEY);
                    tx.sql
                        .execute(
                            "DELETE FROM meta WHERE key = ?1",
                            rusqlite::params![config_meta_key],
                        )
                        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                    crate::storage::set_meta(tx.sql, &generation_meta_key, &rev.to_string())
                        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                    Ok(AkortDesignMcpStatus::Unavailable { reason })
                }
                (None, Err(reason)) => Ok(AkortDesignMcpStatus::Unavailable { reason }),
                (None, Ok((binary, encoded, transport_key))) => {
                    let rev = generation_floor + 1;
                    crate::storage::set_meta(tx.sql, &config_meta_key, &encoded)
                        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                    crate::storage::set_meta(tx.sql, &preset_meta_key, PRESET_PROVENANCE_MANAGED)
                        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                    let config_ref = tx.make_ref("mcp_server_config", AKORT_DESIGN_SERVER_KEY, rev);
                    tx.put(v1::McpServer {
                        r#ref: Some(tx.make_ref("mcp_servers", AKORT_DESIGN_SERVER_KEY, rev)),
                        server_key: AKORT_DESIGN_SERVER_KEY.to_owned(),
                        label: AKORT_DESIGN_SERVER_KEY.to_owned(),
                        transport_key,
                        state: Some(v1::McpServerState::Enabled as i32),
                        tool_count: 0,
                        config_ref: Some(config_ref),
                    });
                    Ok(AkortDesignMcpStatus::Registered { binary })
                }
                (Some(mut row), Ok((binary, encoded, transport_key))) => {
                    let stored = crate::storage::read_meta(tx.sql, &config_meta_key)
                        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                    if stored.as_deref() == Some(encoded.as_str())
                        && row.state == Some(v1::McpServerState::Enabled as i32)
                    {
                        return Ok(AkortDesignMcpStatus::AlreadyConfigured);
                    }
                    let current_rev = row.r#ref.as_ref().map_or(0, |r| r.revision);
                    let rev = current_rev.max(generation_floor) + 1;
                    crate::storage::set_meta(tx.sql, &config_meta_key, &encoded)
                        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                    let config_ref = tx.make_ref("mcp_server_config", AKORT_DESIGN_SERVER_KEY, rev);
                    row.r#ref = Some(tx.make_ref("mcp_servers", AKORT_DESIGN_SERVER_KEY, rev));
                    row.transport_key = transport_key;
                    row.state = Some(v1::McpServerState::Enabled as i32);
                    row.config_ref = Some(config_ref);
                    tx.put(row);
                    Ok(AkortDesignMcpStatus::Registered { binary })
                }
            }
        })
        .await;

    match committed {
        Ok(Ok(status)) => status,
        Ok(Err(rejection)) => {
            let reason = format!(
                "commit built-in {AKORT_DESIGN_SERVER_KEY} MCP server rejected: {:?}",
                rejection.issue()
            );
            tracing::warn!(
                server_key = AKORT_DESIGN_SERVER_KEY,
                %reason,
                "built-in akort-design MCP preset unavailable"
            );
            AkortDesignMcpStatus::Unavailable { reason }
        }
        Err(status) => {
            let reason =
                format!("commit built-in {AKORT_DESIGN_SERVER_KEY} MCP server failed: {status}");
            tracing::warn!(
                server_key = AKORT_DESIGN_SERVER_KEY,
                %reason,
                "built-in akort-design MCP preset unavailable"
            );
            AkortDesignMcpStatus::Unavailable { reason }
        }
    }
}
