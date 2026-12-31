use akort_proto::v1;
use serde_json::{Map, Value};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::receipt_to_json;
use crate::mcp::tools::parse::{parse_context_policy, parse_steer_method, parse_watcher_action};
use crate::mcp::tools::{
    build_meta, default_target, opt_ref, opt_str, reject_unknown_keys, req_str,
};

pub(super) async fn dispatch_agent_control(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "agent_id",
            "thread_id",
            "turn_id",
            "message_ref",
            "checkpoint_ref",
            "scope_ref",
            "context_policy",
            "steer_method",
            "promote_item_id",
            "mission_id",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    let agent_id = opt_str(args, "agent_id")?;
    let thread_id = opt_str(args, "thread_id")?;
    let turn_id = opt_str(args, "turn_id")?;
    let mission_override = opt_str(args, "mission_id")?;
    let target = default_target(
        daemon,
        actor,
        mission_override,
        None,
        thread_id,
        turn_id,
        agent_id,
    );
    let meta = build_meta(request_id, actor, target, 0);
    let receipt = match action {
        "send" => {
            let message_ref = opt_ref(args, "message_ref")?
                .ok_or_else(|| McpError::InvalidArgument("message_ref is required".into()))?;
            daemon
                .submit(
                    actor,
                    v1::SendRequest {
                        meta,
                        message_ref: Some(message_ref),
                        citations: Vec::new(),
                        delivery_mode: None,
                        fresh_context: false,
                        expected_turn_id: None,
                        attachment_refs: Vec::new(),
                    },
                )
                .await?
        }
        "queue" => {
            let message_ref = opt_ref(args, "message_ref")?
                .ok_or_else(|| McpError::InvalidArgument("message_ref is required".into()))?;
            daemon
                .submit(
                    actor,
                    v1::SendRequest {
                        meta,
                        message_ref: Some(message_ref),
                        citations: Vec::new(),
                        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
                        fresh_context: false,
                        expected_turn_id: None,
                        attachment_refs: Vec::new(),
                    },
                )
                .await?
        }
        "steer" => {
            let method = opt_str(args, "steer_method")?
                .map(parse_steer_method)
                .transpose()?
                .unwrap_or(v1::SteerMethod::SendNow);
            let message_ref = opt_ref(args, "message_ref")?;
            let promote_item_id = opt_str(args, "promote_item_id")?.map(str::to_owned);
            daemon
                .submit(
                    actor,
                    v1::SteerRequest {
                        meta,
                        turn_id: turn_id.unwrap_or_default().to_owned(),
                        method: Some(method as i32),
                        message_ref,
                        promote_item_id,
                    },
                )
                .await?
        }
        "resume" => {
            let checkpoint_ref = opt_ref(args, "checkpoint_ref")?;
            daemon
                .submit(
                    actor,
                    v1::ResumeAgentRequest {
                        meta,
                        checkpoint_ref,
                    },
                )
                .await?
        }
        "restart" => {
            let policy = opt_str(args, "context_policy")?
                .map(parse_context_policy)
                .transpose()?
                .unwrap_or(v1::ContextPolicy::Compact);
            daemon
                .submit(
                    actor,
                    v1::RestartAgentRequest {
                        meta,
                        context_policy: Some(policy as i32),
                    },
                )
                .await?
        }
        "stop" => {
            daemon
                .submit(
                    actor,
                    v1::StopAgentRequest {
                        meta,
                        turn_id: turn_id.unwrap_or_default().to_owned(),
                    },
                )
                .await?
        }
        "stop_subtree" => {
            let scope_ref = opt_ref(args, "scope_ref")?;
            daemon
                .submit(actor, v1::StopSubtreeRequest { meta, scope_ref })
                .await?
        }
        "stop_all" => {
            let scope_ref = opt_ref(args, "scope_ref")?;
            daemon
                .submit(actor, v1::StopAllRequest { meta, scope_ref })
                .await?
        }
        "pause_tree" => daemon.submit(actor, v1::PauseTreeRequest { meta }).await?,
        "resume_tree" => daemon.submit(actor, v1::ResumeTreeRequest { meta }).await?,
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown agent_control action {other:?}"
            )));
        }
    };
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_watcher_set(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &["action", "watcher_id", "rule_ref", "client_request_id"],
    )?;
    let action = parse_watcher_action(req_str(args, "action")?)?;
    let watcher_id = opt_str(args, "watcher_id")?;
    let rule_ref = opt_ref(args, "rule_ref")?;
    let target = default_target(daemon, actor, None, None, None, None, watcher_id);
    let receipt = daemon
        .submit(
            actor,
            v1::SetWatcherRequest {
                meta: build_meta(request_id, actor, target, 0),
                rule_ref,
                action: Some(action as i32),
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}
