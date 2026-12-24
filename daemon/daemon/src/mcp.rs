//! MCP gateway of the mcp crate.

pub use akort_daemon_mcp::mcp::{
    AKORT_DESIGN_ALLOWED_ROLES, AKORT_DESIGN_MAX_TOOLS, AKORT_DESIGN_READ_ONLY_TOOLS,
    AKORT_DESIGN_SCHEMA_TOKEN_BUDGET, AKORT_DESIGN_SERVER_KEY, AKORT_DESIGN_WORKSPACE_ROOT_FLAG,
    AgentExternalScope, AkortDesignMcpStatus, ConfigValue, DEFAULT_DRAIN_TIMEOUT,
    DEFAULT_EXTERNAL_TOOL_CAP, DEFAULT_MAX_BODY_BYTES, DEFAULT_RPC_TIMEOUT,
    DEFAULT_SSE_KEEPALIVE_SECS, DeltaCursorState, DeltaPreambleBuilder, EXTERNAL_TOOL_PREFIX,
    ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest, ExternalHttpResponse,
    ExternalMcpPool, ExternalMcpServerConfig, ExternalMcpServerSpec, ExternalMcpTransport,
    ExternalPoolConfig, HARD_SECTION_LIMIT_BYTES, HyperStreamableHttpClient, InstructionSection,
    JsonRef, MAX_COORDINATOR_SCHEMA_TOKENS, MAX_DELTA_PREAMBLE_BYTES, MAX_DELTA_PREAMBLE_TOKENS,
    MAX_EXTERNAL_SCHEMA_TOKENS, MAX_SECTION_BYTES, MAX_WORKER_SCHEMA_TOKENS, MCP_PROTOCOL_VERSION,
    MCP_PROTOCOL_VERSION_HEADER, MCP_SESSION_HEADER, MCP_SOCKET_FILE, MCP_TOOL_PREFIX, McpError,
    McpGateway, McpGatewayConfig, McpTokenAuthority, MintTokenSpec, MintedAgentToken,
    PendingDeltaCursors, PoolKey, PreambleResult, RoleInstructionContext, RoleInstructions,
    SPILL_CHUNK_BYTES, SPILL_PREVIEW_BYTES, SPILL_THRESHOLD_BYTES, SessionOwner, StageSpecSummary,
    TARGET_DELTA_PREAMBLE_TOKENS, ToolCallResult, ToolDefinition, akort_design_server_config,
    build_role_instructions, builtin_tool_for_name, commit_delivered_cursors,
    dispatch_builtin_tool, estimate_schema_tokens, estimate_tokens, format_external_tool_name,
    initialize_cursors_at_head, is_allowed_loopback_origin, list_tools_for_role,
    parse_external_tool_name, read_cursors, register_builtin_akort_design_mcp,
    register_builtin_akort_design_mcp_with, revoke_agent_tokens, revoke_token,
    serve_mcp_tcp_with_shutdown, spill_payload_if_oversized, validate_external_segment,
    validate_origin_header,
};
#[cfg(unix)]
pub use akort_daemon_mcp::mcp::{bind_agent_mcp_uds, bind_mcp_uds, serve_mcp_uds_with_shutdown};

pub mod advisories {
    pub use akort_daemon_mcp::mcp::advisories::{
        ADVISORY_MARKER_PREFIX, AdvisoryKind, AdvisoryTracker, AdvisoryTrigger, CallUsage,
        CommandSample, DirectWorkCounts, DirectWorkTelemetry, DirectWorkThreshold,
        HIGH_CONTEXT_TOKENS, HIGH_CONTEXT_TOOL_CALLS, LEAD_DIRECT_CHANGED_LOC,
        LEAD_DIRECT_EDIT_FILES, LEAD_DIRECT_ELAPSED, LEAD_DIRECT_OUTPUT_BYTES, LeadDelegationNudge,
        RESEARCH_CHECKIN_ELAPSED, RESEARCH_CHECKIN_INPUT_TOKENS, SampleSession, UsageSample,
        advisory_recipient, is_read_only_check,
    };
}

pub mod auth {
    pub use akort_daemon_mcp::mcp::auth::{
        McpTokenAuthority, MintTokenSpec, MintedAgentToken, next_pin_generation, pin_floor,
        revoke_agent_tokens, revoke_agent_tokens_in_tx, revoke_token, revoke_token_in_tx,
    };
}

