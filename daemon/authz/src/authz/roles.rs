use akort_proto::v1;

use super::custom_roles;
use crate::state::DaemonState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CanonicalRole {
    Root,
    SubCoordinator,
    Lead,
    Implementer,
    HighReasoningImplementer,
    Fanout,
    Researcher,
    Reviewer,
    SpecReviewer,
    Tester,
    Watcher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltInTool {
    StageUpdate,
    TodoUpdate,
    AskParent,
    Escalate,
    Delegate,
    WaveManage,
    AgentControl,
    SubtreeRead,
    WatcherSet,
    WatcherNotify,
    PlanRead,
    PlanEdit,
    PlanCompact,
    FileGrant,
    ContractRead,
    ContractPublish,
    LeaseManage,
    LaneVerify,
    ReviewSubmit,
    FindingTriage,
    FindingUpdate,
    LaneComplete,
    PrManage,
    AttachDesign,
}

impl BuiltInTool {
    pub const ALL: [Self; 24] = [
        Self::StageUpdate,
        Self::TodoUpdate,
        Self::AskParent,
        Self::Escalate,
        Self::Delegate,
        Self::WaveManage,
        Self::AgentControl,
        Self::SubtreeRead,
        Self::WatcherSet,
        Self::WatcherNotify,
        Self::PlanRead,
        Self::PlanEdit,
        Self::PlanCompact,
        Self::FileGrant,
        Self::ContractRead,
        Self::ContractPublish,
        Self::LeaseManage,
        Self::LaneVerify,
        Self::ReviewSubmit,
        Self::FindingTriage,
        Self::FindingUpdate,
        Self::LaneComplete,
        Self::PrManage,
        Self::AttachDesign,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::StageUpdate => "stage_update",
            Self::TodoUpdate => "todo_update",
            Self::AskParent => "ask_parent",
            Self::Escalate => "escalate",
            Self::Delegate => "delegate",
            Self::WaveManage => "wave_manage",
            Self::AgentControl => "agent_control",
            Self::SubtreeRead => "subtree_read",
            Self::WatcherSet => "watcher_set",
            Self::WatcherNotify => "watcher_notify",
            Self::PlanRead => "plan_read",
            Self::PlanEdit => "plan_edit",
            Self::PlanCompact => "plan_compact",
            Self::FileGrant => "file_grant",
            Self::ContractRead => "contract_read",
            Self::ContractPublish => "contract_publish",
            Self::LeaseManage => "lease_manage",
            Self::LaneVerify => "lane_verify",
            Self::ReviewSubmit => "review_submit",
            Self::FindingTriage => "finding_triage",
            Self::FindingUpdate => "finding_update",
            Self::LaneComplete => "lane_complete",
            Self::PrManage => "pr_manage",
            Self::AttachDesign => "attach_design",
        }
    }
}

/// The `UpdateRole.allowed_builtin_tools` entries for `role_key`; `None` means no narrowing. Unreadable config fails closed.
pub fn role_allowlist(sql: &rusqlite::Connection, role_key: &str) -> Option<Vec<String>> {
    let key = format!("{}{role_key}", crate::role_config::ROLE_CONFIG_META_PREFIX);
    let raw = match crate::storage::read_meta(sql, &key) {
        Ok(Some(raw)) => raw,
        Ok(None) => return None,
        Err(_) => return Some(Vec::new()),
    };
    match serde_json::from_str::<crate::role_config::RoleConfigOverride>(&raw) {
        Ok(config) => config.allowed_builtin_tools,
        Err(_) => Some(Vec::new()),
    }
}

/// Authorization class for a role key: canonical keys map to their role; a configured custom key (`role.config.<key>` row) is `Researcher`, narrowed only by `role_allowlist`.
pub fn effective_role_class(sql: &rusqlite::Connection, role_key: &str) -> Option<CanonicalRole> {
    CanonicalRole::parse(role_key).or_else(|| custom_roles::base_class(sql, role_key))
}

/// `UpdateRole` narrowing for the canonical agent row; no ledger means no narrowing is visible.
pub(super) fn agent_allowlist(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    agent_id: &str,
) -> Option<Vec<String>> {
    role_allowlist(sql?, &state.get::<v1::Agent>(agent_id)?.role_key)
}

/// The single role ∩ `UpdateRole` intersection, used by gRPC authz and MCP `tools/list` + `tools/call`.
pub fn capability_allowed(role: CanonicalRole, allow: Option<&[String]>, cap: BuiltInTool) -> bool {
    role.has_tool(cap)
        && allow.is_none_or(|entries| {
            entries
                .iter()
                .any(|entry| entry.strip_prefix("akort.").unwrap_or(entry) == cap.name())
        })
}

impl CanonicalRole {
    pub const ALL: [Self; 11] = [
        Self::Root,
        Self::SubCoordinator,
        Self::Lead,
        Self::Implementer,
        Self::HighReasoningImplementer,
        Self::Fanout,
        Self::Researcher,
        Self::Reviewer,
        Self::SpecReviewer,
        Self::Tester,
        Self::Watcher,
    ];

    pub fn parse(role_key: &str) -> Option<Self> {
        match role_key {
            "root" | "coordinator" => Some(Self::Root),
            "sub_coordinator" => Some(Self::SubCoordinator),
            "lead" => Some(Self::Lead),
            // DocsService (3C) may later grant speccer docs-write on top of the researcher surface.
            "speccer" => Some(Self::Researcher),
            "implementer" | "worker" | "mechanical" => Some(Self::Implementer),
            "high_reasoning_implementer" => Some(Self::HighReasoningImplementer),
            "fanout" => Some(Self::Fanout),
            "researcher" => Some(Self::Researcher),
            "reviewer" => Some(Self::Reviewer),
            "spec_reviewer" => Some(Self::SpecReviewer),
            "tester" => Some(Self::Tester),
            "watcher" => Some(Self::Watcher),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::SubCoordinator => "sub_coordinator",
            Self::Lead => "lead",
            Self::Implementer => "implementer",
            Self::HighReasoningImplementer => "high_reasoning_implementer",
            Self::Fanout => "fanout",
            Self::Researcher => "researcher",
            Self::Reviewer => "reviewer",
            Self::SpecReviewer => "spec_reviewer",
            Self::Tester => "tester",
            Self::Watcher => "watcher",
        }
    }

    pub fn allowed_tools(self) -> &'static [BuiltInTool] {
        crate::mcp::catalog::role_capabilities(self)
    }

    pub const fn has_tool(self, tool: BuiltInTool) -> bool {
        crate::mcp::catalog::role_has_capability(self, tool)
    }

    /// Coordinators whose mutations are confined to their own subtree.
    pub const fn is_subtree_coordinator(self) -> bool {
        matches!(self, Self::Lead | Self::SubCoordinator)
    }

    pub const fn is_leaf_worker(self) -> bool {
        matches!(
            self,
            Self::Implementer
                | Self::HighReasoningImplementer
                | Self::Researcher
                | Self::Reviewer
                | Self::SpecReviewer
                | Self::Tester
        )
    }
}
