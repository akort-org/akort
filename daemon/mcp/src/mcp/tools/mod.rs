use std::collections::BTreeSet;

use akort_daemon_authz::authz::{self, ActorKind, CanonicalRole, ReadScope};
use akort_daemon_mission::mission;
use akort_daemon_plan_engine::plan_engine;
use akort_proto::v1;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Digest;

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::catalog::{self, Access, DELEGATE_CUSTOM_TOOL_NAME, McpTool};
pub(crate) use crate::spawn_admission as spawn;
use crate::state::{DaemonState, ref_id};

mod actions;
mod adopt;
#[cfg(test)]
mod attach_design_tests;
mod commit_dag;
mod cross_read;
mod handlers;
mod inputs;
mod labels;
pub(crate) mod next_step;
mod parse;
mod pipelining;
mod schedule;
mod schema;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
mod wave3c;
mod witness;

pub use crate::mcp::catalog::{MCP_TOOL_PREFIX, builtin_tool_for_name};
use handlers::*;
use inputs::{BlockingFindingInput, FollowUpInput, parse_stage_manifest};
use labels::{
    agent_state_label, finding_state_label, receipt_to_json, serialize_agent, severity_label,
    verdict_label,
};
use parse::{parse_follow_up_kind, parse_severity, parse_verdict};
use schema::tool_definition;

/// The refusal of a tool whose backing service this daemon runs without.
fn not_served() -> McpError {
    McpError::from_issue(crate::error::issue(v1::IssueCode::Unsupported).issue())
}

pub const SPILL_THRESHOLD_BYTES: usize = 32 * 1024;
pub const SPILL_PREVIEW_BYTES: usize = 2 * 1024;
pub const SPILL_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_WORKER_SCHEMA_TOKENS: usize = 1_500;
pub const MAX_COORDINATOR_SCHEMA_TOKENS: usize = 2_800;

/// Fields stay alphabetical, the order a sorted `serde_json` map gives them on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    pub name: String,
}

