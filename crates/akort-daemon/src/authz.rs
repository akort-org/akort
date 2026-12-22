use std::collections::BTreeSet;

use akort_proto::v1;
use prost::Message;
use rusqlite::{OptionalExtension, params};
use sha2::Digest;
use subtle::ConstantTimeEq;
use tonic::Status;

use crate::daemon::Actor;
use crate::error::DaemonError;
use crate::plan_engine::{MAX_COMPACT_SELECTION, decode_run_selection_bytes};
use crate::staging::{STAGED_BATCH_KIND, digest as staged_digest, target_key};
use crate::state::{DaemonState, ref_id};

pub mod cross_read;
pub mod custom_roles;

pub const AGENT_TOKEN_PREFIX: &str = "akort-agent:";
pub const BRIDGE_TOKEN_PREFIX: &str = "akort-bridge:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActorKind {
    Owner,
    Device,
    Agent {
        token_id: String,
        agent_id: String,
        role_key: String,
        mission_id: String,
        owner_epoch: u64,
        pin_generation: u64,
    },
    Bridge {
        token_id: String,
        profile_id: String,
    },
}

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
}

impl BuiltInTool {
    pub const ALL: [Self; 23] = [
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
        }
    }
}

/// The `UpdateRole.allowed_builtin_tools` entries for `role_key`; `None` means no narrowing. Unreadable config fails closed.
pub fn role_allowlist(sql: &rusqlite::Connection, role_key: &str) -> Option<Vec<String>> {
    let key = format!("{}{role_key}", crate::harness::ROLE_CONFIG_META_PREFIX);
    let raw = match crate::storage::read_meta(sql, &key) {
        Ok(Some(raw)) => raw,
        Ok(None) => return None,
        Err(_) => return Some(Vec::new()),
    };
    match serde_json::from_str::<crate::harness::RoleConfigOverride>(&raw) {
        Ok(config) => config.allowed_builtin_tools,
        Err(_) => Some(Vec::new()),
    }
}

/// Authorization class for a role key: canonical keys map to their role; a configured custom key (`role.config.<key>` row) is `Researcher`, narrowed only by `role_allowlist`.
pub fn effective_role_class(sql: &rusqlite::Connection, role_key: &str) -> Option<CanonicalRole> {
    CanonicalRole::parse(role_key).or_else(|| custom_roles::base_class(sql, role_key))
}

/// `UpdateRole` narrowing for the canonical agent row; no ledger means no narrowing is visible.
fn agent_allowlist(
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

pub fn agent_device_id(agent_id: &str) -> String {
    format!("agent:{agent_id}")
}

pub fn token_digest_hex(bearer_token: &str) -> String {
    hex::encode(sha2::Sha256::digest(bearer_token.as_bytes()))
}

pub fn constant_time_str_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

pub fn parse_agent_bearer(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix(AGENT_TOKEN_PREFIX)?;
    let (token_id, mac_hex) = rest.split_once(':')?;
    if token_id.is_empty()
        || mac_hex.is_empty()
        || mac_hex.contains(':')
        || !mac_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some((token_id, mac_hex))
}

pub fn bridge_device_id(token_id: &str) -> String {
    format!("bridge:{token_id}")
}

pub fn parse_bridge_bearer(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix(BRIDGE_TOKEN_PREFIX)?;
    let (token_id, secret) = rest.split_once(':')?;
    let well_formed =
        |part: &str| !part.is_empty() && !part.contains(':') && !part.contains(char::is_whitespace);
    (well_formed(token_id) && well_formed(secret)).then_some((token_id, secret))
}

/// Revocation outranks expiry so a revoked bridge reports `PermissionDenied` either way.
pub fn check_bridge_token_live(
    record: &crate::ipc::BridgeTokenRecord,
    now_ms: i64,
) -> Result<(), Status> {
    if record.revoked {
        return Err(Status::permission_denied("bridge token revoked"));
    }
    if !record.is_live(now_ms) {
        return Err(Status::unauthenticated("bridge token expired"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadScope {
    OwnerOnly,
    HostAdmin,
    Plan {
        mission_id: Option<String>,
        node_id: Option<String>,
    },
    /// Browser tab/tool state; agents get the `Plan` rule for the same selector, bridges reach nothing else.
    Browser {
        mission_id: Option<String>,
        node_id: Option<String>,
    },
    Contracts {
        mission_id: Option<String>,
    },
    Subtree {
        root_id: String,
    },
    Ancestors {
        agent_id: String,
    },
    Waves {
        parent_id: Option<String>,
        wave_id: Option<String>,
    },
    Thread {
        thread_id: Option<String>,
    },
    AgentScoped {
        target_agent_id: Option<String>,
    },
    Artifacts {
        artifact_id: Option<String>,
        mission_id: Option<String>,
    },
    PullRequests {
        pr_id: Option<String>,
    },
    Leases {
        resource_key: Option<String>,
    },
    Watchers {
        watcher_id: Option<String>,
    },
    Search {
        mission_id: Option<String>,
    },
    Scope {
        mission_id: Option<String>,
        agent_id: Option<String>,
    },
    Docs {
        mission_id: Option<String>,
        project_id: Option<String>,
    },
    ScheduledTasks {
        project_id: Option<String>,
        scheduled_task_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommandAction {
    StageBatch,
    SetPermissions,
    DeclareResource,
    UpdateScope {
        criteria: Vec<v1::ScopeCriterion>,
    },
    DocsWrite,
    UpsertScheduledTask {
        scheduled_task_id: Option<String>,
        project_id: Option<String>,
        bound_mission_id: Option<String>,
        clear_bound_mission: bool,
    },
    DeleteScheduledTask {
        scheduled_task_id: String,
    },
    RunScheduledTaskNow {
        scheduled_task_id: String,
    },
    UpdateStage {
        check_id: String,
        waive: bool,
        evidence_ref: Option<v1::Ref>,
    },
    UpdateTodo {
        todo_id: String,
    },
    AskParent {
        context_ref: Option<v1::Ref>,
    },
    Escalate,
    AnswerRequest {
        request_id: String,
    },
    Spawn {
        parent_id: String,
        child_role_key: String,
        wave_id: Option<String>,
        action: Option<i32>,
        task_ref: Option<v1::Ref>,
    },
    OpenWave {
        parent_id: String,
    },
    SealWave {
        wave_id: String,
    },
    AgentControl {
        queue_item_id: Option<String>,
        allow_thread_fallback: bool,
    },
    StopSubtree {
        scope_ref: Option<v1::Ref>,
    },
    StopAll {
        scope_ref: Option<v1::Ref>,
    },
    RootTreeControl,
    SetWatcher {
        rule_ref: Option<v1::Ref>,
        action: Option<i32>,
    },
    NotifyWatcherParent {
        watcher_id: String,
    },
    PlanEdit {
        patch_ref: Option<v1::Ref>,
    },
    RunReady {
        selection_ref: Option<v1::Ref>,
    },
    ReviewDelta,
    PlanCompact {
        selection: Vec<v1::NodeRevisionPrecondition>,
        selection_ref: Option<v1::Ref>,
    },
    GrantFiles,
    ReleaseFiles {
        grant_id: Option<String>,
    },
    PublishContract {
        signature_ref: Option<v1::Ref>,
    },
    LeaseAcquire {
        holder_id: String,
    },
    LeaseRelease {
        lease_id: String,
    },
    LeaseCancelWait {
        waiter_id: String,
    },
    PlanVerifyLane,
    ReviewSubmit {
        reviewed_sha: String,
        review_slot_id: String,
        review_round: u32,
        verdict: Option<v1::ReviewVerdict>,
    },
    TriageFinding {
        disposition: Option<i32>,
        assignee: Option<String>,
        prerequisite: Option<v1::Ref>,
    },
    UpdateFinding {
        evidence_ref: Option<v1::Ref>,
    },
    LaneComplete,
    RetryLanding {
        stage_receipt: Option<v1::Ref>,
    },
    PrMutate {
        pr_id: Option<String>,
        thread_id: Option<String>,
    },
    OwnerOnly(&'static str),
    OwnerOrDeviceOnly(&'static str),
    BrowserBinding(&'static str),
}

pub fn canonical_agent_mission<'a>(state: &'a DaemonState, agent_id: &str) -> Option<&'a str> {
    state
        .internal
        .agents
        .get(agent_id)
        .map(|meta| meta.mission_id.as_str())
        .filter(|mission| !mission.is_empty())
}

pub fn canonical_node_mission<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a str> {
    state
        .internal
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.as_str())
        .filter(|mission| !mission.is_empty())
}

pub fn canonical_thread_agent<'a>(state: &'a DaemonState, thread_id: &str) -> Option<&'a str> {
    state
        .tables
        .agents
        .iter()
        .find(|(_, agent)| agent.thread_id == thread_id)
        .map(|(id, _)| id.as_str())
}

pub fn is_same_or_descendant(state: &DaemonState, ancestor_id: &str, candidate_id: &str) -> bool {
    if ancestor_id.is_empty() || candidate_id.is_empty() {
        return false;
    }
    let mut cursor = Some(candidate_id);
    for _ in 0..10_000 {
        let Some(current) = cursor else {
            return false;
        };
        if current == ancestor_id {
            return true;
        }
        cursor = state
            .tables
            .agents
            .get(current)
            .and_then(|agent| agent.parent_id.as_deref());
    }
    false
}

/// Doc 07 footnote ² roles: `agent_control` / `subtree_read` reach only direct children in the `agents` table.
pub const fn is_direct_scope_role(role: CanonicalRole) -> bool {
    matches!(
        role,
        CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout
    )
}

pub fn is_direct_child(state: &DaemonState, parent_id: &str, candidate_id: &str) -> bool {
    !parent_id.is_empty()
        && state
            .tables
            .agents
            .get(candidate_id)
            .and_then(|agent| agent.parent_id.as_deref())
            == Some(parent_id)
}

/// Footnote ² read boundary: the caller itself or one of its direct children.
pub fn is_self_or_direct_child(state: &DaemonState, caller_id: &str, candidate_id: &str) -> bool {
    caller_id == candidate_id || is_direct_child(state, caller_id, candidate_id)
}

/// Doc 07 spawn matrix: the child role keys `caller` may launch through each typed spawn action.
pub const fn spawn_children(
    caller: CanonicalRole,
    action: v1::SpawnAction,
) -> &'static [&'static str] {
    use CanonicalRole as R;
    use v1::SpawnAction as A;
    match (caller, action) {
        (R::Root, A::SpawnCoordinator) => &["sub_coordinator"],
        (R::Root | R::SubCoordinator, A::SpawnLead) => &["lead"],
        (R::Root | R::SubCoordinator | R::Lead, A::Research) => &["researcher"],
        (R::Root | R::SubCoordinator | R::Lead, A::Spec) => &["speccer"],
        (R::Root | R::SubCoordinator | R::Lead, A::RequestSpecReview) => &["spec_reviewer"],
        (R::Lead, A::Implement) => &["implementer", "high_reasoning_implementer"],
        (R::Lead, A::Fanout) => &["fanout", "mechanical"],
        (R::Lead, A::RequestReview) => &["reviewer"],
        (R::Lead | R::Implementer | R::HighReasoningImplementer, A::RunTests) => &["tester"],
        (R::Fanout, A::Fanout) => &["mechanical"],
        _ => &[],
    }
}

const fn coordinator_rank(role: CanonicalRole) -> Option<u8> {
    match role {
        CanonicalRole::Root => Some(0),
        CanonicalRole::SubCoordinator => Some(1),
        CanonicalRole::Lead => Some(2),
        CanonicalRole::Fanout => Some(3),
        _ => None,
    }
}

fn agent_role(state: &DaemonState, agent_id: &str) -> Option<CanonicalRole> {
    CanonicalRole::parse(&state.tables.agents.get(agent_id)?.role_key)
}

/// Zero nesting; Fanout hosts only `mechanical` leaves; testers nest under non-mechanical, non-fanout implementers (`None` = custom).
pub fn spawn_placement_allowed(
    state: &DaemonState,
    parent_id: &str,
    child_key: Option<&str>,
) -> bool {
    let Some(parent) = state.tables.agents.get(parent_id) else {
        return false;
    };
    let Some(parent_role) = CanonicalRole::parse(&parent.role_key) else {
        return false;
    };
    let child = child_key.and_then(CanonicalRole::parse);
    if parent_role == CanonicalRole::Fanout {
        return child_key == Some("mechanical");
    }
    let Some(child_rank) = child.and_then(coordinator_rank) else {
        if coordinator_rank(parent_role).is_some() {
            return true;
        }
        let grandparent_role = parent
            .parent_id
            .as_deref()
            .and_then(|gp| agent_role(state, gp));
        return child == Some(CanonicalRole::Tester)
            && matches!(
                parent_role,
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer
            )
            && parent.role_key != "mechanical"
            && grandparent_role != Some(CanonicalRole::Fanout);
    };
    let mut cursor = Some(parent_id);
    for _ in 0..10_000 {
        let Some(current) = cursor else {
            return true;
        };
        let Some(agent) = state.tables.agents.get(current) else {
            return false;
        };
        let rank = CanonicalRole::parse(&agent.role_key).and_then(coordinator_rank);
        if !rank.is_some_and(|rank| rank < child_rank) {
            return false;
        }
        cursor = agent.parent_id.as_deref().filter(|id| !id.is_empty());
    }
    false
}

pub fn node_in_subtree(state: &DaemonState, ancestor_id: &str, node_id: &str) -> bool {
    state
        .get::<v1::PlanNode>(node_id)
        .is_some_and(|node| is_same_or_descendant(state, ancestor_id, &node.owner))
}

/// Footnote ⁵ scope: Root reaches any node of its mission; every other coordinator only nodes its subtree owns.
pub fn coordinator_scopes_node(
    state: &DaemonState,
    agent_id: &str,
    mission_id: &str,
    node_id: &str,
) -> bool {
    if canonical_node_mission(state, node_id) != Some(mission_id) {
        return false;
    }
    let root = state
        .tables
        .agents
        .get(agent_id)
        .and_then(|agent| CanonicalRole::parse(&agent.role_key))
        == Some(CanonicalRole::Root);
    root || node_in_subtree(state, agent_id, node_id)
}

/// The slot's current assignment under `parent_id`: the bound agent holding the highest round.
pub fn review_slot_holder<'a>(
    state: &'a DaemonState,
    parent_id: &str,
    slot: &str,
) -> Option<(&'a str, &'a crate::state::ReviewBinding)> {
    state
        .tables
        .agents
        .iter()
        .filter(|(_, agent)| agent.parent_id.as_deref() == Some(parent_id))
        .filter_map(|(id, _)| {
            let binding = state.internal.agents.get(id)?.review_binding.as_ref()?;
            (binding.review_slot_id == slot).then_some((id.as_str(), binding))
        })
        .max_by_key(|(_, binding)| binding.round)
}

/// A reviewer may only submit for the `(lane_id | plan_id, head_sha, review_slot_id, round)` bound at `request_review` / `request_spec_review`, while it still holds the slot.
fn check_review_binding(
    state: &DaemonState,
    agent_id: &str,
    node_id: &str,
    reviewed_sha: &str,
    review_slot_id: &str,
    review_round: u32,
) -> Result<(), Status> {
    let Some(binding) = state
        .internal
        .agents
        .get(agent_id)
        .and_then(|meta| meta.review_binding.as_ref())
    else {
        return Err(Status::permission_denied(
            "review_submit requires a reviewer bound by request_review or request_spec_review",
        ));
    };
    let parent_id = state
        .tables
        .agents
        .get(agent_id)
        .and_then(|agent| agent.parent_id.as_deref())
        .unwrap_or_default();
    if review_slot_holder(state, parent_id, &binding.review_slot_id)
        .is_none_or(|(holder, _)| holder != agent_id)
    {
        return Err(Status::permission_denied(
            "review_submit from a reviewer superseded on its review slot",
        ));
    }
    let Some(node) = state.get::<v1::PlanNode>(node_id) else {
        return Err(Status::permission_denied(format!(
            "review_submit target {node_id} is not a plan node"
        )));
    };
    let request = v1::ReviewSubmitRequest {
        reviewed_sha: reviewed_sha.to_owned(),
        review_slot_id: review_slot_id.to_owned(),
        review_round,
        ..Default::default()
    };
    // A stale binding passes authz so decide answers REVISION_CONFLICT with the current counter.
    match crate::plan_engine::review_gates::binding_matches(binding, &request, node) {
        Err(crate::plan_engine::review_gates::BindingMismatch::Subject) => {
            Err(Status::permission_denied(format!(
                "review_submit for {node_id} at {reviewed_sha:?}, slot {review_slot_id:?}, round {review_round} does not match the reviewer's binding"
            )))
        }
        Ok(()) | Err(crate::plan_engine::review_gates::BindingMismatch::Stale(_)) => Ok(()),
    }
}

fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.is_empty())
}

fn trimmed_non_empty(value: Option<&String>) -> Option<&str> {
    value.map(|s| s.trim()).filter(|s| !s.is_empty())
}

pub(crate) fn mission_project<'a>(state: &'a DaemonState, mission_id: &str) -> Option<&'a str> {
    state
        .get::<v1::Mission>(mission_id)
        .map(|mission| mission.project_id.as_str())
        .filter(|project| !project.is_empty())
}

fn require_schedule_manager(role: CanonicalRole) -> Result<(), Status> {
    if matches!(
        role,
        CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
    ) {
        Ok(())
    } else {
        Err(Status::permission_denied(
            "scheduled tasks restricted to root, sub_coordinator, or lead",
        ))
    }
}

fn require_schedule_own_project<'a>(
    state: &'a DaemonState,
    mission_id: &str,
) -> Result<&'a str, Status> {
    mission_project(state, mission_id)
        .ok_or_else(|| Status::permission_denied("agent mission project not found"))
}

fn ensure_agent_schedule_binding(
    existing: &v1::ScheduledTask,
    mission_id: &str,
) -> Result<(), Status> {
    if trimmed_non_empty(existing.bound_mission_id.as_ref()).is_some_and(|m| m != mission_id) {
        return Err(Status::permission_denied(
            "cannot mutate or run a schedule bound to another mission",
        ));
    }
    Ok(())
}

fn authorize_agent_schedule_target(
    state: &DaemonState,
    role: CanonicalRole,
    mission_id: &str,
    scheduled_task_id: &str,
    target: &v1::Target,
) -> Result<(), Status> {
    require_schedule_manager(role)?;
    let own = require_schedule_own_project(state, mission_id)?;
    if trimmed_non_empty(target.project_id.as_ref()).is_some_and(|p| p != own) {
        return Err(Status::permission_denied(
            "cross-project scheduled task access denied",
        ));
    }
    let id = scheduled_task_id.trim();
    if !id.is_empty()
        && let Some(task) = state.get::<v1::ScheduledTask>(id)
    {
        if task.project_id != own {
            return Err(Status::permission_denied(
                "cross-project scheduled task access denied",
            ));
        }
        ensure_agent_schedule_binding(task, mission_id)?;
    }
    Ok(())
}

fn holder_authorized_for_agent(
    state: &DaemonState,
    role: CanonicalRole,
    caller_agent_id: &str,
    caller_mission_id: &str,
    holder_id: &str,
) -> bool {
    if holder_id.is_empty() {
        return false;
    }
    if holder_id == caller_agent_id {
        return true;
    }
    if state.get::<v1::Agent>(holder_id).is_some() {
        if canonical_agent_mission(state, holder_id) != Some(caller_mission_id) {
            return false;
        }
        return match role {
            CanonicalRole::Root => true,
            CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout => {
                is_same_or_descendant(state, caller_agent_id, holder_id)
            }
            _ => false,
        };
    }
    if let Some(node) = state.get::<v1::PlanNode>(holder_id) {
        if canonical_node_mission(state, holder_id) != Some(caller_mission_id) {
            return false;
        }
        return match role {
            CanonicalRole::Root => true,
            CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout => {
                is_same_or_descendant(state, caller_agent_id, &node.owner)
            }
            CanonicalRole::Implementer
            | CanonicalRole::HighReasoningImplementer
            | CanonicalRole::Tester => node.owner == caller_agent_id,
            _ => false,
        };
    }
    false
}

/// `role` is `effective_role_class(role_key)`, resolved by the caller where the ledger is readable.
pub fn verify_agent_state_fences(
    state: &DaemonState,
    agent_id: &str,
    role_key: &str,
    role: Option<CanonicalRole>,
    mission_id: &str,
    owner_epoch: u64,
    pin_generation: u64,
) -> Result<CanonicalRole, Status> {
    let role =
        role.ok_or_else(|| Status::permission_denied(format!("unknown agent role {role_key:?}")))?;
    let agent = state
        .get::<v1::Agent>(agent_id)
        .ok_or_else(|| Status::permission_denied("agent not found in canonical registry"))?;
    let row_matches = match CanonicalRole::parse(role_key) {
        Some(_) => CanonicalRole::parse(&agent.role_key) == Some(role),
        None => agent.role_key == role_key,
    };
    if !row_matches {
        return Err(Status::permission_denied(
            "agent token role does not match canonical agent role",
        ));
    }
    if canonical_agent_mission(state, agent_id) != Some(mission_id) {
        return Err(Status::permission_denied(
            "agent token mission does not match canonical mission",
        ));
    }
    let Some(mission) = state.internal.missions.get(mission_id) else {
        return Err(Status::permission_denied(
            "mission not found in canonical registry",
        ));
    };
    if mission.owner_epoch != owner_epoch {
        return Err(Status::permission_denied(
            "agent token owner_epoch is stale",
        ));
    }
    let current_pin_gen = state
        .get::<v1::Pin>(agent_id)
        .map(|pin| pin.generation)
        .ok_or_else(|| Status::permission_denied("agent has no live pin"))?;
    if current_pin_gen != pin_generation {
        return Err(Status::permission_denied(
            "agent token pin_generation is stale",
        ));
    }
    Ok(role)
}

