//! The tool catalog of the authz crate, plus the next-step computation.

pub use crate::mcp::tools::next_step::compute_next_step;
pub(crate) use akort_daemon_authz::mcp::catalog::*;
pub use akort_daemon_authz::mcp::catalog::{
    Access, DELEGATE_CUSTOM_CAPABILITY, DELEGATE_CUSTOM_TOOL_NAME, MCP_TOOL_PREFIX, McpTool,
    NextStep, SLICE_CAP_MAX_FILES, builtin_tool_for_name, capabilities, delegate_custom_mounted,
    role_capabilities, role_has_capability, tool_access, tools_for_role,
};
