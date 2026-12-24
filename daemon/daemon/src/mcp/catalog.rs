//! Canonical role-scoped `akort.*` MCP tool catalog (doc 07, role/tool table).

use akort_proto::v1;
use serde::{Deserialize, Serialize};

use crate::authz::{BuiltInTool, CanonicalRole, capability_allowed};
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;

pub const SLICE_CAP_MAX_FILES: usize = 4;
pub const DELEGATE_CUSTOM_TOOL_NAME: &str = "akort.delegate_custom";

pub(crate) const BROWSER_TOOLS: [&str; 17] = [
    "tabs_context",
    "tabs_create",
    "navigate",
    "resize_window",
    "read_page",
    "find",
    "get_page_text",
    "screenshot",
    "computer",
    "form_input",
    "javascript_tool",
    "upload_image",
    "read_console_messages",
    "read_network_requests",
    "clip_capture",
    "gif_capture",
    "list_bindings",
];

pub(crate) const BROWSER_READ_ONLY_TOOLS: [&str; 10] = [
    "list_bindings",
    "tabs_context",
    "read_page",
    "find",
    "get_page_text",
    "screenshot",
    "read_console_messages",
    "read_network_requests",
    "clip_capture",
    "gif_capture",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum McpTool {
    StageUpdate,
    TodoUpdate,
    AskParent,
    Escalate,
    SpawnCoordinator,
    SpawnLead,
    Implement,
    Fanout,
    Research,
    Spec,
    RequestSpecReview,
    RequestReview,
    RunTests,
    WaveManage,
    AgentControl,
    SubtreeRead,
    WatcherSet,
    WatcherNotify,
    PlanManage,
    ScopeManage,
    Docs,
    FileGrant,
    ContractManage,
    LeaseManage,
    LaneVerify,
    ReviewSubmit,
    FindingManage,
    LaneComplete,
    PrManage,
    Browser,
    ScheduleTask,
    ListScheduledTasks,
    DeleteScheduledTask,
}

impl McpTool {
    pub const ALL: [Self; 33] = [
        Self::StageUpdate,
        Self::TodoUpdate,
        Self::AskParent,
        Self::Escalate,
        Self::SpawnCoordinator,
        Self::SpawnLead,
        Self::Implement,
        Self::Fanout,
        Self::Research,
        Self::Spec,
        Self::RequestSpecReview,
        Self::RequestReview,
        Self::RunTests,
        Self::WaveManage,
        Self::AgentControl,
        Self::SubtreeRead,
        Self::WatcherSet,
        Self::WatcherNotify,
        Self::PlanManage,
        Self::ScopeManage,
        Self::Docs,
        Self::FileGrant,
        Self::ContractManage,
        Self::LeaseManage,
        Self::LaneVerify,
        Self::ReviewSubmit,
        Self::FindingManage,
        Self::LaneComplete,
        Self::PrManage,
        Self::Browser,
        Self::ScheduleTask,
        Self::ListScheduledTasks,
        Self::DeleteScheduledTask,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::StageUpdate => "akort.stage_update",
            Self::TodoUpdate => "akort.todo_update",
            Self::AskParent => "akort.ask_parent",
            Self::Escalate => "akort.escalate",
            Self::SpawnCoordinator => "akort.spawn_coordinator",
            Self::SpawnLead => "akort.spawn_lead",
            Self::Implement => "akort.implement",
            Self::Fanout => "akort.fanout",
            Self::Research => "akort.research",
            Self::Spec => "akort.spec",
            Self::RequestSpecReview => "akort.request_spec_review",
            Self::RequestReview => "akort.request_review",
            Self::RunTests => "akort.run_tests",
            Self::WaveManage => "akort.wave_manage",
            Self::AgentControl => "akort.agent_control",
            Self::SubtreeRead => "akort.subtree_read",
            Self::WatcherSet => "akort.watcher_set",
            Self::WatcherNotify => "akort.watcher_notify",
            Self::PlanManage => "akort.plan_manage",
            Self::ScopeManage => "akort.scope_manage",
            Self::Docs => "akort.docs",
            Self::FileGrant => "akort.file_grant",
            Self::ContractManage => "akort.contract_manage",
            Self::LeaseManage => "akort.lease_manage",
            Self::LaneVerify => "akort.lane_verify",
            Self::ReviewSubmit => "akort.review_submit",
            Self::FindingManage => "akort.finding_manage",
            Self::LaneComplete => "akort.lane_complete",
            Self::PrManage => "akort.pr_manage",
            Self::Browser => "akort.browser",
            Self::ScheduleTask => "akort.schedule_task",
            Self::ListScheduledTasks => "akort.list_scheduled_tasks",
            Self::DeleteScheduledTask => "akort.delete_scheduled_task",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }

    pub const fn spawn_action(self) -> Option<v1::SpawnAction> {
        match self {
            Self::SpawnCoordinator => Some(v1::SpawnAction::SpawnCoordinator),
            Self::SpawnLead => Some(v1::SpawnAction::SpawnLead),
            Self::Implement => Some(v1::SpawnAction::Implement),
            Self::Fanout => Some(v1::SpawnAction::Fanout),
            Self::Research => Some(v1::SpawnAction::Research),
            Self::Spec => Some(v1::SpawnAction::Spec),
            Self::RequestSpecReview => Some(v1::SpawnAction::RequestSpecReview),
            Self::RequestReview => Some(v1::SpawnAction::RequestReview),
            Self::RunTests => Some(v1::SpawnAction::RunTests),
            _ => None,
        }
    }
}

/// Per-(role, tool) access mode; the superscripts are the doc 07 table footnotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    Full,
    /// ¹ fanout: own wave only, mechanical leaf children only.
    OwnWave,
    /// ² direct descendants of the caller only.
    DirectDescendants,
    /// ³ read-only slice, zero mutations.
    ReadOnly,
    /// ⁴ publish only onto the caller's assigned seam node.
    SeamPublish,
    /// ⁵ edit/run/complete inside the caller's own subtree.
    Subtree,
    /// ⁷ offload tests to a tester leaf, no recursive spawning.
    TestOffload,
    /// ⁸ `UpdateFinding` only, never `TriageFinding`.
    UpdateOnly,
    /// ⁹ read-only by default; doc-sync slices may grant writes.
    ReadOnlyGrantable,
}

