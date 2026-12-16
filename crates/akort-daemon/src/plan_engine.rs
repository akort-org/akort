//! Plan DAG decisions: per-node revisions, file grants, typed review follow-ups, the triage and
//! landing gates, effect claims and atomic `plan_compact` with immutable archive tombstones.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;
use akort_proto::v1::{CheckStatus, IssueCode, PlanNodeKind};
use prost::Message;
use rusqlite::{OptionalExtension, params};

use crate::clock::ts;
use crate::error::{
    DaemonError, gate_blocked, invalid, issue, not_found, revision_conflict, unsupported,
};
use crate::mission::{
    bump, enum_field, expect_revision, meta, mission_of_agent, pause_phase, refresh_mission,
    required, revision, set_agent_state, target,
};
use crate::staging::{STAGED_BATCH_KIND, read_sealed};
use crate::state::{DaemonState, NodeMeta, agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx};

pub mod contracts;
mod grants;
pub mod review_gates;
pub mod scope;
pub mod verify;

use grants::unsettled_claims;
pub(crate) use grants::{grant_files, release_files};
use review_gates::prerequisite_blockers;
pub use review_gates::{
    blockers_for, context_window_for, family_of, lane_blockers, lane_gate, lane_gate_with_blockers,
    lane_pr, untriaged,
};
pub(crate) use review_gates::{
    land_lane, mark_done, review_submit, triage_finding, update_finding,
};
pub(crate) use verify::plan_verify_lane;

pub const MAX_GRANT_PATHS: usize = 512;
/// Cap on inline `CompactPlanRequest.selection`; larger selections go through a staged `selection_ref`.
pub const MAX_COMPACT_SELECTION: usize = 4096;

pub(super) fn node_target(
    meta_field: &Option<v1::CommandMeta>,
) -> Result<String, crate::error::Rejection> {
    required(target(meta_field)?.node_id.as_ref())
}

pub(super) fn live_node(tx: &Tx, node_id: &str) -> Result<v1::PlanNode, crate::error::Rejection> {
    tx.get::<v1::PlanNode>(node_id)
        .cloned()
        .ok_or_else(not_found)
}

pub(super) fn put_node(tx: &mut Tx, mut node: v1::PlanNode) -> u64 {
    node.revision += 1;
    let rev = node.revision;
    tx.put(node);
    rev
}

pub(crate) fn add_node(
    tx: &mut Tx,
    mission_id: &str,
    repo_id: &str,
    mut node: v1::PlanNode,
) -> Result<v1::PlanNode, crate::error::Rejection> {
    let _: PlanNodeKind = enum_field("node.kind", node.kind)?;
    if node.id.is_empty() || tx.get::<v1::PlanNode>(&node.id).is_some() {
        return Err(invalid());
    }
    if is_node_archived(tx.sql, &node.id)? {
        return Err(issue(IssueCode::RevisionConflict));
    }
    node.revision = 1;
    node.gate_ref = Some(tx.make_ref("lane_blockers", &node.id, 0));
    tx.internal().nodes.insert(
        node.id.clone(),
        NodeMeta {
            mission_id: mission_id.to_owned(),
            repo_id: repo_id.to_owned(),
            ..Default::default()
        },
    );
    tx.put(node.clone());
    Ok(node)
}

fn reaches(state: &DaemonState, from: &str, to: &str) -> Option<Vec<String>> {
    let mut next: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for edge in state.tables.edges.values() {
        next.entry(edge.prerequisite_id.as_str())
            .or_default()
            .push(edge.dependent_id.as_str());
    }
    let mut stack = vec![vec![from.to_owned()]];
    let mut seen = BTreeSet::new();
    while let Some(path) = stack.pop() {
        let last = path.last().cloned().unwrap_or_default();
        if last == to {
            return Some(path);
        }
        if !seen.insert(last.clone()) {
            continue;
        }
        for dependent in next.get(last.as_str()).into_iter().flatten() {
            let mut extended = path.clone();
            extended.push((*dependent).to_owned());
            stack.push(extended);
        }
    }
    None
}

/// Adds `prerequisite → dependent`, rejecting cycles with the offending path as the blocker ref.
pub(crate) fn add_edge(
    tx: &mut Tx,
    prerequisite: &str,
    dependent: &str,
    required_output: &str,
) -> Result<v1::Edge, crate::error::Rejection> {
    if prerequisite == dependent {
        return Err(invalid());
    }
    live_node(tx, prerequisite)?;
    live_node(tx, dependent)?;
    if let Some(path) = reaches(tx.state(), dependent, prerequisite) {
        let blockers = tx.make_ref("cycle", &path.join(">"), 0);
        return Err(invalid()
            .with_blockers(blockers)
            .with_count(path.len() as u64));
    }
    let id = format!("edge-{prerequisite}-{dependent}");
    let edge = v1::Edge {
        r#ref: Some(tx.make_ref("edges", &id, 1)),
        prerequisite_id: prerequisite.to_owned(),
        dependent_id: dependent.to_owned(),
        required_output: required_output.to_owned(),
    };
    tx.put(edge.clone());
    bump_structure(tx, prerequisite);
    bump_structure(tx, dependent);
    Ok(edge)
}

/// Records an edge-set change on `node_id`; a milestone boundary id has no live node and is skipped.
fn bump_structure(tx: &mut Tx, node_id: &str) {
    if let Some(mut node) = tx.get::<v1::PlanNode>(node_id).cloned() {
        node.structural_revision += 1;
        put_node(tx, node);
    }
}

pub(crate) fn edit_node(tx: &mut Tx, request: &v1::EditNodeRequest) -> Decision {
    let node_id = node_target(&request.meta)?;
    let mut node = live_node(tx, &node_id)?;
    expect_revision(&request.meta, node.revision)?;
    let patch = request.patch_ref.clone().ok_or_else(invalid)?;
    let structure = |n: &v1::PlanNode| {
        (
            n.owner.clone(),
            n.exclusive_resource.clone(),
            n.worktree_ref.clone(),
        )
    };
    let before = structure(&node);
    match patch.kind.as_str() {
        "owner" => node.owner = patch.id,
        "exclusive_resource" => {
            node.exclusive_resource = (!patch.id.is_empty()).then_some(patch.id);
        }
        "worktree" => node.worktree_ref = Some(patch),
        "review_round_override" => review_gates::apply_round_override(tx, &node_id, &patch)?,
        _ => return Err(unsupported()),
    }
    if structure(&node) != before {
        node.structural_revision += 1;
    }
    let result = Some(tx.make_ref("plan_nodes", &node_id, node.revision + 1));
    let rev = put_node(tx, node);
    Ok(Accepted::completed(rev, result))
}

