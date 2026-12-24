use std::collections::BTreeSet;

use akort_proto::v1;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Digest;

use crate::authz::{self, ActorKind, BuiltInTool, CanonicalRole, ReadScope};
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::catalog::{self, Access, DELEGATE_CUSTOM_TOOL_NAME, McpTool};
pub(crate) use crate::spawn_admission as spawn;
use crate::state::{DaemonState, ref_id};
use crate::{mission, plan_engine};

mod actions;
mod adopt;
mod commit_dag;
mod cross_read;
mod handlers;
pub(crate) mod next_step;
mod pipelining;
mod schedule;
mod schema;
#[cfg(test)]
mod tests;
mod wave3c;
mod witness;

use handlers::*;
use schema::tool_definition;

/// The refusal every wave 4 extension point returns until its lane lands, the same issue as the RPC stubs.
fn not_served() -> McpError {
    McpError::from_issue(crate::error::issue(v1::IssueCode::Unsupported).issue())
}

pub const MCP_TOOL_PREFIX: &str = "akort.";
pub const SPILL_THRESHOLD_BYTES: usize = 32 * 1024;
pub const SPILL_PREVIEW_BYTES: usize = 2 * 1024;
pub const SPILL_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_WORKER_SCHEMA_TOKENS: usize = 1_500;
pub const MAX_COORDINATOR_SCHEMA_TOKENS: usize = 2_800;

const ALL_BUILTIN_TOOLS: [BuiltInTool; 23] = [
    BuiltInTool::StageUpdate,
    BuiltInTool::TodoUpdate,
    BuiltInTool::AskParent,
    BuiltInTool::Escalate,
    BuiltInTool::Delegate,
    BuiltInTool::WaveManage,
    BuiltInTool::AgentControl,
    BuiltInTool::SubtreeRead,
    BuiltInTool::WatcherSet,
    BuiltInTool::WatcherNotify,
    BuiltInTool::PlanRead,
    BuiltInTool::PlanEdit,
    BuiltInTool::PlanCompact,
    BuiltInTool::FileGrant,
    BuiltInTool::ContractRead,
    BuiltInTool::ContractPublish,
    BuiltInTool::LeaseManage,
    BuiltInTool::LaneVerify,
    BuiltInTool::ReviewSubmit,
    BuiltInTool::FindingTriage,
    BuiltInTool::FindingUpdate,
    BuiltInTool::LaneComplete,
    BuiltInTool::PrManage,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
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

pub fn builtin_tool_for_name(name: &str) -> Option<BuiltInTool> {
    let suffix = name.strip_prefix(MCP_TOOL_PREFIX)?;
    ALL_BUILTIN_TOOLS
        .iter()
        .copied()
        .find(|tool| tool.name() == suffix)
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
    let prefix = crate::harness::ROLE_CONFIG_META_PREFIX;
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

fn receipt_to_json(receipt: &v1::Receipt) -> (Value, bool) {
    let phase_enum = receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok());
    let phase = match phase_enum {
        Some(v1::ReceiptPhase::Accepted) => "accepted",
        Some(v1::ReceiptPhase::Completed) => "completed",
        Some(v1::ReceiptPhase::Rejected) => "rejected",
        Some(v1::ReceiptPhase::Failed) => "failed",
        None => "unknown",
    };
    let is_error = matches!(
        phase_enum,
        Some(v1::ReceiptPhase::Rejected | v1::ReceiptPhase::Failed)
    );
    let issue = receipt.issue.as_ref().map(|iss| {
        let code = iss
            .code
            .and_then(|raw| v1::IssueCode::try_from(raw).ok())
            .map(|c| c.as_str_name())
            .unwrap_or("ISSUE_CODE_UNKNOWN");
        json!({
            "code": code,
            "current_revision": iss.current_revision,
            "winner": iss.winner.as_ref().map(JsonRef::from),
            "blockers": iss.blockers.as_ref().map(JsonRef::from),
            "blocker_count": iss.blocker_count,
        })
    });
    let value = json!({
        "client_request_id": receipt.client_request_id,
        "phase": phase,
        "revision": receipt.revision,
        "committed_cursor": receipt.committed_at.as_ref().map(|c| c.cursor),
        "result": receipt.result.as_ref().map(JsonRef::from),
        "issue": issue,
    });
    (value, is_error)
}

fn agent_state_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::AgentState::try_from(v).ok()) {
        Some(v1::AgentState::Running) => "running",
        Some(v1::AgentState::Waiting) => "waiting",
        Some(v1::AgentState::NeedsYou) => "needs_you",
        Some(v1::AgentState::Queued) => "queued",
        Some(v1::AgentState::Done) => "done",
        Some(v1::AgentState::Failed) => "failed",
        Some(v1::AgentState::Stopped) => "stopped",
        None => "unknown",
    }
}

