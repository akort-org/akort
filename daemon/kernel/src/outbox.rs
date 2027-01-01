pub const OUTBOX_KIND_MCP_SERVER_DRAIN: &str = "mcp_server_drain";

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

/// An owner's model listing of one harness; the harness sync service settles it.
pub const OUTBOX_KIND_DISCOVER_MODELS: &str = "discover_models";

pub const OUTBOX_KIND_STEER: &str = "steer_agent";
pub const OUTBOX_KIND_RESTART_AGENT: &str = "restart_agent";
pub const OUTBOX_KIND_SEND: &str = "send_agent";
/// Stop's cancel of the attempt it found open; claimed ahead of the resume fence.
pub const OUTBOX_KIND_CANCEL_TURN: &str = "cancel_turn";

/// Every kind the agent outbox worker claims, in the order of the `IN (?1..?4)` lists below.
#[doc(hidden)]
pub const AGENT_OUTBOX_KINDS: [&str; 4] = [
    OUTBOX_KIND_STEER,
    OUTBOX_KIND_RESTART_AGENT,
    OUTBOX_KIND_SEND,
    OUTBOX_KIND_CANCEL_TURN,
];

/// Whether an outbox kind is runtime work the gated agent outbox worker dispatches.
pub fn is_agent_outbox_kind(kind: &str) -> bool {
    AGENT_OUTBOX_KINDS.contains(&kind)
}

/// Outbox kind of the post-commit `mkdir` a grant stages; drained by the process-effects worker.
pub const KIND_LEASE_SCOPE: &str = "lease_scope";

pub const KIND_LEASE_REVOCATION: &str = "lease_revocation";
pub const KIND_KILL_PROCESS: &str = "kill_process";

/// Every kind the process-effects worker claims, in the order of the `IN (?1, ?2, ?3)` list that reads them.
pub const PROCESS_EFFECT_KINDS: [&str; 3] =
    [KIND_LEASE_REVOCATION, KIND_KILL_PROCESS, KIND_LEASE_SCOPE];
