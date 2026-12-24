pub mod adapters;
pub mod agent_sockets;
pub mod hibernation;
pub mod memory;
pub mod outage;
pub mod pool;
pub mod restart;
pub mod runner;
pub mod session_store;
pub mod settle;
pub mod transcript;
pub mod workspace;

use std::collections::BTreeSet;
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use akort_proto::v1::{CapabilitySupport, ErrorClass, HarnessConnection, IssueCode};
use rusqlite::OptionalExtension;
use tokio::sync::broadcast::error::RecvError;
use tonic::Status;

use crate::Io;
use crate::authz::CanonicalRole;
use crate::clock::ts;
use crate::daemon::AkortDaemon;
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::mcp::ExternalMcpPool;
use crate::mcp::pool::{ConfigFieldError, ExternalMcpServerConfig, MCP_SERVER_CONFIG_META_PREFIX};
use crate::mcp::preamble::MAX_SECTION_BYTES;
use crate::mcp::tools::{MCP_TOOL_PREFIX, builtin_tool_for_name};
use crate::mission::{bump, enum_field, meta, required, revision, target};
use crate::staging::STAGED_BATCH_KIND;
use crate::state::{CapabilityRow, DaemonState, Entity};
use crate::storage::{Accepted, CommitBatch, Decision, Tx, read_meta, set_meta};

pub const CAPABILITY_KEYS: [&str; 9] = [
    "tools",
    "mcp",
    "images",
    "plan",
    "resume",
    "subagents",
    "effort",
    "cost",
    "low_memory",
];

pub const OUTBOX_KIND_MCP_SERVER_DRAIN: &str = "mcp_server_drain";
pub const ROLE_CONFIG_META_PREFIX: &str = "role.config.";
pub const MCP_SERVER_GENERATION_META_PREFIX: &str = "mcp_server_generation:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterFamily {
    NativeCli,
    LocalOpenAiCompatible,
    CustomAcp,
    Generic,
}

#[derive(Debug, Clone, Copy)]
pub struct AdapterDescriptor {
    pub adapter_key: &'static str,
    pub label: &'static str,
    pub family: AdapterFamily,
    pub capabilities: [CapabilitySupport; 9],
}

use CapabilitySupport::{Partial as P, Supported as S, Unavailable as U, Unknown as Q};

pub const LAUNCH_ADAPTERS: [AdapterDescriptor; 4] = [
    AdapterDescriptor {
        adapter_key: "claude",
        label: "Claude",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, S, S, S, S, S, S, U],
    },
    AdapterDescriptor {
        adapter_key: "antigravity",
        label: "Antigravity",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, S, S, P, S, S, P, S],
    },
    AdapterDescriptor {
        adapter_key: "opencode",
        label: "OpenCode",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, P, S, S, P, P, P, S],
    },
    AdapterDescriptor {
        adapter_key: "codex",
        label: "Codex",
        family: AdapterFamily::NativeCli,
        capabilities: [S, S, S, S, S, S, S, S, S],
    },
];

pub const LOCAL_V1: AdapterDescriptor = AdapterDescriptor {
    adapter_key: "local-v1",
    label: "Local /v1",
    family: AdapterFamily::LocalOpenAiCompatible,
    capabilities: [S, S, P, P, P, S, U, P, S],
};

pub const CUSTOM_ACP: AdapterDescriptor = AdapterDescriptor {
    adapter_key: "acp",
    label: "Custom ACP",
    family: AdapterFamily::CustomAcp,
    capabilities: [S, P, Q, P, P, Q, Q, Q, P],
};

pub fn descriptor(adapter_key: &str) -> AdapterDescriptor {
    LAUNCH_ADAPTERS
        .iter()
        .chain([&LOCAL_V1, &CUSTOM_ACP])
        .find(|d| d.adapter_key == adapter_key)
        .copied()
        .unwrap_or(AdapterDescriptor {
            adapter_key: "generic",
            label: "Adapter",
            family: AdapterFamily::Generic,
            capabilities: [Q; 9],
        })
}

fn low_memory_reason(adapter_key: &str) -> &'static str {
    match adapter_key {
        "claude" => {
            "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process."
        }
        "codex" => "Single shared codex app-server multiplexes concurrent threads in one process.",
        "opencode" => "Single shared opencode serve daemon serves unlimited concurrent sessions.",
        "antigravity" => "Single shared ACP server per account multiplexes concurrent sessions.",
        "local-v1" => {
            "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess)."
        }
        "acp" => "Depends on whether the custom ACP binary multiplexes sessions.",
        _ => "",
    }
}

