//! Per-tool dispatch handlers for built-in MCP tools.

use super::wave3c;
use super::*;
use crate::mcp::catalog::{self, Access, McpTool};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ActionSpec {
    pub name: &'static str,
    pub mutating: bool,
    /// Only `Access::Full` callers may run it (e.g. triage, root-only plan deltas).
    pub full_only: bool,
}

const fn read_action(name: &'static str) -> ActionSpec {
    ActionSpec {
        name,
        mutating: false,
        full_only: false,
    }
}

const fn write_action(name: &'static str) -> ActionSpec {
    ActionSpec {
        name,
        mutating: true,
        full_only: false,
    }
}

const fn full_read_action(name: &'static str) -> ActionSpec {
    ActionSpec {
        name,
        mutating: false,
        full_only: true,
    }
}

const fn full_action(name: &'static str) -> ActionSpec {
    ActionSpec {
        name,
        mutating: true,
        full_only: true,
    }
}

const PLAN_ACTIONS: &[ActionSpec] = &[
    read_action("list_nodes"),
    read_action("list_edges"),
    read_action("list_findings"),
    read_action("list_file_locks"),
    read_action("list_milestones"),
    read_action("get_lane_gate"),
    read_action("lane_inspect"),
    read_action("validate"),
    write_action("edit_node"),
    write_action("run_ready"),
    write_action("commit_dag"),
    full_action("review_delta"),
    full_action("compact_plan"),
    full_action("adopt"),
];
const SCOPE_ACTIONS: &[ActionSpec] = &[
    read_action("get"),
    read_action("check_criteria"),
    write_action("update"),
];
const DOCS_ACTIONS: &[ActionSpec] = &[
    read_action("index"),
    read_action("for_files"),
    read_action("search"),
    read_action("read"),
    full_read_action("list_stale"),
    write_action("upsert"),
    write_action("mark_verified"),
    write_action("rebuild_index"),
];
const WAVE_ACTIONS: &[ActionSpec] = &[
    read_action("list"),
    read_action("list_members"),
    write_action("open"),
    write_action("seal"),
];
const ASK_PARENT_ACTIONS: &[ActionSpec] = &[write_action("ask"), write_action("answer")];
const ESCALATE_ACTIONS: &[ActionSpec] = &[write_action("escalate"), write_action("answer")];
const AGENT_CONTROL_ACTIONS: &[ActionSpec] = &[
    write_action("send"),
    write_action("queue"),
    write_action("steer"),
    write_action("resume"),
    write_action("restart"),
    write_action("stop"),
    write_action("stop_subtree"),
    write_action("pause_tree"),
    write_action("resume_tree"),
    full_action("stop_all"),
];
const SUBTREE_ACTIONS: &[ActionSpec] = &[
    read_action("subtree"),
    read_action("ancestors"),
    read_action("list_waves"),
    read_action("read_transcript"),
];
const FILE_GRANT_ACTIONS: &[ActionSpec] = &[write_action("grant"), write_action("release")];
const CONTRACT_ACTIONS: &[ActionSpec] = &[read_action("list"), write_action("publish")];
const LEASE_ACTIONS: &[ActionSpec] = &[
    read_action("list"),
    write_action("acquire"),
    write_action("release"),
    write_action("cancel_wait"),
];
const LANE_VERIFY_ACTIONS: &[ActionSpec] =
    &[read_action("get_attestation"), write_action("verify")];
const FINDING_ACTIONS: &[ActionSpec] = &[write_action("update"), full_action("triage")];
const LANE_COMPLETE_ACTIONS: &[ActionSpec] = &[
    write_action("mark_done"),
    write_action("land_lane"),
    write_action("retry_landing"),
    write_action("mark_code_ready"),
    write_action("reconcile_upstream"),
];
const PR_ACTIONS: &[ActionSpec] = &[
    read_action("list_prs"),
    read_action("list_checks"),
    read_action("list_threads"),
    write_action("reply"),
    write_action("resolve_thread"),
];

/// The `action` enum of each merged tool; `None` for single-purpose mutating tools.
pub(super) const fn tool_actions(tool: McpTool) -> Option<&'static [ActionSpec]> {
    match tool {
        McpTool::PlanManage => Some(PLAN_ACTIONS),
        McpTool::ScopeManage => Some(SCOPE_ACTIONS),
        McpTool::Docs => Some(DOCS_ACTIONS),
        McpTool::WaveManage => Some(WAVE_ACTIONS),
        McpTool::AskParent => Some(ASK_PARENT_ACTIONS),
        McpTool::Escalate => Some(ESCALATE_ACTIONS),
        McpTool::AgentControl => Some(AGENT_CONTROL_ACTIONS),
        McpTool::SubtreeRead => Some(SUBTREE_ACTIONS),
        McpTool::FileGrant => Some(FILE_GRANT_ACTIONS),
        McpTool::ContractManage => Some(CONTRACT_ACTIONS),
        McpTool::LeaseManage => Some(LEASE_ACTIONS),
        McpTool::LaneVerify => Some(LANE_VERIFY_ACTIONS),
        McpTool::FindingManage => Some(FINDING_ACTIONS),
        McpTool::LaneComplete => Some(LANE_COMPLETE_ACTIONS),
        McpTool::PrManage => Some(PR_ACTIONS),
        _ => None,
    }
}

const fn default_action(tool: McpTool) -> Option<&'static str> {
    match tool {
        McpTool::SubtreeRead => Some("subtree"),
        McpTool::AskParent => Some("ask"),
        McpTool::Escalate => Some("escalate"),
        McpTool::LaneVerify => Some("verify"),
        _ => None,
    }
}

fn classify_call(tool: McpTool, args: &Map<String, Value>) -> Result<ActionSpec, McpError> {
    if tool == McpTool::Browser {
        let name = req_str(args, "tool")?;
        if let Some(read) = catalog::BROWSER_READ_ONLY_TOOLS
            .into_iter()
            .find(|candidate| *candidate == name)
        {
            return Ok(read_action(read));
        }
        if let Some(write) = catalog::BROWSER_TOOLS
            .into_iter()
            .find(|candidate| *candidate == name)
        {
            return Ok(write_action(write));
        }
        return Err(McpError::InvalidArgument(format!(
            "unknown akort.browser tool {name:?}"
        )));
    }
    if tool == McpTool::ListScheduledTasks {
        return Ok(read_action(tool.name()));
    }
    let Some(table) = tool_actions(tool) else {
        return Ok(write_action(tool.name()));
    };
    let action = opt_str(args, "action")?
        .filter(|a| !a.is_empty())
        .or(default_action(tool))
        .ok_or_else(|| McpError::InvalidArgument("action is required".into()))?;
    table
        .iter()
        .find(|spec| spec.name == action)
        .copied()
        .ok_or_else(|| {
            McpError::InvalidArgument(format!("unknown {} action {action:?}", tool.name()))
        })
}

fn enforce_access(tool: McpTool, access: Access, spec: ActionSpec) -> Result<(), McpError> {
    let denied = match access {
        Access::ReadOnly | Access::ReadOnlyGrantable => spec.mutating || spec.full_only,
        other => spec.full_only && other != Access::Full,
    };
    if denied {
        return Err(McpError::PermissionDenied(format!(
            "{} action {:?} is not permitted under {access:?} access",
            tool.name(),
            spec.name
        )));
    }
    Ok(())
}

fn actor_agent_id(actor: &Actor) -> Option<&str> {
    match &actor.kind {
        ActorKind::Agent { agent_id, .. } => Some(agent_id.as_str()),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
    }
}

fn without(args: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    let mut out = args.clone();
    for key in keys {
        out.remove(*key);
    }
    out
}

/// Whether a caller with `access` may run `action` of `tool` through `dispatch_mcp_tool`.
pub(super) fn action_permitted(tool: McpTool, access: Access, action: Option<&str>) -> bool {
    let spec = match tool_actions(tool) {
        None if tool == McpTool::ListScheduledTasks => read_action(tool.name()),
        None => write_action(tool.name()),
        Some(table) => {
            let Some(name) = action.or(default_action(tool)) else {
                return false;
            };
            let Some(spec) = table.iter().find(|spec| spec.name == name) else {
                return false;
            };
            *spec
        }
    };
    enforce_access(tool, access, spec).is_ok()
}

/// Spawn rejections and failed receipts carry `phase`; routers use this to set `isError`.
pub(super) fn payload_is_error(payload: &Value) -> bool {
    matches!(
        payload.get("phase").and_then(Value::as_str),
        Some("rejected" | "failed")
    )
}

pub(super) async fn dispatch_mcp_tool(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool: McpTool,
    access: Access,
    args: &Value,
) -> Result<Value, McpError> {
    let args = require_args_object(args.clone())?;
    let spec = classify_call(tool, &args)?;
    enforce_access(tool, access, spec)?;
    let request_id = resolve_request_id(&args)?;
    let read_args = without(&args, &["action", "client_request_id"]);
    let command_args = without(&args, &["action"]);
    let (payload, _) = match tool {
        McpTool::StageUpdate => {
            wave3c::mission::dispatch_stage_update(daemon, actor, &args, &request_id).await?
        }
        McpTool::TodoUpdate => dispatch_todo_update(daemon, actor, &args, &request_id).await?,
        McpTool::AskParent => {
            wave3c::mission::dispatch_ask_parent(daemon, actor, &args, &request_id).await?
        }
        McpTool::Escalate => {
            wave3c::mission::dispatch_escalate(daemon, actor, &args, &request_id).await?
        }
        McpTool::SpawnCoordinator
        | McpTool::SpawnLead
        | McpTool::Implement
        | McpTool::Fanout
        | McpTool::Research
        | McpTool::Spec
        | McpTool::RequestSpecReview
        | McpTool::RequestReview
        | McpTool::RunTests => {
            super::actions::dispatch_spawn_action(daemon, actor, tool, &args, &request_id).await?
        }
        McpTool::WaveManage => wave3c::waves::dispatch_wave_manage(daemon, actor, &args).await?,
        McpTool::AgentControl => dispatch_agent_control(daemon, actor, &args, &request_id).await?,
        McpTool::SubtreeRead if spec.name == "read_transcript" => {
            super::cross_read::dispatch_read_transcript(daemon, actor, &read_args).await?
        }
        McpTool::SubtreeRead => {
            let mut forwarded = read_args;
            forwarded.insert("action".into(), json!(spec.name));
            wave3c::waves::dispatch_subtree_read(daemon, actor, &forwarded).await?
        }
        McpTool::WatcherSet => dispatch_watcher_set(daemon, actor, &args, &request_id).await?,
        McpTool::WatcherNotify => {
            wave3c::waves::dispatch_watcher_notify(daemon, actor, &args, &request_id).await?
        }
        McpTool::PlanManage => {
            dispatch_plan_manage(daemon, actor, spec.name, &args, &request_id).await?
        }
        McpTool::ScopeManage => {
            wave3c::scope::dispatch_scope_manage(daemon, actor, spec.name, &args, &request_id)
                .await?
        }
        McpTool::Docs => {
            wave3c::docs::dispatch_docs(daemon, actor, spec.name, &args, &request_id).await?
        }
        McpTool::FileGrant => dispatch_file_grant(daemon, actor, &args, &request_id).await?,
        McpTool::ContractManage => match spec.name {
            "list" => dispatch_contract_read(daemon, actor, &read_args).await?,
            _ => dispatch_contract_publish(daemon, actor, &command_args, &request_id).await?,
        },
        McpTool::LeaseManage => dispatch_lease_manage(daemon, actor, &args, &request_id).await?,
        McpTool::LaneVerify => {
            let mut forwarded = args.clone();
            forwarded.insert("action".into(), json!(spec.name));
            dispatch_lane_verify(daemon, actor, &forwarded, &request_id).await?
        }
        McpTool::ReviewSubmit => {
            wave3c::review::dispatch_review_submit(daemon, actor, &args, &request_id).await?
        }
        McpTool::FindingManage => match spec.name {
            "triage" => dispatch_finding_triage(daemon, actor, &command_args, &request_id).await?,
            _ => dispatch_finding_update(daemon, actor, &command_args, &request_id).await?,
        },
        McpTool::LaneComplete => dispatch_lane_complete(daemon, actor, &args, &request_id).await?,
        McpTool::PrManage => dispatch_pr_manage(daemon, actor, &args, &request_id).await?,
        McpTool::Browser => handle_browser(daemon, actor, access, spec.name, &args).await?,
        McpTool::ScheduleTask => {
            super::schedule::handle_schedule_task(daemon, actor, &args, &request_id).await?
        }
        McpTool::ListScheduledTasks => {
            super::schedule::handle_list_scheduled_tasks(daemon, actor, &args).await?
        }
        McpTool::DeleteScheduledTask => {
            super::schedule::handle_delete_scheduled_task(daemon, actor, &args, &request_id).await?
        }
    };
    Ok(payload)
}

