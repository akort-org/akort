//! Import of threads and projects from other agent tools.

pub mod import;

use akort_daemon_kernel::{clock, error, fsutil, import_scope, paging, state, storage, transcript};
use akort_daemon_workspace::{docs, projects};

// Paths that moved files still name; the modules of these names live in higher crates.
mod harness {
    pub(crate) use akort_daemon_authz::mcp_config::MCP_SERVER_GENERATION_META_PREFIX;
    pub(crate) use akort_daemon_kernel::outbox::{
        McpServerDrainAction, McpServerDrainEvent, OUTBOX_KIND_MCP_SERVER_DRAIN,
    };
    pub(crate) use akort_daemon_workspace::harness::workspace;
    pub(crate) mod pool {
        pub(crate) use akort_daemon_kernel::redact::redact_bearers;
    }
    pub(crate) mod session_store {
        pub(crate) use akort_daemon_kernel::session::{
            MIGRATED_THREAD_META_PREFIX, MigratedThreadMeta, delete_migrated_thread_meta,
            write_migrated_thread_meta,
        };
        #[cfg(test)]
        pub(crate) use akort_daemon_kernel::test_support;
    }
}
mod mcp {
    pub(crate) use akort_daemon_authz::mcp::catalog::MCP_TOOL_PREFIX;
    pub(crate) use akort_daemon_authz::mcp_config::EXTERNAL_TOOL_PREFIX;
    pub(crate) mod pool {
        pub(crate) use akort_daemon_authz::mcp_config::{
            ConfigValue, ExternalMcpServerConfig, ExternalMcpTransport,
            MCP_SERVER_CONFIG_META_PREFIX, validate_external_segment, validate_transport,
        };
    }
}
mod mission {
    pub(crate) use akort_daemon_kernel::ledger::expect_revision;
}