fn node_kind_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::PlanNodeKind::try_from(v).ok()) {
        Some(v1::PlanNodeKind::Seam) => "seam",
        Some(v1::PlanNodeKind::Lane) => "lane",
        Some(v1::PlanNodeKind::Build) => "build",
        Some(v1::PlanNodeKind::Review) => "review",
        Some(v1::PlanNodeKind::Decision) => "decision",
        Some(v1::PlanNodeKind::Hotfix) => "hotfix",
        None => "unknown",
    }
}

fn verdict_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::Verdict::try_from(v).ok())
        .map(|v| match v {
            v1::Verdict::Approve => "approve",
            v1::Verdict::RequestChanges => "request_changes",
            v1::Verdict::Reject => "reject",
        })
}

fn severity_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::Severity::try_from(v).ok())
        .map(|v| match v {
            v1::Severity::P0 => "p0",
            v1::Severity::P1 => "p1",
            v1::Severity::P2 => "p2",
        })
}

fn follow_up_kind_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::FollowUpKind::try_from(v).ok())
        .map(|v| match v {
            v1::FollowUpKind::CorrectnessEdge => "correctness_edge",
            v1::FollowUpKind::TestGap => "test_gap",
            v1::FollowUpKind::Invariant => "invariant",
            v1::FollowUpKind::Cleanup => "cleanup",
        })
}

fn finding_state_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::FindingState::try_from(v).ok())
        .map(|v| match v {
            v1::FindingState::Open => "open",
            v1::FindingState::Assigned => "assigned",
            v1::FindingState::Resolved => "resolved",
            v1::FindingState::Deferred => "deferred",
        })
}

fn disposition_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::TriageDisposition::try_from(v).ok())
        .map(|v| match v {
            v1::TriageDisposition::FixNow => "fix_now",
            v1::TriageDisposition::BoundLane => "bound_lane",
            v1::TriageDisposition::Deferred => "deferred",
            v1::TriageDisposition::HotfixSpawned => "hotfix_spawned",
        })
}

fn check_status_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::CheckStatus::try_from(v).ok()) {
        Some(v1::CheckStatus::Pending) => "pending",
        Some(v1::CheckStatus::Running) => "running",
        Some(v1::CheckStatus::Success) => "success",
        Some(v1::CheckStatus::Failure) => "failure",
        Some(v1::CheckStatus::Skipped) => "skipped",
        Some(v1::CheckStatus::Cancelled) => "cancelled",
        None => "unknown",
    }
}

fn merge_queue_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::MergeQueueState::try_from(v).ok()) {
        Some(v1::MergeQueueState::NotQueued) => "not_queued",
        Some(v1::MergeQueueState::Queued) => "queued",
        Some(v1::MergeQueueState::Merging) => "merging",
        Some(v1::MergeQueueState::Merged) => "merged",
        Some(v1::MergeQueueState::Withdrawn) => "withdrawn",
        Some(v1::MergeQueueState::Failed) => "failed",
        None => "unknown",
    }
}

fn parse_todo_action(raw: &str) -> Result<v1::TodoAction, McpError> {
    match raw {
        "start" => Ok(v1::TodoAction::Start),
        "complete" => Ok(v1::TodoAction::Complete),
        "block" => Ok(v1::TodoAction::Block),
        "unblock" => Ok(v1::TodoAction::Unblock),
        "cancel" => Ok(v1::TodoAction::Cancel),
        "reopen" => Ok(v1::TodoAction::Reopen),
        other => Err(McpError::InvalidArgument(format!(
            "unknown todo action {other:?}"
        ))),
    }
}

fn parse_context_policy(raw: &str) -> Result<v1::ContextPolicy, McpError> {
    match raw {
        "keep" => Ok(v1::ContextPolicy::Keep),
        "compact" => Ok(v1::ContextPolicy::Compact),
        "fresh" => Ok(v1::ContextPolicy::Fresh),
        other => Err(McpError::InvalidArgument(format!(
            "unknown context_policy {other:?}"
        ))),
    }
}

