use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use akort_proto::v1;
use bytes::Bytes;
use http::header::{ACCEPT, CONNECTION, CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use http::{Method, Request, Uri};
use http_body_util::{BodyExt, Empty, Full};
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use rusqlite::params;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, Notify};

use crate::authz::{self, ActorKind, CanonicalRole};
use crate::containment::{
    ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained,
};
use crate::daemon::{Actor, AkortDaemon};
use crate::harness::session_store::{self, Admission};
use crate::harness::workspace::{WorkspaceError, WorkspaceResolver};
use crate::mcp::McpError;
use crate::mcp::tools::{
    MCP_TOOL_PREFIX, PreparedSpill, ToolCallResult, ToolDefinition, estimate_schema_tokens,
};
use crate::process::ProcfsHost;
#[cfg(unix)]
use crate::process::{Liveness, ProcessHost};

pub const EXTERNAL_TOOL_PREFIX: &str = "ext__";
pub const MAX_EXTERNAL_SCHEMA_TOKENS: usize = 1_200;
pub const DEFAULT_EXTERNAL_TOOL_CAP: usize = 8;
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_EXTERNAL_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const SHUTDOWN_KILL_GRACE: Duration = Duration::from_millis(250);
const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const MCP_SESSION_HEADER: &str = "mcp-session-id";
const MAX_SEGMENT_LEN: usize = 128;

pub fn validate_external_segment(label: &str, value: &str) -> Result<(), McpError> {
    if value.is_empty() || value.len() > MAX_SEGMENT_LEN {
        return Err(McpError::InvalidArgument(format!(
            "{label} must be 1..={MAX_SEGMENT_LEN} bytes"
        )));
    }
    if value.contains("__") {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} cannot contain '__'"
        )));
    }
    if value.starts_with('_') || value.ends_with('_') {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} cannot start or end with '_'"
        )));
    }
    if value.starts_with(MCP_TOOL_PREFIX)
        || value.eq_ignore_ascii_case("akort")
        || value.starts_with(EXTERNAL_TOOL_PREFIX)
    {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} collides with reserved tool namespace"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(McpError::InvalidArgument(format!(
            "{label} {value:?} contains disallowed characters"
        )));
    }
    Ok(())
}

pub fn format_external_tool_name(server_key: &str, tool_name: &str) -> Result<String, McpError> {
    validate_external_segment("server_key", server_key)?;
    validate_external_segment("tool_name", tool_name)?;
    Ok(format!("{EXTERNAL_TOOL_PREFIX}{server_key}__{tool_name}"))
}

pub fn parse_external_tool_name(full_name: &str) -> Result<(&str, &str), McpError> {
    if full_name.starts_with(MCP_TOOL_PREFIX) {
        return Err(McpError::InvalidArgument(format!(
            "tool {full_name:?} is in the built-in akort.* namespace"
        )));
    }
    let rest = full_name
        .strip_prefix(EXTERNAL_TOOL_PREFIX)
        .ok_or_else(|| {
            McpError::InvalidArgument(format!(
                "external tool {full_name:?} must start with {EXTERNAL_TOOL_PREFIX:?}"
            ))
        })?;
    let (server_key, tool_name) = rest.split_once("__").ok_or_else(|| {
        McpError::InvalidArgument(format!(
            "external tool {full_name:?} must match ext__<server_key>__<tool_name>"
        ))
    })?;
    validate_external_segment("server_key", server_key)?;
    validate_external_segment("tool_name", tool_name)?;
    Ok((server_key, tool_name))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PoolKey {
    pub server_key: String,
    pub credential_scope_digest: String,
    pub workspace_scope: String,
}

#[derive(Debug)]
pub struct ScopedToolListing {
    pub tools: Vec<ToolDefinition>,
    pub skipped: Vec<(String, McpError)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentExternalScope {
    /// `None` admits every registered credential scope in the workspace (store-derived binds).
    pub credential_scope_digest: Option<String>,
    pub workspace_scope: String,
}

impl AgentExternalScope {
    fn admits(&self, spec: &ExternalMcpServerSpec) -> bool {
        spec.workspace_scope == self.workspace_scope
            && self
                .credential_scope_digest
                .as_deref()
                .is_none_or(|digest| spec.credential_scope_digest == digest)
    }
}

/// One env, header or arg value; `Debug` never prints the value.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigValue {
    Plain(String),
    SecretRef(String),
}

impl std::fmt::Debug for ConfigValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Plain(_) => "Plain(<redacted>)",
            Self::SecretRef(_) => "SecretRef(<redacted>)",
        })
    }
}

impl From<&str> for ConfigValue {
    fn from(value: &str) -> Self {
        Self::Plain(value.to_owned())
    }
}

impl From<String> for ConfigValue {
    fn from(value: String) -> Self {
        Self::Plain(value)
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalMcpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<ConfigValue>,
        #[serde(default)]
        env: BTreeMap<String, ConfigValue>,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, ConfigValue>,
    },
}

impl std::fmt::Debug for ExternalMcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio { args, env, .. } => f
                .debug_struct("Stdio")
                .field("args", &args.len())
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .finish_non_exhaustive(),
            Self::StreamableHttp { headers, .. } => f
                .debug_struct("StreamableHttp")
                .field("header_keys", &headers.keys().collect::<Vec<_>>())
                .finish_non_exhaustive(),
        }
    }
}

pub const MCP_SERVER_CONFIG_META_PREFIX: &str = "mcp_server_config:";

fn env_key_allows_plain_value(key: &str) -> bool {
    matches!(
        key,
        "PATH" | "HOME" | "LANG" | "TZ" | "RUST_LOG" | "NODE_ENV" | "NO_COLOR"
    ) || key.starts_with("LC_")
}

/// A rejected MCP config field; names the field and never carries its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFieldError {
    pub field: String,
    pub reason: &'static str,
    pub unsupported: bool,
}

impl ConfigFieldError {
    fn invalid(field: impl Into<String>, reason: &'static str) -> Self {
        Self {
            field: field.into(),
            reason,
            unsupported: false,
        }
    }
}

impl std::fmt::Display for ConfigFieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.reason)
    }
}

impl From<ConfigFieldError> for McpError {
    fn from(err: ConfigFieldError) -> Self {
        if err.unsupported {
            McpError::Unsupported(err.to_string())
        } else {
            McpError::InvalidArgument(err.to_string())
        }
    }
}

const CREDENTIAL_FLAGS: [&str; 5] = [
    "--token",
    "--api-key",
    "--api_key",
    "--password",
    "--secret",
];

/// Defense in depth, not a boundary: the owner declares each value `plain` or `secret_ref`, and this only
/// catches obvious credentials declared plain (`--token=v`, `--token v`, `-H`/`--header` Authorization).
fn looks_like_inline_credential(arg: &str, previous: Option<&str>) -> bool {
    let arg = arg.trim().to_ascii_lowercase();
    let previous = previous.map(|p| p.trim().to_ascii_lowercase());
    let previous = previous.as_deref();
    if CREDENTIAL_FLAGS.iter().any(|flag| {
        arg.strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
            || previous == Some(*flag)
    }) {
        return true;
    }
    let header = arg
        .strip_prefix("--header=")
        .or_else(|| arg.strip_prefix("-h"))
        .map(str::trim_start);
    let after_header_flag = matches!(previous, Some("-h" | "--header"));
    header.is_some_and(|h| h.starts_with("authorization"))
        || (after_header_flag && arg.starts_with("authorization"))
}

fn check_value(
    field: &str,
    value: &ConfigValue,
    plain_allowed: bool,
) -> Result<(), ConfigFieldError> {
    match value {
        ConfigValue::SecretRef(id) if id.trim().is_empty() => Err(ConfigFieldError::invalid(
            field,
            "secret_ref must name a host secret",
        )),
        ConfigValue::SecretRef(_) => Ok(()),
        ConfigValue::Plain(_) if plain_allowed => Ok(()),
        ConfigValue::Plain(_) => Err(ConfigFieldError::invalid(
            field,
            "must be a secret_ref; plain values are only allowed for env PATH, HOME, LANG, LC_*, TZ, RUST_LOG, NODE_ENV, NO_COLOR and for args",
        )),
    }
}

fn validate_allowed_roles(roles: Option<&BTreeSet<String>>) -> Result<(), ConfigFieldError> {
    if roles
        .into_iter()
        .flatten()
        .any(|role| CanonicalRole::parse(role).is_none())
    {
        return Err(ConfigFieldError::invalid(
            "config.allowed_roles",
            "names an unknown role",
        ));
    }
    Ok(())
}

fn validate_allowed_tools(tools: Option<&BTreeSet<String>>) -> Result<(), McpError> {
    for tool in tools.into_iter().flatten() {
        validate_external_segment("allowed_tools entry", tool)?;
    }
    Ok(())
}

fn validate_workspace_root_flag(flag: Option<&str>) -> Result<(), McpError> {
    let Some(flag) = flag else {
        return Ok(());
    };
    let rest = flag.strip_prefix("--").ok_or_else(|| {
        McpError::InvalidArgument(format!("workspace_root_flag {flag:?} must start with '--'"))
    })?;
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(McpError::InvalidArgument(format!(
            "workspace_root_flag {flag:?} must contain only [A-Za-z0-9_-] after '--'"
        )));
    }
    Ok(())
}