pub(crate) fn new_harness(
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

pub(crate) fn register_harness(tx: &mut Tx, request: &v1::RegisterHarnessRequest) -> Decision {
    let config = request.config_ref.clone().ok_or_else(invalid)?;
    if config.id.is_empty() || config.kind.is_empty() {
        return Err(invalid());
    }
    if tx.get::<v1::Harness>(&config.id).is_some() {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let label = descriptor(&config.kind).label;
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

pub(crate) fn complete_handshake(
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
    if descriptor(&harness.adapter_key).family == AdapterFamily::CustomAcp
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

pub(crate) fn discover_models(tx: &mut Tx, request: &v1::DiscoverModelsRequest) -> Decision {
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

fn harness_effective(harness: &v1::Harness) -> Result<(), &'static str> {
    let connection = harness
        .connection
        .and_then(|raw| HarnessConnection::try_from(raw).ok());
    if connection != Some(HarnessConnection::Connected) {
        return Err("harness_not_connected");
    }
    match descriptor(&harness.adapter_key).family {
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
    let adapter = descriptor(&harness.adapter_key);
    let model_known = model_key.is_empty()
        || state
            .tables
            .models
            .values()
            .any(|model| model.harness_key == harness_key && model.model_key == model_key);
    let gate = harness_effective(harness).and(if model_known {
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
                        low_memory_reason(adapter.adapter_key).to_owned()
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerDrainAction {
    Disable,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpServerDrainEvent {
    pub server_key: String,
    pub action: McpServerDrainAction,
    pub revision: u64,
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
pub(crate) fn admit_set_mcp_server(request: &v1::SetMcpServerRequest) -> Result<(), Status> {
    typed_mcp_config(request).map(drop).map_err(|err| {
        tracing::warn!(field = %err.field, reason = err.reason, "SetMcpServer config rejected");
        if err.unsupported {
            Status::unimplemented(err.to_string())
        } else {
            Status::invalid_argument(err.to_string())
        }
    })
}

pub(crate) fn set_mcp_server(tx: &mut Tx, request: &v1::SetMcpServerRequest) -> Decision {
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

fn mcp_server_key_changed(change: &Change) -> Option<&str> {
    match change {
        Change::Invalidated(r) | Change::Deleted(r) if r.kind == v1::McpServer::KIND => Some(&r.id),
        _ => None,
    }
}

#[cfg(test)]
fn mcp_server_enabled(daemon: &AkortDaemon, server_key: &str) -> bool {
    committed_mcp_server(daemon, server_key).is_some_and(|(enabled, _)| enabled)
}

fn committed_mcp_server(daemon: &AkortDaemon, server_key: &str) -> Option<(bool, u64)> {
    daemon.read(|state| {
        state.get::<v1::McpServer>(server_key).map(|server| {
            (
                server.state == Some(v1::McpServerState::Enabled as i32),
                revision(&server.r#ref),
            )
        })
    })
}

fn is_readable_mcp_drain(payload: Option<&[u8]>) -> bool {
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

/// Drains any live worker for an unreadable `mcp_server_drain` row's `target_id` and then marks the row `done`.
/// Never closes a readable drain row.
pub async fn close_unreadable_mcp_drain(
    daemon: &Arc<AkortDaemon>,
    pool: &ExternalMcpPool,
    intent_key: &str,
) -> Result<bool, Status> {
    let key = intent_key.to_owned();
    let row: Option<(String, Option<Vec<u8>>)> = daemon
        .query_ledger(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT target_id, payload FROM outbox
                     WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
                    rusqlite::params![key, OUTBOX_KIND_MCP_SERVER_DRAIN],
                    |row| Ok((row.get(0)?, crate::storage::blob_payload(row, 1)?)),
                )
                .optional()?)
        })
        .await
        .map_err(|err| Status::internal(err.to_string()))?;
    let Some((server_key, payload)) = row else {
        return Ok(false);
    };
    if is_readable_mcp_drain(payload.as_deref()) {
        return Ok(false);
    }
    let through = match committed_mcp_server(daemon, &server_key) {
        // Never drain or fence the live enabled generation; always drain any strictly older coexisting workers.
        Some((true, committed)) => (committed > 0).then(|| committed - 1),
        Some((false, committed)) => Some(
            pool.pooled_generation(&server_key)
                .map_or(committed, |pooled| committed.max(pooled)),
        ),
        None => pool.pooled_generation(&server_key),
    };
    if let Some(through) = through {
        pool.drain_and_terminate(&server_key, through).await;
    }
    let key = intent_key.to_owned();
    daemon
        .host(move |tx| close_unreadable_mcp_drain_in_tx(tx, &key))
        .await
        .map_err(|err| Status::internal(err.to_string()))?
        .map_err(|rej| Status::failed_precondition(format!("{rej:?}")))
}

async fn pending_mcp_drain_intents(daemon: &AkortDaemon) -> Vec<(String, McpServerDrainEvent)> {
    let rows = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT intent_key, payload FROM outbox
                 WHERE kind = ?1 AND state = 'pending' ORDER BY created_cursor, intent_key",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        crate::storage::blob_payload(row, 1)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await;
    let rows = rows.unwrap_or_else(|err| {
        tracing::warn!("mcp server drain intents could not be read: {err}");
        Vec::new()
    });
    rows.into_iter()
        .filter_map(|(intent_key, payload)| {
            match payload.map(|bytes| serde_json::from_slice::<McpServerDrainEvent>(&bytes)) {
                Some(Ok(event)) => Some((intent_key, event)),
                decoded => {
                    tracing::warn!(
                        "mcp drain intent {intent_key} has an unreadable payload: {:?}",
                        decoded.map(|err| err.err())
                    );
                    None
                }
            }
        })
        .collect()
}

/// Drains each pending intent's own generation, then settles exactly that intent; a crash in between leaves it pending.
async fn drain_pending_mcp_intents(
    daemon: &Arc<AkortDaemon>,
    pool: &ExternalMcpPool,
    settled: &tokio::sync::watch::Sender<u64>,
) {
    for (intent_key, event) in pending_mcp_drain_intents(daemon).await {
        pool.drain_and_terminate(&event.server_key, event.revision)
            .await;
        let key = intent_key.clone();
        let done = daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "UPDATE outbox SET state = 'done'
                         WHERE kind = ?1 AND intent_key = ?2 AND state = 'pending'",
                        rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN, key],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await;
        match done {
            Ok(Ok(_)) => settled.send_modify(|count| *count += 1),
            _ => tracing::warn!(
                "mcp drain intent {intent_key} could not be settled; it stays pending"
            ),
        }
    }
}

/// Replays pending intents, then drains pooled servers whose committed row is gone or not enabled.
async fn resync_mcp_drain(
    daemon: &Arc<AkortDaemon>,
    pool: &ExternalMcpPool,
    settled: &tokio::sync::watch::Sender<u64>,
) {
    drain_pending_mcp_intents(daemon, pool, settled).await;
    let pooled: BTreeSet<String> = pool
        .registered_pool_keys()
        .into_iter()
        .chain(pool.active_pool_keys())
        .map(|key| key.server_key)
        .collect();
    for server_key in pooled {
        let Some(pooled_generation) = pool.pooled_generation(&server_key) else {
            continue;
        };
        let through = match committed_mcp_server(daemon, &server_key) {
            Some((true, _)) => continue,
            Some((false, committed)) => committed.max(pooled_generation),
            None => pooled_generation,
        };
        pool.drain_and_terminate(&server_key, through).await;
    }
}

/// The running drain consumer; `stop` signals it and joins, and it also exits on daemon shutdown.
pub struct McpDrainConsumer {
    stop_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    settled: tokio::sync::watch::Receiver<u64>,
}

impl McpDrainConsumer {
    /// Counts drain intents this consumer has settled.
    pub fn settled_intents(&self) -> tokio::sync::watch::Receiver<u64> {
        self.settled.clone()
    }

    pub async fn stop(self) {
        let _ = self.stop_tx.send(());
        if let Err(err) = self.task.await
            && err.is_panic()
        {
            tracing::error!("mcp drain consumer panicked: {err}");
        }
    }
}

/// Drains each committed `SetMcpServer` disable/remove intent by its generation; lag only costs a resync.
pub fn spawn_mcp_drain_consumer(
    daemon: Arc<AkortDaemon>,
    pool: Arc<ExternalMcpPool>,
) -> McpDrainConsumer {
    let mut events = crate::internal::store(&daemon).events.subscribe();
    let mut shutdown = crate::internal::shutdown_tx(&daemon).subscribe();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (settled_tx, settled) = tokio::sync::watch::channel(0u64);
    let task = tokio::spawn(async move {
        resync_mcp_drain(&daemon, &pool, &settled_tx).await;
        loop {
            let received = tokio::select! {
                _ = &mut stop_rx => return,
                _ = async { let _ = shutdown.wait_for(|stopped| *stopped).await; } => return,
                received = events.recv() => received,
            };
            let batch: Arc<CommitBatch> = match received {
                Ok(batch) => batch,
                Err(RecvError::Lagged(_)) => {
                    resync_mcp_drain(&daemon, &pool, &settled_tx).await;
                    if let Err(err) = pool.reconcile_from_store(&daemon).await {
                        tracing::warn!("external MCP reconcile after lag failed: {err}");
                    }
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            let touches_mcp_servers = batch
                .events
                .iter()
                .filter_map(|(_, event, _)| event.change.as_ref())
                .any(|change| mcp_server_key_changed(change).is_some());
            if touches_mcp_servers {
                drain_pending_mcp_intents(&daemon, &pool, &settled_tx).await;
            }
            let affects_scopes = batch
                .events
                .iter()
                .filter_map(|(_, event, _)| event.change.as_ref())
                .any(|change| pool.change_affects_external_scopes(change));
            if affects_scopes && let Err(err) = pool.reconcile_from_store(&daemon).await {
                tracing::warn!("external MCP reconcile after commit failed: {err}");
            }
        }
    });
    McpDrainConsumer {
        stop_tx,
        task,
        settled,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RoleConfigOverride {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub instruction_append: Option<String>,
    #[serde(default)]
    pub allowed_builtin_tools: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_external_mcp_servers: Option<Vec<String>>,
    #[serde(default)]
    pub max_external_tools: Option<usize>,
    #[serde(default)]
    pub max_external_schema_tokens: Option<usize>,
    /// Authorization class of a custom role (`custom_role_bases`); absent keeps the least-privilege default.
    #[serde(default)]
    pub base_role: Option<String>,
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

fn valid_identifier_key(key: &str) -> bool {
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

pub async fn read_role_config(
    daemon: &AkortDaemon,
    role_key: &str,
) -> Result<Option<RoleConfigOverride>, crate::DaemonError> {
    if !valid_identifier_key(role_key) {
        return Ok(None);
    }
    let meta_key = format!("{ROLE_CONFIG_META_PREFIX}{role_key}");
    let raw = daemon
        .query_ledger(move |conn| read_meta(conn, &meta_key))
        .await
        .map_err(|status| crate::DaemonError::Invalid(status.message().to_owned()))?;
    match raw {
        Some(text) => Ok(Some(serde_json::from_str(&text)?)),
        None => Ok(None),
    }
}

pub(crate) fn project_capabilities(tx: &mut Tx, harness_key: &str) {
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

pub(crate) fn install_models(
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
    if descriptor(&harness.adapter_key).family == AdapterFamily::LocalOpenAiCompatible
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

impl AkortDaemon {
    pub async fn run_discovery(
        &self,
        harness_key: &str,
        host_environment_id: &str,
        discovery: &dyn ModelDiscovery,
    ) -> Result<v1::Harness, Status> {
        let host = host_environment_id.to_owned();
        let models = discovery
            .discover(harness_key, &host)
            .await
            .map_err(|error| Status::unavailable(error.reason_code))?;
        let key = harness_key.to_owned();
        self.host(move |tx| install_models(tx, &key, &host, &models))
            .await?
            .map_err(|_| Status::not_found("harness"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderSignal {
    pub http_status: Option<u16>,
    pub network_failure: bool,
    pub quota_window: Option<QuotaWindowKind>,
    /// `None` only when the provider gave no wait; [`UNUSABLE_RETRY_AFTER_MS`] when it gave one that cannot be used.
    pub retry_after_ms: Option<u64>,
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
    pub session_missing: bool,
    pub credential_rejected: bool,
    pub unknown_model: bool,
    pub invalid_route: bool,
    pub reason_code: String,
}

/// A supplied but malformed or oversized wait: no deadline can be derived, so a timer hold on it is Owner-only.
pub const UNUSABLE_RETRY_AFTER_MS: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaWindowKind {
    Burst,
    FiveHour,
    Weekly,
}

pub fn classify(signal: &ProviderSignal) -> ErrorClass {
    if signal.credential_rejected || signal.unknown_model || signal.invalid_route {
        return ErrorClass::FatalConfig;
    }
    if signal.session_missing {
        return ErrorClass::SessionLost;
    }
    match signal.http_status {
        // An explicit long window is quota exhaustion even without a reset; cooling still requires `resets_at`.
        Some(429) => match signal.quota_window {
            Some(QuotaWindowKind::FiveHour | QuotaWindowKind::Weekly) => {
                ErrorClass::MacroQuotaExhausted
            }
            _ => ErrorClass::MicroRateLimit,
        },
        Some(401 | 403) => ErrorClass::FatalConfig,
        Some(status) if (500..600).contains(&status) || status == 529 => ErrorClass::ProviderOutage,
        _ => ErrorClass::TransientNetwork,
    }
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
mod tests {
    use super::*;
    use crate::daemon::{Actor, DaemonConfig};
    use crate::staging::digest as staged_digest;

    fn temp_daemon() -> (Arc<AkortDaemon>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "akort-harness-mod-{}",
            uuid::Uuid::now_v7().simple()
        ));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir).with_atlas_seed()).expect("open");
        (daemon, dir)
    }

    fn cmd_meta(env: &str, entity_id: &str, expected_revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            device_id: "desktop-local".into(),
            target: Some(v1::Target {
                environment_id: env.to_owned(),
                entity_id: Some(entity_id.to_owned()),
                ..Default::default()
            }),
            expected_revision,
        })
    }

    fn set_server_request(
        env: &str,
        key: &str,
        action: v1::McpServerAction,
    ) -> v1::SetMcpServerRequest {
        v1::SetMcpServerRequest {
            meta: cmd_meta(env, key, 0),
            config_ref: Some(v1::Ref {
                kind: "mcp_config".into(),
                id: key.into(),
                ..Default::default()
            }),
            action: Some(action as i32),
            config: None,
        }
    }

    async fn submit_set_server(daemon: &AkortDaemon, key: &str, action: v1::McpServerAction) {
        let receipt = daemon
            .submit(
                &Actor::owner(),
                set_server_request(daemon.environment_id(), key, action),
            )
            .await
            .expect("set mcp server submit");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    }

    async fn drain_outbox_states(daemon: &AkortDaemon) -> Vec<(String, String)> {
        daemon
            .query_ledger(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT target_id, state FROM outbox WHERE kind = ?1 ORDER BY intent_key",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .expect("query outbox")
    }

    fn active_servers(pool: &ExternalMcpPool) -> Vec<String> {
        pool.active_pool_keys()
            .into_iter()
            .map(|key| key.server_key)
            .collect()
    }

    async fn terminated(fake: &crate::mcp::pool::test_support::FakeHttp) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fake.terminated.notified(),
        )
        .await
        .expect("pooled worker terminated");
    }

    #[tokio::test]
    async fn committed_disable_and_remove_drain_pooled_workers_and_outbox_settles() {
        use crate::mcp::pool::test_support::{live_pool, start_worker};
        use std::sync::atomic::Ordering;

        let (daemon, dir) = temp_daemon();
        let (pool, fake) = live_pool();
        start_worker(&pool, "github").await;
        start_worker(&pool, "linear").await;
        let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());

        let env = daemon.environment_id().to_owned();
        let observed = daemon
            .host({
                let pool = pool.clone();
                let fake = fake.clone();
                move |tx| {
                    set_mcp_server(
                        tx,
                        &set_server_request(&env, "github", v1::McpServerAction::Disable),
                    )?;
                    Ok((
                        active_servers(&pool),
                        fake.terminations.load(Ordering::Acquire),
                    ))
                }
            })
            .await
            .expect("host")
            .expect("decision");
        assert_eq!(
            observed,
            (vec!["github".to_owned(), "linear".to_owned()], 0)
        );
        terminated(&fake).await;
        assert_eq!(active_servers(&pool), ["linear"]);

        submit_set_server(&daemon, "linear", v1::McpServerAction::Remove).await;
        terminated(&fake).await;
        assert!(active_servers(&pool).is_empty());
        assert_eq!(fake.terminations.load(Ordering::Acquire), 2);

        let mut settled = consumer.settled_intents();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            settled.wait_for(|count| *count >= 2),
        )
        .await
        .expect("running consumer settles both drain intents")
        .expect("consumer alive");
        assert_eq!(
            drain_outbox_states(&daemon).await,
            [
                ("github".to_owned(), "done".to_owned()),
                ("linear".to_owned(), "done".to_owned())
            ]
        );

        daemon.shutdown();
        consumer.stop().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_text_typed_drain_row_is_skipped_alone_and_never_stalls_another_servers_drain() {
        use crate::mcp::pool::test_support::{live_pool, start_worker};

        let (daemon, dir) = temp_daemon();
        daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('mcp-text', ?1, 'mcp_servers', 'legacy', 'unreadable', 'pending', 0)",
                        rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("insert");
        let (pool, fake) = live_pool();
        start_worker(&pool, "github").await;
        let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());
        submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
        terminated(&fake).await;
        let mut settled = consumer.settled_intents();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            settled.wait_for(|count| *count >= 1),
        )
        .await
        .expect("the healthy intent settles beside the TEXT row")
        .expect("consumer alive");
        assert_eq!(
            drain_outbox_states(&daemon).await,
            [
                ("legacy".to_owned(), "pending".to_owned()),
                ("github".to_owned(), "done".to_owned())
            ],
            "the TEXT row is kept for an explicit close"
        );

        daemon.shutdown();
        consumer.stop().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn disable_supersedes_and_closes_an_unreadable_mcp_drain_row_for_same_server() {
        let (daemon, dir) = temp_daemon();
        daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('mcp-text-github', ?1, 'mcp_servers', 'github', 'unreadable', 'pending', 0)",
                        rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("insert");
        submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
        let rows = daemon
            .query_ledger(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT intent_key, state FROM outbox WHERE kind = ?1 AND target_id = 'github' ORDER BY intent_key",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .expect("query outbox");
        assert!(
            rows.iter()
                .any(|(key, state)| key == "mcp-text-github" && state == "done"),
            "fresh Disable supersedes the unreadable drain row for github: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|(key, state)| key != "mcp-text-github" && state == "pending"),
            "the fresh valid drain row stays pending for the drain consumer: {rows:?}"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn explicit_close_unreadable_mcp_drain_drains_worker_and_never_closes_readable_row() {
        use crate::mcp::pool::test_support::{live_pool, start_worker};

        let (daemon, dir) = temp_daemon();
        let (pool, fake) = live_pool();
        start_worker(&pool, "legacy").await;
        let readable_payload = serde_json::to_vec(&McpServerDrainEvent {
            server_key: "github".into(),
            action: McpServerDrainAction::Disable,
            revision: 2,
        })
        .expect("serialize");
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('mcp-text-legacy', ?1, 'mcp_servers', 'legacy', 'unreadable', 'pending', 0)",
                        rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('mcp-valid-github', ?1, 'mcp_servers', 'github', ?2, 'pending', 1)",
                        rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN, readable_payload],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("insert");

        let closed_valid = close_unreadable_mcp_drain(&daemon, &pool, "mcp-valid-github")
            .await
            .expect("valid close check");
        assert!(
            !closed_valid,
            "readable MCP drain rows must never be closed"
        );

        let closed_legacy = close_unreadable_mcp_drain(&daemon, &pool, "mcp-text-legacy")
            .await
            .expect("legacy close");
        assert!(closed_legacy, "unreadable MCP drain row closes explicitly");
        terminated(&fake).await;
        assert!(active_servers(&pool).is_empty());
        assert_eq!(
            drain_outbox_states(&daemon).await,
            [
                ("legacy".to_owned(), "done".to_owned()),
                ("github".to_owned(), "pending".to_owned()),
            ]
        );

        // Closing an unreadable row for a currently-enabled server must drain any coexisting older-generation workers
        // while keeping the live enabled generation alive and un-fenced.
        let (enabled, enabled_rev) = committed_mcp_server(&daemon, "github").expect("github row");
        assert!(enabled && enabled_rev > 0);
        let stale_spec = crate::mcp::pool::ExternalMcpServerSpec::new(
            "github",
            crate::mcp::pool::ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/github".into(),
                headers: Default::default(),
            },
            "cred-old",
            "ws-old",
        )
        .with_generation(enabled_rev - 1);
        pool.register_server(stale_spec)
            .expect("register stale older github");
        pool.list_tools_for_scope(&Actor::owner(), "cred-old", "ws-old")
            .await
            .expect("start stale older github worker");
        let github_spec = crate::mcp::pool::ExternalMcpServerSpec::new(
            "github",
            crate::mcp::pool::ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/github".into(),
                headers: Default::default(),
            },
            "cred",
            "ws",
        )
        .with_generation(enabled_rev);
        pool.register_server(github_spec.clone())
            .expect("register enabled github");
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
            .await
            .expect("start enabled github worker");
        assert_eq!(
            active_servers(&pool),
            ["github", "github"],
            "both stale older-generation and live enabled-generation workers coexist before close"
        );
        daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('mcp-text-enabled', ?1, 'mcp_servers', 'github', 'unreadable', 'pending', 2)",
                        rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("insert enabled unreadable");
        let closed_enabled = close_unreadable_mcp_drain(&daemon, &pool, "mcp-text-enabled")
            .await
            .expect("close enabled unreadable");
        assert!(closed_enabled);
        terminated(&fake).await;
        assert_eq!(
            active_servers(&pool),
            ["github"],
            "stale older worker is drained while live enabled server worker stays alive and un-fenced"
        );
        pool.register_server(github_spec)
            .expect("enabled generation remains registrable after closing unreadable drain row");
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
            .await
            .expect("enabled generation remains admissible after closing unreadable drain row");
        assert_eq!(active_servers(&pool), ["github"]);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn disable_then_reenable_drains_only_the_disabled_generation() {
        use crate::mcp::pool::test_support::{live_pool, start_worker};
        use crate::mcp::pool::{ExternalMcpServerSpec, ExternalMcpTransport};
        use std::sync::atomic::Ordering;

        let (daemon, dir) = temp_daemon();
        let (pool, fake) = live_pool();
        start_worker(&pool, "github").await;
        let github = |generation| {
            ExternalMcpServerSpec::new(
                "github",
                ExternalMcpTransport::StreamableHttp {
                    url: "http://127.0.0.1:1/github".into(),
                    headers: Default::default(),
                },
                "cred",
                "ws",
            )
            .with_generation(generation)
        };
        submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
        submit_set_server(&daemon, "github", v1::McpServerAction::Enable).await;
        let (enabled, reenabled_rev) = committed_mcp_server(&daemon, "github").expect("row");
        assert!(enabled);

        let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());
        let mut settled = consumer.settled_intents();
        let wait = std::time::Duration::from_secs(10);
        tokio::time::timeout(wait, settled.wait_for(|count| *count >= 1))
            .await
            .expect("consumer settles the disable intent")
            .expect("consumer alive");
        assert!(active_servers(&pool).is_empty());
        assert_eq!(fake.terminations.load(Ordering::Acquire), 1);
        assert_eq!(
            drain_outbox_states(&daemon).await,
            [("github".to_owned(), "done".to_owned())]
        );

        let stale = pool
            .call_tool_with_spec(
                &daemon,
                &Actor::owner(),
                &github(0),
                "ext__github__list",
                serde_json::json!({}),
            )
            .await
            .expect_err("a request holding the drained spec cannot reinsert a worker");
        assert_eq!(stale.code(), "GATE_BLOCKED");
        assert!(active_servers(&pool).is_empty());

        pool.register_server(github(reenabled_rev))
            .expect("register re-enabled generation");
        pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
            .await
            .expect("re-enabled generation starts a worker");
        assert_eq!(active_servers(&pool), ["github"]);

        submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
        tokio::time::timeout(wait, settled.wait_for(|count| *count >= 2))
            .await
            .expect("consumer settles the second disable intent")
            .expect("consumer alive");
        assert!(active_servers(&pool).is_empty());
        assert_eq!(fake.terminations.load(Ordering::Acquire), 2);
        assert_eq!(
            drain_outbox_states(&daemon).await,
            [
                ("github".to_owned(), "done".to_owned()),
                ("github".to_owned(), "done".to_owned())
            ]
        );

        consumer.stop().await;
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rolled_back_set_mcp_server_drains_nothing() {
        use crate::mcp::pool::test_support::{live_pool, start_worker};
        use std::sync::atomic::Ordering;

        let (daemon, dir) = temp_daemon();
        let (pool, fake) = live_pool();
        start_worker(&pool, "github").await;
        start_worker(&pool, "linear").await;
        let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());

        let env = daemon.environment_id().to_owned();
        let rejected = daemon
            .host({
                let env = env.clone();
                move |tx| {
                    set_mcp_server(
                        tx,
                        &set_server_request(&env, "github", v1::McpServerAction::Disable),
                    )?;
                    Err::<(), _>(invalid())
                }
            })
            .await
            .expect("host");
        assert!(rejected.is_err());
        assert!(mcp_server_enabled(&daemon, "github"));
        assert!(drain_outbox_states(&daemon).await.is_empty());

        submit_set_server(&daemon, "linear", v1::McpServerAction::Disable).await;
        terminated(&fake).await;
        assert_eq!(active_servers(&pool), ["github"]);
        assert_eq!(fake.terminations.load(Ordering::Acquire), 1);

        daemon.shutdown();
        consumer.stop().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn daemons_in_one_process_do_not_cross_fire() {
        use crate::mcp::pool::test_support::{live_pool, start_worker};
        use std::sync::atomic::Ordering;

        let (daemon_a, dir_a) = temp_daemon();
        let (daemon_b, dir_b) = temp_daemon();
        let (pool_a, fake_a) = live_pool();
        let (pool_b, fake_b) = live_pool();
        for pool in [&pool_a, &pool_b] {
            start_worker(pool, "github").await;
        }
        let consumer_a = spawn_mcp_drain_consumer(daemon_a.clone(), pool_a.clone());
        let consumer_b = spawn_mcp_drain_consumer(daemon_b.clone(), pool_b.clone());

        submit_set_server(&daemon_a, "github", v1::McpServerAction::Disable).await;
        terminated(&fake_a).await;

        assert!(active_servers(&pool_a).is_empty());
        assert_eq!(active_servers(&pool_b), ["github"]);
        assert_eq!(fake_b.terminations.load(Ordering::Acquire), 0);
        assert!(mcp_server_enabled(&daemon_b, "github"));

        for (daemon, consumer, dir) in
            [(daemon_a, consumer_a, dir_a), (daemon_b, consumer_b, dir_b)]
        {
            daemon.shutdown();
            consumer.stop().await;
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn resync_drains_workers_whose_server_is_not_enabled() {
        use crate::mcp::pool::test_support::{live_pool, start_worker};

        let (daemon, dir) = temp_daemon();
        let (pool, fake) = live_pool();
        start_worker(&pool, "github").await;
        start_worker(&pool, "ghost").await;
        start_worker(&pool, "linear").await;
        submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;

        resync_mcp_drain(&daemon, &pool, &tokio::sync::watch::channel(0).0).await;

        assert_eq!(active_servers(&pool), ["linear"]);
        assert_eq!(
            fake.terminations.load(std::sync::atomic::Ordering::Acquire),
            2
        );
        assert_eq!(
            drain_outbox_states(&daemon).await,
            [("github".to_owned(), "done".to_owned())]
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn update_role_validates_key_bounds_and_capability_narrowing() {
        let (daemon, dir) = temp_daemon();
        let env = daemon.environment_id().to_owned();

        let bad_key = daemon
            .host({
                let env = env.clone();
                move |tx| {
                    update_role(
                        tx,
                        &v1::UpdateRoleRequest {
                            meta: cmd_meta(&env, "not_a_real_role", 0),
                            config_ref: Some(v1::Ref {
                                kind: "role_configs".into(),
                                id: "not_a_real_role".into(),
                                ..Default::default()
                            }),
                        },
                    )
                }
            })
            .await
            .expect("host");
        assert_eq!(
            bad_key.unwrap_err().code(),
            Some(IssueCode::InvalidArgument)
        );

        let stage_cfg = |batch_id: &str, cfg: &RoleConfigOverride| -> v1::StageBatchRequest {
            let bytes = serde_json::to_vec(cfg).expect("json");
            v1::StageBatchRequest {
                meta: cmd_meta(&env, "implementer", 0),
                batch_id: batch_id.to_owned(),
                purpose: Some(v1::StagePurpose::Config as i32),
                ordinal: 0,
                chunk: bytes.clone(),
                final_chunk: true,
                digest: staged_digest(&bytes),
            }
        };

        let widen_cfg = RoleConfigOverride {
            allowed_builtin_tools: Some(vec!["plan_compact".into()]),
            ..Default::default()
        };
        let widen_stage = daemon
            .submit(&Actor::owner(), stage_cfg("role-widen", &widen_cfg))
            .await
            .expect("stage widen");
        let widen_ref = widen_stage.result.expect("staged ref");
        let widen_res = daemon
            .host({
                let env = env.clone();
                move |tx| {
                    tx.actor = "owner";
                    update_role(
                        tx,
                        &v1::UpdateRoleRequest {
                            meta: cmd_meta(&env, "implementer", 0),
                            config_ref: Some(widen_ref),
                        },
                    )
                }
            })
            .await
            .expect("host widen");
        assert_eq!(
            widen_res.unwrap_err().code(),
            Some(IssueCode::PermissionDenied)
        );

        let oversize_cfg = RoleConfigOverride {
            instruction_append: Some("x".repeat(MAX_SECTION_BYTES + 1)),
            ..Default::default()
        };
        let oversize_stage = daemon
            .submit(&Actor::owner(), stage_cfg("role-oversize", &oversize_cfg))
            .await
            .expect("stage oversize");
        let oversize_ref = oversize_stage.result.expect("oversize ref");
        let oversize_res = daemon
            .host({
                let env = env.clone();
                move |tx| {
                    tx.actor = "owner";
                    update_role(
                        tx,
                        &v1::UpdateRoleRequest {
                            meta: cmd_meta(&env, "implementer", 0),
                            config_ref: Some(oversize_ref),
                        },
                    )
                }
            })
            .await
            .expect("host oversize");
        assert_eq!(
            oversize_res.unwrap_err().code(),
            Some(IssueCode::InvalidArgument)
        );

        let valid_cfg = RoleConfigOverride {
            label: Some("Implementer (Scoped)".into()),
            instruction_append: Some("Keep diffs minimal and focused.".into()),
            allowed_builtin_tools: Some(vec!["plan_read".into(), "stage_update".into()]),
            allowed_external_mcp_servers: Some(vec!["github".into()]),
            max_external_tools: Some(4),
            max_external_schema_tokens: Some(800),
            base_role: None,
        };
        let valid_stage = daemon
            .submit(&Actor::owner(), stage_cfg("role-valid", &valid_cfg))
            .await
            .expect("stage valid");
        let valid_ref = valid_stage.result.expect("valid ref");
        let applied = daemon
            .host({
                let env = env.clone();
                move |tx| {
                    tx.actor = "owner";
                    update_role(
                        tx,
                        &v1::UpdateRoleRequest {
                            meta: cmd_meta(&env, "implementer", 0),
                            config_ref: Some(valid_ref),
                        },
                    )
                }
            })
            .await
            .expect("host valid")
            .expect("accepted");
        assert_eq!(applied.revision, 1);

        let role = daemon
            .read(|s| s.get::<v1::Role>("implementer").cloned())
            .expect("role row");
        assert_eq!(role.label, "Implementer (Scoped)");
        let stored = read_role_config(&daemon, "implementer")
            .await
            .expect("read role config");
        assert_eq!(stored, Some(valid_cfg));

        drop(daemon);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn http_config(url: &str, roles: &[&str], approval: bool) -> v1::McpServerConfig {
        v1::McpServerConfig {
            transport: Some(v1::mcp_server_config::Transport::Http(
                v1::McpHttpTransport {
                    url: url.into(),
                    headers: Default::default(),
                },
            )),
            allowed_roles: roles.iter().map(|r| (*r).to_owned()).collect(),
            require_tool_approval: approval,
        }
    }

    fn plain(value: &str) -> v1::ConfigValue {
        v1::ConfigValue {
            value: Some(v1::config_value::Value::Plain(value.into())),
        }
    }

    fn secret_ref(id: &str) -> v1::ConfigValue {
        v1::ConfigValue {
            value: Some(v1::config_value::Value::SecretRef(id.into())),
        }
    }

    fn stdio_config(
        args: Vec<v1::ConfigValue>,
        env: &[(&str, v1::ConfigValue)],
    ) -> v1::McpServerConfig {
        v1::McpServerConfig {
            transport: Some(v1::mcp_server_config::Transport::Stdio(
                v1::McpStdioTransport {
                    command: "npx".into(),
                    args,
                    env: env
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), v.clone()))
                        .collect(),
                },
            )),
            ..Default::default()
        }
    }

    fn set_request(
        env: &str,
        key: &str,
        action: v1::McpServerAction,
        config: Option<v1::McpServerConfig>,
    ) -> v1::SetMcpServerRequest {
        v1::SetMcpServerRequest {
            meta: cmd_meta(env, key, 0),
            config_ref: None,
            action: Some(action as i32),
            config,
        }
    }

    async fn set_server(
        daemon: &AkortDaemon,
        key: &str,
        action: v1::McpServerAction,
        config: Option<v1::McpServerConfig>,
    ) -> Decision {
        let request = set_request(daemon.environment_id(), key, action, config);
        daemon
            .host(move |tx| {
                tx.actor = "owner";
                set_mcp_server(tx, &request)
            })
            .await
            .expect("host")
    }

    fn server_revision(daemon: &AkortDaemon, key: &str) -> u64 {
        daemon
            .read(|s| {
                s.get::<v1::McpServer>(key)
                    .and_then(|m| m.r#ref.as_ref())
                    .map(|r| r.revision)
            })
            .expect("server row")
    }

    #[tokio::test]
    async fn reconcile_from_store_registers_committed_configs_and_agent_scopes() {
        use crate::fixture::ids;
        use v1::McpServerAction as A;

        let (daemon, dir) = temp_daemon();
        let config = http_config("http://127.0.0.1:1/docs", &["lead"], true);
        set_server(&daemon, "docs", A::Add, Some(config.clone()))
            .await
            .expect("add docs");

        let mut broken = stdio_config(vec![], &[]);
        if let Some(v1::mcp_server_config::Transport::Stdio(stdio)) = broken.transport.as_mut() {
            stdio.command.clear();
        }
        let rejected = daemon
            .submit(
                &Actor::owner(),
                set_request(daemon.environment_id(), "broken", A::Add, Some(broken)),
            )
            .await
            .expect_err("a malformed MCP config is rejected at the boundary");
        assert!(
            rejected.message().starts_with("config.stdio.command:"),
            "{rejected:?}"
        );
        assert!(daemon.read(|s| s.get::<v1::McpServer>("broken").is_none()));

        let pool = ExternalMcpPool::new();
        assert_eq!(
            pool.reconcile_from_store(&daemon).await.expect("reconcile"),
            1
        );
        let keys = pool.registered_pool_keys();
        assert!(!keys.is_empty());
        assert!(keys.iter().all(|key| key.server_key == "docs"));
        let scope = pool
            .agent_scope(ids::AGENT_CLIENT)
            .expect("seeded agent bound");
        assert_eq!(scope.credential_scope_digest, None);
        let key = keys
            .iter()
            .find(|key| key.workspace_scope == scope.workspace_scope)
            .expect("agent workspace registered");
        let spec = pool.registered_spec(key).expect("spec");
        assert!(spec.require_tool_approval);
        assert_eq!(
            spec.allowed_roles,
            Some(BTreeSet::from(["lead".to_owned()]))
        );
        assert_eq!(spec.generation, server_revision(&daemon, "docs"));

        assert_eq!(pool.reconcile_from_store(&daemon).await.expect("again"), 1);
        assert_eq!(pool.registered_pool_keys(), keys);
        assert_eq!(pool.registered_spec(key), Some(spec.clone()));

        set_server(&daemon, "docs", A::Disable, None)
            .await
            .expect("disable");
        assert_eq!(
            pool.reconcile_from_store(&daemon).await.expect("disabled"),
            0
        );
        assert!(pool.registered_pool_keys().is_empty());

        set_server(&daemon, "docs", A::Remove, None)
            .await
            .expect("remove");
        set_server(&daemon, "docs", A::Add, Some(config))
            .await
            .expect("re-add docs");
        assert_eq!(
            pool.reconcile_from_store(&daemon).await.expect("re-added"),
            1
        );
        let readded = pool.registered_spec(key).expect("re-added spec");
        assert!(readded.generation > spec.generation);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn await_reconcile(reconciled: &mut tokio::sync::watch::Receiver<u64>, after: u64) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reconciled.wait_for(|count| *count > after),
        )
        .await
        .expect("consumer reconciled after the commit")
        .expect("pool alive");
    }

    #[tokio::test]
    async fn drain_consumer_reconciles_adds_new_agents_and_role_grants_after_boot() {
        use crate::fixture::ids;
        use v1::McpServerAction as A;

        let (daemon, dir) = temp_daemon();
        let pool = Arc::new(ExternalMcpPool::new());
        pool.reconcile_from_store(&daemon)
            .await
            .expect("boot reconcile");
        let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());
        let mut reconciled = pool.reconciled();

        let mark = *reconciled.borrow_and_update();
        let config = http_config("http://127.0.0.1:1/docs", &["lead", "implementer"], false);
        set_server(&daemon, "docs", A::Add, Some(config))
            .await
            .expect("add after boot");
        await_reconcile(&mut reconciled, mark).await;
        let keys = pool.registered_pool_keys();
        assert!(!keys.is_empty() && keys.iter().all(|key| key.server_key == "docs"));

        let mark = *reconciled.borrow_and_update();
        daemon
            .host(|tx| {
                tx.internal().agents.insert(
                    "agent-mcp-new".to_owned(),
                    crate::state::AgentMeta {
                        mission_id: ids::MISSION_LIVE.to_owned(),
                        ..Default::default()
                    },
                );
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "agent-mcp-new", 1)),
                    role_key: "implementer".to_owned(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("spawn agent");
        await_reconcile(&mut reconciled, mark).await;
        let new_scope = pool.agent_scope("agent-mcp-new").expect("new agent bound");
        assert_eq!(
            Some(new_scope),
            pool.agent_scope(ids::AGENT_CLIENT),
            "same mission, same workspace scope"
        );

        let mark = *reconciled.borrow_and_update();
        let grant = RoleConfigOverride {
            allowed_external_mcp_servers: Some(vec!["other".into()]),
            ..Default::default()
        };
        let grant_bytes = serde_json::to_vec(&grant).expect("json");
        let env = daemon.environment_id().to_owned();
        let grant_ref = daemon
            .submit(
                &Actor::owner(),
                v1::StageBatchRequest {
                    meta: cmd_meta(&env, "implementer", 0),
                    batch_id: "role-mcp-grant".into(),
                    purpose: Some(v1::StagePurpose::Config as i32),
                    ordinal: 0,
                    chunk: grant_bytes.clone(),
                    final_chunk: true,
                    digest: staged_digest(&grant_bytes),
                },
            )
            .await
            .expect("stage grant")
            .result
            .expect("grant ref");
        daemon
            .host(move |tx| {
                tx.actor = "owner";
                update_role(
                    tx,
                    &v1::UpdateRoleRequest {
                        meta: cmd_meta(&env, "implementer", 0),
                        config_ref: Some(grant_ref),
                    },
                )
            })
            .await
            .expect("host")
            .expect("update role");
        await_reconcile(&mut reconciled, mark).await;
        let spec = pool.registered_spec(&keys[0]).expect("docs spec");
        let roles = spec
            .allowed_roles
            .expect("grants narrow the server's roles");
        assert!(!roles.contains("implementer"));
        assert!(roles.contains("lead"));

        consumer.stop().await;
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stage_batch_receipts_redact_the_chunk_but_keep_idempotency() {
        let (daemon, dir) = temp_daemon();
        let body = b"hello staged body".to_vec();
        let request = v1::StageBatchRequest {
            meta: cmd_meta(daemon.environment_id(), "thread-x", 0),
            batch_id: "redact-retry".into(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            chunk: body.clone(),
            final_chunk: true,
            digest: staged_digest(&body),
        };
        let request_id = request
            .meta
            .as_ref()
            .expect("meta")
            .client_request_id
            .clone();
        let first = daemon
            .submit(&Actor::owner(), request.clone())
            .await
            .expect("first stage");
        assert_eq!(first.phase, Some(v1::ReceiptPhase::Completed as i32));
        let retry = daemon
            .submit(&Actor::owner(), request.clone())
            .await
            .expect("identical retry");
        assert_eq!(
            retry, first,
            "an identical retry replays the stored receipt"
        );

        let raw_in_receipts: i64 = daemon
            .query_ledger(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM receipts WHERE instr(request, CAST('hello staged body' AS BLOB)) > 0",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("query receipts");
        assert_eq!(
            raw_in_receipts, 0,
            "receipts.request stores only the chunk digest"
        );

        let original = prost::Message::encode_to_vec(&request);
        let (digest, command_digest): (String, Vec<u8>) = daemon
            .query_ledger({
                let request_id = request_id.clone();
                move |conn| {
                    Ok(conn.query_row(
                        "SELECT digest, command_digest FROM receipts WHERE client_request_id = ?1",
                        [request_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?)
                }
            })
            .await
            .expect("read digests");
        assert_eq!(
            digest,
            crate::clock::digest_hex(&[b"StageBatchRequest", &original]),
            "digest covers the original request bytes, as before redaction existed"
        );
        assert_eq!(
            command_digest,
            crate::storage::command_digest("StageBatchRequest", &original)
        );

        daemon
            .host({
                let request_id = request_id.clone();
                move |tx| {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET request = ?1 WHERE client_request_id = ?2",
                            rusqlite::params![original, request_id],
                        )
                        .map_err(|_| issue(IssueCode::Unsupported))?;
                    Ok(())
                }
            })
            .await
            .expect("host")
            .expect("rewrite as a pre-redaction receipt");
        let after_upgrade = daemon
            .submit(&Actor::owner(), request.clone())
            .await
            .expect("retry against a pre-upgrade receipt");
        assert_eq!(
            after_upgrade, first,
            "a pre-upgrade receipt replays, never IDEMPOTENCY_CONFLICT"
        );

        let mut changed = request;
        changed.chunk = b"different staged body".to_vec();
        changed.digest = staged_digest(&changed.chunk);
        let conflict = daemon
            .submit(&Actor::owner(), changed)
            .await
            .expect("changed retry");
        assert_eq!(
            conflict.issue.and_then(|issue| issue.code),
            Some(IssueCode::IdempotencyConflict as i32)
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn update_role_accepts_a_multi_chunk_staged_config() {
        let (daemon, dir) = temp_daemon();
        let env = daemon.environment_id().to_owned();
        let cfg = RoleConfigOverride {
            label: Some("Implementer (Chunked)".into()),
            instruction_append: Some("Split across two staged chunks.".into()),
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&cfg).expect("json");
        let (head, tail) = bytes.split_at(bytes.len() / 2);
        let mut staged = None;
        for (ordinal, chunk) in [head, tail].into_iter().enumerate() {
            let receipt = daemon
                .submit(
                    &Actor::owner(),
                    v1::StageBatchRequest {
                        meta: cmd_meta(&env, "implementer", 0),
                        batch_id: "role-chunked".into(),
                        purpose: Some(v1::StagePurpose::Config as i32),
                        ordinal: ordinal as u64,
                        chunk: chunk.to_vec(),
                        final_chunk: ordinal == 1,
                        digest: staged_digest(&bytes),
                    },
                )
                .await
                .expect("stage chunk");
            assert_ne!(
                receipt.phase,
                Some(v1::ReceiptPhase::Rejected as i32),
                "{receipt:?}"
            );
            staged = receipt.result;
        }
        let applied = daemon
            .submit(
                &Actor::owner(),
                v1::UpdateRoleRequest {
                    meta: cmd_meta(&env, "implementer", 0),
                    config_ref: staged,
                },
            )
            .await
            .expect("update role");
        assert_eq!(
            applied.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "{applied:?}"
        );
        assert_eq!(
            read_role_config(&daemon, "implementer")
                .await
                .expect("read"),
            Some(cfg)
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn set_mcp_server_validates_typed_config_at_the_boundary_without_echo() {
        use v1::McpServerAction as A;

        let (daemon, dir) = temp_daemon();
        let env = daemon.environment_id().to_owned();
        const SECRET: &str = "ghp_supersecret";
        let http = |url: &str, headers: &[(&str, v1::ConfigValue)]| v1::McpServerConfig {
            transport: Some(v1::mcp_server_config::Transport::Http(
                v1::McpHttpTransport {
                    url: url.into(),
                    headers: headers
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), v.clone()))
                        .collect(),
                },
            )),
            ..Default::default()
        };
        let staged_ref = v1::SetMcpServerRequest {
            config_ref: Some(v1::Ref {
                kind: STAGED_BATCH_KIND.into(),
                id: "mcp-gh-staged".into(),
                ..Default::default()
            }),
            ..set_request(&env, "gh", A::Add, None)
        };
        let cases = [
            (
                set_request(
                    &env,
                    "gh",
                    A::Add,
                    Some(stdio_config(vec![], &[("GITHUB_TOKEN", plain(SECRET))])),
                ),
                "config.stdio.env[GITHUB_TOKEN]",
            ),
            (
                set_request(
                    &env,
                    "gh",
                    A::Add,
                    Some(http(
                        "http://127.0.0.1:1/gh",
                        &[("authorization", plain(SECRET))],
                    )),
                ),
                "config.http.headers[authorization]",
            ),
            (
                set_request(
                    &env,
                    "gh",
                    A::Add,
                    Some(http(&format!("http://u:{SECRET}@127.0.0.1:1/gh"), &[])),
                ),
                "config.http.url",
            ),
            (
                set_request(
                    &env,
                    "gh",
                    A::Add,
                    Some(http(&format!("http://127.0.0.1:1/gh?token={SECRET}"), &[])),
                ),
                "config.http.url",
            ),
            (
                set_request(
                    &env,
                    "gh",
                    A::Add,
                    Some(stdio_config(vec![plain(&format!("--token={SECRET}"))], &[])),
                ),
                "config.stdio.args[0]",
            ),
            (staged_ref, "config_ref"),
            (set_request(&env, "gh", A::Add, None), "config"),
        ];
        for (request, field) in cases {
            let status = daemon
                .submit(&Actor::owner(), request)
                .await
                .expect_err(field);
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{field}");
            assert!(
                status.message().starts_with(&format!("{field}:")),
                "{status:?}"
            );
            assert!(!status.message().contains(SECRET), "{status:?}");
        }
        let leaked: i64 = daemon
            .query_ledger(|conn| {
                Ok(conn.query_row(
                    "SELECT (SELECT COUNT(*) FROM receipts WHERE method = 'SetMcpServerRequest') + (SELECT COUNT(*) FROM meta WHERE key LIKE 'mcp_server_config:%' OR value LIKE '%ghp_supersecret%')",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("query ledger");
        assert_eq!(leaked, 0, "rejected configs never reach receipts or meta");

        let valid = set_request(
            &env,
            "gh",
            A::Add,
            Some(stdio_config(
                vec![plain("-y"), secret_ref("gh-arg-ref")],
                &[
                    ("PATH", plain("/opt/mcp-bin")),
                    ("GITHUB_TOKEN", secret_ref("gh-token-ref")),
                ],
            )),
        );
        let added = daemon
            .submit(&Actor::owner(), valid.clone())
            .await
            .expect("valid config");
        assert_eq!(
            added.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "{added:?}"
        );
        let replayed = daemon
            .submit(&Actor::owner(), valid)
            .await
            .expect("identical retry");
        assert_eq!(replayed, added);
        let (in_receipts, in_meta): (i64, i64) = daemon
            .query_ledger(|conn| {
                Ok(conn.query_row(
                    "SELECT
                        (SELECT COUNT(*) FROM receipts WHERE instr(request, CAST('gh-token-ref' AS BLOB)) > 0 OR instr(request, CAST('gh-arg-ref' AS BLOB)) > 0 OR instr(request, CAST('/opt/mcp-bin' AS BLOB)) > 0),
                        (SELECT COUNT(*) FROM meta WHERE key = 'mcp_server_config:gh' AND value LIKE '%gh-token-ref%')",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .await
            .expect("query ledger");
        assert_eq!(in_receipts, 0, "receipts.request stores only value digests");
        assert_eq!(
            in_meta, 1,
            "the validated config is committed with its refs"
        );

        let disable_with_config = daemon
            .submit(
                &Actor::owner(),
                set_request(
                    &env,
                    "gh",
                    A::Disable,
                    Some(http_config("http://127.0.0.1:1/gh", &[], false)),
                ),
            )
            .await
            .expect_err("config is only for ADD and UPDATE");
        assert!(disable_with_config.message().starts_with("config:"));

        let pool = ExternalMcpPool::new();
        assert_eq!(
            pool.reconcile_from_store(&daemon).await.expect("reconcile"),
            0
        );
        assert!(pool.registered_pool_keys().is_empty());

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
    #[tokio::test]
    async fn pre_upgrade_set_mcp_server_receipt_replays_on_identical_retry() {
        use crate::daemon::Command;
        use v1::McpServerAction as A;

        let (daemon, dir) = temp_daemon();
        let env = daemon.environment_id().to_owned();
        let legacy = v1::SetMcpServerRequest {
            config_ref: Some(v1::Ref {
                kind: STAGED_BATCH_KIND.into(),
                id: "mcp-legacy-batch".into(),
                ..Default::default()
            }),
            ..set_request(&env, "legacy", A::Add, None)
        };
        let meta = legacy.meta.clone().expect("meta");
        let owner = Actor::owner();
        let envelope = crate::storage::CommandEnvelope {
            method: v1::SetMcpServerRequest::METHOD,
            actor: owner.principal.clone(),
            device: owner.device.clone(),
            request_id: meta.client_request_id.clone(),
            target: meta.target.clone(),
            request: legacy.idempotency_bytes(),
            redacted_request: None,
        };
        let committed = daemon
            .store
            .run(move |writer| {
                writer.command(&envelope, |tx| {
                    let result = Some(tx.make_ref("mcp_servers", "legacy", 1));
                    Ok(Accepted::completed(1, result))
                })
            })
            .await
            .expect("run")
            .expect("pre-upgrade commit");
        assert_eq!(committed.phase, Some(v1::ReceiptPhase::Completed as i32));

        let retried = daemon
            .submit(&owner, legacy.clone())
            .await
            .expect("a pre-upgrade retry returns its stored receipt, not INVALID_ARGUMENT");
        assert_eq!(retried, committed);

        let fresh = v1::SetMcpServerRequest {
            meta: cmd_meta(&env, "legacy", 0),
            ..legacy
        };
        let refused = daemon
            .submit(&owner, fresh)
            .await
            .expect_err("a fresh config_ref mutation is still refused");
        assert!(refused.message().starts_with("config_ref:"), "{refused:?}");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
