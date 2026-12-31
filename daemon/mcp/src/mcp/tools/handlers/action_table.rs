use akort_daemon_authz::authz::ActorKind;
use serde_json::{Map, Value};

use crate::daemon::Actor;
use crate::mcp::McpError;
use crate::mcp::catalog::{self, Access, McpTool};
use crate::mcp::tools::{opt_str, req_str};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActionSpec {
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

pub(super) const fn write_action(name: &'static str) -> ActionSpec {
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
pub(crate) const fn tool_actions(tool: McpTool) -> Option<&'static [ActionSpec]> {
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

pub(super) const fn default_action(tool: McpTool) -> Option<&'static str> {
    match tool {
        McpTool::SubtreeRead => Some("subtree"),
        McpTool::AskParent => Some("ask"),
        McpTool::Escalate => Some("escalate"),
        McpTool::LaneVerify => Some("verify"),
        _ => None,
    }
}

pub(super) fn classify_call(
    tool: McpTool,
    args: &Map<String, Value>,
) -> Result<ActionSpec, McpError> {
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

pub(super) fn enforce_access(
    tool: McpTool,
    access: Access,
    spec: ActionSpec,
) -> Result<(), McpError> {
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

pub(super) fn actor_agent_id(actor: &Actor) -> Option<&str> {
    match &actor.kind {
        ActorKind::Agent { agent_id, .. } => Some(agent_id.as_str()),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
    }
}

pub(super) fn without(args: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    let mut out = args.clone();
    for key in keys {
        out.remove(*key);
    }
    out
}

/// Whether a caller with `access` may run `action` of `tool` through `dispatch_mcp_tool`.
pub(crate) fn action_permitted(tool: McpTool, access: Access, action: Option<&str>) -> bool {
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