use Access::{
    DirectDescendants as D2, Full as F, OwnWave as W1, ReadOnly as R3, ReadOnlyGrantable as G9,
    SeamPublish as S4, Subtree as T5, TestOffload as O7, UpdateOnly as U8,
};
use McpTool as M;

const ROOT: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::TodoUpdate, F),
    (M::Escalate, F),
    (M::SpawnCoordinator, F),
    (M::SpawnLead, F),
    (M::Research, F),
    (M::Spec, F),
    (M::RequestSpecReview, F),
    (M::WaveManage, F),
    (M::AgentControl, F),
    (M::SubtreeRead, F),
    (M::WatcherSet, F),
    (M::PlanManage, F),
    (M::ScopeManage, F),
    (M::Docs, F),
    (M::ContractManage, F),
    (M::FindingManage, F),
    (M::LaneComplete, F),
    (M::PrManage, F),
    (M::Browser, F),
    (M::ScheduleTask, F),
    (M::ListScheduledTasks, F),
    (M::DeleteScheduledTask, F),
];

const SUB_COORDINATOR: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::TodoUpdate, F),
    (M::AskParent, F),
    (M::Escalate, F),
    (M::SpawnLead, F),
    (M::Research, F),
    (M::Spec, F),
    (M::RequestSpecReview, F),
    (M::WaveManage, F),
    (M::AgentControl, D2),
    (M::SubtreeRead, D2),
    (M::PlanManage, T5),
    (M::ScopeManage, T5),
    (M::Docs, F),
    (M::ContractManage, F),
    (M::FindingManage, F),
    (M::LaneComplete, T5),
    (M::PrManage, F),
    (M::Browser, F),
    (M::ScheduleTask, F),
    (M::ListScheduledTasks, F),
    (M::DeleteScheduledTask, F),
];

