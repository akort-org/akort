pub const AKORT_DESIGN_SERVER_KEY: &str = "akort-design";
pub const MCP_BUILTIN_PRESET_META_PREFIX: &str = "mcp_builtin_preset:";

pub const PRESET_PROVENANCE_OWNER_MANAGED: &str = "owner_managed";
pub const PRESET_PROVENANCE_OWNER_REMOVED: &str = "owner_removed";

pub(crate) fn record_builtin_preset_owner_action(
    sql: &rusqlite::Connection,
    server_key: &str,
    removed: bool,
) -> Result<(), crate::error::DaemonError> {
    if server_key != AKORT_DESIGN_SERVER_KEY {
        return Ok(());
    }
    let meta_key = format!("{MCP_BUILTIN_PRESET_META_PREFIX}{server_key}");
    let state = if removed {
        PRESET_PROVENANCE_OWNER_REMOVED
    } else {
        PRESET_PROVENANCE_OWNER_MANAGED
    };
    crate::storage::set_meta(sql, &meta_key, state)
}