async fn dispatch_plan_manage(
    daemon: &AkortDaemon,
    actor: &Actor,
    action: &str,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    let view = match action {
        "list_nodes" => Some("nodes"),
        "list_edges" => Some("edges"),
        "list_findings" => Some("findings"),
        "list_file_locks" => Some("file_locks"),
        "list_milestones" => Some("milestones"),
        "get_lane_gate" => Some("lane_gate"),
        _ => None,
    };
    if let Some(view) = view {
        let mut forwarded = without(args, &["action", "client_request_id"]);
        forwarded.insert("view".into(), json!(view));
        return dispatch_plan_read(daemon, actor, &forwarded).await;
    }
    match action {
        "lane_inspect" => wave3c::scope::plan_lane_inspect(daemon, actor, args).await,
        "validate" => dispatch_plan_validate(daemon, actor, args).await,
        "compact_plan" => {
            dispatch_plan_compact(daemon, actor, &without(args, &["action"]), request_id).await
        }
        "adopt" => super::adopt::dispatch_adopt(daemon, actor, args).await,
        "commit_dag" => {
            super::commit_dag::dispatch_commit_dag(daemon, actor, args, request_id).await
        }
        _ => dispatch_plan_edit(daemon, actor, args, request_id).await,
    }
}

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

pub(super) async fn dispatch_file_grant(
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
            "repo_id",
            "ownership_version",
            "paths",
            "batch_ref",
            "grant_ref",
            "expected_revision",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    let node_id = opt_str(args, "node_id")?;
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, None, node_id, None, None, None);
    let meta = build_meta(request_id, actor, target, expected_revision);
    let receipt = match action {
        "grant" => {
            let repo_id = req_str(args, "repo_id")?.to_owned();
            let ownership_version = opt_u64(args, "ownership_version")?.unwrap_or(0);
            let batch_ref = opt_ref(args, "batch_ref")?;
            let paths: Vec<String> = match args.get("paths") {
                None | Some(Value::Null) => Vec::new(),
                Some(raw) => serde_json::from_value(raw.clone())
                    .map_err(|err| McpError::InvalidArgument(format!("invalid paths: {err}")))?,
            };
            daemon
                .submit(
                    actor,
                    v1::GrantFilesRequest {
                        meta,
                        repo_id,
                        ownership_version,
                        paths,
                        batch_ref,
                    },
                )
                .await?
        }
        "release" => {
            let grant_ref = opt_ref(args, "grant_ref")?
                .ok_or_else(|| McpError::InvalidArgument("grant_ref is required".into()))?;
            let repo_id = opt_str(args, "repo_id")?.unwrap_or_default().to_owned();
            let ownership_version = opt_u64(args, "ownership_version")?.unwrap_or(0);
            daemon
                .submit(
                    actor,
                    v1::ReleaseFilesRequest {
                        meta,
                        grant_ref: Some(grant_ref),
                        repo_id,
                        ownership_version,
                    },
                )
                .await?
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown file_grant action {other:?}"
            )));
        }
    };
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_contract_read(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &["mission_id", "name"])?;
    let mission_id = opt_str(args, "mission_id")?.map(str::to_owned);
    let name_filter = opt_str(args, "name")?.map(str::to_owned);
    let mission_filter = mission_id.clone();
    let payload = daemon
        .read_visible(
            actor,
            ReadScope::Contracts { mission_id },
            move |state, viewer| {
                let contracts: Vec<Value> = state
                    .tables
                    .contracts
                    .values()
                    .filter(|c| {
                        authz::contract_in_mission(viewer, c)
                            && mission_filter.as_deref().is_none_or(|m| c.mission_id == m)
                            && name_filter.as_deref().is_none_or(|n| c.name == n)
                    })
                    .map(|c| {
                        json!({
                            "contract_id": ref_id(&c.r#ref),
                            "name": c.name,
                            "version": c.version,
                            "mission_id": c.mission_id,
                            "publisher_node_id": c.publisher_node_id,
                            "signature_ref": c.signature_ref.as_ref().map(JsonRef::from),
                        })
                    })
                    .collect();
                json!({ "contracts": contracts })
            },
        )
        .await?;
    Ok((payload, false))
}

