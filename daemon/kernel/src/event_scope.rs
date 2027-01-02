use akort_proto::v1;
use akort_proto::v1::event::Change;

use crate::error::DaemonError;
use crate::state::{DaemonState, Entity};
use crate::storage::{change_identity, read_meta};

/// The `meta` key of the cursor of the newest activity row ever evicted.
pub const ACTIVITY_FLOOR_KEY: &str = "activity.evicted_through";

/// The kind of the `Invalidated` signal that the update status changed; only the owner gets it.
pub const UPDATE_STATUS_KIND: &str = "update_status";

/// The kind of the `Invalidated` signal that a plan node's pipelining row changed; it has the scope of the node.
pub const NODE_PIPELINING_KIND: &str = "node_pipelining";

/// The kinds whose signals only the owner gets, never a paired device.
const OWNER_KINDS: [&str; 5] = [
    UPDATE_STATUS_KIND,
    "account_sources",
    "browser_tab_policies",
    "thread_read_grants",
    "model_approval_policies",
];

/// Where an event belongs, fixed at commit (a deletion keeps its row's last scope) for live and replay.
#[derive(Clone, PartialEq, prost::Message)]
pub struct EventScope {
    #[prost(string, optional, tag = "1")]
    pub mission_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub thread_id: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub node_id: Option<String>,
    /// Every entity an entity-targeted interest may name to receive this event (owners, ancestors).
    #[prost(string, repeated, tag = "4")]
    pub entities: Vec<String>,
    #[prost(string, optional, tag = "5")]
    pub project_id: Option<String>,
    /// Who may see the event; an activity event without it is the owner's alone, any other then has no such limit.
    #[prost(enumeration = "v1::ActivityAudience", optional, tag = "6")]
    pub audience: Option<i32>,
    /// The one principal of a `PRINCIPAL` audience.
    #[prost(string, optional, tag = "7")]
    pub principal_id: Option<String>,
}

fn agent_mission(state: &DaemonState, agent_id: &str) -> Option<String> {
    state
        .internal
        .agents
        .get(agent_id)
        .map(|meta| meta.mission_id.clone())
}

fn mission_project(state: &DaemonState, mission_id: &str) -> Option<String> {
    state
        .tables
        .missions
        .get(mission_id)
        .map(|mission| mission.project_id.clone())
        .filter(|project_id| !project_id.is_empty())
}

fn node_mission(state: &DaemonState, node_id: &str) -> Option<String> {
    state
        .internal
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.clone())
}

fn thread_owner(state: &DaemonState, thread_id: &str) -> Option<String> {
    let owner = state.tables.agents.on_thread(thread_id);
    owner.map(str::to_owned)
}

/// `start` and every ancestor above it, so a subtree interest on any of them matches.
fn lineage(state: &DaemonState, start: Option<&str>) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = start.map(str::to_owned);
    while let Some(id) = current {
        if chain.len() >= 10_000 {
            break;
        }
        current = state
            .tables
            .agents
            .get(&id)
            .and_then(|agent| agent.parent_id.clone());
        chain.push(id);
    }
    chain
}

pub fn receipt_scope(receipt: &v1::Receipt) -> EventScope {
    let target = receipt.target.as_ref();
    let field = |pick: fn(&v1::Target) -> &Option<String>| {
        target.and_then(|t| non_empty(pick(t)).map(str::to_owned))
    };
    let mut entities = vec![receipt.client_request_id.clone()];
    entities.extend(field(|t| &t.entity_id));
    // A paired device cannot always read a project's old path, and only the owner may open folders.
    let owner_only = receipt
        .issue
        .as_ref()
        .is_some_and(|issue| issue.moved_folder.is_some());
    EventScope {
        mission_id: field(|t| &t.mission_id),
        thread_id: field(|t| &t.thread_id),
        node_id: field(|t| &t.node_id),
        entities,
        project_id: field(|t| &t.project_id),
        audience: owner_only.then_some(v1::ActivityAudience::Owner as i32),
        ..Default::default()
    }
}

