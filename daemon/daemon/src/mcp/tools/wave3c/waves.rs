//! Wave 3C wave tools: wave management, watcher notifications and subtree reads.

use std::collections::BTreeSet;

use super::super::*;

/// Parses every supplied wave write field so malformed input is INVALID_ARGUMENT, not UNSUPPORTED.
fn validate_wave_write_args(args: &Map<String, Value>) -> Result<(), McpError> {
    if let Some(rule) = opt_str(args, "rule")? {
        match rule {
            "all" | "any" | "quorum" => {}
            other => {
                return Err(McpError::InvalidArgument(format!(
                    "unknown wave rule {other:?}"
                )));
            }
        }
    }
    if let Some(policy) = opt_str(args, "failure_policy")? {
        match policy {
            "fail_fast" | "wait_all_terminal" | "require_excuse" => {}
            other => {
                return Err(McpError::InvalidArgument(format!(
                    "unknown wave failure_policy {other:?}"
                )));
            }
        }
    }
    opt_u64(args, "expected_count")?;
    opt_u64(args, "expected_generation")?;
    Ok(())
}

fn actor_agent_id(actor: &Actor) -> Option<&str> {
    match &actor.kind {
        ActorKind::Agent { agent_id, .. } => Some(agent_id.as_str()),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
    }
}