const LEAD: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::TodoUpdate, F),
    (M::AskParent, F),
    (M::Escalate, F),
    (M::Implement, F),
    (M::Fanout, F),
    (M::Research, F),
    (M::Spec, F),
    (M::RequestSpecReview, F),
    (M::RequestReview, F),
    (M::RunTests, F),
    (M::WaveManage, F),
    (M::AgentControl, D2),
    (M::SubtreeRead, D2),
    (M::PlanManage, T5),
    (M::ScopeManage, T5),
    (M::Docs, F),
    (M::FileGrant, F),
    (M::ContractManage, F),
    (M::LaneVerify, F),
    (M::FindingManage, F),
    (M::LaneComplete, T5),
    (M::PrManage, F),
    (M::Browser, F),
    (M::ScheduleTask, F),
    (M::ListScheduledTasks, F),
    (M::DeleteScheduledTask, F),
];

const IMPLEMENTER: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::TodoUpdate, F),
    (M::AskParent, F),
    (M::RunTests, O7),
    (M::PlanManage, R3),
    (M::Docs, G9),
    (M::ContractManage, R3),
    (M::LeaseManage, F),
    (M::LaneVerify, F),
    (M::FindingManage, U8),
    (M::Browser, F),
];

const HIGH_REASONING_IMPLEMENTER: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::TodoUpdate, F),
    (M::AskParent, F),
    (M::RunTests, O7),
    (M::PlanManage, R3),
    (M::Docs, G9),
    (M::ContractManage, S4),
    (M::LeaseManage, F),
    (M::LaneVerify, F),
    (M::FindingManage, U8),
    (M::Browser, F),
];

const FANOUT: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::AskParent, F),
    (M::Fanout, W1),
    (M::WaveManage, W1),
    (M::AgentControl, D2),
    (M::SubtreeRead, D2),
    (M::PlanManage, R3),
    (M::Docs, R3),
    (M::ContractManage, R3),
    (M::LeaseManage, F),
    (M::LaneVerify, F),
];

const RESEARCHER: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::AskParent, F),
    (M::SubtreeRead, R3),
    (M::PlanManage, R3),
    (M::Docs, R3),
    (M::ContractManage, R3),
    (M::PrManage, R3),
    (M::Browser, R3),
];

const REVIEWER: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::AskParent, F),
    (M::SubtreeRead, R3),
    (M::PlanManage, R3),
    (M::ScopeManage, R3),
    (M::Docs, R3),
    (M::ContractManage, R3),
    (M::LaneVerify, R3),
    (M::ReviewSubmit, F),
    (M::FindingManage, U8),
    (M::PrManage, R3),
    (M::Browser, R3),
];

const SPEC_REVIEWER: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::AskParent, F),
    (M::SubtreeRead, R3),
    (M::PlanManage, R3),
    (M::ScopeManage, R3),
    (M::Docs, R3),
    (M::ContractManage, R3),
    (M::ReviewSubmit, F),
    (M::FindingManage, U8),
];

const TESTER: &[(McpTool, Access)] = &[
    (M::StageUpdate, F),
    (M::TodoUpdate, F),
    (M::AskParent, F),
    (M::PlanManage, R3),
    (M::Docs, R3),
    (M::ContractManage, R3),
    (M::LeaseManage, F),
    (M::LaneVerify, F),
    (M::FindingManage, U8),
    (M::PrManage, R3),
    (M::Browser, F),
];

const WATCHER: &[(McpTool, Access)] = &[
    (M::AskParent, F),
    (M::Escalate, F),
    (M::SubtreeRead, R3),
    (M::WatcherNotify, F),
    (M::PlanManage, R3),
    (M::ContractManage, R3),
    (M::PrManage, R3),
];

pub const fn tools_for_role(role: CanonicalRole) -> &'static [(McpTool, Access)] {
    match role {
        CanonicalRole::Root => ROOT,
        CanonicalRole::SubCoordinator => SUB_COORDINATOR,
        CanonicalRole::Lead => LEAD,
        CanonicalRole::Implementer => IMPLEMENTER,
        CanonicalRole::HighReasoningImplementer => HIGH_REASONING_IMPLEMENTER,
        CanonicalRole::Fanout => FANOUT,
        CanonicalRole::Researcher => RESEARCHER,
        CanonicalRole::Reviewer => REVIEWER,
        CanonicalRole::SpecReviewer => SPEC_REVIEWER,
        CanonicalRole::Tester => TESTER,
        CanonicalRole::Watcher => WATCHER,
    }
}

