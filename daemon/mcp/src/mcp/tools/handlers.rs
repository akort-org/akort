//! Per-tool dispatch handlers for built-in MCP tools.

use super::wave3c;
use super::*;
use crate::mcp::catalog::{Access, McpTool};

mod action_table;
mod agents;
mod browser;
mod design;
mod findings;
mod grants;
mod lane;
mod lane_complete;
mod plan;
mod prs;
mod todo;

pub(super) use action_table::action_permitted;
#[cfg(test)]
pub(super) use action_table::tool_actions;
use action_table::{classify_call, enforce_access, without};
use agents::{dispatch_agent_control, dispatch_watcher_set};
use browser::handle_browser;
use design::dispatch_attach_design;
use findings::{dispatch_finding_triage, dispatch_finding_update};
use grants::{dispatch_contract_publish, dispatch_contract_read, dispatch_file_grant};
use lane::{dispatch_lane_verify, dispatch_lease_manage};
use lane_complete::dispatch_lane_complete;
use plan::{dispatch_plan_compact, dispatch_plan_edit, dispatch_plan_read, dispatch_plan_validate};
use prs::dispatch_pr_manage;
use todo::dispatch_todo_update;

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
        McpTool::AttachDesign => dispatch_attach_design(daemon, actor, &args, &request_id).await?,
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

#[cfg(test)]
pub(super) mod dispatch_tests;
