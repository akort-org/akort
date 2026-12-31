use std::collections::{BTreeSet, HashMap};

use akort_daemon_authz::authz::{self, ActorKind, CanonicalRole};
use akort_proto::v1;
use rusqlite::params;

use super::naming::parse_external_tool_name;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::ToolDefinition;
use crate::mcp_config::{
    DEFAULT_EXTERNAL_TOOL_CAP, ExternalMcpServerConfig, ExternalMcpServerSpec,
    MCP_SERVER_CONFIG_META_PREFIX, role_admits,
};

/// Committed `UpdateRole` external-server grants per canonical role; an empty set denies every server.
pub(super) fn committed_role_grants(
    conn: &rusqlite::Connection,
) -> Result<HashMap<CanonicalRole, BTreeSet<String>>, McpError> {
    use akort_daemon_mission::harness::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride};
    let mut stmt = conn.prepare("SELECT key, value FROM meta WHERE key LIKE ?1 || '%'")?;
    let rows = stmt
        .query_map(params![ROLE_CONFIG_META_PREFIX], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut grants = HashMap::new();
    for (key, raw) in rows {
        let Some(role) = key
            .strip_prefix(ROLE_CONFIG_META_PREFIX)
            .and_then(CanonicalRole::parse)
        else {
            continue;
        };
        let granted: BTreeSet<String> = match serde_json::from_str::<RoleConfigOverride>(&raw) {
            Ok(cfg) => match cfg.allowed_external_mcp_servers {
                None => continue,
                Some(servers) => servers.into_iter().collect(),
            },
            Err(err) => {
                tracing::error!(role = role.as_str(), %err, "committed role config is corrupt; role denied external MCP servers");
                BTreeSet::new()
            }
        };
        grants
            .entry(role)
            .and_modify(|existing: &mut BTreeSet<String>| existing.retain(|s| granted.contains(s)))
            .or_insert(granted);
    }
    Ok(grants)
}

pub(super) fn granted_roles(
    server_roles: Option<&BTreeSet<String>>,
    server_key: &str,
    grants: &HashMap<CanonicalRole, BTreeSet<String>>,
) -> BTreeSet<String> {
    CanonicalRole::ALL
        .into_iter()
        .filter(|role| role_admits(server_roles, *role, grants.get(role), server_key))
        .map(|role| role.as_str().to_owned())
        .collect()
}

/// The authorization class of `role_key`: canonical keys parse directly, configured custom keys resolve through their base class, anything else is `None`.
pub(crate) async fn resolve_role_class(
    daemon: &AkortDaemon,
    role_key: &str,
) -> Option<CanonicalRole> {
    if let Some(role) = CanonicalRole::parse(role_key) {
        return Some(role);
    }
    let key = role_key.to_owned();
    daemon
        .query_ledger(move |conn| Ok(authz::effective_role_class(conn, &key)))
        .await
        .ok()
        .flatten()
}

/// An agent actor's resolved class; without a ledger only canonical keys resolve (fail closed).
pub(super) async fn actor_class(
    daemon: Option<&AkortDaemon>,
    actor: &Actor,
) -> Option<CanonicalRole> {
    let ActorKind::Agent { role_key, .. } = &actor.kind else {
        return None;
    };
    match daemon {
        Some(daemon) => resolve_role_class(daemon, role_key).await,
        None => CanonicalRole::parse(role_key),
    }
}