pub fn tool_access(role: CanonicalRole, tool: McpTool) -> Option<Access> {
    tools_for_role(role)
        .iter()
        .find_map(|&(t, access)| (t == tool).then_some(access))
}

/// `akort.delegate_custom` costs zero schema tokens unless the owner configured custom roles.
pub const fn delegate_custom_mounted(role: CanonicalRole, has_custom_roles: bool) -> bool {
    has_custom_roles
        && matches!(
            role,
            CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
        )
}

pub const DELEGATE_CUSTOM_CAPABILITY: BuiltInTool = BuiltInTool::Delegate;

/// The one capability `action` of `tool` requires; `None` when no capability gates it (`Docs`, unknown or missing action).
pub(crate) fn action_capability(tool: McpTool, action: Option<&str>) -> Option<BuiltInTool> {
    use BuiltInTool as C;
    let Some(action) = action else {
        return only_capability(tool);
    };
    let by_action = match (tool, action) {
        (M::PlanManage, "edit_node" | "run_ready" | "review_delta" | "adopt" | "commit_dag") => {
            C::PlanEdit
        }
        (M::PlanManage, "compact_plan") => C::PlanCompact,
        (
            M::PlanManage,
            "list_nodes" | "list_edges" | "list_findings" | "get_lane_gate" | "list_file_locks"
            | "list_milestones" | "lane_inspect" | "validate",
        ) => C::PlanRead,
        (M::ScopeManage, "update") => C::PlanEdit,
        (M::ScopeManage, "get" | "check_criteria") => C::PlanRead,
        (M::ContractManage, "list") => C::ContractRead,
        (M::ContractManage, "publish") => C::ContractPublish,
        (M::FindingManage, "triage") => C::FindingTriage,
        (M::FindingManage, "update") => C::FindingUpdate,
        (M::PlanManage | M::ScopeManage | M::ContractManage | M::FindingManage, _) => return None,
        (tool, _) => return only_capability(tool),
    };
    Some(by_action)
}

/// The capability of a tool whose every action needs the same one.
fn only_capability(tool: McpTool) -> Option<BuiltInTool> {
    match capabilities(tool, Access::Full) {
        [cap] => Some(*cap),
        _ => None,
    }
}

/// Whether `role` under the `UpdateRole` allowlist may run `action` of `tool`; ungated actions survive only unnarrowed.
pub(crate) fn action_survives(
    role: CanonicalRole,
    allow: Option<&[String]>,
    tool: McpTool,
    action: Option<&str>,
) -> bool {
    match action_capability(tool, action) {
        Some(cap) => capability_allowed(role, allow, cap),
        None => allow.is_none(),
    }
}

pub const fn capabilities(tool: McpTool, access: Access) -> &'static [BuiltInTool] {
    use BuiltInTool as C;
    match (tool, access) {
        (M::StageUpdate, _) => &[C::StageUpdate],
        (M::TodoUpdate, _) => &[C::TodoUpdate],
        (M::AskParent, _) => &[C::AskParent],
        (M::Escalate, _) => &[C::Escalate],
        (
            M::SpawnCoordinator
            | M::SpawnLead
            | M::Implement
            | M::Fanout
            | M::Research
            | M::Spec
            | M::RequestSpecReview
            | M::RequestReview
            | M::RunTests,
            _,
        ) => &[C::Delegate],
        (M::WaveManage, _) => &[C::WaveManage],
        (M::AgentControl, _) => &[C::AgentControl],
        (M::SubtreeRead, _) => &[C::SubtreeRead],
        (M::WatcherSet, _) => &[C::WatcherSet],
        (M::WatcherNotify, _) => &[C::WatcherNotify],
        (M::PlanManage, F) => &[C::PlanRead, C::PlanEdit, C::PlanCompact],
        (M::PlanManage | M::ScopeManage, T5 | F) => &[C::PlanRead, C::PlanEdit],
        (M::PlanManage | M::ScopeManage, _) => &[C::PlanRead],
        // DocsService has no internal capability yet; its lane owns that gate.
        (M::Docs, _) => &[],
        (M::Browser, _) => &[],
        (M::ScheduleTask | M::ListScheduledTasks | M::DeleteScheduledTask, _) => &[],
        (M::FileGrant, _) => &[C::FileGrant],
        (M::ContractManage, R3) => &[C::ContractRead],
        (M::ContractManage, _) => &[C::ContractRead, C::ContractPublish],
        (M::LeaseManage, _) => &[C::LeaseManage],
        (M::LaneVerify, _) => &[C::LaneVerify],
        (M::ReviewSubmit, _) => &[C::ReviewSubmit],
        (M::FindingManage, U8) => &[C::FindingUpdate],
        (M::FindingManage, _) => &[C::FindingTriage, C::FindingUpdate],
        (M::LaneComplete, _) => &[C::LaneComplete],
        (M::PrManage, _) => &[C::PrManage],
    }
}