fn parse_steer_method(raw: &str) -> Result<v1::SteerMethod, McpError> {
    match raw {
        "send_now" => Ok(v1::SteerMethod::SendNow),
        "safe_restart" => Ok(v1::SteerMethod::SafeRestart),
        other => Err(McpError::InvalidArgument(format!(
            "unknown steer_method {other:?}"
        ))),
    }
}

fn parse_watcher_action(raw: &str) -> Result<v1::WatcherAction, McpError> {
    match raw {
        "enable" => Ok(v1::WatcherAction::Enable),
        "disable" => Ok(v1::WatcherAction::Disable),
        "remove" => Ok(v1::WatcherAction::Remove),
        other => Err(McpError::InvalidArgument(format!(
            "unknown watcher action {other:?}"
        ))),
    }
}

fn parse_delta_decision(raw: &str) -> Result<v1::DeltaDecision, McpError> {
    match raw {
        "approve" => Ok(v1::DeltaDecision::Approve),
        "reject" => Ok(v1::DeltaDecision::Reject),
        other => Err(McpError::InvalidArgument(format!(
            "unknown delta decision {other:?}"
        ))),
    }
}

fn parse_verdict(raw: &str) -> Result<v1::Verdict, McpError> {
    match raw {
        "approve" => Ok(v1::Verdict::Approve),
        "request_changes" => Ok(v1::Verdict::RequestChanges),
        "reject" => Ok(v1::Verdict::Reject),
        other => Err(McpError::InvalidArgument(format!(
            "unknown verdict {other:?}"
        ))),
    }
}

fn parse_severity(raw: &str) -> Result<v1::Severity, McpError> {
    match raw {
        "p0" => Ok(v1::Severity::P0),
        "p1" => Ok(v1::Severity::P1),
        "p2" => Ok(v1::Severity::P2),
        other => Err(McpError::InvalidArgument(format!(
            "unknown severity {other:?}"
        ))),
    }
}

fn parse_follow_up_kind(raw: &str) -> Result<v1::FollowUpKind, McpError> {
    match raw {
        "correctness_edge" => Ok(v1::FollowUpKind::CorrectnessEdge),
        "test_gap" => Ok(v1::FollowUpKind::TestGap),
        "invariant" => Ok(v1::FollowUpKind::Invariant),
        "cleanup" => Ok(v1::FollowUpKind::Cleanup),
        other => Err(McpError::InvalidArgument(format!(
            "unknown follow_up kind {other:?}"
        ))),
    }
}

fn parse_triage_disposition(raw: &str) -> Result<v1::TriageDisposition, McpError> {
    match raw {
        "fix_now" => Ok(v1::TriageDisposition::FixNow),
        "bound_lane" => Ok(v1::TriageDisposition::BoundLane),
        "deferred" => Ok(v1::TriageDisposition::Deferred),
        "hotfix_spawned" => Ok(v1::TriageDisposition::HotfixSpawned),
        other => Err(McpError::InvalidArgument(format!(
            "unknown disposition {other:?}"
        ))),
    }
}

