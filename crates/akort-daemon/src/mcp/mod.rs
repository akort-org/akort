pub mod advisories;
pub mod auth;
pub mod catalog;
pub mod gateway;
pub mod pool;
pub mod preamble;
pub mod presets;
pub mod tools;

use akort_proto::v1;
use http::StatusCode;

pub use auth::{
    McpTokenAuthority, MintTokenSpec, MintedAgentToken, revoke_agent_tokens, revoke_token,
};
pub use gateway::{
    DEFAULT_MAX_BODY_BYTES, DEFAULT_SSE_KEEPALIVE_SECS, MCP_PROTOCOL_VERSION,
    MCP_PROTOCOL_VERSION_HEADER, MCP_SESSION_HEADER, MCP_SOCKET_FILE, McpGateway, McpGatewayConfig,
    SessionOwner, is_allowed_loopback_origin, serve_mcp_tcp_with_shutdown, validate_origin_header,
};
#[cfg(unix)]
pub use gateway::{bind_agent_mcp_uds, bind_mcp_uds, serve_mcp_uds_with_shutdown};
pub use pool::{
    AgentExternalScope, ConfigValue, DEFAULT_DRAIN_TIMEOUT, DEFAULT_EXTERNAL_TOOL_CAP,
    DEFAULT_RPC_TIMEOUT, EXTERNAL_TOOL_PREFIX, ExternalHttpClient, ExternalHttpFuture,
    ExternalHttpRequest, ExternalHttpResponse, ExternalMcpPool, ExternalMcpServerConfig,
    ExternalMcpServerSpec, ExternalMcpTransport, ExternalPoolConfig, HyperStreamableHttpClient,
    MAX_EXTERNAL_SCHEMA_TOKENS, PoolKey, format_external_tool_name, parse_external_tool_name,
    validate_external_segment,
};
pub use preamble::{
    DeltaCursorState, DeltaPreambleBuilder, HARD_SECTION_LIMIT_BYTES, InstructionSection,
    MAX_DELTA_PREAMBLE_BYTES, MAX_DELTA_PREAMBLE_TOKENS, MAX_SECTION_BYTES, PendingDeltaCursors,
    PreambleResult, RoleInstructionContext, RoleInstructions, StageSpecSummary,
    TARGET_DELTA_PREAMBLE_TOKENS, build_role_instructions, commit_delivered_cursors,
    estimate_tokens, initialize_cursors_at_head, read_cursors,
};
pub use presets::{
    AKORT_DESIGN_ALLOWED_ROLES, AKORT_DESIGN_MAX_TOOLS, AKORT_DESIGN_READ_ONLY_TOOLS,
    AKORT_DESIGN_SCHEMA_TOKEN_BUDGET, AKORT_DESIGN_SERVER_KEY, AKORT_DESIGN_WORKSPACE_ROOT_FLAG,
    AkortDesignMcpStatus, akort_design_server_config, register_builtin_akort_design_mcp,
    register_builtin_akort_design_mcp_with,
};
pub use tools::{
    JsonRef, MAX_COORDINATOR_SCHEMA_TOKENS, MAX_WORKER_SCHEMA_TOKENS, MCP_TOOL_PREFIX,
    SPILL_CHUNK_BYTES, SPILL_PREVIEW_BYTES, SPILL_THRESHOLD_BYTES, ToolCallResult, ToolDefinition,
    builtin_tool_for_name, dispatch_builtin_tool, estimate_schema_tokens, list_tools_for_role,
    spill_payload_if_oversized,
};

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("gate blocked: {0}")]
    GateBlocked(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("snapshot expired: {0}")]
    SnapshotExpired(String),
    /// Transient: the host could not serve the call; the same `client_request_id` replays safely.
    #[error(
        "unavailable: {message}; retry with the same client_request_id{}",
        retry_id_suffix(.client_request_id.as_deref())
    )]
    Unavailable {
        message: String,
        client_request_id: Option<String>,
    },
    /// A typed command rejection whose issue code has no dedicated variant.
    #[error("rejected {}: {message}", code.as_str_name())]
    Rejected {
        code: v1::IssueCode,
        message: String,
    },
    #[error("internal: {0}")]
    Internal(String),
}

fn retry_id_suffix(id: Option<&str>) -> String {
    id.map_or_else(String::new, |id| format!(" {id}"))
}