const fn slice_has(caps: &[BuiltInTool], cap: BuiltInTool) -> bool {
    let mut i = 0;
    while i < caps.len() {
        if caps[i] as u8 == cap as u8 {
            return true;
        }
        i += 1;
    }
    false
}

pub const fn role_has_capability(role: CanonicalRole, cap: BuiltInTool) -> bool {
    let tools = tools_for_role(role);
    let mut i = 0;
    while i < tools.len() {
        if slice_has(capabilities(tools[i].0, tools[i].1), cap) {
            return true;
        }
        i += 1;
    }
    false
}

type CapabilitySet = ([BuiltInTool; BuiltInTool::ALL.len()], usize);

const fn capability_set(role: CanonicalRole) -> CapabilitySet {
    let mut out = [BuiltInTool::StageUpdate; BuiltInTool::ALL.len()];
    let mut n = 0;
    let mut i = 0;
    while i < BuiltInTool::ALL.len() {
        if role_has_capability(role, BuiltInTool::ALL[i]) {
            out[n] = BuiltInTool::ALL[i];
            n += 1;
        }
        i += 1;
    }
    (out, n)
}

static CAPABILITY_SETS: [CapabilitySet; CanonicalRole::ALL.len()] = {
    let mut sets =
        [([BuiltInTool::StageUpdate; BuiltInTool::ALL.len()], 0); CanonicalRole::ALL.len()];
    let mut i = 0;
    while i < CanonicalRole::ALL.len() {
        sets[i] = capability_set(CanonicalRole::ALL[i]);
        i += 1;
    }
    sets
};

/// Internal capabilities derived from the role's tool table, in `BuiltInTool::ALL` order.
pub fn role_capabilities(role: CanonicalRole) -> &'static [BuiltInTool] {
    let index = CanonicalRole::ALL
        .iter()
        .position(|&r| r == role)
        .expect("CanonicalRole::ALL lists every role");
    let (caps, n) = &CAPABILITY_SETS[index];
    &caps[..*n]
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NextStep {
    pub hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_args: Option<serde_json::Value>,
}

/// Seam for the `next_step` lane: compute the deterministic rail attached to every `akort.*` response.
pub async fn compute_next_step(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool: McpTool,
    outcome: Result<&serde_json::Value, &McpError>,
) -> Result<NextStep, McpError> {
    crate::mcp::tools::next_step::next_step_for(daemon, actor, Some(tool), outcome).await
}

pub const MCP_TOOL_PREFIX: &str = "akort.";

const ALL_BUILTIN_TOOLS: [BuiltInTool; 23] = [
    BuiltInTool::StageUpdate,
    BuiltInTool::TodoUpdate,
    BuiltInTool::AskParent,
    BuiltInTool::Escalate,
    BuiltInTool::Delegate,
    BuiltInTool::WaveManage,
    BuiltInTool::AgentControl,
    BuiltInTool::SubtreeRead,
    BuiltInTool::WatcherSet,
    BuiltInTool::WatcherNotify,
    BuiltInTool::PlanRead,
    BuiltInTool::PlanEdit,
    BuiltInTool::PlanCompact,
    BuiltInTool::FileGrant,
    BuiltInTool::ContractRead,
    BuiltInTool::ContractPublish,
    BuiltInTool::LeaseManage,
    BuiltInTool::LaneVerify,
    BuiltInTool::ReviewSubmit,
    BuiltInTool::FindingTriage,
    BuiltInTool::FindingUpdate,
    BuiltInTool::LaneComplete,
    BuiltInTool::PrManage,
];