pub mod catalog {
    pub use akort_daemon_mcp::mcp::catalog::{
        Access, DELEGATE_CUSTOM_CAPABILITY, DELEGATE_CUSTOM_TOOL_NAME, McpTool, NextStep,
        SLICE_CAP_MAX_FILES, capabilities, compute_next_step, delegate_custom_mounted,
        role_capabilities, role_has_capability, tool_access, tools_for_role,
    };
}

pub mod gateway {
    pub use akort_daemon_mcp::mcp::gateway::{
        DEFAULT_MAX_BODY_BYTES, DEFAULT_SSE_KEEPALIVE_SECS, MCP_PROTOCOL_VERSION,
        MCP_PROTOCOL_VERSION_HEADER, MCP_SESSION_HEADER, MCP_SOCKET_FILE, McpGateway,
        McpGatewayConfig, SessionOwner, is_allowed_loopback_origin, serve_mcp_tcp_with_shutdown,
        validate_origin_header,
    };
    #[cfg(unix)]
    pub use akort_daemon_mcp::mcp::gateway::{
        bind_agent_mcp_uds, bind_mcp_uds, serve_mcp_uds_with_shutdown,
    };
}

pub mod pool {
    pub use akort_daemon_mcp::mcp::pool::{
        AgentExternalScope, ConfigFieldError, ConfigValue, ContainedStdioLaunch,
        DEFAULT_DRAIN_TIMEOUT, DEFAULT_EXTERNAL_TOOL_CAP, DEFAULT_RPC_TIMEOUT,
        EXTERNAL_TOOL_PREFIX, ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest,
        ExternalHttpResponse, ExternalMcpPool, ExternalMcpServerConfig, ExternalMcpServerSpec,
        ExternalMcpTransport, ExternalPoolConfig, HyperStreamableHttpClient,
        MAX_EXTERNAL_SCHEMA_TOKENS, MCP_SERVER_CONFIG_META_PREFIX, PoolKey, ScopedToolListing,
        format_external_tool_name, parse_external_tool_name, prepare_contained_stdio_launch,
        validate_external_segment, validate_transport,
    };
}

pub mod preamble {
    pub use akort_daemon_mcp::mcp::preamble::{
        DeltaCursorState, DeltaPreambleBuilder, DocHint, DocHintSource, DocKind,
        HARD_SECTION_LIMIT_BYTES, InstructionSection, MAX_DELTA_PREAMBLE_BYTES,
        MAX_DELTA_PREAMBLE_TOKENS, MAX_DOC_HINT_TOKENS, MAX_SECTION_BYTES, NoDocHints,
        PendingDeltaCursors, PreambleResult, RoleInstructionContext, RoleInstructions,
        StageSpecSummary, TARGET_DELTA_PREAMBLE_TOKENS, build_role_instructions,
        commit_delivered_cursors, estimate_tokens, initialize_cursors_at_head, read_cursors,
        render_doc_hints,
    };
}

pub mod presets {
    pub use akort_daemon_mcp::mcp::presets::{
        AKORT_DESIGN_ALLOWED_ROLES, AKORT_DESIGN_MAX_TOOLS, AKORT_DESIGN_RAW_SCHEMA_TOKEN_BUDGET,
        AKORT_DESIGN_READ_ONLY_TOOLS, AKORT_DESIGN_SCHEMA_TOKEN_BUDGET, AKORT_DESIGN_SERVER_KEY,
        AKORT_DESIGN_WORKSPACE_ROOT_FLAG, AkortDesignMcpStatus, MCP_BUILTIN_PRESET_META_PREFIX,
        PRESET_PROVENANCE_MANAGED, PRESET_PROVENANCE_OWNER_MANAGED,
        PRESET_PROVENANCE_OWNER_REMOVED, akort_design_server_config,
        register_builtin_akort_design_mcp, register_builtin_akort_design_mcp_with,
    };
}

pub mod tools {
    pub use akort_daemon_mcp::mcp::tools::{
        JsonRef, MAX_COORDINATOR_SCHEMA_TOKENS, MAX_WORKER_SCHEMA_TOKENS, MCP_TOOL_PREFIX,
        RoleSurface, SPILL_CHUNK_BYTES, SPILL_PREVIEW_BYTES, SPILL_THRESHOLD_BYTES, ToolCallResult,
        ToolDefinition, builtin_tool_for_name, dispatch_builtin_tool, estimate_schema_tokens,
        list_configured_tools_for_actor, list_tools_for_role, project_tools_for_role,
        spill_payload_if_oversized, stamp_request_id,
    };
}
