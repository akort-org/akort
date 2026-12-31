use std::time::Duration;

pub use crate::mcp_config::{
    ConfigFieldError, ConfigValue, DEFAULT_EXTERNAL_TOOL_CAP, EXTERNAL_TOOL_PREFIX,
    ExternalMcpServerConfig, ExternalMcpServerSpec, ExternalMcpTransport,
    MAX_EXTERNAL_SCHEMA_TOKENS, MCP_SERVER_CONFIG_META_PREFIX, PoolKey, validate_external_segment,
    validate_transport,
};

mod calls;
mod claim;
mod config;
mod effects;
mod entry;
mod grants;
mod http_worker;
mod listing;
mod naming;
mod protected;
mod registry;
mod stdio;
mod stdio_launch;
mod transport;
mod workspace_root;

pub use config::ExternalPoolConfig;
pub(crate) use grants::resolve_role_class;
pub use naming::{
    AgentExternalScope, ScopedToolListing, format_external_tool_name, parse_external_tool_name,
};
pub use registry::ExternalMcpPool;
pub use stdio_launch::{ContainedStdioLaunch, prepare_contained_stdio_launch};
pub use transport::{
    ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest, ExternalHttpResponse,
    HyperStreamableHttpClient,
};

pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_EXTERNAL_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const SHUTDOWN_KILL_GRACE: Duration = Duration::from_millis(250);
const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const MCP_SESSION_HEADER: &str = "mcp-session-id";

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests;