pub fn check_agent_token_unrevoked_sql(
    conn: &rusqlite::Connection,
    token_id: &str,
    agent_id: &str,
    role_key: &str,
    mission_id: &str,
    owner_epoch: u64,
    pin_generation: u64,
) -> Result<bool, DaemonError> {
    if token_id.is_empty() {
        return Ok(false);
    }
    let revoked: Option<i64> = conn
        .query_row(
            "SELECT revoked FROM agent_tokens
             WHERE token_id = ?1
               AND agent_id = ?2
               AND role_key = ?3
               AND mission_id = ?4
               AND owner_epoch = ?5
               AND pin_generation = ?6",
            params![
                token_id,
                agent_id,
                role_key,
                mission_id,
                owner_epoch as i64,
                pin_generation as i64
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(revoked == Some(0))
}

pub fn verify_actor_active_in_tx(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
) -> Result<(), Status> {
    verify_actor_active_in_tx_at(conn, state, actor, chrono::Utc::now().timestamp_millis())
}

/// `now_ms` must come from the daemon clock so bridge expiry agrees with bearer authentication.
pub fn verify_actor_active_in_tx_at(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    now_ms: i64,
) -> Result<(), Status> {
    verify_actor_active_at(conn, state, actor, now_ms, UnknownBridge::Denied)
}

/// How a bridge whose token record is gone is refused.
#[derive(Debug, Clone, Copy)]
pub(crate) enum UnknownBridge {
    Denied,
    Unauthenticated,
}

pub(crate) fn verify_actor_active_at(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    now_ms: i64,
    unknown_bridge: UnknownBridge,
) -> Result<(), Status> {
    if state
        .get::<v1::Device>(&actor.device)
        .is_some_and(|device| device.revoked)
    {
        return Err(Status::permission_denied("device revoked"));
    }
    if let ActorKind::Bridge { token_id, .. } = &actor.kind {
        let record =
            crate::ipc::lookup_bridge_token(conn, token_id)?.ok_or_else(
                || match unknown_bridge {
                    UnknownBridge::Denied => {
                        Status::permission_denied("bridge token revoked or unknown")
                    }
                    UnknownBridge::Unauthenticated => {
                        Status::unauthenticated("unknown bridge token")
                    }
                },
            )?;
        check_bridge_token_live(&record, now_ms)?;
    }
    if let ActorKind::Agent {
        token_id,
        agent_id,
        role_key,
        mission_id,
        owner_epoch,
        pin_generation,
    } = &actor.kind
    {
        let active = check_agent_token_unrevoked_sql(
            conn,
            token_id,
            agent_id,
            role_key,
            mission_id,
            *owner_epoch,
            *pin_generation,
        )?;
        if !active {
            return Err(Status::permission_denied("agent token revoked or inactive"));
        }
        verify_agent_state_fences(
            state,
            agent_id,
            role_key,
            effective_role_class(conn, role_key),
            mission_id,
            *owner_epoch,
            *pin_generation,
        )?;
    }
    Ok(())
}

/// Wave scope shared by request authorization and member row visibility: same mission, and leads/fanouts only reach their own descendants' waves.
fn wave_parent_in_scope(
    state: &DaemonState,
    role: CanonicalRole,
    agent_id: &str,
    mission_id: &str,
    wave_parent_id: &str,
) -> Result<(), Status> {
    if canonical_agent_mission(state, wave_parent_id) != Some(mission_id) {
        return Err(Status::permission_denied("cross-mission wave read denied"));
    }
    if matches!(
        role,
        CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout
    ) && !is_same_or_descendant(state, agent_id, wave_parent_id)
    {
        return Err(Status::permission_denied(
            "lead/fanout wave read restricted to own descendants",
        ));
    }
    Ok(())
}

/// Wave member rows are visible iff the viewer holds `wave_manage` and the wave is within its wave scope; independent of `subtree_read`.
pub fn agent_can_see_wave_member(state: &DaemonState, viewer: &Viewer<'_>, wave_id: &str) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => viewer.role.is_some_and(|role| {
            viewer.has(BuiltInTool::WaveManage)
                && state.get::<v1::Wave>(wave_id).is_some_and(|wave| {
                    wave_parent_in_scope(state, role, agent_id, mission_id, &wave.parent_id).is_ok()
                })
        }),
        ActorKind::Bridge { .. } => false,
    }
}

/// The viewer's caps must come from `effective_role_class` / `role_allowlist` for its key.
pub fn authorize_read(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    scope: &ReadScope,
) -> Result<(), Status> {
    match &viewer.actor.kind {
        ActorKind::Owner => Ok(()),
        ActorKind::Device => match scope {
            ReadScope::OwnerOnly => Err(Status::permission_denied(
                "owner-only read denied for paired device",
            )),
            ReadScope::Thread { thread_id } => {
                if let Some(tid) = non_empty(thread_id.as_ref())
                    && is_imported_thread(tid)
                    && !agent_can_see_thread(state, viewer, tid)
                {
                    return Err(Status::permission_denied(
                        "imported session thread is outside caller scope",
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        },
        ActorKind::Agent {
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
            ..
        } => {
            let role = verify_agent_state_fences(
                state,
                agent_id,
                role_key,
                viewer.role,
                mission_id,
                *owner_epoch,
                *pin_generation,
            )?;
            authorize_agent_read(
                state,
                role,
                viewer.allow.as_deref(),
                agent_id,
                mission_id,
                scope,
            )
        }
        ActorKind::Bridge { .. } => match scope {
            ReadScope::Browser { .. } => Ok(()),
            _ => Err(Status::permission_denied(BRIDGE_LIMITED)),
        },
    }
}

const BRIDGE_LIMITED: &str = "bridge credential is limited to local browser RPCs";

fn authorize_agent_read(
    state: &DaemonState,
    role: CanonicalRole,
    allow: Option<&[String]>,
    agent_id: &str,
    mission_id: &str,
    scope: &ReadScope,
) -> Result<(), Status> {
    let has = |cap| capability_allowed(role, allow, cap);
    match scope {
        ReadScope::OwnerOnly | ReadScope::HostAdmin => Err(Status::permission_denied(
            "host/admin read denied for agent actor",
        )),
        ReadScope::Plan {
            mission_id: req_mission,
            node_id,
        } => {
            if !has(BuiltInTool::PlanRead) {
                return Err(Status::permission_denied("plan_read capability required"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission plan read denied"));
            }
            if let Some(nid) = non_empty(node_id.as_ref())
                && state.get::<v1::PlanNode>(nid).is_some()
                && canonical_node_mission(state, nid) != Some(mission_id)
            {
                return Err(Status::permission_denied("cross-mission node read denied"));
            }
            Ok(())
        }
        ReadScope::Browser {
            mission_id: req_mission,
            node_id,
        } => authorize_agent_read(
            state,
            role,
            allow,
            agent_id,
            mission_id,
            &ReadScope::Plan {
                mission_id: req_mission.clone(),
                node_id: node_id.clone(),
            },
        ),
        ReadScope::Contracts {
            mission_id: req_mission,
        } => {
            if !has(BuiltInTool::ContractRead) {
                return Err(Status::permission_denied(
                    "contract_read capability required",
                ));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission contract read denied",
                ));
            }
            Ok(())
        }
        ReadScope::Subtree { root_id } => {
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "subtree_read capability required",
                ));
            }
            if root_id.is_empty() {
                return Err(Status::permission_denied(
                    "agent subtree read requires root_id",
                ));
            }
            if canonical_agent_mission(state, root_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission subtree read denied",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, root_id) {
                return Err(Status::permission_denied(
                    "subtree_read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::Ancestors {
            agent_id: target_agent,
        } => {
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "subtree_read capability required",
                ));
            }
            if target_agent.is_empty() {
                return Err(Status::permission_denied(
                    "agent ancestor read requires agent_id",
                ));
            }
            if canonical_agent_mission(state, target_agent) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission ancestor read denied",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, target_agent)
            {
                return Err(Status::permission_denied(
                    "ancestor read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::Waves { parent_id, wave_id } => {
            if !has(BuiltInTool::WaveManage) && !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "wave_manage or subtree_read capability required",
                ));
            }
            if let Some(wid) = non_empty(wave_id.as_ref())
                && let Some(wave) = state.get::<v1::Wave>(wid)
            {
                wave_parent_in_scope(state, role, agent_id, mission_id, &wave.parent_id)?;
            }
            if let Some(pid) = non_empty(parent_id.as_ref()) {
                wave_parent_in_scope(state, role, agent_id, mission_id, pid)?;
            }
            Ok(())
        }
        ReadScope::Thread { thread_id } => {
            let Some(tid) = non_empty(thread_id.as_ref()) else {
                return Ok(());
            };
            if is_imported_thread(tid) {
                let visible = imported_thread_scope(state, tid).is_some_and(|scope| {
                    scope.scrubbed
                        && scope.mission_id.as_deref() == Some(mission_id)
                        && has(BuiltInTool::SubtreeRead)
                });
                return if visible {
                    Ok(())
                } else {
                    Err(Status::permission_denied(
                        "imported session thread is outside agent mission scope",
                    ))
                };
            }
            let self_thread = state
                .get::<v1::Agent>(agent_id)
                .map(|agent| agent.thread_id.as_str());
            if self_thread == Some(tid) {
                return Ok(());
            }
            let Some(owner) = canonical_thread_agent(state, tid) else {
                return Err(Status::permission_denied("unknown thread denied for agent"));
            };
            if canonical_agent_mission(state, owner) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission thread read denied",
                ));
            }
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "cannot read another agent's thread",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, owner) {
                return Err(Status::permission_denied(
                    "thread read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::AgentScoped { target_agent_id } => {
            let Some(tid) = non_empty(target_agent_id.as_ref()) else {
                return Ok(());
            };
            if tid == agent_id {
                return Ok(());
            }
            if canonical_agent_mission(state, tid) != Some(mission_id) {
                return Err(Status::permission_denied("cross-mission agent read denied"));
            }
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "cannot read another agent's records",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, tid) {
                return Err(Status::permission_denied(
                    "agent read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::Artifacts {
            artifact_id,
            mission_id: req_mission,
        } => {
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission artifact read denied",
                ));
            }
            if let Some(aid) = non_empty(artifact_id.as_ref()) {
                let base_id = aid.split('/').next().unwrap_or(aid);
                if let Some(artifact) = state
                    .get::<v1::Artifact>(aid)
                    .or_else(|| state.get::<v1::Artifact>(base_id))
                    && !artifact_readable_by_mission(state, mission_id, agent_id, artifact)
                {
                    return Err(Status::permission_denied(
                        "artifact outside agent mission scope",
                    ));
                }
            }
            Ok(())
        }
        ReadScope::PullRequests { pr_id } => {
            if !has(BuiltInTool::PrManage) {
                return Err(Status::permission_denied("pr_manage capability required"));
            }
            if let Some(pid) = non_empty(pr_id.as_ref())
                && let Some(pr) = state.get::<v1::PullRequest>(pid)
                && (pr.lane_id.is_empty()
                    || canonical_node_mission(state, &pr.lane_id) != Some(mission_id))
            {
                return Err(Status::permission_denied("cross-mission PR read denied"));
            }
            Ok(())
        }
        ReadScope::Leases { .. } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            Ok(())
        }
        ReadScope::Watchers { watcher_id } => {
            if role != CanonicalRole::Watcher && !has(BuiltInTool::WatcherSet) {
                return Err(Status::permission_denied(
                    "watcher read restricted to root or watcher role",
                ));
            }
            if let Some(wid) = non_empty(watcher_id.as_ref())
                && let Some(watcher) = state.get::<v1::Watcher>(wid)
            {
                if role == CanonicalRole::Watcher && watcher.root_id != agent_id {
                    return Err(Status::permission_denied(
                        "watcher may only inspect its own watcher record",
                    ));
                }
                if canonical_agent_mission(state, &watcher.root_id) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "cross-mission watcher read denied",
                    ));
                }
            }
            Ok(())
        }
        ReadScope::Search {
            mission_id: req_mission,
        } => {
            if !has(BuiltInTool::SubtreeRead) && !has(BuiltInTool::PlanRead) {
                return Err(Status::permission_denied("search denied for agent role"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission search denied"));
            }
            Ok(())
        }
        ReadScope::Scope {
            mission_id: req_mission,
            agent_id: lead,
        } => {
            let readable = matches!(
                role,
                CanonicalRole::Root
                    | CanonicalRole::SubCoordinator
                    | CanonicalRole::Lead
                    | CanonicalRole::Reviewer
                    | CanonicalRole::SpecReviewer
            );
            if !readable {
                return Err(Status::permission_denied(
                    "scope_manage denied for agent role",
                ));
            }
            if !has(BuiltInTool::PlanRead) {
                return Err(Status::permission_denied("plan_read capability required"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id)
                || non_empty(lead.as_ref())
                    .is_some_and(|lead| canonical_agent_mission(state, lead) != Some(mission_id))
            {
                return Err(Status::permission_denied("cross-mission scope read denied"));
            }
            let own_line = |lead: &str| {
                is_same_or_descendant(state, agent_id, lead)
                    || is_same_or_descendant(state, lead, agent_id)
            };
            if role != CanonicalRole::Root
                && non_empty(lead.as_ref()).is_some_and(|lead| !own_line(lead))
            {
                return Err(Status::permission_denied(
                    "scope read restricted to own ancestry line",
                ));
            }
            Ok(())
        }
        ReadScope::Docs {
            mission_id: req_mission,
            project_id,
        } => {
            if role == CanonicalRole::Watcher {
                return Err(Status::permission_denied("docs denied for agent role"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission docs read denied"));
            }
            require_own_docs_project(state, mission_id, non_empty(project_id.as_ref()))
        }
        ReadScope::ScheduledTasks {
            project_id,
            scheduled_task_id,
        } => {
            require_schedule_manager(role)?;
            let own = require_schedule_own_project(state, mission_id)?;
            if trimmed_non_empty(project_id.as_ref()).is_some_and(|p| p != own) {
                return Err(Status::permission_denied(
                    "cross-project scheduled task read denied",
                ));
            }
            if let Some(id) = trimmed_non_empty(scheduled_task_id.as_ref())
                && let Some(task) = state.get::<v1::ScheduledTask>(id)
                && task.project_id != own
            {
                return Err(Status::permission_denied(
                    "cross-project scheduled task read denied",
                ));
            }
            Ok(())
        }
    }
}

/// Agents read and write only the docs of their own mission's project; a missing project fails closed.
fn require_own_docs_project(
    state: &DaemonState,
    mission_id: &str,
    requested: Option<&str>,
) -> Result<(), Status> {
    let own = mission_project(state, mission_id);
    match (requested, own) {
        (Some(requested), Some(own)) if requested == own => Ok(()),
        (None, _) => Err(Status::permission_denied("docs project is required")),
        _ => Err(Status::permission_denied(
            "cross-project docs access denied",
        )),
    }
}

/// Exact incoming command identity for replay-aware pre-replay authorization checks.
#[derive(Debug, Clone, Copy)]
pub struct ReplayContext<'a> {
    pub method: &'a str,
    pub client_request_id: &'a str,
    pub request_bytes: &'a [u8],
}

/// Authorizes without a `ReplayContext`, so replay-only exceptions (post-unlink PR retry) are denied.
pub fn authorize_command_with_sql(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    action: &CommandAction,
    target: &v1::Target,
) -> Result<(), Status> {
    authorize_command_with_replay(sql, state, actor, action, target, None)
}

pub fn authorize_command_with_replay(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    action: &CommandAction,
    target: &v1::Target,
    replay: Option<ReplayContext<'_>>,
) -> Result<(), Status> {
    match &actor.kind {
        ActorKind::Owner => Ok(()),
        ActorKind::Device => match action {
            CommandAction::OwnerOnly(method) => Err(Status::permission_denied(format!(
                "paired device is not authorized for owner-only command {method}"
            ))),
            CommandAction::DeclareResource => Err(Status::permission_denied(
                "paired device is not authorized for owner-only command DeclareResourceRequest",
            )),
            CommandAction::ReviewDelta => Err(Status::permission_denied(
                "review_delta requires root or owner",
            )),
            // review_submit's binding and round-budget exemption is the Owner's alone; decide relies on this deny.
            CommandAction::ReviewSubmit { .. } => Err(Status::permission_denied(
                "review_submit requires a bound reviewer or the owner",
            )),
            CommandAction::UpdateScope { criteria } => crate::plan_engine::scope::deny_waiver(
                sql,
                target,
                criteria,
                "paired device may not waive scope criteria",
            ),
            CommandAction::UpdateStage { waive: true, .. } => Err(Status::permission_denied(
                "paired device may not waive stage checks",
            )),
            _ => Ok(()),
        },
        ActorKind::Agent {
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
            ..
        } => {
            // Without a ledger only canonical keys resolve; custom keys fail closed.
            let resolved = sql.map_or_else(
                || CanonicalRole::parse(role_key),
                |conn| effective_role_class(conn, role_key),
            );
            let role = verify_agent_state_fences(
                state,
                agent_id,
                role_key,
                resolved,
                mission_id,
                *owner_epoch,
                *pin_generation,
            )?;
            if non_empty(target.mission_id.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission mutation denied"));
            }
            if target.owner_epoch != 0 && target.owner_epoch != *owner_epoch {
                return Err(Status::permission_denied(
                    "target owner_epoch does not match agent token",
                ));
            }
            authorize_agent_command(
                sql,
                state,
                role,
                agent_id,
                mission_id,
                &actor.principal,
                &actor.device,
                action,
                target,
                replay,
            )
        }
        ActorKind::Bridge { .. } => match action {
            CommandAction::BrowserBinding(_) => Ok(()),
            _ => Err(Status::permission_denied(BRIDGE_LIMITED)),
        },
    }
}

fn require_live_node_in_mission(
    state: &DaemonState,
    mission_id: &str,
    node_id: &str,
) -> Result<(), Status> {
    if node_id.is_empty() {
        return Err(Status::permission_denied("target node_id is required"));
    }
    if state.get::<v1::PlanNode>(node_id).is_none() {
        return Err(Status::permission_denied(
            "target node not found in caller mission",
        ));
    }
    if canonical_node_mission(state, node_id) != Some(mission_id) {
        return Err(Status::permission_denied(
            "target node belongs to another mission",
        ));
    }
    Ok(())
}

fn read_sealed_for_authz(
    sql: &rusqlite::Connection,
    state: &DaemonState,
    actor_principal: &str,
    reference: &v1::Ref,
    expected_purpose: v1::StagePurpose,
    consumer: &v1::Target,
) -> Result<Vec<u8>, Status> {
    if reference.kind != STAGED_BATCH_KIND || reference.id.is_empty() {
        return Err(Status::permission_denied("invalid staged batch reference"));
    }
    if !reference.environment_id.is_empty() && reference.environment_id != consumer.environment_id {
        return Err(Status::permission_denied(
            "staged batch environment mismatch",
        ));
    }
    let Some(binding) = state.internal.staged_bindings.get(&reference.id) else {
        return Err(Status::permission_denied(
            "staged batch binding not found for caller",
        ));
    };
    let thread_entity_only_ok = consumer.thread_id.is_some()
        && consumer.entity_id.is_some()
        && binding.target_key
            == target_key(&v1::Target {
                environment_id: consumer.environment_id.clone(),
                mission_id: None,
                thread_id: consumer.thread_id.clone(),
                entity_id: consumer.entity_id.clone(),
                ..Default::default()
            });
    let target_ok = binding.target_key.is_empty()
        || binding.target_key == target_key(consumer)
        || thread_entity_only_ok;
    if binding.principal_id != actor_principal
        || binding.environment_id != consumer.environment_id
        || !target_ok
    {
        return Err(Status::permission_denied(
            "staged batch binding does not match caller or target",
        ));
    }
    let row: Option<(i32, String, Vec<u8>)> = sql
        .query_row(
            "SELECT purpose, digest, body FROM staged_batches WHERE batch_id = ?1",
            params![reference.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(DaemonError::from)?;
    let Some((purpose, saved_digest, body)) = row else {
        return Err(Status::permission_denied("staged batch not sealed"));
    };
    if purpose != expected_purpose as i32 || staged_digest(&body) != saved_digest {
        return Err(Status::permission_denied(
            "staged batch purpose or digest mismatch",
        ));
    }
    Ok(body)
}

fn authorize_agent_artifact_ref(
    state: &DaemonState,
    mission_id: &str,
    agent_id: &str,
    actor_principal: &str,
    target: &v1::Target,
    reference: &v1::Ref,
) -> Result<(), Status> {
    if !reference.environment_id.is_empty() && reference.environment_id != target.environment_id {
        return Err(Status::permission_denied(
            "artifact reference environment mismatch",
        ));
    }
    if reference.id.is_empty() {
        return Ok(());
    }
    if reference.kind == STAGED_BATCH_KIND {
        let Some(binding) = state.internal.staged_bindings.get(&reference.id) else {
            return Err(Status::permission_denied(
                "staged batch binding not found for caller",
            ));
        };
        if binding.principal_id != actor_principal
            || binding.environment_id != target.environment_id
        {
            return Err(Status::permission_denied(
                "staged batch reference does not belong to caller",
            ));
        }
        return Ok(());
    }
    let base_id = reference.id.split('/').next().unwrap_or(&reference.id);
    if let Some(artifact) = state
        .get::<v1::Artifact>(&reference.id)
        .or_else(|| state.get::<v1::Artifact>(base_id))
    {
        if !artifact_readable_by_mission(state, mission_id, agent_id, artifact) {
            return Err(Status::permission_denied(
                "referenced artifact is outside caller mission scope",
            ));
        }
    } else if state.get::<v1::Chunk>(&reference.id).is_some() {
        return Err(Status::permission_denied(
            "referenced chunk has no readable parent artifact",
        ));
    }
    Ok(())
}

fn lookup_live_watcher_by_entity<'a>(
    state: &'a DaemonState,
    eid: &str,
) -> Option<(&'a str, Option<&'a str>)> {
    state
        .tables
        .watchers
        .get_key_value(eid)
        .map(|(wid, watcher)| {
            (
                wid.as_str(),
                canonical_agent_mission(state, &watcher.root_id),
            )
        })
        .or_else(|| {
            state
                .tables
                .watchers
                .iter()
                .find(|(_, watcher)| watcher.root_id == eid)
                .map(|(wid, watcher)| {
                    (
                        wid.as_str(),
                        canonical_agent_mission(state, &watcher.root_id),
                    )
                })
        })
}

fn lookup_removed_watcher_by_entity<'a>(
    state: &'a DaemonState,
    eid: &str,
) -> Option<(&'a str, &'a str)> {
    if !state.tables.watchers.contains_key(eid)
        && let Some((wid, mission)) = state.internal.removed_watcher_missions.get_key_value(eid)
        && !mission.is_empty()
    {
        return Some((wid.as_str(), mission.as_str()));
    }
    let mut matches = state
        .internal
        .removed_watcher_targets
        .iter()
        .filter_map(|(wid, meta)| {
            if state.tables.watchers.contains_key(wid.as_str()) || meta.root_id != eid {
                return None;
            }
            state
                .internal
                .removed_watcher_missions
                .get(wid)
                .filter(|mission| !mission.is_empty())
                .map(|mission| (wid.as_str(), mission.as_str()))
        });
    let first = matches.next()?;
    if matches.any(|(_, mission)| mission != first.1) {
        return None;
    }
    Some(first)
}

fn lookup_live_watcher_by_rule<'a>(
    state: &'a DaemonState,
    rid: &str,
) -> Option<(&'a str, Option<&'a str>)> {
    state
        .tables
        .watchers
        .iter()
        .find(|(_, watcher)| ref_id(&watcher.rule_ref) == rid)
        .map(|(wid, watcher)| {
            (
                wid.as_str(),
                canonical_agent_mission(state, &watcher.root_id),
            )
        })
}

fn lookup_removed_watcher_by_rule<'a>(
    state: &'a DaemonState,
    rid: &str,
    preferred_wid: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    if let Some(wid) = preferred_wid
        && !state.tables.watchers.contains_key(wid)
        && state
            .internal
            .removed_watcher_targets
            .get(wid)
            .is_some_and(|meta| !meta.rule_id.is_empty() && meta.rule_id == rid)
        && let Some((stored_wid, mission)) =
            state.internal.removed_watcher_missions.get_key_value(wid)
        && !mission.is_empty()
    {
        return Some((stored_wid.as_str(), mission.as_str()));
    }
    let mut matches = state
        .internal
        .removed_watcher_targets
        .iter()
        .filter_map(|(wid, meta)| {
            if state.tables.watchers.contains_key(wid.as_str())
                || meta.rule_id.is_empty()
                || meta.rule_id != rid
            {
                return None;
            }
            state
                .internal
                .removed_watcher_missions
                .get(wid)
                .filter(|mission| !mission.is_empty())
                .map(|mission| (wid.as_str(), mission.as_str()))
        });
    let first = matches.next()?;
    if matches.any(|(_, mission)| mission != first.1) {
        return None;
    }
    Some(first)
}

fn resolve_canonical_watcher<'a>(
    state: &'a DaemonState,
    target: &v1::Target,
    rule_ref: Option<&v1::Ref>,
    allow_removed: bool,
) -> Result<(&'a str, Option<&'a str>), Status> {
    if let Some(rule) = rule_ref
        && !rule.environment_id.is_empty()
        && rule.environment_id != target.environment_id
    {
        return Err(Status::permission_denied(
            "watcher rule_ref environment mismatch",
        ));
    }
    let by_entity = match non_empty(target.entity_id.as_ref()) {
        Some(eid) => {
            let found = lookup_live_watcher_by_entity(state, eid).or_else(|| {
                allow_removed
                    .then(|| lookup_removed_watcher_by_entity(state, eid))
                    .flatten()
                    .map(|(wid, mission)| (wid, Some(mission)))
            });
            if found.is_none() {
                return Err(Status::permission_denied("unknown watcher target"));
            }
            found
        }
        None => None,
    };
    let rule_id = rule_ref.map(|r| r.id.as_str()).filter(|id| !id.is_empty());
    let preferred_wid = by_entity.map(|(wid, _)| wid);
    let by_rule = rule_id.and_then(|rid| {
        lookup_live_watcher_by_rule(state, rid).or_else(|| {
            allow_removed
                .then(|| lookup_removed_watcher_by_rule(state, rid, preferred_wid))
                .flatten()
                .map(|(wid, mission)| (wid, Some(mission)))
        })
    });
    if let (Some((wid1, _)), Some((wid2, _))) = (by_entity, by_rule)
        && wid1 != wid2
    {
        return Err(Status::permission_denied(
            "conflicting watcher target and rule_ref",
        ));
    }
    by_entity
        .or(by_rule)
        .ok_or_else(|| Status::permission_denied("watcher target not found"))
}