impl ToolDefinition {
    /// Sorts the schema's keys, so the model reads the same bytes with or without `serde_json/preserve_order`.
    pub fn new(name: String, description: String, mut input_schema: Value) -> Self {
        input_schema.sort_all_objects();
        Self {
            description,
            input_schema,
            name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRef {
    #[serde(default)]
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub environment_id: String,
}

impl From<&v1::Ref> for JsonRef {
    fn from(value: &v1::Ref) -> Self {
        Self {
            kind: value.kind.clone(),
            id: value.id.clone(),
            revision: value.revision,
            environment_id: value.environment_id.clone(),
        }
    }
}

impl JsonRef {
    fn into_proto(self) -> v1::Ref {
        v1::Ref {
            kind: self.kind,
            id: self.id,
            revision: self.revision,
            environment_id: self.environment_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallResult {
    pub tool_name: String,
    pub client_request_id: String,
    pub is_error: bool,
    pub spilled: bool,
    pub artifact_ref: Option<JsonRef>,
    pub payload: Value,
}

/// Per-role tool surface inputs read from the ledger: `UpdateRole` narrowing and owner-configured custom roles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleSurface {
    pub allowed_builtin_tools: Option<Vec<String>>,
    pub custom_roles: Vec<String>,
}

fn custom_roles_mounted(role: CanonicalRole, surface: &RoleSurface) -> bool {
    catalog::delegate_custom_mounted(role, !surface.custom_roles.is_empty())
        && authz::capability_allowed(
            role,
            surface.allowed_builtin_tools.as_deref(),
            catalog::DELEGATE_CUSTOM_CAPABILITY,
        )
}

/// The tool as `tools/list` shows it under `UpdateRole` narrowing; `None` when no action survives.
fn narrowed_definition(
    role: CanonicalRole,
    allow: Option<&[String]>,
    tool: McpTool,
    access: Access,
) -> Option<ToolDefinition> {
    let mut definition = tool_definition(tool, access);
    let Some(actions) = schema::allowed_actions(tool, access) else {
        return catalog::action_survives(role, allow, tool, None).then_some(definition);
    };
    let kept: Vec<_> = actions
        .iter()
        .copied()
        .filter(|&action| catalog::action_survives(role, allow, tool, Some(action)))
        .collect();
    if kept.is_empty() {
        return None;
    }
    if kept.len() < actions.len() {
        definition.input_schema["properties"]["action"]["enum"] = json!(kept);
    }
    Some(definition)
}

/// The one projection behind `tools/list` for an agent role; `tools/call` authorizes against the same capabilities.
pub fn project_tools_for_role(role: CanonicalRole, surface: &RoleSurface) -> Vec<ToolDefinition> {
    let allow = surface.allowed_builtin_tools.as_deref();
    let mut tools: Vec<_> = catalog::tools_for_role(role)
        .iter()
        .filter_map(|&(tool, access)| narrowed_definition(role, allow, tool, access))
        .collect();
    if custom_roles_mounted(role, surface) {
        tools.push(schema::delegate_custom_definition(&surface.custom_roles));
    }
    tools
}

pub fn list_tools_for_role(role: CanonicalRole) -> Vec<ToolDefinition> {
    project_tools_for_role(role, &RoleSurface::default())
}

fn list_all_tools() -> Vec<ToolDefinition> {
    McpTool::ALL
        .into_iter()
        .map(|tool| tool_definition(tool, Access::Full))
        .collect()
}

async fn read_custom_role_keys(daemon: &AkortDaemon) -> Result<Vec<String>, McpError> {
    let prefix = akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX;
    let keys = daemon
        .query_ledger(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT substr(key, ?1) FROM meta WHERE substr(key, 1, ?2) = ?3 ORDER BY key",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![prefix.len() as i64 + 1, prefix.len() as i64, prefix],
                |row| row.get::<_, String>(0),
            )?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    Ok(keys
        .into_iter()
        .filter(|key| CanonicalRole::parse(key).is_none())
        .collect())
}

/// An agent caller's ledger-resolved class (`authz::effective_role_class`) and surface; unknown or unconfigured keys are denied.
async fn read_agent_surface(
    daemon: &AkortDaemon,
    role_key: &str,
) -> Result<(CanonicalRole, RoleSurface), McpError> {
    let key = role_key.to_owned();
    let (role, allowed_builtin_tools) = daemon
        .query_ledger(move |conn| {
            Ok((
                authz::effective_role_class(conn, &key),
                authz::role_allowlist(conn, &key),
            ))
        })
        .await?;
    let role =
        role.ok_or_else(|| McpError::PermissionDenied(format!("unknown agent role {role_key:?}")))?;
    let surface = RoleSurface {
        allowed_builtin_tools,
        custom_roles: read_custom_role_keys(daemon).await?,
    };
    Ok((role, surface))
}

/// `tools/list` for the authenticated actor, including `UpdateRole` narrowing and `akort.delegate_custom`.
pub async fn list_configured_tools_for_actor(
    daemon: &AkortDaemon,
    actor: &Actor,
) -> Result<Vec<ToolDefinition>, McpError> {
    match &actor.kind {
        ActorKind::Owner | ActorKind::Device => Ok(list_all_tools()),
        ActorKind::Agent { role_key, .. } => {
            let (role, surface) = read_agent_surface(daemon, role_key).await?;
            Ok(project_tools_for_role(role, &surface))
        }
        ActorKind::Bridge { .. } => Err(McpError::PermissionDenied(
            "bridge credential cannot access MCP tools".into(),
        )),
    }
}

fn authorize_delegate_custom(
    agent: Option<(CanonicalRole, &RoleSurface)>,
) -> Result<&RoleSurface, McpError> {
    match agent {
        Some((role, surface)) if custom_roles_mounted(role, surface) => Ok(surface),
        _ => Err(McpError::NotFound(format!(
            "unknown built-in tool {DELEGATE_CUSTOM_TOOL_NAME:?}"
        ))),
    }
}

async fn dispatch_delegate_custom_call(
    daemon: &AkortDaemon,
    actor: &Actor,
    agent: Option<(CanonicalRole, &RoleSurface)>,
    mut args: Map<String, Value>,
) -> Result<ToolCallResult, McpError> {
    let surface = authorize_delegate_custom(agent)?;
    let role_key = req_str(&args, "role_key")?;
    if !surface.custom_roles.iter().any(|role| role == role_key) {
        return Err(McpError::InvalidArgument(format!(
            "unknown custom role {role_key:?}"
        )));
    }
    let request_id = resolve_request_id(&args)?;
    args.insert(
        "client_request_id".into(),
        Value::String(request_id.clone()),
    );
    let (raw_payload, _) = actions::dispatch_delegate_custom(daemon, actor, &args, &request_id)
        .await
        .map_err(|err| err.with_request_id(&request_id))?;
    finish_call(
        daemon,
        actor,
        DELEGATE_CUSTOM_TOOL_NAME,
        request_id.clone(),
        raw_payload,
    )
    .await
    .map_err(|err| err.with_request_id(&request_id))
}

async fn finish_call(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool_name: &str,
    request_id: String,
    raw_payload: Value,
) -> Result<ToolCallResult, McpError> {
    let is_error = payload_is_error(&raw_payload);
    let is_dry_run = raw_payload.get("dry_run").and_then(Value::as_bool) == Some(true);
    let (payload, artifact_ref) = if is_dry_run {
        (raw_payload, None)
    } else {
        spill_payload_if_oversized(daemon, actor, raw_payload).await?
    };
    Ok(ToolCallResult {
        tool_name: tool_name.to_owned(),
        client_request_id: request_id,
        is_error,
        spilled: artifact_ref.is_some(),
        artifact_ref,
        payload,
    })
}

/// Resolves the caller's access to `tool` and applies `UpdateRole` narrowing to `action`; access-level action limits live in `dispatch_mcp_tool`.
fn authorize_call(
    agent: Option<(CanonicalRole, &RoleSurface)>,
    tool: McpTool,
    action: Option<&str>,
) -> Result<Access, McpError> {
    let Some((role, surface)) = agent else {
        return Ok(Access::Full);
    };
    let denied = || {
        McpError::PermissionDenied(format!(
            "role '{}' is not permitted to invoke {}{}",
            role.as_str(),
            tool.name(),
            action.map_or_else(String::new, |action| format!(" action {action:?}"))
        ))
    };
    let access = catalog::tool_access(role, tool).ok_or_else(denied)?;
    if !catalog::action_survives(role, surface.allowed_builtin_tools.as_deref(), tool, action) {
        return Err(denied());
    }
    Ok(access)
}

pub fn estimate_schema_tokens(tools: &[ToolDefinition]) -> usize {
    let bytes = serde_json::to_string(tools).map(|s| s.len()).unwrap_or(0);
    bytes.div_ceil(4)
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

fn spill_author_id(actor: &Actor) -> String {
    match &actor.kind {
        ActorKind::Agent { agent_id, .. } => agent_id.clone(),
        ActorKind::Owner | ActorKind::Device => actor.principal.clone(),
        ActorKind::Bridge { .. } => actor.principal.clone(),
    }
}

/// A tool payload checked against the spill threshold; oversized ones commit as an artifact inside a caller's tx.
pub(crate) enum PreparedSpill {
    Inline(Value),
    Oversized {
        author_id: String,
        payload_bytes: Vec<u8>,
        digest: String,
        preview: String,
        preserved_phase: Option<Value>,
        preserved_next_step: Option<Value>,
    },
}

impl PreparedSpill {
    pub(crate) fn prepare(actor: &Actor, payload: Value) -> Result<Self, McpError> {
        let serialized = serde_json::to_string(&payload)?;
        if serialized.len() <= SPILL_THRESHOLD_BYTES {
            return Ok(Self::Inline(payload));
        }
        let preserved_next_step = payload.get("next_step").cloned();
        let preserved_phase = preserved_next_step
            .as_ref()
            .and_then(|_| payload.get("phase").cloned());
        let preview = truncate_utf8(&serialized, SPILL_PREVIEW_BYTES).to_owned();
        let payload_bytes = serialized.into_bytes();
        Ok(Self::Oversized {
            author_id: spill_author_id(actor),
            digest: sha256_prefixed(&payload_bytes),
            payload_bytes,
            preview,
            preserved_phase,
            preserved_next_step,
        })
    }

    pub(crate) fn commit(self, tx: &mut crate::storage::Tx) -> (Value, Option<JsonRef>) {
        let (author_id, payload_bytes, digest, preview, preserved_phase, preserved_next_step) =
            match self {
                Self::Inline(payload) => return (payload, None),
                Self::Oversized {
                    author_id,
                    payload_bytes,
                    digest,
                    preview,
                    preserved_phase,
                    preserved_next_step,
                } => (
                    author_id,
                    payload_bytes,
                    digest,
                    preview,
                    preserved_phase,
                    preserved_next_step,
                ),
            };
        let artifact_id = format!("mcp-spill-{}", uuid::Uuid::now_v7());
        let art_ref = tx.make_ref("artifacts", &artifact_id, 1);
        tx.put(v1::Artifact {
            r#ref: Some(art_ref.clone()),
            source_revision: format!("cursor:{}", tx.next_cursor),
            digest: digest.clone(),
            media_type: "application/json".to_owned(),
            size_bytes: payload_bytes.len() as u64,
            author_id,
        });
        for (ordinal, slice) in payload_bytes.chunks(SPILL_CHUNK_BYTES).enumerate() {
            let chunk_id = format!("{artifact_id}/{ordinal}");
            tx.put(v1::Chunk {
                r#ref: Some(tx.make_ref("chunks", &chunk_id, 1)),
                ordinal: ordinal as u64,
                data: slice.to_vec(),
                digest: sha256_prefixed(slice),
            });
        }
        let json_ref = JsonRef::from(&art_ref);
        let mut envelope = json!({
            "spilled": true,
            "artifact_ref": json_ref,
            "total_bytes": payload_bytes.len(),
            "chunk_count": payload_bytes.len().div_ceil(SPILL_CHUNK_BYTES),
            "digest": digest,
            "preview": preview,
        });
        if let Some(map) = envelope.as_object_mut() {
            if let Some(phase) = preserved_phase {
                map.insert("phase".to_owned(), phase);
            }
            if let Some(next_step) = preserved_next_step {
                map.insert("next_step".to_owned(), next_step);
            }
        }
        (envelope, Some(json_ref))
    }
}

pub async fn spill_payload_if_oversized(
    daemon: &AkortDaemon,
    actor: &Actor,
    payload: Value,
) -> Result<(Value, Option<JsonRef>), McpError> {
    let prepared = match PreparedSpill::prepare(actor, payload)? {
        PreparedSpill::Inline(payload) => return Ok((payload, None)),
        oversized => oversized,
    };
    daemon
        .host(move |tx| Ok(prepared.commit(tx)))
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))
}

fn require_args_object(args_json: Value) -> Result<Map<String, Value>, McpError> {
    match args_json {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(Map::new()),
        _ => Err(McpError::InvalidArgument(
            "tool arguments must be a JSON object".into(),
        )),
    }
}

fn reject_unknown_keys(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), McpError> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(McpError::InvalidArgument(format!(
                "unexpected argument {key:?}"
            )));
        }
    }
    Ok(())
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, McpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(McpError::InvalidArgument(format!("{key} must be a string"))),
    }
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, McpError> {
    match opt_str(args, key)? {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(McpError::InvalidArgument(format!("{key} is required"))),
    }
}

fn opt_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, McpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| McpError::InvalidArgument(format!("{key} must be an unsigned integer")))
            .map(Some),
        Some(_) => Err(McpError::InvalidArgument(format!(
            "{key} must be an unsigned integer"
        ))),
    }
}