fn parse_finding_state(raw: &str) -> Result<v1::FindingState, McpError> {
    match raw {
        "open" => Ok(v1::FindingState::Open),
        "assigned" => Ok(v1::FindingState::Assigned),
        "resolved" => Ok(v1::FindingState::Resolved),
        "deferred" => Ok(v1::FindingState::Deferred),
        other => Err(McpError::InvalidArgument(format!(
            "unknown finding state {other:?}"
        ))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageCheckInput {
    check_id: String,
    ordinal: u64,
    name: String,
    expected_kind: String,
    required: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageManifestInput {
    stage_id: String,
    parent_stage_id: Option<String>,
    ordinal: u64,
    name: String,
    checks: Vec<StageCheckInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactSelectionInput {
    node_id: String,
    expected_revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockingFindingInput {
    severity: String,
    summary: String,
    affected_node_id: String,
    evidence_ref: Option<JsonRef>,
    code_kind: Option<String>,
    anchors: Option<Vec<String>>,
    silent_false_pass: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FollowUpInput {
    kind: String,
    summary: String,
    affected_node_id: String,
    evidence_ref: Option<JsonRef>,
    code_kind: Option<String>,
    anchors: Option<Vec<String>>,
    silent_false_pass: Option<bool>,
}

fn parse_stage_manifest(raw: &Value) -> Result<Vec<v1::StageManifestEntry>, McpError> {
    let entries: Vec<StageManifestInput> = serde_json::from_value(raw.clone())
        .map_err(|err| McpError::InvalidArgument(format!("invalid stages manifest: {err}")))?;
    let mut seen_ids = BTreeSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.into_iter().enumerate() {
        if entry.stage_id.is_empty() || entry.name.trim().is_empty() {
            return Err(McpError::InvalidArgument(
                "each stage requires non-empty stage_id and name".into(),
            ));
        }
        if !seen_ids.insert(entry.stage_id.clone()) {
            return Err(McpError::InvalidArgument(format!(
                "duplicate stage_id {:?}",
                entry.stage_id
            )));
        }
        if entry.ordinal != idx as u64 {
            return Err(McpError::InvalidArgument(
                "stage ordinals must be contiguous starting at 0".into(),
            ));
        }
        if entry.checks.is_empty() {
            return Err(McpError::InvalidArgument(format!(
                "stage {:?} requires at least one check",
                entry.stage_id
            )));
        }
        let mut checks = Vec::with_capacity(entry.checks.len());
        for check in entry.checks {
            if check.check_id.is_empty()
                || check.name.trim().is_empty()
                || check.expected_kind.trim().is_empty()
            {
                return Err(McpError::InvalidArgument(
                    "stage check requires check_id, name, and expected_kind".into(),
                ));
            }
            checks.push(v1::StageCheckSpec {
                check_id: check.check_id,
                ordinal: check.ordinal,
                name: check.name,
                expected_kind: check.expected_kind,
                required: check.required,
            });
        }
        out.push(v1::StageManifestEntry {
            stage_id: entry.stage_id,
            parent_stage_id: entry.parent_stage_id,
            ordinal: entry.ordinal,
            name: entry.name,
            checks,
        });
    }
    for entry in &out {
        if let Some(parent) = entry.parent_stage_id.as_deref()
            && !parent.is_empty()
            && !seen_ids.contains(parent)
        {
            return Err(McpError::InvalidArgument(format!(
                "stage {:?} references unknown parent_stage_id {:?}",
                entry.stage_id, parent
            )));
        }
    }
    Ok(out)
}

fn serialize_agent(agent: &v1::Agent, depth: Option<u32>) -> Value {
    json!({
        "agent_id": ref_id(&agent.r#ref),
        "revision": agent.r#ref.as_ref().map(|r| r.revision).unwrap_or(0),
        "parent_id": agent.parent_id,
        "thread_id": agent.thread_id,
        "title": agent.title,
        "role_key": agent.role_key,
        "state": agent_state_label(agent.state),
        "wave_id": agent.wave_id,
        "child_count": agent.child_count,
        "execution_environment_id": agent.execution_environment_id,
        "depth": depth,
    })
}

fn serialize_node(state: &DaemonState, node: &v1::PlanNode) -> Value {
    let meta = state.internal.nodes.get(&node.id);
    json!({
        "node_id": node.id,
        "revision": node.revision,
        "kind": node_kind_label(node.kind),
        "structural_revision": node.structural_revision,
        "review_generation": node.review_generation,
        "evidence_revision": node.evidence_revision,
        "ownership_version": node.ownership_version,
        "owner": node.owner,
        "title": node.title,
        "reviewed_sha": node.reviewed_sha,
        "verdict": verdict_label(node.verdict),
        "review_count": node.review_count,
        "review_slot_id": node.review_slot_id,
        "requires_pr": node.requires_pr,
        "done": meta.is_some_and(|m| m.done),
        "running": meta.is_some_and(|m| m.running),
        "repo_id": meta.map(|m| m.repo_id.as_str()).unwrap_or_default(),
    })
}

fn serialize_finding(finding: &v1::Finding) -> Value {
    json!({
        "finding_id": ref_id(&finding.r#ref),
        "revision": finding.r#ref.as_ref().map(|r| r.revision).unwrap_or(0),
        "lane_id": finding.lane_id,
        "source_lane_id": finding.source_lane_id,
        "review_id": finding.review_id,
        "reviewed_sha": finding.reviewed_sha,
        "kind": follow_up_kind_label(finding.kind),
        "severity": severity_label(finding.severity),
        "state": finding_state_label(finding.state),
        "disposition": disposition_label(finding.disposition),
        "summary": finding.summary,
        "actor_id": finding.actor_id,
        "reason": finding.reason,
        "revisit_when": finding.revisit_when,
        "evidence_ref": finding.evidence_ref.as_ref().map(JsonRef::from),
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
mod narrowing_tests {
    use super::*;

    fn surface(entries: Option<&[&str]>) -> RoleSurface {
        RoleSurface {
            allowed_builtin_tools: entries
                .map(|entries| entries.iter().map(|entry| (*entry).to_owned()).collect()),
            custom_roles: Vec::new(),
        }
    }

    fn action_enum(tool: &ToolDefinition) -> Vec<String> {
        tool.input_schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .map(|value| value.as_str().expect("string").to_owned())
            .collect()
    }

    #[test]
    fn plan_read_grant_lists_reads_and_denies_run_ready() {
        let narrowed = surface(Some(&["plan_read"]));
        let tools = project_tools_for_role(CanonicalRole::Lead, &narrowed);
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["akort.plan_manage", "akort.scope_manage"]);
        let plan = action_enum(&tools[0]);
        assert!(plan.contains(&"list_nodes".to_owned()));
        assert!(plan.contains(&"lane_inspect".to_owned()));
        for write in ["edit_node", "run_ready", "review_delta", "compact_plan"] {
            assert!(!plan.contains(&write.to_owned()), "{write}");
        }
        assert_eq!(action_enum(&tools[1]), ["get", "check_criteria"]);

        let lead = Some((CanonicalRole::Lead, &narrowed));
        let denied = authorize_call(lead, McpTool::PlanManage, Some("run_ready"))
            .expect_err("run_ready is narrowed away");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
        assert_eq!(
            authorize_call(lead, McpTool::PlanManage, Some("list_nodes")).expect("read stays"),
            Access::Subtree
        );
        assert!(
            authorize_call(lead, McpTool::PlanManage, None).is_err(),
            "a missing action cannot ride a capability grant"
        );
        assert!(
            authorize_call(lead, McpTool::Implement, None).is_err(),
            "tools wholly outside the grant are denied"
        );
    }

    #[test]
    fn no_override_leaves_the_surface_unchanged() {
        let every_capability: Vec<_> = BuiltInTool::ALL.iter().map(|cap| cap.name()).collect();
        for role in CanonicalRole::ALL {
            let baseline: Vec<_> = catalog::tools_for_role(role)
                .iter()
                .map(|&(tool, access)| tool_definition(tool, access))
                .collect();
            assert_eq!(
                project_tools_for_role(role, &surface(None)),
                baseline,
                "{}",
                role.as_str()
            );
            let granted = project_tools_for_role(role, &surface(Some(&every_capability)));
            let ungated = baseline.iter().filter(|tool| {
                !matches!(
                    tool.name.as_str(),
                    "akort.docs"
                        | "akort.browser"
                        | "akort.schedule_task"
                        | "akort.list_scheduled_tasks"
                        | "akort.delete_scheduled_task"
                )
            });
            assert!(
                granted.iter().eq(ungated),
                "{} keeps everything but the capability-less docs/browser/schedule tools",
                role.as_str()
            );
        }
    }

    #[test]
    fn action_capabilities_stay_inside_the_catalog_row() {
        for role in CanonicalRole::ALL {
            for &(tool, access) in catalog::tools_for_role(role) {
                let row = catalog::capabilities(tool, access);
                let actions = schema::allowed_actions(tool, access)
                    .map(|actions| actions.iter().copied().map(Some).collect())
                    .unwrap_or_else(|| vec![None]);
                for action in actions {
                    match catalog::action_capability(tool, action) {
                        Some(cap) => assert!(
                            row.contains(&cap),
                            "{} {} {action:?} needs {}",
                            role.as_str(),
                            tool.name(),
                            cap.name()
                        ),
                        None => assert!(
                            matches!(
                                tool,
                                McpTool::Docs
                                    | McpTool::Browser
                                    | McpTool::ScheduleTask
                                    | McpTool::ListScheduledTasks
                                    | McpTool::DeleteScheduledTask
                            ),
                            "{} {} {action:?} has no capability",
                            role.as_str(),
                            tool.name()
                        ),
                    }
                }
            }
        }
    }

    #[test]
    fn capability_less_docs_survives_only_unnarrowed() {
        let implementer = project_tools_for_role(CanonicalRole::Implementer, &surface(None));
        assert!(implementer.iter().any(|tool| tool.name == "akort.docs"));
        let narrowed =
            project_tools_for_role(CanonicalRole::Implementer, &surface(Some(&["plan_read"])));
        assert!(narrowed.iter().all(|tool| tool.name != "akort.docs"));
    }
}
