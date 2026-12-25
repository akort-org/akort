pub mod session_store;

// Paths that moved files still name; the modules of these names live in higher crates.
pub(crate) mod pool {
    pub(crate) use crate::usage_record::usage_event_id;
    pub(crate) use akort_daemon_kernel::session::{
        QuotaWindowSample, SessionBinding, SessionKey, SessionLaunch, new_bind_token,
    };
    pub(crate) use akort_provider_types::launch::{
        HandoffReplay, ReplayMessage, ReplayRole, TurnAttempt,
    };
}
pub(crate) mod restart {
    pub(crate) use crate::restart_keys::{
        release_attempt_in_tx, retry_index, retry_key, seed_in_flight,
    };
}
pub(crate) mod settle {
    pub(crate) use crate::turns::{
        OutageClose, accept_attempt_in_tx, clear_attempt_in_tx, record_usage_in_tx,
    };
}

use akort_proto::v1;
use akort_proto::v1::event::Change;
use akort_proto::v1::{CapabilitySupport, HarnessConnection, IssueCode};
use rusqlite::OptionalExtension;
use tonic::Status;

use crate::Io;
use crate::authz::CanonicalRole;
use crate::clock::ts;
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::mcp::pool::{ConfigFieldError, ExternalMcpServerConfig, MCP_SERVER_CONFIG_META_PREFIX};
use crate::mcp::preamble::MAX_SECTION_BYTES;
use crate::mcp::tools::{MCP_TOOL_PREFIX, builtin_tool_for_name};
use crate::mission::{bump, enum_field, meta, required, revision, target};
use crate::staging::STAGED_BATCH_KIND;
use crate::state::{CapabilityRow, DaemonState, Entity};
use crate::storage::{Accepted, Decision, Tx, read_meta, set_meta};

pub use crate::mcp_config::MCP_SERVER_GENERATION_META_PREFIX;
pub use crate::outbox::{McpServerDrainAction, McpServerDrainEvent, OUTBOX_KIND_MCP_SERVER_DRAIN};
pub use crate::providers::types::descriptor::{
    AdapterDescriptor, AdapterFamily, CAPABILITY_KEYS, CUSTOM_ACP, UNUSABLE_RETRY_AFTER_MS,
    classify, describe,
};
pub use crate::role_config::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride};
pub use crate::session::{ProviderSignal, QuotaWindowKind};
pub use akort_daemon_workspace::harness::workspace;

#[doc(hidden)]
pub fn new_harness(
    tx: &Tx,
    harness_key: &str,
    label: &str,
    adapter_key: &str,
    connection: HarnessConnection,
) -> v1::Harness {
    v1::Harness {
        r#ref: Some(tx.make_ref("harnesses", harness_key, 1)),
        harness_key: harness_key.to_owned(),
        label: label.to_owned(),
        adapter_key: adapter_key.to_owned(),
        connection: Some(connection as i32),
        handshake_verified: false,
        permission_reviewed: false,
        model_count: 0,
        account_count: 0,
    }
}

