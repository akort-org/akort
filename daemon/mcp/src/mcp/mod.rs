pub mod advisories;
pub mod auth;
pub mod catalog;
#[doc(hidden)]
pub mod drain;
pub mod gateway;
pub mod pool;
pub mod preamble;
pub mod presets;
pub mod tools;

pub use crate::mcp_error::McpError;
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

#[cfg(test)]
mod tests {
    use super::*;
    use http::StatusCode;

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
