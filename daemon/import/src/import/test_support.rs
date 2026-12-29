//! The keys and marks an import writes.

#[doc(hidden)]
pub const IMPORTED_WORKSPACE_KIND: &str = super::IMPORTED_WORKSPACE_KIND;
#[doc(hidden)]
pub const IMPORT_PREFERENCES_META_KEY: &str = super::IMPORT_PREFERENCES_META_KEY;
#[doc(hidden)]
pub const MCP_SERVERS: &str = super::MCP_SERVERS;
#[doc(hidden)]
pub const MISSIONS: &str = super::MISSIONS;
#[doc(hidden)]
pub const PROJECTS: &str = super::PROJECTS;
#[doc(hidden)]
pub const UNSCRUBBED_MIGRATION_REDACTED: &str = super::UNSCRUBBED_MIGRATION_REDACTED;
/// Real DDL and indexes of the `statev2.sqlite` tables an import reads, after Umcode migration 128.
#[doc(hidden)]
pub const UMCODE_MAIN_SQL: &str = include_str!("test_support/umcode_main.sql");
/// Real DDL and indexes of the `fork/orchestration.sqlite` tables an import reads, at version 25.
#[doc(hidden)]
pub const UMCODE_FORK_SQL: &str = include_str!("test_support/umcode_fork.sql");