fn req_u64(args: &Map<String, Value>, key: &str) -> Result<u64, McpError> {
    opt_u64(args, key)?.ok_or_else(|| McpError::InvalidArgument(format!("{key} is required")))
}

fn opt_u32(args: &Map<String, Value>, key: &str) -> Result<Option<u32>, McpError> {
    opt_u64(args, key)?
        .map(|v| {
            u32::try_from(v).map_err(|_| McpError::InvalidArgument(format!("{key} overflows u32")))
        })
        .transpose()
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, McpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(McpError::InvalidArgument(format!(
            "{key} must be a boolean"
        ))),
    }
}

fn opt_ref(args: &Map<String, Value>, key: &str) -> Result<Option<v1::Ref>, McpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let parsed: JsonRef = serde_json::from_value(value.clone())
                .map_err(|err| McpError::InvalidArgument(format!("invalid {key}: {err}")))?;
            if parsed.id.is_empty() {
                return Err(McpError::InvalidArgument(format!("{key}.id is required")));
            }
            Ok(Some(parsed.into_proto()))
        }
    }
}

fn resolve_request_id(args: &Map<String, Value>) -> Result<String, McpError> {
    match opt_str(args, "client_request_id")? {
        Some(existing) if !existing.is_empty() => {
            akort_proto::parse_request_id("client_request_id", existing)
                .map_err(|err| McpError::InvalidArgument(err.to_string()))?;
            Ok(existing.to_owned())
        }
        _ => Ok(akort_proto::new_request_id()),
    }
}

