use akort_daemon_authz::authz::{self, ReadScope};
use akort_daemon_plan_engine::plan_engine;
use akort_proto::v1;
use serde_json::{Map, Value, json};

use super::lane::attach_not_launched;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::inputs::CompactSelectionInput;
use crate::mcp::tools::labels::{receipt_to_json, serialize_finding, serialize_node};
use crate::mcp::tools::parse::parse_delta_decision;
use crate::mcp::tools::{
    JsonRef, build_meta, default_target, opt_ref, opt_str, opt_u64, reject_unknown_keys, req_str,
    req_u64,
};
use crate::state::ref_id;

pub(super) async fn dispatch_plan_read(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &["view", "mission_id", "node_id", "repo_id"])?;
    let view = req_str(args, "view")?;
    let mission_id = opt_str(args, "mission_id")?.map(str::to_owned);
    let node_id = opt_str(args, "node_id")?.map(str::to_owned);
    let repo_id = opt_str(args, "repo_id")?.map(str::to_owned);
    let env_id = daemon.environment_id().to_owned();
    let scope = ReadScope::Plan {
        mission_id: mission_id.clone(),
        node_id: node_id.clone(),
    };
    let payload = match view {
        "nodes" => {
            daemon
                .read_visible(actor, scope, move |state, viewer| {
                    let rows: Vec<Value> = state
                        .tables
                        .plan_nodes
                        .values()
                        .filter(|node| {
                            mission_id.as_deref().is_none_or(|m| {
                                state
                                    .internal
                                    .nodes
                                    .get(&node.id)
                                    .is_some_and(|meta| meta.mission_id == m)
                            }) && node_id.as_deref().is_none_or(|nid| node.id == nid)
                                && authz::agent_can_see_node(state, viewer, &node.id)
                        })
                        .map(|node| serialize_node(state, node))
                        .collect();
                    json!({ "view": "nodes", "nodes": rows })
                })
                .await?
        }
        "edges" => {
            daemon
                .read_visible(actor, scope, move |state, viewer| {
                    let rows: Vec<Value> = state
                        .tables
                        .edges
                        .values()
                        .filter(|edge| {
                            authz::agent_can_see_edge(state, viewer, edge)
                                && node_id.as_deref().is_none_or(|nid| {
                                    edge.prerequisite_id == nid || edge.dependent_id == nid
                                })
                        })
                        .map(|edge| {
                            json!({
                                "edge_id": ref_id(&edge.r#ref),
                                "prerequisite_id": edge.prerequisite_id,
                                "dependent_id": edge.dependent_id,
                                "required_output": edge.required_output,
                            })
                        })
                        .collect();
                    json!({ "view": "edges", "edges": rows })
                })
                .await?
        }
        "findings" => {
            daemon
                .read_visible(actor, scope, move |state, viewer| {
                    let rows: Vec<Value> = state
                        .tables
                        .findings
                        .values()
                        .filter(|finding| {
                            node_id.as_deref().is_none_or(|lane| {
                                finding.lane_id == lane || finding.source_lane_id == lane
                            }) && authz::agent_can_see_node(state, viewer, &finding.lane_id)
                        })
                        .map(serialize_finding)
                        .collect();
                    json!({ "view": "findings", "findings": rows })
                })
                .await?
        }
        "lane_gate" => {
            let nid = node_id.clone().filter(|v| !v.is_empty()).ok_or_else(|| {
                McpError::InvalidArgument("node_id is required for lane_gate".into())
            })?;
            let target = default_target(
                daemon,
                actor,
                mission_id.as_deref(),
                Some(&nid),
                None,
                None,
                None,
            );
            let gate_json = crate::internal::read_pinned(
                daemon,
                actor,
                scope,
                authz::UnknownBridge::Unauthenticated,
                move |state, _, sql| {
                    let Some((gate, blockers)) =
                        plan_engine::lane_gate_with_blockers(state, sql, &env_id, &target)?
                    else {
                        return Ok(None);
                    };
                    let blockers: Vec<Value> = blockers
                        .into_iter()
                        .map(|b| {
                            json!({
                                "blocker_id": ref_id(&b.r#ref),
                                "reason_code": b.reason_code,
                                "blocking": b.blocking.as_ref().map(JsonRef::from),
                            })
                        })
                        .collect();
                    Ok(Some(json!({
                        "view": "lane_gate",
                        "node_id": nid,
                        "eligible": gate.eligible,
                        "target_revision": gate.target_revision,
                        "head_sha": gate.head_sha,
                        "blocker_count": gate.blocker_count,
                        "blockers": blockers,
                    })))
                },
                |gate, _| Ok(gate),
            )
            .await?;
            gate_json.ok_or_else(|| McpError::NotFound("lane not found".into()))?
        }
        "file_locks" => {
            daemon
                .read_visible(actor, scope, move |state, viewer| {
                    let rows: Vec<Value> = state
                        .tables
                        .file_locks
                        .values()
                        .filter(|lock| {
                            repo_id.as_deref().is_none_or(|r| lock.repo_id == r)
                                && node_id.as_deref().is_none_or(|n| lock.holder_lane_id == n)
                                && authz::agent_can_see_node(state, viewer, &lock.holder_lane_id)
                        })
                        .map(|lock| {
                            json!({
                                "lock_id": ref_id(&lock.r#ref),
                                "repo_id": lock.repo_id,
                                "canonical_path": lock.canonical_path,
                                "holder_lane_id": lock.holder_lane_id,
                                "ownership_version": lock.ownership_version,
                                "grant_ref": lock.grant_ref.as_ref().map(JsonRef::from),
                            })
                        })
                        .collect();
                    json!({ "view": "file_locks", "file_locks": rows })
                })
                .await?
        }
        "milestones" => {
            daemon
                .read_visible(actor, scope, move |state, viewer| {
                    let rows: Vec<Value> = state
                        .tables
                        .milestones
                        .values()
                        .filter(|ms| authz::agent_can_see_node(state, viewer, &ms.boundary_node_id))
                        .map(|ms| {
                            json!({
                                "milestone_id": ref_id(&ms.r#ref),
                                "title": ms.title,
                                "boundary_node_id": ms.boundary_node_id,
                                "archived_count": ms.archived_count,
                                "live_blocker_count": ms.live_blocker_count,
                            })
                        })
                        .collect();
                    json!({ "view": "milestones", "milestones": rows })
                })
                .await?
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown plan_read view {other:?}"
            )));
        }
    };
    Ok((payload, false))
}