fn resolve_pr_for_thread<'a>(
    state: &'a DaemonState,
    thread_id: &str,
    target: &v1::Target,
) -> Result<(&'a v1::ReviewThread, &'a v1::PullRequest), Status> {
    if thread_id.is_empty() {
        return Err(Status::permission_denied("PR review thread_id is required"));
    }
    let thread = state
        .get::<v1::ReviewThread>(thread_id)
        .ok_or_else(|| Status::permission_denied("PR review thread not found"))?;
    let pr = state
        .get::<v1::PullRequest>(&thread.pr_id)
        .ok_or_else(|| Status::permission_denied("PR for review thread not found"))?;
    if let Some(eid) = non_empty(target.entity_id.as_ref())
        && eid != thread_id
        && eid != thread.pr_id
    {
        return Err(Status::permission_denied(
            "PR thread target entity_id does not match canonical PR or thread",
        ));
    }
    if let Some(nid) = non_empty(target.node_id.as_ref())
        && (pr.lane_id.is_empty() || nid != pr.lane_id)
    {
        return Err(Status::permission_denied(
            "PR thread target node_id does not match canonical PR lane",
        ));
    }
    Ok((thread, pr))
}

#[allow(clippy::too_many_arguments)]
fn authorize_agent_command(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    role: CanonicalRole,
    agent_id: &str,
    mission_id: &str,
    actor_principal: &str,
    actor_device: &str,
    action: &CommandAction,
    target: &v1::Target,
    replay: Option<ReplayContext<'_>>,
) -> Result<(), Status> {
    let allow = agent_allowlist(sql, state, agent_id);
    let has = |cap| capability_allowed(role, allow.as_deref(), cap);
    match action {
        CommandAction::StageBatch => {
            if let Some(nid) = non_empty(target.node_id.as_ref()) {
                require_live_node_in_mission(state, mission_id, nid)?;
            }
            if let Some(tid) = non_empty(target.thread_id.as_ref()) {
                let Some(owner) = canonical_thread_agent(state, tid) else {
                    return Err(Status::permission_denied(
                        "unknown thread target denied for staged batch",
                    ));
                };
                if canonical_agent_mission(state, owner) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch target denied",
                    ));
                }
            }
            if let Some(eid) = non_empty(target.entity_id.as_ref()) {
                if state.get::<v1::Agent>(eid).is_some()
                    && canonical_agent_mission(state, eid) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch entity denied",
                    ));
                }
                if state.get::<v1::PlanNode>(eid).is_some()
                    && canonical_node_mission(state, eid) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch node entity denied",
                    ));
                }
                if let Some(pr) = state.get::<v1::PullRequest>(eid)
                    && (pr.lane_id.is_empty()
                        || canonical_node_mission(state, &pr.lane_id) != Some(mission_id))
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch PR entity denied",
                    ));
                }
                if let Some(finding) = state.get::<v1::Finding>(eid)
                    && canonical_node_mission(state, &finding.lane_id) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch finding entity denied",
                    ));
                }
                if let Some(watcher) = state.get::<v1::Watcher>(eid)
                    && canonical_agent_mission(state, &watcher.root_id) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch watcher entity denied",
                    ));
                }
                if let Some(item) = state.get::<v1::QueueItem>(eid)
                    && canonical_thread_agent(state, &item.thread_id)
                        .and_then(|owner| canonical_agent_mission(state, owner))
                        != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch queue entity denied",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::UpdateStage {
            check_id,
            waive,
            evidence_ref,
        } => {
            if !has(BuiltInTool::StageUpdate) {
                return Err(Status::permission_denied(
                    "stage_update capability required",
                ));
            }
            if *waive && role != CanonicalRole::Root && !role.is_subtree_coordinator() {
                return Err(Status::permission_denied(
                    "only root, a coordinator or the owner may waive stage checks",
                ));
            }
            let Some(check) = state.get::<v1::StageCheck>(check_id) else {
                return Err(Status::permission_denied("stage check not found"));
            };
            let Some(stage) = state.get::<v1::Stage>(&check.stage_id) else {
                return Err(Status::permission_denied("stage not found"));
            };
            let Some(owner_ref) = stage.owner.as_ref() else {
                return Err(Status::permission_denied("stage has no verified owner"));
            };
            match owner_ref.kind.as_str() {
                "agents" => {
                    if canonical_agent_mission(state, &owner_ref.id) != Some(mission_id) {
                        return Err(Status::permission_denied(
                            "cross-mission stage update denied",
                        ));
                    }
                    if role != CanonicalRole::Root
                        && !is_same_or_descendant(state, agent_id, &owner_ref.id)
                    {
                        return Err(Status::permission_denied("stage belongs to another agent"));
                    }
                }
                "plan_nodes" => {
                    require_live_node_in_mission(state, mission_id, &owner_ref.id)?;
                    if !matches!(role, CanonicalRole::Root)
                        && !node_in_subtree(state, agent_id, &owner_ref.id)
                    {
                        return Err(Status::permission_denied("stage belongs to another lane"));
                    }
                }
                "missions" if owner_ref.id == mission_id => {}
                "missions" => {
                    return Err(Status::permission_denied(
                        "cross-mission stage update denied",
                    ));
                }
                _ => {
                    return Err(Status::permission_denied(
                        "unsupported stage owner scope for agent",
                    ));
                }
            }
            if let Some(evidence) = evidence_ref.as_ref() {
                authorize_agent_artifact_ref(
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    evidence,
                )?;
            }
            Ok(())
        }
        CommandAction::UpdateTodo { todo_id } => {
            if !has(BuiltInTool::TodoUpdate) {
                return Err(Status::permission_denied("todo_update capability required"));
            }
            let Some(todo) = state.get::<v1::Todo>(todo_id) else {
                return Err(Status::permission_denied("todo not found"));
            };
            if let Some(eid) = non_empty(target.entity_id.as_ref())
                && eid != todo_id
                && eid != todo.agent_id
            {
                return Err(Status::permission_denied("todo target mismatch"));
            }
            if canonical_agent_mission(state, &todo.agent_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission todo update denied",
                ));
            }
            match role {
                CanonicalRole::Root => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator => {
                    if !is_same_or_descendant(state, agent_id, &todo.agent_id) {
                        return Err(Status::permission_denied(
                            "lead todo_update restricted to own subtree",
                        ));
                    }
                }
                _ => {
                    if todo.agent_id != agent_id {
                        return Err(Status::permission_denied(
                            "worker may only update its own todos",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::AskParent { context_ref } => {
            if !has(BuiltInTool::AskParent) {
                return Err(Status::permission_denied("ask_parent capability required"));
            }
            if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != agent_id) {
                return Err(Status::permission_denied(
                    "ask_parent may only originate from the calling agent",
                ));
            }
            if let Some(context) = context_ref.as_ref() {
                authorize_agent_artifact_ref(
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    context,
                )?;
            }
            Ok(())
        }
        CommandAction::AnswerRequest { request_id } => {
            let Some(request) = state.get::<v1::OwnerRequest>(request_id) else {
                return Err(Status::permission_denied("request not found"));
            };
            let addressed = request
                .route_ref
                .as_ref()
                .is_some_and(|route| route.kind == "agents" && route.id == agent_id);
            if !addressed || canonical_agent_mission(state, &request.source_id) != Some(mission_id)
            {
                return Err(Status::permission_denied(
                    "request is not addressed to this agent",
                ));
            }
            Ok(())
        }
        CommandAction::Escalate => {
            if !has(BuiltInTool::Escalate) {
                return Err(Status::permission_denied("escalate capability required"));
            }
            if let Some(eid) = non_empty(target.entity_id.as_ref())
                && state.get::<v1::Agent>(eid).is_some()
            {
                if canonical_agent_mission(state, eid) != Some(mission_id) {
                    return Err(Status::permission_denied("cross-mission escalate denied"));
                }
                if role == CanonicalRole::Watcher && eid != agent_id {
                    return Err(Status::permission_denied(
                        "watcher may only escalate on its own behalf",
                    ));
                }
                if role.is_subtree_coordinator() && !is_same_or_descendant(state, agent_id, eid) {
                    return Err(Status::permission_denied(
                        "lead escalate restricted to own subtree",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::Spawn {
            parent_id,
            child_role_key,
            wave_id,
            action,
            task_ref,
        } => {
            if !has(BuiltInTool::Delegate) {
                return Err(Status::permission_denied("delegate capability required"));
            }
            if let Some(task) = task_ref {
                authorize_agent_artifact_ref(
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    task,
                )?;
            }
            let action = action
                .and_then(|raw| v1::SpawnAction::try_from(raw).ok())
                .ok_or_else(|| Status::permission_denied("spawn requires a typed SpawnAction"))?;
            let custom = action == v1::SpawnAction::DelegateCustom;
            if custom {
                if !matches!(
                    role,
                    CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
                ) {
                    return Err(Status::permission_denied(
                        "only root, sub_coordinator and lead may delegate custom roles",
                    ));
                }
                if CanonicalRole::parse(child_role_key).is_some() {
                    return Err(Status::invalid_argument(
                        "delegate_custom requires a configured non-canonical role key",
                    ));
                }
            } else if !spawn_children(role, action).contains(&child_role_key.as_str()) {
                return Err(Status::permission_denied(format!(
                    "{} may not spawn {child_role_key} via {}",
                    role.as_str(),
                    action.as_str_name()
                )));
            }
            if canonical_agent_mission(state, parent_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "spawn parent must belong to caller mission",
                ));
            }
            if let Some(wid) = non_empty(wave_id.as_ref())
                && let Some(wave) = state.get::<v1::Wave>(wid)
            {
                if canonical_agent_mission(state, &wave.parent_id) != Some(mission_id) {
                    return Err(Status::permission_denied("cross-mission wave spawn denied"));
                }
                if role.is_subtree_coordinator()
                    && !is_same_or_descendant(state, agent_id, &wave.parent_id)
                {
                    return Err(Status::permission_denied(
                        "lead may only spawn into waves inside its own subtree",
                    ));
                }
            }
            if !is_same_or_descendant(state, agent_id, parent_id) {
                return Err(Status::permission_denied(
                    "spawn parent must be inside the caller's subtree",
                ));
            }
            let child_key = if custom {
                None
            } else {
                CanonicalRole::parse(child_role_key).ok_or_else(|| {
                    Status::permission_denied("spawn requires a canonical child role")
                })?;
                Some(child_role_key.as_str())
            };
            if !spawn_placement_allowed(state, parent_id, child_key) {
                return Err(Status::permission_denied(format!(
                    "{child_role_key} may not nest under {parent_id}: zero-nesting rule"
                )));
            }
            match role {
                CanonicalRole::Root | CanonicalRole::Lead | CanonicalRole::SubCoordinator => {}
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer => {
                    if parent_id != agent_id {
                        return Err(Status::permission_denied(
                            "implementers may only offload tests to their own tester child",
                        ));
                    }
                }
                CanonicalRole::Fanout => {
                    if parent_id != agent_id {
                        return Err(Status::permission_denied(
                            "fanout may only spawn direct children",
                        ));
                    }
                    let Some(wid) = non_empty(wave_id.as_ref()) else {
                        return Err(Status::permission_denied(
                            "fanout spawn must target its own wave",
                        ));
                    };
                    if let Some(wave) = state.get::<v1::Wave>(wid)
                        && wave.parent_id != agent_id
                    {
                        return Err(Status::permission_denied(
                            "fanout may only spawn into its own wave",
                        ));
                    }
                }
                _ => return Err(Status::permission_denied("delegate capability required")),
            }
            Ok(())
        }
        CommandAction::OpenWave { parent_id } => {
            if !has(BuiltInTool::WaveManage) {
                return Err(Status::permission_denied("wave_manage capability required"));
            }
            if canonical_agent_mission(state, parent_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "wave parent must belong to caller mission",
                ));
            }
            if role == CanonicalRole::Fanout && parent_id != agent_id {
                return Err(Status::permission_denied(
                    "fanout may only open its own wave",
                ));
            }
            if role.is_subtree_coordinator() && !is_same_or_descendant(state, agent_id, parent_id) {
                return Err(Status::permission_denied(
                    "lead may only open waves inside its own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::SealWave { wave_id } => {
            if !has(BuiltInTool::WaveManage) {
                return Err(Status::permission_denied("wave_manage capability required"));
            }
            let Some(wave) = state.get::<v1::Wave>(wave_id) else {
                return Err(Status::permission_denied("wave not found"));
            };
            if canonical_agent_mission(state, &wave.parent_id) != Some(mission_id) {
                return Err(Status::permission_denied("cross-mission seal_wave denied"));
            }
            if role == CanonicalRole::Fanout && wave.parent_id != agent_id {
                return Err(Status::permission_denied(
                    "fanout may only seal its own wave",
                ));
            }
            if role.is_subtree_coordinator()
                && !is_same_or_descendant(state, agent_id, &wave.parent_id)
            {
                return Err(Status::permission_denied(
                    "lead may only seal waves inside its own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::AgentControl {
            queue_item_id,
            allow_thread_fallback,
        } => {
            if !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "agent_control capability required",
                ));
            }
            let target_agent = if let Some(item_id) = non_empty(queue_item_id.as_ref()) {
                let item = state
                    .get::<v1::QueueItem>(item_id)
                    .ok_or_else(|| Status::permission_denied("queue item not found"))?;
                if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != item_id) {
                    return Err(Status::permission_denied("queue item target mismatch"));
                }
                if non_empty(target.thread_id.as_ref()).is_some_and(|tid| tid != item.thread_id) {
                    return Err(Status::permission_denied("queue item thread mismatch"));
                }
                canonical_thread_agent(state, &item.thread_id).ok_or_else(|| {
                    Status::permission_denied(
                        "agent_control requires a canonical target agent in caller mission",
                    )
                })?
            } else if *allow_thread_fallback {
                if let Some(eid) = non_empty(target.entity_id.as_ref()) {
                    let agent = state.get::<v1::Agent>(eid).ok_or_else(|| {
                        Status::permission_denied("agent_control target agent not found")
                    })?;
                    if non_empty(target.thread_id.as_ref())
                        .is_some_and(|tid| tid != agent.thread_id)
                    {
                        return Err(Status::permission_denied(
                            "agent_control entity_id and thread_id mismatch",
                        ));
                    }
                    eid
                } else {
                    non_empty(target.thread_id.as_ref())
                        .and_then(|tid| canonical_thread_agent(state, tid))
                        .ok_or_else(|| {
                            Status::permission_denied(
                                "agent_control requires a canonical target agent in caller mission",
                            )
                        })?
                }
            } else {
                let eid = non_empty(target.entity_id.as_ref()).ok_or_else(|| {
                    Status::permission_denied("agent_control requires target entity_id")
                })?;
                let agent = state.get::<v1::Agent>(eid).ok_or_else(|| {
                    Status::permission_denied("agent_control target agent not found")
                })?;
                if non_empty(target.thread_id.as_ref()).is_some_and(|tid| tid != agent.thread_id) {
                    return Err(Status::permission_denied(
                        "agent_control entity_id and thread_id mismatch",
                    ));
                }
                eid
            };
            if canonical_agent_mission(state, target_agent) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission agent_control denied",
                ));
            }
            if is_direct_scope_role(role) && !is_direct_child(state, agent_id, target_agent) {
                return Err(Status::permission_denied(
                    "agent_control restricted to direct children",
                ));
            }
            Ok(())
        }
        CommandAction::StopSubtree { scope_ref } => {
            if !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "agent_control capability required",
                ));
            }
            let Some(scope) = scope_ref.as_ref().filter(|r| !r.id.is_empty()) else {
                return Err(Status::permission_denied(
                    "stop_subtree requires a canonical scope_ref",
                ));
            };
            if !scope.kind.is_empty() && !matches!(scope.kind.as_str(), "agent" | "agents") {
                return Err(Status::permission_denied(
                    "stop_subtree scope_ref must reference an agent",
                ));
            }
            if !scope.environment_id.is_empty() && scope.environment_id != target.environment_id {
                return Err(Status::permission_denied(
                    "stop_subtree scope_ref environment mismatch",
                ));
            }
            let Some(scope_agent) = state.get::<v1::Agent>(&scope.id) else {
                return Err(Status::permission_denied(
                    "stop_subtree scope_ref agent not found",
                ));
            };
            if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != scope.id) {
                return Err(Status::permission_denied(
                    "stop_subtree target entity_id does not match scope_ref",
                ));
            }
            if non_empty(target.thread_id.as_ref()).is_some_and(|tid| tid != scope_agent.thread_id)
            {
                return Err(Status::permission_denied(
                    "stop_subtree target thread_id does not match scope_ref",
                ));
            }
            if canonical_agent_mission(state, &scope.id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission stop_subtree denied",
                ));
            }
            if is_direct_scope_role(role) && !is_direct_child(state, agent_id, &scope.id) {
                return Err(Status::permission_denied(
                    "stop_subtree restricted to direct children",
                ));
            }
            for (member_id, _) in crate::mission::descendants(state, &scope.id) {
                if canonical_agent_mission(state, &member_id) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "stop_subtree includes agent outside caller mission",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::StopAll { scope_ref } => {
            if role != CanonicalRole::Root || !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "tree-wide stop/pause/resume requires root or owner",
                ));
            }
            let Some(scope) = scope_ref.as_ref().filter(|r| !r.id.is_empty()) else {
                return Err(Status::permission_denied(
                    "stop_all requires a canonical mission scope_ref",
                ));
            };
            if !matches!(scope.kind.as_str(), "mission" | "missions") {
                return Err(Status::permission_denied(
                    "stop_all scope_ref must target a mission",
                ));
            }
            if !scope.environment_id.is_empty() && scope.environment_id != target.environment_id {
                return Err(Status::permission_denied(
                    "stop_all scope_ref environment mismatch",
                ));
            }
            if scope.id != mission_id || state.get::<v1::Mission>(&scope.id).is_none() {
                return Err(Status::permission_denied("cross-mission stop_all denied"));
            }
            if non_empty(target.mission_id.as_ref()).is_some_and(|mid| mid != scope.id) {
                return Err(Status::permission_denied(
                    "stop_all target mission_id does not match scope_ref",
                ));
            }
            if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != scope.id) {
                return Err(Status::permission_denied(
                    "stop_all target entity_id does not match scope_ref",
                ));
            }
            Ok(())
        }
        CommandAction::RootTreeControl => {
            if role != CanonicalRole::Root || !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "tree-wide stop/pause/resume requires root or owner",
                ));
            }
            if non_empty(target.mission_id.as_ref()) != Some(mission_id)
                || state.get::<v1::Mission>(mission_id).is_none()
            {
                return Err(Status::permission_denied(
                    "tree-wide pause/resume requires caller mission target",
                ));
            }
            Ok(())
        }
        CommandAction::SetWatcher { rule_ref, action } => {
            if role != CanonicalRole::Root || !has(BuiltInTool::WatcherSet) {
                return Err(Status::permission_denied(
                    "set_watcher requires root or owner",
                ));
            }
            let allow_removed = *action == Some(v1::WatcherAction::Remove as i32);
            let (_wid, watcher_mission) =
                resolve_canonical_watcher(state, target, rule_ref.as_ref(), allow_removed)?;
            if watcher_mission != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission watcher mutation denied",
                ));
            }
            Ok(())
        }
        CommandAction::NotifyWatcherParent { watcher_id } => {
            if !has(BuiltInTool::WatcherNotify) {
                return Err(Status::permission_denied(
                    "watcher_notify capability required",
                ));
            }
            let Some(watcher) = state.get::<v1::Watcher>(watcher_id) else {
                // A removed watcher's own late notify reaches decide, which answers STALE_TURN.
                return match state.internal.removed_watcher_targets.get(watcher_id) {
                    Some(tomb) if tomb.root_id == agent_id && tomb.mission_id == mission_id => {
                        Ok(())
                    }
                    _ => Err(Status::permission_denied("watcher not found")),
                };
            };
            if watcher.root_id != agent_id
                || canonical_agent_mission(state, &watcher.root_id) != Some(mission_id)
            {
                return Err(Status::permission_denied(
                    "watcher may only notify for its own watcher record",
                ));
            }
            Ok(())
        }
        CommandAction::PlanEdit { patch_ref } => {
            if !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied("plan_edit capability required"));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "plan_edit requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead plan_edit restricted to own subtree",
                ));
            }
            if let Some(patch) = patch_ref
                && patch.kind == "owner"
                && !patch.id.is_empty()
            {
                if canonical_agent_mission(state, &patch.id) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "plan_edit owner patch outside caller mission",
                    ));
                }
                if role.is_subtree_coordinator()
                    && !is_same_or_descendant(state, agent_id, &patch.id)
                {
                    return Err(Status::permission_denied(
                        "lead plan_edit owner patch restricted to own subtree",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::RunReady { selection_ref } => {
            if !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied("plan_edit capability required"));
            }
            if non_empty(target.mission_id.as_ref()) != Some(mission_id)
                || state.get::<v1::Mission>(mission_id).is_none()
            {
                return Err(Status::permission_denied(
                    "run_ready requires caller mission target",
                ));
            }
            match selection_ref {
                None => {
                    if role != CanonicalRole::Root {
                        return Err(Status::permission_denied(
                            "non-root run_ready requires an explicit selection_ref within own subtree",
                        ));
                    }
                    Ok(())
                }
                Some(sel) => {
                    let selected_ids: BTreeSet<String> = if sel.kind == STAGED_BATCH_KIND {
                        let sql = sql.ok_or_else(|| {
                            Status::permission_denied(
                                "staged run_ready authorization requires ledger transaction",
                            )
                        })?;
                        let bytes = read_sealed_for_authz(
                            sql,
                            state,
                            actor_principal,
                            sel,
                            v1::StagePurpose::RunSelection,
                            target,
                        )?;
                        let (ids, _) = decode_run_selection_bytes(&bytes).map_err(|_| {
                            Status::permission_denied("invalid staged run_ready selection")
                        })?;
                        ids
                    } else if !sel.id.is_empty() {
                        if !sel.environment_id.is_empty()
                            && sel.environment_id != target.environment_id
                        {
                            return Err(Status::permission_denied(
                                "run_ready selection_ref environment mismatch",
                            ));
                        }
                        BTreeSet::from([sel.id.clone()])
                    } else {
                        return Err(Status::permission_denied("empty run_ready selection_ref"));
                    };
                    if selected_ids.is_empty() {
                        return Err(Status::permission_denied("empty run_ready selection"));
                    }
                    for nid in &selected_ids {
                        require_live_node_in_mission(state, mission_id, nid)?;
                        if role != CanonicalRole::Root && !node_in_subtree(state, agent_id, nid) {
                            return Err(Status::permission_denied(
                                "lead run_ready restricted to own subtree",
                            ));
                        }
                    }
                    Ok(())
                }
            }
        }
        CommandAction::ReviewDelta => {
            if role != CanonicalRole::Root || !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied(
                    "review_delta requires root or owner",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "review_delta requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)
        }
        CommandAction::PlanCompact {
            selection,
            selection_ref,
        } => {
            if !has(BuiltInTool::PlanCompact) {
                return Err(Status::permission_denied(
                    "plan_compact requires root or owner",
                ));
            }
            let preconditions = match (selection.is_empty(), selection_ref.as_ref()) {
                (false, None) if selection.len() <= MAX_COMPACT_SELECTION => selection.clone(),
                (true, Some(sel_ref)) => {
                    let sql = sql.ok_or_else(|| {
                        Status::permission_denied(
                            "staged plan_compact authorization requires ledger transaction",
                        )
                    })?;
                    let bytes = read_sealed_for_authz(
                        sql,
                        state,
                        actor_principal,
                        sel_ref,
                        v1::StagePurpose::PlanCompactSelection,
                        target,
                    )?;
                    let mut slice = bytes.as_slice();
                    let mut rows = Vec::new();
                    while !slice.is_empty() {
                        rows.push(
                            v1::NodeRevisionPrecondition::decode_length_delimited(&mut slice)
                                .map_err(|_| {
                                    Status::permission_denied("invalid staged compact selection")
                                })?,
                        );
                    }
                    rows
                }
                _ => {
                    return Err(Status::permission_denied(
                        "plan_compact requires inline selection or staged selection_ref",
                    ));
                }
            };
            if preconditions.is_empty() {
                return Err(Status::permission_denied("empty plan_compact selection"));
            }
            for item in &preconditions {
                if item.node_id.is_empty() {
                    return Err(Status::permission_denied(
                        "plan_compact selection contains empty node_id",
                    ));
                }
                if state.get::<v1::PlanNode>(&item.node_id).is_some() {
                    require_live_node_in_mission(state, mission_id, &item.node_id)?;
                    if role != CanonicalRole::Root
                        && !node_in_subtree(state, agent_id, &item.node_id)
                    {
                        return Err(Status::permission_denied(
                            "plan_compact restricted to own subtree",
                        ));
                    }
                } else {
                    // Own-mission archived nodes remain authorized so idempotent retries can replay.
                    let archived_in_mission = sql
                        .and_then(|conn| {
                            conn.query_row(
                                "SELECT 1 FROM archived_plan_nodes WHERE mission_id = ?1 AND node_id = ?2 LIMIT 1",
                                params![mission_id, item.node_id],
                                |_| Ok(()),
                            )
                            .optional()
                            .ok()
                        })
                        .flatten()
                        .is_some();
                    if role != CanonicalRole::Root || !archived_in_mission {
                        return Err(Status::permission_denied(
                            "plan_compact selection contains node outside caller mission",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::GrantFiles => {
            if !has(BuiltInTool::FileGrant) {
                return Err(Status::permission_denied("file_grant capability required"));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "file_grant requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead file_grant restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::ReleaseFiles { grant_id } => {
            if !has(BuiltInTool::FileGrant) {
                return Err(Status::permission_denied("file_grant capability required"));
            }
            let Some(gid) = non_empty(grant_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "release_files requires grant_ref",
                ));
            };
            for lock in state.tables.file_locks.values() {
                if lock.grant_ref.as_ref().is_some_and(|g| g.id == gid) {
                    if non_empty(target.node_id.as_ref())
                        .is_some_and(|nid| nid != lock.holder_lane_id)
                    {
                        return Err(Status::permission_denied(
                            "release_files target node_id mismatch",
                        ));
                    }
                    require_live_node_in_mission(state, mission_id, &lock.holder_lane_id)?;
                    if role.is_subtree_coordinator()
                        && !node_in_subtree(state, agent_id, &lock.holder_lane_id)
                    {
                        return Err(Status::permission_denied(
                            "lead release_files restricted to own subtree",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::PublishContract { signature_ref } => {
            if !has(BuiltInTool::ContractPublish) {
                return Err(Status::permission_denied(
                    "contract_publish capability required",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "contract_publish requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            match role {
                CanonicalRole::Root => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator => {
                    if !node_in_subtree(state, agent_id, nid) {
                        return Err(Status::permission_denied(
                            "lead contract_publish restricted to own subtree",
                        ));
                    }
                }
                CanonicalRole::HighReasoningImplementer => {
                    let Some(node) = state.get::<v1::PlanNode>(nid) else {
                        return Err(Status::permission_denied(
                            "high_reasoning_implementer requires an existing assigned seam node",
                        ));
                    };
                    if node.owner != agent_id || node.kind != Some(v1::PlanNodeKind::Seam as i32) {
                        return Err(Status::permission_denied(
                            "high_reasoning_implementer may only publish contracts on its own assigned seam node",
                        ));
                    }
                }
                _ => {
                    return Err(Status::permission_denied(
                        "contract_publish capability required",
                    ));
                }
            }
            if let Some(signature) = signature_ref.as_ref() {
                authorize_agent_artifact_ref(
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    signature,
                )?;
            }
            Ok(())
        }
        CommandAction::LeaseAcquire { holder_id } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            if !holder_authorized_for_agent(state, role, agent_id, mission_id, holder_id) {
                return Err(Status::permission_denied(
                    "lease holder_id is outside caller authority",
                ));
            }
            Ok(())
        }
        CommandAction::LeaseRelease { lease_id } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            if let Some(lease) = state.get::<v1::Lease>(lease_id)
                && !holder_authorized_for_agent(state, role, agent_id, mission_id, &lease.holder_id)
            {
                return Err(Status::permission_denied(
                    "cannot release a lease held outside caller authority",
                ));
            }
            Ok(())
        }
        CommandAction::LeaseCancelWait { waiter_id } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            if let Some(waiter) = state.get::<v1::Waiter>(waiter_id)
                && !holder_authorized_for_agent(
                    state,
                    role,
                    agent_id,
                    mission_id,
                    &waiter.holder_id,
                )
            {
                return Err(Status::permission_denied(
                    "cannot cancel a waiter held outside caller authority",
                ));
            }
            Ok(())
        }
        CommandAction::PlanVerifyLane => {
            if !has(BuiltInTool::LaneVerify) || role == CanonicalRole::Reviewer {
                return Err(Status::permission_denied(
                    "lane_verify mutation capability required",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "lane_verify requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            match role {
                CanonicalRole::Root | CanonicalRole::Tester => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout => {
                    if !node_in_subtree(state, agent_id, nid) {
                        return Err(Status::permission_denied(
                            "lead/fanout lane_verify restricted to own subtree",
                        ));
                    }
                }
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer => {
                    if !state
                        .get::<v1::PlanNode>(nid)
                        .is_some_and(|node| node.owner == agent_id)
                    {
                        return Err(Status::permission_denied(
                            "implementer may only verify its own assigned lane",
                        ));
                    }
                }
                _ => {
                    return Err(Status::permission_denied(
                        "lane_verify mutation capability required",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::ReviewSubmit {
            reviewed_sha,
            review_slot_id,
            review_round,
            verdict,
        } => {
            if !has(BuiltInTool::ReviewSubmit) {
                return Err(Status::permission_denied(
                    "review_submit restricted to reviewer or spec_reviewer",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "review_submit requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            check_review_binding(
                state,
                agent_id,
                nid,
                reviewed_sha,
                review_slot_id,
                *review_round,
            )?;
            let Some(verdict) = verdict.as_ref() else {
                return Err(Status::permission_denied("review verdict is required"));
            };
            let mut affected_nodes: Vec<String> = verdict
                .blocking_findings
                .iter()
                .map(|f| f.affected_node_id.clone())
                .chain(
                    verdict
                        .follow_ups
                        .iter()
                        .map(|f| f.affected_node_id.clone()),
                )
                .collect();
            let mut evidence_refs: Vec<v1::Ref> = verdict
                .blocking_findings
                .iter()
                .filter_map(|f| f.evidence_ref.clone())
                .chain(
                    verdict
                        .follow_ups
                        .iter()
                        .filter_map(|f| f.evidence_ref.clone()),
                )
                .collect();
            if let Some(batch_ref) = &verdict.batch_ref {
                let sql = sql.ok_or_else(|| {
                    Status::permission_denied(
                        "staged review_submit authorization requires ledger transaction",
                    )
                })?;
                let bytes = read_sealed_for_authz(
                    sql,
                    state,
                    actor_principal,
                    batch_ref,
                    v1::StagePurpose::ReviewVerdict,
                    target,
                )?;
                let sealed = v1::ReviewVerdict::decode(bytes.as_slice()).map_err(|_| {
                    Status::permission_denied("invalid staged review verdict batch")
                })?;
                if sealed.batch_ref.is_some() {
                    return Err(Status::permission_denied(
                        "nested staged review verdict batch denied",
                    ));
                }
                for finding in sealed.blocking_findings {
                    affected_nodes.push(finding.affected_node_id);
                    if let Some(evidence) = finding.evidence_ref {
                        evidence_refs.push(evidence);
                    }
                }
                for follow_up in sealed.follow_ups {
                    affected_nodes.push(follow_up.affected_node_id);
                    if let Some(evidence) = follow_up.evidence_ref {
                        evidence_refs.push(evidence);
                    }
                }
            }
            for affected_id in &affected_nodes {
                require_live_node_in_mission(state, mission_id, affected_id)?;
                if matches!(
                    role,
                    CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout
                ) && !node_in_subtree(state, agent_id, affected_id)
                {
                    return Err(Status::permission_denied(
                        "review_submit affected node outside caller subtree",
                    ));
                }
            }
            for evidence in &evidence_refs {
                authorize_agent_artifact_ref(
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    evidence,
                )?;
            }
            Ok(())
        }
        CommandAction::TriageFinding {
            disposition,
            assignee,
            prerequisite,
        } => {
            if !has(BuiltInTool::FindingTriage) {
                return Err(Status::permission_denied(
                    "finding_triage restricted to root or lead",
                ));
            }
            let Some(fid) = non_empty(target.entity_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "finding_triage requires target entity_id",
                ));
            };
            let Some(finding) = state.get::<v1::Finding>(fid) else {
                return Err(Status::permission_denied("finding not found"));
            };
            if non_empty(target.node_id.as_ref()).is_some_and(|nid| nid != finding.lane_id) {
                return Err(Status::permission_denied(
                    "finding_triage target node_id mismatch",
                ));
            }
            require_live_node_in_mission(state, mission_id, &finding.lane_id)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &finding.lane_id)
            {
                return Err(Status::permission_denied(
                    "lead finding_triage restricted to own subtree",
                ));
            }
            if !finding.source_lane_id.is_empty() {
                require_live_node_in_mission(state, mission_id, &finding.source_lane_id)?;
                if role.is_subtree_coordinator()
                    && !node_in_subtree(state, agent_id, &finding.source_lane_id)
                {
                    return Err(Status::permission_denied(
                        "lead finding_triage source_lane outside own subtree",
                    ));
                }
            }
            if *disposition == Some(v1::TriageDisposition::BoundLane as i32)
                && prerequisite.is_none()
            {
                return Err(Status::permission_denied(
                    "bound_lane triage requires prerequisite node",
                ));
            }
            if let Some(prereq) = prerequisite {
                if prereq.id.is_empty()
                    || (!prereq.environment_id.is_empty()
                        && prereq.environment_id != target.environment_id)
                {
                    return Err(Status::permission_denied(
                        "invalid finding_triage prerequisite ref",
                    ));
                }
                require_live_node_in_mission(state, mission_id, &prereq.id)?;
                if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &prereq.id) {
                    return Err(Status::permission_denied(
                        "lead finding_triage prerequisite outside own subtree",
                    ));
                }
            }
            if *disposition == Some(v1::TriageDisposition::FixNow as i32)
                && non_empty(assignee.as_ref()).is_none()
            {
                return Err(Status::permission_denied(
                    "fix_now triage requires assignee agent",
                ));
            }
            if let Some(assignee_id) = non_empty(assignee.as_ref()) {
                if state.get::<v1::Agent>(assignee_id).is_none()
                    || canonical_agent_mission(state, assignee_id) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "finding_triage assignee outside caller mission",
                    ));
                }
                if role.is_subtree_coordinator()
                    && !is_same_or_descendant(state, agent_id, assignee_id)
                {
                    return Err(Status::permission_denied(
                        "lead finding_triage assignee outside own subtree",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::UpdateFinding { evidence_ref } => {
            if !has(BuiltInTool::FindingUpdate) {
                return Err(Status::permission_denied(
                    "finding_update capability required",
                ));
            }
            let Some(fid) = non_empty(target.entity_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "finding_update requires target entity_id",
                ));
            };
            let Some(finding) = state.get::<v1::Finding>(fid) else {
                return Err(Status::permission_denied("finding not found"));
            };
            if non_empty(target.node_id.as_ref()).is_some_and(|nid| nid != finding.lane_id) {
                return Err(Status::permission_denied(
                    "finding_update target node_id mismatch",
                ));
            }
            require_live_node_in_mission(state, mission_id, &finding.lane_id)?;
            if !finding.source_lane_id.is_empty() {
                require_live_node_in_mission(state, mission_id, &finding.source_lane_id)?;
            }
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &finding.lane_id)
            {
                return Err(Status::permission_denied(
                    "lead finding_update restricted to own subtree",
                ));
            }
            if matches!(
                role,
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer
            ) && !state
                .get::<v1::PlanNode>(&finding.lane_id)
                .is_some_and(|node| node.owner == agent_id)
            {
                return Err(Status::permission_denied(
                    "implementer may only update findings on its own assigned lane",
                ));
            }
            if let Some(evidence) = evidence_ref.as_ref() {
                authorize_agent_artifact_ref(
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    evidence,
                )?;
            }
            Ok(())
        }
        CommandAction::LaneComplete => {
            if !has(BuiltInTool::LaneComplete) {
                return Err(Status::permission_denied(
                    "lane_complete restricted to root or lead",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "lane_complete requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead lane_complete restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::RetryLanding { stage_receipt } => {
            if !has(BuiltInTool::LaneComplete) {
                return Err(Status::permission_denied(
                    "lane_complete restricted to root or lead",
                ));
            }
            let Some(stage_ref) = stage_receipt.as_ref().filter(|r| !r.id.is_empty()) else {
                return Err(Status::permission_denied(
                    "retry_landing requires stage_receipt",
                ));
            };
            if !stage_ref.environment_id.is_empty()
                && stage_ref.environment_id != target.environment_id
            {
                return Err(Status::permission_denied(
                    "retry_landing stage_receipt environment mismatch",
                ));
            }
            let Some(stage) = state.get::<v1::LandingStage>(&stage_ref.id) else {
                return Err(Status::permission_denied("landing stage not found"));
            };
            if non_empty(target.node_id.as_ref()).is_some_and(|nid| nid != stage.lane_id) {
                return Err(Status::permission_denied(
                    "retry_landing target node_id mismatch",
                ));
            }
            if non_empty(target.entity_id.as_ref())
                .is_some_and(|eid| eid != stage_ref.id && eid != stage.lane_id)
            {
                return Err(Status::permission_denied(
                    "retry_landing target entity_id mismatch",
                ));
            }
            require_live_node_in_mission(state, mission_id, &stage.lane_id)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &stage.lane_id) {
                return Err(Status::permission_denied(
                    "lead retry_landing restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::PrMutate { pr_id, thread_id } => {
            if !matches!(
                role,
                CanonicalRole::Root | CanonicalRole::Lead | CanonicalRole::SubCoordinator
            ) || !has(BuiltInTool::PrManage)
            {
                return Err(Status::permission_denied(
                    "pr write actions restricted to root or lead",
                ));
            }
            let pr = if let Some(tid) = non_empty(thread_id.as_ref()) {
                let (_thread, pr) = resolve_pr_for_thread(state, tid, target)?;
                pr
            } else {
                let pid = non_empty(pr_id.as_ref())
                    .ok_or_else(|| Status::permission_denied("PR target is required"))?;
                let Some(pr) = state.get::<v1::PullRequest>(pid) else {
                    if own_unlink_pr_receipt(
                        sql,
                        actor_principal,
                        actor_device,
                        pid,
                        target,
                        replay,
                    ) {
                        return Ok(());
                    }
                    return Err(Status::permission_denied("PR not found"));
                };
                if non_empty(target.node_id.as_ref())
                    .is_some_and(|nid| pr.lane_id.is_empty() || nid != pr.lane_id)
                {
                    return Err(Status::permission_denied("PR target node_id mismatch"));
                }
                pr
            };
            if pr.lane_id.is_empty() {
                return Err(Status::permission_denied(
                    "unlinked PR has no verified mission scope",
                ));
            }
            require_live_node_in_mission(state, mission_id, &pr.lane_id)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &pr.lane_id) {
                return Err(Status::permission_denied(
                    "lead PR mutation restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::UpdateScope { .. } if !has(BuiltInTool::PlanEdit) => {
            Err(Status::permission_denied("plan_edit capability required"))
        }
        CommandAction::UpdateScope { criteria } => match role {
            CanonicalRole::Root => Ok(()),
            CanonicalRole::SubCoordinator | CanonicalRole::Lead => {
                crate::plan_engine::scope::deny_waiver(
                    sql,
                    target,
                    criteria,
                    "only owner or root may waive scope criteria",
                )?;
                let Some(lead) = non_empty(target.entity_id.as_ref()) else {
                    return Err(Status::permission_denied(
                        "update_scope requires target agent",
                    ));
                };
                if canonical_agent_mission(state, lead) != Some(mission_id)
                    || !is_same_or_descendant(state, agent_id, lead)
                {
                    return Err(Status::permission_denied(
                        "lead update_scope restricted to own subtree",
                    ));
                }
                Ok(())
            }
            _ => Err(Status::permission_denied(
                "scope_manage is read-only for this role",
            )),
        },
        CommandAction::DocsWrite => {
            let speccer = state
                .get::<v1::Agent>(agent_id)
                .is_some_and(|agent| agent.role_key == "speccer");
            if !(speccer || matches!(role, CanonicalRole::Root) || role.is_subtree_coordinator()) {
                return Err(Status::permission_denied("docs is read-only for this role"));
            }
            let requested = crate::docs::project_for_target(state, Some(target));
            require_own_docs_project(state, mission_id, requested.as_deref())
        }
        CommandAction::UpsertScheduledTask {
            scheduled_task_id,
            project_id,
            bound_mission_id,
            clear_bound_mission,
        } => {
            require_schedule_manager(role)?;
            let own = require_schedule_own_project(state, mission_id)?;
            if trimmed_non_empty(target.project_id.as_ref()).is_some_and(|p| p != own)
                || trimmed_non_empty(project_id.as_ref()).is_some_and(|p| p != own)
            {
                return Err(Status::permission_denied(
                    "cross-project scheduled task access denied",
                ));
            }
            if trimmed_non_empty(bound_mission_id.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied(
                    "agent may only bind scheduled tasks to its own mission",
                ));
            }
            if let Some(id) = trimmed_non_empty(scheduled_task_id.as_ref()) {
                if let Some(existing) = state.get::<v1::ScheduledTask>(id) {
                    if existing.project_id != own {
                        return Err(Status::permission_denied(
                            "cross-project scheduled task access denied",
                        ));
                    }
                    ensure_agent_schedule_binding(existing, mission_id)?;
                    let effective_bound = if *clear_bound_mission {
                        None
                    } else {
                        trimmed_non_empty(bound_mission_id.as_ref())
                            .or_else(|| trimmed_non_empty(existing.bound_mission_id.as_ref()))
                    };
                    if effective_bound.is_some_and(|m| m != mission_id) {
                        return Err(Status::permission_denied(
                            "cannot mutate or run a schedule bound to another mission",
                        ));
                    }
                }
            } else {
                let effective = project_id
                    .as_deref()
                    .or(target.project_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if effective != Some(own) {
                    return Err(Status::permission_denied(
                        "scheduled task project_id must match agent mission project",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::DeleteScheduledTask { scheduled_task_id }
        | CommandAction::RunScheduledTaskNow { scheduled_task_id } => {
            authorize_agent_schedule_target(state, role, mission_id, scheduled_task_id, target)
        }
        CommandAction::SetPermissions | CommandAction::DeclareResource => {
            Err(Status::permission_denied(format!(
                "agent role {} is not authorized for {action:?}",
                role.as_str()
            )))
        }
        CommandAction::OwnerOnly(method)
        | CommandAction::OwnerOrDeviceOnly(method)
        | CommandAction::BrowserBinding(method) => Err(Status::permission_denied(format!(
            "agent role {} is not authorized for {method}",
            role.as_str()
        ))),
    }
}

pub fn agent_mission(actor: &Actor) -> Option<&str> {
    match &actor.kind {
        ActorKind::Agent { mission_id, .. } => Some(mission_id.as_str()),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
    }
}

/// Row filters: `Ok(mission)` scopes an agent, `Err(true)` admits owner/device, `Err(false)` hides everything from a bridge.
fn row_mission(actor: &Actor) -> Result<&str, bool> {
    match &actor.kind {
        ActorKind::Agent { mission_id, .. } => Ok(mission_id.as_str()),
        ActorKind::Owner | ActorKind::Device => Err(true),
        ActorKind::Bridge { .. } => Err(false),
    }
}

/// A read caller plus the effective capability set (`effective_role_class` ∩ `role_allowlist`) resolved once per read.
pub struct Viewer<'a> {
    pub actor: &'a Actor,
    role: Option<CanonicalRole>,
    allow: Option<Vec<String>>,
    imported_threads: std::sync::OnceLock<
        std::collections::HashMap<String, Option<crate::import::ImportedThreadScope>>,
    >,
}

impl<'a> Viewer<'a> {
    pub fn new(actor: &'a Actor, role: Option<CanonicalRole>, allow: Option<Vec<String>>) -> Self {
        Self {
            actor,
            role,
            allow,
            imported_threads: std::sync::OnceLock::new(),
        }
    }

    fn imported_thread_scope(
        &self,
        state: &DaemonState,
        thread_id: &str,
    ) -> Option<&crate::import::ImportedThreadScope> {
        self.imported_threads
            .get_or_init(|| index_imported_threads(state))
            .get(thread_id)
            .and_then(|scope| scope.as_ref())
    }

    /// The viewer for `actor` on one snapshot, an agent's effective role class and allowlist read from `sql`.
    pub fn resolve(
        _state: &'a DaemonState,
        sql: &'a rusqlite::Connection,
        actor: &'a Actor,
    ) -> Self {
        let (role, allow) = match &actor.kind {
            ActorKind::Agent { role_key, .. } => (
                effective_role_class(sql, role_key),
                role_allowlist(sql, role_key),
            ),
            ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => (None, None),
        };
        Self::new(actor, role, allow)
    }

    /// Canonical role key, no `UpdateRole` narrowing.
    #[cfg(test)]
    pub(crate) fn canonical(actor: &'a Actor) -> Self {
        let role = match &actor.kind {
            ActorKind::Agent { role_key, .. } => CanonicalRole::parse(role_key),
            ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => None,
        };
        Self::new(actor, role, None)
    }

    /// Effective capability check for an agent viewer; owner/device have no role and predicates admit them first.
    pub fn has(&self, cap: BuiltInTool) -> bool {
        self.role
            .is_some_and(|role| capability_allowed(role, self.allow.as_deref(), cap))
    }
}

pub fn agent_can_see_agent(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    candidate_agent_id: &str,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => {
            if candidate_agent_id == agent_id {
                return true;
            }
            if canonical_agent_mission(state, candidate_agent_id) != Some(mission_id.as_str()) {
                return false;
            }
            match viewer.role {
                Some(_) if !viewer.has(BuiltInTool::SubtreeRead) => false,
                Some(role) if is_direct_scope_role(role) => {
                    is_direct_child(state, agent_id, candidate_agent_id)
                }
                Some(_) => true,
                None => false,
            }
        }
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_node(state: &DaemonState, viewer: &Viewer<'_>, node_id: &str) -> bool {
    match row_mission(viewer.actor) {
        Err(all) => all,
        Ok(mission_id) => canonical_node_mission(state, node_id) == Some(mission_id),
    }
}

/// True when the incoming `ReplayContext` is a retry of this exact agent's `Completed`
/// `UnlinkPrRequest` for `pr_id`: same receipt key, `owner_epoch`, and canonical `command_digest`.
/// Without a `ReplayContext` the post-unlink retry exception is never granted.
fn own_unlink_pr_receipt(
    sql: Option<&rusqlite::Connection>,
    actor_principal: &str,
    actor_device: &str,
    pr_id: &str,
    target: &v1::Target,
    replay: Option<ReplayContext<'_>>,
) -> bool {
    const UNLINK_PR_METHOD: &str = "UnlinkPrRequest";
    let (Some(conn), Some(ctx)) = (sql, replay) else {
        return false;
    };
    if actor_principal.is_empty()
        || actor_device.is_empty()
        || target.environment_id.is_empty()
        || ctx.method != UNLINK_PR_METHOD
        || ctx.client_request_id.is_empty()
    {
        return false;
    }
    type ReceiptCheckRow = (
        Vec<u8>,
        Vec<u8>,
        Option<Vec<u8>>,
        i64,
        Option<String>,
        i64,
        i64,
    );
    let Ok(Some(row)) = conn
        .query_row(
            "SELECT request, receipt, command_digest, owner_epoch, owner_epoch_raw, is_legacy_pre_0006, legacy_epoch_unset
             FROM receipts
             WHERE actor = ?1
               AND device_id = ?2
               AND environment_id = ?3
               AND client_request_id = ?4
               AND method = 'UnlinkPrRequest'
               AND provenance_unknown = 0",
            params![
                actor_principal,
                actor_device,
                target.environment_id,
                ctx.client_request_id
            ],
            |row| -> rusqlite::Result<ReceiptCheckRow> {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
    else {
        return false;
    };
    let (
        request_bytes,
        receipt_bytes,
        stored_command_digest,
        epoch_col,
        epoch_raw,
        is_legacy_pre_0006,
        legacy_epoch_unset,
    ) = row;
    if is_legacy_pre_0006 != 0 && legacy_epoch_unset != 0 {
        return false;
    }
    let recorded_epoch = match epoch_raw {
        Some(raw) => raw.parse::<u64>().ok(),
        None => u64::try_from(epoch_col).ok(),
    };
    if recorded_epoch != Some(target.owner_epoch) {
        return false;
    }
    let incoming_digest = crate::storage::command_digest(ctx.method, ctx.request_bytes);
    if stored_command_digest.as_deref() != Some(incoming_digest.as_slice()) {
        return false;
    }
    let Ok(receipt) = v1::Receipt::decode(receipt_bytes.as_slice()) else {
        return false;
    };
    if receipt.phase != Some(v1::ReceiptPhase::Completed as i32)
        || !receipt.result.as_ref().is_some_and(|r| r.id == pr_id)
    {
        return false;
    }
    let Ok(recorded_req) = v1::UnlinkPrRequest::decode(request_bytes.as_slice()) else {
        return false;
    };
    let Some(req_target) = recorded_req.meta.and_then(|meta| meta.target) else {
        return false;
    };
    req_target.entity_id.as_deref() == Some(pr_id)
        && non_empty(req_target.node_id.as_ref()) == non_empty(target.node_id.as_ref())
}

fn is_imported_thread(thread_id: &str) -> bool {
    thread_id.starts_with(crate::import::IMPORT_THREAD_PREFIX)
}

fn verified_item_import_scope(
    item: &v1::TranscriptItem,
) -> Option<crate::import::ImportedThreadScope> {
    if !is_imported_thread(&item.thread_id) {
        return None;
    }
    let Some(v1::transcript_item::Body::Text(text)) = item.body.as_ref() else {
        return None;
    };
    let scope = crate::import::parse_imported_author(&text.author_id)?;
    if !scope.scrubbed
        || format!("{}{}", crate::import::IMPORT_THREAD_PREFIX, scope.import_id) != item.thread_id
    {
        return None;
    }
    Some(scope)
}

/// Indexes all imported session threads in a single O(N) pass over `state.tables.transcript`.
/// Any thread containing an unscrubbed, non-text, malformed, or conflicting item maps to `None`
/// (fail-closed).
fn index_imported_threads(
    state: &DaemonState,
) -> std::collections::HashMap<String, Option<crate::import::ImportedThreadScope>> {
    let mut index: std::collections::HashMap<String, Option<crate::import::ImportedThreadScope>> =
        std::collections::HashMap::new();
    for item in state.tables.transcript.values() {
        crate::transcript_work::visited();
        if !is_imported_thread(&item.thread_id) {
            continue;
        }
        let parsed = verified_item_import_scope(item);
        match index.get_mut(&item.thread_id) {
            None => {
                index.insert(item.thread_id.clone(), parsed);
            }
            Some(existing) => {
                if existing.is_some() && *existing != parsed {
                    *existing = None;
                }
            }
        }
    }
    index
}

/// Verified creator/mission scope of one imported session thread; fails closed unless every item
/// in the thread carries an identical scrubbed `import:v1:` scope matching `thread_id`.
fn imported_thread_scope(
    state: &DaemonState,
    thread_id: &str,
) -> Option<crate::import::ImportedThreadScope> {
    if !is_imported_thread(thread_id) {
        return None;
    }
    let mut verified: Option<crate::import::ImportedThreadScope> = None;
    for item in state
        .tables
        .transcript
        .values()
        .inspect(|_| crate::transcript_work::visited())
        .filter(|item| item.thread_id == thread_id)
    {
        let scope = verified_item_import_scope(item)?;
        match &verified {
            Some(existing) if existing != &scope => return None,
            Some(_) => {}
            None => verified = Some(scope),
        }
    }
    verified
}

fn imported_scope_visible_to(
    viewer: &Viewer<'_>,
    scope: &crate::import::ImportedThreadScope,
) -> bool {
    if !scope.scrubbed {
        return false;
    }
    match &viewer.actor.kind {
        ActorKind::Owner => true,
        ActorKind::Device => viewer.actor.principal == scope.creator,
        ActorKind::Agent { mission_id, .. } => {
            scope.mission_id.as_deref() == Some(mission_id.as_str())
                && viewer.has(BuiltInTool::SubtreeRead)
        }
        ActorKind::Bridge { .. } => false,
    }
}

/// Import visibility gate for a single `TranscriptItem` event (used by `SyncEvents` live + replay).
/// Fails closed if the item itself lacks a scrubbed `import:v1:` scope or if live state shows a
/// conflicting/unscrubbed row on the same imported thread.
pub(crate) fn imported_transcript_item_visible_to(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    item: &v1::TranscriptItem,
) -> bool {
    if !is_imported_thread(&item.thread_id) {
        return true;
    }
    let Some(scope) = verified_item_import_scope(item) else {
        return false;
    };
    let index = viewer
        .imported_threads
        .get_or_init(|| index_imported_threads(state));
    if let Some(live_entry) = index.get(&item.thread_id)
        && live_entry.as_ref() != Some(&scope)
    {
        return false;
    }
    imported_scope_visible_to(viewer, &scope)
}

pub fn agent_can_see_thread(state: &DaemonState, viewer: &Viewer<'_>, thread_id: &str) -> bool {
    if is_imported_thread(thread_id) {
        let Some(scope) = viewer.imported_thread_scope(state, thread_id) else {
            return false;
        };
        return imported_scope_visible_to(viewer, scope);
    }
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent { .. } => canonical_thread_agent(state, thread_id)
            .is_some_and(|owner| agent_can_see_agent(state, viewer, owner)),
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_lease_holder(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    holder_id: &str,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => viewer
            .role
            .filter(|_| viewer.has(BuiltInTool::LeaseManage))
            .is_some_and(|role| {
                holder_authorized_for_agent(state, role, agent_id, mission_id, holder_id)
            }),
        ActorKind::Bridge { .. } => false,
    }
}

fn mission_from_identifier<'a>(state: &'a DaemonState, identifier: &'a str) -> Option<&'a str> {
    if identifier.is_empty() {
        return None;
    }
    if let Some(agent_id) = identifier.strip_prefix("agent:") {
        return canonical_agent_mission(state, agent_id);
    }
    if let Some(mission_id) = identifier.strip_prefix("mission:") {
        return state.get::<v1::Mission>(mission_id).map(|_| mission_id);
    }
    canonical_agent_mission(state, identifier)
        .or_else(|| canonical_node_mission(state, identifier))
        .or_else(|| state.get::<v1::Mission>(identifier).map(|_| identifier))
        .or_else(|| {
            canonical_thread_agent(state, identifier)
                .and_then(|owner| canonical_agent_mission(state, owner))
        })
}

fn artifact_linked_to_mission(state: &DaemonState, mission_id: &str, artifact_id: &str) -> bool {
    if artifact_id.is_empty() {
        return false;
    }
    let mut matched = false;
    let mut record = |linked: Option<&str>| -> bool {
        match linked {
            Some(found) if found == mission_id => {
                matched = true;
                true
            }
            Some(_) => false,
            None => true,
        }
    };
    let artifact_ref = state
        .tables
        .artifacts
        .get(artifact_id)
        .and_then(|artifact| artifact.r#ref.as_ref());
    let matches_ref = |r: &Option<v1::Ref>| {
        r.as_ref().is_some_and(|v| {
            let kind_ok = matches!(v.kind.as_str(), "artifact" | "artifacts")
                || artifact_ref.is_some_and(|ar| !ar.kind.is_empty() && v.kind == ar.kind);
            let env_ok = match artifact_ref {
                Some(ar) if !ar.environment_id.is_empty() && !v.environment_id.is_empty() => {
                    v.environment_id == ar.environment_id
                }
                _ => true,
            };
            kind_ok && env_ok && v.kind != STAGED_BATCH_KIND && v.id == artifact_id
        })
    };

    for ms in state.tables.milestones.values() {
        if matches_ref(&ms.evidence_ref)
            && !record(canonical_node_mission(state, &ms.boundary_node_id))
        {
            return false;
        }
    }
    for ms in state.tables.tree_milestones.values() {
        if matches_ref(&ms.evidence_ref)
            && !record(canonical_agent_mission(state, &ms.root_agent_id))
        {
            return false;
        }
    }
    for item in state.tables.transcript.values() {
        crate::transcript_work::visited();
        let body_linked = match item.body.as_ref() {
            Some(v1::transcript_item::Body::Text(text)) => matches_ref(&text.continuation_ref),
            Some(v1::transcript_item::Body::Tool(tool)) => matches_ref(&tool.detail_ref),
            Some(v1::transcript_item::Body::Handoff(handoff)) => matches_ref(&handoff.artifact_ref),
            _ => false,
        };
        let attachment_linked = item.attachments.iter().any(|att| {
            att.artifact
                .as_ref()
                .map_or(att.id == artifact_id, |_| matches_ref(&att.artifact))
        });
        if body_linked || attachment_linked {
            let thread_mission = canonical_thread_agent(state, &item.thread_id)
                .and_then(|owner| canonical_agent_mission(state, owner));
            if !record(thread_mission) {
                return false;
            }
        }
    }
    for pin in state.tables.pins.values() {
        if matches_ref(&pin.checkpoint_ref)
            && !record(canonical_agent_mission(state, &pin.agent_id))
        {
            return false;
        }
    }
    for handoff in state.tables.handoffs.values() {
        if matches_ref(&handoff.checkpoint_ref)
            && !record((!handoff.mission_id.is_empty()).then_some(handoff.mission_id.as_str()))
        {
            return false;
        }
    }
    for req in state.tables.requests.values() {
        let linked_here = matches!(
            req.body.as_ref(),
            Some(v1::owner_request::Body::Approval(approval)) if matches_ref(&approval.detail_ref)
        );
        if linked_here {
            let req_mission = canonical_agent_mission(state, &req.source_id)
                .or_else(|| non_empty(req.source_mission_id.as_ref()));
            if !record(req_mission) {
                return false;
            }
        }
    }
    for meta in state.internal.nodes.values() {
        if meta
            .attestation
            .as_ref()
            .and_then(|att| att.artifact_ref.as_deref())
            == Some(artifact_id)
            && !record((!meta.mission_id.is_empty()).then_some(meta.mission_id.as_str()))
        {
            return false;
        }
    }
    matched
}

pub(crate) fn artifact_readable_by_mission(
    state: &DaemonState,
    mission_id: &str,
    agent_id: &str,
    artifact: &v1::Artifact,
) -> bool {
    if !agent_id.is_empty() && artifact.author_id == agent_id {
        return true;
    }
    if let Some(author_mission) = mission_from_identifier(state, &artifact.author_id) {
        return author_mission == mission_id;
    }
    let unattributed_author = artifact.author_id.is_empty()
        || matches!(artifact.author_id.as_str(), "owner" | "host")
        || state.rows::<v1::Device>().values().any(|device| {
            device.principal_id == artifact.author_id || ref_id(&device.r#ref) == artifact.author_id
        });
    if !unattributed_author {
        return false;
    }
    let artifact_id = ref_id(&artifact.r#ref);
    artifact_linked_to_mission(state, mission_id, &artifact_id)
}

pub fn agent_can_see_artifact(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    artifact: &v1::Artifact,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => artifact_readable_by_mission(state, mission_id, agent_id, artifact),
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_stage(state: &DaemonState, viewer: &Viewer<'_>, stage: &v1::Stage) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    let Some(owner) = stage.owner.as_ref() else {
        return false;
    };
    match owner.kind.as_str() {
        "missions" => owner.id == mission_id,
        "agents" => agent_can_see_agent(state, viewer, &owner.id),
        "plan_nodes" => agent_can_see_node(state, viewer, &owner.id),
        _ => false,
    }
}

pub fn agent_can_see_stage_check(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    check: &v1::StageCheck,
) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    state
        .get::<v1::Stage>(&check.stage_id)
        .is_some_and(|stage| agent_can_see_stage(state, viewer, stage))
}

pub fn agent_can_see_pr(state: &DaemonState, viewer: &Viewer<'_>, pr: &v1::PullRequest) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    !pr.lane_id.is_empty() && canonical_node_mission(state, &pr.lane_id) == Some(mission_id)
}

pub fn agent_can_see_pr_id(state: &DaemonState, viewer: &Viewer<'_>, pr_id: &str) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    state
        .get::<v1::PullRequest>(pr_id)
        .is_some_and(|pr| agent_can_see_pr(state, viewer, pr))
}

pub fn agent_can_see_watcher(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    watcher: &v1::Watcher,
) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => match viewer.role {
            Some(CanonicalRole::Watcher) => watcher.root_id == *agent_id,
            Some(_) if viewer.has(BuiltInTool::WatcherSet) => {
                canonical_agent_mission(state, &watcher.root_id) == Some(mission_id.as_str())
            }
            _ => false,
        },
        ActorKind::Bridge { .. } => false,
    }
}

pub fn agent_can_see_watcher_run(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    run: &v1::WatcherRun,
) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    state
        .get::<v1::Watcher>(&run.watcher_id)
        .is_some_and(|watcher| agent_can_see_watcher(state, viewer, watcher))
}

pub fn agent_can_see_edge(state: &DaemonState, viewer: &Viewer<'_>, edge: &v1::Edge) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    let other_mission =
        |nid: &str| canonical_node_mission(state, nid).is_some_and(|found| found != mission_id);
    if other_mission(&edge.dependent_id) || other_mission(&edge.prerequisite_id) {
        return false;
    }
    agent_can_see_node(state, viewer, &edge.dependent_id)
        || agent_can_see_node(state, viewer, &edge.prerequisite_id)
}

pub fn agent_can_see_structural_change(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    change: &v1::StructuralChange,
) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    let Some(sub) = change.subject.as_ref() else {
        return false;
    };
    match sub.kind.as_str() {
        "plan_nodes" => agent_can_see_node(state, viewer, &sub.id),
        "missions" => sub.id == mission_id,
        "agents" => agent_can_see_agent(state, viewer, &sub.id),
        _ => false,
    }
}

pub fn agent_can_see_search_hit(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    hit: &v1::SearchHit,
) -> bool {
    let mission_id = match row_mission(viewer.actor) {
        Ok(mission_id) => mission_id,
        Err(all) => return all,
    };
    let Some(r) = hit.r#ref.as_ref() else {
        return false;
    };
    match r.kind.as_str() {
        "missions" => r.id == mission_id,
        "agents" => agent_can_see_agent(state, viewer, &r.id),
        "plan_nodes" => agent_can_see_node(state, viewer, &r.id),
        "findings" => state
            .get::<v1::Finding>(&r.id)
            .is_some_and(|f| agent_can_see_node(state, viewer, &f.lane_id)),
        "prs" => {
            viewer.has(BuiltInTool::PrManage)
                && state
                    .get::<v1::PullRequest>(&r.id)
                    .is_some_and(|pr| agent_can_see_pr(state, viewer, pr))
        }
        "stages" => state
            .get::<v1::Stage>(&r.id)
            .is_some_and(|st| agent_can_see_stage(state, viewer, st)),
        _ => false,
    }
}

pub fn contract_in_mission(viewer: &Viewer<'_>, contract: &v1::Contract) -> bool {
    match row_mission(viewer.actor) {
        Err(all) => all,
        Ok(mission_id) => contract.mission_id == mission_id,
    }
}

pub fn chunk_readable(state: &DaemonState, viewer: &Viewer<'_>, chunk: &v1::Chunk) -> bool {
    if let Err(all) = row_mission(viewer.actor) {
        return all;
    }
    let id = ref_id(&chunk.r#ref);
    let source_id = id.split('/').next().unwrap_or(id.as_str());
    state
        .get::<v1::Artifact>(source_id)
        .is_some_and(|artifact| agent_can_see_artifact(state, viewer, artifact))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_allowed_intersects_role_and_allowlist() {
        let allow = vec!["plan_read".to_owned()];
        let lead = CanonicalRole::Lead;
        assert!(capability_allowed(
            lead,
            Some(&allow),
            BuiltInTool::PlanRead
        ));
        assert!(!capability_allowed(
            lead,
            Some(&allow),
            BuiltInTool::PlanEdit
        ));
        let prefixed = vec!["akort.plan_read".to_owned()];
        assert!(capability_allowed(
            lead,
            Some(&prefixed),
            BuiltInTool::PlanRead
        ));
        for role in CanonicalRole::ALL {
            for cap in BuiltInTool::ALL {
                assert_eq!(capability_allowed(role, None, cap), role.has_tool(cap));
            }
        }
    }

    #[test]
    fn capability_allowed_never_widens_beyond_role() {
        let lacking = CanonicalRole::ALL
            .into_iter()
            .flat_map(|role| BuiltInTool::ALL.into_iter().map(move |cap| (role, cap)))
            .find(|&(role, cap)| !role.has_tool(cap))
            .expect("some role lacks some capability");
        let allow = vec![lacking.1.name().to_owned()];
        assert!(!capability_allowed(lacking.0, Some(&allow), lacking.1));
    }

    #[test]
    fn role_allowlist_reads_config_row() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        assert_eq!(role_allowlist(&conn, "lead"), None);
        let put = |key: &str, value: &str| {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                [key, value],
            )
            .unwrap();
        };
        put(
            "role.config.lead",
            r#"{"allowed_builtin_tools":["plan_read"]}"#,
        );
        put("role.config.tester", r#"{"label":"x"}"#);
        put("role.config.bad", "not json");
        assert_eq!(
            role_allowlist(&conn, "lead"),
            Some(vec!["plan_read".to_owned()])
        );
        assert_eq!(role_allowlist(&conn, "tester"), None);
        assert_eq!(role_allowlist(&conn, "bad"), Some(Vec::new()));
    }

    #[test]
    fn canonical_role_parse_covers_all_roles_and_aliases() {
        for role in CanonicalRole::ALL {
            assert_eq!(CanonicalRole::parse(role.as_str()), Some(role));
            assert_eq!(
                role.allowed_tools(),
                crate::mcp::catalog::role_capabilities(role)
            );
        }
        for (alias, role) in [
            ("coordinator", CanonicalRole::Root),
            ("worker", CanonicalRole::Implementer),
            ("mechanical", CanonicalRole::Implementer),
            ("speccer", CanonicalRole::Researcher),
        ] {
            assert_eq!(CanonicalRole::parse(alias), Some(role), "{alias}");
        }
        assert_eq!(CanonicalRole::parse("unknown"), None);
        assert!(CanonicalRole::SubCoordinator.is_subtree_coordinator());
        assert!(!CanonicalRole::SubCoordinator.is_leaf_worker());
    }

    #[test]
    fn sub_coordinator_is_confined_to_its_own_subtree() {
        let mut state = DaemonState::default();
        for (id, parent) in [
            ("root", None),
            ("sub", Some("root")),
            ("sub-lead", Some("sub")),
            ("sibling-lead", Some("root")),
        ] {
            state.tables.agents.insert(
                id.to_owned(),
                v1::Agent {
                    parent_id: parent.map(str::to_owned),
                    ..Default::default()
                },
            );
            state.internal.agents.insert(
                id.to_owned(),
                crate::state::AgentMeta {
                    mission_id: "m1".to_owned(),
                    ..Default::default()
                },
            );
        }
        let role = CanonicalRole::SubCoordinator;
        let read = |root_id: &str| {
            authorize_agent_read(
                &state,
                role,
                None,
                "sub",
                "m1",
                &ReadScope::Subtree {
                    root_id: root_id.to_owned(),
                },
            )
        };
        assert!(read("sub-lead").is_ok());
        let denied = read("sibling-lead").unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);

        let actor = Actor {
            kind: ActorKind::Agent {
                token_id: "t".into(),
                agent_id: "sub".into(),
                role_key: "sub_coordinator".into(),
                mission_id: "m1".into(),
                owner_epoch: 0,
                pin_generation: 0,
            },
            ..Actor::default()
        };
        assert!(agent_can_see_agent(
            &state,
            &Viewer::canonical(&actor),
            "sub-lead"
        ));
        assert!(!agent_can_see_agent(
            &state,
            &Viewer::canonical(&actor),
            "sibling-lead"
        ));
    }

    const CHILD_KEYS: [&str; 16] = [
        "custom_role",
        "root",
        "coordinator",
        "sub_coordinator",
        "lead",
        "speccer",
        "implementer",
        "worker",
        "mechanical",
        "high_reasoning_implementer",
        "fanout",
        "researcher",
        "reviewer",
        "spec_reviewer",
        "tester",
        "watcher",
    ];

    fn spawn_tree(extra: &[(&str, &str, &str)]) -> DaemonState {
        let mut state = DaemonState::default();
        let base = [
            ("root", "root", ""),
            ("sub", "sub_coordinator", "root"),
            ("lead", "lead", "sub"),
            ("fanout", "fanout", "lead"),
            ("implementer", "implementer", "lead"),
            ("hri", "high_reasoning_implementer", "lead"),
            ("other-lead", "lead", "root"),
        ];
        for &(id, role_key, parent) in base.iter().chain(extra) {
            state.tables.agents.insert(
                id.to_owned(),
                v1::Agent {
                    role_key: role_key.to_owned(),
                    parent_id: (!parent.is_empty()).then(|| parent.to_owned()),
                    ..Default::default()
                },
            );
            state.internal.agents.insert(
                id.to_owned(),
                crate::state::AgentMeta {
                    mission_id: "m1".to_owned(),
                    ..Default::default()
                },
            );
        }
        for (wave_id, parent) in [("w-fanout", "fanout"), ("w-lead", "lead")] {
            state.tables.waves.insert(
                wave_id.to_owned(),
                v1::Wave {
                    parent_id: parent.to_owned(),
                    ..Default::default()
                },
            );
        }
        state
    }

    fn authorize_spawn(
        state: &DaemonState,
        caller: (&str, CanonicalRole),
        parent_id: &str,
        child: &str,
        action: Option<v1::SpawnAction>,
        wave_id: Option<&str>,
    ) -> Result<(), Status> {
        authorize_agent_command(
            None,
            state,
            caller.1,
            caller.0,
            "m1",
            "",
            &agent_device_id(caller.0),
            &CommandAction::Spawn {
                parent_id: parent_id.to_owned(),
                child_role_key: child.to_owned(),
                wave_id: wave_id.map(str::to_owned),
                action: action.map(|a| a as i32),
                task_ref: None,
            },
            &v1::Target::default(),
            None,
        )
    }

    fn caller_id(role: CanonicalRole) -> &'static str {
        match role {
            CanonicalRole::Root => "root",
            CanonicalRole::SubCoordinator => "sub",
            CanonicalRole::Lead => "lead",
            CanonicalRole::Fanout => "fanout",
            CanonicalRole::Implementer => "implementer",
            CanonicalRole::HighReasoningImplementer => "hri",
            _ => "leaf",
        }
    }

    #[test]
    fn spawn_matrix_allows_exactly_the_doc07_pairs() {
        use CanonicalRole as R;
        use v1::SpawnAction as A;
        let allowed: &[(R, A, &str)] = &[
            (R::Root, A::SpawnCoordinator, "sub_coordinator"),
            (R::Root, A::SpawnLead, "lead"),
            (R::Root, A::Research, "researcher"),
            (R::Root, A::Spec, "speccer"),
            (R::Root, A::RequestSpecReview, "spec_reviewer"),
            (R::SubCoordinator, A::SpawnLead, "lead"),
            (R::SubCoordinator, A::Research, "researcher"),
            (R::SubCoordinator, A::Spec, "speccer"),
            (R::SubCoordinator, A::RequestSpecReview, "spec_reviewer"),
            (R::Lead, A::Implement, "implementer"),
            (R::Lead, A::Implement, "high_reasoning_implementer"),
            (R::Lead, A::Fanout, "fanout"),
            (R::Lead, A::Fanout, "mechanical"),
            (R::Lead, A::Research, "researcher"),
            (R::Lead, A::Spec, "speccer"),
            (R::Lead, A::RequestSpecReview, "spec_reviewer"),
            (R::Lead, A::RequestReview, "reviewer"),
            (R::Lead, A::RunTests, "tester"),
            (R::Implementer, A::RunTests, "tester"),
            (R::HighReasoningImplementer, A::RunTests, "tester"),
            (R::Fanout, A::Fanout, "mechanical"),
            (R::Root, A::DelegateCustom, "custom_role"),
            (R::SubCoordinator, A::DelegateCustom, "custom_role"),
            (R::Lead, A::DelegateCustom, "custom_role"),
        ];
        let state = spawn_tree(&[("leaf", "researcher", "lead")]);
        let mut seen = 0;
        for caller in CanonicalRole::ALL {
            for raw in 0..=10 {
                let action = A::try_from(raw).expect("spawn action");
                for child in CHILD_KEYS {
                    let expected = allowed.contains(&(caller, action, child));
                    seen += usize::from(expected);
                    if action != A::DelegateCustom {
                        assert_eq!(
                            spawn_children(caller, action).contains(&child),
                            expected,
                            "matrix {caller:?} {action:?} {child}"
                        );
                    }
                    let canonical_via_custom = action == A::DelegateCustom
                        && matches!(caller, R::Root | R::SubCoordinator | R::Lead)
                        && CanonicalRole::parse(child).is_some();
                    let id = caller_id(caller);
                    let wave = (caller == R::Fanout).then_some("w-fanout");
                    let result =
                        authorize_spawn(&state, (id, caller), id, child, Some(action), wave);
                    match result {
                        Ok(()) => assert!(expected, "allowed {caller:?} {action:?} {child}"),
                        Err(status) => {
                            assert!(
                                !expected,
                                "denied {caller:?} {action:?} {child}: {status:?}"
                            );
                            let code = if canonical_via_custom {
                                tonic::Code::InvalidArgument
                            } else {
                                tonic::Code::PermissionDenied
                            };
                            assert_eq!(status.code(), code, "{caller:?} {action:?} {child}");
                        }
                    }
                }
            }
        }
        assert_eq!(seen, allowed.len());
    }

    #[test]
    fn spawn_requires_a_typed_action() {
        let state = spawn_tree(&[]);
        let root = ("root", CanonicalRole::Root);
        for action in [None, Some(v1::SpawnAction::Unspecified)] {
            let denied = authorize_spawn(&state, root, "root", "lead", action, None).unwrap_err();
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        }
        assert!(
            authorize_spawn(
                &state,
                root,
                "root",
                "lead",
                Some(v1::SpawnAction::SpawnLead),
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn spawn_enforces_subtree_and_zero_nesting() {
        use CanonicalRole as R;
        use v1::SpawnAction as A;
        let state = spawn_tree(&[("tester", "tester", "implementer")]);
        let denied =
            |caller: (&str, R), parent: &str, child: &str, action: A, wave: Option<&str>| {
                let status = authorize_spawn(&state, caller, parent, child, Some(action), wave)
                    .expect_err(&format!("{caller:?} -> {parent}/{child}"));
                assert_eq!(status.code(), tonic::Code::PermissionDenied);
            };
        let root = ("root", R::Root);
        let lead = ("lead", R::Lead);
        denied(root, "sub", "sub_coordinator", A::SpawnCoordinator, None);
        denied(root, "lead", "lead", A::SpawnLead, None);
        denied(root, "fanout", "lead", A::SpawnLead, None);
        denied(
            ("sub", R::SubCoordinator),
            "lead",
            "lead",
            A::SpawnLead,
            None,
        );
        denied(
            ("sub", R::SubCoordinator),
            "other-lead",
            "researcher",
            A::Research,
            None,
        );
        denied(lead, "fanout", "fanout", A::Fanout, None);
        denied(lead, "implementer", "implementer", A::Implement, None);
        denied(lead, "other-lead", "implementer", A::Implement, None);
        denied(
            ("implementer", R::Implementer),
            "lead",
            "tester",
            A::RunTests,
            None,
        );
        denied(
            ("implementer", R::Implementer),
            "hri",
            "tester",
            A::RunTests,
            None,
        );
        denied(("tester", R::Tester), "tester", "tester", A::RunTests, None);
        denied(
            ("fanout", R::Fanout),
            "fanout",
            "mechanical",
            A::Fanout,
            None,
        );
        denied(
            ("fanout", R::Fanout),
            "fanout",
            "mechanical",
            A::Fanout,
            Some("w-lead"),
        );
        denied(
            ("fanout", R::Fanout),
            "lead",
            "mechanical",
            A::Fanout,
            Some("w-fanout"),
        );

        let allowed = |caller: (&str, R), parent: &str, child: &str, action: A| {
            authorize_spawn(&state, caller, parent, child, Some(action), None)
                .unwrap_or_else(|status| panic!("{caller:?} -> {parent}/{child}: {status:?}"));
        };
        allowed(root, "sub", "lead", A::SpawnLead);
        allowed(root, "lead", "researcher", A::Research);
        allowed(lead, "fanout", "mechanical", A::Fanout);
        allowed(lead, "implementer", "tester", A::RunTests);
        allowed(
            ("hri", R::HighReasoningImplementer),
            "hri",
            "tester",
            A::RunTests,
        );
        allowed(
            ("sub", R::SubCoordinator),
            "lead",
            "custom_role",
            A::DelegateCustom,
        );
        denied(lead, "other-lead", "custom_role", A::DelegateCustom, None);
        denied(root, "implementer", "custom_role", A::DelegateCustom, None);
        denied(
            ("fanout", R::Fanout),
            "fanout",
            "custom_role",
            A::DelegateCustom,
            Some("w-fanout"),
        );
    }

    fn agent_command(
        state: &DaemonState,
        sql: Option<&rusqlite::Connection>,
        caller: (&str, CanonicalRole),
        action: &CommandAction,
        target: &v1::Target,
    ) -> Result<(), Status> {
        authorize_agent_command(
            sql,
            state,
            caller.1,
            caller.0,
            "m1",
            "",
            &agent_device_id(caller.0),
            action,
            target,
            None,
        )
    }

    fn agent_actor(agent_id: &str, role_key: &str) -> Actor {
        Actor {
            kind: ActorKind::Agent {
                token_id: "t".into(),
                agent_id: agent_id.into(),
                role_key: role_key.into(),
                mission_id: "m1".into(),
                owner_epoch: 0,
                pin_generation: 0,
            },
            ..Actor::default()
        }
    }

    #[test]
    fn footnote2_roles_reach_only_direct_children() {
        let state = spawn_tree(&[("grand", "tester", "implementer")]);
        for (caller, role, role_key, child, grandchild) in [
            ("lead", CanonicalRole::Lead, "lead", "implementer", "grand"),
            (
                "sub",
                CanonicalRole::SubCoordinator,
                "sub_coordinator",
                "lead",
                "implementer",
            ),
        ] {
            let control = |id: &str| {
                let target = v1::Target {
                    entity_id: Some(id.to_owned()),
                    ..Default::default()
                };
                agent_command(
                    &state,
                    None,
                    (caller, role),
                    &CommandAction::AgentControl {
                        queue_item_id: None,
                        allow_thread_fallback: false,
                    },
                    &target,
                )
            };
            let stop = |id: &str| {
                agent_command(
                    &state,
                    None,
                    (caller, role),
                    &CommandAction::StopSubtree {
                        scope_ref: Some(v1::Ref {
                            id: id.to_owned(),
                            kind: "agents".to_owned(),
                            ..Default::default()
                        }),
                    },
                    &v1::Target::default(),
                )
            };
            let read =
                |scope: ReadScope| authorize_agent_read(&state, role, None, caller, "m1", &scope);
            let subtree = |id: &str| ReadScope::Subtree {
                root_id: id.to_owned(),
            };
            let scoped = |id: &str| ReadScope::AgentScoped {
                target_agent_id: Some(id.to_owned()),
            };
            assert!(control(child).is_ok(), "{caller} control child");
            assert!(stop(child).is_ok(), "{caller} stop child");
            assert!(read(subtree(child)).is_ok(), "{caller} read child");
            assert!(read(subtree(caller)).is_ok(), "{caller} read self");
            assert!(read(scoped(child)).is_ok(), "{caller} scoped child");
            for denied in [
                control(grandchild),
                stop(grandchild),
                control(caller),
                read(subtree(grandchild)),
                read(scoped(grandchild)),
                read(ReadScope::Ancestors {
                    agent_id: grandchild.to_owned(),
                }),
            ] {
                assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
            }
            let actor = agent_actor(caller, role_key);
            assert!(agent_can_see_agent(
                &state,
                &Viewer::canonical(&actor),
                child
            ));
            assert!(!agent_can_see_agent(
                &state,
                &Viewer::canonical(&actor),
                grandchild
            ));
        }
        let root = agent_actor("root", "root");
        assert!(agent_can_see_agent(
            &state,
            &Viewer::canonical(&root),
            "grand"
        ));
        assert!(
            agent_command(
                &state,
                None,
                ("root", CanonicalRole::Root),
                &CommandAction::AgentControl {
                    queue_item_id: None,
                    allow_thread_fallback: false,
                },
                &v1::Target {
                    entity_id: Some("grand".to_owned()),
                    ..Default::default()
                },
            )
            .is_ok()
        );
    }

    #[test]
    fn tester_placement_excludes_fanout_branches() {
        use CanonicalRole as R;
        use v1::SpawnAction as A;
        let state = spawn_tree(&[("mech", "mechanical", "fanout")]);
        let run = |caller: (&str, R), parent: &str, child: &str, action: A| {
            authorize_spawn(&state, caller, parent, child, Some(action), None)
        };
        let mech = ("mech", R::Implementer);
        let lead = ("lead", R::Lead);
        for denied in [
            run(mech, "mech", "tester", A::RunTests),
            run(lead, "mech", "tester", A::RunTests),
            run(lead, "fanout", "tester", A::RunTests),
            run(lead, "fanout", "implementer", A::Implement),
            run(lead, "fanout", "researcher", A::Research),
        ] {
            assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
        }
        assert!(
            run(
                ("implementer", R::Implementer),
                "implementer",
                "tester",
                A::RunTests
            )
            .is_ok()
        );
        assert!(run(lead, "implementer", "tester", A::RunTests).is_ok());
        assert!(run(lead, "fanout", "mechanical", A::Fanout).is_ok());
    }

    #[test]
    fn review_submit_is_bound_to_lane_and_head_sha() {
        let mut state = spawn_tree(&[
            ("rev", "reviewer", "lead"),
            ("spec-rev", "spec_reviewer", "lead"),
            ("unbound", "reviewer", "lead"),
        ]);
        for node in ["lane-a", "lane-b", "plan-1"] {
            state.tables.plan_nodes.insert(
                node.to_owned(),
                v1::PlanNode {
                    id: node.to_owned(),
                    ..Default::default()
                },
            );
            state.internal.nodes.insert(
                node.to_owned(),
                crate::state::NodeMeta {
                    mission_id: "m1".to_owned(),
                    ..Default::default()
                },
            );
        }
        let bind = |state: &mut DaemonState, id: &str, binding: crate::state::ReviewBinding| {
            state.internal.agents.get_mut(id).unwrap().review_binding = Some(binding);
        };
        bind(
            &mut state,
            "rev",
            crate::state::ReviewBinding {
                lane_id: "lane-a".to_owned(),
                head_sha: "sha-a".to_owned(),
                review_slot_id: "slot-a".to_owned(),
                round: 2,
                ..Default::default()
            },
        );
        bind(
            &mut state,
            "spec-rev",
            crate::state::ReviewBinding {
                plan_id: "plan-1".to_owned(),
                review_slot_id: "slot-spec".to_owned(),
                round: 1,
                ..Default::default()
            },
        );
        let submit = |caller: (&str, CanonicalRole), node: &str, sha: &str, slot: &str, round| {
            agent_command(
                &state,
                None,
                caller,
                &CommandAction::ReviewSubmit {
                    reviewed_sha: sha.to_owned(),
                    review_slot_id: slot.to_owned(),
                    review_round: round,
                    verdict: Some(v1::ReviewVerdict::default()),
                },
                &v1::Target {
                    node_id: Some(node.to_owned()),
                    ..Default::default()
                },
            )
        };
        let rev = ("rev", CanonicalRole::Reviewer);
        let spec = ("spec-rev", CanonicalRole::SpecReviewer);
        assert!(submit(rev, "lane-a", "sha-a", "slot-a", 2).is_ok());
        assert!(submit(spec, "plan-1", "any", "slot-spec", 1).is_ok());
        for denied in [
            submit(rev, "lane-a", "sha-a", "slot-a", 1),
            submit(rev, "lane-a", "sha-a", "slot-a", 3),
            submit(rev, "lane-b", "sha-a", "slot-a", 2),
            submit(rev, "lane-a", "sha-other", "slot-a", 2),
            submit(rev, "lane-a", "sha-a", "slot-fresh", 2),
            submit(rev, "lane-a", "sha-a", "", 2),
            submit(spec, "plan-1", "any", "slot-fresh", 1),
            submit(spec, "lane-a", "any", "slot-spec", 1),
            submit(
                ("unbound", CanonicalRole::Reviewer),
                "lane-a",
                "sha-a",
                "slot-a",
                1,
            ),
        ] {
            assert_eq!(denied.unwrap_err().code(), tonic::Code::PermissionDenied);
        }
    }

    #[test]
    fn update_role_allowlist_narrows_command_and_read_gates() {
        let mut state = spawn_tree(&[]);
        state.tables.plan_nodes.insert(
            "lane".to_owned(),
            v1::PlanNode {
                id: "lane".to_owned(),
                owner: "implementer".to_owned(),
                ..Default::default()
            },
        );
        state.internal.nodes.insert(
            "lane".to_owned(),
            crate::state::NodeMeta {
                mission_id: "m1".to_owned(),
                ..Default::default()
            },
        );
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        let lead = ("lead", CanonicalRole::Lead);
        let edit = |sql| {
            agent_command(
                &state,
                sql,
                lead,
                &CommandAction::PlanEdit { patch_ref: None },
                &v1::Target {
                    node_id: Some("lane".to_owned()),
                    ..Default::default()
                },
            )
        };
        assert!(edit(Some(&conn)).is_ok());
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('role.config.lead', ?1)",
            [r#"{"allowed_builtin_tools":["plan_read"]}"#],
        )
        .unwrap();
        assert_eq!(
            edit(Some(&conn)).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        let allow = agent_allowlist(Some(&conn), &state, "lead");
        let read = |scope: &ReadScope| {
            authorize_agent_read(
                &state,
                CanonicalRole::Lead,
                allow.as_deref(),
                "lead",
                "m1",
                scope,
            )
        };
        assert!(
            read(&ReadScope::Plan {
                mission_id: None,
                node_id: Some("lane".to_owned()),
            })
            .is_ok()
        );
        assert!(
            read(&ReadScope::Subtree {
                root_id: "implementer".to_owned(),
            })
            .is_err()
        );
    }

    #[test]
    fn update_role_allowlist_narrows_pr_watcher_and_row_visibility() {
        let state = spawn_tree(&[]);
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        let denial = |caller: (&str, CanonicalRole), action: &CommandAction| {
            agent_command(&state, Some(&conn), caller, action, &v1::Target::default())
                .unwrap_err()
                .message()
                .to_owned()
        };
        let pr = CommandAction::PrMutate {
            pr_id: Some("missing".to_owned()),
            thread_id: None,
        };
        let watcher_set = CommandAction::SetWatcher {
            rule_ref: None,
            action: None,
        };
        let lead = ("lead", CanonicalRole::Lead);
        let root = ("root", CanonicalRole::Root);
        assert!(!denial(lead, &pr).contains("restricted to root or lead"));
        assert!(!denial(root, &watcher_set).contains("requires root or owner"));
        for key in ["lead", "root"] {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                [
                    format!("role.config.{key}"),
                    r#"{"allowed_builtin_tools":["plan_read"]}"#.to_owned(),
                ],
            )
            .unwrap();
        }
        assert!(denial(lead, &pr).contains("restricted to root or lead"));
        assert!(denial(root, &watcher_set).contains("requires root or owner"));

        let narrowed = || Some(vec!["plan_read".to_owned()]);
        let lead_actor = agent_actor("lead", "lead");
        let root_actor = agent_actor("root", "root");
        let watcher = v1::Watcher {
            root_id: "root".to_owned(),
            ..Default::default()
        };
        let full_lead = Viewer::new(&lead_actor, Some(CanonicalRole::Lead), None);
        let narrow_lead = Viewer::new(&lead_actor, Some(CanonicalRole::Lead), narrowed());
        assert!(agent_can_see_agent(&state, &full_lead, "implementer"));
        assert!(!agent_can_see_agent(&state, &narrow_lead, "implementer"));
        assert!(agent_can_see_agent(&state, &narrow_lead, "lead"));
        let full_root = Viewer::new(&root_actor, Some(CanonicalRole::Root), None);
        let narrow_root = Viewer::new(&root_actor, Some(CanonicalRole::Root), narrowed());
        assert!(agent_can_see_watcher(&state, &full_root, &watcher));
        assert!(!agent_can_see_watcher(&state, &narrow_root, &watcher));
        assert!(!agent_can_see_thread(
            &state,
            &narrow_root,
            "no-such-thread"
        ));
    }

    #[test]
    fn wave_members_follow_wave_manage_and_wave_scope_not_subtree_read() {
        let mut state = spawn_tree(&[]);
        state.tables.waves.insert(
            "w-foreign".to_owned(),
            v1::Wave {
                parent_id: "other-lead".to_owned(),
                ..Default::default()
            },
        );
        let lead_actor = agent_actor("lead", "lead");
        let allow = |caps: &[&str]| Some(caps.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>());
        let viewer =
            |caps: Option<Vec<String>>| Viewer::new(&lead_actor, Some(CanonicalRole::Lead), caps);
        let narrowed = viewer(allow(&["wave_manage"]));
        assert!(!narrowed.has(BuiltInTool::SubtreeRead));
        for own in ["w-lead", "w-fanout"] {
            assert!(agent_can_see_wave_member(&state, &narrowed, own), "{own}");
            let scope = ReadScope::Waves {
                parent_id: None,
                wave_id: Some(own.to_owned()),
            };
            authorize_agent_read(
                &state,
                CanonicalRole::Lead,
                narrowed.allow.as_deref(),
                "lead",
                "m1",
                &scope,
            )
            .unwrap();
        }
        assert!(!agent_can_see_wave_member(&state, &narrowed, "w-foreign"));
        assert!(!agent_can_see_wave_member(&state, &narrowed, "w-missing"));
        let foreign = ReadScope::Waves {
            parent_id: None,
            wave_id: Some("w-foreign".to_owned()),
        };
        assert!(
            authorize_agent_read(
                &state,
                CanonicalRole::Lead,
                narrowed.allow.as_deref(),
                "lead",
                "m1",
                &foreign
            )
            .is_err()
        );
        let no_wave_manage = viewer(allow(&["subtree_read"]));
        assert!(!agent_can_see_wave_member(
            &state,
            &no_wave_manage,
            "w-lead"
        ));
        assert!(agent_can_see_wave_member(&state, &viewer(None), "w-lead"));
    }

    #[test]
    fn token_without_live_pin_is_denied() {
        let mut state = spawn_tree(&[]);
        state.tables.agents.get_mut("lead").unwrap().r#ref = Some(v1::Ref {
            id: "lead".to_owned(),
            ..Default::default()
        });
        state
            .internal
            .missions
            .insert("m1".to_owned(), crate::state::MissionMeta::default());
        let denied = verify_agent_state_fences(
            &state,
            "lead",
            "lead",
            Some(CanonicalRole::Lead),
            "m1",
            0,
            0,
        )
        .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(denied.message().contains("no live pin"));
        state.tables.pins.insert(
            "lead".to_owned(),
            v1::Pin {
                agent_id: "lead".to_owned(),
                ..Default::default()
            },
        );
        assert!(
            verify_agent_state_fences(
                &state,
                "lead",
                "lead",
                Some(CanonicalRole::Lead),
                "m1",
                0,
                0
            )
            .is_ok()
        );
    }

    #[test]
    fn parse_agent_bearer_validates_format() {
        assert_eq!(
            parse_agent_bearer("akort-agent:tok-1:deadbeef0123"),
            Some(("tok-1", "deadbeef0123"))
        );
        assert_eq!(parse_agent_bearer("akort-agent::deadbeef"), None);
        assert_eq!(parse_agent_bearer("akort-agent:tok-1:"), None);
        assert_eq!(parse_agent_bearer("akort-agent:tok-1:not-hex!"), None);
        assert_eq!(parse_agent_bearer("akort-agent:tok-1:aa:bb"), None);
        assert_eq!(parse_agent_bearer("other:tok-1:deadbeef"), None);
    }

    #[test]
    fn parse_bridge_bearer_validates_format() {
        assert_eq!(
            parse_bridge_bearer("akort-bridge:tok-1:c0ffee"),
            Some(("tok-1", "c0ffee"))
        );
        for bad in [
            "akort-bridge::c0ffee",
            "akort-bridge:tok-1:",
            "akort-bridge:tok-1:aa:bb",
            "akort-bridge:tok 1:c0ffee",
            "akort-bridge:tok-1:c0 ffee",
            "akort-bridge:tok-1",
            "akort-agent:tok-1:c0ffee",
        ] {
            assert_eq!(parse_bridge_bearer(bad), None, "{bad:?}");
        }
        assert_eq!(bridge_device_id("tok-1"), "bridge:tok-1");
    }

    #[test]
    fn bridge_actor_reaches_only_browser_bindings_and_sees_no_rows() {
        let state = DaemonState::default();
        let bridge = Actor {
            principal: "owner".into(),
            device: bridge_device_id("tok-1"),
            kind: ActorKind::Bridge {
                token_id: "tok-1".into(),
                profile_id: "default".into(),
            },
        };
        let viewer = Viewer::canonical(&bridge);
        assert!(
            authorize_read(
                &state,
                &viewer,
                &ReadScope::Browser {
                    mission_id: None,
                    node_id: None
                }
            )
            .is_ok()
        );
        for scope in [
            ReadScope::Plan {
                mission_id: None,
                node_id: None,
            },
            ReadScope::OwnerOnly,
            ReadScope::HostAdmin,
            ReadScope::Thread { thread_id: None },
            ReadScope::Search { mission_id: None },
            ReadScope::Contracts { mission_id: None },
        ] {
            let denied = authorize_read(&state, &viewer, &scope).expect_err("bridge read");
            assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{scope:?}");
        }
        let target = v1::Target::default();
        assert!(
            authorize_command_with_sql(
                None,
                &state,
                &bridge,
                &CommandAction::BrowserBinding("BindTabRequest"),
                &target
            )
            .is_ok()
        );
        for action in [
            CommandAction::OwnerOnly("RevokeBridgeTokenRequest"),
            CommandAction::OwnerOrDeviceOnly("X"),
            CommandAction::StageBatch,
            CommandAction::SetPermissions,
        ] {
            let denied = authorize_command_with_sql(None, &state, &bridge, &action, &target)
                .expect_err("bridge command");
            assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{action:?}");
        }
        assert!(!agent_can_see_node(&state, &viewer, "n1"));
        assert!(!agent_can_see_thread(&state, &viewer, "t1"));
        assert!(!agent_can_see_agent(&state, &viewer, "a1"));
        assert!(!agent_can_see_search_hit(
            &state,
            &viewer,
            &v1::SearchHit::default()
        ));
        assert!(!contract_in_mission(&viewer, &v1::Contract::default()));
        let owner = Actor::owner();
        assert!(agent_can_see_node(&state, &Viewer::canonical(&owner), "n1"));
    }

    #[test]
    fn scope_capabilities_and_docs_project_binding_hold_for_agents() {
        let mut state = spawn_tree(&[]);
        for (mission, project) in [("m1", "p1"), ("m2", "p2")] {
            state.tables.missions.insert(
                mission.to_owned(),
                v1::Mission {
                    project_id: project.to_owned(),
                    ..Default::default()
                },
            );
        }
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        let lead = ("lead", CanonicalRole::Lead);
        let own_ledger = v1::Target {
            entity_id: Some("lead".to_owned()),
            ..Default::default()
        };
        let update = |sql| {
            agent_command(
                &state,
                Some(sql),
                lead,
                &CommandAction::UpdateScope { criteria: vec![] },
                &own_ledger,
            )
        };
        assert!(update(&conn).is_ok());
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('role.config.lead', ?1)",
            [r#"{"allowed_builtin_tools":["docs"]}"#],
        )
        .unwrap();
        assert_eq!(
            update(&conn).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        let allow = agent_allowlist(Some(&conn), &state, "lead");
        let read = |role, allow: Option<&[String]>, scope: &ReadScope| {
            authorize_agent_read(&state, role, allow, "lead", "m1", scope)
        };
        let scope_read = ReadScope::Scope {
            mission_id: None,
            agent_id: Some("lead".to_owned()),
        };
        assert!(read(CanonicalRole::Lead, None, &scope_read).is_ok());
        assert_eq!(
            read(CanonicalRole::Lead, allow.as_deref(), &scope_read)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );

        let docs = |project: Option<&str>| ReadScope::Docs {
            mission_id: None,
            project_id: project.map(str::to_owned),
        };
        assert!(read(CanonicalRole::Implementer, None, &docs(Some("p1"))).is_ok());
        for denied in [docs(Some("p2")), docs(None)] {
            assert_eq!(
                read(CanonicalRole::Implementer, None, &denied)
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied
            );
        }
        let write = |target: v1::Target| {
            agent_command(&state, None, lead, &CommandAction::DocsWrite, &target)
        };
        assert!(
            write(v1::Target {
                mission_id: Some("m1".to_owned()),
                ..Default::default()
            })
            .is_ok()
        );
        for denied in [
            v1::Target {
                project_id: Some("p2".to_owned()),
                ..Default::default()
            },
            v1::Target {
                mission_id: Some("m2".to_owned()),
                ..Default::default()
            },
            v1::Target::default(),
        ] {
            assert_eq!(
                write(denied).unwrap_err().code(),
                tonic::Code::PermissionDenied
            );
        }
    }

    #[test]
    fn owner_and_device_artifacts_are_readable_only_through_thread_attachments() {
        let mut state = DaemonState::default();
        for (id, mission, thread) in [
            ("agent-m1", "m1", "thread-m1"),
            ("agent-m2", "m2", "thread-m2"),
        ] {
            state.tables.agents.insert(
                id.to_owned(),
                v1::Agent {
                    thread_id: thread.to_owned(),
                    ..Default::default()
                },
            );
            state.internal.agents.insert(
                id.to_owned(),
                crate::state::AgentMeta {
                    mission_id: mission.to_owned(),
                    ..Default::default()
                },
            );
        }
        state.tables.devices.insert(
            "dev-a".to_owned(),
            v1::Device {
                r#ref: Some(v1::Ref {
                    kind: "devices".into(),
                    id: "dev-a".into(),
                    ..Default::default()
                }),
                principal_id: "principal-a".into(),
                ..Default::default()
            },
        );
        let artifact = |id: &str, author: &str| v1::Artifact {
            r#ref: Some(v1::Ref {
                kind: "artifacts".into(),
                id: id.into(),
                ..Default::default()
            }),
            author_id: author.into(),
            ..Default::default()
        };
        let authors = [
            ("art-owner", "owner"),
            ("art-principal", "principal-a"),
            ("art-device", "dev-a"),
            ("art-unknown", "retired-agent"),
        ];
        let artifacts: Vec<_> = authors.iter().map(|(id, a)| artifact(id, a)).collect();
        for item in &artifacts {
            state
                .tables
                .artifacts
                .insert(ref_id(&item.r#ref), item.clone());
        }
        let readable = |state: &DaemonState, mission: &str, agent: &str, a: &v1::Artifact| {
            artifact_readable_by_mission(state, mission, agent, a)
        };

        for item in &artifacts {
            assert!(
                !readable(&state, "m1", "agent-m1", item),
                "unlinked {item:?}"
            );
        }

        let attachment = |id: &str| v1::Attachment {
            id: id.into(),
            artifact: Some(v1::Ref {
                kind: "artifacts".into(),
                id: id.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        state.tables.transcript.insert(
            "tx-1".to_owned(),
            v1::TranscriptItem {
                r#ref: Some(v1::Ref {
                    kind: "transcript".into(),
                    id: "tx-1".into(),
                    ..Default::default()
                }),
                thread_id: "thread-m1".into(),
                attachments: authors.iter().map(|(id, _)| attachment(id)).collect(),
                ..Default::default()
            },
        );

        for item in &artifacts[..3] {
            assert!(readable(&state, "m1", "agent-m1", item), "linked {item:?}");
            assert!(
                !readable(&state, "m2", "agent-m2", item),
                "foreign {item:?}"
            );
        }
        assert!(!readable(&state, "m1", "agent-m1", &artifacts[3]));

        let mut env_artifact = artifact("art-env", "owner");
        env_artifact.r#ref.as_mut().unwrap().environment_id = "env-a".into();
        state
            .tables
            .artifacts
            .insert("art-env".to_owned(), env_artifact.clone());
        state.tables.transcript.insert(
            "tx-2".to_owned(),
            v1::TranscriptItem {
                thread_id: "thread-m1".into(),
                attachments: vec![v1::Attachment {
                    id: "art-env".into(),
                    artifact: Some(v1::Ref {
                        kind: "artifacts".into(),
                        id: "art-env".into(),
                        environment_id: "env-b".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        assert!(
            !readable(&state, "m1", "agent-m1", &env_artifact),
            "attachment ref from another environment must not link the artifact"
        );
    }

    #[test]
    fn imported_thread_visibility_requires_scrubbed_scope_matching_creator_and_mission() {
        let mut state = spawn_tree(&[]);
        let put_item = |state: &mut DaemonState, id: &str, thread: &str, author: String| {
            state.tables.transcript.insert(
                id.to_owned(),
                v1::TranscriptItem {
                    r#ref: Some(v1::Ref {
                        kind: "transcript".into(),
                        id: id.into(),
                        ..Default::default()
                    }),
                    thread_id: thread.into(),
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        author_id: author,
                        text: "scrubbed text".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
        };

        let scoped_author =
            crate::import::encode_imported_author(&crate::import::ImportedThreadScope {
                import_id: "imp-1".into(),
                creator: "principal-a".into(),
                mission_id: Some("m1".into()),
                scrubbed: true,
            });
        put_item(&mut state, "tx-1", "import-imp-1", scoped_author);

        // Legacy unscrubbed import row must fail closed for every caller.
        put_item(
            &mut state,
            "tx-legacy",
            "import-legacy",
            "import:legacy".into(),
        );

        let owner = Actor::owner();
        let creator_device = Actor::device("principal-a", "dev-a");
        let other_device = Actor::device("principal-b", "dev-b");
        let root_m1 = agent_actor("root", "root");
        let impl_m1 = agent_actor("implementer", "implementer");
        let mut root_m2 = agent_actor("root", "root");
        if let ActorKind::Agent { mission_id, .. } = &mut root_m2.kind {
            *mission_id = "m2".into();
        }

        assert!(agent_can_see_thread(
            &state,
            &Viewer::canonical(&owner),
            "import-imp-1"
        ));
        assert!(agent_can_see_thread(
            &state,
            &Viewer::canonical(&creator_device),
            "import-imp-1"
        ));
        assert!(!agent_can_see_thread(
            &state,
            &Viewer::canonical(&other_device),
            "import-imp-1"
        ));
        assert!(agent_can_see_thread(
            &state,
            &Viewer::canonical(&root_m1),
            "import-imp-1"
        ));
        assert!(!agent_can_see_thread(
            &state,
            &Viewer::canonical(&impl_m1),
            "import-imp-1"
        ));
        assert!(!agent_can_see_thread(
            &state,
            &Viewer::canonical(&root_m2),
            "import-imp-1"
        ));

        for actor in [&owner, &creator_device, &other_device, &root_m1] {
            assert!(!agent_can_see_thread(
                &state,
                &Viewer::canonical(actor),
                "import-legacy"
            ));
        }
        assert_eq!(
            authorize_read(
                &state,
                &Viewer::canonical(&other_device),
                &ReadScope::Thread {
                    thread_id: Some("import-imp-1".into()),
                },
            )
            .unwrap_err()
            .code(),
            tonic::Code::PermissionDenied
        );
    }

    fn unlink_receipt_ledger() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE receipts (
                 actor TEXT NOT NULL,
                 device_id TEXT NOT NULL,
                 environment_id TEXT NOT NULL,
                 client_request_id TEXT NOT NULL,
                 method TEXT NOT NULL,
                 request BLOB NOT NULL,
                 receipt BLOB NOT NULL,
                 command_digest BLOB NULL,
                 owner_epoch INTEGER NOT NULL,
                 owner_epoch_raw TEXT NULL,
                 is_legacy_pre_0006 INTEGER NOT NULL DEFAULT 0,
                 legacy_epoch_unset INTEGER NOT NULL DEFAULT 0,
                 provenance_unknown INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn pr_mutate_accepts_own_recorded_unlink_pr_receipt_and_rejects_foreign_or_stale_epoch() {
        let state = spawn_tree(&[]);
        let conn = unlink_receipt_ledger();

        let target = v1::Target {
            environment_id: "env-1".into(),
            entity_id: Some("pr-1".into()),
            node_id: Some("lane-1".into()),
            owner_epoch: 2,
            ..Default::default()
        };
        let req = v1::UnlinkPrRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "cid-1".into(),
                target: Some(target.clone()),
                expected_revision: 1,
                device_id: agent_device_id("lead"),
            }),
        };
        let req_bytes = req.encode_to_vec();
        let digest = crate::storage::command_digest("UnlinkPrRequest", &req_bytes);
        let completed = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Completed as i32),
            result: Some(v1::Ref {
                kind: "prs".into(),
                id: "pr-1".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let rejected = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            result: None,
            ..Default::default()
        };

        // Rejected UnlinkPr receipt must NEVER authorize replay.
        conn.execute(
            "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request, receipt, command_digest, owner_epoch)
             VALUES (?1, ?2, ?3, 'cid-rej', 'UnlinkPrRequest', ?4, ?5, ?6, 2)",
            params![
                "agent:lead",
                agent_device_id("lead"),
                "env-1",
                req_bytes,
                rejected.encode_to_vec(),
                digest
            ],
        )
        .unwrap();
        let action = CommandAction::PrMutate {
            pr_id: Some("pr-1".into()),
            thread_id: None,
        };
        assert_eq!(
            authorize_agent_command(
                Some(&conn),
                &state,
                CanonicalRole::Lead,
                "lead",
                "m1",
                "agent:lead",
                &agent_device_id("lead"),
                &action,
                &target,
                Some(ReplayContext {
                    method: "UnlinkPrRequest",
                    client_request_id: "cid-rej",
                    request_bytes: &req_bytes,
                }),
            )
            .unwrap_err()
            .code(),
            tonic::Code::PermissionDenied
        );

        // Completed UnlinkPr receipt with matching key + command_digest passes.
        conn.execute(
            "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request, receipt, command_digest, owner_epoch)
             VALUES (?1, ?2, ?3, 'cid-1', 'UnlinkPrRequest', ?4, ?5, ?6, 2)",
            params![
                "agent:lead",
                agent_device_id("lead"),
                "env-1",
                req_bytes,
                completed.encode_to_vec(),
                digest
            ],
        )
        .unwrap();
        assert!(
            authorize_agent_command(
                Some(&conn),
                &state,
                CanonicalRole::Lead,
                "lead",
                "m1",
                "agent:lead",
                &agent_device_id("lead"),
                &action,
                &target,
                Some(ReplayContext {
                    method: "UnlinkPrRequest",
                    client_request_id: "cid-1",
                    request_bytes: &req_bytes,
                }),
            )
            .is_ok()
        );

        // Other PR methods, fresh client_request_id, and mismatched request bytes are denied.
        for bad_replay in [
            ReplayContext {
                method: "GenerateGuideRequest",
                client_request_id: "cid-1",
                request_bytes: &req_bytes,
            },
            ReplayContext {
                method: "WithdrawMergeRequest",
                client_request_id: "cid-1",
                request_bytes: &req_bytes,
            },
            ReplayContext {
                method: "UnlinkPrRequest",
                client_request_id: "cid-fresh",
                request_bytes: &req_bytes,
            },
            ReplayContext {
                method: "UnlinkPrRequest",
                client_request_id: "cid-1",
                request_bytes: b"tampered-bytes",
            },
        ] {
            assert_eq!(
                authorize_agent_command(
                    Some(&conn),
                    &state,
                    CanonicalRole::Lead,
                    "lead",
                    "m1",
                    "agent:lead",
                    &agent_device_id("lead"),
                    &action,
                    &target,
                    Some(bad_replay),
                )
                .unwrap_err()
                .code(),
                tonic::Code::PermissionDenied
            );
        }

        // Mismatched target owner_epoch is denied.
        let stale_target = v1::Target {
            owner_epoch: 3,
            ..target.clone()
        };
        assert_eq!(
            authorize_agent_command(
                Some(&conn),
                &state,
                CanonicalRole::Lead,
                "lead",
                "m1",
                "agent:lead",
                &agent_device_id("lead"),
                &action,
                &stale_target,
                Some(ReplayContext {
                    method: "UnlinkPrRequest",
                    client_request_id: "cid-1",
                    request_bytes: &req_bytes,
                }),
            )
            .unwrap_err()
            .code(),
            tonic::Code::PermissionDenied
        );

        // Different agent is denied.
        assert_eq!(
            authorize_agent_command(
                Some(&conn),
                &state,
                CanonicalRole::Root,
                "root",
                "m1",
                "agent:root",
                &agent_device_id("root"),
                &action,
                &target,
                Some(ReplayContext {
                    method: "UnlinkPrRequest",
                    client_request_id: "cid-1",
                    request_bytes: &req_bytes,
                }),
            )
            .unwrap_err()
            .code(),
            tonic::Code::PermissionDenied
        );
    }

    #[test]
    fn authorize_command_with_sql_denies_post_unlink_pr_retry_despite_completed_receipt() {
        let mut state = spawn_tree(&[]);
        state.internal.missions.insert(
            "m1".into(),
            crate::state::MissionMeta {
                owner_epoch: 2,
                ..Default::default()
            },
        );
        state.tables.pins.insert(
            "lead".into(),
            v1::Pin {
                agent_id: "lead".into(),
                ..Default::default()
            },
        );
        let conn = unlink_receipt_ledger();
        let target = v1::Target {
            environment_id: "env-1".into(),
            entity_id: Some("pr-1".into()),
            node_id: Some("lane-1".into()),
            owner_epoch: 2,
            ..Default::default()
        };
        let req_bytes = v1::UnlinkPrRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "cid-1".into(),
                target: Some(target.clone()),
                expected_revision: 1,
                device_id: agent_device_id("lead"),
            }),
        }
        .encode_to_vec();
        let completed = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Completed as i32),
            result: Some(v1::Ref {
                kind: "prs".into(),
                id: "pr-1".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request, receipt, command_digest, owner_epoch)
             VALUES (?1, ?2, ?3, 'cid-1', 'UnlinkPrRequest', ?4, ?5, ?6, 2)",
            params![
                "agent:lead",
                agent_device_id("lead"),
                "env-1",
                req_bytes,
                completed.encode_to_vec(),
                crate::storage::command_digest("UnlinkPrRequest", &req_bytes)
            ],
        )
        .unwrap();
        let mut actor = agent_actor("lead", "lead");
        actor.principal = "agent:lead".into();
        actor.device = agent_device_id("lead");
        if let ActorKind::Agent { owner_epoch, .. } = &mut actor.kind {
            *owner_epoch = 2;
        }
        let action = CommandAction::PrMutate {
            pr_id: Some("pr-1".into()),
            thread_id: None,
        };

        assert!(
            authorize_command_with_replay(
                Some(&conn),
                &state,
                &actor,
                &action,
                &target,
                Some(ReplayContext {
                    method: "UnlinkPrRequest",
                    client_request_id: "cid-1",
                    request_bytes: &req_bytes,
                }),
            )
            .is_ok()
        );
        assert_eq!(
            authorize_command_with_sql(Some(&conn), &state, &actor, &action, &target)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
    }

    #[test]
    fn scheduled_tasks_authz_enforces_role_and_project_boundaries() {
        let mut state = spawn_tree(&[
            ("researcher", "researcher", "lead"),
            ("reviewer", "reviewer", "lead"),
            ("watcher", "watcher", "root"),
            ("tester", "tester", "implementer"),
        ]);
        let agent_ids: Vec<String> = state.tables.agents.keys().cloned().collect();
        for id in agent_ids {
            state.tables.pins.insert(
                id.clone(),
                v1::Pin {
                    agent_id: id,
                    ..Default::default()
                },
            );
        }
        state.internal.missions.insert(
            "m1".into(),
            crate::state::MissionMeta {
                owner_epoch: 0,
                ..Default::default()
            },
        );
        state.tables.missions.insert(
            "m1".into(),
            v1::Mission {
                project_id: "proj-1".into(),
                ..Default::default()
            },
        );
        state.tables.scheduled_tasks.insert(
            "sched-own".into(),
            v1::ScheduledTask {
                id: "sched-own".into(),
                project_id: "proj-1".into(),
                ..Default::default()
            },
        );
        state.tables.scheduled_tasks.insert(
            "sched-other".into(),
            v1::ScheduledTask {
                id: "sched-other".into(),
                project_id: "proj-2".into(),
                ..Default::default()
            },
        );
        state.tables.scheduled_tasks.insert(
            "sched-same-proj-m2".into(),
            v1::ScheduledTask {
                id: "sched-same-proj-m2".into(),
                project_id: "proj-1".into(),
                bound_mission_id: Some("m2".into()),
                ..Default::default()
            },
        );
        state.tables.scheduled_tasks.insert(
            "sched-own-bound".into(),
            v1::ScheduledTask {
                id: "sched-own-bound".into(),
                project_id: "proj-1".into(),
                bound_mission_id: Some("m1".into()),
                ..Default::default()
            },
        );
        let target = v1::Target {
            environment_id: "env-1".into(),
            ..Default::default()
        };
        let create_own = CommandAction::UpsertScheduledTask {
            scheduled_task_id: None,
            project_id: Some("proj-1".into()),
            bound_mission_id: Some("m1".into()),
            clear_bound_mission: false,
        };
        let read_any = ReadScope::ScheduledTasks {
            project_id: None,
            scheduled_task_id: None,
        };

        for actor in [Actor::owner(), Actor::device("owner", "dev-1")] {
            let viewer = Viewer::new(&actor, None, None);
            assert!(authorize_read(&state, &viewer, &read_any).is_ok());
            assert!(authorize_command_with_sql(None, &state, &actor, &create_own, &target).is_ok());
        }
        let bridge = Actor::bridge("btok", "prof");
        let bridge_viewer = Viewer::new(&bridge, None, None);
        assert_eq!(
            authorize_read(&state, &bridge_viewer, &read_any)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            authorize_command_with_sql(None, &state, &bridge, &create_own, &target)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );

        for (id, role_key, role) in [
            ("root", "root", CanonicalRole::Root),
            ("sub", "sub_coordinator", CanonicalRole::SubCoordinator),
            ("lead", "lead", CanonicalRole::Lead),
        ] {
            let actor = agent_actor(id, role_key);
            let viewer = Viewer::new(&actor, Some(role), None);
            assert!(authorize_read(&state, &viewer, &read_any).is_ok());
            assert!(
                authorize_read(
                    &state,
                    &viewer,
                    &ReadScope::ScheduledTasks {
                        project_id: Some("proj-1".into()),
                        scheduled_task_id: Some("sched-own".into()),
                    }
                )
                .is_ok()
            );
            assert!(authorize_command_with_sql(None, &state, &actor, &create_own, &target).is_ok());
            assert!(
                authorize_command_with_sql(
                    None,
                    &state,
                    &actor,
                    &CommandAction::DeleteScheduledTask {
                        scheduled_task_id: "sched-own".into(),
                    },
                    &target,
                )
                .is_ok()
            );
            assert!(
                authorize_command_with_sql(
                    None,
                    &state,
                    &actor,
                    &CommandAction::RunScheduledTaskNow {
                        scheduled_task_id: "sched-missing".into(),
                    },
                    &target,
                )
                .is_ok()
            );
        }

        for (id, role_key, role) in [
            ("implementer", "implementer", CanonicalRole::Implementer),
            (
                "hri",
                "high_reasoning_implementer",
                CanonicalRole::HighReasoningImplementer,
            ),
            ("fanout", "fanout", CanonicalRole::Fanout),
            ("researcher", "researcher", CanonicalRole::Researcher),
            ("reviewer", "reviewer", CanonicalRole::Reviewer),
            ("watcher", "watcher", CanonicalRole::Watcher),
            ("tester", "tester", CanonicalRole::Tester),
        ] {
            let actor = agent_actor(id, role_key);
            let viewer = Viewer::new(&actor, Some(role), None);
            assert_eq!(
                authorize_read(&state, &viewer, &read_any)
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied,
                "{role_key} read"
            );
            assert_eq!(
                authorize_command_with_sql(None, &state, &actor, &create_own, &target)
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied,
                "{role_key} upsert"
            );
        }

        let lead = agent_actor("lead", "lead");
        let lead_viewer = Viewer::new(&lead, Some(CanonicalRole::Lead), None);
        for scope in [
            ReadScope::ScheduledTasks {
                project_id: Some("proj-2".into()),
                scheduled_task_id: None,
            },
            ReadScope::ScheduledTasks {
                project_id: None,
                scheduled_task_id: Some(" sched-other ".into()),
            },
        ] {
            assert_eq!(
                authorize_read(&state, &lead_viewer, &scope)
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied
            );
        }
        for denied in [
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: None,
                project_id: None,
                bound_mission_id: None,
                clear_bound_mission: false,
            },
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: None,
                project_id: Some("proj-2".into()),
                bound_mission_id: None,
                clear_bound_mission: false,
            },
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: None,
                project_id: Some("proj-1".into()),
                bound_mission_id: Some(" m2 ".into()),
                clear_bound_mission: false,
            },
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: Some(" sched-other ".into()),
                project_id: None,
                bound_mission_id: None,
                clear_bound_mission: false,
            },
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: Some("sched-own".into()),
                project_id: Some("proj-2".into()),
                bound_mission_id: None,
                clear_bound_mission: false,
            },
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: Some("sched-same-proj-m2".into()),
                project_id: None,
                bound_mission_id: None,
                clear_bound_mission: false,
            },
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: Some("sched-same-proj-m2".into()),
                project_id: None,
                bound_mission_id: None,
                clear_bound_mission: true,
            },
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: Some("sched-same-proj-m2".into()),
                project_id: None,
                bound_mission_id: Some("m1".into()),
                clear_bound_mission: false,
            },
            CommandAction::DeleteScheduledTask {
                scheduled_task_id: " sched-other ".into(),
            },
            CommandAction::DeleteScheduledTask {
                scheduled_task_id: "sched-same-proj-m2".into(),
            },
            CommandAction::RunScheduledTaskNow {
                scheduled_task_id: " sched-other ".into(),
            },
            CommandAction::RunScheduledTaskNow {
                scheduled_task_id: "sched-same-proj-m2".into(),
            },
        ] {
            assert_eq!(
                authorize_command_with_sql(None, &state, &lead, &denied, &target)
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied,
                "{denied:?}"
            );
        }
        // Same-mission bound schedule stays mutable and runnable by its own coordinator.
        for allowed in [
            CommandAction::UpsertScheduledTask {
                scheduled_task_id: Some("sched-own-bound".into()),
                project_id: None,
                bound_mission_id: None,
                clear_bound_mission: false,
            },
            CommandAction::DeleteScheduledTask {
                scheduled_task_id: "sched-own-bound".into(),
            },
            CommandAction::RunScheduledTaskNow {
                scheduled_task_id: "sched-own-bound".into(),
            },
        ] {
            assert!(
                authorize_command_with_sql(None, &state, &lead, &allowed, &target).is_ok(),
                "{allowed:?}"
            );
        }
        // Update of missing task with own/unspecified project lets decide_upsert return NotFound.
        assert!(
            authorize_command_with_sql(
                None,
                &state,
                &lead,
                &CommandAction::UpsertScheduledTask {
                    scheduled_task_id: Some("sched-missing".into()),
                    project_id: None,
                    bound_mission_id: None,
                    clear_bound_mission: false,
                },
                &target,
            )
            .is_ok()
        );
        // Missing mission fails closed.
        state.tables.missions.remove("m1");
        assert_eq!(
            authorize_read(&state, &lead_viewer, &read_any)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
    }
}