/// Resolves the call's `client_request_id` once and writes it into `args`, so dispatch and any error JSON share one id.
/// `None` when `args` is not an object or names an invalid id; dispatch then reports that error itself.
pub fn stamp_request_id(args: &mut Value) -> Option<String> {
    let map = match args {
        Value::Object(map) => map,
        Value::Null => {
            *args = Value::Object(Map::new());
            args.as_object_mut()?
        }
        _ => return None,
    };
    let request_id = resolve_request_id(map).ok()?;
    map.insert(
        "client_request_id".into(),
        Value::String(request_id.clone()),
    );
    Some(request_id)
}

fn default_target(
    daemon: &AkortDaemon,
    actor: &Actor,
    mission_override: Option<&str>,
    node_id: Option<&str>,
    thread_id: Option<&str>,
    turn_id: Option<&str>,
    entity_id: Option<&str>,
) -> v1::Target {
    let (default_mission, default_epoch) = match &actor.kind {
        ActorKind::Agent {
            mission_id,
            owner_epoch,
            ..
        } => (Some(mission_id.clone()), *owner_epoch),
        ActorKind::Owner | ActorKind::Device => (None, 0),
        ActorKind::Bridge { .. } => (None, 0),
    };
    let mission_id = mission_override
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .or(default_mission);
    v1::Target {
        environment_id: daemon.environment_id().to_owned(),
        project_id: None,
        mission_id,
        node_id: node_id.filter(|v| !v.is_empty()).map(str::to_owned),
        thread_id: thread_id.filter(|v| !v.is_empty()).map(str::to_owned),
        turn_id: turn_id.filter(|v| !v.is_empty()).map(str::to_owned),
        entity_id: entity_id.filter(|v| !v.is_empty()).map(str::to_owned),
        owner_epoch: default_epoch,
    }
}