/// A configured custom role's own `allowed_external_mcp_servers` override; canonical keys use the per-class grants.
fn custom_role_grants_server(
    conn: &rusqlite::Connection,
    role_key: &str,
    server_key: &str,
) -> bool {
    use akort_daemon_mission::harness::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride};
    let key = format!("{ROLE_CONFIG_META_PREFIX}{role_key}");
    match crate::storage::read_meta(conn, &key) {
        Ok(Some(raw)) => match serde_json::from_str::<RoleConfigOverride>(&raw) {
            Ok(cfg) => cfg
                .allowed_external_mcp_servers
                .is_none_or(|servers| servers.iter().any(|s| s == server_key)),
            Err(_) => false,
        },
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Whether `agent_id`'s committed role may use `server_key`, by the same predicate reconcile applies.
fn committed_role_granted(
    conn: &rusqlite::Connection,
    state: &crate::state::DaemonState,
    agent_id: &str,
    server_key: &str,
) -> Result<bool, McpError> {
    let Some(agent) = state.get::<v1::Agent>(agent_id) else {
        return Ok(false);
    };
    let Some(role) = authz::effective_role_class(conn, &agent.role_key) else {
        return Ok(false);
    };
    if CanonicalRole::parse(&agent.role_key).is_none()
        && !custom_role_grants_server(conn, &agent.role_key, server_key)
    {
        return Ok(false);
    }
    let meta_key = format!("{MCP_SERVER_CONFIG_META_PREFIX}{server_key}");
    let Some(raw) = crate::storage::read_meta(conn, &meta_key)? else {
        return Ok(false);
    };
    let config = ExternalMcpServerConfig::parse(server_key, raw.as_bytes())?;
    let grants = committed_role_grants(conn)?;
    Ok(role_admits(
        config.allowed_roles.as_ref(),
        role,
        grants.get(&role),
        server_key,
    ))
}

/// The spec asks for tool approval, or an explicit runtime mode on the agent's chain requires it.
pub(super) fn tool_approval_required(
    state: &crate::state::DaemonState,
    agent_id: &str,
    spec: &ExternalMcpServerSpec,
) -> bool {
    spec.require_tool_approval
        || akort_daemon_mission::mission::control::effective_runtime_mode(state, agent_id)
            == Some(v1::RuntimeMode::ApprovalRequired)
}

/// Committed-state admission for an external call: server enabled at `generation` and the role still granted.
pub(super) fn committed_server_violation(
    tx: &crate::storage::Tx<'_>,
    agent_id: &str,
    server_key: &str,
    generation: u64,
) -> Option<(v1::IssueCode, &'static str)> {
    let Some(server) = tx.get::<v1::McpServer>(server_key) else {
        return Some((v1::IssueCode::GateBlocked, "server_removed"));
    };
    if server.state != Some(v1::McpServerState::Enabled as i32) {
        return Some((v1::IssueCode::GateBlocked, "server_disabled"));
    }
    if server.r#ref.as_ref().map_or(0, |r| r.revision) != generation {
        return Some((v1::IssueCode::RevisionConflict, "server_generation_changed"));
    }
    match committed_role_granted(tx.sql, tx.state(), agent_id, server_key) {
        Ok(true) => None,
        Ok(false) => Some((v1::IssueCode::PermissionDenied, "role_not_granted")),
        Err(err) => {
            tracing::error!(server_key, %err, "role grant unreadable; external call denied");
            Some((v1::IssueCode::PermissionDenied, "role_not_granted"))
        }
    }
}

/// Agent discovery and worker initialization pass the execution check first; owners are fenced only at execution too.
pub(super) async fn discovery_fence(
    daemon: Option<&AkortDaemon>,
    actor: &Actor,
    spec: &ExternalMcpServerSpec,
) -> Result<(), McpError> {
    let ActorKind::Agent { agent_id, .. } = &actor.kind else {
        return Ok(());
    };
    let Some(daemon) = daemon else {
        return Err(McpError::PermissionDenied(
            "agent tool discovery requires committed server state".into(),
        ));
    };
    let (agent_id, key, generation) = (agent_id.clone(), spec.server_key.clone(), spec.generation);
    let violation = daemon
        .host(move |tx| Ok(committed_server_violation(tx, &agent_id, &key, generation)))
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))?;
    match violation {
        None => Ok(()),
        Some((code, reason)) => Err(McpError::from_issue_code(code, reason)),
    }
}

/// An agent's external tool budget across all servers: its committed `UpdateRole` override, else the default cap.
pub(super) async fn role_tool_budget(daemon: Option<&AkortDaemon>, actor: &Actor) -> Option<usize> {
    let (ActorKind::Agent { role_key, .. }, Some(daemon)) = (&actor.kind, daemon) else {
        return None;
    };
    let configured =
        match akort_daemon_runtime::bound::harness::read_role_config(daemon, role_key).await {
            Ok(config) => config.and_then(|c| c.max_external_tools),
            Err(err) => {
                tracing::error!(role_key, %err, "role config unreadable; external tools denied");
                Some(0)
            }
        };
    Some(configured.unwrap_or(DEFAULT_EXTERNAL_TOOL_CAP))
}

/// Keeps the first `budget` tools ordered by server key, then tool name.
pub(super) fn apply_tool_budget(tools: &mut Vec<ToolDefinition>, budget: Option<usize>) {
    let order = |tool: &ToolDefinition| {
        parse_external_tool_name(&tool.name)
            .map(|(server, name)| (server.to_owned(), name.to_owned()))
            .unwrap_or_default()
    };
    tools.sort_by_cached_key(order);
    if let Some(budget) = budget {
        tools.truncate(budget);
    }
}