/// Canonical repository-relative path; rejects absolute, parent-escaping or empty paths.
pub fn canonical_path(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A grant scope: a canonical file path, or a canonical directory keeping its trailing `/` marker.
pub fn canonical_scope(path: &str) -> Option<String> {
    let canonical = canonical_path(path)?;
    Some(if path.ends_with('/') {
        canonical + "/"
    } else {
        canonical
    })
}

pub(super) fn lock_key(repo_id: &str, path: &str) -> String {
    format!("{repo_id}:{path}")
}

pub(super) fn check_evidence_ref(
    tx: &Tx,
    evidence: Option<&v1::Ref>,
) -> Result<(), crate::error::Rejection> {
    let Some(ev) = evidence else {
        return Ok(());
    };
    if !ev.environment_id.is_empty() && ev.environment_id != tx.env {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if ev.id.is_empty() {
        return Ok(());
    }
    let Some(agent_mission) = crate::authz::canonical_agent_mission(tx.state(), tx.actor) else {
        return Ok(());
    };
    if ev.kind == STAGED_BATCH_KIND {
        let authorized = tx
            .internal_ref()
            .staged_bindings
            .get(&ev.id)
            .is_some_and(|b| b.principal_id == tx.actor && b.environment_id == tx.env);
        if !authorized {
            return Err(issue(IssueCode::PermissionDenied));
        }
        return Ok(());
    }
    let base_id = ev.id.split('/').next().unwrap_or(&ev.id);
    if let Some(artifact) = tx
        .get::<v1::Artifact>(&ev.id)
        .or_else(|| tx.get::<v1::Artifact>(base_id))
    {
        if !crate::authz::artifact_readable_by_mission(
            tx.state(),
            agent_mission,
            tx.actor,
            artifact,
        ) {
            return Err(issue(IssueCode::PermissionDenied));
        }
    } else if tx.get::<v1::Chunk>(&ev.id).is_some() {
        return Err(issue(IssueCode::PermissionDenied));
    }
    Ok(())
}

fn try_decode_preconditions(bytes: &[u8]) -> Option<Vec<v1::NodeRevisionPrecondition>> {
    let mut slice = bytes;
    let mut rows = Vec::new();
    while !slice.is_empty() {
        let row = v1::NodeRevisionPrecondition::decode_length_delimited(&mut slice).ok()?;
        if row.node_id.is_empty() || row.node_id.contains('\n') || row.node_id.contains('\r') {
            return None;
        }
        rows.push(row);
    }
    (!rows.is_empty()).then_some(rows)
}

pub(crate) fn decode_run_selection_bytes(
    bytes: &[u8],
) -> Result<(BTreeSet<String>, Option<Vec<v1::NodeRevisionPrecondition>>), crate::error::Rejection>
{
    if let Some(preconditions) = try_decode_preconditions(bytes) {
        let ids = preconditions
            .iter()
            .map(|item| item.node_id.clone())
            .collect();
        return Ok((ids, Some(preconditions)));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let ids = text
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect();
    Ok((ids, None))
}

fn decode_run_selection(
    tx: &Tx,
    mission_id: &str,
    selection_ref: &v1::Ref,
    consumer: &v1::Target,
) -> Result<BTreeSet<String>, crate::error::Rejection> {
    if selection_ref.kind == STAGED_BATCH_KIND {
        let bytes = read_sealed(tx, selection_ref, v1::StagePurpose::RunSelection, consumer)?;
        let (ids, preconditions) = decode_run_selection_bytes(&bytes)?;
        for id in &ids {
            if tx
                .internal_ref()
                .nodes
                .get(id)
                .is_some_and(|meta| !meta.mission_id.is_empty() && meta.mission_id != mission_id)
            {
                return Err(issue(IssueCode::PermissionDenied));
            }
        }
        if let Some(preconditions) = preconditions {
            for item in preconditions {
                if item.expected_revision != 0
                    && let Some(node) = tx.get::<v1::PlanNode>(&item.node_id)
                    && node.revision != item.expected_revision
                {
                    return Err(revision_conflict(node.revision).with_winner(tx.make_ref(
                        "plan_nodes",
                        &node.id,
                        node.revision,
                    )));
                }
            }
        }
        return Ok(ids);
    }
    if selection_ref.id.is_empty() {
        return Err(invalid());
    }
    if tx
        .internal_ref()
        .nodes
        .get(&selection_ref.id)
        .is_some_and(|meta| !meta.mission_id.is_empty() && meta.mission_id != mission_id)
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    Ok(BTreeSet::from([selection_ref.id.clone()]))
}

/// Whether `run_ready` would launch `node`: in `mission_id`, idle, owner not running, prerequisites done, contract outputs published.
pub fn node_launchable(state: &DaemonState, mission_id: &str, node: &v1::PlanNode) -> bool {
    let Some(node_meta) = state.internal.nodes.get(&node.id) else {
        return false;
    };
    if node_meta.mission_id != mission_id || node_meta.done || node_meta.running {
        return false;
    }
    let owner_running = !node.owner.is_empty()
        && state
            .get::<v1::Agent>(&node.owner)
            .is_some_and(|a| agent_state(a) == Some(v1::AgentState::Running));
    if owner_running {
        return false;
    }
    state
        .rows::<v1::Edge>()
        .values()
        .filter(|edge| edge.dependent_id == node.id)
        .all(|edge| {
            state
                .get::<v1::PlanNode>(&edge.prerequisite_id)
                .is_none_or(|_| {
                    state
                        .internal
                        .nodes
                        .get(&edge.prerequisite_id)
                        .is_some_and(|meta| meta.done)
                })
        })
        && contracts::required_outputs_met(state, &node.id)
        && crate::design::gate::design_gate_open(state, node, &[])
}

pub(crate) fn run_ready(tx: &mut Tx, request: &v1::RunReadyRequest) -> Decision {
    let consumer = target(&request.meta)?.clone();
    let mission_id = required(consumer.mission_id.as_ref())?;
    let mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    if mission.archived || pause_phase(&mission) != v1::PausePhase::Live {
        return Err(gate_blocked(
            tx.make_ref("mission_paused", &mission_id, revision(&mission.r#ref)),
            1,
        ));
    }
    let filter_ids = match &request.selection_ref {
        Some(selection_ref) => Some(decode_run_selection(
            tx,
            &mission_id,
            selection_ref,
            &consumer,
        )?),
        None => None,
    };
    let ready: Vec<v1::PlanNode> = tx
        .rows::<v1::PlanNode>()
        .values()
        .filter(|node| {
            filter_ids
                .as_ref()
                .is_none_or(|filter| filter.contains(&node.id))
                && node_launchable(tx.state(), &mission_id, node)
                && crate::design::gate::check_design_gate(tx, node, &[]).is_ok()
        })
        .cloned()
        .collect();
    let launched_count = ready.len() as u64;
    let mut woke_agent = false;
    for node in ready {
        let node_id = node.id.clone();
        let owner = node.owner.clone();
        tx.internal().nodes.entry(node_id).or_default().running = true;
        put_node(tx, node);
        if !owner.is_empty()
            && tx.get::<v1::Agent>(&owner).is_some_and(|a| {
                matches!(
                    agent_state(a),
                    Some(v1::AgentState::Queued | v1::AgentState::Waiting)
                )
            })
        {
            set_agent_state(tx, &owner, v1::AgentState::Running)?;
            woke_agent = true;
        }
    }
    if woke_agent {
        refresh_mission(tx, &mission_id);
    }
    let mission_ref = tx
        .get::<v1::Mission>(&mission_id)
        .and_then(|m| m.r#ref.clone())
        .or(mission.r#ref);
    Ok(Accepted::intent(launched_count, mission_ref))
}

pub struct AdoptRequest<'a> {
    pub agent_id: &'a str,
    pub node_id: &'a str,
    pub mission_id: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptEvidence {
    pub head_sha: String,
    pub dirty_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adoption {
    pub node_id: String,
    pub agent_id: String,
    pub adopted_at_sha: String,
    pub dirty_snapshot: Vec<String>,
}

/// Cap on dirty paths one adoption snapshots; a larger dirty tree fails closed.
pub const MAX_ADOPT_DIRTY_PATHS: usize = 4096;

/// The caller must be an active writer; an agent caller must coordinate the node within its own mission.
fn admit_adopter(
    tx: &Tx,
    actor: &crate::daemon::Actor,
    request: &AdoptRequest<'_>,
) -> Result<(), crate::error::Rejection> {
    use crate::authz;
    authz::verify_actor_active_in_tx(tx.sql, tx.state(), actor)
        .map_err(|_| issue(IssueCode::PermissionDenied))?;
    let scoped = match &actor.kind {
        authz::ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => {
            mission_id == request.mission_id
                && authz::coordinator_scopes_node(tx.state(), agent_id, mission_id, request.node_id)
        }
        authz::ActorKind::Owner | authz::ActorKind::Device => true,
    };
    if scoped {
        Ok(())
    } else {
        Err(issue(IssueCode::PermissionDenied))
    }
}

/// The node's adoption while its adopter still owns it; an `EditNode` reassignment voids it.
pub fn current_adoption<'a>(
    state: &'a DaemonState,
    node_id: &str,
) -> Option<&'a crate::state::NodeDesignAdoption> {
    let owner = &state.get::<v1::PlanNode>(node_id)?.owner;
    state
        .internal
        .node_design_adoption
        .get(node_id)
        .filter(|record| {
            record.adopted_at_sha.is_some() && record.adopted_by.as_ref() == Some(owner)
        })
}

/// An admitted retry of a recorded adoption; needs no workspace evidence, so it replays before git runs.
pub fn replay_adoption(
    tx: &Tx,
    actor: &crate::daemon::Actor,
    request: &AdoptRequest<'_>,
) -> Result<Option<Adoption>, crate::error::Rejection> {
    let node = live_node(tx, request.node_id)?;
    let in_mission = tx
        .internal_ref()
        .nodes
        .get(request.node_id)
        .is_some_and(|meta| meta.mission_id == request.mission_id);
    if !in_mission {
        return Err(not_found());
    }
    admit_adopter(tx, actor, request)?;
    let Some(record) = current_adoption(tx.state(), request.node_id) else {
        return Ok(None);
    };
    if node.owner != request.agent_id {
        return Err(revision_conflict(node.revision));
    }
    Ok(Some(Adoption {
        node_id: node.id,
        agent_id: node.owner,
        adopted_at_sha: record.adopted_at_sha.clone().unwrap_or_default(),
        dirty_snapshot: record.dirty_snapshot.clone(),
    }))
}

/// `AdoptAgent`: binds a running ad-hoc agent or depth-1 lead onto a PENDING/READY node in one tx.
pub fn adopt_agent(
    tx: &mut Tx,
    actor: &crate::daemon::Actor,
    request: &AdoptRequest<'_>,
    evidence: &AdoptEvidence,
) -> Result<Adoption, crate::error::Rejection> {
    if let Some(adoption) = replay_adoption(tx, actor, request)? {
        return Ok(adoption);
    }
    let mut node = live_node(tx, request.node_id)?;
    let node_meta = tx
        .internal_ref()
        .nodes
        .get(request.node_id)
        .cloned()
        .ok_or_else(not_found)?;
    let blocked = |tx: &Tx| gate_blocked(tx.make_ref("plan_nodes", &node.id, node.revision), 1);
    if node_meta.done || node_meta.running {
        return Err(blocked(tx));
    }
    adoptable_agent(tx.state(), request)?;
    let owner_busy = !node.owner.is_empty()
        && node.owner != request.agent_id
        && tx
            .get::<v1::Agent>(&node.owner)
            .is_some_and(|a| agent_state(a) == Some(v1::AgentState::Running));
    if owner_busy {
        return Err(revision_conflict(node.revision));
    }
    let dirty = adopt_dirty_paths(evidence)?;
    let scope = adopter_scope(tx.state(), request.agent_id, &dirty)?;
    if let Some(conflict) = adopt_lock_conflicts(tx, &node.id, &node_meta.repo_id, &scope) {
        return Err(conflict.with_guardrail(
            crate::error::GuardrailKind::FileLockConflictPrevented,
            &node_meta.mission_id,
            Some(&node.id),
        ));
    }
    crate::design::gate::check_design_gate(tx, &node, &scope)?;
    let dirty_snapshot = if workspace_shared(tx.state(), request.agent_id) {
        dirty
    } else {
        Vec::new()
    };
    node.owner = request.agent_id.to_owned();
    let node_id = node.id.clone();
    put_node(tx, node);
    let internal = tx.internal();
    internal.nodes.entry(node_id.clone()).or_default().running = true;
    let record = internal
        .node_design_adoption
        .entry(node_id.clone())
        .or_default();
    record.adopted_at_sha = Some(evidence.head_sha.clone());
    record.adopted_by = Some(request.agent_id.to_owned());
    record.dirty_snapshot = dirty_snapshot.clone();
    Ok(Adoption {
        node_id,
        agent_id: request.agent_id.to_owned(),
        adopted_at_sha: evidence.head_sha.clone(),
        dirty_snapshot,
    })
}

/// The adopter's write scope: dirty paths plus its declared `owned_files`, clean or not.
fn adopter_scope(
    state: &DaemonState,
    agent_id: &str,
    dirty: &[String],
) -> Result<Vec<String>, crate::error::Rejection> {
    let declared = state
        .internal
        .agents
        .get(agent_id)
        .map(|meta| meta.owned_files.as_slice())
        .unwrap_or_default();
    let mut scope: BTreeSet<String> = dirty.iter().cloned().collect();
    for path in declared {
        scope.insert(canonical_path(path).ok_or_else(invalid)?);
    }
    Ok(scope.into_iter().collect())
}

/// A running, in-mission agent that is not a coordinator; a lead must sit directly under the root.
fn adoptable_agent(
    state: &DaemonState,
    request: &AdoptRequest<'_>,
) -> Result<(), crate::error::Rejection> {
    use crate::authz::CanonicalRole;
    let agent = state
        .get::<v1::Agent>(request.agent_id)
        .ok_or_else(not_found)?;
    if mission_of_agent(state, request.agent_id).as_deref() != Some(request.mission_id) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let depth_one = agent
        .parent_id
        .as_deref()
        .and_then(|parent| state.get::<v1::Agent>(parent))
        .is_some_and(|parent| parent.parent_id.is_none());
    let eligible = match CanonicalRole::parse(&agent.role_key) {
        Some(CanonicalRole::Root | CanonicalRole::SubCoordinator) => false,
        Some(CanonicalRole::Lead) => depth_one,
        _ => true,
    };
    if !eligible {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if agent_state(agent) != Some(v1::AgentState::Running) {
        return Err(issue(IssueCode::GateBlocked));
    }
    Ok(())
}

fn adopt_dirty_paths(evidence: &AdoptEvidence) -> Result<Vec<String>, crate::error::Rejection> {
    let sha_ok = akort_proto::validate_git_sha("head_sha", &evidence.head_sha).is_ok();
    if !sha_ok || evidence.dirty_paths.len() > MAX_ADOPT_DIRTY_PATHS {
        return Err(invalid());
    }
    let paths: BTreeSet<String> = evidence
        .dirty_paths
        .iter()
        .map(|path| canonical_path(path).ok_or_else(invalid))
        .collect::<Result<_, _>>()?;
    Ok(paths.into_iter().collect())
}

/// A lock held by another lane over the node's own paths or the adopter's scope.
fn adopt_lock_conflicts(
    tx: &Tx,
    node_id: &str,
    repo_id: &str,
    scope: &[String],
) -> Option<crate::error::Rejection> {
    let locks = tx.rows::<v1::FileLock>();
    let own: Vec<&str> = locks
        .values()
        .filter(|lock| lock.holder_lane_id == node_id)
        .map(|lock| lock.canonical_path.as_str())
        .collect();
    let conflicts: Vec<&v1::FileLock> = locks
        .values()
        .filter(|lock| lock.repo_id == repo_id && lock.holder_lane_id != node_id)
        .filter(|lock| {
            own.iter()
                .copied()
                .chain(scope.iter().map(String::as_str))
                .any(|path| grants::paths_overlap(path, &lock.canonical_path))
        })
        .collect();
    let first = conflicts.first()?;
    Some(
        issue(IssueCode::GateBlocked)
            .with_winner(first.r#ref.clone().unwrap_or_default())
            .with_count(conflicts.len() as u64),
    )
}

/// Shared unless the agent's workspace is resolvable and no other live agent resolves to it.
fn workspace_shared(state: &DaemonState, agent_id: &str) -> bool {
    use crate::harness::workspace::agent_workspace_id;
    let Some(workspace) = agent_workspace_id(state, agent_id) else {
        return true;
    };
    state.rows::<v1::Agent>().iter().any(|(id, agent)| {
        id != agent_id
            && !matches!(
                agent_state(agent),
                Some(v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped)
            )
            && agent_workspace_id(state, id).as_deref() == Some(workspace.as_str())
    })
}

/// Reads HEAD and every dirty path of `worktree` through contained git (timeout, capped output, no fsmonitor); never inside a tx.
pub async fn read_adopt_evidence(
    sandbox: &crate::mesh::git::GitSandbox,
    worktree: &std::path::Path,
    scratch: &std::path::Path,
    ro_dir: &std::path::Path,
) -> Result<AdoptEvidence, crate::error::Rejection> {
    let worktree = std::fs::canonicalize(worktree).map_err(|_| unsupported())?;
    let (git, _) = crate::mesh::bundle::user_worktree_git(sandbox, &worktree, scratch, ro_dir)
        .map_err(|_| unsupported())?;
    let run = |args: &'static [&'static str]| {
        let git = &git;
        async move {
            match git.run(args).await {
                Ok(output) if output.success() => Ok(output.stdout),
                _ => Err(unsupported()),
            }
        }
    };
    let head = run(&["rev-parse", "--verify", "HEAD"]).await?;
    let status = run(&[
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
    ])
    .await?;
    let head = std::str::from_utf8(&head)
        .map_err(|_| unsupported())?
        .trim();
    Ok(AdoptEvidence {
        head_sha: head.to_owned(),
        dirty_paths: parse_adopt_status(&status)?,
    })
}

/// Paths from `git status --porcelain=v1 -z`; a rename or copy contributes both its source and destination.
pub fn parse_adopt_status(status: &[u8]) -> Result<Vec<String>, crate::error::Rejection> {
    let utf8 = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| unsupported())
    };
    let mut dirty = BTreeSet::new();
    let mut entries = status.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            return Err(unsupported());
        }
        dirty.insert(utf8(&entry[3..])?);
        if matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C') {
            dirty.insert(utf8(entries.next().ok_or_else(unsupported)?)?);
        }
        if dirty.len() > MAX_ADOPT_DIRTY_PATHS {
            return Err(invalid());
        }
    }
    Ok(dirty.into_iter().collect())
}

pub(crate) fn retry_landing(tx: &mut Tx, request: &v1::RetryLandingRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let stage_ref = request.stage_receipt.clone().ok_or_else(invalid)?;
    let mut stage = tx
        .get::<v1::LandingStage>(&stage_ref.id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != stage.lane_id)
    {
        return Err(invalid());
    }
    if tgt
        .entity_id
        .as_deref()
        .is_some_and(|eid| !eid.is_empty() && eid != stage_ref.id && eid != stage.lane_id)
    {
        return Err(invalid());
    }
    let state = stage
        .state
        .and_then(|raw| v1::LandingStageState::try_from(raw).ok());
    if !matches!(
        state,
        Some(v1::LandingStageState::Failed | v1::LandingStageState::Ambiguous)
    ) {
        return Err(issue(IssueCode::GateBlocked));
    }
    stage.state = Some(v1::LandingStageState::Pending as i32);
    let rev = bump(&mut stage.r#ref);
    tx.enqueue(
        format!("{}#retry{rev}", stage_ref.id),
        "retry_landing",
        ("plan_nodes", &stage.lane_id),
        Vec::new(),
    );
    let result = stage.r#ref.clone();
    tx.put(stage);
    Ok(Accepted::intent(rev, result))
}

pub(crate) fn link_pr(tx: &mut Tx, request: &v1::LinkPrRequest) -> Decision {
    let lane_id = node_target(&request.meta)?;
    live_node(tx, &lane_id)?;
    if request.repo_id.is_empty() || request.number == 0 {
        return Err(invalid());
    }
    let id = format!("pr-{}-{}", request.repo_id, request.number);
    if let Some(existing) = tx.get::<v1::PullRequest>(&id)
        && existing.lane_id != lane_id
    {
        return Err(crate::error::conflict_with(
            IssueCode::RevisionConflict,
            existing.r#ref.clone().unwrap_or_default(),
        ));
    }
    let mut pr = tx
        .get::<v1::PullRequest>(&id)
        .cloned()
        .unwrap_or_else(|| v1::PullRequest {
            r#ref: Some(tx.make_ref("prs", &id, 0)),
            forge_key: "github".to_owned(),
            repo_id: request.repo_id.clone(),
            number: request.number,
            lane_id: lane_id.clone(),
            queue_state: Some(v1::MergeQueueState::NotQueued as i32),
            ..Default::default()
        });
    pr.gate_ref = Some(tx.make_ref("lane_blockers", &lane_id, 0));
    let rev = bump(&mut pr.r#ref);
    let result = pr.r#ref.clone();
    tx.put(pr);
    Ok(Accepted::completed(rev, result))
}

pub(crate) fn watch_pr(tx: &mut Tx, request: &v1::WatchPrRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let pr_id = required(tgt.entity_id.as_ref())?;
    let mut pr = tx
        .get::<v1::PullRequest>(&pr_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != pr.lane_id)
    {
        return Err(invalid());
    }
    pr.watched = request.enabled;
    let rev = bump(&mut pr.r#ref);
    let result = pr.r#ref.clone();
    tx.put(pr);
    let any_watched = tx.rows::<v1::PullRequest>().values().any(|p| p.watched);
    if let Some(mut watcher) = tx.get::<v1::Watcher>("watcher-prs").cloned()
        && watcher.enabled != any_watched
    {
        let internal = tx.internal();
        internal.removed_watcher_missions.remove("watcher-prs");
        internal.removed_watcher_targets.remove("watcher-prs");
        watcher.enabled = any_watched;
        let agent_id = watcher.root_id.clone();
        bump(&mut watcher.r#ref);
        tx.put(watcher);
        let next_state = if any_watched {
            v1::AgentState::Waiting
        } else {
            v1::AgentState::Stopped
        };
        set_agent_state(tx, &agent_id, next_state)?;
        if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    Ok(Accepted::completed(rev, result))
}

pub(crate) fn approve_pr(tx: &mut Tx, request: &v1::ApprovePrRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let pr_id = required(tgt.entity_id.as_ref())?;
    let mut pr = tx
        .get::<v1::PullRequest>(&pr_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != pr.lane_id)
    {
        return Err(invalid());
    }
    if request.head_sha.is_empty() {
        return Err(invalid());
    }
    if request.head_sha != pr.head_sha {
        return Err(revision_conflict(revision(&pr.r#ref))
            .with_winner(pr.r#ref.clone().unwrap_or_default()));
    }
    pr.approved_head_sha = Some(request.head_sha.clone());
    let rev = bump(&mut pr.r#ref);
    let result = pr.r#ref.clone();
    tx.put(pr);
    Ok(Accepted::completed(rev, result))
}

fn resolve_review_thread_and_pr(
    tx: &Tx,
    thread_id: &str,
    tgt: &v1::Target,
) -> Result<(v1::ReviewThread, v1::PullRequest), crate::error::Rejection> {
    if thread_id.is_empty() {
        return Err(invalid());
    }
    let thread = tx
        .get::<v1::ReviewThread>(thread_id)
        .cloned()
        .ok_or_else(not_found)?;
    let pr = tx
        .get::<v1::PullRequest>(&thread.pr_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .entity_id
        .as_deref()
        .is_some_and(|eid| !eid.is_empty() && eid != thread_id && eid != thread.pr_id)
    {
        return Err(invalid());
    }
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != pr.lane_id)
    {
        return Err(invalid());
    }
    if let Some(target_mission) = tgt.mission_id.as_deref().filter(|m| !m.is_empty()) {
        let pr_mission = tx
            .internal_ref()
            .nodes
            .get(&pr.lane_id)
            .map(|m| m.mission_id.as_str())
            .filter(|m| !m.is_empty());
        if pr_mission != Some(target_mission) {
            return Err(invalid());
        }
    }
    Ok((thread, pr))
}

pub(crate) fn reply(tx: &mut Tx, request: &v1::ReplyRequest) -> Decision {
    let consumer = target(&request.meta)?.clone();
    let msg_ref = request.message_ref.as_ref().ok_or_else(invalid)?;
    if msg_ref.id.is_empty() {
        return Err(invalid());
    }
    if msg_ref.kind == STAGED_BATCH_KIND {
        read_sealed(tx, msg_ref, v1::StagePurpose::MessageBody, &consumer)?;
    }
    let (mut thread, pr) = resolve_review_thread_and_pr(tx, &request.thread_id, &consumer)?;
    if request.head_sha != pr.head_sha {
        return Err(issue(IssueCode::StaleTurn));
    }
    thread.comment_count += 1;
    let rev = bump(&mut thread.r#ref);
    let result = thread.r#ref.clone();
    tx.put(thread);
    Ok(Accepted::completed(rev, result))
}

pub(crate) fn resolve_thread(tx: &mut Tx, request: &v1::ResolveThreadRequest) -> Decision {
    let consumer = target(&request.meta)?;
    let (mut thread, mut pr) = resolve_review_thread_and_pr(tx, &request.thread_id, consumer)?;
    let was_resolved = thread.resolved;
    thread.resolved = request.resolved;
    let rev = bump(&mut thread.r#ref);
    let result = thread.r#ref.clone();
    tx.put(thread);
    if was_resolved != request.resolved {
        pr.unresolved_count = if request.resolved {
            pr.unresolved_count.saturating_sub(1)
        } else {
            pr.unresolved_count + 1
        };
        bump(&mut pr.r#ref);
        tx.put(pr);
    }
    Ok(Accepted::completed(rev, result))
}

/// Forge observation of a check result on a PR head.
pub(crate) fn observe_check(
    tx: &mut Tx,
    pr_id: &str,
    name: &str,
    head_sha: &str,
    status: CheckStatus,
) -> Result<(), crate::error::Rejection> {
    tx.get::<v1::PullRequest>(pr_id).ok_or_else(not_found)?;
    let id = format!("check-{pr_id}-{name}");
    let mut check = tx
        .get::<v1::PrCheck>(&id)
        .cloned()
        .unwrap_or_else(|| v1::PrCheck {
            r#ref: Some(tx.make_ref("pr_checks", &id, 0)),
            pr_id: pr_id.to_owned(),
            name: name.to_owned(),
            ..Default::default()
        });
    check.status = Some(status as i32);
    check.head_sha = head_sha.to_owned();
    check.completed_at = matches!(
        status,
        CheckStatus::Success | CheckStatus::Failure | CheckStatus::Skipped | CheckStatus::Cancelled
    )
    .then(|| ts(tx.now));
    bump(&mut check.r#ref);
    tx.put(check);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    Settled,
    Duplicate,
    /// Recorded against an archived node: no reopen, no new effect, no wake.
    ArchivedObservation {
        conflicting: bool,
    },
    AlreadyObserved,
}

pub(crate) fn is_node_archived(
    sql: &rusqlite::Connection,
    node_id: &str,
) -> Result<bool, crate::error::Rejection> {
    sql.query_row(
        "SELECT 1 FROM archived_plan_nodes WHERE node_id = ?1 LIMIT 1",
        params![node_id],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
    .map_err(|_| issue(IssueCode::Unsupported))
}

fn is_archived(
    sql: &rusqlite::Connection,
    mission_id: &str,
    node_id: &str,
) -> Result<bool, crate::error::Rejection> {
    sql.query_row(
        "SELECT 1 FROM archived_plan_nodes WHERE mission_id = ?1 AND node_id = ?2",
        params![mission_id, node_id],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
    .map_err(|_| issue(IssueCode::Unsupported))
}

/// Boot: binds landing intents written before outbox targets existed to their lane.
pub(crate) fn backfill_outbox_targets(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    let untargeted: Vec<(String, String)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, kind FROM outbox WHERE target_id = '' AND kind IN ('land_lane', 'retry_landing')",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|_| issue(IssueCode::Unsupported))?;
        rows.collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    for (key, kind) in untargeted {
        let stage_prefix = match kind.as_str() {
            "land_lane" => format!("{key}:"),
            _ => key.split("#retry").next().unwrap_or_default().to_owned(),
        };
        let lane = tx
            .rows::<v1::LandingStage>()
            .range(stage_prefix.clone()..)
            .take_while(|(id, _)| id.starts_with(&stage_prefix))
            .map(|(_, stage)| stage.lane_id.clone())
            .next()
            .ok_or_else(not_found)?;
        tx.sql
            .execute(
                "UPDATE outbox SET target_kind = 'plan_nodes', target_id = ?2 WHERE intent_key = ?1",
                params![key, lane],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
    }
    Ok(())
}

/// Every unfinished outbox intent (verify, land, retry, effect, ...) targeting one of the nodes.
fn pending_lane_intents(
    sql: &rusqlite::Connection,
    node_ids: &[String],
) -> Result<u64, crate::error::Rejection> {
    let mut stmt = sql
        .prepare_cached(
            "SELECT COUNT(*) FROM outbox WHERE target_kind = 'plan_nodes' AND target_id = ?1 AND state != 'done'",
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let mut count = 0u64;
    for node_id in node_ids {
        let found: i64 = stmt
            .query_row(params![node_id], |row| row.get(0))
            .map_err(|_| issue(IssueCode::Unsupported))?;
        count += found as u64;
    }
    Ok(count)
}

/// Claims an effect against a live node; a claim racing after the node was folded fails.
pub(crate) fn claim_effect(
    tx: &mut Tx,
    effect_key: &str,
    node_id: &str,
) -> Result<u64, crate::error::Rejection> {
    let existing: Option<(i64, String)> = tx
        .sql
        .query_row(
            "SELECT claim_generation, state FROM effect_ledger WHERE effect_key = ?1",
            params![effect_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if let Some((generation, _)) = existing {
        return Ok(generation as u64);
    }
    if tx.get::<v1::PlanNode>(node_id).is_none() {
        return Err(issue(IssueCode::GateBlocked));
    }
    let mission_id = tx
        .internal_ref()
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.clone())
        .unwrap_or_default();
    tx.sql
        .execute(
            "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor)
             VALUES (?1, ?2, 'plan_nodes', ?3, 1, 'claimed', ?4)",
            params![effect_key, mission_id, node_id, tx.next_cursor as i64],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.enqueue(
        effect_key.to_owned(),
        "effect",
        ("plan_nodes", node_id),
        Vec::new(),
    );
    Ok(1)
}

/// Settles by effect key and original node ID before any live-node validation.
pub(crate) fn settle_effect(
    tx: &mut Tx,
    effect_key: &str,
    observation_id: &str,
    outcome: &str,
) -> Result<SettleOutcome, crate::error::Rejection> {
    let row: Option<(String, String, String, Option<String>)> = tx
        .sql
        .query_row(
            "SELECT mission_id, target_id, state, outcome FROM effect_ledger WHERE effect_key = ?1",
            params![effect_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let (mission_id, node_id, state, terminal) = row.ok_or_else(not_found)?;
    let seen: bool = tx
        .sql
        .query_row(
            "SELECT 1 FROM effect_observations WHERE effect_key = ?1 AND observation_id = ?2",
            params![effect_key, observation_id],
            |_| Ok(()),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?
        .is_some();
    if seen {
        return Ok(SettleOutcome::AlreadyObserved);
    }
    let archived = is_archived(tx.sql, &mission_id, &node_id)?;
    let conflicting = terminal.as_deref().is_some_and(|t| t != outcome);
    tx.sql
        .execute(
            "INSERT INTO effect_observations (effect_key, observation_id, outcome, archived, conflicting, observed_cursor) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![effect_key, observation_id, outcome, archived, conflicting, tx.next_cursor as i64],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if archived {
        return Ok(SettleOutcome::ArchivedObservation { conflicting });
    }
    if state == "settled" {
        return Ok(SettleOutcome::Duplicate);
    }
    tx.sql
        .execute(
            "UPDATE effect_ledger SET state = 'settled', outcome = ?2, settled_observation_id = ?3, settled_cursor = ?4 WHERE effect_key = ?1",
            params![effect_key, outcome, observation_id, tx.next_cursor as i64],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1",
            params![effect_key],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(SettleOutcome::Settled)
}

pub(crate) fn compact_plan(tx: &mut Tx, request: &v1::CompactPlanRequest) -> Decision {
    let meta = meta(&request.meta)?;
    if request.milestone_id.is_empty() {
        return Err(invalid());
    }
    if let Some(entity) = meta.target.as_ref().and_then(|t| t.entity_id.as_ref())
        && !entity.is_empty()
        && entity != &request.milestone_id
    {
        return Err(invalid());
    }
    let selection = match (request.selection.is_empty(), &request.selection_ref) {
        (false, None) if request.selection.len() <= MAX_COMPACT_SELECTION => {
            request.selection.clone()
        }
        (true, Some(selection_ref)) => {
            let consumer = meta.target.clone().ok_or_else(invalid)?;
            crate::staging::read_rows::<v1::NodeRevisionPrecondition>(
                tx,
                selection_ref,
                v1::StagePurpose::PlanCompactSelection,
                &consumer,
            )?
        }
        _ => return Err(invalid()),
    };
    if selection.is_empty() {
        return Err(invalid());
    }
    if tx
        .get::<v1::MilestoneSummary>(&request.milestone_id)
        .is_some()
    {
        return Err(issue(IssueCode::RevisionConflict));
    }

    let mut selected: Vec<v1::PlanNode> = Vec::with_capacity(selection.len());
    let mut ids = BTreeSet::new();
    let mut mission_id: Option<String> = None;
    for precondition in &selection {
        if precondition.node_id.is_empty()
            || precondition.expected_revision == 0
            || !ids.insert(precondition.node_id.clone())
        {
            return Err(invalid());
        }
        let node = live_node(tx, &precondition.node_id)?;
        if node.revision != precondition.expected_revision {
            return Err(revision_conflict(node.revision).with_winner(tx.make_ref(
                "plan_nodes",
                &node.id,
                node.revision,
            )));
        }
        let node_meta = tx
            .internal_ref()
            .nodes
            .get(&node.id)
            .cloned()
            .unwrap_or_default();
        if !node_meta.done {
            return Err(gate_blocked(
                tx.make_ref("plan_nodes", &node.id, node.revision),
                1,
            ));
        }
        if matches!(
            node_meta.attestation.as_ref(),
            Some(att) if att.passed != Some(true)
        ) {
            return Err(gate_blocked(
                tx.make_ref("attestations", &node.id, node.revision),
                1,
            ));
        }
        if node_meta.mission_id.is_empty() {
            return Err(invalid());
        }
        if let Some(target_mission) = meta
            .target
            .as_ref()
            .and_then(|t| t.mission_id.as_deref())
            .filter(|m| !m.is_empty())
            && target_mission != node_meta.mission_id
        {
            return Err(invalid());
        }
        match &mission_id {
            None => mission_id = Some(node_meta.mission_id.clone()),
            Some(existing) if *existing != node_meta.mission_id => return Err(invalid()),
            Some(_) => {}
        }
        let untriaged_count = untriaged(tx.state(), &node.id).len() as u64;
        if untriaged_count > 0 {
            return Err(gate_blocked(
                tx.make_ref("lane_triage", &node.id, 0),
                untriaged_count,
            ));
        }
        let blockers = prerequisite_blockers(tx.state(), tx.env, &node.id).len() as u64
            + review_gates::blocking_findings(tx.state(), &node.id).len() as u64;
        if blockers > 0 {
            return Err(gate_blocked(
                tx.make_ref("lane_blockers", &node.id, node.revision),
                blockers,
            ));
        }
        selected.push(node);
    }
    let mission_id = mission_id.unwrap_or_default();
    let id_list: Vec<String> = ids.iter().cloned().collect();

    // file_locks: no active ownership grant held by a selected node.
    let grants = tx
        .rows::<v1::FileLock>()
        .values()
        .filter(|lock| ids.contains(&lock.holder_lane_id))
        .count() as u64;
    if grants > 0 {
        return Err(gate_blocked(
            tx.make_ref("file_locks", &request.milestone_id, 0),
            grants,
        ));
    }
    // leases: no live runtime lease or queued waiter held by a selected node.
    let leases = tx
        .rows::<v1::Lease>()
        .values()
        .filter(|lease| ids.contains(&lease.holder_id))
        .count() as u64
        + tx.rows::<v1::Waiter>()
            .values()
            .filter(|waiter| ids.contains(&waiter.holder_id))
            .count() as u64;
    if leases > 0 {
        return Err(gate_blocked(
            tx.make_ref("leases", &request.milestone_id, 0),
            leases,
        ));
    }
    // effect_ledger: no pending or unsettled claim targeting a selected node.
    let claims = unsettled_claims(tx.sql, &id_list)?;
    if claims > 0 {
        return Err(gate_blocked(
            tx.make_ref("effect_ledger", &request.milestone_id, 0),
            claims,
        ));
    }

    let pending_effects = pending_lane_intents(tx.sql, &id_list)?;
    if pending_effects > 0 {
        return Err(gate_blocked(
            tx.make_ref("outbox", &request.milestone_id, 0),
            pending_effects,
        ));
    }

    let archived_cursor = tx.next_cursor as i64;
    for (ordinal, node) in selected.iter().enumerate() {
        let archived = v1::ArchivedNode {
            r#ref: Some(tx.make_ref("archived_plan_nodes", &node.id, node.revision)),
            milestone_id: request.milestone_id.clone(),
            node_id: node.id.clone(),
            range_ordinal: ordinal as u64,
            final_revision: node.revision,
            kind: node.kind,
            reviewed_sha: node.reviewed_sha.clone().unwrap_or_default(),
            evidence_ref: node.gate_ref.clone(),
        };
        tx.sql
            .execute(
                "INSERT INTO archived_plan_nodes (mission_id, node_id, milestone_id, range_ordinal, final_revision, body, archived_cursor)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    mission_id,
                    node.id,
                    request.milestone_id,
                    ordinal as i64,
                    node.revision as i64,
                    archived.encode_to_vec(),
                    archived_cursor
                ],
            )
            .map_err(|_| issue(IssueCode::RevisionConflict))?;
    }
    let edges: Vec<v1::Edge> = tx.rows::<v1::Edge>().values().cloned().collect();
    let mut live_blockers = 0u64;
    for mut edge in edges {
        let from_inside = ids.contains(&edge.prerequisite_id);
        let to_inside = ids.contains(&edge.dependent_id);
        let key = ref_id(&edge.r#ref);
        match (from_inside, to_inside) {
            (true, true) => {
                tx.remove::<v1::Edge>(&key);
            }
            (true, false) => {
                let survivor = edge.dependent_id.clone();
                edge.prerequisite_id = request.milestone_id.clone();
                bump(&mut edge.r#ref);
                tx.put(edge);
                bump_structure(tx, &survivor);
            }
            (false, true) => {
                let survivor = edge.prerequisite_id.clone();
                edge.dependent_id = request.milestone_id.clone();
                bump(&mut edge.r#ref);
                tx.put(edge);
                bump_structure(tx, &survivor);
                live_blockers += 1;
            }
            (false, false) => {}
        }
    }
    for node in &selected {
        tx.remove::<v1::PlanNode>(&node.id);
        tx.internal().nodes.remove(&node.id);
        tx.internal().node_design_adoption.remove(&node.id);
    }
    let milestone = v1::MilestoneSummary {
        r#ref: Some(tx.make_ref("milestones", &request.milestone_id, 1)),
        title: request.milestone_id.clone(),
        boundary_node_id: request.milestone_id.clone(),
        archived_count: selected.len() as u64,
        live_blocker_count: live_blockers,
        evidence_ref: Some(tx.make_ref("archived_plan_nodes", &request.milestone_id, 0)),
        compacted_at: Some(ts(tx.now)),
    };
    let result = milestone.r#ref.clone();
    tx.put(milestone);
    Ok(Accepted::completed(1, result))
}

pub fn read_milestone_range(
    conn: &rusqlite::Connection,
    milestone_id: &str,
    from: u64,
    to: u64,
) -> Result<Vec<v1::ArchivedNode>, DaemonError> {
    let mut stmt = conn.prepare(
        "SELECT body FROM archived_plan_nodes WHERE milestone_id = ?1 AND range_ordinal >= ?2 AND range_ordinal <= ?3 ORDER BY range_ordinal",
    )?;
    let upper = if to == 0 { i64::MAX } else { to as i64 };
    let mut rows = stmt.query(params![milestone_id, from as i64, upper])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let body: Vec<u8> = row.get(0)?;
        out.push(v1::ArchivedNode::decode(body.as_slice())?);
    }
    Ok(out)
}

#[cfg(all(test, target_os = "linux"))]
mod adopt_evidence_tests {
    use std::process::Command;
    use std::sync::Arc;

    use crate::containment::ContainmentPolicy;
    use crate::mesh::MeshRuntime;
    use crate::mesh::clock::SystemBootClock;
    use crate::mesh::git::GitSandbox;
    use crate::mesh::lane_process;

    fn host_git(repo: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(repo)
            .args(args)
            .output()
            .expect("host git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn adopt_evidence_runs_contained_git_and_keeps_both_rename_paths() {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = std::path::PathBuf::from(format!("/tmp/akad-{}", &id[id.len() - 8..]));
        for dir in ["state", "data/ro", "data/repo", "data/scratch"] {
            std::fs::create_dir_all(root.join(dir)).expect("dir");
        }
        let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
        let sandbox = GitSandbox::new(
            ContainmentPolicy::new(),
            &root.join("state"),
            lane_process::test_launcher(&runtime),
            runtime.clock().clone(),
        )
        .expect("sandbox");
        let repo = root.join("data/repo");
        host_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("Map.tsx"), "ui\n").expect("tsx");
        host_git(&repo, &["add", "-A"]);
        host_git(&repo, &["commit", "-q", "-m", "one"]);
        let head = host_git(&repo, &["rev-parse", "HEAD"]);
        host_git(&repo, &["mv", "Map.tsx", "Map.txt"]);
        std::fs::write(repo.join("new file.txt"), "x").expect("untracked");
        let read = |worktree: std::path::PathBuf| {
            let (sandbox, root) = (sandbox.clone(), root.clone());
            async move {
                super::read_adopt_evidence(
                    &sandbox,
                    &worktree,
                    &root.join("data/scratch"),
                    &root.join("data/ro"),
                )
                .await
            }
        };
        let evidence = read(repo.clone()).await.expect("evidence");
        assert_eq!(evidence.head_sha, head);
        assert_eq!(
            evidence.dirty_paths,
            ["Map.tsx", "Map.txt", "new file.txt"].map(String::from)
        );
        assert!(read(repo.join("missing")).await.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
