//! The MCP servers each window last fetched from its host.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gpui::EntityId;

use crate::v1;

#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct CachedMcpServers {
    #[doc(hidden)]
    pub loaded_env_id: Option<String>,
    #[doc(hidden)]
    pub in_flight: bool,
    #[doc(hidden)]
    pub fetch_seq: u64,
    #[doc(hidden)]
    pub fetch_count: u64,
    #[doc(hidden)]
    pub rows: Vec<v1::McpServer>,
    #[doc(hidden)]
    pub fetch_error: Option<String>,
    #[doc(hidden)]
    pub toggle_error: Option<String>,
    #[doc(hidden)]
    pub pending_toggles: HashSet<String>,
}

thread_local! {
    /// The server lists by window; only the UI thread reads and writes them.
    static CACHE: RefCell<HashMap<EntityId, CachedMcpServers>> = RefCell::default();
}

#[doc(hidden)]
pub fn read_cache<T>(session_id: EntityId, read: impl FnOnce(&CachedMcpServers) -> T) -> Option<T> {
    CACHE.with_borrow(|cache| cache.get(&session_id).map(read))
}

#[doc(hidden)]
pub fn edit_cache<T>(session_id: EntityId, edit: impl FnOnce(&mut CachedMcpServers) -> T) -> T {
    CACHE.with_borrow_mut(|cache| edit(cache.entry(session_id).or_default()))
}

pub fn invalidate_mcp_cache(session_id: EntityId) {
    CACHE.with_borrow_mut(|cache| cache.remove(&session_id));
}
