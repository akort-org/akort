//! Wave 3C mission-control tools: stage updates, parent questions and escalations.

use super::super::*;

pub(in crate::mcp::tools) async fn dispatch_stage_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "check_id",
            "evidence_ref",
            "waive_reason",
            "expected_revision",
            "client_request_id",
        ],
    )?;
    let check_id = req_str(args, "check_id")?.to_owned();
    let evidence_ref = opt_ref(args, "evidence_ref")?;
    let waive_reason = opt_str(args, "waive_reason")?.map(str::to_owned);
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, None, None, None, None, Some(&check_id));
    let receipt = daemon
        .submit(
            actor,
            v1::UpdateStageRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                check_id,
                evidence_ref,
                waive_reason,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

pub(in crate::mcp::tools) async fn dispatch_ask_parent(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    match opt_str(args, "action")?.unwrap_or("ask") {
        "ask" => {
            reject_unknown_keys(args, &["action", "context_ref", "client_request_id"])?;
            let context_ref = opt_ref(args, "context_ref")?;
            let self_agent = match &actor.kind {
                ActorKind::Agent { agent_id, .. } => Some(agent_id.as_str()),
                ActorKind::Owner | ActorKind::Device => None,
                ActorKind::Bridge { .. } => None,
            };
            let target = default_target(daemon, actor, None, None, None, None, self_agent);
            let receipt = daemon
                .submit(
                    actor,
                    v1::AskParentRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        context_ref,
                        question: String::new(),
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "answer" => submit_answer(daemon, actor, args, request_id).await,
        other => Err(McpError::InvalidArgument(format!(
            "unknown ask_parent action {other:?}"
        ))),
    }
}

/// Builds `AnswerRequest` from the arguments alone, so a retry with the same `client_request_id` replays.
async fn submit_answer(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "request_id",
            "option_key",
            "answer_ref",
            "expected_revision",
            "client_request_id",
        ],
    )?;
    let owner_request_id = req_str(args, "request_id")?.to_owned();
    let answer = match (opt_str(args, "option_key")?, opt_ref(args, "answer_ref")?) {
        (Some(key), None) if !key.is_empty() => {
            v1::request_answer::Answer::OptionKey(key.to_owned())
        }
        (None, Some(custom)) => v1::request_answer::Answer::CustomRef(custom),
        _ => {
            return Err(McpError::InvalidArgument(
                "answer needs exactly one of option_key or answer_ref".into(),
            ));
        }
    };
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, None, None, None, None, None);
    let receipt = daemon
        .submit(
            actor,
            v1::AnswerRequestRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                request_id: owner_request_id,
                answer: Some(v1::RequestAnswer {
                    answer: Some(answer),
                }),
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

pub(in crate::mcp::tools) async fn dispatch_escalate(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    match opt_str(args, "action")?.unwrap_or("escalate") {
        "escalate" => {
            reject_unknown_keys(
                args,
                &["action", "request_id", "entity_id", "client_request_id"],
            )?;
            let owner_request_id = req_str(args, "request_id")?.to_owned();
            let entity_id = opt_str(args, "entity_id")?;
            let target = default_target(daemon, actor, None, None, None, None, entity_id);
            let receipt = daemon
                .submit(
                    actor,
                    v1::EscalateRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        request_id: owner_request_id,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "answer" => submit_answer(daemon, actor, args, request_id).await,
        other => Err(McpError::InvalidArgument(format!(
            "unknown escalate action {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::handlers::dispatch_tests::open_daemon;
    use super::super::super::*;
    use crate::fixture::ids;
    use crate::mcp::catalog::{Access, McpTool};

    #[tokio::test]
    async fn review_delta_is_served_for_owner_and_root() {
        let (daemon, dir) = open_daemon("review-delta");
        let node = |id: &str| daemon.read(|s| s.get::<v1::PlanNode>(id).cloned().expect("node"));
        let delta = |id: &str| {
            let current = node(id);
            json!({
                "action": "review_delta",
                "node_id": id,
                "structural_revision": current.structural_revision,
                "review_generation": current.review_generation,
                "decision": "reject"
            })
        };
        let owner = Actor::owner();
        let authority = crate::mcp::auth::McpTokenAuthority::new().expect("authority");
        let (epoch, pin) = daemon.read(|s| {
            (
                s.internal.missions[ids::MISSION_LIVE].owner_epoch,
                s.get::<v1::Pin>(ids::AGENT_COORDINATOR)
                    .map_or(0, |p| p.generation),
            )
        });
        let minted = authority
            .mint_agent_token(
                &daemon,
                crate::mcp::auth::MintTokenSpec {
                    agent_id: ids::AGENT_COORDINATOR.into(),
                    role_key: "coordinator".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: epoch,
                    pin_generation: pin,
                },
            )
            .await
            .expect("mint root token");
        let root = authority
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect("root token");
        for (actor, id) in [
            (&owner, ids::NODE_MAP_VIEW),
            (&root, ids::NODE_ROUTE_REPLAY),
        ] {
            let before = node(id).review_generation;
            let payload = dispatch_mcp_tool(
                &daemon,
                actor,
                McpTool::PlanManage,
                Access::Full,
                &delta(id),
            )
            .await
            .expect("review_delta served");
            assert!(!payload_is_error(&payload), "{id}: {payload}");
            assert_eq!(node(id).review_generation, before + 1, "{id} re-review");
        }
        let err = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "review_delta" }),
        )
        .await
        .expect_err("invalid arguments");
        assert_eq!(err.code(), "INVALID_ARGUMENT");
        let open = |extra: Value| {
            let mut args = json!({ "action": "open", "parent_id": ids::AGENT_COORDINATOR });
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            args
        };
        let notify = |result_ref: Value| {
            json!({
                "watcher_id": "w",
                "watcher_generation": 1,
                "trigger_key": "k",
                "result_ref": result_ref
            })
        };
        let malformed = [
            (McpTool::WaveManage, open(json!({ "rule": "most" }))),
            (McpTool::WaveManage, open(json!({ "expected_count": -1 }))),
            (
                McpTool::WaveManage,
                open(json!({ "failure_policy": "retry" })),
            ),
            (
                McpTool::WaveManage,
                json!({ "action": "seal", "wave_id": "w", "expected_generation": "one" }),
            ),
            (
                McpTool::WatcherNotify,
                notify(json!({ "kind": "artifacts" })),
            ),
            (McpTool::WatcherNotify, notify(json!("not-a-ref"))),
        ];
        for (tool, args) in &malformed {
            let err = dispatch_mcp_tool(&daemon, &owner, *tool, Access::Full, args)
                .await
                .expect_err("malformed");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{} {args}", tool.name());
        }
        for (tool, action) in [
            (McpTool::PlanManage, "list_nodes"),
            (McpTool::ContractManage, "list"),
            (McpTool::WaveManage, "list"),
        ] {
            let outcome = dispatch_mcp_tool(
                &daemon,
                &owner,
                tool,
                Access::ReadOnly,
                &json!({ "action": action }),
            )
            .await;
            assert!(
                !matches!(&outcome, Err(McpError::Unsupported(_))),
                "{} {action} stays served: {outcome:?}",
                tool.name()
            );
        }
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
