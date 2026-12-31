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
    let action = parse_todo_action(req_str(args, "action")?)?;
    if action == v1::TodoAction::Add {
        return add_todo(daemon, actor, args, request_id).await;
    }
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

/// The receipt's `result.id` is the new todo's id.
async fn add_todo(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &["action", "title", "agent_id", "client_request_id"])?;
    let title = req_str(args, "title")?.to_owned();
    let agent_id = opt_str(args, "agent_id")?;
    let target = default_target(daemon, actor, None, None, None, None, agent_id);
    let receipt = daemon
        .submit(
            actor,
            v1::UpdateTodoRequest {
                meta: build_meta(request_id, actor, target, 0),
                action: Some(v1::TodoAction::Add as i32),
                title,
                ..Default::default()
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fixture::ids;
    use crate::mcp::catalog::{Access, McpTool};
    use crate::mcp::tools::handlers::dispatch_tests::open_daemon;
    use crate::mcp::tools::handlers::{dispatch_mcp_tool, payload_is_error};
    use crate::mcp::tools::test_support::live_agent;

    #[tokio::test]
    async fn add_creates_a_todo_and_the_other_actions_keep_their_arguments() {
        let (daemon, dir) = open_daemon("todo-add");
        let lead = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
        let call = |args: Value| {
            let (daemon, lead) = (&daemon, &lead);
            async move {
                dispatch_mcp_tool(daemon, lead, McpTool::TodoUpdate, Access::Full, &args).await
            }
        };
        for (args, owner) in [
            (
                json!({ "action": "add", "title": "Check the map" }),
                ids::AGENT_LOCATION_STREAM,
            ),
            (
                json!({ "action": "add", "title": "Check the map", "agent_id": ids::AGENT_EVENTS }),
                ids::AGENT_EVENTS,
            ),
        ] {
            let added = call(args).await.expect("add");
            assert!(!payload_is_error(&added), "{added}");
            let id = added["result"]["id"].as_str().expect("the new todo's id");
            let todo = daemon.read(|s| s.get::<v1::Todo>(id).cloned().expect("todo"));
            assert_eq!(
                (todo.agent_id.as_str(), todo.title.as_str()),
                (owner, "Check the map")
            );
            let started = call(json!({ "action": "start", "todo_id": id, "expected_revision": 1 }))
                .await
                .expect("start");
            assert!(!payload_is_error(&started), "{started}");
        }
        for (args, named) in [
            (json!({ "action": "add" }), "title"),
            (
                json!({ "action": "add", "title": "t", "todo_id": "x" }),
                "todo_id",
            ),
            (
                json!({ "action": "add", "title": "t", "expected_revision": 0 }),
                "expected_revision",
            ),
            (
                json!({ "action": "start", "expected_revision": 1 }),
                "todo_id",
            ),
            (
                json!({ "action": "start", "todo_id": "x" }),
                "expected_revision",
            ),
            (
                json!({ "action": "start", "todo_id": "x", "expected_revision": 1, "title": "t" }),
                "title",
            ),
            (
                json!({ "action": "start", "todo_id": "x", "expected_revision": 1, "agent_id": "a" }),
                "agent_id",
            ),
        ] {
            let err = call(args.clone()).await.expect_err("refused");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{args}");
            assert!(err.to_string().contains(named), "{args}: {err}");
        }
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