pub fn builtin_tool_for_name(name: &str) -> Option<BuiltInTool> {
    let suffix = name.strip_prefix(MCP_TOOL_PREFIX)?;
    ALL_BUILTIN_TOOLS
        .iter()
        .copied()
        .find(|tool| tool.name() == suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_role_tool_counts_match_doc_07() {
        let expected: [(CanonicalRole, usize); 11] = [
            (CanonicalRole::Root, 23),
            (CanonicalRole::SubCoordinator, 22),
            (CanonicalRole::Lead, 27),
            (CanonicalRole::Implementer, 11),
            (CanonicalRole::HighReasoningImplementer, 11),
            (CanonicalRole::Fanout, 11),
            (CanonicalRole::Researcher, 8),
            (CanonicalRole::Reviewer, 12),
            (CanonicalRole::SpecReviewer, 9),
            (CanonicalRole::Tester, 11),
            (CanonicalRole::Watcher, 7),
        ];
        assert_eq!(
            expected.map(|(r, _)| r),
            CanonicalRole::ALL,
            "expected table covers every role in order"
        );
        for (role, count) in expected {
            let tools = tools_for_role(role);
            assert_eq!(tools.len(), count, "role {} tool count", role.as_str());
            let mut names: Vec<_> = tools.iter().map(|(t, _)| *t).collect();
            names.sort();
            names.dedup();
            assert_eq!(
                names.len(),
                count,
                "role {} has duplicate tools",
                role.as_str()
            );
        }
        assert_eq!(McpTool::ALL.len(), 33);
        for tool in McpTool::ALL {
            assert!(tool.name().starts_with("akort."));
            assert_eq!(McpTool::from_name(tool.name()), Some(tool));
            assert!(
                CanonicalRole::ALL
                    .iter()
                    .any(|&r| tool_access(r, tool).is_some()),
                "{} is mounted on no role",
                tool.name()
            );
        }
        assert_eq!(McpTool::from_name("akort.delegate"), None);
        assert_eq!(McpTool::from_name(DELEGATE_CUSTOM_TOOL_NAME), None);
    }

    #[test]
    fn coordinator_surfaces_omit_leaf_and_nested_spawn_tools() {
        let leaf_tools = [
            M::Implement,
            M::Fanout,
            M::RequestReview,
            M::RunTests,
            M::FileGrant,
            M::LeaseManage,
            M::LaneVerify,
        ];
        for role in [CanonicalRole::Root, CanonicalRole::SubCoordinator] {
            for tool in leaf_tools {
                assert_eq!(
                    tool_access(role, tool),
                    None,
                    "{} has {}",
                    role.as_str(),
                    tool.name()
                );
            }
        }
        for role in [CanonicalRole::SubCoordinator, CanonicalRole::Lead] {
            assert_eq!(
                tool_access(role, M::SpawnCoordinator),
                None,
                "{}",
                role.as_str()
            );
        }
        assert_eq!(tool_access(CanonicalRole::Lead, M::SpawnLead), None);
        assert_eq!(
            tool_access(CanonicalRole::SubCoordinator, M::WatcherSet),
            None
        );
    }

    #[test]
    fn footnoted_access_modes_narrow_internal_capabilities() {
        use BuiltInTool as C;
        assert_eq!(tool_access(CanonicalRole::Lead, M::AgentControl), Some(D2));
        assert_eq!(tool_access(CanonicalRole::Lead, M::PlanManage), Some(T5));
        assert_eq!(tool_access(CanonicalRole::Implementer, M::Docs), Some(G9));
        assert_eq!(
            tool_access(CanonicalRole::HighReasoningImplementer, M::ContractManage),
            Some(S4)
        );
        for role in [CanonicalRole::SubCoordinator, CanonicalRole::Lead] {
            assert!(!role.has_tool(C::PlanCompact), "{}", role.as_str());
        }
        assert!(CanonicalRole::Root.has_tool(C::PlanCompact));
        for role in [
            CanonicalRole::Implementer,
            CanonicalRole::Reviewer,
            CanonicalRole::SpecReviewer,
            CanonicalRole::Tester,
        ] {
            assert!(role.has_tool(C::FindingUpdate), "{}", role.as_str());
            assert!(!role.has_tool(C::FindingTriage), "{}", role.as_str());
            assert!(!role.has_tool(C::PlanEdit), "{}", role.as_str());
        }
        assert!(!CanonicalRole::Implementer.has_tool(C::ContractPublish));
        assert!(CanonicalRole::HighReasoningImplementer.has_tool(C::ContractPublish));
        for role in CanonicalRole::ALL {
            let caps = role_capabilities(role);
            for cap in BuiltInTool::ALL {
                assert_eq!(
                    caps.contains(&cap),
                    role.has_tool(cap),
                    "{} {}",
                    role.as_str(),
                    cap.name()
                );
            }
        }
    }

    #[test]
    fn delegate_custom_mounts_only_with_custom_roles_on_spawning_coordinators() {
        for role in CanonicalRole::ALL {
            assert!(!delegate_custom_mounted(role, false));
        }
        let mounted: Vec<_> = CanonicalRole::ALL
            .into_iter()
            .filter(|&r| delegate_custom_mounted(r, true))
            .collect();
        assert_eq!(
            mounted,
            [
                CanonicalRole::Root,
                CanonicalRole::SubCoordinator,
                CanonicalRole::Lead
            ]
        );
    }

    #[test]
    fn spawn_tools_map_to_distinct_spawn_actions() {
        let actions: Vec<_> = McpTool::ALL
            .into_iter()
            .filter_map(McpTool::spawn_action)
            .collect();
        assert_eq!(actions.len(), 9);
        let mut raw: Vec<i32> = actions.iter().map(|a| *a as i32).collect();
        raw.dedup();
        assert_eq!(raw.len(), 9);
        assert!(!raw.contains(&(v1::SpawnAction::Unspecified as i32)));
    }

    #[test]
    fn no_spawn_tool_schema_exposes_model_provider_or_effort() {
        use crate::mcp::tools::{RoleSurface, project_tools_for_role};
        const FORBIDDEN: [&str; 8] = [
            "model",
            "model_key",
            "provider",
            "effort",
            "effort_key",
            "reasoning_effort",
            "harness_key",
            "pool_key",
        ];
        fn walk(value: &serde_json::Value, path: &str, found: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map {
                        let here = format!("{path}.{key}");
                        if FORBIDDEN.contains(&key.as_str()) {
                            found.push(here.clone());
                        }
                        walk(child, &here, found);
                    }
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|item| walk(item, path, found));
                }
                _ => {}
            }
        }
        let surface = RoleSurface {
            allowed_builtin_tools: None,
            custom_roles: vec!["docs-writer".into()],
        };
        let mut checked = std::collections::BTreeSet::new();
        for role in CanonicalRole::ALL {
            for tool in project_tools_for_role(role, &surface) {
                let spawns =
                    McpTool::from_name(&tool.name).is_some_and(|t| t.spawn_action().is_some());
                if !(spawns || tool.name == DELEGATE_CUSTOM_TOOL_NAME) {
                    continue;
                }
                let mut found = Vec::new();
                walk(&tool.input_schema, &tool.name, &mut found);
                assert!(found.is_empty(), "spawn tool exposes overrides: {found:?}");
                checked.insert(tool.name);
            }
        }
        assert_eq!(
            checked.len(),
            10,
            "nine spawn tools plus delegate_custom: {checked:?}"
        );
    }

    #[test]
    fn adopt_and_transcript_actions_need_existing_capabilities_only() {
        assert_eq!(
            action_capability(M::PlanManage, Some("adopt")),
            Some(BuiltInTool::PlanEdit)
        );
        assert_eq!(
            action_capability(M::SubtreeRead, Some("read_transcript")),
            Some(BuiltInTool::SubtreeRead)
        );
        assert_eq!(McpTool::ALL.len(), 33);
    }

    #[test]
    fn next_step_serializes_compactly() {
        let step = NextStep {
            hint: "run tests".into(),
            recommended_tool: Some(M::RunTests.name().into()),
            recommended_args: None,
        };
        assert_eq!(
            serde_json::to_value(&step).unwrap(),
            serde_json::json!({"hint": "run tests", "recommended_tool": "akort.run_tests"})
        );
    }
}