impl McpError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable {
            message: message.into(),
            client_request_id: None,
        }
    }

    /// Names the call's resolved id on a transient error so a caller that omitted one can retry with it.
    #[must_use]
    pub fn with_request_id(self, request_id: &str) -> Self {
        match self {
            Self::Unavailable { message, .. } => Self::Unavailable {
                message,
                client_request_id: Some(request_id.to_owned()),
            },
            other => other,
        }
    }

    pub fn retry_request_id(&self) -> Option<&str> {
        match self {
            Self::Unavailable {
                client_request_id, ..
            } => client_request_id.as_deref(),
            _ => None,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Rejected { code, .. } => {
                let name = code.as_str_name();
                name.strip_prefix("ISSUE_CODE_").unwrap_or(name)
            }
            Self::Unauthenticated(_) => "UNAUTHENTICATED",
            Self::PermissionDenied(_) => "PERMISSION_DENIED",
            Self::InvalidArgument(_) => "INVALID_ARGUMENT",
            Self::NotFound(_) => "NOT_FOUND",
            Self::GateBlocked(_) => "GATE_BLOCKED",
            Self::Unsupported(_) => "UNSUPPORTED",
            Self::SnapshotExpired(_) => "SNAPSHOT_EXPIRED",
            Self::Unavailable { .. } => "UNAVAILABLE",
            Self::Internal(_) => "INTERNAL",
        }
    }

    pub const fn retryable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }

    pub const fn jsonrpc_code(&self) -> i32 {
        match self {
            Self::Unauthenticated(_) => -32001,
            Self::PermissionDenied(_) => -32003,
            Self::InvalidArgument(_) => -32602,
            Self::NotFound(_) => -32601,
            Self::GateBlocked(_) => -32009,
            Self::Unsupported(_) => -32006,
            Self::SnapshotExpired(_) => -32010,
            Self::Unavailable { .. } => -32011,
            Self::Rejected { .. } => -32009,
            Self::Internal(_) => -32603,
        }
    }

    pub const fn http_status(&self) -> StatusCode {
        match self {
            Self::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
            Self::PermissionDenied(_) => StatusCode::FORBIDDEN,
            Self::InvalidArgument(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::GateBlocked(_) => StatusCode::CONFLICT,
            Self::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
            Self::SnapshotExpired(_) => StatusCode::GONE,
            Self::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::Rejected { .. } => StatusCode::CONFLICT,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn from_issue(issue: &v1::Issue) -> Self {
        match issue.code.and_then(|raw| v1::IssueCode::try_from(raw).ok()) {
            Some(code) => Self::from_issue_code(code, "command rejected"),
            None => Self::Internal("command rejected with unknown issue code".into()),
        }
    }

    /// Single mapping from a typed issue code to an error; codes without a variant stay structured.
    pub fn from_issue_code(code: v1::IssueCode, message: &str) -> Self {
        let message = format!("{message}: {}", code.as_str_name());
        match code {
            v1::IssueCode::InvalidArgument => Self::InvalidArgument(message),
            v1::IssueCode::PermissionDenied => Self::PermissionDenied(message),
            v1::IssueCode::NotFound => Self::NotFound(message),
            v1::IssueCode::Unsupported => Self::Unsupported(message),
            v1::IssueCode::SnapshotExpired => Self::SnapshotExpired(message),
            v1::IssueCode::GateBlocked => Self::GateBlocked(message),
            code => Self::Rejected { code, message },
        }
    }

    pub fn issue_code(&self) -> Option<v1::IssueCode> {
        match self {
            Self::Rejected { code, .. } => Some(*code),
            _ => None,
        }
    }
}

impl From<tonic::Status> for McpError {
    fn from(status: tonic::Status) -> Self {
        let msg = status.message().to_owned();
        match status.code() {
            tonic::Code::Unauthenticated => Self::Unauthenticated(msg),
            tonic::Code::PermissionDenied => Self::PermissionDenied(msg),
            tonic::Code::InvalidArgument => Self::InvalidArgument(msg),
            tonic::Code::NotFound => Self::NotFound(msg),
            tonic::Code::FailedPrecondition | tonic::Code::Aborted => {
                match v1::IssueCode::from_str_name(&msg) {
                    Some(code) => Self::from_issue_code(code, "host rejected"),
                    None => Self::GateBlocked(msg),
                }
            }
            tonic::Code::Unimplemented => Self::Unsupported(msg),
            tonic::Code::Unavailable => Self::unavailable(msg),
            _ => Self::Internal(msg),
        }
    }
}

impl From<crate::error::DaemonError> for McpError {
    fn from(error: crate::error::DaemonError) -> Self {
        match error {
            crate::error::DaemonError::Invalid(msg) => Self::InvalidArgument(msg),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<rusqlite::Error> for McpError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(format!("sqlite: {error}"))
    }
}

impl From<serde_json::Error> for McpError {
    fn from(error: serde_json::Error) -> Self {
        Self::InvalidArgument(format!("json: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_status_is_transient_not_internal() {
        let err = McpError::from(tonic::Status::unavailable("host busy"));
        assert!(matches!(err, McpError::Unavailable { .. }));
        assert_eq!(err.code(), "UNAVAILABLE");
        assert!(err.retryable());
        assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            err.to_string()
                .contains("retry with the same client_request_id")
        );
        assert_eq!(err.retry_request_id(), None);
        let named = err.with_request_id("req-1");
        assert_eq!(named.retry_request_id(), Some("req-1"));
        assert!(
            named
                .to_string()
                .ends_with("retry with the same client_request_id req-1")
        );
        let internal = McpError::from(tonic::Status::internal("boom"));
        assert_eq!(internal.code(), "INTERNAL");
        assert!(!internal.retryable());
        assert_eq!(internal.with_request_id("req-1").retry_request_id(), None);
    }
}