/// The one MCP transport policy, applied to fresh `SetMcpServer` mutations, committed rows and registration.
/// Committed `meta` keeps owner-declared plain values the pool needs; `receipts.request` stores only value digests.
pub fn validate_transport(transport: &ExternalMcpTransport) -> Result<(), ConfigFieldError> {
    match transport {
        ExternalMcpTransport::Stdio { command, args, env } => {
            if command.trim().is_empty() {
                return Err(ConfigFieldError::invalid(
                    "config.stdio.command",
                    "must be non-empty",
                ));
            }
            for (key, value) in env {
                let field = format!("config.stdio.env[{key}]");
                if key.is_empty() || key.contains(['=', '\0']) {
                    return Err(ConfigFieldError::invalid(field, "is not a valid env name"));
                }
                check_value(&field, value, env_key_allows_plain_value(key))?;
            }
            let mut previous: Option<&str> = None;
            for (index, value) in args.iter().enumerate() {
                let field = format!("config.stdio.args[{index}]");
                check_value(&field, value, true)?;
                match value {
                    ConfigValue::Plain(arg) => {
                        if looks_like_inline_credential(arg, previous) {
                            return Err(ConfigFieldError::invalid(
                                field,
                                "looks like an inline credential; pass it as a secret_ref",
                            ));
                        }
                        previous = Some(arg);
                    }
                    ConfigValue::SecretRef(_) => previous = None,
                }
            }
        }
        ExternalMcpTransport::StreamableHttp { url, headers } => {
            for (key, value) in headers {
                check_value(&format!("config.http.headers[{key}]"), value, false)?;
            }
            const URL: &str = "config.http.url";
            if url.contains('#') {
                return Err(ConfigFieldError::invalid(URL, "must not carry a fragment"));
            }
            let uri: Uri = url
                .parse()
                .map_err(|_| ConfigFieldError::invalid(URL, "is not a valid URL"))?;
            let Some(authority) = uri.authority().filter(|a| !a.host().is_empty()) else {
                return Err(ConfigFieldError::invalid(URL, "must include a host"));
            };
            if authority.as_str().contains('@') {
                return Err(ConfigFieldError::invalid(
                    URL,
                    "must not carry userinfo; pass credentials as a secret_ref header",
                ));
            }
            if uri.query().is_some() {
                return Err(ConfigFieldError::invalid(
                    URL,
                    "must not carry a query string; pass credentials as a secret_ref header",
                ));
            }
            match uri.scheme_str() {
                Some("http" | "https") => {}
                _ => {
                    return Err(ConfigFieldError::invalid(
                        URL,
                        "scheme must be http or https",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Committed `UpdateRole` external-server grants per canonical role; an empty set denies every server.
fn committed_role_grants(
    conn: &rusqlite::Connection,
) -> Result<HashMap<CanonicalRole, BTreeSet<String>>, McpError> {
    use crate::harness::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride};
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

/// Default-deny: the server must list the role, and the role's committed override (if any) must list the server.
pub(crate) fn role_admits(
    server_roles: Option<&BTreeSet<String>>,
    role: CanonicalRole,
    role_grant: Option<&BTreeSet<String>>,
    server_key: &str,
) -> bool {
    server_roles.is_some_and(|allowed| {
        allowed
            .iter()
            .any(|entry| CanonicalRole::parse(entry) == Some(role))
    }) && role_grant.is_none_or(|servers| servers.contains(server_key))
}

fn granted_roles(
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
async fn actor_class(daemon: Option<&AkortDaemon>, actor: &Actor) -> Option<CanonicalRole> {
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
    use crate::harness::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride};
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
fn tool_approval_required(
    state: &crate::state::DaemonState,
    agent_id: &str,
    spec: &ExternalMcpServerSpec,
) -> bool {
    spec.require_tool_approval
        || crate::mission::control::effective_runtime_mode(state, agent_id)
            == Some(v1::RuntimeMode::ApprovalRequired)
}

/// Committed-state admission for an external call: server enabled at `generation` and the role still granted.
fn committed_server_violation(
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
async fn discovery_fence(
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
async fn role_tool_budget(daemon: Option<&AkortDaemon>, actor: &Actor) -> Option<usize> {
    let (ActorKind::Agent { role_key, .. }, Some(daemon)) = (&actor.kind, daemon) else {
        return None;
    };
    let configured = match crate::harness::read_role_config(daemon, role_key).await {
        Ok(config) => config.and_then(|c| c.max_external_tools),
        Err(err) => {
            tracing::error!(role_key, %err, "role config unreadable; external tools denied");
            Some(0)
        }
    };
    Some(configured.unwrap_or(DEFAULT_EXTERNAL_TOOL_CAP))
}

/// Keeps the first `budget` tools ordered by server key, then tool name.
fn apply_tool_budget(tools: &mut Vec<ToolDefinition>, budget: Option<usize>) {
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

/// A transport with every value resolved to plain text, held only for spawn/connect.
enum ResolvedTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    StreamableHttp {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

/// Fails closed on any `secret_ref` because akortd has no secret store yet.
fn resolve_value(value: &ConfigValue) -> Result<String, McpError> {
    match value {
        ConfigValue::Plain(value) => Ok(value.clone()),
        ConfigValue::SecretRef(_) => Err(McpError::Unsupported(
            "secret store not available until Wave 3C/08".into(),
        )),
    }
}

fn resolve_transport_secrets(
    transport: &ExternalMcpTransport,
) -> Result<ResolvedTransport, McpError> {
    let resolve_map = |map: &BTreeMap<String, ConfigValue>| {
        map.iter()
            .map(|(k, v)| Ok((k.clone(), resolve_value(v)?)))
            .collect::<Result<BTreeMap<_, _>, McpError>>()
    };
    Ok(match transport {
        ExternalMcpTransport::Stdio { command, args, env } => ResolvedTransport::Stdio {
            command: command.clone(),
            args: args.iter().map(resolve_value).collect::<Result<_, _>>()?,
            env: resolve_map(env)?,
        },
        ExternalMcpTransport::StreamableHttp { url, headers } => {
            ResolvedTransport::StreamableHttp {
                url: url.clone(),
                headers: resolve_map(headers)?,
            }
        }
    })
}

/// The committed `mcp_server_config:<key>` row, converted from a validated `SetMcpServer.config`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalMcpServerConfig {
    pub transport: ExternalMcpTransport,
    #[serde(default)]
    pub allowed_roles: Option<BTreeSet<String>>,
    #[serde(default)]
    pub require_tool_approval: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root_flag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tools: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_tool_budget_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_budget_tokens: Option<usize>,
}

fn proto_value(field: &str, value: &v1::ConfigValue) -> Result<ConfigValue, ConfigFieldError> {
    use v1::config_value::Value;
    match &value.value {
        Some(Value::Plain(v)) => Ok(ConfigValue::Plain(v.clone())),
        Some(Value::SecretRef(v)) => Ok(ConfigValue::SecretRef(v.clone())),
        None => Err(ConfigFieldError::invalid(
            field,
            "must set plain or secret_ref",
        )),
    }
}

impl ExternalMcpServerConfig {
    /// Validates a typed `SetMcpServer.config` into its committed form.
    pub fn from_proto(config: &v1::McpServerConfig) -> Result<Self, ConfigFieldError> {
        use v1::mcp_server_config::Transport;
        let proto_map = |prefix: &str, map: &BTreeMap<String, v1::ConfigValue>| {
            map.iter()
                .map(|(k, v)| Ok((k.clone(), proto_value(&format!("{prefix}[{k}]"), v)?)))
                .collect::<Result<BTreeMap<_, _>, ConfigFieldError>>()
        };
        let transport = match &config.transport {
            Some(Transport::Stdio(stdio)) => ExternalMcpTransport::Stdio {
                command: stdio.command.clone(),
                args: stdio
                    .args
                    .iter()
                    .enumerate()
                    .map(|(i, v)| proto_value(&format!("config.stdio.args[{i}]"), v))
                    .collect::<Result<_, _>>()?,
                env: proto_map("config.stdio.env", &stdio.env)?,
            },
            Some(Transport::Http(http)) => ExternalMcpTransport::StreamableHttp {
                url: http.url.clone(),
                headers: proto_map("config.http.headers", &http.headers)?,
            },
            None => {
                return Err(ConfigFieldError::invalid(
                    "config.transport",
                    "must set stdio or http",
                ));
            }
        };
        let parsed = Self {
            transport,
            allowed_roles: (!config.allowed_roles.is_empty())
                .then(|| config.allowed_roles.iter().cloned().collect()),
            require_tool_approval: config.require_tool_approval,
            allowed_tools: None,
            workspace_root_flag: None,
            max_tools: None,
            raw_tool_budget_tokens: None,
            tool_budget_tokens: None,
        };
        validate_transport(&parsed.transport)?;
        validate_allowed_roles(parsed.allowed_roles.as_ref())?;
        Ok(parsed)
    }

    /// Reads a committed row back under the same policy it was admitted with.
    pub fn parse(server_key: &str, bytes: &[u8]) -> Result<Self, McpError> {
        let config: Self = serde_json::from_slice(bytes).map_err(|err| {
            McpError::InvalidArgument(format!(
                "invalid external MCP server config at line {} column {}",
                err.line(),
                err.column()
            ))
        })?;
        config.to_spec(server_key, "/").validate()?;
        Ok(config)
    }

    pub fn transport_key(&self) -> &'static str {
        match self.transport {
            ExternalMcpTransport::Stdio { .. } => "stdio",
            ExternalMcpTransport::StreamableHttp { .. } => "streamable_http",
        }
    }

    pub fn credential_scope_digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let credentials = match &self.transport {
            ExternalMcpTransport::Stdio { env, .. } => json!({ "env": env }),
            ExternalMcpTransport::StreamableHttp { url, headers } => {
                json!({ "url": url, "headers": headers })
            }
        };
        let digest = Sha256::digest(credentials.to_string().as_bytes());
        format!("sha256:{}", hex::encode(digest))
    }

    pub fn to_spec(&self, server_key: &str, workspace_scope: &str) -> ExternalMcpServerSpec {
        let mut spec = ExternalMcpServerSpec::new(
            server_key,
            self.transport.clone(),
            self.credential_scope_digest(),
            workspace_scope,
        )
        .with_require_tool_approval(self.require_tool_approval);
        spec.allowed_roles = self.allowed_roles.clone();
        spec.allowed_tools = self.allowed_tools.clone();
        spec.workspace_root_flag = self.workspace_root_flag.clone();
        if let Some(max_tools) = self.max_tools {
            spec.max_tools = Some(max_tools);
        }
        spec.raw_tool_budget_tokens = self.raw_tool_budget_tokens;
        if let Some(tool_budget_tokens) = self.tool_budget_tokens {
            spec.tool_budget_tokens = tool_budget_tokens;
        }
        spec
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalMcpServerSpec {
    pub server_key: String,
    pub transport: ExternalMcpTransport,
    pub credential_scope_digest: String,
    pub workspace_scope: String,
    pub raw_tool_budget_tokens: Option<usize>,
    pub tool_budget_tokens: usize,
    pub max_tools: Option<usize>,
    pub allowed_roles: Option<BTreeSet<String>>,
    pub require_tool_approval: bool,
    pub allowed_tools: Option<BTreeSet<String>>,
    pub workspace_root_flag: Option<String>,
    pub generation: u64,
}

impl ExternalMcpServerSpec {
    pub fn new(
        server_key: impl Into<String>,
        transport: ExternalMcpTransport,
        credential_scope_digest: impl Into<String>,
        workspace_scope: impl Into<String>,
    ) -> Self {
        Self {
            server_key: server_key.into(),
            transport,
            credential_scope_digest: credential_scope_digest.into(),
            workspace_scope: workspace_scope.into(),
            raw_tool_budget_tokens: None,
            tool_budget_tokens: MAX_EXTERNAL_SCHEMA_TOKENS,
            max_tools: Some(DEFAULT_EXTERNAL_TOOL_CAP),
            allowed_roles: None,
            require_tool_approval: false,
            allowed_tools: None,
            workspace_root_flag: None,
            generation: 0,
        }
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    pub fn with_raw_tool_budget_tokens(mut self, tokens: Option<usize>) -> Self {
        self.raw_tool_budget_tokens = tokens;
        self
    }

    pub fn with_tool_budget_tokens(mut self, tokens: usize) -> Self {
        self.tool_budget_tokens = tokens;
        self
    }

    pub fn with_max_tools(mut self, max_tools: Option<usize>) -> Self {
        self.max_tools = max_tools;
        self
    }

    pub fn with_allowed_roles(
        mut self,
        roles: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.allowed_roles = Some(roles.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_require_tool_approval(mut self, required: bool) -> Self {
        self.require_tool_approval = required;
        self
    }

    pub fn with_allowed_tools(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.allowed_tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_workspace_root_flag(mut self, flag: impl Into<String>) -> Self {
        self.workspace_root_flag = Some(flag.into());
        self
    }

    pub fn pool_key(&self) -> PoolKey {
        PoolKey {
            server_key: self.server_key.clone(),
            credential_scope_digest: self.credential_scope_digest.clone(),
            workspace_scope: self.workspace_scope.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), McpError> {
        validate_external_segment("server_key", &self.server_key)?;
        if self.credential_scope_digest.trim().is_empty() {
            return Err(McpError::InvalidArgument(
                "credential_scope_digest is required for pool isolation".into(),
            ));
        }
        if self.workspace_scope.trim().is_empty() {
            return Err(McpError::InvalidArgument(
                "workspace_scope is required for pool isolation".into(),
            ));
        }
        if let Some(raw_budget) = self.raw_tool_budget_tokens
            && (raw_budget == 0 || raw_budget > MAX_EXTERNAL_SCHEMA_TOKENS)
        {
            return Err(McpError::InvalidArgument(format!(
                "raw_tool_budget_tokens ({raw_budget}) must be in 1..={MAX_EXTERNAL_SCHEMA_TOKENS}"
            )));
        }
        if self.tool_budget_tokens == 0 || self.tool_budget_tokens > MAX_EXTERNAL_SCHEMA_TOKENS {
            return Err(McpError::InvalidArgument(format!(
                "tool_budget_tokens ({}) must be in 1..={MAX_EXTERNAL_SCHEMA_TOKENS}",
                self.tool_budget_tokens
            )));
        }
        validate_transport(&self.transport)?;
        validate_allowed_roles(self.allowed_roles.as_ref())?;
        validate_allowed_tools(self.allowed_tools.as_ref())?;
        validate_workspace_root_flag(self.workspace_root_flag.as_deref())?;
        if self.workspace_root_flag.is_some()
            && !matches!(self.transport, ExternalMcpTransport::Stdio { .. })
        {
            return Err(McpError::InvalidArgument(
                "workspace_root_flag is only supported for stdio transports".into(),
            ));
        }
        Ok(())
    }

    /// `class` is the agent's `resolve_role_class`; owners and devices ignore it.
    fn allows_actor(&self, actor: &Actor, class: Option<CanonicalRole>) -> bool {
        match &actor.kind {
            ActorKind::Owner | ActorKind::Device => true,
            ActorKind::Agent { .. } => class.is_some_and(|role| {
                role_admits(self.allowed_roles.as_ref(), role, None, &self.server_key)
            }),
            ActorKind::Bridge { .. } => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExternalHttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Bytes>,
}

#[derive(Debug, Clone)]
pub struct ExternalHttpResponse {
    pub status: http::StatusCode,
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
}

pub type ExternalHttpFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ExternalHttpResponse, McpError>> + Send + 'a>>;

pub trait ExternalHttpClient: Send + Sync {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a>;
}

#[derive(Debug, Default)]
pub struct HyperStreamableHttpClient;

impl ExternalHttpClient for HyperStreamableHttpClient {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        Box::pin(async move {
            let uri: Uri = request.url.parse().map_err(|err| {
                McpError::InvalidArgument(format!("invalid remote MCP url: {err}"))
            })?;
            match uri.scheme_str() {
                Some("http") => {}
                Some("https") => {
                    return Err(McpError::Unsupported(
                        "https external MCP servers require a TLS-capable ExternalHttpClient"
                            .into(),
                    ));
                }
                other => {
                    return Err(McpError::InvalidArgument(format!(
                        "unsupported remote MCP scheme {other:?}"
                    )));
                }
            }
            let authority = uri.authority().ok_or_else(|| {
                McpError::InvalidArgument("remote MCP url missing authority".into())
            })?;
            let host = authority.host();
            let port = authority.port_u16().unwrap_or(80);
            let stream = TcpStream::connect((host, port))
                .await
                .map_err(|err| McpError::Internal(format!("remote MCP connect failed: {err}")))?;
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|err| {
                    McpError::Internal(format!("remote MCP HTTP handshake failed: {err}"))
                })?;
            tokio::spawn(async move {
                let _ = conn.await;
            });

            let path = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
            let mut builder = Request::builder().method(request.method).uri(path);
            let host_header = if authority.port_u16().is_some() {
                format!("{host}:{port}")
            } else {
                host.to_owned()
            };
            builder = builder
                .header(HOST, host_header)
                .header(CONNECTION, "close")
                .header(ACCEPT, "application/json, text/event-stream");
            for (k, v) in &request.headers {
                let name = HeaderName::from_bytes(k.as_bytes()).map_err(|err| {
                    McpError::InvalidArgument(format!("invalid header name {k:?}: {err}"))
                })?;
                let val = HeaderValue::from_str(v).map_err(|err| {
                    McpError::InvalidArgument(format!("invalid header value for {k:?}: {err}"))
                })?;
                builder = builder.header(name, val);
            }
            let http_req = match request.body {
                Some(bytes) => builder
                    .header(CONTENT_TYPE, "application/json")
                    .body(Full::new(bytes).map_err(|never| match never {}).boxed())
                    .map_err(|err| {
                        McpError::Internal(format!("build remote MCP request: {err}"))
                    })?,
                None => builder
                    .body(
                        Empty::<Bytes>::new()
                            .map_err(|never| match never {})
                            .boxed(),
                    )
                    .map_err(|err| {
                        McpError::Internal(format!("build remote MCP request: {err}"))
                    })?,
            };
            let resp = sender
                .send_request(http_req)
                .await
                .map_err(|err| McpError::Internal(format!("remote MCP request failed: {err}")))?;
            let status = resp.status();
            let mut headers = BTreeMap::new();
            for (name, val) in resp.headers() {
                if let Ok(text) = val.to_str() {
                    headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
                }
            }
            let mut body_bytes = Vec::new();
            let mut body = resp.into_body();
            while let Some(frame_res) = body.frame().await {
                let frame = frame_res.map_err(|err| {
                    McpError::Internal(format!("read remote MCP response body: {err}"))
                })?;
                if let Some(chunk) = frame.data_ref() {
                    if body_bytes.len() + chunk.len() > MAX_EXTERNAL_RESPONSE_BYTES {
                        return Err(McpError::Internal(
                            "remote MCP response exceeded 16 MiB bound".into(),
                        ));
                    }
                    body_bytes.extend_from_slice(chunk);
                }
            }
            Ok(ExternalHttpResponse {
                status,
                headers,
                body: Bytes::from(body_bytes),
            })
        })
    }
}

#[derive(Clone)]
pub struct ExternalPoolConfig {
    pub rpc_timeout: Duration,
    pub drain_timeout: Duration,
    pub containment: Option<ContainmentPolicy>,
    pub state_dir: Option<PathBuf>,
    pub http_client: Arc<dyn ExternalHttpClient>,
    /// Maps a pool key's `workspace_scope` to the stdio worker's cwd; unknown scopes get none.
    pub workspaces: Arc<WorkspaceResolver>,
}

impl Default for ExternalPoolConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalPoolConfig {
    pub fn new() -> Self {
        Self {
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            containment: None,
            state_dir: None,
            http_client: Arc::new(HyperStreamableHttpClient),
            workspaces: Arc::default(),
        }
    }

    pub fn from_daemon(daemon: &AkortDaemon) -> Self {
        let state_dir =
            (!daemon.state_dir().as_os_str().is_empty()).then(|| daemon.state_dir().to_path_buf());
        Self {
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            containment: Some(ContainmentPolicy::from_daemon(daemon)),
            state_dir,
            http_client: Arc::new(HyperStreamableHttpClient),
            workspaces: Arc::default(),
        }
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    pub fn with_containment(mut self, policy: ContainmentPolicy, state_dir: PathBuf) -> Self {
        self.containment = Some(policy);
        self.state_dir = Some(state_dir);
        self
    }

    pub fn with_http_client(mut self, client: Arc<dyn ExternalHttpClient>) -> Self {
        self.http_client = client;
        self
    }

    pub fn with_workspaces(mut self, workspaces: Arc<WorkspaceResolver>) -> Self {
        self.workspaces = workspaces;
        self
    }
}

struct StdioWorker {
    child: Child,
    pid: Option<u32>,
    #[cfg_attr(not(unix), allow(dead_code))]
    start_identity: Option<String>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    next_id: AtomicU64,
}

impl Drop for StdioWorker {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        let _ = self.child.start_kill();
    }
}

fn resolve_workspace_root(
    scope: &str,
    workspaces: &WorkspaceResolver,
    bound_roots: &HashMap<String, PathBuf>,
) -> Result<PathBuf, WorkspaceError> {
    match workspaces.resolve(scope) {
        Ok(path) => Ok(path),
        Err(WorkspaceError::Unknown(_)) => {
            let Some(recorded) = bound_roots.get(scope) else {
                return Err(WorkspaceError::Unknown(scope.to_owned()));
            };
            match std::fs::canonicalize(recorded) {
                Ok(now) if now == *recorded && now.is_dir() => Ok(now),
                Ok(now) if now != *recorded => Err(WorkspaceError::Invalid {
                    id: scope.to_owned(),
                    path: recorded.clone(),
                    reason: format!("now resolves to {}", now.display()),
                }),
                Ok(_) => Err(WorkspaceError::Invalid {
                    id: scope.to_owned(),
                    path: recorded.clone(),
                    reason: "not a directory".into(),
                }),
                Err(error) => Err(WorkspaceError::Invalid {
                    id: scope.to_owned(),
                    path: recorded.clone(),
                    reason: error.to_string(),
                }),
            }
        }
        Err(error) => Err(error),
    }
}

fn resolve_agent_store_workspace(
    sql: &rusqlite::Connection,
    state: &crate::state::DaemonState,
    agent_id: &str,
    workspaces: &WorkspaceResolver,
    state_dir: &Path,
) -> Result<Option<(String, Option<PathBuf>)>, crate::error::Rejection> {
    let Some(mission_id) = state
        .internal
        .agents
        .get(agent_id)
        .map(|a| a.mission_id.as_str())
    else {
        return Ok(None);
    };
    let Some(project_id) = state
        .get::<v1::Mission>(mission_id)
        .map(|m| m.project_id.as_str())
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let workspace_ref = state
        .get::<v1::Project>(project_id)
        .and_then(|p| p.workspace_ref.as_ref())
        .filter(|w| !w.id.trim().is_empty());
    let bound = crate::docs::bound_root(sql, project_id)
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    let Some(scope) = workspace_ref
        .map(|w| w.id.clone())
        .or_else(|| bound.as_ref().map(|_| format!("project:{project_id}")))
    else {
        return Ok(None);
    };
    if workspaces.resolve(&scope).is_ok() {
        return Ok(Some((scope, None)));
    }
    let Some(bound_path) = bound else {
        return Ok(Some((scope, None)));
    };
    let validated = match workspace_ref.map(|w| w.kind.as_str()) {
        Some(crate::docs::REPO_BINDING_KIND) => {
            if workspace_ref.is_some_and(|w| Path::new(&w.id) != bound_path.as_path()) {
                None
            } else if !state_dir.as_os_str().is_empty() {
                crate::import::contained_repo(&bound_path, state_dir).ok()
            } else {
                std::fs::canonicalize(&bound_path)
                    .ok()
                    .filter(|p| p.is_dir())
            }
        }
        Some(crate::harness::workspace::DIR_BINDING_KIND) => {
            if workspace_ref.is_some_and(|w| Path::new(&w.id) != bound_path.as_path()) {
                None
            } else if !state_dir.as_os_str().is_empty() {
                crate::import::contained_path(&bound_path, state_dir)
                    .ok()
                    .filter(|p| p.is_dir())
            } else {
                std::fs::canonicalize(&bound_path)
                    .ok()
                    .filter(|p| p.is_dir())
            }
        }
        _ => {
            if !state_dir.as_os_str().is_empty() {
                crate::import::contained_path(&bound_path, state_dir)
                    .ok()
                    .filter(|p| p.is_dir())
            } else {
                std::fs::canonicalize(&bound_path)
                    .ok()
                    .filter(|p| p.is_dir())
            }
        }
    };
    Ok(Some((scope, validated)))
}

impl StdioWorker {
    async fn spawn(
        key: &PoolKey,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        workspace_root_flag: Option<&str>,
        config: &ExternalPoolConfig,
        bound_roots: &HashMap<String, PathBuf>,
    ) -> Result<Self, McpError> {
        let mut spawn_args = args.to_vec();
        let workspace_path = if let Some(flag) = workspace_root_flag {
            if key.workspace_scope.trim().is_empty() {
                return Err(McpError::InvalidArgument(format!(
                    "external MCP server {:?} requires a non-empty workspace_scope for {flag}",
                    key.server_key
                )));
            }
            let resolved =
                resolve_workspace_root(&key.workspace_scope, &config.workspaces, bound_roots)
                    .map_err(|error| {
                        McpError::Unsupported(format!(
                            "external MCP server {:?} requires a resolvable workspace root for {:?} ({flag}): {error}",
                            key.server_key, key.workspace_scope
                        ))
                    })?;
            let canonical = std::fs::canonicalize(&resolved).map_err(|error| {
                McpError::Unsupported(format!(
                    "external MCP server {:?} workspace root {} is not accessible: {error}",
                    key.server_key,
                    resolved.display()
                ))
            })?;
            if !canonical.is_dir() {
                return Err(McpError::Unsupported(format!(
                    "external MCP server {:?} workspace root {} is not a directory",
                    key.server_key,
                    canonical.display()
                )));
            }
            let root_arg = canonical.to_str().ok_or_else(|| {
                McpError::InvalidArgument(format!(
                    "external MCP server {:?} workspace root is not valid UTF-8",
                    key.server_key
                ))
            })?;
            spawn_args.push(flag.to_owned());
            spawn_args.push(root_arg.to_owned());
            Some(canonical)
        } else {
            match resolve_workspace_root(&key.workspace_scope, &config.workspaces, bound_roots) {
                Ok(path) => Some(path),
                Err(WorkspaceError::Unknown(_)) => None,
                Err(error) => return Err(McpError::Unsupported(error.to_string())),
            }
        };
        let mut child = spawn_stdio_child(
            key,
            command,
            &spawn_args,
            env,
            workspace_path.as_deref(),
            config,
        )?;
        let pid = child.id();
        let start_identity = pid.and_then(ProcfsHost::start_identity);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Internal("stdio worker missing stdin pipe".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Internal("stdio worker missing stdout pipe".into()))?;
        let stderr_task = child.stderr.take().map(|stderr| {
            let server_key = key.server_key.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                tracing::debug!(server_key = %server_key, "external mcp stderr: {trimmed}");
                            }
                        }
                    }
                }
            })
        });
        let mut worker = Self {
            child,
            pid,
            start_identity,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr_task,
            next_id: AtomicU64::new(1),
        };
        if let Err(err) = worker.handshake(config.rpc_timeout).await {
            worker.terminate().await;
            return Err(err);
        }
        Ok(worker)
    }

    async fn handshake(&mut self, timeout: Duration) -> Result<(), McpError> {
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "akortd",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = self.rpc("initialize", init_params, timeout).await?;
        self.notify("notifications/initialized", json!({}), timeout)
            .await?;
        Ok(())
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), McpError> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| McpError::Internal("stdio worker stdin closed".into()))?;
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        tokio::time::timeout(timeout, async {
            stdin.write_all(line.as_bytes()).await.map_err(|err| {
                McpError::Internal(format!("write stdio MCP notification: {err}"))
            })?;
            stdin
                .flush()
                .await
                .map_err(|err| McpError::Internal(format!("flush stdio MCP notification: {err}")))
        })
        .await
        .map_err(|_| McpError::Internal(format!("stdio external MCP timed out on {method}")))?
    }

    async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut encoded = serde_json::to_string(&req)?;
        encoded.push('\n');
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| McpError::Internal("stdio worker stdin closed".into()))?;
        let stdout = &mut self.stdout;

        tokio::time::timeout(timeout, async {
            stdin
                .write_all(encoded.as_bytes())
                .await
                .map_err(|err| McpError::Internal(format!("write stdio MCP request: {err}")))?;
            stdin
                .flush()
                .await
                .map_err(|err| McpError::Internal(format!("flush stdio MCP request: {err}")))?;
            let mut raw = Vec::new();
            loop {
                raw.clear();
                let n = read_bounded_line(stdout, &mut raw, MAX_EXTERNAL_RESPONSE_BYTES).await?;
                if n == 0 {
                    return Err(McpError::Internal(
                        "stdio external MCP worker closed stdout before responding".into(),
                    ));
                }
                let text = std::str::from_utf8(&raw).map_err(|err| {
                    McpError::Internal(format!("stdio external MCP returned invalid UTF-8: {err}"))
                })?;
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
                    McpError::Internal(format!("stdio external MCP returned invalid JSON: {err}"))
                })?;
                let Some(resp_id) = parsed.get("id") else {
                    continue;
                };
                if resp_id.as_u64() != Some(id) {
                    continue;
                }
                return extract_jsonrpc_result(parsed);
            }
        })
        .await
        .map_err(|_| McpError::Internal(format!("stdio external MCP timed out on {method}")))?
    }

    async fn terminate(&mut self) {
        self.stdin.take();
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(150), self.child.wait()).await
        {
            if let Some(task) = self.stderr_task.take() {
                task.abort();
            }
            return;
        }
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            signal_verified_process_group(
                pid,
                self.start_identity.as_deref(),
                rustix::process::Signal::TERM,
            );
        }
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await
        {
            if let Some(task) = self.stderr_task.take() {
                task.abort();
            }
            return;
        }
        self.kill().await;
    }

    async fn kill(&mut self) {
        self.stdin.take();
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            signal_verified_process_group(
                pid,
                self.start_identity.as_deref(),
                rustix::process::Signal::KILL,
            );
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

#[cfg(unix)]
fn signal_verified_process_group(
    pid: u32,
    start_identity: Option<&str>,
    signal: rustix::process::Signal,
) {
    if let Some(expected) = start_identity
        && ProcfsHost.inspect(pid, expected) != Liveness::Alive
    {
        return;
    }
    let Ok(raw_pid) = i32::try_from(pid) else {
        return;
    };
    let Some(typed_pid) = rustix::process::Pid::from_raw(raw_pid) else {
        return;
    };
    if rustix::process::kill_process_group(typed_pid, signal).is_err() {
        let _ = rustix::process::kill_process(typed_pid, signal);
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, McpError> {
    let mut total = 0usize;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|err| McpError::Internal(format!("read stdio MCP stdout: {err}")))?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = pos + 1;
            if total + chunk_len > max_bytes {
                return Err(McpError::Internal(
                    "stdio external MCP response exceeded 16 MiB bound".into(),
                ));
            }
            buf.extend_from_slice(&available[..chunk_len]);
            reader.consume(chunk_len);
            total += chunk_len;
            return Ok(total);
        }
        let chunk_len = available.len();
        if total + chunk_len > max_bytes {
            return Err(McpError::Internal(
                "stdio external MCP response exceeded 16 MiB bound".into(),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
        total += chunk_len;
    }
}

#[derive(Debug, Clone)]
pub struct ContainedStdioLaunch {
    pub spec: WorkerSandboxSpec,
    pub program: PathBuf,
}

pub fn prepare_contained_stdio_launch(
    key: &PoolKey,
    command: &str,
    env: &BTreeMap<String, String>,
    workspace_path: &Path,
    state_dir: &Path,
    policy: &ContainmentPolicy,
) -> Result<ContainedStdioLaunch, McpError> {
    let worker_id = format!(
        "ext-{}-{}",
        key.server_key,
        &key.credential_scope_digest[..key.credential_scope_digest.len().min(12)]
    );
    let sock_dir = ensure_agent_socket_dir(state_dir, &worker_id)
        .map_err(|err| McpError::PermissionDenied(err.to_string()))?;
    let workspace_canon = std::fs::canonicalize(workspace_path)
        .map_err(|err| McpError::PermissionDenied(format!("workspace_path invalid: {err}")))?;
    let canonical_exe = crate::containment::resolve_contained_executable(
        command,
        &workspace_canon,
        env.get("PATH").map(String::as_str),
    )
    .map_err(|err| McpError::PermissionDenied(err.to_string()))?;
    let state_dir_canon = std::fs::canonicalize(state_dir)
        .map_err(|err| McpError::PermissionDenied(format!("state_dir invalid: {err}")))?;
    if canonical_exe.starts_with(&state_dir_canon) || state_dir_canon.starts_with(&canonical_exe) {
        return Err(McpError::PermissionDenied(format!(
            "contained stdio MCP executable {} overlaps daemon state dir {}",
            canonical_exe.display(),
            state_dir_canon.display()
        )));
    }
    let mut spec = WorkerSandboxSpec::new(worker_id, workspace_path, sock_dir)
        .with_allow_uncontained_local_workers(policy.allow_uncontained_local_workers);
    if !crate::containment::is_os_ro_mounted(&canonical_exe)
        && !canonical_exe.starts_with(&workspace_canon)
    {
        spec = spec.with_allowed_ro_path(&canonical_exe);
    }
    for (k, v) in env {
        spec = spec.with_extra_env(k.clone(), v.clone());
    }
    Ok(ContainedStdioLaunch {
        spec,
        program: canonical_exe,
    })
}

fn spawn_stdio_child(
    key: &PoolKey,
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    workspace_path: Option<&Path>,
    config: &ExternalPoolConfig,
) -> Result<Child, McpError> {
    if let Some(policy) = &config.containment {
        let Some(workspace_path) = workspace_path else {
            tracing::error!(server_key = %key.server_key, workspace_scope = %key.workspace_scope, "contained stdio MCP worker refused: workspace path not resolvable from canonical state");
            return Err(McpError::Unsupported(
                "workspace path not resolvable from canonical state".into(),
            ));
        };
        if let Some(state_dir) = &config.state_dir {
            let launch = prepare_contained_stdio_launch(
                key,
                command,
                env,
                workspace_path,
                state_dir,
                policy,
            )?;
            let io = SpawnIo {
                stdin: Stdio::piped(),
                stdout: Stdio::piped(),
                stderr: Stdio::piped(),
            };
            let contained = launch_contained(policy, &launch.spec, &launch.program, args, io)
                .map_err(|err| McpError::PermissionDenied(err.to_string()))?;
            return Ok(contained.child);
        } else if !policy.allow_uncontained_local_workers {
            return Err(McpError::PermissionDenied(format!(
                "external stdio worker {:?} requires containment with a state directory",
                key.server_key
            )));
        }
    }

    let mut cmd = Command::new(command);
    cmd.env_clear();
    let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    cmd.env("PATH", path_env);
    cmd.envs(env);
    if let Some(workspace_path) = workspace_path {
        cmd.current_dir(workspace_path);
    }
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn().map_err(|err| {
        McpError::Internal(format!(
            "spawn stdio external MCP server {:?}: {}",
            key.server_key,
            err.kind()
        ))
    })
}

struct StreamableHttpWorker {
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    http_client: Arc<dyn ExternalHttpClient>,
    next_id: AtomicU64,
}

impl StreamableHttpWorker {
    async fn connect(
        url: &str,
        headers: &BTreeMap<String, String>,
        config: &ExternalPoolConfig,
    ) -> Result<Self, McpError> {
        let mut worker = Self {
            url: url.to_owned(),
            headers: headers.clone(),
            session_id: None,
            http_client: config.http_client.clone(),
            next_id: AtomicU64::new(1),
        };
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "akortd",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = worker
            .rpc("initialize", init_params, config.rpc_timeout)
            .await?;
        worker
            .notify("notifications/initialized", json!({}), config.rpc_timeout)
            .await?;
        Ok(worker)
    }

    fn build_headers(&self) -> BTreeMap<String, String> {
        let mut headers = self.headers.clone();
        if let Some(sid) = &self.session_id {
            headers.insert(MCP_SESSION_HEADER.to_owned(), sid.clone());
        }
        headers
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), McpError> {
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))?;
        let req = ExternalHttpRequest {
            method: Method::POST,
            url: self.url.clone(),
            headers: self.build_headers(),
            body: Some(Bytes::from(body)),
        };
        let resp = tokio::time::timeout(timeout, self.http_client.send(req))
            .await
            .map_err(|_| McpError::Internal(format!("remote MCP timed out on {method}")))??;
        if !resp.status.is_success() {
            return Err(McpError::Internal(format!(
                "remote MCP {method} returned HTTP {}",
                resp.status
            )));
        }
        Ok(())
    }

    async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let req = ExternalHttpRequest {
            method: Method::POST,
            url: self.url.clone(),
            headers: self.build_headers(),
            body: Some(Bytes::from(body)),
        };
        let resp = tokio::time::timeout(timeout, self.http_client.send(req))
            .await
            .map_err(|_| McpError::Internal(format!("remote MCP timed out on {method}")))??;
        if let Some(sid) = resp.headers.get(MCP_SESSION_HEADER)
            && !sid.is_empty()
        {
            self.session_id = Some(sid.clone());
        }
        if resp.status == http::StatusCode::UNAUTHORIZED {
            return Err(McpError::Unauthenticated(
                "remote MCP server rejected credentials".into(),
            ));
        }
        if resp.status == http::StatusCode::FORBIDDEN {
            return Err(McpError::PermissionDenied(
                "remote MCP server denied request".into(),
            ));
        }
        if !resp.status.is_success() {
            return Err(McpError::Internal(format!(
                "remote MCP {method} failed with HTTP {}",
                resp.status
            )));
        }
        let content_type = resp
            .headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("application/json");
        let parsed = if content_type
            .to_ascii_lowercase()
            .starts_with("text/event-stream")
        {
            parse_sse_jsonrpc_response(&resp.body, id)?
        } else {
            serde_json::from_slice::<Value>(&resp.body).map_err(|err| {
                McpError::Internal(format!("remote MCP returned invalid JSON: {err}"))
            })?
        };
        extract_jsonrpc_result(parsed)
    }

    async fn terminate(&mut self, timeout: Duration) {
        let Some(sid) = self.session_id.take() else {
            return;
        };
        let mut headers = self.headers.clone();
        headers.insert(MCP_SESSION_HEADER.to_owned(), sid);
        let req = ExternalHttpRequest {
            method: Method::DELETE,
            url: self.url.clone(),
            headers,
            body: None,
        };
        let _ = tokio::time::timeout(timeout, self.http_client.send(req)).await;
    }
}

fn parse_sse_jsonrpc_response(body: &[u8], expected_id: u64) -> Result<Value, McpError> {
    let text = std::str::from_utf8(body)
        .map_err(|err| McpError::Internal(format!("remote MCP SSE invalid UTF-8: {err}")))?;
    let mut data_lines: Vec<&str> = Vec::new();
    let mut fallback: Option<Value> = None;
    for line in text.lines().chain(std::iter::once("")) {
        let clean = line.strip_suffix('\r').unwrap_or(line);
        if clean.is_empty() {
            if !data_lines.is_empty() {
                let joined = data_lines.join("\n");
                data_lines.clear();
                if let Ok(parsed) = serde_json::from_str::<Value>(&joined) {
                    if parsed.get("id").and_then(Value::as_u64) == Some(expected_id) {
                        return Ok(parsed);
                    }
                    fallback = Some(parsed);
                }
            }
            continue;
        }
        if let Some(rest) = clean.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    fallback.ok_or_else(|| {
        McpError::Internal("remote MCP SSE stream contained no JSON-RPC response".into())
    })
}

fn extract_jsonrpc_result(msg: Value) -> Result<Value, McpError> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("external MCP server returned JSON-RPC error")
            .to_owned();
        return Err(match code {
            -32001 => McpError::Unauthenticated(message),
            -32003 => McpError::PermissionDenied(message),
            -32601 => McpError::NotFound(message),
            -32602 => McpError::InvalidArgument(message),
            _ => McpError::Internal(format!("external MCP error ({code}): {message}")),
        });
    }
    msg.get("result")
        .cloned()
        .ok_or_else(|| McpError::Internal("external MCP response missing result".into()))
}

enum LiveBackend {
    Stdio(Box<StdioWorker>),
    StreamableHttp(StreamableHttpWorker),
}

impl LiveBackend {
    async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        match self {
            Self::Stdio(worker) => worker.rpc(method, params, timeout).await,
            Self::StreamableHttp(worker) => worker.rpc(method, params, timeout).await,
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Self::Stdio(worker) => worker.pid,
            Self::StreamableHttp(_) => None,
        }
    }

    async fn terminate(&mut self, timeout: Duration) {
        match self {
            Self::Stdio(worker) => worker.terminate().await,
            Self::StreamableHttp(worker) => worker.terminate(timeout).await,
        }
    }

    async fn kill(&mut self, timeout: Duration) {
        match self {
            Self::Stdio(worker) => worker.kill().await,
            Self::StreamableHttp(worker) => worker.terminate(timeout).await,
        }
    }
}

fn shutting_down_error() -> McpError {
    McpError::GateBlocked("external MCP pool is shutting down".into())
}

async fn shutdown_signalled(shutdown: &tokio::sync::watch::Receiver<bool>) {
    let mut shutdown = shutdown.clone();
    if shutdown.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

struct PooledWorkerEntry {
    key: PoolKey,
    spec: ExternalMcpServerSpec,
    shutdown: tokio::sync::watch::Receiver<bool>,
    draining: AtomicBool,
    in_flight: AtomicUsize,
    drained_notify: Notify,
    backend: Mutex<Option<LiveBackend>>,
    cached_tools: RwLock<Option<Vec<ToolDefinition>>>,
}

impl PooledWorkerEntry {
    fn new(spec: ExternalMcpServerSpec, shutdown: tokio::sync::watch::Receiver<bool>) -> Arc<Self> {
        let key = spec.pool_key();
        Arc::new(Self {
            key,
            spec,
            shutdown,
            draining: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            drained_notify: Notify::new(),
            backend: Mutex::new(None),
            cached_tools: RwLock::new(None),
        })
    }

    async fn ensure_and_rpc(
        &self,
        config: &ExternalPoolConfig,
        bound_roots: &HashMap<String, PathBuf>,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        tokio::select! {
            biased;
            () = shutdown_signalled(&self.shutdown) => Err(shutting_down_error()),
            res = self.locked_rpc(config, bound_roots, method, params) => res,
        }
    }

    async fn locked_rpc(
        &self,
        config: &ExternalPoolConfig,
        bound_roots: &HashMap<String, PathBuf>,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        let mut guard = self.backend.lock().await;
        if self.draining.load(Ordering::Acquire) {
            return Err(McpError::GateBlocked(format!(
                "external MCP server {:?} is draining",
                self.key.server_key
            )));
        }
        if guard.is_none() {
            let live = match resolve_transport_secrets(&self.spec.transport)? {
                ResolvedTransport::Stdio { command, args, env } => LiveBackend::Stdio(Box::new(
                    StdioWorker::spawn(
                        &self.key,
                        &command,
                        &args,
                        &env,
                        self.spec.workspace_root_flag.as_deref(),
                        config,
                        bound_roots,
                    )
                    .await?,
                )),
                ResolvedTransport::StreamableHttp { url, headers } => LiveBackend::StreamableHttp(
                    StreamableHttpWorker::connect(&url, &headers, config).await?,
                ),
            };
            *guard = Some(live);
        }
        let backend = guard
            .as_mut()
            .ok_or_else(|| McpError::Internal("external worker backend missing".into()))?;
        let res = backend.rpc(method, params, config.rpc_timeout).await;
        if let Err(McpError::Internal(_)) = &res {
            if let Some(mut dead) = guard.take() {
                dead.terminate(Duration::from_millis(500)).await;
            }
            *self.cached_tools.write() = None;
        }
        res
    }

    async fn drain_and_stop(&self, timeout: Duration) {
        self.draining.store(true, Ordering::Release);
        self.wait_drained(tokio::time::Instant::now() + timeout)
            .await;
        let mut guard = self.backend.lock().await;
        if let Some(mut backend) = guard.take() {
            backend.terminate(Duration::from_secs(1)).await;
        }
        *self.cached_tools.write() = None;
    }

    async fn wait_drained(&self, deadline: tokio::time::Instant) {
        loop {
            let notified = self.drained_notify.notified();
            if self.in_flight.load(Ordering::Acquire) == 0 {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    async fn kill_backend(&self, deadline: tokio::time::Instant) -> bool {
        let Ok(mut guard) = tokio::time::timeout_at(deadline, self.backend.lock()).await else {
            return false;
        };
        *self.cached_tools.write() = None;
        let Some(mut backend) = guard.take() else {
            return false;
        };
        backend
            .kill(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await;
        true
    }
}

struct InFlightGuard {
    entry: Arc<PooledWorkerEntry>,
}

impl InFlightGuard {
    fn acquire(entry: Arc<PooledWorkerEntry>) -> Result<Self, McpError> {
        entry.in_flight.fetch_add(1, Ordering::AcqRel);
        let guard = Self { entry };
        if guard.entry.draining.load(Ordering::Acquire) {
            return Err(McpError::GateBlocked(format!(
                "external MCP server {:?} is draining",
                guard.entry.key.server_key
            )));
        }
        Ok(guard)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.entry.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.entry.drained_notify.notify_waiters();
        }
    }
}

pub struct ExternalMcpPool {
    config: ExternalPoolConfig,
    specs: RwLock<HashMap<PoolKey, ExternalMcpServerSpec>>,
    workers: RwLock<HashMap<PoolKey, Arc<PooledWorkerEntry>>>,
    agent_scopes: RwLock<HashMap<String, AgentExternalScope>>,
    bound_workspace_roots: RwLock<HashMap<String, PathBuf>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    live_entries: RwLock<Vec<std::sync::Weak<PooledWorkerEntry>>>,
    reconciled: tokio::sync::watch::Sender<u64>,
    drained_generations: RwLock<HashMap<String, u64>>,
    claim_settlers: Arc<ClaimSettlers>,
}

impl Default for ExternalMcpPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalMcpPool {
    pub fn new() -> Self {
        Self::with_config(ExternalPoolConfig::new())
    }

    pub fn with_config(config: ExternalPoolConfig) -> Self {
        Self {
            config,
            specs: RwLock::new(HashMap::new()),
            workers: RwLock::new(HashMap::new()),
            agent_scopes: RwLock::new(HashMap::new()),
            bound_workspace_roots: RwLock::new(HashMap::new()),
            shutdown_tx: tokio::sync::watch::Sender::new(false),
            live_entries: RwLock::new(Vec::new()),
            reconciled: tokio::sync::watch::Sender::new(0),
            drained_generations: RwLock::new(HashMap::new()),
            claim_settlers: Arc::default(),
        }
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// Makes registered specs and store-derived agent scopes match committed state; returns registered server count.
    pub async fn reconcile_from_store(&self, daemon: &AkortDaemon) -> Result<usize, McpError> {
        if self.is_shutting_down() {
            return Err(shutting_down_error());
        }
        let resolver = self.config.workspaces.clone();
        let state_dir = daemon.state_dir().to_path_buf();
        // A read-only writer tx pairs each committed revision with the config row of the same commit.
        let (servers, agents, bound_roots, grants) = daemon
            .host(move |tx| {
                let grants = committed_role_grants(tx.sql)
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                let state = tx.state();
                let servers = state
                    .rows::<v1::McpServer>()
                    .values()
                    .filter(|server| server.state == Some(v1::McpServerState::Enabled as i32))
                    .map(|server| {
                        let generation = server.r#ref.as_ref().map_or(0, |r| r.revision);
                        let meta_key =
                            format!("{MCP_SERVER_CONFIG_META_PREFIX}{}", server.server_key);
                        let row = crate::storage::read_meta(tx.sql, &meta_key)
                            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                        Ok((server.server_key.clone(), generation, row))
                    })
                    .collect::<Result<Vec<_>, crate::error::Rejection>>()?;
                let mut agents = HashMap::new();
                let mut bound_roots = HashMap::new();
                for agent_id in state.rows::<v1::Agent>().keys() {
                    if let Some((scope, resolved_bound)) = resolve_agent_store_workspace(
                        tx.sql, state, agent_id, &resolver, &state_dir,
                    )? {
                        if let Some(path) = resolved_bound {
                            bound_roots.insert(scope.clone(), path);
                        }
                        agents.insert(agent_id.clone(), scope);
                    }
                }
                Ok((servers, agents, bound_roots, grants))
            })
            .await
            .map_err(McpError::from)?
            .map_err(|rej| McpError::from_issue(rej.issue()))?;

        *self.bound_workspace_roots.write() = bound_roots;

        let workspaces: BTreeSet<&String> = agents.values().collect();
        let mut desired: HashMap<PoolKey, ExternalMcpServerSpec> = HashMap::new();
        let mut registered_servers = BTreeSet::new();
        for (server_key, generation, row) in &servers {
            let parsed = row
                .as_ref()
                .map(|raw| ExternalMcpServerConfig::parse(server_key, raw.as_bytes()));
            let config = match parsed {
                Some(Ok(config)) => config,
                Some(Err(err)) => {
                    tracing::error!(server_key = %server_key, %err, "committed external MCP config is invalid; server left unregistered");
                    continue;
                }
                None => {
                    tracing::error!(server_key = %server_key, "enabled external MCP server has no committed config; server left unregistered");
                    continue;
                }
            };
            if let Err(err) = resolve_transport_secrets(&config.transport) {
                tracing::error!(server_key = %server_key, %err, "external MCP server needs unresolvable secrets; server left unregistered");
                continue;
            }
            let allowed_roles = granted_roles(config.allowed_roles.as_ref(), server_key, &grants);
            for workspace in &workspaces {
                let mut spec = config
                    .to_spec(server_key, workspace)
                    .with_generation(*generation);
                spec.allowed_roles = Some(allowed_roles.clone());
                desired.insert(spec.pool_key(), spec);
                registered_servers.insert(server_key.clone());
            }
        }

        let mut retired = Vec::new();
        {
            let mut specs = self.specs.write();
            let mut workers = self.workers.write();
            specs.retain(|key, _| desired.contains_key(key));
            let stale: Vec<PoolKey> = workers
                .keys()
                .filter(|key| !desired.contains_key(*key))
                .cloned()
                .collect();
            retired.extend(stale.iter().filter_map(|key| workers.remove(key)));
        }
        for spec in desired.into_values() {
            retired.extend(self.install_spec(spec)?);
        }
        {
            let mut scopes = self.agent_scopes.write();
            scopes.retain(|agent_id, scope| {
                scope.credential_scope_digest.is_some() || agents.contains_key(agent_id)
            });
            for (agent_id, workspace_scope) in agents {
                scopes.insert(
                    agent_id,
                    AgentExternalScope {
                        credential_scope_digest: None,
                        workspace_scope,
                    },
                );
            }
        }
        for entry in retired {
            entry.drain_and_stop(self.config.drain_timeout).await;
        }
        self.reconciled.send_modify(|count| *count += 1);
        Ok(registered_servers.len())
    }

    /// Counts completed reconciles, so callers can await one triggered by a commit.
    pub fn reconciled(&self) -> tokio::sync::watch::Receiver<u64> {
        self.reconciled.subscribe()
    }

    /// Whether a committed change can alter registered specs or agent scopes; existing agents keep their workspace.
    pub(crate) fn change_affects_external_scopes(
        &self,
        change: &akort_proto::v1::event::Change,
    ) -> bool {
        use crate::state::Entity;
        use akort_proto::v1::event::Change;
        if let Change::Agent(agent) = change {
            return self
                .agent_scope(&crate::state::ref_id(&agent.r#ref))
                .is_none();
        }
        let (kind, id) = crate::storage::change_identity(change);
        match kind.as_str() {
            k if k == v1::Agent::KIND => self.agent_scope(&id).is_some(),
            k => [
                v1::McpServer::KIND,
                v1::Role::KIND,
                v1::Pin::KIND,
                v1::Project::KIND,
            ]
            .contains(&k),
        }
    }

    /// Rejects admissions, cancels in-flight RPCs, drains, then kills and reaps every live worker.
    pub async fn shutdown(&self, deadline: tokio::time::Instant) -> usize {
        self.shutdown_tx.send_replace(true);
        let entries: Vec<Arc<PooledWorkerEntry>> = self
            .live_entries
            .read()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        self.workers.write().clear();
        for entry in &entries {
            entry.draining.store(true, Ordering::Release);
        }
        let drain_deadline = deadline
            .checked_sub(SHUTDOWN_KILL_GRACE)
            .unwrap_or(deadline)
            .max(tokio::time::Instant::now());
        for entry in &entries {
            entry.wait_drained(drain_deadline).await;
        }
        if !self.claim_settlers_idle(drain_deadline).await {
            tracing::warn!("external MCP claim settlers still running at shutdown deadline");
        }
        let mut kills = tokio::task::JoinSet::new();
        for entry in entries {
            kills.spawn(async move { entry.kill_backend(deadline).await });
        }
        let mut terminated = 0;
        let _ = tokio::time::timeout_at(deadline, async {
            while let Some(killed) = kills.join_next().await {
                if matches!(killed, Ok(true)) {
                    terminated += 1;
                }
            }
        })
        .await;
        terminated
    }

    fn new_entry(&self, spec: ExternalMcpServerSpec) -> Arc<PooledWorkerEntry> {
        let entry = PooledWorkerEntry::new(spec, self.shutdown_tx.subscribe());
        let mut live = self.live_entries.write();
        live.retain(|weak| weak.strong_count() > 0);
        live.push(Arc::downgrade(&entry));
        entry
    }

    pub fn bind_agent_scope(
        &self,
        agent_id: impl Into<String>,
        credential_scope_digest: impl Into<String>,
        workspace_scope: impl Into<String>,
    ) -> Result<(), McpError> {
        let agent_id = agent_id.into();
        let credential_scope_digest = credential_scope_digest.into();
        let workspace_scope = workspace_scope.into();
        if agent_id.trim().is_empty()
            || credential_scope_digest.trim().is_empty()
            || workspace_scope.trim().is_empty()
        {
            return Err(McpError::InvalidArgument(
                "agent_id, credential_scope_digest, and workspace_scope must be non-empty".into(),
            ));
        }
        self.agent_scopes.write().insert(
            agent_id,
            AgentExternalScope {
                credential_scope_digest: Some(credential_scope_digest),
                workspace_scope,
            },
        );
        Ok(())
    }

    pub fn unbind_agent_scope(&self, agent_id: &str) -> bool {
        self.agent_scopes.write().remove(agent_id).is_some()
    }

    pub fn agent_scope(&self, agent_id: &str) -> Option<AgentExternalScope> {
        self.agent_scopes.read().get(agent_id).cloned()
    }

    pub fn register_server(&self, spec: ExternalMcpServerSpec) -> Result<PoolKey, McpError> {
        let key = spec.pool_key();
        self.install_spec(spec)?;
        Ok(key)
    }

    fn install_spec(
        &self,
        spec: ExternalMcpServerSpec,
    ) -> Result<Option<Arc<PooledWorkerEntry>>, McpError> {
        spec.validate()?;
        resolve_transport_secrets(&spec.transport)?;
        let key = spec.pool_key();
        let mut specs = self.specs.write();
        let mut workers = self.workers.write();
        let replaced = match workers.get(&key) {
            Some(existing) if existing.spec != spec => workers.remove(&key),
            _ => None,
        };
        specs.insert(key, spec);
        if let Some(old_entry) = &replaced {
            old_entry.draining.store(true, Ordering::Release);
        }
        Ok(replaced)
    }

    pub fn registered_spec(&self, key: &PoolKey) -> Option<ExternalMcpServerSpec> {
        self.specs.read().get(key).cloned()
    }

    pub fn registered_pool_keys(&self) -> Vec<PoolKey> {
        let mut keys: Vec<PoolKey> = self.specs.read().keys().cloned().collect();
        keys.sort();
        keys
    }

    pub fn active_pool_keys(&self) -> Vec<PoolKey> {
        let mut keys: Vec<PoolKey> = self.workers.read().keys().cloned().collect();
        keys.sort();
        keys
    }

    pub async fn worker_pid(&self, key: &PoolKey) -> Option<u32> {
        let entry = self.workers.read().get(key).cloned()?;
        let guard = entry.backend.lock().await;
        guard.as_ref().and_then(LiveBackend::pid)
    }

    fn resolve_actor_scope(&self, actor: &Actor) -> Option<AgentExternalScope> {
        let key = match &actor.kind {
            ActorKind::Agent { agent_id, .. } => agent_id.as_str(),
            ActorKind::Owner | ActorKind::Device => actor.principal.as_str(),
            ActorKind::Bridge { .. } => return None,
        };
        self.agent_scopes.read().get(key).cloned()
    }

    /// Admits under the workers lock, which a drain holds exclusively while fencing, so a stale spec cannot reinsert.
    fn get_or_create_entry(
        &self,
        spec: &ExternalMcpServerSpec,
    ) -> Result<Arc<PooledWorkerEntry>, McpError> {
        self.admit_with(spec, |entry| Ok(entry.clone()))
    }

    /// Admits a call and registers it in flight under the workers lock, so a drain either waits for it or refuses it.
    fn admit_call(
        &self,
        spec: &ExternalMcpServerSpec,
    ) -> Result<(Arc<PooledWorkerEntry>, InFlightGuard), McpError> {
        self.admit_with(spec, |entry| {
            Ok((entry.clone(), InFlightGuard::acquire(entry.clone())?))
        })
    }

    fn admit_with<R>(
        &self,
        spec: &ExternalMcpServerSpec,
        admitted: impl Fn(&Arc<PooledWorkerEntry>) -> Result<R, McpError>,
    ) -> Result<R, McpError> {
        let key = spec.pool_key();
        let specs = self.specs.read();
        {
            let workers = self.workers.read();
            self.admit_generation(&specs, spec)?;
            if let Some(existing) = workers.get(&key)
                && existing.spec == *spec
                && !existing.draining.load(Ordering::Acquire)
            {
                return admitted(existing);
            }
        }
        let mut workers = self.workers.write();
        self.admit_generation(&specs, spec)?;
        if let Some(existing) = workers.get(&key)
            && existing.spec == *spec
            && !existing.draining.load(Ordering::Acquire)
        {
            return admitted(existing);
        }
        let entry = self.new_entry(spec.clone());
        if let Some(replaced) = workers.insert(key, entry.clone()) {
            replaced.draining.store(true, Ordering::Release);
        }
        admitted(&entry)
    }

    fn admit_generation(
        &self,
        specs: &HashMap<PoolKey, ExternalMcpServerSpec>,
        spec: &ExternalMcpServerSpec,
    ) -> Result<(), McpError> {
        if self.is_shutting_down() {
            return Err(shutting_down_error());
        }
        if let Some(&drained) = self.drained_generations.read().get(&spec.server_key)
            && spec.generation <= drained
        {
            return Err(McpError::GateBlocked(format!(
                "external MCP server {:?} generation {} was drained (through {drained})",
                spec.server_key, spec.generation
            )));
        }
        if let Some(committed) = specs.get(&spec.pool_key())
            && committed.generation > spec.generation
        {
            return Err(McpError::Rejected {
                code: v1::IssueCode::RevisionConflict,
                message: format!(
                    "external MCP server {:?} generation {} is older than committed {}",
                    spec.server_key, spec.generation, committed.generation
                ),
            });
        }
        Ok(())
    }

    async fn list_entry_tools(
        &self,
        entry: &Arc<PooledWorkerEntry>,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        if let Some(cached) = entry.cached_tools.read().clone() {
            return Ok(cached);
        }
        let _guard = InFlightGuard::acquire(entry.clone())?;
        let bound_roots = self.bound_workspace_roots.read().clone();
        let result = entry
            .ensure_and_rpc(&self.config, &bound_roots, "tools/list", json!({}))
            .await?;
        let raw_tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                McpError::Internal("external MCP tools/list response missing tools array".into())
            })?;

        let mut raw_defs = Vec::with_capacity(raw_tools.len());
        let mut defs = Vec::with_capacity(raw_tools.len());
        let mut seen = BTreeSet::new();
        for item in raw_tools {
            let obj = item.as_object().ok_or_else(|| {
                McpError::Internal("external MCP tool definition must be an object".into())
            })?;
            let raw_name = obj.get("name").and_then(Value::as_str).ok_or_else(|| {
                McpError::Internal("external MCP tool definition missing name".into())
            })?;
            if let Some(allowed) = &entry.spec.allowed_tools
                && !allowed.contains(raw_name)
            {
                continue;
            }
            let namespaced = format_external_tool_name(&entry.spec.server_key, raw_name)?;
            if !seen.insert(namespaced.clone()) {
                return Err(McpError::InvalidArgument(format!(
                    "external server {:?} advertised duplicate tool {raw_name:?}",
                    entry.spec.server_key
                )));
            }
            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let input_schema = obj
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object" }));
            raw_defs.push(ToolDefinition {
                name: raw_name.to_owned(),
                description: description.clone(),
                input_schema: input_schema.clone(),
            });
            defs.push(ToolDefinition {
                name: namespaced,
                description,
                input_schema,
            });
        }
        raw_defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs.sort_by(|a, b| a.name.cmp(&b.name));

        if let Some(cap) = entry.spec.max_tools
            && defs.len() > cap
        {
            return Err(McpError::InvalidArgument(format!(
                "external server {:?} exposes {} tools, exceeding cap {cap}",
                entry.spec.server_key,
                defs.len()
            )));
        }
        if let Some(raw_budget) = entry.spec.raw_tool_budget_tokens {
            let raw_tokens = estimate_schema_tokens(&raw_defs);
            if raw_tokens > raw_budget {
                return Err(McpError::InvalidArgument(format!(
                    "external server {:?} raw schema ({raw_tokens} tokens) exceeds raw budget {raw_budget}",
                    entry.spec.server_key
                )));
            }
        }
        let tokens = estimate_schema_tokens(&defs);
        if tokens > entry.spec.tool_budget_tokens || tokens > MAX_EXTERNAL_SCHEMA_TOKENS {
            return Err(McpError::InvalidArgument(format!(
                "external server {:?} schema ({tokens} tokens) exceeds budget {}",
                entry.spec.server_key, entry.spec.tool_budget_tokens
            )));
        }
        *entry.cached_tools.write() = Some(defs.clone());
        Ok(defs)
    }

    /// Healthy servers' tools only; a failing or fenced server is skipped and logged.
    pub async fn list_tools_for_actor(
        &self,
        daemon: &AkortDaemon,
        actor: &Actor,
    ) -> Vec<ToolDefinition> {
        let Some(scope) = self.resolve_actor_scope(actor) else {
            return Vec::new();
        };
        self.collect_tools_in_scope(Some(daemon), actor, &scope)
            .await
            .tools
    }

    pub async fn list_tools_for_scope(
        &self,
        actor: &Actor,
        credential_scope_digest: &str,
        workspace_scope: &str,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        let scope = AgentExternalScope {
            credential_scope_digest: Some(credential_scope_digest.to_owned()),
            workspace_scope: workspace_scope.to_owned(),
        };
        Ok(self.collect_tools_in_scope(None, actor, &scope).await.tools)
    }

    /// `Ok(None)` when no server of that key is visible to the actor; `Err` is that server's own listing failure.
    pub async fn list_tools_for_server(
        &self,
        daemon: &AkortDaemon,
        actor: &Actor,
        server_key: &str,
    ) -> Result<Option<Vec<ToolDefinition>>, McpError> {
        let Some(scope) = self.resolve_actor_scope(actor) else {
            return Ok(None);
        };
        let class = actor_class(Some(daemon), actor).await;
        let spec = self
            .specs
            .read()
            .values()
            .find(|spec| {
                spec.server_key == server_key
                    && scope.admits(spec)
                    && spec.allows_actor(actor, class)
            })
            .cloned();
        let Some(spec) = spec else {
            return Ok(None);
        };
        self.list_fenced(Some(daemon), actor, &spec).await.map(Some)
    }

    /// Fences the server right before it may initialize and again before its schema is returned.
    async fn list_fenced(
        &self,
        daemon: Option<&AkortDaemon>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
    ) -> Result<Vec<ToolDefinition>, McpError> {
        discovery_fence(daemon, actor, spec).await?;
        let entry = self.get_or_create_entry(spec)?;
        let tools = self.list_entry_tools(&entry).await?;
        discovery_fence(daemon, actor, spec).await?;
        Ok(tools)
    }

    /// Like `list_tools_for_scope`, but also reports each server that was skipped and why.
    pub async fn list_tools_for_scope_reporting(
        &self,
        actor: &Actor,
        credential_scope_digest: &str,
        workspace_scope: &str,
    ) -> ScopedToolListing {
        let scope = AgentExternalScope {
            credential_scope_digest: Some(credential_scope_digest.to_owned()),
            workspace_scope: workspace_scope.to_owned(),
        };
        self.collect_tools_in_scope(None, actor, &scope).await
    }

    /// One failing or fenced server is skipped and logged; it never hides the other servers' tools.
    async fn collect_tools_in_scope(
        &self,
        daemon: Option<&AkortDaemon>,
        actor: &Actor,
        scope: &AgentExternalScope,
    ) -> ScopedToolListing {
        let class = actor_class(daemon, actor).await;
        let mut matching: Vec<ExternalMcpServerSpec> = self
            .specs
            .read()
            .values()
            .filter(|spec| scope.admits(spec) && spec.allows_actor(actor, class))
            .cloned()
            .collect();
        matching.sort_by(|a, b| a.server_key.cmp(&b.server_key));

        let mut tools = Vec::new();
        let mut skipped = Vec::new();
        for spec in matching {
            match self.list_fenced(daemon, actor, &spec).await {
                Ok(listed) => tools.extend(listed),
                Err(err) => {
                    tracing::warn!(server_key = %spec.server_key, %err, "external MCP tool listing failed; server skipped");
                    skipped.push((spec.server_key, err));
                }
            }
        }
        apply_tool_budget(&mut tools, role_tool_budget(daemon, actor).await);
        ScopedToolListing { tools, skipped }
    }

    pub async fn call_tool(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        full_tool_name: &str,
        args: Value,
    ) -> Result<ToolCallResult, McpError> {
        self.call_tool_in_session(daemon, actor, full_tool_name, args, None, None)
            .await
    }

    /// `call_tool` for a call made inside an MCP session; the session id is recorded on the `tool_results` row.
    pub async fn call_tool_in_session(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        full_tool_name: &str,
        args: Value,
        mcp_session_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<ToolCallResult, McpError> {
        let scope = self.resolve_actor_scope(actor).ok_or_else(|| {
            McpError::PermissionDenied(
                "actor has no bound external MCP credential/workspace scope".into(),
            )
        })?;
        let spec = self.spec_in_scope(&scope, full_tool_name)?;
        self.call_tool_with_spec_in_session(
            daemon,
            actor,
            &spec,
            full_tool_name,
            args,
            mcp_session_id,
            request_id,
        )
        .await
    }

    pub async fn call_tool_for_scope(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        credential_scope_digest: &str,
        workspace_scope: &str,
        full_tool_name: &str,
        args: Value,
    ) -> Result<ToolCallResult, McpError> {
        let scope = AgentExternalScope {
            credential_scope_digest: Some(credential_scope_digest.to_owned()),
            workspace_scope: workspace_scope.to_owned(),
        };
        let spec = self.spec_in_scope(&scope, full_tool_name)?;
        self.call_tool_with_spec(daemon, actor, &spec, full_tool_name, args)
            .await
    }

    fn spec_in_scope(
        &self,
        scope: &AgentExternalScope,
        full_tool_name: &str,
    ) -> Result<ExternalMcpServerSpec, McpError> {
        let (server_key, _raw_tool) = parse_external_tool_name(full_tool_name)?;
        let specs = self.specs.read();
        let mut matching = specs
            .values()
            .filter(|spec| spec.server_key == server_key && scope.admits(spec));
        let spec = matching.next().cloned().ok_or_else(|| {
            McpError::NotFound(format!(
                "no external MCP server {server_key:?} registered for caller's credential/workspace scope"
            ))
        })?;
        if matching.next().is_some() {
            return Err(McpError::InvalidArgument(format!(
                "external MCP server {server_key:?} is ambiguous across credential scopes"
            )));
        }
        Ok(spec)
    }

    pub async fn call_tool_with_spec(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
        full_tool_name: &str,
        args: Value,
    ) -> Result<ToolCallResult, McpError> {
        self.call_tool_with_spec_in_session(daemon, actor, spec, full_tool_name, args, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn call_tool_with_spec_in_session(
        &self,
        daemon: &Arc<AkortDaemon>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
        full_tool_name: &str,
        args: Value,
        mcp_session_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<ToolCallResult, McpError> {
        spec.validate()?;
        let (server_key, raw_tool_name) = parse_external_tool_name(full_tool_name)?;
        if server_key != spec.server_key {
            return Err(McpError::InvalidArgument(format!(
                "tool {full_tool_name:?} does not belong to server {:?}",
                spec.server_key
            )));
        }
        if !spec.allows_actor(actor, actor_class(Some(daemon), actor).await) {
            return Err(McpError::PermissionDenied(format!(
                "actor is not permitted to invoke external server {:?}",
                spec.server_key
            )));
        }
        if let Some(allowed) = &spec.allowed_tools
            && !allowed.contains(raw_tool_name)
        {
            return Err(McpError::PermissionDenied(format!(
                "external tool {full_tool_name:?} is not in server {:?} allowlist",
                spec.server_key
            )));
        }
        if let ActorKind::Agent { agent_id, .. } = &actor.kind
            && daemon.read(|state| tool_approval_required(state, agent_id, spec))
        {
            return Err(McpError::GateBlocked(format!(
                "APPROVAL_KIND_TOOL required before invoking {full_tool_name}"
            )));
        }
        let args_map = match args {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => {
                return Err(McpError::InvalidArgument(
                    "external tool arguments must be a JSON object".into(),
                ));
            }
        };
        discovery_fence(Some(daemon), actor, spec).await?;
        let request_id = request_id.map_or_else(akort_proto::new_request_id, str::to_owned);
        let (entry, _in_flight) = self.admit_call(spec)?;

        // Enforce external server tool schema cap before dispatching any call.
        let advertised = self.list_entry_tools(&entry).await?;
        if !advertised.iter().any(|t| t.name == full_tool_name) {
            return Err(McpError::NotFound(format!(
                "external tool {full_tool_name:?} not advertised by {:?}",
                spec.server_key
            )));
        }

        let lease = ClaimLease::claim(
            daemon,
            &self.claim_settlers,
            actor,
            spec,
            full_tool_name,
            &request_id,
            mcp_session_id,
        )
        .await?;
        let bound_roots = self.bound_workspace_roots.read().clone();
        let rpc_res = entry
            .ensure_and_rpc(
                &self.config,
                &bound_roots,
                "tools/call",
                json!({
                    "name": raw_tool_name,
                    "arguments": Value::Object(args_map),
                }),
            )
            .await;

        let raw_result = match rpc_res {
            Ok(result) => result,
            Err(err) => {
                if let Some(lease) = lease {
                    let _ = lease
                        .settle(ClaimOutcome::Failed(format!("err:{}", err.code())))
                        .await;
                }
                return Err(err);
            }
        };

        let is_error = raw_result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prepared = PreparedSpill::prepare(actor, raw_result);
        let (payload, artifact_ref) =
            settle_call_outcome(daemon, lease, is_error, prepared).await?;

        Ok(ToolCallResult {
            tool_name: full_tool_name.to_owned(),
            client_request_id: request_id,
            is_error,
            spilled: artifact_ref.is_some(),
            artifact_ref,
            payload,
        })
    }

    /// Fences `server_key` through `generation`, then drains and stops only workers of that generation or older.
    pub async fn drain_and_terminate(&self, server_key: &str, generation: u64) -> usize {
        let removed_entries: Vec<Arc<PooledWorkerEntry>> = {
            let mut specs = self.specs.write();
            let mut workers = self.workers.write();
            let mut drained = self.drained_generations.write();
            let fence = drained.entry(server_key.to_owned()).or_insert(generation);
            *fence = (*fence).max(generation);
            specs.retain(|key, spec| key.server_key != server_key || spec.generation > generation);
            let keys: Vec<PoolKey> = workers
                .iter()
                .filter(|(key, entry)| {
                    key.server_key == server_key && entry.spec.generation <= generation
                })
                .map(|(key, _)| key.clone())
                .collect();
            let removed: Vec<_> = keys
                .into_iter()
                .filter_map(|key| workers.remove(&key))
                .collect();
            mark_draining(&removed);
            removed
        };
        self.stop_drained(removed_entries).await
    }

    pub async fn drain_all(&self) -> usize {
        let removed_entries: Vec<Arc<PooledWorkerEntry>> = {
            let mut specs = self.specs.write();
            let mut workers = self.workers.write();
            let mut drained = self.drained_generations.write();
            let pooled = specs
                .values()
                .chain(workers.values().map(|entry| &entry.spec))
                .map(|spec| (spec.server_key.clone(), spec.generation));
            for (server_key, generation) in pooled {
                let fence = drained.entry(server_key).or_insert(generation);
                *fence = (*fence).max(generation);
            }
            specs.clear();
            let removed: Vec<_> = workers.drain().map(|(_, entry)| entry).collect();
            mark_draining(&removed);
            removed
        };
        self.stop_drained(removed_entries).await
    }

    async fn stop_drained(&self, entries: Vec<Arc<PooledWorkerEntry>>) -> usize {
        let count = entries.len();
        for entry in entries {
            entry.drain_and_stop(self.config.drain_timeout).await;
        }
        count
    }

    /// The newest generation of `server_key` the pool still holds as a spec or a worker.
    pub(crate) fn pooled_generation(&self, server_key: &str) -> Option<u64> {
        let specs = self.specs.read();
        let workers = self.workers.read();
        specs
            .values()
            .chain(workers.values().map(|entry| &entry.spec))
            .filter(|spec| spec.server_key == server_key)
            .map(|spec| spec.generation)
            .max()
    }

    /// Waits until every spawned claim settler finished; false if `deadline` passed first.
    pub(crate) async fn claim_settlers_idle(&self, deadline: tokio::time::Instant) -> bool {
        self.claim_settlers.idle(deadline).await
    }
}

/// Callers hold the workers lock, so no admission can slip between removal and the draining mark.
fn mark_draining(entries: &[Arc<PooledWorkerEntry>]) {
    for entry in entries {
        entry.draining.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct ClaimSettlers {
    outstanding: AtomicUsize,
    idle_notify: Notify,
}

struct SettlerSlot(Arc<ClaimSettlers>);

impl Drop for SettlerSlot {
    fn drop(&mut self) {
        if self.0.outstanding.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle_notify.notify_waiters();
        }
    }
}

impl ClaimSettlers {
    /// Runs claim/settle work on the runtime so a dropped caller cannot cancel it midway.
    fn spawn<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<T>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        self.outstanding.fetch_add(1, Ordering::AcqRel);
        let slot = SettlerSlot(self.clone());
        Some(runtime.spawn(async move {
            let _slot = slot;
            work.await
        }))
    }

    async fn idle(&self, deadline: tokio::time::Instant) -> bool {
        loop {
            let notified = self.idle_notify.notified();
            if self.outstanding.load(Ordering::Acquire) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.outstanding.load(Ordering::Acquire) == 0;
            }
        }
    }
}

type CallPayload = (Value, Option<crate::mcp::tools::JsonRef>);

#[derive(Debug, PartialEq)]
enum SettleVerdict {
    Written(Option<CallPayload>),
    Released,
    Refused(v1::IssueCode),
    AlreadySettled,
}

enum ClaimOutcome {
    Completed {
        is_error: bool,
        spill: PreparedSpill,
    },
    Failed(String),
    Release(&'static str),
}

/// An admitted external-tool claim: settles at most once and releases itself if dropped unsettled.
struct ClaimLease {
    daemon: Arc<AkortDaemon>,
    settlers: Arc<ClaimSettlers>,
    actor: Actor,
    tool_key: String,
    claim: Option<ExternalEffectClaim>,
}

impl ClaimLease {
    async fn claim(
        daemon: &Arc<AkortDaemon>,
        settlers: &Arc<ClaimSettlers>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
        tool_key: &str,
        call_id: &str,
        mcp_session_id: Option<&str>,
    ) -> Result<Option<Self>, McpError> {
        if !matches!(actor.kind, ActorKind::Agent { .. }) {
            return Ok(None);
        }
        let (lease_tx, lease_rx) = tokio::sync::oneshot::channel();
        let (daemon, task_settlers) = (daemon.clone(), settlers.clone());
        let (actor, tool_key, call_id) = (actor.clone(), tool_key.to_owned(), call_id.to_owned());
        let spec = spec.clone();
        let mcp_session_id = mcp_session_id.map(str::to_owned);
        settlers
            .spawn(async move {
                let leased =
                    claim_external_tool_effect(&daemon, &actor, &spec, &call_id, mcp_session_id)
                        .await
                        .map(|claim| Self {
                            daemon,
                            settlers: task_settlers,
                            actor,
                            tool_key,
                            claim: Some(claim),
                        });
                // An unsent lease (caller gone) drops here, which releases its claim.
                let _ = lease_tx.send(leased);
            })
            .ok_or_else(|| McpError::Internal("no runtime to supervise the tool claim".into()))?;
        lease_rx
            .await
            .map_err(|_| McpError::Internal("tool claim task ended without a result".into()))?
            .map(Some)
    }

    async fn settle(mut self, outcome: ClaimOutcome) -> Result<Option<CallPayload>, McpError> {
        let settler = self
            .dispatch(outcome)
            .ok_or_else(|| McpError::Internal("no runtime to settle the tool claim".into()))?;
        let verdict = settler
            .await
            .map_err(|err| McpError::Internal(format!("tool claim settler failed: {err}")))??;
        match verdict {
            SettleVerdict::Refused(code) => Err(McpError::from_issue_code(
                code,
                "external tool result discarded at settle",
            )),
            SettleVerdict::Written(payload) => Ok(payload),
            SettleVerdict::Released | SettleVerdict::AlreadySettled => Ok(None),
        }
    }

    fn dispatch(
        &mut self,
        outcome: ClaimOutcome,
    ) -> Option<tokio::task::JoinHandle<Result<SettleVerdict, McpError>>> {
        let claim = self.claim.take()?;
        let daemon = self.daemon.clone();
        let actor = self.actor.clone();
        let tool_key = self.tool_key.clone();
        self.settlers.spawn(async move {
            let fallback = claim.clone();
            let settled = settle_external_tool_effect(
                &daemon,
                actor.clone(),
                claim,
                tool_key.clone(),
                outcome,
            )
            .await;
            if let Err(err) = &settled {
                // The settle tx rolled back (spill included); record the failure so the claim is not stranded.
                let failed = ClaimOutcome::Failed(format!("err:settle_failed:{}", err.code()));
                let _ =
                    settle_external_tool_effect(&daemon, actor, fallback, tool_key, failed).await;
            }
            settled
        })
    }
}

impl Drop for ClaimLease {
    fn drop(&mut self) {
        if self.claim.is_some() && self.dispatch(ClaimOutcome::Release("cancelled")).is_none() {
            tracing::warn!("external tool claim dropped outside a runtime; it stays claimed");
        }
    }
}

/// Settles a completed RPC; with a claim, the spill commits in the fenced settle tx, and a spill failure settles it failed.
async fn settle_call_outcome(
    daemon: &AkortDaemon,
    lease: Option<ClaimLease>,
    is_error: bool,
    prepared: Result<PreparedSpill, McpError>,
) -> Result<CallPayload, McpError> {
    let spill = match prepared {
        Ok(spill) => spill,
        Err(err) => {
            if let Some(lease) = lease {
                let failed = format!("err:spill_failed:{}", err.code());
                let _ = lease.settle(ClaimOutcome::Failed(failed)).await;
            }
            return Err(err);
        }
    };
    match (lease, spill) {
        (Some(lease), spill) => lease
            .settle(ClaimOutcome::Completed { is_error, spill })
            .await?
            .ok_or_else(|| McpError::Internal("external tool claim was already settled".into())),
        (None, PreparedSpill::Inline(payload)) => Ok((payload, None)),
        (None, spill) => daemon
            .host(move |tx| Ok(spill.commit(tx)))
            .await
            .map_err(McpError::from)?
            .map_err(|rej| McpError::from_issue(rej.issue())),
    }
}

/// The agent's dispatch fence: a continuation keeps `turn_id` but advances `turn_generation`.
fn current_turn(tx: &crate::storage::Tx<'_>, agent_id: &str) -> (String, u64) {
    let meta = tx.internal_ref().agents.get(agent_id);
    let turn_id = meta
        .map(|m| m.turn_id.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| format!("mcp-turn-{agent_id}"));
    (turn_id, meta.map_or(0, |m| m.turn_generation))
}

fn settle_fence_violation(
    tx: &crate::storage::Tx<'_>,
    actor: &Actor,
    claim: &ExternalEffectClaim,
) -> Option<(v1::IssueCode, &'static str)> {
    if authz::verify_actor_active_in_tx(tx.sql, tx.state(), actor).is_err() {
        return Some((v1::IssueCode::PermissionDenied, "revoked"));
    }
    let (turn_id, turn_generation) = current_turn(tx, &claim.agent_id);
    if turn_id != claim.turn_id {
        return Some((v1::IssueCode::StaleTurn, "turn_changed"));
    }
    if turn_generation != claim.turn_generation {
        return Some((v1::IssueCode::StaleTurn, "attempt_superseded"));
    }
    committed_server_violation(
        tx,
        &claim.agent_id,
        &claim.server_key,
        claim.server_generation,
    )
}

fn record_tool_result(
    tx: &crate::storage::Tx<'_>,
    claim: &ExternalEffectClaim,
    tool_key: &str,
    outcome: &str,
) -> Result<(), crate::error::Rejection> {
    tx.sql
        .execute(
            "INSERT OR REPLACE INTO tool_results (turn_id, call_id, agent_id, tool_key, executed_on, outcome, pin_generation, committed_cursor, session_gen, mcp_session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                claim.turn_id,
                claim.call_id,
                claim.agent_id,
                tool_key,
                tx.env,
                outcome,
                claim.pin_generation as i64,
                tx.next_cursor as i64,
                claim.session_gen,
                claim.mcp_session_id,
            ],
        )
        .map(|_| ())
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
}

#[derive(Clone)]
struct ExternalEffectClaim {
    effect_key: String,
    turn_id: String,
    turn_generation: u64,
    call_id: String,
    agent_id: String,
    owner_epoch: u64,
    pin_generation: u64,
    server_key: String,
    server_generation: u64,
    /// The agent's live session generation at claim time; `None` when it has no open session.
    session_gen: Option<i64>,
    mcp_session_id: Option<String>,
}

async fn claim_external_tool_effect(
    daemon: &AkortDaemon,
    actor: &Actor,
    spec: &ExternalMcpServerSpec,
    call_id: &str,
    mcp_session_id: Option<String>,
) -> Result<ExternalEffectClaim, McpError> {
    let ActorKind::Agent {
        agent_id,
        mission_id,
        owner_epoch,
        pin_generation,
        ..
    } = &actor.kind
    else {
        return Err(McpError::Internal(
            "only agents take external tool claims".into(),
        ));
    };
    let actor_clone = actor.clone();
    let aid = agent_id.clone();
    let mid = mission_id.clone();
    let epoch = *owner_epoch;
    let pin_gen = *pin_generation;
    let cid = call_id.to_owned();
    let (server_key, server_generation) = (spec.server_key.clone(), spec.generation);
    let spec = spec.clone();

    daemon
        .host(move |tx| {
            if let Err(status) = authz::verify_actor_active_in_tx(tx.sql, tx.state(), &actor_clone)
            {
                let code = match status.code() {
                    tonic::Code::PermissionDenied => v1::IssueCode::PermissionDenied,
                    _ => v1::IssueCode::InvalidArgument,
                };
                return Err(crate::error::issue(code));
            }
            if session_store::admission(tx, &aid) != Admission::Admit {
                return Ok(Err(McpError::unavailable(crate::daemon::AGENT_NOT_ADMITTING)));
            }
            if let Some((code, _)) =
                committed_server_violation(tx, &aid, &server_key, server_generation)
            {
                return Err(crate::error::issue(code));
            }
            if tool_approval_required(tx.state(), &aid, &spec) {
                return Err(crate::error::issue(v1::IssueCode::GateBlocked));
            }
            let (turn_id, turn_generation) = current_turn(tx, &aid);
            let session_gen = session_store::live_session(tx, &aid)
                .ok()
                .flatten()
                .map(|handle| handle.session_gen);
            let effect_key = format!("mcp-ext:{turn_id}:{cid}");
            tx.sql
                .execute(
                    "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor)
                     VALUES (?1, ?2, 'agents', ?3, ?4, 'claimed', ?5)",
                    params![effect_key, mid, aid, epoch as i64, tx.next_cursor as i64],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(Ok(ExternalEffectClaim {
                effect_key,
                turn_id,
                turn_generation,
                call_id: cid,
                agent_id: aid,
                owner_epoch: epoch,
                pin_generation: pin_gen,
                server_key,
                server_generation,
                session_gen,
                mcp_session_id,
            }))
        })
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))?
}

/// Settles under the writer: the result and its spill commit only if authz and the dispatch fence still hold.
async fn settle_external_tool_effect(
    daemon: &AkortDaemon,
    actor: Actor,
    claim: ExternalEffectClaim,
    tool_key: String,
    outcome: ClaimOutcome,
) -> Result<SettleVerdict, McpError> {
    use rusqlite::OptionalExtension;
    let sql_err = |_| crate::error::issue(v1::IssueCode::Unsupported);
    daemon
        .host(move |tx| {
            let ledger_state: Option<String> = tx
                .sql
                .query_row(
                    "SELECT state FROM effect_ledger WHERE effect_key = ?1 AND claim_generation = ?2",
                    params![claim.effect_key, claim.owner_epoch as i64],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            if ledger_state.as_deref() != Some("claimed") {
                return Ok(SettleVerdict::AlreadySettled);
            }
            let refusal = match &outcome {
                ClaimOutcome::Release(_) => None,
                ClaimOutcome::Failed(_) | ClaimOutcome::Completed { .. } => {
                    settle_fence_violation(tx, &actor, &claim)
                }
            };
            let (ledger_outcome, verdict) = match (outcome, refusal) {
                (ClaimOutcome::Release(reason), _) => {
                    (format!("released:{reason}"), SettleVerdict::Released)
                }
                (_, Some((code, reason))) => {
                    (format!("released:{reason}"), SettleVerdict::Refused(code))
                }
                (ClaimOutcome::Failed(result), None) => {
                    record_tool_result(tx, &claim, &tool_key, &result)?;
                    (result, SettleVerdict::Written(None))
                }
                (ClaimOutcome::Completed { is_error, spill }, None) => {
                    let (payload, artifact_ref) = spill.commit(tx);
                    let result = if is_error {
                        "err:tool_error".to_owned()
                    } else if let Some(art) = &artifact_ref {
                        format!("ok:spilled:{}", art.id)
                    } else {
                        "ok:inline".to_owned()
                    };
                    record_tool_result(tx, &claim, &tool_key, &result)?;
                    (result, SettleVerdict::Written(Some((payload, artifact_ref))))
                }
            };
            tx.sql
                .execute(
                    "UPDATE effect_ledger SET state = 'settled', outcome = ?2, settled_cursor = ?3
                     WHERE effect_key = ?1 AND claim_generation = ?4 AND state = 'claimed'",
                    params![
                        claim.effect_key,
                        ledger_outcome,
                        tx.next_cursor as i64,
                        claim.owner_epoch as i64,
                    ],
                )
                .map_err(sql_err)?;
            Ok(verdict)
        })
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    #[derive(Default)]
    pub(crate) struct FakeHttp {
        pub(crate) terminations: AtomicUsize,
        pub(crate) terminated: Notify,
    }

    impl ExternalHttpClient for FakeHttp {
        fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
            Box::pin(async move {
                let mut headers = BTreeMap::new();
                let mut body = Bytes::new();
                if request.method == Method::DELETE {
                    self.terminations.fetch_add(1, Ordering::AcqRel);
                    self.terminated.notify_one();
                } else if let Some(sent) = request.body.as_deref() {
                    let sent: Value = serde_json::from_slice(sent)?;
                    let result = match sent["method"].as_str() {
                        Some("initialize") => {
                            headers.insert(MCP_SESSION_HEADER.to_owned(), "session-1".to_owned());
                            Some(json!({}))
                        }
                        Some("tools/list") => Some(json!({ "tools": [] })),
                        _ => None,
                    };
                    if let Some(result) = result {
                        body = Bytes::from(serde_json::to_vec(
                            &json!({ "jsonrpc": "2.0", "id": sent["id"], "result": result }),
                        )?);
                    }
                }
                Ok(ExternalHttpResponse {
                    status: http::StatusCode::OK,
                    headers,
                    body,
                })
            })
        }
    }

    pub(crate) fn live_pool() -> (Arc<ExternalMcpPool>, Arc<FakeHttp>) {
        let fake = Arc::new(FakeHttp::default());
        let pool =
            ExternalMcpPool::with_config(ExternalPoolConfig::new().with_http_client(fake.clone()));
        (Arc::new(pool), fake)
    }

    pub(crate) async fn start_worker(pool: &ExternalMcpPool, server_key: &str) {
        pool.register_server(ExternalMcpServerSpec::new(
            server_key,
            ExternalMcpTransport::StreamableHttp {
                url: format!("http://127.0.0.1:1/{server_key}"),
                headers: BTreeMap::new(),
            },
            "cred",
            "ws",
        ))
        .expect("register");
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
            .await
            .expect("list tools starts the worker");
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn resolve_role_class_follows_custom_role_bases_and_denies_the_rest() {
        let dir = std::env::temp_dir().join(format!("akort-role-class-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(crate::daemon::DaemonConfig::new(&dir)).expect("open");
        daemon
            .host(|tx| {
                let sql = tx.sql;
                let prefix = crate::harness::ROLE_CONFIG_META_PREFIX;
                for key in ["based", "plain", "rooted"] {
                    sql.execute(
                        "INSERT INTO meta (key, value) VALUES (?1, '{}')",
                        [format!("{prefix}{key}")],
                    )
                    .expect("config row");
                }
                for (key, base) in [("based", "lead"), ("rooted", "root")] {
                    sql.execute(
                        "INSERT INTO custom_role_bases (role_key, base_role, updated_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                        [key, base],
                    )
                    .expect("base row");
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        assert_eq!(
            resolve_role_class(&daemon, "lead").await,
            Some(CanonicalRole::Lead)
        );
        assert_eq!(
            resolve_role_class(&daemon, "based").await,
            Some(CanonicalRole::Lead)
        );
        assert_eq!(
            resolve_role_class(&daemon, "plain").await,
            Some(CanonicalRole::Researcher)
        );
        assert_eq!(resolve_role_class(&daemon, "rooted").await, None);
        assert_eq!(resolve_role_class(&daemon, "unconfigured").await, None);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::test_support::{live_pool, start_worker};
    use super::*;

    #[tokio::test]
    async fn drain_and_terminate_removes_and_terminates_only_that_servers_workers() {
        let (pool, fake) = live_pool();
        start_worker(&pool, "alpha").await;
        start_worker(&pool, "beta").await;
        assert_eq!(pool.active_pool_keys().len(), 2);

        assert_eq!(pool.drain_and_terminate("alpha", 0).await, 1);

        let remaining: Vec<_> = pool
            .active_pool_keys()
            .into_iter()
            .map(|key| key.server_key)
            .collect();
        assert_eq!(remaining, ["beta"]);
        let registered: Vec<_> = pool
            .registered_pool_keys()
            .into_iter()
            .map(|key| key.server_key)
            .collect();
        assert_eq!(registered, ["beta"]);
        assert_eq!(fake.terminations.load(Ordering::Acquire), 1);
    }

    #[test]
    fn namespace_validation_blocks_double_underscore_and_akort_prefix_collision() {
        assert_eq!(
            format_external_tool_name("github", "list_issues").expect("valid"),
            "ext__github__list_issues"
        );
        assert_eq!(
            parse_external_tool_name("ext__github__list_issues").expect("parse"),
            ("github", "list_issues")
        );

        for bad_server in [
            "",
            "bad__key",
            "_leading",
            "trailing_",
            "akort",
            "akort.plan",
            "ext__x",
            "a/b",
        ] {
            assert!(
                validate_external_segment("server_key", bad_server).is_err(),
                "expected server_key {bad_server:?} to be rejected"
            );
        }
        for bad_tool in [
            "",
            "foo__bar",
            "_lead",
            "trail_",
            "akort.plan_read",
            "ext__a",
            "bad space",
        ] {
            assert!(
                validate_external_segment("tool_name", bad_tool).is_err(),
                "expected tool_name {bad_tool:?} to be rejected"
            );
        }
        for bad_full in [
            "akort.plan_read",
            "ext__onlyone",
            "ext__a__b__c",
            "ext__a___b",
            "ext__akort.x__y",
            "notext__a__b",
        ] {
            assert!(
                parse_external_tool_name(bad_full).is_err(),
                "expected full name {bad_full:?} to be rejected"
            );
        }
    }

    #[test]
    fn spec_validation_enforces_token_cap_and_nonempty_isolation_scopes() {
        let ok = ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::Stdio {
                command: "/bin/true".into(),
                args: vec![],
                env: BTreeMap::new(),
            },
            "sha256:cred-a",
            "ws-alpha",
        );
        ok.validate().expect("valid spec");

        assert!(
            ok.clone()
                .with_tool_budget_tokens(MAX_EXTERNAL_SCHEMA_TOKENS + 1)
                .validate()
                .is_err()
        );
        assert!(ok.clone().with_tool_budget_tokens(0).validate().is_err());

        let mut empty_cred = ok.clone();
        empty_cred.credential_scope_digest = "".into();
        assert!(empty_cred.validate().is_err());

        let mut empty_ws = ok;
        empty_ws.workspace_scope = "   ".into();
        assert!(empty_ws.validate().is_err());
    }

    #[test]
    fn role_admission_is_default_deny_and_an_empty_override_denies() {
        let lead = CanonicalRole::Lead;
        let roles = BTreeSet::from(["lead".to_owned()]);
        let only_docs = BTreeSet::from(["docs".to_owned()]);
        let empty = BTreeSet::new();

        assert!(
            !role_admits(None, lead, None, "docs"),
            "omitted allowed_roles grants nobody"
        );
        assert!(
            role_admits(Some(&roles), lead, None, "docs"),
            "absent override defers to the server"
        );
        assert!(role_admits(Some(&roles), lead, Some(&only_docs), "docs"));
        assert!(!role_admits(Some(&roles), lead, Some(&only_docs), "other"));
        assert!(
            !role_admits(Some(&roles), lead, Some(&empty), "docs"),
            "explicit empty override denies"
        );
        assert!(!role_admits(
            Some(&roles),
            CanonicalRole::Implementer,
            None,
            "docs"
        ));

        let spec = ExternalMcpServerSpec::new(
            "docs",
            ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/docs".into(),
                headers: BTreeMap::new(),
            },
            "cred",
            "ws",
        );
        let agent = Actor::agent("tok", "agent-1", "lead", "mission", 1, 1);
        let lead = Some(CanonicalRole::Lead);
        assert!(!spec.allows_actor(&agent, lead));
        assert!(spec.allows_actor(&Actor::owner(), None));
        assert!(
            !spec
                .clone()
                .with_allowed_roles(["lead"])
                .allows_actor(&agent, None)
        );
        assert!(spec.with_allowed_roles(["lead"]).allows_actor(&agent, lead));

        let absent: crate::harness::RoleConfigOverride =
            serde_json::from_str("{}").expect("absent field");
        assert_eq!(absent.allowed_external_mcp_servers, None);
        let denied: crate::harness::RoleConfigOverride =
            serde_json::from_str(r#"{"allowed_external_mcp_servers":[]}"#).expect("empty list");
        assert_eq!(denied.allowed_external_mcp_servers, Some(Vec::new()));
    }

    #[tokio::test]
    async fn https_transport_is_allowed_in_config_storage_and_rejected_at_plain_connect() {
        let https = br#"{"transport":{"kind":"streamable_http","url":"https://mcp.example.com/mcp"},"allowed_roles":["lead"]}"#;
        let parsed = ExternalMcpServerConfig::parse("remote", https)
            .expect("https config storage is allowed");
        assert_eq!(parsed.transport_key(), "streamable_http");
        let http = br#"{"transport":{"kind":"streamable_http","url":"http://127.0.0.1:1/mcp"}}"#;
        ExternalMcpServerConfig::parse("local", http).expect("plain http is servable");

        for bad in [
            http_transport("https://user:hunter2@mcp.example.com/mcp", &[]),
            http_transport("https://mcp.example.com/mcp?token=hunter2", &[]),
            http_transport("https://mcp.example.com/mcp#hunter2", &[]),
            http_transport("https:///mcp", &[]),
            http_transport("ftp://mcp.example.com/mcp", &[]),
        ] {
            let err = validate_transport(&bad).expect_err("unsafe https url rejected");
            assert_eq!(err.field, "config.http.url");
            assert!(!err.to_string().contains("hunter2"));
        }
        rejects(
            http_transport(
                "https://mcp.example.com/mcp",
                &[("authorization", "Bearer secret123".into())],
            ),
            "config.http.headers[authorization]",
            "secret123",
        );

        let err = HyperStreamableHttpClient
            .send(ExternalHttpRequest {
                method: Method::POST,
                url: "https://mcp.example.com/mcp".into(),
                headers: BTreeMap::new(),
                body: None,
            })
            .await
            .expect_err("plain hyper client lacks TLS");
        assert_eq!(err.code(), "UNSUPPORTED");
    }

    fn secret(id: &str) -> ConfigValue {
        ConfigValue::SecretRef(id.into())
    }

    fn stdio_transport(
        args: Vec<ConfigValue>,
        env: &[(&str, ConfigValue)],
    ) -> ExternalMcpTransport {
        ExternalMcpTransport::Stdio {
            command: "npx".into(),
            args,
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        }
    }

    fn http_transport(url: &str, headers: &[(&str, ConfigValue)]) -> ExternalMcpTransport {
        ExternalMcpTransport::StreamableHttp {
            url: url.into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        }
    }

    /// Asserts the rejection names `field` and never carries `value` in its Display, its Debug or the transport's Debug.
    fn rejects(transport: ExternalMcpTransport, field: &str, value: &str) -> ConfigFieldError {
        let err = validate_transport(&transport).expect_err(field);
        assert_eq!(err.field, field);
        for rendered in [
            err.to_string(),
            format!("{err:?}"),
            format!("{transport:?}"),
        ] {
            assert!(!rendered.contains(value), "{rendered} echoes the value");
        }
        err
    }

    #[test]
    fn transport_policy_names_the_field_and_never_echoes_values() {
        rejects(
            stdio_transport(vec![], &[("GITHUB_TOKEN", "ghp_supersecret".into())]),
            "config.stdio.env[GITHUB_TOKEN]",
            "ghp_supersecret",
        );
        rejects(
            http_transport(
                "http://127.0.0.1:1/docs",
                &[("authorization", "Bearer abc123".into())],
            ),
            "config.http.headers[authorization]",
            "abc123",
        );
        let userinfo = rejects(
            http_transport("http://user:hunter2@127.0.0.1:1/docs", &[]),
            "config.http.url",
            "hunter2",
        );
        assert!(userinfo.reason.contains("userinfo"));
        let query = rejects(
            http_transport("http://127.0.0.1:1/docs?api_key=k3y", &[]),
            "config.http.url",
            "k3y",
        );
        assert!(query.reason.contains("query"));
        let fragment = rejects(
            http_transport("http://127.0.0.1:1/docs#t0k", &[]),
            "config.http.url",
            "t0k",
        );
        assert!(fragment.reason.contains("fragment"));
        let inline: [(Vec<ConfigValue>, &str); 11] = [
            (vec!["--token".into(), "t0k".into()], "config.stdio.args[1]"),
            (
                vec!["--API-KEY".into(), "t0k".into()],
                "config.stdio.args[1]",
            ),
            (
                vec!["--password".into(), "t0k".into()],
                "config.stdio.args[1]",
            ),
            (
                vec!["x".into(), "--secret".into(), "t0k".into()],
                "config.stdio.args[2]",
            ),
            (
                vec!["--header".into(), "Authorization: Bearer t0k".into()],
                "config.stdio.args[1]",
            ),
            (vec!["--token=t0k".into()], "config.stdio.args[0]"),
            (
                vec!["serve".into(), "--API-KEY=t0k".into()],
                "config.stdio.args[1]",
            ),
            (vec!["--password=t0k".into()], "config.stdio.args[0]"),
            (vec!["--secret=t0k".into()], "config.stdio.args[0]"),
            (
                vec!["-H".into(), "Authorization: Bearer t0k".into()],
                "config.stdio.args[1]",
            ),
            (
                vec!["-HAuthorization: Bearer t0k".into()],
                "config.stdio.args[0]",
            ),
        ];
        for (args, field) in inline {
            let err = rejects(stdio_transport(args, &[]), field, "t0k");
            assert!(err.reason.contains("secret_ref"), "{err}");
        }
        rejects(
            stdio_transport(vec![], &[("GITHUB_TOKEN", secret(" "))]),
            "config.stdio.env[GITHUB_TOKEN]",
            "GITHUB_TOKEN=",
        );

        validate_transport(&stdio_transport(
            vec![
                "-y".into(),
                "@mcp/server".into(),
                "--token".into(),
                secret("gh"),
            ],
            &[
                ("PATH", "/usr/bin".into()),
                ("LC_ALL", "C".into()),
                ("NO_COLOR", "1".into()),
                ("GITHUB_TOKEN", secret("gh")),
            ],
        ))
        .expect("allowlisted plain env, plain args and refs pass");
        validate_transport(&http_transport(
            "http://127.0.0.1:1/docs",
            &[("authorization", secret("docs"))],
        ))
        .expect("ref headers pass");
    }

    #[test]
    fn refs_fail_closed_at_registration_until_a_secret_store_exists() {
        let spec = |transport| ExternalMcpServerSpec::new("docs", transport, "cred", "ws");
        let pool = ExternalMcpPool::new();
        pool.register_server(spec(stdio_transport(
            vec![],
            &[("PATH", "/usr/bin".into())],
        )))
        .expect("plain allowlisted env registers");
        for transport in [
            stdio_transport(vec![], &[("GITHUB_TOKEN", secret("github"))]),
            stdio_transport(vec![secret("token")], &[]),
            http_transport(
                "http://127.0.0.1:1/docs",
                &[("authorization", secret("docs"))],
            ),
        ] {
            let unresolved = pool
                .register_server(spec(transport))
                .expect_err("refs fail closed without a secret store");
            assert_eq!(unresolved.code(), "UNSUPPORTED");
        }
    }

    #[tokio::test]
    async fn stdio_worker_runs_in_its_resolved_workspace_dir() {
        let dir = crate::harness::session_store::test_support::TempDir::new("mcp-ws-cwd");
        let ws = dir.0.join("ws");
        std::fs::create_dir(&ws).unwrap();
        let cwd_file = dir.0.join("cwd");
        let script = r#"pwd -P > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n'; exec cat >/dev/null"#;
        let spec = ExternalMcpServerSpec::new(
            "cwdprobe",
            ExternalMcpTransport::Stdio {
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "sh".into(),
                    cwd_file.display().to_string().into(),
                ],
                env: BTreeMap::new(),
            },
            "cred",
            "ws-a",
        );
        let resolver = WorkspaceResolver::new([("ws-a".to_owned(), ws.clone())]).unwrap();
        let pool = ExternalMcpPool::with_config(
            ExternalPoolConfig::new().with_workspaces(Arc::new(resolver)),
        );
        pool.register_server(spec).expect("register");
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws-a")
            .await
            .expect("worker starts");
        let cwd = std::fs::read_to_string(&cwd_file).expect("worker wrote cwd");
        assert_eq!(
            cwd.trim(),
            std::fs::canonicalize(&ws).unwrap().display().to_string()
        );
        pool.shutdown(tokio::time::Instant::now() + Duration::from_secs(2))
            .await;
    }

    #[tokio::test]
    async fn stdio_worker_never_uses_workspace_scope_as_cwd_and_containment_refuses() {
        let dir = crate::harness::session_store::test_support::TempDir::new("mcp-no-cwd");
        let cwd_file = dir.0.join("cwd");
        let workspace = dir.0.display().to_string();
        let script = r#"pwd > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n'; exec cat >/dev/null"#;
        let spec = ExternalMcpServerSpec::new(
            "cwdprobe",
            ExternalMcpTransport::Stdio {
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "sh".into(),
                    cwd_file.display().to_string().into(),
                ],
                env: BTreeMap::new(),
            },
            "cred",
            workspace.clone(),
        );

        let pool = ExternalMcpPool::new();
        pool.register_server(spec.clone()).expect("register");
        pool.list_tools_for_scope(&Actor::owner(), "cred", &workspace)
            .await
            .expect("uncontained worker starts");
        let cwd = std::fs::read_to_string(&cwd_file).expect("worker wrote cwd");
        assert_ne!(
            cwd.trim(),
            workspace,
            "a logical workspace id is never a cwd"
        );
        pool.shutdown(tokio::time::Instant::now() + Duration::from_secs(2))
            .await;

        let contained = ExternalMcpPool::with_config(
            ExternalPoolConfig::new()
                .with_containment(ContainmentPolicy::new(), dir.0.join("state")),
        );
        contained.register_server(spec).expect("register contained");
        let (_, refused) = contained
            .list_tools_for_scope_reporting(&Actor::owner(), "cred", &workspace)
            .await
            .skipped
            .pop()
            .expect("contained spawn needs a resolvable workspace path");
        assert_eq!(refused.code(), "UNSUPPORTED");
        assert!(
            refused
                .to_string()
                .contains("workspace path not resolvable")
        );
    }

    #[derive(Default)]
    struct HangingDeleteHttp;

    impl ExternalHttpClient for HangingDeleteHttp {
        fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
            Box::pin(async move {
                if request.method == Method::DELETE {
                    std::future::pending::<()>().await;
                }
                let mut headers = BTreeMap::new();
                let mut body = Bytes::new();
                if let Some(sent) = request.body.as_deref() {
                    let sent: Value = serde_json::from_slice(sent)?;
                    let result = match sent["method"].as_str() {
                        Some("initialize") => {
                            headers.insert(MCP_SESSION_HEADER.to_owned(), "session-1".to_owned());
                            Some(json!({}))
                        }
                        Some("tools/list") => Some(json!({ "tools": [] })),
                        _ => None,
                    };
                    if let Some(result) = result {
                        body = Bytes::from(serde_json::to_vec(
                            &json!({ "jsonrpc": "2.0", "id": sent["id"], "result": result }),
                        )?);
                    }
                }
                Ok(ExternalHttpResponse {
                    status: http::StatusCode::OK,
                    headers,
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn shutdown_terminates_stalled_http_backends_concurrently_by_one_deadline() {
        let pool = ExternalMcpPool::with_config(
            ExternalPoolConfig::new().with_http_client(Arc::new(HangingDeleteHttp)),
        );
        for server_key in ["one", "two", "three", "four"] {
            pool.register_server(ExternalMcpServerSpec::new(
                server_key,
                ExternalMcpTransport::StreamableHttp {
                    url: format!("http://127.0.0.1:1/{server_key}"),
                    headers: BTreeMap::new(),
                },
                "cred",
                "ws",
            ))
            .expect("register");
        }
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
            .await
            .expect("all backends connect");
        assert_eq!(pool.active_pool_keys().len(), 4);

        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        pool.shutdown(deadline).await;
        assert!(
            tokio::time::Instant::now() < deadline + Duration::from_millis(100),
            "stalled session DELETEs share one deadline instead of stacking per backend"
        );
        assert!(pool.active_pool_keys().is_empty());
    }

    const STALL_AFTER_INIT: &str = r#"echo $$ > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; exec sleep 1000"#;
    const STALL_AFTER_LIST: &str = r#"echo $$ > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]}}\n'; read l; echo received > "$2"; exec sleep 1000"#;

    fn stalled_spec(script: &str, pid_file: &Path, received_fifo: &Path) -> ExternalMcpServerSpec {
        ExternalMcpServerSpec::new(
            "stall",
            ExternalMcpTransport::Stdio {
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "sh".into(),
                    pid_file.display().to_string().into(),
                    received_fifo.display().to_string().into(),
                ],
                env: BTreeMap::new(),
            },
            "cred",
            "ws",
        )
    }

    fn worker_pid_from(pid_file: &Path) -> u32 {
        std::fs::read_to_string(pid_file)
            .expect("worker wrote its pid")
            .trim()
            .parse()
            .expect("pid")
    }

    fn process_gone(pid: u32) -> bool {
        !Path::new(&format!("/proc/{pid}")).exists()
    }

    #[tokio::test]
    async fn stalled_stdio_worker_rpc_times_out_within_bound_and_is_killed() {
        let dir = crate::harness::session_store::test_support::TempDir::new("mcp-stall-timeout");
        let pid_file = dir.0.join("worker.pid");
        let pool = ExternalMcpPool::with_config(
            ExternalPoolConfig::new().with_rpc_timeout(Duration::from_millis(300)),
        );
        pool.register_server(stalled_spec(
            STALL_AFTER_INIT,
            &pid_file,
            &dir.0.join("unused"),
        ))
        .expect("register");

        let started = tokio::time::Instant::now();
        let (_, err) = pool
            .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
            .await
            .skipped
            .pop()
            .expect("a worker that stops reading must time out");
        assert_eq!(err.code(), "INTERNAL");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(process_gone(worker_pid_from(&pid_file)));
    }

    #[tokio::test]
    async fn shutdown_cancels_in_flight_call_and_reaps_stalled_worker_by_deadline() {
        let dir = crate::harness::session_store::test_support::TempDir::new("mcp-stall-shutdown");
        let pid_file = dir.0.join("worker.pid");
        let received_fifo = dir.0.join("received.fifo");
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(&received_fifo)
            .status()
            .expect("run mkfifo");
        assert!(mkfifo.success());
        let daemon = AkortDaemon::open(crate::daemon::DaemonConfig::new(dir.0.join("daemon")))
            .expect("open daemon");
        let pool = Arc::new(ExternalMcpPool::new());
        pool.register_server(stalled_spec(STALL_AFTER_LIST, &pid_file, &received_fifo))
            .expect("register");
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
            .await
            .expect("handshake and tools/list succeed");
        let pid = worker_pid_from(&pid_file);

        let call = tokio::spawn({
            let pool = pool.clone();
            let daemon = daemon.clone();
            async move {
                pool.call_tool_for_scope(
                    &daemon,
                    &Actor::owner(),
                    "cred",
                    "ws",
                    "ext__stall__lookup",
                    json!({}),
                )
                .await
            }
        });
        let received = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::fs::read_to_string(&received_fifo),
        )
        .await
        .expect("stalled worker received tools/call")
        .expect("read fifo");
        assert_eq!(received.trim(), "received");
        assert!(
            !call.is_finished(),
            "call must be blocked awaiting the stalled worker"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        assert_eq!(pool.shutdown(deadline).await, 1);
        assert!(tokio::time::Instant::now() <= deadline);
        assert!(process_gone(pid));
        let err = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("in-flight call returns promptly")
            .expect("join")
            .expect_err("in-flight call is cancelled");
        assert_eq!(err.code(), "GATE_BLOCKED");

        assert!(pool.is_shutting_down());
        let (_, rejected) = pool
            .list_tools_for_scope_reporting(&Actor::owner(), "cred", "ws")
            .await
            .skipped
            .pop()
            .expect("admissions are rejected after shutdown");
        assert_eq!(rejected.code(), "GATE_BLOCKED");
        daemon.shutdown();
    }

    #[derive(Default)]
    struct ToolHttp {
        initializes: AtomicUsize,
        gate_list: AtomicBool,
        calls: AtomicUsize,
        gated: AtomicBool,
        large: AtomicBool,
        stall_delete: AtomicBool,
        entered: Notify,
        release: Notify,
    }

    impl ExternalHttpClient for ToolHttp {
        fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
            Box::pin(async move {
                let mut headers = BTreeMap::new();
                let mut body = Bytes::new();
                if let Some(sent) = request.body.as_deref() {
                    let sent: Value = serde_json::from_slice(sent)?;
                    let result = match sent["method"].as_str() {
                        Some("initialize") => {
                            self.initializes.fetch_add(1, Ordering::AcqRel);
                            headers.insert(MCP_SESSION_HEADER.to_owned(), "session-1".to_owned());
                            Some(json!({}))
                        }
                        Some("tools/list") => {
                            if self.gate_list.swap(false, Ordering::AcqRel) {
                                self.entered.notify_one();
                                self.release.notified().await;
                            }
                            Some(json!({ "tools": [
                                { "name": "lookup", "description": "d", "inputSchema": { "type": "object" } }
                            ] }))
                        }
                        Some("tools/call") => {
                            self.calls.fetch_add(1, Ordering::AcqRel);
                            if self.gated.load(Ordering::Acquire) {
                                self.entered.notify_one();
                                self.release.notified().await;
                            }
                            let text = if self.large.load(Ordering::Acquire) {
                                "x".repeat(crate::mcp::tools::SPILL_THRESHOLD_BYTES * 2)
                            } else {
                                "ok".to_owned()
                            };
                            Some(
                                json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                            )
                        }
                        _ => None,
                    };
                    if let Some(result) = result {
                        body = Bytes::from(serde_json::to_vec(
                            &json!({ "jsonrpc": "2.0", "id": sent["id"], "result": result }),
                        )?);
                    }
                } else if request.method == Method::DELETE
                    && self.stall_delete.swap(false, Ordering::AcqRel)
                {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Ok(ExternalHttpResponse {
                    status: http::StatusCode::OK,
                    headers,
                    body,
                })
            })
        }
    }

    async fn effect_ledger_rows(daemon: &AkortDaemon) -> i64 {
        daemon
            .query_ledger(|sql| {
                Ok(sql.query_row("SELECT COUNT(*) FROM effect_ledger", [], |row| row.get(0))?)
            })
            .await
            .expect("count effect_ledger")
    }

    async fn ledger_outcomes(daemon: &AkortDaemon) -> Vec<(String, Option<String>)> {
        daemon
            .query_ledger(|sql| {
                let mut stmt =
                    sql.prepare("SELECT state, outcome FROM effect_ledger ORDER BY effect_key")?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .expect("read effect_ledger")
    }

    async fn tool_result_rows(daemon: &AkortDaemon) -> i64 {
        daemon
            .query_ledger(|sql| {
                Ok(sql.query_row("SELECT COUNT(*) FROM tool_results", [], |row| row.get(0))?)
            })
            .await
            .expect("count tool_results")
    }

    fn settled(outcome: &str) -> Vec<(String, Option<String>)> {
        vec![("settled".to_owned(), Some(outcome.to_owned()))]
    }

    const TOOL: &str = "ext__docs__lookup";
    const RIG_SERVER_GENERATION: u64 = 1;
    const WAIT: Duration = Duration::from_secs(10);

    struct ClaimRig {
        _dir: crate::harness::session_store::test_support::TempDir,
        daemon: Arc<AkortDaemon>,
        actor: Actor,
        token_id: String,
        session: crate::harness::pool::SessionKey,
        pool: Arc<ExternalMcpPool>,
        fake: Arc<ToolHttp>,
    }

    impl ClaimRig {
        async fn open(label: &str) -> Self {
            use crate::fixture::ids;
            use crate::harness::session_store::test_support::{TempDir, clock, key};

            let dir = TempDir::new(label);
            let daemon = crate::daemon::AkortDaemon::open(
                crate::daemon::DaemonConfig::new(&dir.0)
                    .with_clock(clock())
                    .with_atlas_seed(),
            )
            .expect("open seeded daemon");
            let agent_id = ids::AGENT_CLIENT;
            daemon
                .host(move |tx| {
                    if tx.get::<v1::Pin>(agent_id).is_none() {
                        tx.put(v1::Pin {
                            r#ref: Some(tx.make_ref("pins", agent_id, 1)),
                            agent_id: agent_id.to_owned(),
                            generation: 1,
                            ..Default::default()
                        });
                    }
                    Ok(())
                })
                .await
                .expect("host")
                .expect("install live pin");
            let (owner_epoch, pin_generation) = daemon.read(|s| {
                (
                    s.internal
                        .missions
                        .get(ids::MISSION_LIVE)
                        .expect("mission")
                        .owner_epoch,
                    s.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation),
                )
            });
            let minted = crate::mcp::McpTokenAuthority::new()
                .expect("authority")
                .mint_agent_token(
                    &daemon,
                    crate::mcp::MintTokenSpec {
                        agent_id: agent_id.into(),
                        role_key: "lead".into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch,
                        pin_generation,
                    },
                )
                .await
                .expect("mint token");
            let actor = Actor::agent(
                minted.token_id.clone(),
                agent_id,
                "lead",
                ids::MISSION_LIVE,
                owner_epoch,
                pin_generation,
            );
            let fake = Arc::new(ToolHttp::default());
            let pool = Arc::new(ExternalMcpPool::with_config(
                ExternalPoolConfig::new().with_http_client(fake.clone()),
            ));
            let rig = Self {
                _dir: dir,
                daemon,
                actor,
                token_id: minted.token_id,
                session: key(agent_id, "claude", "acct"),
                pool,
                fake,
            };
            rig.commit_server(true, RIG_SERVER_GENERATION).await;
            rig.pool.register_server(rig.spec()).expect("register");
            rig.pool
                .bind_agent_scope(agent_id, "cred", "ws")
                .expect("bind");
            rig
        }

        fn spec(&self) -> ExternalMcpServerSpec {
            Self::spec_named("docs")
        }

        fn spec_named(key: &str) -> ExternalMcpServerSpec {
            ExternalMcpServerSpec::new(
                key,
                ExternalMcpTransport::StreamableHttp {
                    url: format!("http://127.0.0.1:1/{key}"),
                    headers: BTreeMap::new(),
                },
                "cred",
                "ws",
            )
            .with_allowed_roles(["lead"])
            .with_generation(RIG_SERVER_GENERATION)
        }

        /// Commits the `docs` server row and its config as `SetMcpServer` would.
        async fn commit_server(&self, enabled: bool, revision: u64) {
            self.commit_named("docs", enabled, revision).await;
        }

        async fn commit_named(&self, key: &'static str, enabled: bool, revision: u64) {
            self.daemon
                .host(move |tx| {
                    let state = if enabled {
                        v1::McpServerState::Enabled
                    } else {
                        v1::McpServerState::Disabled
                    };
                    tx.put(v1::McpServer {
                        r#ref: Some(tx.make_ref("mcp_servers", key, revision)),
                        server_key: key.into(),
                        label: key.into(),
                        transport_key: "streamable_http".into(),
                        state: Some(state as i32),
                        ..Default::default()
                    });
                    let config = format!(
                        r#"{{"transport":{{"kind":"streamable_http","url":"http://127.0.0.1:1/{key}"}},"allowed_roles":["lead"]}}"#
                    );
                    crate::storage::set_meta(
                        tx.sql,
                        &format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}"),
                        &config,
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
                })
                .await
                .expect("host")
                .expect("commit server");
        }

        /// Commits an `UpdateRole` override narrowing `lead` to `servers`, leaving the server generation alone.
        async fn commit_lead_grant(&self, servers: &[&str]) {
            self.commit_lead_override(servers, None).await;
        }

        async fn commit_lead_override(&self, servers: &[&str], max_external_tools: Option<usize>) {
            let grant = crate::harness::RoleConfigOverride {
                allowed_external_mcp_servers: Some(
                    servers.iter().map(|s| (*s).to_owned()).collect(),
                ),
                max_external_tools,
                ..Default::default()
            };
            let raw = serde_json::to_string(&grant).expect("json");
            self.daemon
                .host(move |tx| {
                    let key = format!("{}lead", crate::harness::ROLE_CONFIG_META_PREFIX);
                    crate::storage::set_meta(tx.sql, &key, &raw)
                        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
                })
                .await
                .expect("host")
                .expect("commit grant");
        }

        /// Adds a second committed, registered server `alpha`, which sorts before `docs`.
        async fn add_alpha(&self) {
            self.commit_named("alpha", true, RIG_SERVER_GENERATION)
                .await;
            self.pool
                .register_server(Self::spec_named("alpha"))
                .expect("register alpha");
        }

        async fn seed(&self, state: crate::harness::session_store::HandleState) {
            use crate::harness::session_store::test_support::{handle, seed};
            seed(&self.daemon, handle(&self.session, state)).await;
        }

        /// Starts a call whose `tools/call` RPC parks until `fake.release`; returns once it is in flight.
        async fn call_parked_mid_rpc(
            &self,
        ) -> tokio::task::JoinHandle<Result<ToolCallResult, McpError>> {
            self.seed(crate::harness::session_store::HandleState::Warm)
                .await;
            self.fake.gated.store(true, Ordering::Release);
            let (pool, daemon, actor) =
                (self.pool.clone(), self.daemon.clone(), self.actor.clone());
            let call =
                tokio::spawn(async move { pool.call_tool(&daemon, &actor, TOOL, json!({})).await });
            tokio::time::timeout(WAIT, self.fake.entered.notified())
                .await
                .expect("tools/call RPC in flight");
            call
        }

        async fn finish(
            &self,
            call: tokio::task::JoinHandle<Result<ToolCallResult, McpError>>,
        ) -> Result<ToolCallResult, McpError> {
            self.fake.release.notify_one();
            tokio::time::timeout(WAIT, call)
                .await
                .expect("call finishes")
                .expect("call task")
        }
    }

    async fn assert_fenced(rig: &ClaimRig, expected: &str) {
        let (pool, daemon, actor) = (&rig.pool, &rig.daemon, &rig.actor);
        assert!(
            pool.list_tools_for_actor(daemon, actor).await.is_empty(),
            "{expected}"
        );
        let named = pool
            .list_tools_for_server(daemon, actor, "docs")
            .await
            .expect_err(expected);
        assert_eq!(named.code(), expected);
        let call = pool
            .call_tool(daemon, actor, TOOL, json!({}))
            .await
            .expect_err(expected);
        assert_eq!(call.code(), expected);
    }

    #[tokio::test]
    async fn agent_discovery_is_fenced_by_committed_server_state_before_any_initialize() {
        let rig = ClaimRig::open("mcp-discovery-fence").await;
        rig.commit_server(false, RIG_SERVER_GENERATION).await;
        assert_fenced(&rig, "GATE_BLOCKED").await;
        rig.commit_server(true, RIG_SERVER_GENERATION + 1).await;
        assert_fenced(&rig, "REVISION_CONFLICT").await;
        rig.commit_server(true, RIG_SERVER_GENERATION).await;
        rig.commit_lead_grant(&["other"]).await;
        assert_fenced(&rig, "PERMISSION_DENIED").await;
        assert_eq!(
            rig.fake.initializes.load(Ordering::Acquire),
            0,
            "no fenced server was initialized"
        );
        assert!(rig.pool.active_pool_keys().is_empty());

        rig.commit_lead_grant(&["docs"]).await;
        let tools = rig.pool.list_tools_for_actor(&rig.daemon, &rig.actor).await;
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            [TOOL]
        );
        assert_eq!(rig.fake.initializes.load(Ordering::Acquire), 1);
        rig.daemon.shutdown();
    }

    async fn list_while_stalled(rig: &ClaimRig, during_stall: &[&str]) -> Vec<String> {
        rig.fake.gate_list.store(true, Ordering::Release);
        let (pool, daemon, actor) = (rig.pool.clone(), rig.daemon.clone(), rig.actor.clone());
        let listing = tokio::spawn(async move { pool.list_tools_for_actor(&daemon, &actor).await });
        tokio::time::timeout(WAIT, rig.fake.entered.notified())
            .await
            .expect("a tools/list RPC stalls");
        rig.commit_lead_grant(during_stall).await;
        rig.fake.release.notify_one();
        let tools = tokio::time::timeout(WAIT, listing)
            .await
            .expect("listing finishes")
            .expect("listing task");
        tools.into_iter().map(|tool| tool.name).collect()
    }

    #[tokio::test]
    async fn discovery_rechecks_each_server_before_initialize_and_before_returning_its_schema() {
        let rig = ClaimRig::open("mcp-discovery-race").await;
        rig.add_alpha().await;
        rig.commit_lead_grant(&["alpha", "docs"]).await;

        let listed = list_while_stalled(&rig, &["alpha"]).await;
        assert_eq!(listed, ["ext__alpha__lookup"]);
        assert_eq!(
            rig.fake.initializes.load(Ordering::Acquire),
            1,
            "docs, withdrawn while alpha stalled, never initializes"
        );

        rig.commit_lead_grant(&["alpha", "docs"]).await;
        let listed = list_while_stalled(&rig, &["alpha"]).await;
        assert_eq!(
            listed,
            ["ext__alpha__lookup"],
            "docs, withdrawn during its own listing, returns no schema"
        );
        assert_eq!(rig.fake.initializes.load(Ordering::Acquire), 2);
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn discovery_enforces_the_role_external_tool_budget_by_server_then_tool() {
        let rig = ClaimRig::open("mcp-discovery-budget").await;
        rig.add_alpha().await;
        let names = |rig: &ClaimRig| {
            let (pool, daemon, actor) = (rig.pool.clone(), rig.daemon.clone(), rig.actor.clone());
            async move {
                pool.list_tools_for_actor(&daemon, &actor)
                    .await
                    .into_iter()
                    .map(|tool| tool.name)
                    .collect::<Vec<_>>()
            }
        };
        rig.commit_lead_override(&["alpha", "docs"], None).await;
        assert_eq!(
            names(&rig).await,
            ["ext__alpha__lookup", "ext__docs__lookup"],
            "the default cap of {DEFAULT_EXTERNAL_TOOL_CAP} admits both"
        );
        rig.commit_lead_override(&["alpha", "docs"], Some(1)).await;
        assert_eq!(names(&rig).await, ["ext__alpha__lookup"]);
        rig.commit_lead_override(&["alpha", "docs"], Some(0)).await;
        assert!(names(&rig).await.is_empty());
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn external_tool_claim_is_admission_gated_inside_the_claim_transaction() {
        use crate::harness::session_store::HandleState;

        let rig = ClaimRig::open("mcp-claim-admission").await;
        rig.seed(HandleState::Hibernating).await;
        let held = rig
            .pool
            .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
            .await
            .expect_err("a hibernating agent cannot take a new MCP claim");
        assert_eq!(
            held.code(),
            "UNAVAILABLE",
            "same retryable refusal as built-ins"
        );
        assert!(held.retryable(), "{held}");
        assert_eq!(effect_ledger_rows(&rig.daemon).await, 0);
        assert_eq!(rig.fake.calls.load(Ordering::Acquire), 0);

        rig.seed(HandleState::Warm).await;
        rig.pool
            .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
            .await
            .expect("a warm agent is admitted");
        assert_eq!(ledger_outcomes(&rig.daemon).await, settled("ok:inline"));
        assert_eq!(tool_result_rows(&rig.daemon).await, 1);
        assert_eq!(rig.fake.calls.load(Ordering::Acquire), 1);
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn token_revoked_mid_rpc_writes_no_result_and_releases_the_claim() {
        let rig = ClaimRig::open("mcp-claim-revoked").await;
        let call = rig.call_parked_mid_rpc().await;
        assert!(
            crate::mcp::revoke_token(&rig.daemon, &rig.token_id)
                .await
                .expect("revoke")
        );

        let refused = rig
            .finish(call)
            .await
            .expect_err("revoked result is refused");
        assert_eq!(refused.code(), "PERMISSION_DENIED");
        assert_eq!(tool_result_rows(&rig.daemon).await, 0);
        assert_eq!(
            ledger_outcomes(&rig.daemon).await,
            settled("released:revoked")
        );
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn turn_changed_mid_rpc_refuses_the_result_write() {
        let rig = ClaimRig::open("mcp-claim-turn").await;
        let call = rig.call_parked_mid_rpc().await;
        let agent_id = crate::fixture::ids::AGENT_CLIENT;
        rig.daemon
            .host(move |tx| {
                tx.internal()
                    .agents
                    .get_mut(agent_id)
                    .expect("agent meta")
                    .turn_id = "turn-after-rpc".into();
                Ok(())
            })
            .await
            .expect("host")
            .expect("advance turn");

        let refused = rig
            .finish(call)
            .await
            .expect_err("stale-turn result is refused");
        assert_eq!(refused.code(), "STALE_TURN");
        assert_eq!(tool_result_rows(&rig.daemon).await, 0);
        assert_eq!(
            ledger_outcomes(&rig.daemon).await,
            settled("released:turn_changed")
        );
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn disable_committed_mid_rpc_refuses_the_settle() {
        let rig = ClaimRig::open("mcp-claim-disabled").await;
        let call = rig.call_parked_mid_rpc().await;
        rig.commit_server(false, RIG_SERVER_GENERATION + 1).await;

        let refused = rig
            .finish(call)
            .await
            .expect_err("disabled server result is refused");
        assert_eq!(refused.code(), "GATE_BLOCKED");
        assert_eq!(tool_result_rows(&rig.daemon).await, 0);
        assert_eq!(
            ledger_outcomes(&rig.daemon).await,
            settled("released:server_disabled")
        );
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn role_grant_revoked_at_the_same_generation_refuses_claim_and_settle() {
        let rig = ClaimRig::open("mcp-claim-grant").await;
        rig.seed(crate::harness::session_store::HandleState::Warm)
            .await;
        rig.commit_lead_grant(&["other"]).await;
        let denied = rig
            .pool
            .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
            .await
            .expect_err("an ungranted role cannot claim");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
        assert_eq!(effect_ledger_rows(&rig.daemon).await, 0);
        assert_eq!(rig.fake.calls.load(Ordering::Acquire), 0);

        rig.commit_lead_grant(&["docs"]).await;
        let call = rig.call_parked_mid_rpc().await;
        rig.commit_lead_grant(&["other"]).await;
        let refused = rig
            .finish(call)
            .await
            .expect_err("an ungranted result is refused");
        assert_eq!(refused.code(), "PERMISSION_DENIED");
        assert_eq!(tool_result_rows(&rig.daemon).await, 0);
        assert_eq!(
            ledger_outcomes(&rig.daemon).await,
            settled("released:role_not_granted")
        );
        let generation = rig.daemon.read(|s| {
            s.get::<v1::McpServer>("docs")
                .and_then(|server| server.r#ref.as_ref())
                .map(|r| r.revision)
        });
        assert_eq!(generation, Some(RIG_SERVER_GENERATION));
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn previous_attempt_cannot_settle_after_a_continuation() {
        let rig = ClaimRig::open("mcp-claim-continuation").await;
        let call = rig.call_parked_mid_rpc().await;
        let agent_id = crate::fixture::ids::AGENT_CLIENT;
        rig.daemon
            .host(move |tx| {
                tx.internal()
                    .agents
                    .get_mut(agent_id)
                    .expect("agent meta")
                    .turn_generation += 1;
                Ok(())
            })
            .await
            .expect("host")
            .expect("continue the turn");

        let refused = rig
            .finish(call)
            .await
            .expect_err("a superseded attempt cannot settle");
        assert_eq!(refused.code(), "STALE_TURN");
        assert_eq!(tool_result_rows(&rig.daemon).await, 0);
        assert_eq!(
            ledger_outcomes(&rig.daemon).await,
            settled("released:attempt_superseded")
        );
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn revoked_call_with_a_large_result_commits_no_artifact() {
        let rig = ClaimRig::open("mcp-claim-revoked-spill").await;
        let spill_rows = |daemon: &AkortDaemon| {
            daemon.read(|s| (s.tables.artifacts.len(), s.tables.chunks.len()))
        };
        rig.fake.large.store(true, Ordering::Release);
        rig.seed(crate::harness::session_store::HandleState::Warm)
            .await;
        let spilled = rig
            .pool
            .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
            .await
            .expect("an admitted large result spills");
        assert!(spilled.spilled);
        let baseline = spill_rows(&rig.daemon);
        assert_eq!(baseline.0, 1, "the control call committed one artifact");

        let call = rig.call_parked_mid_rpc().await;
        assert!(
            crate::mcp::revoke_token(&rig.daemon, &rig.token_id)
                .await
                .expect("revoke")
        );
        let refused = rig
            .finish(call)
            .await
            .expect_err("revoked result is refused");
        assert_eq!(refused.code(), "PERMISSION_DENIED");
        assert_eq!(spill_rows(&rig.daemon), baseline);
        assert_eq!(tool_result_rows(&rig.daemon).await, 1);
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn drain_marks_every_entry_draining_before_a_stalled_termination() {
        let fake = Arc::new(ToolHttp::default());
        let pool = Arc::new(ExternalMcpPool::with_config(
            ExternalPoolConfig::new().with_http_client(fake.clone()),
        ));
        let mut entries = Vec::new();
        for workspace in ["ws-a", "ws-b"] {
            let spec = ExternalMcpServerSpec::new(
                "docs",
                ExternalMcpTransport::StreamableHttp {
                    url: "http://127.0.0.1:1/docs".into(),
                    headers: BTreeMap::new(),
                },
                "cred",
                workspace,
            );
            pool.register_server(spec.clone()).expect("register");
            pool.list_tools_for_scope(&Actor::owner(), "cred", workspace)
                .await
                .expect("worker starts");
            entries.push(pool.get_or_create_entry(&spec).expect("held entry"));
        }

        fake.stall_delete.store(true, Ordering::Release);
        let drain = tokio::spawn({
            let pool = pool.clone();
            async move { pool.drain_and_terminate("docs", 0).await }
        });
        tokio::time::timeout(WAIT, fake.entered.notified())
            .await
            .expect("first termination stalls");

        for entry in &entries {
            let refused = InFlightGuard::acquire(entry.clone())
                .err()
                .expect("a held entry cannot start a call while its drain stalls");
            assert_eq!(refused.code(), "GATE_BLOCKED");
        }
        assert_eq!(fake.calls.load(Ordering::Acquire), 0);

        fake.release.notify_one();
        let drained = tokio::time::timeout(WAIT, drain)
            .await
            .expect("drain finishes")
            .expect("drain task");
        assert_eq!(drained, 2);
    }

    #[tokio::test]
    async fn dropped_caller_mid_rpc_releases_the_claim_exactly_once() {
        let rig = ClaimRig::open("mcp-claim-dropped").await;
        let call = rig.call_parked_mid_rpc().await;
        call.abort();
        assert!(call.await.expect_err("aborted").is_cancelled());

        assert!(
            rig.pool
                .claim_settlers_idle(tokio::time::Instant::now() + WAIT)
                .await,
            "the dropped call's claim settler finishes"
        );
        assert_eq!(tool_result_rows(&rig.daemon).await, 0);
        assert_eq!(
            ledger_outcomes(&rig.daemon).await,
            settled("released:cancelled")
        );
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn a_permission_change_after_discovery_blocks_the_claim() {
        let rig = ClaimRig::open("mcp-claim-approval").await;
        rig.seed(crate::harness::session_store::HandleState::Warm)
            .await;
        rig.daemon
            .host(|tx| {
                tx.internal()
                    .agents
                    .get_mut(crate::fixture::ids::AGENT_CLIENT)
                    .expect("agent meta")
                    .runtime_mode = Some(crate::state::ScopedMode {
                    mode: v1::RuntimeMode::ApprovalRequired as i32,
                    scope: v1::PermissionScope::Agent as i32,
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("tighten the mode");
        let blocked = ClaimLease::claim(
            &rig.daemon,
            &rig.pool.claim_settlers,
            &rig.actor,
            &rig.spec(),
            TOOL,
            "call-approval",
            None,
        )
        .await;
        assert!(
            matches!(&blocked, Err(err) if err.code() == "GATE_BLOCKED"),
            "claim must refuse inside its own transaction"
        );
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn spill_failure_settles_the_claim_failed_and_a_second_settle_is_a_no_op() {
        let rig = ClaimRig::open("mcp-claim-spill").await;
        rig.seed(crate::harness::session_store::HandleState::Warm)
            .await;
        let lease = ClaimLease::claim(
            &rig.daemon,
            &rig.pool.claim_settlers,
            &rig.actor,
            &rig.spec(),
            TOOL,
            "call-spill",
            None,
        )
        .await
        .expect("claim")
        .expect("agents take a lease");
        let claim = lease.claim.clone().expect("unsettled claim");

        let spill = Err(McpError::Internal("artifact store unavailable".into()));
        let failed = settle_call_outcome(&rig.daemon, Some(lease), false, spill)
            .await
            .expect_err("spill failure propagates");
        assert_eq!(failed.code(), "INTERNAL");
        let after_first = settled("err:spill_failed:INTERNAL");
        assert_eq!(ledger_outcomes(&rig.daemon).await, after_first);
        assert_eq!(tool_result_rows(&rig.daemon).await, 1);

        let again = settle_external_tool_effect(
            &rig.daemon,
            rig.actor.clone(),
            claim,
            TOOL.to_owned(),
            ClaimOutcome::Failed("err:late".into()),
        )
        .await
        .expect("second settle");
        assert_eq!(again, SettleVerdict::AlreadySettled);
        assert_eq!(ledger_outcomes(&rig.daemon).await, after_first);
        assert_eq!(tool_result_rows(&rig.daemon).await, 1);
        rig.daemon.shutdown();
    }

    #[tokio::test]
    async fn drained_generation_cannot_reinsert_a_worker_and_stale_specs_are_rejected() {
        let (pool, fake) = live_pool();
        let spec = |generation| {
            ExternalMcpServerSpec::new(
                "alpha",
                ExternalMcpTransport::StreamableHttp {
                    url: "http://127.0.0.1:1/alpha".into(),
                    headers: BTreeMap::new(),
                },
                "cred",
                "ws",
            )
            .with_generation(generation)
        };
        let held = spec(1);
        pool.register_server(held.clone()).expect("register gen 1");
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
            .await
            .expect("gen 1 worker starts");

        assert_eq!(pool.drain_and_terminate("alpha", 2).await, 1);
        assert_eq!(fake.terminations.load(Ordering::Acquire), 1);
        for stale in [held, spec(2)] {
            let blocked = pool
                .get_or_create_entry(&stale)
                .err()
                .expect("a drained generation cannot spawn a worker");
            assert_eq!(blocked.code(), "GATE_BLOCKED");
        }
        assert!(pool.active_pool_keys().is_empty());

        pool.register_server(spec(5)).expect("register gen 5");
        let older = pool
            .get_or_create_entry(&spec(4))
            .err()
            .expect("an older-than-committed spec is rejected");
        assert_eq!(older.code(), "REVISION_CONFLICT");
        assert!(pool.active_pool_keys().is_empty());
        pool.get_or_create_entry(&spec(5))
            .expect("committed gen admits");
        assert_eq!(pool.active_pool_keys().len(), 1);
    }
}