pub(super) async fn dispatch_plan_validate(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &["action", "mission_id", "client_request_id"])?;
    let mission_override = opt_str(args, "mission_id")?;
    let target = default_target(daemon, actor, mission_override, None, None, None, None);
    let mission_id = target
        .mission_id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| McpError::InvalidArgument("mission_id is required".into()))?;
    let scope = ReadScope::Plan {
        mission_id: Some(mission_id.clone()),
        node_id: None,
    };
    let payload = daemon
        .read_visible(actor, scope, move |state, viewer| {
            plan_engine::shape::validate_plan_visible(state, viewer, &mission_id)
        })
        .await?
        .map_err(|rejection| McpError::from_issue(rejection.issue()))?;
    Ok((payload, false))
}

pub(super) async fn dispatch_plan_edit(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "node_id",
            "expected_revision",
            "patch_ref",
            "selection_ref",
            "structural_revision",
            "review_generation",
            "decision",
            "mission_id",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    let node_id = opt_str(args, "node_id")?;
    let mission_override = opt_str(args, "mission_id")?;
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, mission_override, node_id, None, None, None);
    let mission_id = target.mission_id.clone();
    let meta = build_meta(request_id, actor, target, expected_revision);
    let receipt = match action {
        "edit_node" => {
            let patch_ref = opt_ref(args, "patch_ref")?
                .ok_or_else(|| McpError::InvalidArgument("patch_ref is required".into()))?;
            daemon
                .submit(
                    actor,
                    v1::EditNodeRequest {
                        meta,
                        patch_ref: Some(patch_ref),
                    },
                )
                .await?
        }
        "run_ready" => {
            let selection_ref = opt_ref(args, "selection_ref")?;
            let receipt = daemon
                .submit(
                    actor,
                    v1::RunReadyRequest {
                        meta,
                        selection_ref: selection_ref.clone(),
                    },
                )
                .await?;
            let (mut payload, is_error) = receipt_to_json(&receipt);
            if !is_error {
                attach_not_launched(&receipt, &mut payload);
                super::pipelining::attach_speculative_lanes(
                    daemon,
                    actor,
                    mission_id.as_deref(),
                    selection_ref.as_ref(),
                    &mut payload,
                );
            }
            return Ok((payload, is_error));
        }
        "review_delta" => {
            let structural_revision = req_u64(args, "structural_revision")?;
            let review_generation = req_u64(args, "review_generation")?;
            let decision = parse_delta_decision(req_str(args, "decision")?)?;
            daemon
                .submit(
                    actor,
                    v1::ReviewDeltaRequest {
                        meta,
                        structural_revision,
                        review_generation,
                        decision: Some(decision as i32),
                    },
                )
                .await?
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown plan_edit action {other:?}"
            )));
        }
    };
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_plan_compact(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "milestone_id",
            "selection",
            "selection_ref",
            "mission_id",
            "client_request_id",
        ],
    )?;
    let milestone_id = req_str(args, "milestone_id")?.to_owned();
    let selection_ref = opt_ref(args, "selection_ref")?;
    let selection: Vec<v1::NodeRevisionPrecondition> = match args.get("selection") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => {
            let parsed: Vec<CompactSelectionInput> = serde_json::from_value(raw.clone())
                .map_err(|err| McpError::InvalidArgument(format!("invalid selection: {err}")))?;
            parsed
                .into_iter()
                .map(|item| v1::NodeRevisionPrecondition {
                    node_id: item.node_id,
                    expected_revision: item.expected_revision,
                })
                .collect()
        }
    };
    let mission_override = opt_str(args, "mission_id")?;
    let target = default_target(daemon, actor, mission_override, None, None, None, None);
    let receipt = daemon
        .submit(
            actor,
            v1::CompactPlanRequest {
                meta: build_meta(request_id, actor, target, 0),
                milestone_id,
                selection,
                selection_ref,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}