#[doc(hidden)]
pub fn register_harness(tx: &mut Tx, request: &v1::RegisterHarnessRequest) -> Decision {
    let config = request.config_ref.clone().ok_or_else(invalid)?;
    if config.id.is_empty() || config.kind.is_empty() {
        return Err(invalid());
    }
    if tx.get::<v1::Harness>(&config.id).is_some() {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let label = describe(&tx.state().providers, &config.kind).label;
    let harness = new_harness(
        tx,
        &config.id,
        &format!("{label} · {}", config.id),
        &config.kind,
        HarnessConnection::Available,
    );
    let result = harness.r#ref.clone();
    tx.put(harness);
    project_capabilities(tx, &config.id);
    Ok(Accepted::completed(1, result))
}

#[doc(hidden)]
pub fn complete_handshake(
    tx: &mut Tx,
    harness_key: &str,
    verified: bool,
    permissions_reviewed: bool,
) -> Result<v1::Harness, crate::error::Rejection> {
    let mut harness = tx
        .get::<v1::Harness>(harness_key)
        .cloned()
        .ok_or_else(not_found)?;
    harness.handshake_verified = verified;
    harness.permission_reviewed = permissions_reviewed;
    if describe(&tx.state().providers, &harness.adapter_key).family == AdapterFamily::CustomAcp
        && verified
        && permissions_reviewed
    {
        harness.connection = Some(HarnessConnection::Connected as i32);
    }
    bump(&mut harness.r#ref);
    tx.put(harness.clone());
    project_capabilities(tx, harness_key);
    Ok(harness)
}

#[doc(hidden)]
pub fn discover_models(tx: &mut Tx, request: &v1::DiscoverModelsRequest) -> Decision {
    let harness_key = required(target(&request.meta)?.entity_id.as_ref())?;
    let harness = tx
        .get::<v1::Harness>(&harness_key)
        .cloned()
        .ok_or_else(not_found)?;
    tx.enqueue(
        format!(
            "discover:{harness_key}:{}",
            tx.request_id.unwrap_or_default()
        ),
        "discover_models",
        ("harnesses", &harness_key),
        Vec::new(),
    );
    Ok(Accepted::intent(
        crate::mission::revision(&harness.r#ref),
        harness.r#ref,
    ))
}

fn harness_effective(harness: &v1::Harness, family: AdapterFamily) -> Result<(), &'static str> {
    let connection = harness
        .connection
        .and_then(|raw| HarnessConnection::try_from(raw).ok());
    if connection != Some(HarnessConnection::Connected) {
        return Err("harness_not_connected");
    }
    match family {
        AdapterFamily::CustomAcp if !harness.handshake_verified => Err("acp_handshake_pending"),
        AdapterFamily::CustomAcp if !harness.permission_reviewed => {
            Err("acp_permission_review_pending")
        }
        AdapterFamily::LocalOpenAiCompatible if !harness.handshake_verified => {
            Err("local_discovery_pending")
        }
        _ => Ok(()),
    }
}

pub fn effective_capabilities(
    state: &DaemonState,
    harness_key: &str,
    model_key: &str,
) -> Vec<v1::Capability> {
    let Some(harness) = state.get::<v1::Harness>(harness_key) else {
        return Vec::new();
    };
    let adapter = describe(&state.providers, &harness.adapter_key);
    let model_known = model_key.is_empty()
        || state
            .tables
            .models
            .values()
            .any(|model| model.harness_key == harness_key && model.model_key == model_key);
    let gate = harness_effective(harness, adapter.family).and(if model_known {
        Ok(())
    } else {
        Err("model_not_discovered")
    });
    CAPABILITY_KEYS
        .iter()
        .zip(adapter.capabilities)
        .map(|(key, support)| {
            let (support, reason) = match gate {
                Ok(()) => (
                    support,
                    if *key == "low_memory" {
                        adapter.note(key).to_owned()
                    } else {
                        String::new()
                    },
                ),
                Err(reason) => (CapabilitySupport::Unavailable, reason.to_owned()),
            };
            v1::Capability {
                key: (*key).to_owned(),
                support: Some(support as i32),
                reason,
                effective_at: None,
                revision: crate::mission::revision(&harness.r#ref),
            }
        })
        .collect()
}

/// The `SetMcpServer` config policy; admission and decide both run it, so neither can drift.
fn typed_mcp_config(
    request: &v1::SetMcpServerRequest,
) -> Result<Option<ExternalMcpServerConfig>, ConfigFieldError> {
    use v1::McpServerAction as A;
    if request
        .config_ref
        .as_ref()
        .is_some_and(|r| r.kind == STAGED_BATCH_KIND)
    {
        return Err(ConfigFieldError {
            field: "config_ref".into(),
            reason: "MCP server config is not accepted as a staged batch; send it in the typed `config` field",
            unsupported: false,
        });
    }
    let wants_config = match request.action.and_then(|raw| A::try_from(raw).ok()) {
        Some(A::Add | A::Update) => Some(true),
        Some(A::Enable | A::Disable | A::Remove) => Some(false),
        None => None,
    };
    let shape_error = |reason| ConfigFieldError {
        field: "config".into(),
        reason,
        unsupported: false,
    };
    match (request.config.is_some(), wants_config) {
        (false, Some(true)) => return Err(shape_error("is required for ADD and UPDATE")),
        (true, Some(false)) => return Err(shape_error("is only accepted with ADD and UPDATE")),
        _ => {}
    }
    request
        .config
        .as_ref()
        .map(ExternalMcpServerConfig::from_proto)
        .transpose()
}

/// Fresh-mutation check: a rejected config never reaches the ledger, and the status names the field, never the value.
#[doc(hidden)]
pub fn admit_set_mcp_server(request: &v1::SetMcpServerRequest) -> Result<(), Status> {
    typed_mcp_config(request).map(drop).map_err(|err| {
        tracing::warn!(field = %err.field, reason = err.reason, "SetMcpServer config rejected");
        if err.unsupported {
            Status::unimplemented(err.to_string())
        } else {
            Status::invalid_argument(err.to_string())
        }
    })
}

#[doc(hidden)]
pub fn set_mcp_server(tx: &mut Tx, request: &v1::SetMcpServerRequest) -> Decision {
    use v1::McpServerAction as A;
    let action: A = enum_field("action", request.action)?;
    let config = typed_mcp_config(request).map_err(|err| {
        let code = if err.unsupported {
            IssueCode::Unsupported
        } else {
            IssueCode::InvalidArgument
        };
        issue(code).with_blockers(v1::Ref {
            kind: "invalid_field".into(),
            id: err.field,
            ..Default::default()
        })
    })?;
    let key = target(&request.meta)
        .ok()
        .and_then(|t| t.entity_id.as_deref())
        .filter(|id| !id.is_empty())
        .or_else(|| {
            request
                .config_ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
        })
        .ok_or_else(invalid)?
        .to_owned();
    let config_meta_key = format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}");
    let generation_meta_key = format!("{MCP_SERVER_GENERATION_META_PREFIX}{key}");
    let commit_config = |tx: &mut Tx,
                         rev: u64|
     -> Result<(String, v1::Ref), crate::error::Rejection> {
        let parsed = config.as_ref().ok_or_else(invalid)?;
        let encoded = serde_json::to_string(parsed).map_err(|_| invalid())?;
        set_meta(tx.sql, &config_meta_key, &encoded).map_err(|_| issue(IssueCode::Unsupported))?;
        Ok((
            parsed.transport_key().to_owned(),
            tx.make_ref("mcp_server_config", &key, rev),
        ))
    };
    match action {
        A::Add => {
            crate::mcp::pool::validate_external_segment("server_key", &key)
                .map_err(|_| invalid())?;
            if tx.get::<v1::McpServer>(&key).is_some() {
                return Err(issue(IssueCode::RevisionConflict));
            }
            let generation_floor = read_meta(tx.sql, &generation_meta_key)
                .map_err(|_| issue(IssueCode::Unsupported))?
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0);
            let (transport_key, config_ref) = commit_config(tx, generation_floor + 1)?;
            crate::mcp::presets::record_builtin_preset_owner_action(tx.sql, &key, false)
                .map_err(|_| issue(IssueCode::Unsupported))?;
            let server = v1::McpServer {
                r#ref: Some(tx.make_ref("mcp_servers", &key, generation_floor + 1)),
                server_key: key.clone(),
                label: key,
                transport_key,
                state: Some(v1::McpServerState::Enabled as i32),
                tool_count: 0,
                config_ref: Some(config_ref),
            };
            let result = server.r#ref.clone();
            tx.put(server);
            Ok(Accepted::completed(generation_floor + 1, result))
        }
        A::Update => {
            let mut server = tx
                .get::<v1::McpServer>(&key)
                .cloned()
                .ok_or_else(not_found)?;
            let (transport_key, config_ref) = commit_config(tx, revision(&server.r#ref) + 1)?;
            crate::mcp::presets::record_builtin_preset_owner_action(tx.sql, &key, false)
                .map_err(|_| issue(IssueCode::Unsupported))?;
            server.transport_key = transport_key;
            server.config_ref = Some(config_ref);
            let rev = bump(&mut server.r#ref);
            let result = server.r#ref.clone();
            tx.put(server);
            Ok(Accepted::completed(rev, result))
        }
        A::Enable | A::Disable => {
            let mut server = tx
                .get::<v1::McpServer>(&key)
                .cloned()
                .ok_or_else(not_found)?;
            server.state = Some(if action == A::Enable {
                v1::McpServerState::Enabled
            } else {
                v1::McpServerState::Disabled
            } as i32);
            let rev = bump(&mut server.r#ref);
            let result = server.r#ref.clone();
            tx.put(server);
            crate::mcp::presets::record_builtin_preset_owner_action(tx.sql, &key, false)
                .map_err(|_| issue(IssueCode::Unsupported))?;
            if action == A::Disable {
                close_unreadable_mcp_drains_for_server(tx, &key)?;
                let event = McpServerDrainEvent {
                    server_key: key.clone(),
                    action: McpServerDrainAction::Disable,
                    revision: rev,
                };
                tx.enqueue(
                    format!("mcp_drain:{key}:{rev}"),
                    OUTBOX_KIND_MCP_SERVER_DRAIN,
                    ("mcp_servers", &key),
                    serde_json::to_vec(&event).unwrap_or_default(),
                );
            }
            Ok(Accepted::completed(rev, result))
        }
        A::Remove => {
            let removed = tx.remove::<v1::McpServer>(&key).ok_or_else(not_found)?;
            let rev = revision(&removed.r#ref) + 1;
            tx.sql
                .execute(
                    "DELETE FROM meta WHERE key = ?1",
                    rusqlite::params![config_meta_key],
                )
                .map_err(|_| issue(IssueCode::Unsupported))?;
            set_meta(tx.sql, &generation_meta_key, &rev.to_string())
                .map_err(|_| issue(IssueCode::Unsupported))?;
            crate::mcp::presets::record_builtin_preset_owner_action(tx.sql, &key, true)
                .map_err(|_| issue(IssueCode::Unsupported))?;
            close_unreadable_mcp_drains_for_server(tx, &key)?;
            let event = McpServerDrainEvent {
                server_key: key.clone(),
                action: McpServerDrainAction::Remove,
                revision: rev,
            };
            tx.enqueue(
                format!("mcp_drain:{key}:{rev}"),
                OUTBOX_KIND_MCP_SERVER_DRAIN,
                ("mcp_servers", &key),
                serde_json::to_vec(&event).unwrap_or_default(),
            );
            Ok(Accepted::completed(
                rev,
                Some(tx.make_ref("mcp_servers", &key, 0)),
            ))
        }
    }
}

#[doc(hidden)]
pub fn mcp_server_key_changed(change: &Change) -> Option<&str> {
    match change {
        Change::Invalidated(r) | Change::Deleted(r) if r.kind == v1::McpServer::KIND => Some(&r.id),
        _ => None,
    }
}

#[doc(hidden)]
pub fn is_readable_mcp_drain(payload: Option<&[u8]>) -> bool {
    payload.is_some_and(|bytes| serde_json::from_slice::<McpServerDrainEvent>(bytes).is_ok())
}

fn close_unreadable_mcp_drains_for_server(
    tx: &mut Tx,
    server_key: &str,
) -> Result<usize, crate::error::Rejection> {
    let rows: Vec<(String, Option<Vec<u8>>)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, payload FROM outbox
                 WHERE kind = ?1 AND target_kind = 'mcp_servers' AND target_id = ?2 AND state != 'done'",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map(
                rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN, server_key],
                |row| Ok((row.get(0)?, crate::storage::blob_payload(row, 1)?)),
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    let mut closed = 0;
    for (intent_key, payload) in rows {
        if is_readable_mcp_drain(payload.as_deref()) {
            continue;
        }
        tx.sql
            .execute(
                "UPDATE outbox SET state = 'done'
                 WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
                rusqlite::params![intent_key, OUTBOX_KIND_MCP_SERVER_DRAIN],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        tx.internal().uncertain_outbox_intents.remove(&intent_key);
        tracing::warn!(%intent_key, %server_key, "closed superseded unreadable mcp drain row");
        closed += 1;
    }
    Ok(closed)
}

/// Explicitly closes one unreadable `mcp_server_drain` row in `tx`; readable rows are never touched.
pub fn close_unreadable_mcp_drain_in_tx(
    tx: &mut Tx,
    intent_key: &str,
) -> Result<bool, crate::error::Rejection> {
    let payload: Option<Option<Vec<u8>>> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox
             WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
            rusqlite::params![intent_key, OUTBOX_KIND_MCP_SERVER_DRAIN],
            |row| crate::storage::blob_payload(row, 0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let Some(payload) = payload else {
        return Ok(false);
    };
    if is_readable_mcp_drain(payload.as_deref()) {
        return Ok(false);
    }
    let updated = tx
        .sql
        .execute(
            "UPDATE outbox SET state = 'done'
             WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
            rusqlite::params![intent_key, OUTBOX_KIND_MCP_SERVER_DRAIN],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.internal().uncertain_outbox_intents.remove(intent_key);
    tracing::warn!(%intent_key, "explicitly closed an unreadable mcp drain row");
    Ok(updated > 0)
}

/// The validated custom-role base; canonical roles carry none, and `root` / `sub_coordinator` are never grantable.
fn custom_role_base(
    canonical: Option<CanonicalRole>,
    config: &RoleConfigOverride,
) -> Result<Option<CanonicalRole>, crate::error::Rejection> {
    let Some(raw) = config.base_role.as_deref() else {
        return Ok(None);
    };
    if canonical.is_some() || CanonicalRole::parse(raw).is_none() {
        return Err(invalid());
    }
    crate::authz::custom_roles::permitted_base(raw)
        .map(Some)
        .ok_or_else(|| issue(IssueCode::PermissionDenied))
}

/// Makes `custom_role_bases` match the role's current config: a base writes or updates the row, none removes it.
fn sync_custom_role_base(
    tx: &Tx,
    role_key: &str,
    base: Option<CanonicalRole>,
) -> Result<(), crate::error::Rejection> {
    let written = match base {
        Some(base) => tx.sql.execute(
            "INSERT INTO custom_role_bases (role_key, base_role, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (role_key) DO UPDATE SET base_role = excluded.base_role, updated_at = excluded.updated_at",
            rusqlite::params![role_key, base.as_str(), tx.now.to_rfc3339()],
        ),
        None => tx.sql.execute(
            "DELETE FROM custom_role_bases WHERE role_key = ?1",
            rusqlite::params![role_key],
        ),
    };
    written.map(drop).map_err(|_| issue(IssueCode::Unsupported))
}

#[doc(hidden)]
pub fn valid_identifier_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && !key
            .bytes()
            .any(|b| b <= 0x20 || matches!(b, b'/' | b'\\' | b':'))
}

fn default_role_label(role_key: &str) -> String {
    match CanonicalRole::parse(role_key) {
        Some(CanonicalRole::Root) => "Coordinator".to_owned(),
        Some(CanonicalRole::SubCoordinator) => "Sub-Coordinator".to_owned(),
        Some(CanonicalRole::Lead) => "Lead".to_owned(),
        Some(CanonicalRole::Implementer) => "Implementer".to_owned(),
        Some(CanonicalRole::HighReasoningImplementer) => "High Reasoning Implementer".to_owned(),
        Some(CanonicalRole::Fanout) => "Fanout".to_owned(),
        Some(CanonicalRole::Researcher) => "Researcher".to_owned(),
        Some(CanonicalRole::Reviewer) => "Reviewer".to_owned(),
        Some(CanonicalRole::SpecReviewer) => "Spec Reviewer".to_owned(),
        Some(CanonicalRole::Tester) => "Tester".to_owned(),
        Some(CanonicalRole::Watcher) => "Watcher".to_owned(),
        None => role_key.to_owned(),
    }
}

fn validate_role_override(
    canonical: Option<CanonicalRole>,
    config: &RoleConfigOverride,
) -> Result<(), crate::error::Rejection> {
    if let Some(label) = &config.label
        && (label.trim().is_empty() || label.len() > 128)
    {
        return Err(invalid());
    }
    if let Some(append) = &config.instruction_append {
        let section_bytes = 3 + "Role Override".len() + 1 + append.len();
        if section_bytes > MAX_SECTION_BYTES {
            return Err(invalid());
        }
    }
    if let Some(tools) = &config.allowed_builtin_tools {
        for raw_name in tools {
            let full_name = if raw_name.starts_with(MCP_TOOL_PREFIX) {
                raw_name.clone()
            } else {
                format!("{MCP_TOOL_PREFIX}{raw_name}")
            };
            let tool = builtin_tool_for_name(&full_name).ok_or_else(invalid)?;
            if let Some(role) = canonical
                && !role.has_tool(tool)
            {
                return Err(issue(IssueCode::PermissionDenied));
            }
        }
    }
    for server in config.allowed_external_mcp_servers.iter().flatten() {
        if !valid_identifier_key(server) {
            return Err(invalid());
        }
    }
    Ok(())
}

pub fn update_role(tx: &mut Tx, request: &v1::UpdateRoleRequest) -> Decision {
    let command_meta = meta(&request.meta)?;
    let tgt = target(&request.meta)?;
    let config_ref = request.config_ref.clone().ok_or_else(invalid)?;
    if config_ref.id.is_empty() {
        return Err(invalid());
    }
    let role_key = tgt
        .entity_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| {
            (config_ref.kind != STAGED_BATCH_KIND)
                .then_some(config_ref.id.as_str())
                .filter(|id| !id.is_empty())
        })
        .ok_or_else(invalid)?
        .to_owned();
    if !valid_identifier_key(&role_key) {
        return Err(invalid());
    }
    let canonical = CanonicalRole::parse(&role_key);
    let existing = tx.get::<v1::Role>(&role_key).cloned();
    // A new custom role is created only with the staged config that becomes its `role.config.<key>` row.
    if canonical.is_none() && existing.is_none() && config_ref.kind != STAGED_BATCH_KIND {
        return Err(invalid());
    }
    if let Some(ref current) = existing {
        let current_rev = revision(&current.r#ref);
        if command_meta.expected_revision > 0 && command_meta.expected_revision != current_rev {
            return Err(revision_conflict(current_rev));
        }
    }
    let override_cfg = if config_ref.kind == STAGED_BATCH_KIND {
        let bytes = crate::staging::read_sealed(tx, &config_ref, v1::StagePurpose::Config, tgt)?;
        let parsed: RoleConfigOverride = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        validate_role_override(canonical, &parsed)?;
        let base = custom_role_base(canonical, &parsed)?;
        if canonical.is_none() {
            sync_custom_role_base(tx, &role_key, base)?;
        }
        let meta_key = format!("{ROLE_CONFIG_META_PREFIX}{role_key}");
        let encoded = serde_json::to_string(&parsed).map_err(|_| invalid())?;
        set_meta(tx.sql, &meta_key, &encoded).map_err(|_| issue(IssueCode::Unsupported))?;
        Some(parsed)
    } else {
        None
    };

    let mut role = existing.unwrap_or_else(|| v1::Role {
        r#ref: Some(tx.make_ref("roles", &role_key, 0)),
        role_key: role_key.clone(),
        label: default_role_label(&role_key),
        config_ref: None,
    });
    if let Some(label) = override_cfg
        .as_ref()
        .and_then(|cfg| cfg.label.as_deref())
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        role.label = label.to_owned();
    }
    role.config_ref = Some(config_ref);
    let rev = bump(&mut role.r#ref);
    let result = role.r#ref.clone();
    tx.put(role);
    Ok(Accepted::completed(rev, result))
}

#[doc(hidden)]
pub fn project_capabilities(tx: &mut Tx, harness_key: &str) {
    if let Some(harness) = tx.get::<v1::Harness>(harness_key)
        && describe(&tx.state().providers, &harness.adapter_key).family == AdapterFamily::Generic
    {
        tracing::warn!(
            harness_key,
            adapter_key = %harness.adapter_key,
            "harness_adapter_unknown: no installed provider describes it, so its capabilities stay unknown"
        );
    }
    let models: Vec<String> = std::iter::once(String::new())
        .chain(
            tx.rows::<v1::Model>()
                .values()
                .filter(|model| model.harness_key == harness_key)
                .map(|model| model.model_key.clone()),
        )
        .collect();
    for model_key in models {
        for mut capability in effective_capabilities(tx.state(), harness_key, &model_key) {
            capability.effective_at = Some(ts(tx.now));
            let key = format!("{harness_key}|{model_key}|{}", capability.key);
            let unchanged = tx.get::<CapabilityRow>(&key).is_some_and(|row| {
                row.capability
                    .as_ref()
                    .map(|c| (c.support, &c.reason, c.revision))
                    == Some((capability.support, &capability.reason, capability.revision))
            });
            if !unchanged {
                tx.put(CapabilityRow {
                    key,
                    harness_key: harness_key.to_owned(),
                    model_key: model_key.clone(),
                    capability: Some(capability),
                });
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub model_key: String,
    pub label: String,
}

pub trait ModelDiscovery: Send + Sync {
    fn discover(
        &self,
        harness_key: &str,
        host_environment_id: &str,
    ) -> Io<'_, Result<Vec<DiscoveredModel>, v1::ProviderError>>;
}

pub struct StaticDiscovery(pub Vec<DiscoveredModel>);

impl ModelDiscovery for StaticDiscovery {
    fn discover(
        &self,
        _harness_key: &str,
        _host: &str,
    ) -> Io<'_, Result<Vec<DiscoveredModel>, v1::ProviderError>> {
        let models = self.0.clone();
        Box::pin(async move { Ok(models) })
    }
}

#[doc(hidden)]
pub fn install_models(
    tx: &mut Tx,
    harness_key: &str,
    host_environment_id: &str,
    models: &[DiscoveredModel],
) -> Result<v1::Harness, crate::error::Rejection> {
    let mut harness = tx
        .get::<v1::Harness>(harness_key)
        .cloned()
        .ok_or_else(not_found)?;
    for model in models {
        let id = format!("{harness_key}/{}", model.model_key);
        tx.put(v1::Model {
            r#ref: Some(tx.make_ref("models", &id, 1)),
            harness_key: harness_key.to_owned(),
            model_key: model.model_key.clone(),
            label: model.label.clone(),
            host_environment_id: host_environment_id.to_owned(),
            discovered_at: Some(ts(tx.now)),
        });
    }
    harness.model_count = tx
        .rows::<v1::Model>()
        .values()
        .filter(|model| model.harness_key == harness_key)
        .count() as u64;
    if describe(&tx.state().providers, &harness.adapter_key).family
        == AdapterFamily::LocalOpenAiCompatible
        && !models.is_empty()
    {
        harness.handshake_verified = true;
        harness.connection = Some(HarnessConnection::Connected as i32);
    }
    bump(&mut harness.r#ref);
    tx.put(harness.clone());
    project_capabilities(tx, harness_key);
    Ok(harness)
}

pub fn provider_error(signal: &ProviderSignal, route_ref: Option<v1::Ref>) -> v1::ProviderError {
    v1::ProviderError {
        class: Some(classify(signal) as i32),
        retry_after_ms: signal.retry_after_ms,
        resets_at: signal.resets_at.map(ts),
        route_ref,
        diagnostic_ref: None,
        reason_code: signal.reason_code.clone(),
    }
}

#[cfg(test)]
mod provider_tests;