pub(super) async fn dispatch_contract_publish(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "node_id",
            "name",
            "expected_version",
            "signature_ref",
            "expected_revision",
            "client_request_id",
        ],
    )?;
    let node_id = req_str(args, "node_id")?;
    let name = req_str(args, "name")?.to_owned();
    let expected_version = req_u64(args, "expected_version")?;
    let signature_ref = opt_ref(args, "signature_ref")?
        .ok_or_else(|| McpError::InvalidArgument("signature_ref is required".into()))?;
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, None, Some(node_id), None, None, None);
    let receipt = daemon
        .submit(
            actor,
            v1::PublishContractRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                signature_ref: Some(signature_ref),
                name,
                expected_version,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_lease_manage(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "resource_key",
            "holder_id",
            "slots",
            "phase",
            "plan_node_id",
            "lease_id",
            "fence",
            "waiter_id",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    match action {
        "list" => {
            let resource_key = opt_str(args, "resource_key")?.map(str::to_owned);
            let res_filter = resource_key.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::Leases { resource_key },
                    move |state, viewer| {
                        let leases: Vec<Value> = state
                            .tables
                            .leases
                            .values()
                            .filter(|l| {
                                res_filter.as_deref().is_none_or(|k| l.resource_key == k)
                                    && authz::agent_can_see_lease_holder(
                                        state,
                                        viewer,
                                        &l.holder_id,
                                    )
                            })
                            .map(|l| {
                                json!({
                                    "lease_id": ref_id(&l.r#ref),
                                    "resource_key": l.resource_key,
                                    "holder_id": l.holder_id,
                                    "slots": l.slots,
                                    "fence": l.fence,
                                    "revoking": l.state == Some(v1::LeaseState::Revoking as i32),
                                })
                            })
                            .collect();
                        let waiters: Vec<Value> = state
                            .tables
                            .waiters
                            .values()
                            .filter(|w| {
                                res_filter.as_deref().is_none_or(|k| w.resource_key == k)
                                    && authz::agent_can_see_lease_holder(
                                        state,
                                        viewer,
                                        &w.holder_id,
                                    )
                            })
                            .map(|w| {
                                json!({
                                    "waiter_id": ref_id(&w.r#ref),
                                    "resource_key": w.resource_key,
                                    "holder_id": w.holder_id,
                                    "slots": w.slots,
                                    "position": w.position,
                                })
                            })
                            .collect();
                        json!({ "leases": leases, "waiters": waiters })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "acquire" => {
            let resource_key = req_str(args, "resource_key")?.to_owned();
            let holder_id = opt_str(args, "holder_id")?
                .or(actor_agent_id(actor))
                .filter(|v| !v.is_empty())
                .ok_or_else(|| McpError::InvalidArgument("holder_id is required".into()))?
                .to_owned();
            let slots = opt_u32(args, "slots")?.unwrap_or(1);
            let phase = match opt_str(args, "phase")? {
                None => None,
                Some("build") => Some(v1::LeasePhase::Build as i32),
                Some("verify") => Some(v1::LeasePhase::Verify as i32),
                Some("gate") => Some(v1::LeasePhase::Gate as i32),
                Some(other) => {
                    return Err(McpError::InvalidArgument(format!(
                        "phase must be build, verify or gate, not {other}"
                    )));
                }
            };
            let plan_node_id = opt_str(args, "plan_node_id")?
                .unwrap_or_default()
                .to_owned();
            let target = default_target(daemon, actor, None, None, None, None, Some(&holder_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::AcquireLeaseRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        resource_key,
                        holder_id,
                        slots,
                        phase,
                        plan_node_id,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "release" => {
            let lease_id = req_str(args, "lease_id")?.to_owned();
            let fence = opt_u64(args, "fence")?.unwrap_or(0);
            let target = default_target(daemon, actor, None, None, None, None, Some(&lease_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::ReleaseLeaseRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        lease_id,
                        fence,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "cancel_wait" => {
            let waiter_id = req_str(args, "waiter_id")?.to_owned();
            let target = default_target(daemon, actor, None, None, None, None, Some(&waiter_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::CancelWaitRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        waiter_id,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown lease_manage action {other:?}"
        ))),
    }
}

pub(super) async fn dispatch_lane_verify(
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
            "baseline_ref",
            "head_sha",
            "client_request_id",
        ],
    )?;
    let node_id = req_str(args, "node_id")?;
    let action = opt_str(args, "action")?.unwrap_or("verify");
    match action {
        "get_attestation" => {
            let nid = node_id.to_owned();
            let payload = daemon
                .read_authorized(
                    actor,
                    ReadScope::Plan {
                        mission_id: None,
                        node_id: Some(nid.clone()),
                    },
                    move |state| {
                        let node = state.get::<v1::PlanNode>(&nid);
                        let att = state
                            .internal
                            .nodes
                            .get(&nid)
                            .and_then(|meta| meta.attestation.as_ref());
                        json!({
                            "node_id": nid,
                            "evidence_revision": node.map(|n| n.evidence_revision).unwrap_or(0),
                            "attestation": att,
                        })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "verify" => {
            let explicit_baseline = opt_ref(args, "baseline_ref")?;
            let explicit_head = opt_str(args, "head_sha")?.map(str::to_owned);
            let (default_baseline_sha, default_head_sha, unselectable) =
                if explicit_baseline.is_none() || explicit_head.is_none() {
                    daemon.read(|state| {
                        let valid_sha = |s: &str| akort_proto::validate_git_sha("sha", s).is_ok();
                        let adopted = plan_engine::current_adoption(state, node_id)
                            .and_then(|record| record.adopted_at_sha.as_deref())
                            .filter(|s| valid_sha(s));
                        let att_head = state
                            .internal
                            .nodes
                            .get(node_id)
                            .and_then(|meta| meta.attestation.as_ref())
                            .map(|att| att.head_sha.as_str())
                            .filter(|s| valid_sha(s));
                        let reviewed = state
                            .get::<v1::PlanNode>(node_id)
                            .and_then(|node| node.reviewed_sha.as_deref())
                            .filter(|s| valid_sha(s));
                        // `plan_verify_lane` refuses a corrupt PR order itself.
                        let bound = plan_engine::review_gates::bound_pr(state, node_id);
                        let pr_head = bound
                            .unwrap_or_default()
                            .map(|pr| pr.head_sha.as_str())
                            .filter(|s| valid_sha(s));
                        // `plan_verify_lane` picks the baseline of a lane with speculative obligations.
                        let obliged =
                            plan_engine::pipelining::gate::has_obligations(state, node_id);
                        let (base, unselectable) = if obliged {
                            let picked = super::pipelining::verify_baseline(state, node_id);
                            (None, picked.is_none())
                        } else {
                            let base = adopted.or(att_head).or(reviewed).or(pr_head);
                            (base.map(str::to_owned), base.is_none())
                        };
                        let head = pr_head
                            .or(att_head)
                            .or(reviewed)
                            .or(adopted)
                            .map(str::to_owned);
                        (base, head, unselectable)
                    })
                } else {
                    (None, None, false)
                };
            let baseline_missing = explicit_baseline.is_none() && unselectable;
            let baseline_ref = explicit_baseline.or_else(|| {
                default_baseline_sha.map(|id| v1::Ref {
                    kind: "refs".into(),
                    id,
                    revision: 0,
                    ..Default::default()
                })
            });
            let head_missing = explicit_head.is_none() && default_head_sha.is_none();
            let head_sha = explicit_head.or(default_head_sha).unwrap_or_default();
            let target = default_target(daemon, actor, None, Some(node_id), None, None, None);
            let receipt = daemon
                .submit(
                    actor,
                    v1::PlanVerifyLaneRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        baseline_ref,
                        head_sha,
                    },
                )
                .await?;
            // Checked after the submit, which authorizes the caller before anything about the lane is told.
            let invalid = receipt
                .issue
                .as_ref()
                .is_some_and(|issue| issue.code == Some(v1::IssueCode::InvalidArgument as i32));
            if invalid && (baseline_missing || head_missing) {
                return Err(unselected_commits(node_id, baseline_missing, head_missing));
            }
            Ok(receipt_to_json(&receipt))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown lane_verify action {other:?}"
        ))),
    }
}

/// Lists the nodes an accepted `run_ready` left alone for lack of design check budget.
fn attach_not_launched(receipt: &v1::Receipt, payload: &mut Value) {
    let Some(issue) = receipt.issue.as_ref() else {
        return;
    };
    let Some(blockers) = issue
        .blockers
        .as_ref()
        .filter(|blockers| blockers.kind == plan_engine::DESIGN_VERIFICATION_BUDGET)
    else {
        return;
    };
    let node_ids = match plan_engine::decode_node_ids(&blockers.id) {
        Ok(node_ids) => node_ids,
        Err(error) => {
            tracing::warn!(
                code = "not_launched_unreadable",
                nodes = %blockers.id,
                %error,
                "the nodes that run_ready left alone cannot be read"
            );
            payload["not_launched_error"] = json!(format!(
                "design verification budget reached, but the node list {:?} is unreadable: {error}",
                blockers.id
            ));
            return;
        }
    };
    let not_launched: Vec<Value> = node_ids
        .into_iter()
        .map(|node_id| {
            json!({
                "node_id": node_id,
                "reason": "design verification budget reached; run these nodes again",
            })
        })
        .collect();
    payload["not_launched"] = json!(not_launched);
}

/// Names what `lane_verify` could not pick a default for.
fn unselected_commits(node_id: &str, baseline: bool, head: bool) -> McpError {
    let mut pass = Vec::new();
    if baseline {
        pass.push(
            "baseline_ref={\"kind\":\"refs\",\"id\":\"<full sha of the commit the lane's own changes start from>\"}",
        );
    }
    if head {
        pass.push("head_sha=<full sha of the lane's branch tip>");
    }
    McpError::InvalidArgument(format!(
        "no commit can be selected for the omitted arguments of lane {node_id}: pass {}",
        pass.join(" and ")
    ))
}

pub(super) async fn dispatch_finding_triage(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "finding_id",
            "expected_revision",
            "disposition",
            "node_id",
            "assignee",
            "reason",
            "revisit_when",
            "prerequisite",
            "client_request_id",
        ],
    )?;
    let finding_id = req_str(args, "finding_id")?;
    let expected_revision = req_u64(args, "expected_revision")?;
    let disposition = parse_triage_disposition(req_str(args, "disposition")?)?;
    let node_id = opt_str(args, "node_id")?;
    let assignee = match opt_str(args, "assignee")? {
        Some(v) => Some(v.to_owned()),
        None if disposition == v1::TriageDisposition::FixNow => {
            actor_agent_id(actor).map(str::to_owned)
        }
        None => None,
    };
    let reason = opt_str(args, "reason")?.map(str::to_owned);
    let revisit_when = opt_str(args, "revisit_when")?.map(str::to_owned);
    let prerequisite = opt_ref(args, "prerequisite")?;
    let target = default_target(daemon, actor, None, node_id, None, None, Some(finding_id));
    let receipt = daemon
        .submit(
            actor,
            v1::TriageFindingRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                disposition: Some(disposition as i32),
                reason,
                revisit_when,
                assignee,
                prerequisite,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_finding_update(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "finding_id",
            "expected_revision",
            "state",
            "node_id",
            "evidence_ref",
            "client_request_id",
        ],
    )?;
    let finding_id = req_str(args, "finding_id")?;
    let expected_revision = req_u64(args, "expected_revision")?;
    let state = parse_finding_state(req_str(args, "state")?)?;
    let node_id = opt_str(args, "node_id")?;
    let evidence_ref = opt_ref(args, "evidence_ref")?;
    let target = default_target(daemon, actor, None, node_id, None, None, Some(finding_id));
    let receipt = daemon
        .submit(
            actor,
            v1::UpdateFindingRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                state: Some(state as i32),
                evidence_ref,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_lane_complete(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    match opt_str(args, "action")? {
        Some("mark_code_ready") => {
            return super::pipelining::mark_code_ready(daemon, actor, args, request_id).await;
        }
        Some("reconcile_upstream") => {
            return super::pipelining::reconcile_upstream(daemon, actor, args, request_id).await;
        }
        _ => {}
    }
    reject_unknown_keys(
        args,
        &[
            "action",
            "node_id",
            "expected_revision",
            "head_sha",
            "attestation_ref",
            "stage_receipt",
            "red_before_green",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    let node_id = opt_str(args, "node_id")?;
    let expected_revision = match opt_u64(args, "expected_revision")? {
        Some(rev) => rev,
        None if action == "mark_done" => match node_id {
            Some(nid) => daemon
                .read(|state| state.get::<v1::PlanNode>(nid).map(|n| n.revision))
                .unwrap_or(0),
            None => 0,
        },
        None => 0,
    };
    let target = default_target(daemon, actor, None, node_id, None, None, None);
    let meta = build_meta(request_id, actor, target, expected_revision);
    let evidence = match args.get("red_before_green").filter(|raw| !raw.is_null()) {
        Some(_) if action != "mark_done" => {
            return Err(McpError::InvalidArgument(
                "red_before_green is accepted only by mark_done".into(),
            ));
        }
        Some(raw) => {
            node_id.ok_or_else(|| McpError::InvalidArgument("node_id is required".into()))?;
            Some(super::witness::parse_red_before_green(raw)?)
        }
        None => None,
    };
    let receipt = match action {
        "mark_done" => {
            daemon
                .submit(
                    actor,
                    v1::MarkDoneRequest {
                        meta,
                        attestation: evidence.map(super::witness::attestation_for),
                    },
                )
                .await?
        }
        "land_lane" => {
            let head_sha = req_str(args, "head_sha")?.to_owned();
            let attestation_ref = opt_ref(args, "attestation_ref")?;
            daemon
                .submit(
                    actor,
                    v1::LandLaneRequest {
                        meta,
                        head_sha,
                        attestation_ref,
                    },
                )
                .await?
        }
        "retry_landing" => {
            let stage_receipt = opt_ref(args, "stage_receipt")?
                .ok_or_else(|| McpError::InvalidArgument("stage_receipt is required".into()))?;
            daemon
                .submit(
                    actor,
                    v1::RetryLandingRequest {
                        meta,
                        stage_receipt: Some(stage_receipt),
                    },
                )
                .await?
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown lane_complete action {other:?}"
            )));
        }
    };
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_pr_manage(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "pr_id",
            "thread_id",
            "head_sha",
            "message_ref",
            "resolved",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    match action {
        "list_prs" => {
            let pr_id = opt_str(args, "pr_id")?.map(str::to_owned);
            let filter = pr_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::PullRequests { pr_id },
                    move |state, viewer| {
                        let prs: Vec<Value> = state
                            .tables
                            .prs
                            .values()
                            .filter(|pr| {
                                filter.as_deref().is_none_or(|id| ref_id(&pr.r#ref) == id)
                                    && authz::agent_can_see_pr(state, viewer, pr)
                            })
                            .map(|pr| {
                                json!({
                                    "pr_id": ref_id(&pr.r#ref),
                                    "repo_id": pr.repo_id,
                                    "number": pr.number,
                                    "lane_id": pr.lane_id,
                                    "base": pr.base,
                                    "branch": pr.branch,
                                    "head_sha": pr.head_sha,
                                    "unresolved_count": pr.unresolved_count,
                                    "queue_state": merge_queue_label(pr.queue_state),
                                    "watched": pr.watched,
                                })
                            })
                            .collect();
                        json!({ "prs": prs })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "list_checks" => {
            let pr_id = opt_str(args, "pr_id")?.map(str::to_owned);
            let filter = pr_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::PullRequests { pr_id },
                    move |state, viewer| {
                        let checks: Vec<Value> = state
                            .tables
                            .pr_checks
                            .values()
                            .filter(|c| {
                                filter.as_deref().is_none_or(|id| c.pr_id == id)
                                    && authz::agent_can_see_pr_id(state, viewer, &c.pr_id)
                            })
                            .map(|c| {
                                json!({
                                    "check_id": ref_id(&c.r#ref),
                                    "pr_id": c.pr_id,
                                    "name": c.name,
                                    "status": check_status_label(c.status),
                                    "head_sha": c.head_sha,
                                })
                            })
                            .collect();
                        json!({ "checks": checks })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "list_threads" => {
            let pr_id = opt_str(args, "pr_id")?.map(str::to_owned);
            let filter = pr_id.clone();
            let payload = daemon
                .read_visible(
                    actor,
                    ReadScope::PullRequests { pr_id },
                    move |state, viewer| {
                        let threads: Vec<Value> = state
                            .tables
                            .review_threads
                            .values()
                            .filter(|t| {
                                filter.as_deref().is_none_or(|id| t.pr_id == id)
                                    && authz::agent_can_see_pr_id(state, viewer, &t.pr_id)
                            })
                            .map(|t| {
                                json!({
                                    "thread_id": ref_id(&t.r#ref),
                                    "pr_id": t.pr_id,
                                    "resolved": t.resolved,
                                    "comment_count": t.comment_count,
                                })
                            })
                            .collect();
                        json!({ "threads": threads })
                    },
                )
                .await?;
            Ok((payload, false))
        }
        "reply" => {
            let thread_id = req_str(args, "thread_id")?.to_owned();
            let head_sha = req_str(args, "head_sha")?.to_owned();
            let message_ref = opt_ref(args, "message_ref")?
                .ok_or_else(|| McpError::InvalidArgument("message_ref is required".into()))?;
            let target = default_target(daemon, actor, None, None, None, None, Some(&thread_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::ReplyRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        thread_id,
                        head_sha,
                        message_ref: Some(message_ref),
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "resolve_thread" => {
            let thread_id = req_str(args, "thread_id")?.to_owned();
            let resolved = opt_bool(args, "resolved")?.unwrap_or(true);
            let target = default_target(daemon, actor, None, None, None, None, Some(&thread_id));
            let receipt = daemon
                .submit(
                    actor,
                    v1::ResolveThreadRequest {
                        meta: build_meta(request_id, actor, target, 0),
                        thread_id,
                        resolved,
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown pr_manage action {other:?}"
        ))),
    }
}

fn browser_attachment_json(attachment: &v1::Attachment) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), attachment.id.clone().into());
    out.insert("media_type".into(), attachment.media_type.clone().into());
    out.insert("byte_size".into(), attachment.byte_size.into());
    out.insert("sha256".into(), attachment.sha256.clone().into());
    out.insert("name".into(), attachment.name.clone().into());
    if let Some(width) = attachment.width {
        out.insert("width".into(), width.into());
    }
    if let Some(height) = attachment.height {
        out.insert("height".into(), height.into());
    }
    if let Some(artifact) = &attachment.artifact {
        out.insert(
            "artifact".into(),
            serde_json::to_value(JsonRef::from(artifact)).expect("JsonRef serializes"),
        );
    }
    Value::Object(out)
}

fn browser_tool_kind(name: &str) -> Result<v1::BrowserTool, McpError> {
    Ok(match name {
        "tabs_context" => v1::BrowserTool::TabsContext,
        "tabs_create" => v1::BrowserTool::TabsCreate,
        "navigate" => v1::BrowserTool::Navigate,
        "resize_window" => v1::BrowserTool::ResizeWindow,
        "read_page" => v1::BrowserTool::ReadPage,
        "find" => v1::BrowserTool::Find,
        "get_page_text" => v1::BrowserTool::GetPageText,
        "screenshot" => v1::BrowserTool::Screenshot,
        "computer" => v1::BrowserTool::Computer,
        "form_input" => v1::BrowserTool::FormInput,
        "javascript_tool" => v1::BrowserTool::JavascriptTool,
        "upload_image" => v1::BrowserTool::UploadImage,
        "read_console_messages" => v1::BrowserTool::ReadConsoleMessages,
        "read_network_requests" => v1::BrowserTool::ReadNetworkRequests,
        "clip_capture" => v1::BrowserTool::ClipCapture,
        "gif_capture" => v1::BrowserTool::GifCapture,
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown akort.browser tool {other:?}"
            )));
        }
    })
}

fn parse_browser_binding(
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<Option<v1::BrowserTabBinding>, McpError> {
    let Some(raw) = args.get("binding").filter(|raw| !raw.is_null()) else {
        return Ok(None);
    };
    let fields = raw
        .as_object()
        .ok_or_else(|| McpError::InvalidArgument("binding must be an object".into()))?;
    reject_unknown_keys(
        fields,
        &[
            "binding_id",
            "actor_id",
            "mission_id",
            "profile_id",
            "tab_id",
            "frame_id",
            "document_id",
            "origin",
            "attachment",
            "external_origin_approval",
        ],
    )?;
    let binding_id = opt_str(fields, "binding_id")?
        .or(opt_str(args, "binding_id")?)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let field = |key: &str| -> Result<String, McpError> {
        Ok(opt_str(fields, key)?.unwrap_or_default().to_owned())
    };
    let default_mission = match &actor.kind {
        ActorKind::Agent { mission_id, .. } => mission_id.as_str(),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => "",
    };
    let actor_id = {
        let value = field("actor_id")?;
        if value.is_empty() {
            actor.principal.clone()
        } else {
            value
        }
    };
    let mission_id = {
        let value = field("mission_id")?;
        if value.is_empty() {
            default_mission.to_owned()
        } else {
            value
        }
    };
    let attachment = opt_str(fields, "attachment")?
        .map(|value| match value {
            "akort_tab_group" => Ok(v1::BrowserTabAttachment::AkortTabGroup as i32),
            "user_attached" => Ok(v1::BrowserTabAttachment::UserAttached as i32),
            other => Err(McpError::InvalidArgument(format!(
                "unknown binding attachment {other:?}"
            ))),
        })
        .transpose()?;
    let external_origin_approval = opt_str(fields, "external_origin_approval")?
        .map(|value| match value {
            "not_required" => Ok(v1::ExternalOriginApproval::NotRequired as i32),
            "pending" => Ok(v1::ExternalOriginApproval::Pending as i32),
            "approved" => Ok(v1::ExternalOriginApproval::Approved as i32),
            "denied" => Ok(v1::ExternalOriginApproval::Denied as i32),
            other => Err(McpError::InvalidArgument(format!(
                "unknown external_origin_approval {other:?}"
            ))),
        })
        .transpose()?
        .or(Some(v1::ExternalOriginApproval::NotRequired as i32));
    Ok(Some(v1::BrowserTabBinding {
        r#ref: binding_id.map(|id| v1::Ref {
            kind: crate::browser::BINDING_REF_KIND.into(),
            id,
            ..Default::default()
        }),
        actor_id,
        mission_id,
        profile_id: field("profile_id")?,
        tab_id: field("tab_id")?,
        frame_id: field("frame_id")?,
        document_id: field("document_id")?,
        origin: field("origin")?,
        attachment,
        external_origin_approval,
    }))
}

async fn handle_browser(
    daemon: &AkortDaemon,
    actor: &Actor,
    access: Access,
    tool_name: &str,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "tool",
            "binding",
            "binding_id",
            "call_id",
            "arguments",
            "mission_id",
            "client_request_id",
            "page_token",
            "limit",
        ],
    )?;
    if matches!(access, Access::ReadOnly | Access::ReadOnlyGrantable)
        && !catalog::BROWSER_READ_ONLY_TOOLS.contains(&tool_name)
    {
        return Err(McpError::PermissionDenied(format!(
            "akort.browser tool {tool_name:?} is not permitted under {access:?} access"
        )));
    }
    if tool_name == "list_bindings" {
        let mission_override = opt_str(args, "mission_id")?;
        let target = default_target(daemon, actor, mission_override, None, None, None, None);
        let response = daemon
            .read_tab_bindings(
                actor,
                v1::ListTabBindingsRequest {
                    window: Some(v1::Window {
                        target: Some(target),
                        page: Some(v1::PageRequest {
                            page_size: opt_u32(args, "limit")?.unwrap_or_default(),
                            page_token: opt_str(args, "page_token")?.unwrap_or_default().to_owned(),
                        }),
                        ..Default::default()
                    }),
                },
            )
            .await?;
        let bindings: Vec<Value> = response
            .rows
            .iter()
            .map(crate::browser::binding_json)
            .collect();
        let page = response.page.as_ref().map(|page| {
            json!({
                "next_page_token": page.next_page_token,
                "has_more": page.has_more,
                "total_count_hint": page.total_count_hint,
            })
        });
        return Ok((json!({ "bindings": bindings, "page": page }), false));
    }
    let tool = browser_tool_kind(tool_name)?;
    let binding = parse_browser_binding(actor, args)?;
    let call_id = opt_str(args, "call_id")?
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    let arguments_json = match args.get("arguments") {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(Value::Object(map)) => serde_json::to_string(map)?,
        Some(_) => {
            return Err(McpError::InvalidArgument(
                "arguments must be an object".into(),
            ));
        }
    };
    let mission_id = opt_str(args, "mission_id")?
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| match &actor.kind {
            // An owner-attached binding names the `user-attached` mission, never the calling agent's.
            ActorKind::Agent { mission_id, .. } => Some(mission_id.clone()),
            ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => binding
                .as_ref()
                .filter(|b| !b.mission_id.is_empty())
                .map(|b| b.mission_id.clone()),
        });
    let request = v1::BrowserToolRequest {
        target: Some(v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            mission_id,
            ..Default::default()
        }),
        call_id,
        tool: Some(tool as i32),
        binding,
        arguments_json,
    };
    let response = daemon.invoke_browser_tool(actor, request).await?;
    let attachments: Vec<Value> = response
        .attachments
        .iter()
        .map(browser_attachment_json)
        .collect();
    let payload = match response.outcome {
        Some(v1::browser_tool_response::Outcome::ResultJson(raw)) => {
            let result = serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw));
            json!({
                "call_id": response.call_id,
                "outcome": "ok",
                "result": result,
                "attachments": attachments,
            })
        }
        Some(v1::browser_tool_response::Outcome::ApprovalRequest(reference)) => json!({
            "call_id": response.call_id,
            "outcome": "approval_request",
            "approval_request": serde_json::to_value(JsonRef::from(&reference)).expect("JsonRef serializes"),
            "attachments": attachments,
        }),
        Some(v1::browser_tool_response::Outcome::Error(error)) => json!({
            "call_id": response.call_id,
            "outcome": "error",
            "error": { "code": error.code, "message": error.message },
            "attachments": attachments,
        }),
        None => {
            return Err(McpError::Internal(
                "daemon returned no browser tool outcome".into(),
            ));
        }
    };
    Ok((payload, false))
}

#[cfg(test)]
pub(super) mod dispatch_tests {
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};

    pub(crate) fn open_daemon(label: &str) -> (Arc<AkortDaemon>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "akort-mcp-dispatch-{label}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let daemon = crate::daemon::test_support::template::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        (daemon, dir)
    }

    fn classify(tool: McpTool, args: Value) -> Result<ActionSpec, McpError> {
        classify_call(tool, args.as_object().expect("object"))
    }

    #[test]
    fn read_only_access_rejects_every_mutating_action() {
        for tool in McpTool::ALL {
            let Some(table) = tool_actions(tool) else {
                let spec = write_action(tool.name());
                assert!(enforce_access(tool, Access::ReadOnly, spec).is_err());
                continue;
            };
            for spec in table {
                let outcome = enforce_access(tool, Access::ReadOnly, *spec);
                let denied = spec.mutating || spec.full_only;
                assert_eq!(outcome.is_err(), denied, "{} {}", tool.name(), spec.name);
                if let Err(err) = outcome {
                    assert_eq!(err.code(), "PERMISSION_DENIED");
                }
                assert_eq!(
                    enforce_access(tool, Access::ReadOnlyGrantable, *spec).is_err(),
                    denied
                );
            }
        }
    }

    #[test]
    fn an_accepted_run_ready_names_the_nodes_it_did_not_launch() {
        let reply = |id: &str, count: u64| {
            let blockers = v1::Ref {
                kind: plan_engine::DESIGN_VERIFICATION_BUDGET.into(),
                id: id.into(),
                ..Default::default()
            };
            let receipt = v1::Receipt {
                phase: Some(v1::ReceiptPhase::Accepted as i32),
                revision: 1,
                issue: Some(crate::error::gate_blocked(blockers, count).into_issue()),
                ..Default::default()
            };
            let (mut payload, is_error) = receipt_to_json(&receipt);
            assert!(!is_error);
            attach_not_launched(&receipt, &mut payload);
            payload
        };
        let reason = "design verification budget reached; run these nodes again";
        assert_eq!(
            reply(r#"["n1","n2"]"#, 2)["not_launched"],
            json!([
                { "node_id": "n1", "reason": reason },
                { "node_id": "n2", "reason": reason },
            ])
        );
        assert_eq!(
            reply(r#"["a,b"]"#, 1)["not_launched"],
            json!([{ "node_id": "a,b", "reason": reason }])
        );
        let unreadable = reply("n1,n2", 2);
        assert_eq!(unreadable.get("not_launched"), None);
        let error = unreadable["not_launched_error"].as_str().expect("error");
        assert!(error.contains("n1,n2"), "{error}");

        let mut plain = json!({});
        attach_not_launched(&v1::Receipt::default(), &mut plain);
        assert_eq!(plain, json!({}));
    }

    #[test]
    fn docs_list_stale_is_excluded_from_read_only_access() {
        let stale = classify(McpTool::Docs, json!({ "action": "list_stale" })).expect("stale");
        let read = classify(McpTool::Docs, json!({ "action": "search" })).expect("search");
        for access in [Access::ReadOnly, Access::ReadOnlyGrantable] {
            let denied = enforce_access(McpTool::Docs, access, stale).expect_err("stale denied");
            assert_eq!(denied.code(), "PERMISSION_DENIED");
            assert!(enforce_access(McpTool::Docs, access, read).is_ok());
        }
        assert!(enforce_access(McpTool::Docs, Access::Full, stale).is_ok());
    }

    #[test]
    fn update_only_findings_reject_triage_but_allow_update() {
        let triage =
            classify(McpTool::FindingManage, json!({ "action": "triage" })).expect("triage");
        let update =
            classify(McpTool::FindingManage, json!({ "action": "update" })).expect("update");
        let denied = enforce_access(McpTool::FindingManage, Access::UpdateOnly, triage)
            .expect_err("triage denied");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
        assert!(enforce_access(McpTool::FindingManage, Access::UpdateOnly, update).is_ok());
        assert!(enforce_access(McpTool::FindingManage, Access::Full, triage).is_ok());
    }

    #[test]
    fn root_only_actions_are_denied_below_full_access() {
        for (tool, action) in [
            (McpTool::PlanManage, "review_delta"),
            (McpTool::PlanManage, "compact_plan"),
            (McpTool::AgentControl, "stop_all"),
        ] {
            let spec = classify(tool, json!({ "action": action })).expect("spec");
            assert!(enforce_access(tool, Access::Subtree, spec).is_err());
            assert!(enforce_access(tool, Access::DirectDescendants, spec).is_err());
            assert!(enforce_access(tool, Access::Full, spec).is_ok());
        }
        let edit = classify(McpTool::PlanManage, json!({ "action": "edit_node" })).expect("edit");
        assert!(enforce_access(McpTool::PlanManage, Access::Subtree, edit).is_ok());
        assert!(enforce_access(McpTool::PlanManage, Access::ReadOnly, edit).is_err());
    }

    #[test]
    fn action_enum_is_validated_with_tool_defaults() {
        assert!(matches!(
            classify(McpTool::PlanManage, json!({})),
            Err(McpError::InvalidArgument(_))
        ));
        assert!(matches!(
            classify(McpTool::PlanManage, json!({ "action": "nope" })),
            Err(McpError::InvalidArgument(_))
        ));
        assert_eq!(
            classify(McpTool::SubtreeRead, json!({}))
                .expect("default")
                .name,
            "subtree"
        );
        let verify = classify(McpTool::LaneVerify, json!({})).expect("default verify");
        assert_eq!(verify.name, "verify");
        assert!(enforce_access(McpTool::LaneVerify, Access::ReadOnly, verify).is_err());
        let attest = classify(McpTool::LaneVerify, json!({ "action": "get_attestation" }))
            .expect("attestation");
        assert!(enforce_access(McpTool::LaneVerify, Access::ReadOnly, attest).is_ok());
        assert!(
            !classify(McpTool::SubtreeRead, json!({}))
                .expect("read")
                .mutating
        );
        assert!(
            classify(McpTool::StageUpdate, json!({}))
                .expect("write")
                .mutating
        );
    }

    #[test]
    fn every_merged_tool_has_a_unique_action_table() {
        for tool in McpTool::ALL {
            if let Some(table) = tool_actions(tool) {
                let names: BTreeSet<_> = table.iter().map(|spec| spec.name).collect();
                assert_eq!(names.len(), table.len(), "{}", tool.name());
                if let Some(default) = default_action(tool) {
                    assert!(names.contains(default), "{}", tool.name());
                }
            }
        }
    }

    #[test]
    fn payload_is_error_reads_rejected_and_failed_phases() {
        assert!(payload_is_error(&json!({ "phase": "rejected" })));
        assert!(payload_is_error(&json!({ "phase": "failed" })));
        assert!(!payload_is_error(&json!({ "phase": "completed" })));
        assert!(!payload_is_error(&json!({ "nodes": [] })));
    }

    #[tokio::test]
    async fn wave_members_list_for_a_lead_narrowed_to_wave_manage_on_both_transports() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        use akort_rpc::v1::tree_service_server::TreeService;
        let (daemon, dir) = open_daemon("wave-members");
        let authority = McpTokenAuthority::new().expect("authority");
        let mut bearers = Vec::new();
        daemon
            .host(|tx| {
                let r#ref = Some(tx.make_ref("waves", "wave-lead", 1));
                tx.put(v1::Wave {
                    r#ref,
                    parent_id: ids::AGENT_LOCATION_STREAM.into(),
                    ..Default::default()
                });
                let mut member = tx
                    .get::<v1::Agent>(ids::AGENT_EVENTS)
                    .cloned()
                    .expect("seeded member");
                member.wave_id = Some("wave-lead".into());
                tx.put(member);
                Ok(())
            })
            .await
            .expect("host")
            .expect("put wave");
        for agent_id in [ids::AGENT_LOCATION_STREAM, ids::AGENT_CLIENT] {
            crate::mcp::tools::test_support::install_live_pin(&daemon, agent_id).await;
            let minted = authority
                .mint_agent_token(
                    &daemon,
                    MintTokenSpec {
                        agent_id: agent_id.into(),
                        role_key: "lead".into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch: 1,
                        pin_generation: daemon.read(move |state| {
                            state
                                .get::<v1::Pin>(agent_id)
                                .map_or(0, |pin| pin.generation)
                        }),
                    },
                )
                .await
                .expect("mint lead");
            bearers.push(minted.bearer().to_owned());
        }
        let narrowed = json!({ "allowed_builtin_tools": ["wave_manage"] }).to_string();
        daemon
            .host(move |tx| {
                crate::storage::set_meta(
                    tx.sql,
                    &format!(
                        "{}lead",
                        akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                    ),
                    &narrowed,
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("narrow lead");
        let owner_members = 1;
        let args = json!({ "action": "list_members", "wave_id": "wave-lead" });
        let service = crate::server::AkortService::new(daemon.clone());
        let grpc = |bearer: &str| {
            let mut request = tonic::Request::new(v1::ListWaveMembersRequest {
                wave_id: "wave-lead".into(),
                ..Default::default()
            });
            request.metadata_mut().insert(
                crate::server::CREDENTIAL_HEADER,
                tonic::metadata::MetadataValue::try_from(bearer).expect("metadata"),
            );
            request
        };

        let own = authority
            .verify_agent_token(&daemon, &bearers[0])
            .await
            .expect("verify own-wave lead");
        let listed = dispatch_mcp_tool(&daemon, &own, McpTool::WaveManage, Access::Full, &args)
            .await
            .expect("lead lists its own wave");
        let members = listed["members"]
            .as_array()
            .or_else(|| listed["result"]["members"].as_array())
            .expect("members array");
        assert_eq!(members.len(), owner_members);
        let rows = service
            .list_wave_members(grpc(&bearers[0]))
            .await
            .expect("grpc lead lists its own wave")
            .into_inner()
            .rows;
        assert_eq!(rows.len(), owner_members);

        let foreign = authority
            .verify_agent_token(&daemon, &bearers[1])
            .await
            .expect("verify sibling lead");
        dispatch_mcp_tool(&daemon, &foreign, McpTool::WaveManage, Access::Full, &args)
            .await
            .expect_err("a lead cannot list a sibling's wave");
        assert_eq!(
            service
                .list_wave_members(grpc(&bearers[1]))
                .await
                .expect_err("grpc denies a sibling's wave")
                .code(),
            tonic::Code::PermissionDenied
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn footnote2_ancestors_omit_agents_above_the_caller() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        let (daemon, dir) = open_daemon("ancestors");
        crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_EVENTS).await;
        let authority = McpTokenAuthority::new().expect("authority");
        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: ids::AGENT_EVENTS.into(),
                    role_key: "lead".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: daemon.read(|state| {
                        state
                            .get::<v1::Pin>(ids::AGENT_EVENTS)
                            .map_or(0, |pin| pin.generation)
                    }),
                },
            )
            .await
            .expect("mint lead");
        let lead = authority
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect("verify lead");
        let args = json!({ "action": "ancestors", "agent_id": ids::AGENT_REPLAY_TESTS });
        let ids_of = |payload: &Value| -> Vec<String> {
            payload["result"]["ancestors"]
                .as_array()
                .or_else(|| payload["ancestors"].as_array())
                .expect("ancestors array")
                .iter()
                .map(|a| a["agent_id"].as_str().expect("agent id").to_owned())
                .collect()
        };
        let owner_view = dispatch_mcp_tool(
            &daemon,
            &Actor::owner(),
            McpTool::SubtreeRead,
            Access::Full,
            &args,
        )
        .await
        .expect("owner ancestors");
        assert_eq!(
            ids_of(&owner_view),
            [
                ids::AGENT_EVENTS,
                ids::AGENT_LOCATION_STREAM,
                ids::AGENT_COORDINATOR
            ]
        );
        let lead_view =
            dispatch_mcp_tool(&daemon, &lead, McpTool::SubtreeRead, Access::Full, &args)
                .await
                .expect("lead ancestors of its direct child");
        assert_eq!(ids_of(&lead_view), [ids::AGENT_EVENTS]);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn dispatch_enforces_access_before_touching_the_daemon() {
        let (daemon, dir) = open_daemon("access");
        let owner = Actor::owner();
        let denied = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::PlanManage,
            Access::ReadOnly,
            &json!({ "action": "edit_node", "node_id": ids::NODE_MAP_VIEW }),
        )
        .await
        .expect_err("read-only cannot edit");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
        let denied = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::FindingManage,
            Access::UpdateOnly,
            &json!({ "action": "triage", "finding_id": "f", "expected_revision": 1, "disposition": "fix_now" }),
        )
        .await
        .expect_err("update-only cannot triage");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
        let invalid = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "explode" }),
        )
        .await
        .expect_err("unknown action");
        assert_eq!(invalid.code(), "INVALID_ARGUMENT");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plan_manage_dispatches_reads_and_lane_inspect() {
        let (daemon, dir) = open_daemon("plan");
        let owner = Actor::owner();
        let nodes = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "list_nodes", "mission_id": ids::MISSION_LIVE, "client_request_id": akort_proto::new_request_id() }),
        )
        .await
        .expect("list_nodes");
        assert_eq!(nodes["view"], "nodes");
        assert!(!nodes["nodes"].as_array().expect("nodes").is_empty());

        let gate = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::PlanManage,
            Access::ReadOnly,
            &json!({ "action": "get_lane_gate", "node_id": ids::NODE_MAP_VIEW }),
        )
        .await
        .expect("get_lane_gate");
        assert_eq!(gate["view"], "lane_gate");

        let inspect = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::PlanManage,
            Access::ReadOnly,
            &json!({ "action": "lane_inspect", "node_id": ids::NODE_MAP_VIEW }),
        )
        .await
        .expect("lane_inspect");
        assert_eq!(inspect["node_id"], ids::NODE_MAP_VIEW);
        assert!(inspect["diffstat"].is_null());
        for key in ["verification", "review", "gate", "findings", "pr"] {
            assert!(inspect.get(key).is_some(), "missing {key}");
        }
        assert!(
            serde_json::to_string(&inspect).expect("json").len() < 1_200,
            "lane_inspect stays compact"
        );

        let missing = dispatch_mcp_tool(
            &daemon,
            &owner,
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "lane_inspect", "node_id": "no-such-lane" }),
        )
        .await
        .expect_err("missing lane");
        assert_eq!(missing.code(), "NOT_FOUND");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plan_manage_validate_denies_scoped_caller_with_hidden_lane() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        let (daemon, dir) = open_daemon("plan-validate-hidden");
        let hidden_lane = "f354-hidden-cross-mission-lane";
        daemon
            .plan_add_node(
                ids::MISSION_SEARCH,
                "atlas-app",
                v1::PlanNode {
                    id: hidden_lane.into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("add hidden lane in another mission");

        let authority = McpTokenAuthority::new().expect("authority");
        let mint_actor =
            |agent_id: &'static str, role_key: &'static str, mission_id: &'static str| {
                let (daemon, authority) = (daemon.clone(), authority.clone());
                async move {
                    crate::mcp::tools::test_support::install_live_pin(&daemon, agent_id).await;
                    let pin = daemon
                        .read(|state| state.get::<v1::Pin>(agent_id).map(|pin| pin.generation))
                        .expect("live pin");
                    let minted = authority
                        .mint_agent_token(
                            &daemon,
                            MintTokenSpec {
                                agent_id: agent_id.into(),
                                role_key: role_key.into(),
                                mission_id: mission_id.into(),
                                owner_epoch: 1,
                                pin_generation: pin,
                            },
                        )
                        .await
                        .expect("mint");
                    authority
                        .verify_agent_token(&daemon, minted.bearer())
                        .await
                        .expect("verify")
                }
            };
        let scoped = mint_actor(ids::AGENT_OFFLINE_SUITE, "worker", ids::MISSION_LIVE).await;
        let owner_args = json!({ "action": "validate", "mission_id": ids::MISSION_LIVE });

        // Phase 1: the hidden cross-mission node has no edge into MISSION_LIVE yet, so same-mission
        // callers see only their own visible DAG while cross-mission validation stays denied.
        let isolated = dispatch_mcp_tool(
            &daemon,
            &scoped,
            McpTool::PlanManage,
            Access::ReadOnly,
            &owner_args,
        )
        .await
        .expect("hidden node in another mission does not leak into this mission's graph");
        assert_eq!(isolated["advisory"], true, "{isolated}");
        assert!(
            !isolated.to_string().contains(hidden_lane),
            "hidden lane must not surface: {isolated}"
        );
        let cross_mission = dispatch_mcp_tool(
            &daemon,
            &scoped,
            McpTool::PlanManage,
            Access::ReadOnly,
            &json!({ "action": "validate", "mission_id": ids::MISSION_SEARCH }),
        )
        .await
        .expect_err("validate denies another mission");
        assert_eq!(cross_mission.code(), "PERMISSION_DENIED", "{cross_mission}");

        // Phase 2: the cross-mission edge makes the edge itself invisible to the scoped caller.
        daemon
            .plan_add_edge(ids::NODE_MAP_VIEW, hidden_lane)
            .await
            .expect("edge reaching the hidden lane");
        let denied = dispatch_mcp_tool(
            &daemon,
            &scoped,
            McpTool::PlanManage,
            Access::ReadOnly,
            &owner_args,
        )
        .await
        .expect_err("scoped caller cannot see the hidden cross-mission edge");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{denied}");

        let owner_payload = dispatch_mcp_tool(
            &daemon,
            &Actor::owner(),
            McpTool::PlanManage,
            Access::ReadOnly,
            &owner_args,
        )
        .await
        .expect("owner validates the mission");
        assert_eq!(owner_payload["advisory"], true, "{owner_payload}");
        assert!(owner_payload["metrics"]["node_count"].is_u64());
        assert!(owner_payload["diagnostics"].is_array());

        let root = mint_actor("agent-ai-root", "coordinator", ids::MISSION_IMPORT).await;
        let import_payload = dispatch_mcp_tool(
            &daemon,
            &root,
            McpTool::PlanManage,
            Access::ReadOnly,
            &json!({ "action": "validate", "mission_id": ids::MISSION_IMPORT }),
        )
        .await
        .expect("full-mission root validates its mission");
        assert_eq!(import_payload["advisory"], true, "{import_payload}");
        assert!(import_payload["metrics"]["node_count"].is_u64());
        assert!(import_payload["diagnostics"].is_array());
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn every_spawn_tool_carries_its_task_text_inline() {
        use super::super::actions::{Prepared, SpawnKind, prepare_spawn};
        let (daemon, dir) = open_daemon("task-ref");
        let owner = Actor::owner();
        let cases = [
            (
                McpTool::SpawnCoordinator,
                json!({ "task": "epic", "systems": ["a", "b", "c"] }),
            ),
            (McpTool::SpawnLead, json!({ "task": "feature" })),
            (
                McpTool::Implement,
                json!({ "owned_files": ["a.rs"], "task": "fix" }),
            ),
            (
                McpTool::Fanout,
                json!({ "recipe": "r", "instances": [{ "file": "a.rs" }] }),
            ),
            (McpTool::Research, json!({ "question": "why" })),
            (McpTool::Spec, json!({ "goal": "design" })),
            (McpTool::RequestSpecReview, json!({ "plan_id": "plan-1" })),
            (
                McpTool::RequestReview,
                json!({ "lane_id": ids::NODE_MAP_VIEW, "head_sha": ids::HEAD_248 }),
            ),
            (McpTool::RunTests, json!({ "commands": ["cargo test"] })),
        ];
        let mut kinds: Vec<_> = cases
            .into_iter()
            .map(|(tool, args)| (SpawnKind::Tool(tool), args))
            .collect();
        kinds.push((
            SpawnKind::Custom,
            json!({ "role_key": "auditor", "task": "audit", "owned_files": ["a.rs"] }),
        ));
        for (kind, mut args) in kinds {
            let map = args.as_object_mut().expect("object");
            map.insert("parent_id".into(), json!(ids::AGENT_COORDINATOR));
            map.insert("mission_id".into(), json!(ids::MISSION_LIVE));
            let Prepared::Ready(request) =
                prepare_spawn(&daemon, &owner, kind, map, &akort_proto::new_request_id())
                    .await
                    .unwrap_or_else(|err| panic!("{kind:?}: {err}"))
            else {
                panic!("{kind:?} was rejected");
            };
            assert!(request.task_ref.is_none(), "{kind:?}");
            assert!(
                request
                    .task_text
                    .as_deref()
                    .is_some_and(|text| !text.is_empty()),
                "{kind:?}"
            );
            let expected = match kind {
                SpawnKind::Tool(tool) => tool.spawn_action(),
                SpawnKind::Custom => Some(v1::SpawnAction::DelegateCustom),
            };
            assert_eq!(request.action, expected.map(|a| a as i32), "{kind:?}");
        }
        for tool in [McpTool::SpawnLead, McpTool::Research, McpTool::Spec] {
            let args = json!({ "parent_id": ids::AGENT_COORDINATOR });
            let err = dispatch_mcp_tool(&daemon, &owner, tool, Access::Full, &args)
                .await
                .expect_err("missing task");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{}", tool.name());
        }
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn delegate_custom_routes_through_the_spawn_path_when_mounted() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        let (daemon, dir) = open_daemon("custom");
        let surface = RoleSurface {
            allowed_builtin_tools: None,
            custom_roles: vec!["auditor".into()],
        };
        let authority = McpTokenAuthority::new().expect("authority");
        let mut actors = Vec::new();
        for (agent, role) in [
            (ids::AGENT_LOCATION_STREAM, "lead"),
            (ids::AGENT_OFFLINE_SUITE, "worker"),
        ] {
            let minted = authority
                .mint_agent_token(
                    &daemon,
                    MintTokenSpec {
                        agent_id: agent.into(),
                        role_key: role.into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch: 1,
                        pin_generation: daemon.read(|state| {
                            state.get::<v1::Pin>(agent).map_or(0, |pin| pin.generation)
                        }),
                    },
                )
                .await
                .expect("mint");
            actors.push(
                authority
                    .verify_agent_token(&daemon, minted.bearer())
                    .await
                    .expect("verify"),
            );
        }
        async fn call(
            daemon: &AkortDaemon,
            actor: &Actor,
            surface: Option<&RoleSurface>,
            args: Value,
        ) -> Result<ToolCallResult, McpError> {
            let args = args.as_object().expect("object").clone();
            let ActorKind::Agent { role_key, .. } = &actor.kind else {
                unreachable!("agent actors only");
            };
            let role = CanonicalRole::parse(role_key).expect("canonical test actor");
            let agent = surface.map(|surface| (role, surface));
            super::super::dispatch_delegate_custom_call(daemon, actor, agent, args).await
        }
        let valid = json!({ "role_key": "auditor", "task": "audit the lane" });

        let hidden = call(&daemon, &actors[1], Some(&surface), valid.clone())
            .await
            .expect_err("role lacks it");
        assert_eq!(hidden.code(), "NOT_FOUND");
        let unconfigured = call(
            &daemon,
            &actors[0],
            Some(&RoleSurface::default()),
            valid.clone(),
        )
        .await
        .expect_err("no custom roles");
        assert_eq!(unconfigured.code(), "NOT_FOUND");
        let ghost = call(
            &daemon,
            &actors[0],
            Some(&surface),
            json!({ "role_key": "ghost", "task": "t" }),
        )
        .await
        .expect_err("unconfigured role key");
        assert_eq!(ghost.code(), "INVALID_ARGUMENT");
        let no_task = call(
            &daemon,
            &actors[0],
            Some(&surface),
            json!({ "role_key": "auditor" }),
        )
        .await
        .expect_err("task required");
        assert_eq!(no_task.code(), "INVALID_ARGUMENT");

        let owner = Actor::owner();
        let owner_meta = || {
            Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                device_id: owner.device.clone(),
                target: Some(v1::Target {
                    environment_id: daemon.environment_id().to_owned(),
                    entity_id: Some("auditor".into()),
                    ..Default::default()
                }),
                expected_revision: 0,
            })
        };
        let body = br#"{"label":"Auditor"}"#;
        let staged = daemon
            .submit(
                &owner,
                v1::StageBatchRequest {
                    meta: owner_meta(),
                    batch_id: "custom-auditor".into(),
                    purpose: Some(v1::StagePurpose::Config as i32),
                    ordinal: 0,
                    chunk: body.to_vec(),
                    final_chunk: true,
                    digest: crate::staging::digest(body),
                },
            )
            .await
            .expect("stage role config");
        let created = daemon
            .submit(
                &owner,
                v1::UpdateRoleRequest {
                    meta: owner_meta(),
                    config_ref: staged.result,
                },
            )
            .await
            .expect("owner UpdateRole");
        assert_eq!(
            created.phase,
            Some(v1::ReceiptPhase::Completed as i32),
            "{created:?}"
        );

        let spawned = call(&daemon, &actors[0], Some(&surface), valid)
            .await
            .expect("mounted call reaches the service layer");
        assert!(!spawned.is_error, "{:?}", spawned.payload);
        assert_eq!(
            spawned.payload["phase"], "accepted",
            "{:?}",
            spawned.payload
        );
        assert_eq!(spawned.payload["result"]["kind"], "agents");
        let child_id = spawned.payload["result"]["id"]
            .as_str()
            .expect("child agent ref id")
            .to_owned();
        let child_role = daemon.read(|state| {
            state
                .get::<v1::Agent>(&child_id)
                .map(|agent| agent.role_key.clone())
        });
        assert_eq!(child_role.as_deref(), Some("auditor"));

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn custom_role_child_can_hold_a_verified_mcp_token() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        let (daemon, dir) = open_daemon("custom-token");
        daemon
            .host(|tx| {
                crate::storage::set_meta(
                    tx.sql,
                    &format!(
                        "{}auditor",
                        akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                    ),
                    "{}",
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("configure custom role");
        let authority = McpTokenAuthority::new().expect("authority");
        let mint = |agent_id: String, role_key: &'static str| {
            let daemon = daemon.clone();
            let authority = &authority;
            async move {
                let pin_generation = daemon.read(|state| {
                    state
                        .get::<v1::Pin>(&agent_id)
                        .map_or(0, |pin| pin.generation)
                });
                let minted = authority
                    .mint_agent_token(
                        &daemon,
                        MintTokenSpec {
                            agent_id,
                            role_key: role_key.into(),
                            mission_id: ids::MISSION_LIVE.into(),
                            owner_epoch: 1,
                            pin_generation,
                        },
                    )
                    .await?;
                authority.verify_agent_token(&daemon, minted.bearer()).await
            }
        };
        let lead = mint(ids::AGENT_LOCATION_STREAM.into(), "lead")
            .await
            .expect("lead token");
        let surface = RoleSurface {
            allowed_builtin_tools: None,
            custom_roles: vec!["auditor".into()],
        };
        let spawned = super::super::dispatch_delegate_custom_call(
            &daemon,
            &lead,
            Some((CanonicalRole::Lead, &surface)),
            json!({ "role_key": "auditor", "task": "audit the lane" })
                .as_object()
                .expect("object")
                .clone(),
        )
        .await
        .expect("custom spawn");
        let child_id = spawned.payload["result"]["id"]
            .as_str()
            .expect("child agent ref id")
            .to_owned();
        crate::mcp::tools::test_support::install_live_pin(&daemon, &child_id).await;
        let child = mint(child_id.clone(), "auditor")
            .await
            .expect("custom child mints and verifies a token");
        assert!(matches!(
            &child.kind,
            ActorKind::Agent { agent_id, role_key, .. }
                if agent_id == &child_id && role_key == "auditor"
        ));
        let listed = super::super::list_configured_tools_for_actor(&daemon, &child)
            .await
            .expect("custom child lists tools");
        assert_eq!(listed, list_tools_for_role(CanonicalRole::Researcher));
        let implement = super::super::dispatch_builtin_tool(
            &daemon,
            &child,
            "akort.implement",
            json!({ "parent_id": child_id, "owned_files": ["src/a.rs"] }),
        )
        .await
        .expect_err("implement is outside the researcher class");
        assert_eq!(implement.code(), "PERMISSION_DENIED");

        let narrowed = serde_json::json!({ "allowed_builtin_tools": ["plan_read"] }).to_string();
        daemon
            .host(move |tx| {
                crate::storage::set_meta(
                    tx.sql,
                    &format!(
                        "{}auditor",
                        akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                    ),
                    &narrowed,
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("narrow custom role");
        let allow = vec!["plan_read".to_owned()];
        let expected = super::super::project_tools_for_role(
            CanonicalRole::Researcher,
            &RoleSurface {
                allowed_builtin_tools: Some(allow),
                custom_roles: vec!["auditor".into()],
            },
        );
        let narrowed_list = super::super::list_configured_tools_for_actor(&daemon, &child)
            .await
            .expect("narrowed list");
        assert_eq!(narrowed_list, expected);
        assert!(
            narrowed_list.len() < listed.len(),
            "the allowlist only narrows"
        );

        let ghost = mint(ids::AGENT_OFFLINE_SUITE.into(), "ghost")
            .await
            .expect_err("unconfigured custom key cannot mint");
        assert_eq!(ghost.code(), "INVALID_ARGUMENT");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn staged_task_is_accepted_by_the_scheduler_for_a_real_spawn() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        let (daemon, dir) = open_daemon("real-spawn");
        let authority = McpTokenAuthority::new().expect("authority");
        crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: ids::AGENT_CLIENT.into(),
                    role_key: "lead".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: daemon.read(|state| {
                        state
                            .get::<v1::Pin>(ids::AGENT_CLIENT)
                            .map_or(0, |pin| pin.generation)
                    }),
                },
            )
            .await
            .expect("mint");
        let lead = authority
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect("verify");
        let payload = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::Research,
            Access::Full,
            &json!({
                "question": "what changed in the router?",
                "route_ref": { "kind": "pool", "id": ids::POOL_CLAUDE },
            }),
        )
        .await
        .expect("research spawn");
        assert_eq!(payload["phase"], "accepted", "{payload}");
        assert_eq!(payload["result"]["kind"], "agents", "{payload}");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn retried_spawn_with_one_client_request_id_replays_one_child_and_one_queue_item() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        let (daemon, dir) = open_daemon("retry");
        let authority = McpTokenAuthority::new().expect("authority");
        crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: ids::AGENT_CLIENT.into(),
                    role_key: "lead".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: daemon.read(|state| {
                        state
                            .get::<v1::Pin>(ids::AGENT_CLIENT)
                            .map_or(0, |pin| pin.generation)
                    }),
                },
            )
            .await
            .expect("mint");
        let lead = authority
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect("verify");
        let counts =
            || daemon.read(|state| (state.tables.agents.len(), state.tables.queue_items.len()));
        let before = counts();
        let args = json!({
            "question": "what changed in the router?",
            "route_ref": { "kind": "pool", "id": ids::POOL_CLAUDE },
            "client_request_id": akort_proto::new_request_id(),
        });
        let first = dispatch_mcp_tool(&daemon, &lead, McpTool::Research, Access::Full, &args)
            .await
            .expect("first call");
        let after_first = counts();
        let second = dispatch_mcp_tool(&daemon, &lead, McpTool::Research, Access::Full, &args)
            .await
            .expect("retry");
        assert_eq!(first["phase"], "accepted", "{first}");
        assert_eq!(first, second, "a retry returns the same receipt");
        assert_eq!(after_first.0, before.0 + 1, "one child");
        assert_eq!(after_first.1, before.1 + 1, "one queue item");
        assert_eq!(counts(), after_first, "the retry creates nothing");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn implement_precheck_rejects_oversized_slices_before_the_service() {
        let (daemon, dir) = open_daemon("slice");
        let lead = Actor::agent(
            "tok-lead",
            ids::AGENT_COORDINATOR,
            "lead",
            ids::MISSION_LIVE,
            1,
            0,
        );
        let call = |n: usize| {
            let paths: Vec<String> = (0..n).map(|i| format!("src/f{i}.rs")).collect();
            json!({ "parent_id": ids::AGENT_COORDINATOR, "owned_files": paths })
        };
        let zero = dispatch_mcp_tool(&daemon, &lead, McpTool::Implement, Access::Full, &call(0))
            .await
            .expect_err("zero files");
        assert_eq!(zero.code(), "INVALID_ARGUMENT");
        let rejected =
            dispatch_mcp_tool(&daemon, &lead, McpTool::Implement, Access::Full, &call(5))
                .await
                .expect("typed rejection is a payload");
        assert!(payload_is_error(&rejected));
        assert_eq!(rejected["issue"]["code"], "ISSUE_CODE_SLICE_TOO_LARGE");
        assert_eq!(rejected["next_call"], "akort.implement");
        assert_eq!(
            rejected["args"]["owned_files"]
                .as_array()
                .expect("files")
                .len(),
            4
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn adopt_args() -> Value {
        json!({ "action": "adopt", "agent_id": "agent-x", "node_id": "node-x", "plan_id": "plan-x" })
    }

    #[tokio::test]
    async fn plan_adopt_is_root_only_validated_and_routes_to_the_adopt_seam() {
        let (daemon, dir) = open_daemon("adopt");
        let owner = Actor::owner();
        let call = |access, args: Value| {
            let (daemon, owner) = (&daemon, &owner);
            async move { dispatch_mcp_tool(daemon, owner, McpTool::PlanManage, access, &args).await }
        };
        let routed = call(Access::Full, adopt_args())
            .await
            .expect_err("unknown agent");
        assert_eq!(routed.code(), "NOT_FOUND");
        for access in [Access::Subtree, Access::ReadOnly] {
            let denied = call(access, adopt_args()).await.expect_err("full only");
            assert_eq!(denied.code(), "PERMISSION_DENIED", "{access:?}");
        }
        for missing in ["agent_id", "node_id", "plan_id"] {
            let mut args = adopt_args();
            args.as_object_mut().expect("object").remove(missing);
            let invalid = call(Access::Full, args).await.expect_err("required");
            assert_eq!(invalid.code(), "INVALID_ARGUMENT", "{missing}");
        }
        let mut stray = adopt_args();
        stray["patch_ref"] = json!({ "id": "p" });
        let invalid = call(Access::Full, stray).await.expect_err("stray key");
        assert_eq!(invalid.code(), "INVALID_ARGUMENT");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn transcript_args(extra: Value) -> Value {
        let mut args = json!({ "action": "read_transcript", "agent_id": ids::AGENT_EVENTS });
        for (key, value) in extra.as_object().expect("object") {
            args[key] = value.clone();
        }
        args
    }

    #[tokio::test]
    async fn read_transcript_validates_bounds_before_authorizing_the_read() {
        use akort_daemon_authz::authz::cross_read::MIN_TRANSCRIPT_READ_TOKENS;
        use akort_proto::{MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS};
        let (daemon, dir) = open_daemon("read-transcript");
        let lead = Actor::agent(
            "tok-lead",
            ids::AGENT_COORDINATOR,
            "lead",
            ids::MISSION_LIVE,
            1,
            0,
        );
        let call = |actor: &Actor, args: Value| {
            let daemon = &daemon;
            let actor = actor.clone();
            async move {
                dispatch_mcp_tool(daemon, &actor, McpTool::SubtreeRead, Access::Full, &args).await
            }
        };
        let invalid_cases = [
            json!({ "max_tokens": MAX_TRANSCRIPT_READ_TOKENS + 1 }),
            json!({ "max_tokens": 0 }),
            json!({ "max_tokens": 1 }),
            json!({ "max_tokens": MIN_TRANSCRIPT_READ_TOKENS - 1 }),
            json!({ "max_items": MAX_TRANSCRIPT_READ_ITEMS + 1 }),
            json!({ "max_items": 0 }),
            json!({ "tail": MAX_TRANSCRIPT_READ_ITEMS + 1 }),
            json!({ "tail": 0 }),
            json!({ "tail": 3, "after_ordinal": 7 }),
            json!({ "thread_id": "thread-x" }),
            json!({ "stray_key": 1 }),
            json!({ "max_tokens": -1 }),
            json!({ "after_ordinal": -1 }),
            json!({ "max_items": "5" }),
        ];
        for extra in invalid_cases {
            for actor in [Actor::owner(), lead.clone()] {
                let err = call(&actor, transcript_args(extra.clone()))
                    .await
                    .expect_err("invalid bounds must fail before authorization");
                assert_eq!(err.code(), "INVALID_ARGUMENT", "{actor:?} {extra}");
            }
        }
        let invalid_targets = [
            json!({ "action": "read_transcript" }),
            json!({ "action": "read_transcript", "agent_id": "" }),
            json!({ "action": "read_transcript", "thread_id": "" }),
            json!({ "action": "read_transcript", "agent_id": 123 }),
            json!({ "action": "read_transcript", "thread_id": 123 }),
        ];
        for bad_target in invalid_targets {
            for actor in [Actor::owner(), lead.clone()] {
                let err = call(&actor, bad_target.clone())
                    .await
                    .expect_err("invalid target must fail before authorization");
                assert_eq!(err.code(), "INVALID_ARGUMENT", "{actor:?} {bad_target}");
            }
        }
        let valid_cases = [
            json!({}),
            json!({ "max_tokens": MIN_TRANSCRIPT_READ_TOKENS }),
            json!({ "max_tokens": MAX_TRANSCRIPT_READ_TOKENS, "max_items": MAX_TRANSCRIPT_READ_ITEMS }),
            json!({ "max_items": 1 }),
            json!({ "tail": MAX_TRANSCRIPT_READ_ITEMS }),
            json!({ "after_ordinal": 0 }),
            json!({ "after_ordinal": u64::MAX }),
        ];
        let mut expected_denial: Option<String> = None;
        for extra in valid_cases {
            let page = call(&Actor::owner(), transcript_args(extra.clone()))
                .await
                .unwrap_or_else(|err| panic!("owner read {extra}: {}", err.code()));
            if extra.get("after_ordinal") == Some(&json!(u64::MAX)) {
                assert_eq!(
                    page["items"],
                    json!([]),
                    "past-end cursor returns empty page"
                );
                assert_eq!(page["next_after_ordinal"], Value::Null);
            }
            if extra.get("max_items") == Some(&json!(1)) {
                assert!(
                    page["items"].as_array().expect("items").len() <= 1,
                    "max_items=1 cap exceeded: {page}"
                );
            }
            let err = call(&lead, transcript_args(extra.clone()))
                .await
                .expect_err("an inactive lead is denied after bounds pass");
            assert_eq!(err.code(), "PERMISSION_DENIED", "{extra}");
            let message = err.to_string();
            match &expected_denial {
                Some(prev) => assert_eq!(&message, prev, "denial wording must stay uniform"),
                None => expected_denial = Some(message),
            }
        }
        let expected_denial = expected_denial.expect("recorded denial");
        for denied_call in [
            json!({ "action": "read_transcript", "thread_id": "thread-x" }),
            json!({ "action": "read_transcript", "agent_id": "agent-does-not-exist" }),
        ] {
            for actor in [Actor::owner(), lead.clone()] {
                let err = call(&actor, denied_call.clone())
                    .await
                    .expect_err("unknown or unauthorized target denied");
                assert_eq!(err.code(), "PERMISSION_DENIED", "{actor:?} {denied_call}");
                assert_eq!(err.to_string(), expected_denial, "{actor:?} {denied_call}");
            }
        }
        let existing_thread_err = call(
            &lead,
            json!({ "action": "read_transcript", "thread_id": ids::THREAD_MAP_VIEW }),
        )
        .await
        .expect_err("inactive lead denied on existing thread");
        assert_eq!(existing_thread_err.code(), "PERMISSION_DENIED");
        assert_eq!(existing_thread_err.to_string(), expected_denial);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn red_before_green() -> Value {
        let sha = "a".repeat(40);
        json!({
            "test_command": "cargo test -p akort-daemon --lib x",
            "test_ids": ["x::y"],
            "red_at_sha": sha,
            "red_exit_code": 101,
            "red_output_digest": "sha256:red",
            "red_excerpt": "panicked",
            "green_at_sha": sha,
            "green_exit_code": 0,
            "green_output_digest": "sha256:green",
            "green_excerpt": "ok"
        })
    }

    #[tokio::test]
    async fn lane_complete_validates_red_before_green_and_reaches_the_daemon_with_its_witness() {
        let (daemon, dir) = open_daemon("rbg");
        let owner = Actor::owner();
        let call = |args: Value| {
            let (daemon, owner) = (&daemon, &owner);
            async move {
                dispatch_mcp_tool(daemon, owner, McpTool::LaneComplete, Access::Full, &args).await
            }
        };
        let done = |rbg: Value| json!({ "action": "mark_done", "node_id": ids::NODE_MAP_VIEW, "red_before_green": rbg });
        daemon
            .plan_add_node(
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: "rbg-lane".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    owner: ids::AGENT_EVENTS.into(),
                    ..Default::default()
                },
            )
            .await
            .expect("add lane");
        let stale = call(json!({
            "action": "mark_done",
            "node_id": "rbg-lane",
            "expected_revision": 0,
            "red_before_green": red_before_green()
        }))
        .await
        .expect("valid evidence reaches the daemon");
        assert_eq!(stale["phase"], "rejected", "{stale}");
        assert_eq!(stale["issue"]["code"], "ISSUE_CODE_REVISION_CONFLICT");
        let other_head = call(done(red_before_green()))
            .await
            .expect("a receipt, not a tool error");
        assert_eq!(
            other_head["issue"]["code"], "ISSUE_CODE_INVALID_ARGUMENT",
            "evidence for a head other than the linked PR head is refused: {other_head}"
        );
        let mut green_failed = red_before_green();
        green_failed["green_exit_code"] = json!(1);
        let mut red_passed = red_before_green();
        red_passed["red_exit_code"] = json!(0);
        let mut bad_sha = red_before_green();
        bad_sha["red_at_sha"] = json!("HEAD");
        let mut oversized = red_before_green();
        oversized["red_excerpt"] = json!("x".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES + 1));
        let mut unknown = red_before_green();
        unknown["extra"] = json!(1);
        let mut missing = red_before_green();
        missing
            .as_object_mut()
            .expect("object")
            .remove("test_command");
        for bad in [
            green_failed,
            red_passed,
            bad_sha,
            oversized,
            unknown,
            missing,
            json!("x"),
        ] {
            let err = call(done(bad.clone())).await.expect_err("validator");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{bad}");
        }
        let land = call(json!({
            "action": "land_lane",
            "node_id": ids::NODE_MAP_VIEW,
            "head_sha": "a".repeat(40),
            "red_before_green": red_before_green()
        }))
        .await
        .expect_err("only mark_done carries evidence");
        assert_eq!(land.code(), "INVALID_ARGUMENT");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn agent_spawn_tools_reject_model_provider_and_effort_arguments() {
        let (daemon, dir) = open_daemon("spawn-no-model");
        let lead = Actor::agent(
            "tok-lead",
            ids::AGENT_COORDINATOR,
            "lead",
            ids::MISSION_LIVE,
            1,
            0,
        );
        for tool in McpTool::ALL
            .into_iter()
            .filter(|t| t.spawn_action().is_some())
        {
            for key in ["model", "provider", "effort", "model_key", "effort_key"] {
                let err = dispatch_mcp_tool(
                    &daemon,
                    &lead,
                    tool,
                    Access::Full,
                    &json!({ key: "x", "task": "t" }),
                )
                .await
                .expect_err("override key is refused");
                assert_eq!(err.code(), "INVALID_ARGUMENT", "{} {key}", tool.name());
                assert!(
                    err.to_string().contains(key),
                    "{} {key}: {err}",
                    tool.name()
                );
            }
        }
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn finding_triage_fix_now_defaults_assignee_to_self_and_denies_foreign_assignee() {
        let (daemon, dir) = open_daemon("triage-default-assignee");
        let lead =
            super::super::test_support::live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead")
                .await;
        daemon
            .host(|tx| {
                tx.put(v1::Finding {
                    r#ref: Some(tx.make_ref("findings", "finding-self-1", 1)),
                    lane_id: ids::NODE_LOCATION_STREAM.into(),
                    severity: Some(v1::Severity::P1 as i32),
                    state: Some(v1::FindingState::Open as i32),
                    summary: "missing retry cap".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed finding");

        for bad_assignee in [ids::AGENT_CLIENT, "agent-does-not-exist", ""] {
            let denied = dispatch_mcp_tool(
                &daemon,
                &lead,
                McpTool::FindingManage,
                Access::Full,
                &json!({
                    "action": "triage",
                    "finding_id": "finding-self-1",
                    "expected_revision": 1,
                    "disposition": "fix_now",
                    "assignee": bad_assignee,
                }),
            )
            .await
            .expect_err("explicit invalid/foreign assignee must be denied");
            assert_eq!(denied.code(), "PERMISSION_DENIED", "{bad_assignee:?}");
        }

        let triaged = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::FindingManage,
            Access::Full,
            &json!({
                "action": "triage",
                "finding_id": "finding-self-1",
                "expected_revision": 1,
                "disposition": "fix_now",
            }),
        )
        .await
        .expect("omitted assignee defaults to calling agent");
        assert_eq!(triaged["phase"], "completed", "{triaged}");
        let stored = daemon
            .read(|state| state.get::<v1::Finding>("finding-self-1").cloned())
            .expect("finding exists");
        assert_eq!(
            stored.reason.as_deref(),
            Some(format!("assigned:{}", ids::AGENT_LOCATION_STREAM).as_str())
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn lane_verify_defaults_baseline_and_head_without_bypassing_validation_or_authz() {
        let (daemon, dir) = open_daemon("lane-verify-defaults");
        let lead =
            super::super::test_support::live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead")
                .await;
        crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
        let reviewer =
            super::super::test_support::live_agent(&daemon, ids::AGENT_CLIENT, "reviewer").await;
        let adopted_sha = "a".repeat(40);
        let sha_for_seed = adopted_sha.clone();
        daemon
            .host(move |tx| {
                tx.put(v1::PlanNode {
                    id: "lane-verify-default".into(),
                    revision: 1,
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    owner: ids::AGENT_LOCATION_STREAM.into(),
                    requires_pr: Some(false),
                    ..Default::default()
                });
                tx.internal().nodes.insert(
                    "lane-verify-default".into(),
                    crate::state::NodeMeta {
                        mission_id: ids::MISSION_LIVE.into(),
                        repo_id: "atlas-app".into(),
                        ..Default::default()
                    },
                );
                tx.internal().node_design_adoption.insert(
                    "lane-verify-default".into(),
                    crate::state::NodeDesignAdoption {
                        adopted_at_sha: Some(sha_for_seed),
                        adopted_by: Some(ids::AGENT_LOCATION_STREAM.into()),
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed lane");

        let accepted = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::LaneVerify,
            Access::Full,
            &json!({ "action": "verify", "node_id": "lane-verify-default" }),
        )
        .await
        .expect("omitted baseline_ref/head_sha should default from adopted_at_sha");
        assert_eq!(accepted["phase"], "accepted", "{accepted}");
        let att = daemon
            .read(|state| {
                state
                    .internal
                    .nodes
                    .get("lane-verify-default")
                    .and_then(|meta| meta.attestation.clone())
            })
            .expect("attestation recorded");
        assert_eq!(att.baseline_id, adopted_sha);
        assert_eq!(att.head_sha, adopted_sha);

        let invalid = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::LaneVerify,
            Access::Full,
            &json!({
                "action": "verify",
                "node_id": "lane-verify-default",
                "baseline_ref": { "kind": "refs", "id": "not-a-sha" },
                "head_sha": "also-bad"
            }),
        )
        .await
        .expect("invalid explicit sha returns rejected receipt");
        assert_eq!(invalid["phase"], "rejected", "{invalid}");
        assert_eq!(invalid["issue"]["code"], "ISSUE_CODE_INVALID_ARGUMENT");

        for target_node in ["lane-verify-default", "lane-does-not-exist"] {
            let denied = dispatch_mcp_tool(
                &daemon,
                &reviewer,
                McpTool::LaneVerify,
                Access::Full,
                &json!({ "action": "verify", "node_id": target_node }),
            )
            .await
            .expect_err("reviewer must be denied with omitted args");
            assert_eq!(denied.code(), "PERMISSION_DENIED", "{target_node}");
        }
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