fn wave_json(w: &v1::Wave) -> Value {
    json!({
        "wave_id": ref_id(&w.r#ref),
        "parent_id": w.parent_id,
        "generation": w.generation,
        "finished_count": w.finished_count,
        "required_count": w.required_count,
        "sealed": w.sealed,
        "woken": w.wake_receipt.is_some(),
    })
}

pub(in crate::mcp::tools) async fn dispatch_wave_manage(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "wave_id",
            "parent_id",
            "rule",
            "expected_count",
            "expected_generation",
            "failure_policy",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    let wave_id = opt_str(args, "wave_id")?.map(str::to_owned);
    let parent_id = opt_str(args, "parent_id")?.map(str::to_owned);
    match action {
        "list_members" => {
            let wid = wave_id
                .filter(|v| !v.is_empty())
                .ok_or_else(|| McpError::InvalidArgument("wave_id is required".into()))?;
            let wid_clone = wid.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::Waves {
                        parent_id: None,
                        wave_id: Some(wid),
                    },
                    move |state, viewer| {
                        let members: Vec<Value> = state
                            .tables
                            .agents
                            .iter()
                            .filter(|(_, agent)| {
                                agent.wave_id.as_deref() == Some(wid_clone.as_str())
                                    && authz::agent_can_see_wave_member(state, viewer, &wid_clone)
                            })
                            .map(|(id, agent)| {
                                json!({
                                    "agent_id": id,
                                    "wave_id": wid_clone,
                                    "state": agent_state_label(agent.state),
                                    "finished": matches!(
                                        crate::state::agent_state(agent),
                                        Some(v1::AgentState::Done)
                                    ),
                                })
                            })
                            .collect();
                        let wave_row = state.get::<v1::Wave>(&wid_clone);
                        let wave_generation = wave_row.map(|w| w.generation);
                        let wave = wave_row.map(|w| {
                            json!({
                                "wave_id": wid_clone,
                                "parent_id": w.parent_id,
                                "generation": w.generation,
                                "finished_count": w.finished_count,
                                "required_count": w.required_count,
                                "sealed": w.sealed,
                                "woken": w.wake_receipt.is_some(),
                            })
                        });
                        json!({
                            "wave": wave,
                            "wave_generation": wave_generation,
                            "members": members,
                        })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "list" => {
            let parent_filter = parent_id.clone();
            let wave_filter = wave_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::Waves { parent_id, wave_id },
                    move |state, viewer| {
                        let waves: Vec<Value> = state
                            .tables
                            .waves
                            .values()
                            .filter(|w| {
                                parent_filter.as_deref().is_none_or(|p| w.parent_id == p)
                                    && wave_filter
                                        .as_deref()
                                        .is_none_or(|id| ref_id(&w.r#ref) == id)
                                    && authz::agent_can_see_agent(state, viewer, &w.parent_id)
                            })
                            .map(wave_json)
                            .collect();
                        json!({ "waves": waves })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "open" => {
            let parent_id = parent_id
                .or_else(|| actor_agent_id(actor).map(str::to_owned))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| McpError::InvalidArgument("parent_id is required".into()))?;
            validate_wave_write_args(args)?;
            let request_id = resolve_request_id(args)?;
            let rule = opt_str(args, "rule")?.map(|rule| match rule {
                "any" => v1::WaveRule::Any,
                "quorum" => v1::WaveRule::Quorum,
                _ => v1::WaveRule::All,
            });
            let failure_policy = opt_str(args, "failure_policy")?.map(|policy| match policy {
                "wait_all_terminal" => v1::WaveFailurePolicy::WaitAllTerminal,
                "require_excuse" => v1::WaveFailurePolicy::RequireExcuse,
                _ => v1::WaveFailurePolicy::FailFast,
            });
            let wave_id = wave_id.unwrap_or_default();
            let target = default_target(daemon, actor, None, None, None, None, Some(&parent_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::OpenWaveRequest {
                        meta: build_meta(&request_id, actor, target, 0),
                        wave_id,
                        parent_id,
                        rule: rule.map(|r| r as i32),
                        expected_count: opt_u64(args, "expected_count")?,
                        failure_policy: failure_policy.map(|p| p as i32),
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "seal" => {
            let wave_id = wave_id
                .filter(|v| !v.is_empty())
                .ok_or_else(|| McpError::InvalidArgument("wave_id is required".into()))?;
            validate_wave_write_args(args)?;
            let expected_generation = match opt_u64(args, "expected_generation")? {
                Some(generation) => generation,
                None => daemon
                    .read(|state| state.get::<v1::Wave>(&wave_id).map(|w| w.generation))
                    .unwrap_or(0),
            };
            let request_id = resolve_request_id(args)?;
            let target = default_target(daemon, actor, None, None, None, None, Some(&wave_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::SealWaveRequest {
                        meta: build_meta(&request_id, actor, target, 0),
                        wave_id,
                        expected_generation,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown wave_manage action {other:?}"
        ))),
    }
}

pub(in crate::mcp::tools) async fn dispatch_subtree_read(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &["action", "root_id", "agent_id", "min_depth", "max_depth"],
    )?;
    let action = opt_str(args, "action")?.unwrap_or("subtree");
    let default_self = actor_agent_id(actor);
    match action {
        "subtree" => {
            let root_id = opt_str(args, "root_id")?
                .or(default_self)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| McpError::InvalidArgument("root_id is required".into()))?
                .to_owned();
            let min_depth = opt_u32(args, "min_depth")?.unwrap_or(0);
            let max_depth = opt_u32(args, "max_depth")?.unwrap_or(0);
            let root_for_read = root_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::Subtree { root_id },
                    move |state, viewer| {
                        let mut rows: Vec<(u32, u64, String, Value)> =
                            mission::descendants(state, &root_for_read)
                                .into_iter()
                                .filter(|(_, depth)| {
                                    *depth >= min_depth && (max_depth == 0 || *depth <= max_depth)
                                })
                                .filter(|(id, _)| authz::agent_can_see_agent(state, viewer, id))
                                .filter_map(|(id, depth)| {
                                    let ordinal = state
                                        .internal
                                        .agents
                                        .get(&id)
                                        .map(|m| m.ordinal)
                                        .unwrap_or(0);
                                    state.get::<v1::Agent>(&id).map(|agent| {
                                        (depth, ordinal, id, serialize_agent(agent, Some(depth)))
                                    })
                                })
                                .collect();
                        rows.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
                        let agents: Vec<Value> = rows.into_iter().map(|(_, _, _, v)| v).collect();
                        json!({ "root_id": root_for_read, "agents": agents })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "ancestors" => {
            let agent_id = opt_str(args, "agent_id")?
                .or(default_self)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| McpError::InvalidArgument("agent_id is required".into()))?
                .to_owned();
            let target_agent = agent_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::Ancestors { agent_id },
                    move |state, viewer| {
                        let mut ancestors = Vec::new();
                        let mut cursor = state
                            .get::<v1::Agent>(&target_agent)
                            .and_then(|a| a.parent_id.clone());
                        let mut depth = 0u32;
                        while let Some(parent_id) = cursor {
                            let Some(parent) = state.get::<v1::Agent>(&parent_id) else {
                                break;
                            };
                            depth += 1;
                            if authz::agent_can_see_agent(state, viewer, &parent_id) {
                                ancestors.push(serialize_agent(parent, Some(depth)));
                            }
                            cursor = parent.parent_id.clone();
                            if depth > 10_000 {
                                break;
                            }
                        }
                        json!({ "agent_id": target_agent, "ancestors": ancestors })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "list_waves" => {
            let root_id = opt_str(args, "root_id")?
                .or(default_self)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::Waves {
                        parent_id: root_id.clone(),
                        wave_id: None,
                    },
                    move |state, viewer| {
                        let parents: Option<BTreeSet<String>> = root_id.as_deref().map(|root| {
                            mission::descendants(state, root)
                                .into_iter()
                                .map(|(id, _)| id)
                                .chain([root.to_owned()])
                                .collect()
                        });
                        let waves: Vec<Value> = state
                            .tables
                            .waves
                            .values()
                            .filter(|w| {
                                parents
                                    .as_ref()
                                    .is_none_or(|set| set.contains(&w.parent_id))
                                    && authz::agent_can_see_agent(state, viewer, &w.parent_id)
                            })
                            .map(wave_json)
                            .collect();
                        json!({ "root_id": root_id, "waves": waves })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown subtree_read action {other:?}"
        ))),
    }
}

pub(in crate::mcp::tools) async fn dispatch_watcher_notify(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "watcher_id",
            "watcher_generation",
            "trigger_key",
            "notification_idempotency_key",
            "result_ref",
            "client_request_id",
        ],
    )?;
    let watcher_id = req_str(args, "watcher_id")?.to_owned();
    let watcher_generation = req_u64(args, "watcher_generation")?;
    let trigger_key = req_str(args, "trigger_key")?.to_owned();
    let notification_idempotency_key = opt_str(args, "notification_idempotency_key")?
        .filter(|key| !key.is_empty())
        .unwrap_or(&trigger_key)
        .to_owned();
    let result_ref = opt_ref(args, "result_ref")?;
    let target = default_target(daemon, actor, None, None, None, None, Some(&watcher_id));
    let receipt = daemon
        .submit(
            actor,
            v1::NotifyWatcherParentRequest {
                meta: build_meta(request_id, actor, target, 0),
                watcher_id,
                watcher_generation,
                trigger_key,
                notification_idempotency_key,
                result_ref,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

#[cfg(test)]
mod tests {
    use super::super::super::handlers::dispatch_tests::open_daemon;
    use super::super::super::*;
    use crate::fixture::ids;
    use crate::mcp::catalog::{Access, McpTool};
    use crate::mcp::tools::test_support::live_agent;

    #[tokio::test]
    async fn wave_seal_defaults_expected_generation_and_preserves_cas_and_validation() {
        let (daemon, dir) = open_daemon("wave-seal-opt-gen");
        let lead = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
        crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
        let sibling = live_agent(&daemon, ids::AGENT_CLIENT, "lead").await;

        let opened = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::WaveManage,
            Access::Full,
            &json!({ "action": "open" }),
        )
        .await
        .expect("open wave");
        assert_eq!(opened["phase"], "completed", "{opened}");
        let wave_id = opened["result"]["id"].as_str().expect("wave id").to_owned();

        daemon
            .host({
                let wave_id = wave_id.clone();
                move |tx| {
                    let mut member = tx
                        .get::<v1::Agent>(ids::AGENT_EVENTS)
                        .cloned()
                        .expect("member");
                    member.wave_id = Some(wave_id.clone());
                    tx.put(member);
                    tx.internal()
                        .wave_meta
                        .entry(wave_id)
                        .or_default()
                        .member_count = 1;
                    Ok(())
                }
            })
            .await
            .expect("host")
            .expect("attach member");

        let listed = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::WaveManage,
            Access::Full,
            &json!({ "action": "list_members", "wave_id": wave_id }),
        )
        .await
        .expect("list members");
        assert_eq!(listed["wave_generation"], 1, "{listed}");
        assert_eq!(listed["wave"]["generation"], 1, "{listed}");

        let bad_type = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::WaveManage,
            Access::Full,
            &json!({ "action": "seal", "wave_id": wave_id, "expected_generation": "one" }),
        )
        .await
        .expect_err("non-integer generation");
        assert_eq!(bad_type.code(), "INVALID_ARGUMENT");

        let conflict = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::WaveManage,
            Access::Full,
            &json!({ "action": "seal", "wave_id": wave_id, "expected_generation": 99 }),
        )
        .await
        .expect("wrong explicit generation yields revision conflict receipt");
        assert_eq!(conflict["phase"], "rejected", "{conflict}");
        assert_eq!(conflict["issue"]["code"], "ISSUE_CODE_REVISION_CONFLICT");

        let denied = dispatch_mcp_tool(
            &daemon,
            &sibling,
            McpTool::WaveManage,
            Access::Full,
            &json!({ "action": "seal", "wave_id": wave_id }),
        )
        .await
        .expect_err("sibling cannot seal");
        assert_eq!(denied.code(), "PERMISSION_DENIED");

        let sealed = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::WaveManage,
            Access::Full,
            &json!({ "action": "seal", "wave_id": wave_id }),
        )
        .await
        .expect("seal omitting expected_generation uses live generation");
        assert_eq!(sealed["phase"], "completed", "{sealed}");
        assert!(
            daemon.read(|state| state.get::<v1::Wave>(&wave_id).is_some_and(|w| w.sealed)),
            "wave should be sealed"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