fn build_meta(
    request_id: &str,
    actor: &Actor,
    target: v1::Target,
    expected_revision: u64,
) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: request_id.to_owned(),
        target: Some(target),
        expected_revision,
        device_id: actor.device.clone(),
    })
}

pub async fn dispatch_builtin_tool(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool_name: &str,
    args_json: Value,
) -> Result<ToolCallResult, McpError> {
    let mut args = require_args_object(args_json)?;
    let agent = match &actor.kind {
        ActorKind::Agent { role_key, .. } => Some(read_agent_surface(daemon, role_key).await?),
        ActorKind::Owner | ActorKind::Device => None,
        ActorKind::Bridge { .. } => {
            return Err(McpError::PermissionDenied(
                "bridge credential cannot access MCP tools".into(),
            ));
        }
    };
    let agent = agent.as_ref().map(|(role, surface)| (*role, surface));

    let Some(tool) = McpTool::from_name(tool_name) else {
        return if tool_name == DELEGATE_CUSTOM_TOOL_NAME {
            dispatch_delegate_custom_call(daemon, actor, agent, args).await
        } else {
            Err(McpError::NotFound(format!(
                "unknown built-in tool {tool_name:?}"
            )))
        };
    };
    let action = opt_str(&args, "action")?
        .filter(|action| !action.is_empty())
        .map(str::to_owned);
    let access = authorize_call(agent, tool, action.as_deref())?;

    let request_id = resolve_request_id(&args)?;
    args.insert(
        "client_request_id".into(),
        Value::String(request_id.clone()),
    );
    let raw_payload = dispatch_mcp_tool(daemon, actor, tool, access, &Value::Object(args))
        .await
        .map_err(|err| err.with_request_id(&request_id))?;
    finish_call(daemon, actor, tool_name, request_id.clone(), raw_payload)
        .await
        .map_err(|err| err.with_request_id(&request_id))
}

#[cfg(test)]
mod narrowing_tests;
