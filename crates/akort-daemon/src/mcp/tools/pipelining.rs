//! `lane_complete` actions `mark_code_ready` and `reconcile_upstream`, and the speculative lane payloads.
#![allow(dead_code)]

use super::*;

pub(super) async fn mark_code_ready(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _args: &Map<String, Value>,
    _request_id: &str,
) -> Result<(Value, bool), McpError> {
    Err(not_served())
}

pub(super) async fn reconcile_upstream(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _args: &Map<String, Value>,
    _request_id: &str,
) -> Result<(Value, bool), McpError> {
    Err(not_served())
}

/// `None` for a node with no mark and no rows, so existing payloads keep their exact shape.
pub(super) fn node_json(_state: &DaemonState, _node_id: &str) -> Option<Value> {
    None
}

pub(super) fn speculative_lanes(
    _state: &DaemonState,
    _mission_id: &str,
    _selected: Option<&str>,
) -> Vec<Value> {
    Vec::new()
}

/// `(hint, args)` for the first thing the lane needs.
pub(super) fn lane_step(_state: &DaemonState, _node_id: &str) -> Option<(String, Value)> {
    None
}
