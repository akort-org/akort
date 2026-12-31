use akort_proto::v1;
use serde_json::{Map, Value};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::receipt_to_json;
use crate::mcp::tools::parse::parse_todo_action;
use crate::mcp::tools::{
    build_meta, default_target, opt_str, reject_unknown_keys, req_str, req_u64,
};

pub(super) async fn dispatch_todo_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "todo_id",
            "action",
            "expected_revision",
            "reason",
            "unblock_when",
            "client_request_id",
        ],
    )?;
    let todo_id = req_str(args, "todo_id")?.to_owned();
    let action = parse_todo_action(req_str(args, "action")?)?;
    let expected_revision = req_u64(args, "expected_revision")?;
    let reason = opt_str(args, "reason")?.map(str::to_owned);
    let unblock_when = opt_str(args, "unblock_when")?.map(str::to_owned);
    let target = default_target(daemon, actor, None, None, None, None, Some(&todo_id));
    let receipt = daemon
        .submit(
            actor,
            v1::UpdateTodoRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                todo_id,
                action: Some(action as i32),
                reason,
                unblock_when,
                title: String::new(),
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}