/// Only audience, principal, project and thread: a row's `count` may cover other agents, so none is named.
pub fn activity_scope(row: &v1::ActivityEvent) -> EventScope {
    EventScope {
        mission_id: non_empty(&row.mission_id).map(str::to_owned),
        project_id: non_empty(&row.project_id).map(str::to_owned),
        audience: row.audience,
        principal_id: Some(row.principal_id.clone()).filter(|id| !id.is_empty()),
        ..Default::default()
    }
}

/// The cursor of the newest activity row ever evicted, 0 when none was; an unreadable value is an error.
pub fn activity_floor(conn: &rusqlite::Connection) -> Result<u64, DaemonError> {
    let Some(value) = read_meta(conn, ACTIVITY_FLOOR_KEY)? else {
        return Ok(0);
    };
    value
        .parse()
        .map_err(|_| DaemonError::Corrupt(format!("{ACTIVITY_FLOOR_KEY} {value:?} is no cursor")))
}

#[doc(hidden)]
pub fn event_scope(state: &DaemonState, change: &Change) -> EventScope {
    let (kind, id) = change_identity(change);
    let mut scope = EventScope {
        entities: vec![id.clone()],
        ..Default::default()
    };
    match change {
        Change::Agent(agent) => {
            scope.mission_id = agent_mission(state, &id);
            scope.thread_id = Some(agent.thread_id.clone());
            scope
                .entities
                .extend(lineage(state, agent.parent_id.as_deref()));
        }
        Change::Mission(mission) => {
            scope.mission_id = Some(id);
            if !mission.project_id.is_empty() {
                scope.project_id = Some(mission.project_id.clone());
            }
            scope.entities.push(mission.root_id.clone());
        }
        Change::Project(_) => {
            scope.project_id = Some(id);
        }
        Change::Wave(wave) => {
            scope.mission_id = agent_mission(state, &wave.parent_id);
            scope.entities.extend(lineage(state, Some(&wave.parent_id)));
        }
        Change::QueueItem(v1::QueueItem { thread_id, .. })
        | Change::TranscriptItem(v1::TranscriptItem { thread_id, .. }) => {
            let owner = thread_owner(state, thread_id);
            scope.mission_id = owner.as_deref().and_then(|a| agent_mission(state, a));
            scope.thread_id = Some(thread_id.clone());
            scope.entities.extend(owner);
        }
        Change::OwnerRequest(request) => {
            scope.mission_id = agent_mission(state, &request.source_id);
            scope.entities.push(request.source_id.clone());
        }
        Change::PlanNode(_) => {
            scope.mission_id = node_mission(state, &id);
            scope.node_id = Some(id);
        }
        Change::Finding(finding) => {
            scope.mission_id = node_mission(state, &finding.lane_id);
            scope.node_id = Some(finding.lane_id.clone());
            scope.entities.push(finding.lane_id.clone());
        }
        Change::Pin(pin) => {
            scope.mission_id = agent_mission(state, &pin.agent_id);
            scope.entities.push(pin.account_key.clone());
        }
        Change::RouteEvent(route) => {
            scope.mission_id = agent_mission(state, &route.agent_id);
            scope.entities.push(route.agent_id.clone());
        }
        Change::Edge(edge) => {
            scope.mission_id = node_mission(state, &edge.dependent_id)
                .or_else(|| node_mission(state, &edge.prerequisite_id));
            scope.node_id = Some(edge.dependent_id.clone());
            scope.entities.push(edge.dependent_id.clone());
            scope.entities.push(edge.prerequisite_id.clone());
        }
        Change::QuotaWindow(quota) => {
            scope.entities.push(quota.account_key.clone());
        }
        Change::ConnectionRoute(route) => {
            scope.entities.push(route.environment_id.clone());
        }
        Change::PullRequest(pr) => {
            if !pr.lane_id.is_empty() {
                scope.mission_id = node_mission(state, &pr.lane_id);
                scope.node_id = Some(pr.lane_id.clone());
                scope.entities.push(pr.lane_id.clone());
            }
        }
        Change::ScheduledTask(task) => {
            if !task.project_id.is_empty() {
                scope.project_id = Some(task.project_id.clone());
                scope.entities.push(task.project_id.clone());
            }
            if let Some(mid) = non_empty(&task.bound_mission_id) {
                scope.mission_id = Some(mid.to_owned());
                scope.entities.push(mid.to_owned());
            }
        }
        Change::Account(_) | Change::Environment(_) | Change::RecoveryBatch(_) => {}
        Change::Receipt(receipt) => {
            let mut scope = receipt_scope(receipt);
            if scope.project_id.is_none()
                && let Some(mission_id) = scope.mission_id.as_deref()
            {
                scope.project_id = mission_project(state, mission_id);
            }
            return scope;
        }
        Change::RecoveryLead(lead) => {
            scope.mission_id = agent_mission(state, &lead.lead_id);
            scope.entities.push(lead.lead_id.clone());
            scope.entities.push(lead.recovery_id.clone());
        }
        Change::Activity(row) => return activity_scope(row),
        Change::Deleted(r) | Change::Invalidated(r) if kind == v1::ActivityEvent::KIND => {
            // A row already gone leaves no audience, which only the owner passes.
            return state
                .get::<v1::ActivityEvent>(&r.id)
                .map(activity_scope)
                .unwrap_or_default();
        }
        Change::Deleted(_) | Change::Invalidated(_) if OWNER_KINDS.contains(&kind.as_str()) => {
            scope.audience = Some(v1::ActivityAudience::Owner as i32);
        }
        Change::Deleted(r) | Change::Invalidated(r) => match kind.as_str() {
            "projects" => scope.project_id = Some(r.id.clone()),
            "missions" => {
                scope.mission_id = Some(r.id.clone());
                scope.project_id = mission_project(state, &r.id);
            }
            "agents" => {
                scope.mission_id = agent_mission(state, &r.id);
                scope.thread_id = state
                    .get::<v1::Agent>(&r.id)
                    .map(|agent| agent.thread_id.clone());
            }
            "plan_nodes" | "design_gates" | NODE_PIPELINING_KIND => {
                scope.mission_id = node_mission(state, &r.id);
                scope.node_id = Some(r.id.clone());
            }
            "file_locks" => {
                if let Some(lock) = state.get::<v1::FileLock>(&r.id) {
                    scope.mission_id = node_mission(state, &lock.holder_lane_id);
                    scope.node_id = Some(lock.holder_lane_id.clone());
                }
            }
            "todos" => {
                if let Some(todo) = state.get::<v1::Todo>(&r.id) {
                    scope.mission_id = agent_mission(state, &todo.agent_id);
                    scope.entities.push(todo.agent_id.clone());
                }
            }
            "review_threads" => {
                if let Some(thread) = state.get::<v1::ReviewThread>(&r.id) {
                    scope.entities.push(thread.pr_id.clone());
                    if let Some(pr) = state.get::<v1::PullRequest>(&thread.pr_id)
                        && !pr.lane_id.is_empty()
                    {
                        scope.mission_id = node_mission(state, &pr.lane_id);
                        scope.node_id = Some(pr.lane_id.clone());
                    }
                }
            }
            "scheduled_tasks" => {
                if let Some(task) = state.get::<v1::ScheduledTask>(&r.id) {
                    if !task.project_id.is_empty() {
                        scope.project_id = Some(task.project_id.clone());
                        scope.entities.push(task.project_id.clone());
                    }
                    if let Some(mid) = non_empty(&task.bound_mission_id) {
                        scope.mission_id = Some(mid.to_owned());
                        scope.entities.push(mid.to_owned());
                    }
                }
            }
            _ => {}
        },
    }
    if scope.project_id.is_none()
        && let Some(mission_id) = scope.mission_id.as_deref()
    {
        scope.project_id = mission_project(state, mission_id);
    }
    scope.entities.retain(|entity| !entity.is_empty());
    scope.entities.dedup();
    scope
}

#[doc(hidden)]
pub fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.is_empty())
}
