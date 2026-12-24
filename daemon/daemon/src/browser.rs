//! Browser tools and the extension bridge of the runtime crate.

pub use akort_daemon_runtime::browser::{
    BINDING_REF_KIND, BRIDGE_SOCKET_FILE, BrowserExecutorGuard, BrowserToolCall,
    BrowserToolExecutor, BrowserToolFuture, MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_FRAME_BYTES,
    MAX_TAB_BINDING_ROW_BYTES, PENDING_RPCS, REDACTED_VALUE, binding_json, bridge_endpoint,
    bridge_session_connected, canonical_origin, estimate_origin_request_row_bytes,
    estimate_tab_binding_row_bytes, invoke_browser_tool, is_mutating, list_tab_bindings,
    register_browser_executor, tool_wire_name,
};
