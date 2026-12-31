use akort_proto::v1;
use serde_json::{Map, Value, json};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::receipt_to_json;
use crate::mcp::tools::{build_meta, default_target, reject_unknown_keys, req_str};

pub(super) async fn dispatch_attach_design(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &["node_id", "path", "client_request_id"])?;
    let node_id = req_str(args, "node_id")?;
    let path = req_str(args, "path")?;
    check_path(path)?;
    let target = default_target(daemon, actor, None, Some(node_id), None, None, None);
    let meta = build_meta(request_id, actor, target, 0)
        .ok_or_else(|| McpError::Internal("the command has no metadata".into()))?;
    let receipt = daemon
        .attach_workspace_design(actor, meta, path.to_owned())
        .await?;
    let (mut payload, is_error) = receipt_to_json(&receipt);
    if !is_error {
        payload["design_revision"] = json!(receipt.revision);
        payload["status"] = json!("waiting for the owner's decision");
    }
    Ok((payload, is_error))
}

/// The daemon's own rule, plus the Windows forms that it reads as plain file names.
fn check_path(path: &str) -> Result<(), McpError> {
    if path.contains('\\') {
        return Err(McpError::InvalidArgument(
            "path is invalid: must use / and no backslash".into(),
        ));
    }
    if matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()) {
        return Err(McpError::InvalidArgument(
            "path is invalid: must be repo-relative, without a drive prefix".into(),
        ));
    }
    akort_proto::validate_attach_design(&v1::AttachDesignRequest {
        source: Some(v1::attach_design_request::Source::Path(path.to_owned())),
        ..Default::default()
    })
    .map_err(|error| McpError::InvalidArgument(error.to_string()))
}
