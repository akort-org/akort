use crate::mcp::McpError;
use crate::mcp::tools::{MCP_TOOL_PREFIX, ToolDefinition};
use crate::mcp_config::{EXTERNAL_TOOL_PREFIX, ExternalMcpServerSpec, validate_external_segment};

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
    pub(super) fn admits(&self, spec: &ExternalMcpServerSpec) -> bool {
        spec.workspace_scope == self.workspace_scope
            && self
                .credential_scope_digest
                .as_deref()
                .is_none_or(|digest| spec.credential_scope_digest == digest)
    }
}
