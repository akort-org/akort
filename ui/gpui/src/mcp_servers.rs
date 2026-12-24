//! The MCP servers each window last fetched from its host.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gpui::EntityId;

use crate::v1;

#[derive(Debug, Clone, Default)]
pub(crate) struct CachedMcpServers {
    pub(crate) loaded_env_id: Option<String>,
    pub(crate) in_flight: bool,
    pub(crate) fetch_seq: u64,
    pub(crate) fetch_count: u64,
    pub(crate) rows: Vec<v1::McpServer>,
    pub(crate) fetch_error: Option<String>,
    pub(crate) toggle_error: Option<String>,
    pub(crate) pending_toggles: HashSet<String>,
}

thread_local! {
    /// The server lists by window; only the UI thread reads and writes them.
    static CACHE: RefCell<HashMap<EntityId, CachedMcpServers>> = RefCell::default();
}

pub(crate) fn read_cache<T>(
    session_id: EntityId,
    read: impl FnOnce(&CachedMcpServers) -> T,
) -> Option<T> {
    CACHE.with_borrow(|cache| cache.get(&session_id).map(read))
}

pub(crate) fn edit_cache<T>(
    session_id: EntityId,
    edit: impl FnOnce(&mut CachedMcpServers) -> T,
) -> T {
    CACHE.with_borrow_mut(|cache| edit(cache.entry(session_id).or_default()))
}

pub fn invalidate_mcp_cache(session_id: EntityId) {
    CACHE.with_borrow_mut(|cache| cache.remove(&session_id));
}
