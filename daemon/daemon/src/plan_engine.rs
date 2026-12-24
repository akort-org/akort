//! Plan DAG decisions: per-node revisions, file grants, typed review follow-ups, the triage and
//! landing gates, effect claims and atomic `plan_compact` with immutable archive tombstones.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;
use akort_proto::v1::{IssueCode, PlanNodeKind};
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

pub mod commit_dag;
pub mod contracts;
pub(crate) mod grants;
pub mod pipelining;
pub(crate) mod pr_order;
pub mod review_gates;
pub mod scope;
pub mod shape;
pub mod verify;

use grants::unsettled_claims;
pub(crate) use grants::{grant_files, release_files};
use pipelining::launch::LaunchKind;
use review_gates::prerequisite_blockers;
pub use review_gates::{
    blockers_for, context_window_for, family_of, lane_blockers, lane_gate, lane_gate_with_blockers,
    lane_pr, untriaged,
};
pub(crate) use review_gates::{
    land_lane, mark_done, mark_done_admitted, review_submit, triage_finding, update_finding,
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

pub(crate) fn edge_storage_key(prerequisite: &str, dependent: &str) -> String {
    format!("edge-{}:{prerequisite}-{dependent}", prerequisite.len())
}

pub(crate) fn allocate_edge_storage_key(
    edges: &crate::state::IndexedEdgeTable,
    pending_keys: &BTreeSet<String>,
    prerequisite: &str,
    dependent: &str,
) -> String {
    let base = edge_storage_key(prerequisite, dependent);
    if !edges.contains_key(&base) && !pending_keys.contains(&base) {
        return base;
    }
    let mut n = 1u64;
    loop {
        let candidate = format!("{base}~{n}");
        if !edges.contains_key(&candidate) && !pending_keys.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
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
    let existing = tx
        .state()
        .tables
        .edges
        .incident_edge_ids(prerequisite)
        .find_map(|ek| {
            let edge = tx.state().tables.edges.get(ek)?;
            (edge.prerequisite_id == prerequisite && edge.dependent_id == dependent)
                .then(|| (ek.to_owned(), edge.required_output.clone()))
        });
    let (id, effective_required_output) = if let Some((id, existing_req)) = existing {
        let req =
            if existing_req.starts_with("contract:") && !required_output.starts_with("contract:") {
                existing_req
            } else {
                required_output.to_owned()
            };
        (id, req)
    } else {
        let pending = BTreeSet::new();
        (
            allocate_edge_storage_key(&tx.state().tables.edges, &pending, prerequisite, dependent),
            required_output.to_owned(),
        )
    };
    let edge = v1::Edge {
        r#ref: Some(tx.make_ref("edges", &id, 1)),
        prerequisite_id: prerequisite.to_owned(),
        dependent_id: dependent.to_owned(),
        required_output: effective_required_output,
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
    let owner_or_worktree_changed = node.owner != before.0 || node.worktree_ref != before.2;
    let ends_adoption =
        owner_or_worktree_changed && verify::enforced_baseline(tx, &node_id)?.is_some();
    if owner_or_worktree_changed {
        clear_adoption_baseline(tx, &node_id)?;
    }
    let result = Some(tx.make_ref("plan_nodes", &node_id, node.revision + 1));
    let rev = put_node(tx, node);
    if ends_adoption {
        pipelining::hooks::on_adoption_ended(tx, &node_id)?;
    }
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
            Some(tx.transcripts()),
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

/// Whether `run_ready` would launch `node`: in `mission_id`, idle, owner not running, incoming edges unlocked, contract outputs published.
pub fn node_launchable(state: &DaemonState, mission_id: &str, node: &v1::PlanNode) -> bool {
    let Some(node_meta) = state.internal.nodes.get(&node.id) else {
        return false;
    };
    if node_meta.mission_id != mission_id || node_meta.done || node_meta.running {
        return false;
    }
    let owner_busy = !node.owner.is_empty()
        && (state
            .get::<v1::Agent>(&node.owner)
            .is_some_and(|a| agent_state(a) == Some(v1::AgentState::Running))
            || state.rows::<v1::PlanNode>().values().any(|other| {
                other.id != node.id
                    && other.owner == node.owner
                    && state
                        .internal
                        .nodes
                        .get(&other.id)
                        .is_some_and(|m| m.running && !m.done)
            }));
    if owner_busy {
        return false;
    }
    state
        .rows::<v1::Edge>()
        .values()
        .filter(|edge| edge.dependent_id == node.id)
        .all(|edge| pipelining::launch::edge_unlocked(state, edge))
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
    let mut launched_count = 0u64;
    let mut launched_owners: BTreeSet<String> = BTreeSet::new();
    let mut woke_agent = false;
    for node in ready {
        let node_id = node.id.clone();
        let owner = node.owner.clone();
        if !owner.is_empty() && !launched_owners.insert(owner.clone()) {
            continue;
        }
        tx.internal()
            .nodes
            .entry(node_id.clone())
            .or_default()
            .running = true;
        pipelining::launch::record(tx, &node_id, LaunchKind::Launch)?;
        put_node(tx, node);
        launched_count += 1;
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
    /// Canonical `workspace_ref.id` from which git evidence was read; verified in the adopt writer tx.
    pub workspace_id: Option<String>,
    /// Canonical worktree directory read before the tx; rechecked against `project_repo_bindings` when bound.
    pub workspace_path: Option<std::path::PathBuf>,
    /// Exact canonical `.git` directory of the worktree (no parent-repo discovery).
    pub git_dir: Option<std::path::PathBuf>,
    /// O(1) non-blocking fingerprint of the worktree root + git HEAD/ref/index; rechecked in writer tx.
    pub snapshot_fingerprint: Option<String>,
    /// Full off-lock `O_NOFOLLOW` recursive worktree fingerprint; verified off-lock under `AdoptWorkspaceFenceGuard`.
    pub tree_fingerprint: Option<String>,
    /// Target `PlanNode.revision` observed before git collection; catches concurrent node edits.
    pub observed_node_revision: Option<u64>,
    /// Agent revision + turn stamp observed before git collection; catches concurrent turn advancement in writer tx.
    pub observed_agent_stamp: Option<String>,
    /// True when produced by `collect_adopt_evidence` and therefore requires a live `&dyn EditFence` in the writer tx.
    pub fence_required: bool,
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
const ADOPT_OWNER_EPOCH_META_PREFIX: &str = "adopt.owner_epoch.";
const ADOPT_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const MAX_ADOPT_GIT_STDOUT_BYTES: usize = 4 << 20;

fn adopt_epoch_key(node_id: &str) -> String {
    format!("{ADOPT_OWNER_EPOCH_META_PREFIX}{node_id}")
}

fn mission_owner_stamp(state: &DaemonState, mission_id: &str) -> String {
    let (epoch, env) = state
        .internal
        .missions
        .get(mission_id)
        .map_or((0, ""), |meta| {
            (meta.owner_epoch, meta.owner_environment_id.as_str())
        });
    format!("{epoch}:{env}")
}

fn clear_adoption_baseline(tx: &mut Tx, node_id: &str) -> Result<(), crate::error::Rejection> {
    if let Some(record) = tx.internal().node_design_adoption.get_mut(node_id) {
        record.adopted_at_sha = None;
        record.adopted_by = None;
        record.dirty_snapshot.clear();
    }
    tx.sql
        .execute(
            "DELETE FROM meta WHERE key = ?1",
            params![adopt_epoch_key(node_id)],
        )
        .map_err(|_| unsupported())?;
    Ok(())
}

/// The caller must be an active writer with `PlanEdit` capability over the node and target agent.
fn admit_adopter(
    tx: &Tx,
    actor: &crate::daemon::Actor,
    request: &AdoptRequest<'_>,
) -> Result<(), crate::error::Rejection> {
    use crate::authz;
    authz::verify_actor_active_in_tx(tx.sql, tx.state(), actor)
        .map_err(|_| issue(IssueCode::PermissionDenied))?;
    if let authz::ActorKind::Agent { mission_id, .. } = &actor.kind
        && mission_id != request.mission_id
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let target = v1::Target {
        environment_id: tx.env.to_owned(),
        mission_id: Some(request.mission_id.to_owned()),
        node_id: Some(request.node_id.to_owned()),
        ..Default::default()
    };
    let action = authz::CommandAction::PlanEdit {
        patch_ref: Some(v1::Ref {
            kind: "owner".into(),
            id: request.agent_id.to_owned(),
            ..Default::default()
        }),
    };
    authz::authorize_command_with_sql(Some(tx.sql), tx.state(), actor, &action, &target)
        .map_err(|_| issue(IssueCode::PermissionDenied))?;
    Ok(())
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

pub(crate) fn read_adoption_stamp(
    sql: &rusqlite::Connection,
    node_id: &str,
) -> Result<Option<String>, crate::error::Rejection> {
    sql.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![adopt_epoch_key(node_id)],
        |row| row.get(0),
    )
    .optional()
    .map_err(|_| unsupported())
}

pub(crate) fn adoption_stamp_valid(
    state: &DaemonState,
    mission_id: &str,
    node_id: &str,
    recorded: Option<&str>,
) -> bool {
    current_adoption(state, node_id).is_some()
        && recorded == Some(mission_owner_stamp(state, mission_id).as_str())
}

/// Unified check across admission and writer tx: live adoption record exists AND its SQL owner-epoch stamp matches current mission ownership (missing stamp fails closed).
pub(crate) fn has_live_adoption_with_stamp(
    state: &DaemonState,
    sql: &rusqlite::Connection,
    mission_id: &str,
    node_id: &str,
) -> Result<bool, crate::error::Rejection> {
    let recorded = read_adoption_stamp(sql, node_id)?;
    Ok(adoption_stamp_valid(
        state,
        mission_id,
        node_id,
        recorded.as_deref(),
    ))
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
    if !has_live_adoption_with_stamp(tx.state(), tx.sql, request.mission_id, request.node_id)? {
        return Ok(None);
    }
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

fn agent_adopt_stamp(state: &DaemonState, agent_id: &str) -> Option<String> {
    let agent = state.get::<v1::Agent>(agent_id)?;
    let rev = agent.r#ref.as_ref().map_or(0, |r| r.revision);
    let (turn_id, turn_gen, turn_settled) = state
        .internal
        .agents
        .get(agent_id)
        .map(|m| (m.turn_id.as_str(), m.turn_generation, m.turn_settled))
        .unwrap_or(("", 0, false));
    Some(format!(
        "{rev}:{}:{turn_id}:{turn_gen}:{turn_settled}",
        turn_id.len()
    ))
}

fn verify_adopt_workspace_in_tx(
    tx: &Tx,
    request: &AdoptRequest<'_>,
    node: &v1::PlanNode,
    evidence: &AdoptEvidence,
    fence: Option<&dyn crate::mesh::bundle::EditFence>,
) -> Result<(), crate::error::Rejection> {
    if tx
        .internal_ref()
        .missions
        .get(request.mission_id)
        .is_some_and(|meta| {
            !meta.owner_environment_id.is_empty() && meta.owner_environment_id != tx.env
        })
    {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    if evidence
        .observed_node_revision
        .is_some_and(|rev| rev != node.revision)
    {
        return Err(revision_conflict(node.revision));
    }
    if let Some(expected_agent) = evidence.observed_agent_stamp.as_deref()
        && agent_adopt_stamp(tx.state(), request.agent_id).as_deref() != Some(expected_agent)
    {
        return Err(revision_conflict(node.revision));
    }
    let current_ws = crate::harness::workspace::agent_workspace_id(tx.state(), request.agent_id);
    let Some(current_ws) = current_ws else {
        return Err(revision_conflict(node.revision));
    };
    if evidence.workspace_id.as_deref() != Some(current_ws.as_str()) {
        return Err(revision_conflict(node.revision));
    }
    let bound_root = match tx.get::<v1::Mission>(request.mission_id) {
        Some(mission) => {
            crate::docs::bound_root(tx.sql, &mission.project_id).map_err(|_| unsupported())?
        }
        None => None,
    };
    if let Some(mission) = tx.get::<v1::Mission>(request.mission_id)
        && let Some(project) = tx.get::<v1::Project>(&mission.project_id)
        && project
            .workspace_ref
            .as_ref()
            .is_some_and(|ws| ws.kind == crate::docs::REPO_BINDING_KIND)
        && (bound_root.is_none()
            || (evidence.snapshot_fingerprint.is_none()
                && evidence.workspace_path.as_deref() != bound_root.as_deref()))
    {
        return Err(revision_conflict(node.revision));
    }
    if let Some(edit_fence) = fence {
        edit_fence
            .still_held()
            .map_err(|_| revision_conflict(node.revision))?;
    } else if evidence.fence_required {
        return Err(revision_conflict(node.revision));
    }
    if let Some(expected_fp) = evidence.snapshot_fingerprint.as_deref() {
        let (Some(wt), Some(gd)) = (
            evidence.workspace_path.as_deref(),
            evidence.git_dir.as_deref(),
        ) else {
            return Err(revision_conflict(node.revision));
        };
        let live = resolve_validated_git_dirs(wt, bound_root.as_deref())
            .map_err(|_| revision_conflict(node.revision))?;
        if live.git_dir != gd {
            return Err(revision_conflict(node.revision));
        }
        let current_fp = adopt_fence_fingerprint(wt, &live.git_dir, &live.common_dir)
            .map_err(|_| revision_conflict(node.revision))?;
        if current_fp != expected_fp {
            return Err(revision_conflict(node.revision));
        }
    }
    Ok(())
}

/// `AdoptAgent`: binds a running ad-hoc agent or depth-1 lead onto a PENDING/READY node in one tx.
pub fn adopt_agent(
    tx: &mut Tx,
    actor: &crate::daemon::Actor,
    request: &AdoptRequest<'_>,
    evidence: &AdoptEvidence,
) -> Result<Adoption, crate::error::Rejection> {
    adopt_agent_fenced(tx, actor, request, evidence, None)
}

/// `AdoptAgent` with an active [`crate::mesh::bundle::EditFence`] checked directly inside the writer tx
/// (zero global registry mutex lookup, O(1) non-blocking inotify event drain).
/// `inotify` + `AdoptWorkspaceFenceGuard` held strictly through `COMMIT` covers the entire capture-to-commit window;
/// post-commit edits are bounded by the lane's granted `FileLock`s and verified by `verify/worker.rs` at completion.
pub fn adopt_agent_fenced(
    tx: &mut Tx,
    actor: &crate::daemon::Actor,
    request: &AdoptRequest<'_>,
    evidence: &AdoptEvidence,
    fence: Option<&dyn crate::mesh::bundle::EditFence>,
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
    verify_adopt_workspace_in_tx(tx, request, &node, evidence, fence)?;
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
    let owner_stamp = mission_owner_stamp(tx.state(), request.mission_id);
    let node_rev = node.revision;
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
    tx.sql
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![adopt_epoch_key(&node_id), owner_stamp],
        )
        .map_err(|_| unsupported())?;
    pipelining::hooks::on_adopted(tx, &node_id)?;
    // Final O(1) non-blocking inotify re-check right before COMMIT so no mutation during the tx callback can slip in.
    if let Some(edit_fence) = fence {
        edit_fence
            .still_held()
            .map_err(|_| revision_conflict(node_rev))?;
    } else if evidence.fence_required {
        return Err(revision_conflict(node_rev));
    }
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
        scope.insert(canonical_scope(path).ok_or_else(invalid)?);
    }
    Ok(scope.into_iter().collect())
}

/// A running, in-mission ad-hoc agent or depth-1 lead; never a coordinator, watcher, reviewer, wave member, or agent already owning a live lane.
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
    let owns_any_live_node = state.rows::<v1::PlanNode>().values().any(|other| {
        other.owner == request.agent_id
            && !state.internal.nodes.get(&other.id).is_some_and(|m| m.done)
    });
    let owns_other_running_node = state.rows::<v1::PlanNode>().values().any(|other| {
        other.id != request.node_id
            && other.owner == request.agent_id
            && state
                .internal
                .nodes
                .get(&other.id)
                .is_some_and(|m| m.running && !m.done)
    });
    let in_wave = agent.wave_id.as_deref().is_some_and(|w| !w.is_empty());
    let review_bound = state
        .internal
        .agents
        .get(request.agent_id)
        .is_some_and(|meta| meta.review_binding.is_some());
    let ad_hoc = agent.parent_id.is_some() && !in_wave && !review_bound && !owns_any_live_node;
    let eligible = match CanonicalRole::parse(&agent.role_key) {
        Some(
            CanonicalRole::Root
            | CanonicalRole::SubCoordinator
            | CanonicalRole::Watcher
            | CanonicalRole::Reviewer
            | CanonicalRole::SpecReviewer,
        ) => false,
        Some(CanonicalRole::Lead) => depth_one,
        _ => ad_hoc,
    };
    if !eligible {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if agent_state(agent) != Some(v1::AgentState::Running) {
        return Err(issue(IssueCode::GateBlocked));
    }
    if owns_other_running_node {
        return Err(revision_conflict(0));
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
    let dirs = resolve_validated_git_dirs(&worktree, None)?;
    reject_submodules_root(&worktree)?;
    let fence_before = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    let wt_for_tree_before = worktree.clone();
    let tree_before =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_before))
            .await
            .map_err(|_| unsupported())??;
    let sealed_dir = ro_dir.join("sealed.git");
    build_sealed_git_dir(&sealed_dir, &dirs.git_dir, &dirs.common_dir)?;
    let mut git = crate::mesh::git::ContainedGit::user_read(sandbox, &sealed_dir, scratch, ro_dir)
        .with_work_tree(&worktree);
    for ro_sub in [
        dirs.common_dir.join("objects"),
        dirs.common_dir.join("refs"),
    ] {
        if !ro_sub.starts_with(&worktree) {
            git = git.with_ro(&ro_sub);
        }
    }
    let limits = crate::mesh::git::GitLimits {
        command_timeout: ADOPT_GIT_TIMEOUT,
        ..crate::mesh::git::GitLimits::default()
    };
    let git = git.with_limits(limits);
    let run = |args: &'static [&'static str]| {
        let git = &git;
        async move {
            let mut full_args = vec![
                "--no-replace-objects",
                "-c",
                "core.quotePath=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "status.submoduleSummary=false",
                "-c",
                "extensions.worktreeConfig=false",
            ];
            full_args.extend_from_slice(args);
            match git.run(&full_args).await {
                Ok(output) if output.success() => {
                    if output.stdout.len() > MAX_ADOPT_GIT_STDOUT_BYTES {
                        Err(invalid())
                    } else {
                        Ok(output.stdout)
                    }
                }
                _ => Err(unsupported()),
            }
        }
    };
    let head = run(&["rev-parse", "--verify", "HEAD"]).await?;
    let staged = run(&["ls-files", "--stage", "-z"]).await?;
    reject_gitlinks_in_listing(&staged)?;
    let head_tree = run(&["ls-tree", "-r", "-z", "HEAD"]).await?;
    reject_gitlinks_in_listing(&head_tree)?;
    let status = run(&[
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
    ])
    .await?;
    let head = std::str::from_utf8(&head)
        .map_err(|_| unsupported())?
        .trim();
    let dirty_paths = parse_adopt_status(&status)?;
    let wt_for_tree_after = worktree.clone();
    let tree_after =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_after))
            .await
            .map_err(|_| unsupported())??;
    let fence_after = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    if fence_before != fence_after || tree_before != tree_after {
        return Err(revision_conflict(0));
    }
    Ok(AdoptEvidence {
        head_sha: head.to_owned(),
        dirty_paths,
        workspace_id: None,
        workspace_path: Some(worktree),
        git_dir: Some(dirs.git_dir),
        snapshot_fingerprint: Some(fence_after),
        tree_fingerprint: Some(tree_after),
        observed_node_revision: None,
        observed_agent_stamp: None,
        fence_required: false,
    })
}

pub const MAX_ADOPT_TREE_ENTRIES: usize = 65_536;
const MAX_ADOPT_TREE_DEPTH: usize = 32;
const MAX_GIT_META_BYTES: usize = 64 * 1024;
const MAX_GIT_INDEX_BYTES: usize = 64 * 1024 * 1024;
const MAX_GIT_PACKED_REFS_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
struct WorktreeFenceSlot {
    #[cfg(target_os = "linux")]
    mutex: std::sync::Arc<tokio::sync::Mutex<()>>,
    waiters: std::sync::atomic::AtomicUsize,
    waiter_notify: tokio::sync::Notify,
}

type WorktreeFenceMap =
    parking_lot::Mutex<std::collections::HashMap<(u64, u64), std::sync::Weak<WorktreeFenceSlot>>>;

fn adopt_worktree_fences() -> &'static WorktreeFenceMap {
    static FENCES: std::sync::OnceLock<WorktreeFenceMap> = std::sync::OnceLock::new();
    FENCES.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(unix)]
fn worktree_lock_key(worktree: &std::path::Path) -> Result<(u64, u64), crate::error::Rejection> {
    let fd = open_dir_nofollow_from_root(worktree)?;
    let stat = rustix::fs::fstat(&fd).map_err(|_| unsupported())?;
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(not(unix))]
fn worktree_lock_key(worktree: &std::path::Path) -> Result<(u64, u64), crate::error::Rejection> {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(worktree.as_os_str().as_encoded_bytes());
    let hi = u64::from_le_bytes(digest[0..8].try_into().unwrap_or([0; 8]));
    let lo = u64::from_le_bytes(digest[8..16].try_into().unwrap_or([0; 8]));
    Ok((hi, lo))
}

#[cfg(target_os = "linux")]
struct WaiterCountGuard(std::sync::Arc<WorktreeFenceSlot>);

#[cfg(target_os = "linux")]
impl Drop for WaiterCountGuard {
    fn drop(&mut self) {
        self.0
            .waiters
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Exclusive per-worktree write fence held from off-lock evidence collection strictly past SQLite COMMIT,
/// implementing [`crate::mesh::bundle::EditFence`]. On Linux, attaches a non-blocking `inotify` watch set
/// across every worktree directory and Git metadata dir so `still_held()` catches any nested edit in O(1).
#[derive(Debug)]
pub struct AdoptWorkspaceFenceGuard {
    key: (u64, u64),
    _slot: Option<std::sync::Arc<WorktreeFenceSlot>>,
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    active: std::sync::atomic::AtomicBool,
    tripped: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "linux")]
    inotify_fd: Option<std::os::fd::OwnedFd>,
}

impl Drop for AdoptWorkspaceFenceGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.active.store(false, Ordering::Release);
        self._guard.take();
        self._slot.take();
        let mut map = adopt_worktree_fences().lock();
        if map.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
            map.remove(&self.key);
        }
    }
}

impl crate::mesh::bundle::EditFence for AdoptWorkspaceFenceGuard {
    fn still_held(&self) -> Result<(), crate::error::DaemonError> {
        use std::sync::atomic::Ordering;
        if !self.active.load(Ordering::Acquire) || self.tripped.load(Ordering::Acquire) {
            return Err(crate::error::DaemonError::Invalid(
                "adopt workspace edit fence lost".into(),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let Some(fd) = self.inotify_fd.as_ref() else {
                return Err(crate::error::DaemonError::Invalid(
                    "adopt workspace watcher missing".into(),
                ));
            };
            let mut buf = [0u8; 256];
            match rustix::io::read(fd, &mut buf) {
                Err(err)
                    if err == rustix::io::Errno::AGAIN || err == rustix::io::Errno::WOULDBLOCK => {}
                Ok(0) => {}
                Ok(_) | Err(_) => {
                    self.tripped.store(true, Ordering::Release);
                    return Err(crate::error::DaemonError::Invalid(
                        "adopt workspace mutated while fence held".into(),
                    ));
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(crate::error::DaemonError::Invalid(
                "adopt workspace watcher unsupported on this platform".into(),
            ))
        }
    }
}

/// RAII cleanup for the weak worktree fence map entry if setup fails or is cancelled before guard construction.
#[cfg(target_os = "linux")]
struct SlotSetupCleanup {
    key: (u64, u64),
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    slot: Option<std::sync::Arc<WorktreeFenceSlot>>,
    armed: bool,
}

#[cfg(target_os = "linux")]
impl Drop for SlotSetupCleanup {
    fn drop(&mut self) {
        if self.armed {
            self.guard.take();
            self.slot.take();
            let mut map = adopt_worktree_fences().lock();
            if map.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
                map.remove(&self.key);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn walk_inotify_watch_dir(
    inotify_fd: &std::os::fd::OwnedFd,
    watch_flags: rustix::fs::inotify::WatchFlags,
    dir_fd: std::os::fd::OwnedFd,
    dir_path: &std::path::Path,
    depth: usize,
    visited: &mut usize,
) -> Result<(), crate::error::Rejection> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, inotify, openat, statat};
    use std::os::unix::ffi::OsStrExt;

    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    inotify::add_watch(inotify_fd, dir_path, watch_flags).map_err(|_| unsupported())?;
    let mut subdirs: Vec<std::ffi::CString> = Vec::new();
    {
        for entry in rustix::fs::Dir::read_from(&dir_fd).map_err(|_| unsupported())? {
            let entry = entry.map_err(|_| unsupported())?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            if depth == 0 && name == c".git" {
                continue;
            }
            *visited += 1;
            if *visited > MAX_ADOPT_TREE_ENTRIES {
                return Err(invalid());
            }
            let stat =
                statat(&dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| unsupported())?;
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                if depth + 1 > MAX_ADOPT_TREE_DEPTH {
                    return Err(invalid());
                }
                subdirs.push(name.to_owned());
            }
        }
    }
    // `Dir` handle is closed before recursing; at most one FD per depth level (`O(depth <= 32)`).
    for name in subdirs {
        let child_fd = openat(&dir_fd, name.as_c_str(), dir_flags, Mode::empty())
            .map_err(|_| unsupported())?;
        let child_path = dir_path.join(std::ffi::OsStr::from_bytes(name.as_bytes()));
        walk_inotify_watch_dir(
            inotify_fd,
            watch_flags,
            child_fd,
            &child_path,
            depth + 1,
            visited,
        )?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn init_adopt_inotify_watches(
    worktree: &std::path::Path,
    git_dir: Option<&std::path::Path>,
    common_dir: Option<&std::path::Path>,
) -> Result<std::os::fd::OwnedFd, crate::error::Rejection> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

    let fd =
        inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).map_err(|_| unsupported())?;
    let watch_flags = WatchFlags::MODIFY
        | WatchFlags::CLOSE_WRITE
        | WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF
        | WatchFlags::MOVED_FROM
        | WatchFlags::MOVED_TO
        | WatchFlags::ATTRIB
        | WatchFlags::DONT_FOLLOW
        | WatchFlags::ONLYDIR;

    let root_fd = open_dir_nofollow_from_root(worktree)?;
    let mut visited = 0usize;
    walk_inotify_watch_dir(&fd, watch_flags, root_fd, worktree, 0, &mut visited)?;

    if let Some(gd) = git_dir {
        inotify::add_watch(&fd, gd, watch_flags).map_err(|_| unsupported())?;
        if let Some(cd) = common_dir {
            if cd != gd {
                inotify::add_watch(&fd, cd, watch_flags).map_err(|_| unsupported())?;
            }
            if let Ok(head_bytes) = read_regular_file_bounded(&gd.join("HEAD"), MAX_GIT_META_BYTES)
                && let Ok(head_str) = std::str::from_utf8(&head_bytes)
                && let Some(symref) = head_str.trim().strip_prefix("ref:")
                && let Ok(rel) = validate_symref_rel_path(symref.trim())
                && let Some(ref_parent) = rel.parent()
            {
                let parent_path = cd.join(ref_parent);
                if open_dir_nofollow_from_root(&parent_path).is_ok() {
                    inotify::add_watch(&fd, &parent_path, watch_flags)
                        .map_err(|_| unsupported())?;
                }
            }
        }
    }
    Ok(fd)
}

async fn acquire_adopt_workspace_fence_with_git(
    worktree: &std::path::Path,
    git_dir: Option<&std::path::Path>,
    common_dir: Option<&std::path::Path>,
) -> Result<std::sync::Arc<AdoptWorkspaceFenceGuard>, crate::error::Rejection> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (worktree, git_dir, common_dir);
        Err(unsupported())
    }
    #[cfg(target_os = "linux")]
    {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let canon = std::fs::canonicalize(worktree).map_err(|_| unsupported())?;
        let key = worktree_lock_key(&canon)?;
        let mut setup_cleanup = SlotSetupCleanup {
            key,
            guard: None,
            slot: Some({
                let mut map = adopt_worktree_fences().lock();
                if let Some(existing) = map.get(&key).and_then(std::sync::Weak::upgrade) {
                    existing
                } else {
                    let fresh = Arc::new(WorktreeFenceSlot {
                        mutex: Arc::new(tokio::sync::Mutex::new(())),
                        waiters: AtomicUsize::new(0),
                        waiter_notify: tokio::sync::Notify::new(),
                    });
                    map.insert(key, Arc::downgrade(&fresh));
                    fresh
                }
            }),
            armed: true,
        };
        let guard = {
            let slot_ref = setup_cleanup.slot.as_ref().ok_or_else(unsupported)?;
            slot_ref.waiters.fetch_add(1, Ordering::AcqRel);
            let _waiter = WaiterCountGuard(Arc::clone(slot_ref));
            slot_ref.waiter_notify.notify_waiters();
            slot_ref.mutex.clone().lock_owned().await
        };
        setup_cleanup.guard = Some(guard);
        let wt = canon.clone();
        let gd = git_dir.map(std::path::Path::to_path_buf);
        let cd = common_dir.map(std::path::Path::to_path_buf);
        let inotify_fd = Some(
            tokio::task::spawn_blocking(move || {
                init_adopt_inotify_watches(&wt, gd.as_deref(), cd.as_deref())
            })
            .await
            .map_err(|_| unsupported())??,
        );
        setup_cleanup.armed = false;
        let slot = setup_cleanup.slot.take();
        let guard = setup_cleanup.guard.take();
        Ok(Arc::new(AdoptWorkspaceFenceGuard {
            key,
            _slot: slot,
            _guard: guard,
            active: AtomicBool::new(true),
            tripped: AtomicBool::new(false),
            inotify_fd,
        }))
    }
}

/// Acquires the exclusive per-worktree [`AdoptWorkspaceFenceGuard`] keyed by canonical worktree `(dev, ino)`.
pub async fn acquire_adopt_workspace_fence(
    worktree: &std::path::Path,
) -> Result<std::sync::Arc<AdoptWorkspaceFenceGuard>, crate::error::Rejection> {
    acquire_adopt_workspace_fence_with_git(worktree, None, None).await
}

/// Waits deterministically until at least one caller is queued behind the held fence on `worktree`.
pub async fn wait_for_adopt_fence_waiter(
    worktree: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    use std::sync::atomic::Ordering;
    let canon = std::fs::canonicalize(worktree).map_err(|_| unsupported())?;
    let key = worktree_lock_key(&canon)?;
    let slot = {
        let map = adopt_worktree_fences().lock();
        map.get(&key)
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(unsupported)?
    };
    loop {
        let notified = slot.waiter_notify.notified();
        if slot.waiters.load(Ordering::Acquire) > 0 {
            return Ok(());
        }
        notified.await;
    }
}

/// Returns whether an active fence slot is currently registered for `worktree` (for leak verification).
pub fn adopt_fence_slot_present(worktree: &std::path::Path) -> bool {
    let Ok(canon) = std::fs::canonicalize(worktree) else {
        return false;
    };
    let Ok(key) = worktree_lock_key(&canon) else {
        return false;
    };
    adopt_worktree_fences().lock().contains_key(&key)
}

const SEALED_GIT_CONFIG: &str = "\
[core]
\trepositoryformatversion = 0
\tfilemode = true
\tbare = false
\tlogallrefupdates = false
\tsymlinks = true
\thooksPath = /dev/null
\tfsmonitor = false
\tattributesFile = /dev/null
\tquotePath = false
\tautocrlf = false
\tuntrackedCache = false
\tuseReplaceRefs = false
\tcommitGraph = false
";

struct ValidatedGitDirs {
    git_dir: std::path::PathBuf,
    common_dir: std::path::PathBuf,
}

/// Non-blocking, symlink-refusing, bounded regular-file reader (rejects FIFOs, symlinks, sockets, devices, and oversized files).
fn read_regular_file_bounded_with_mtime(
    path: &std::path::Path,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<std::time::SystemTime>), crate::error::Rejection> {
    use std::io::Read;
    let file = open_regular_nonblocking(path)?;
    let meta = file.metadata().map_err(|_| unsupported())?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return Err(unsupported());
    }
    let mtime = meta.modified().ok();
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| unsupported())?;
    if buf.len() > max_bytes {
        return Err(unsupported());
    }
    Ok((buf, mtime))
}

fn read_regular_file_bounded(
    path: &std::path::Path,
    max_bytes: usize,
) -> Result<Vec<u8>, crate::error::Rejection> {
    Ok(read_regular_file_bounded_with_mtime(path, max_bytes)?.0)
}

#[cfg(unix)]
fn open_regular_nonblocking(
    path: &std::path::Path,
) -> Result<std::fs::File, crate::error::Rejection> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, open};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = open(path, flags, Mode::empty()).map_err(|_| unsupported())?;
    let stat = fstat(&fd).map_err(|_| unsupported())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(unsupported());
    }
    Ok(std::fs::File::from(fd))
}

#[cfg(not(unix))]
fn open_regular_nonblocking(
    path: &std::path::Path,
) -> Result<std::fs::File, crate::error::Rejection> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| unsupported())?;
    if !meta.file_type().is_file() {
        return Err(unsupported());
    }
    std::fs::File::open(path).map_err(|_| unsupported())
}

fn validate_symref_rel_path(symref: &str) -> Result<&std::path::Path, crate::error::Rejection> {
    if !symref.starts_with("refs/") || symref.contains('\0') {
        return Err(unsupported());
    }
    let rel = std::path::Path::new(symref);
    let mut count = 0usize;
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(_) => count += 1,
            _ => return Err(unsupported()),
        }
    }
    if count < 2 {
        return Err(unsupported());
    }
    Ok(rel)
}

/// Reads an optional regular file under `root` component-by-component with `O_NOFOLLOW | O_NONBLOCK`;
/// returns `Ok(None)` only on `ENOENT`, and fails closed on symlinks, FIFOs, or oversized files.
#[cfg(unix)]
fn read_optional_regular_under_dir(
    root: &std::path::Path,
    rel: &std::path::Path,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, crate::error::Rejection> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, open, openat};
    use std::io::Read;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir_fd = open(root, dir_flags, Mode::empty()).map_err(|_| unsupported())?;
    let comps: Vec<&std::ffi::OsStr> = rel
        .components()
        .map(|c| match c {
            std::path::Component::Normal(name) => Ok(name),
            _ => Err(unsupported()),
        })
        .collect::<Result<_, _>>()?;
    let Some((leaf, parents)) = comps.split_last() else {
        return Err(unsupported());
    };
    for &parent in parents {
        match openat(&dir_fd, parent, dir_flags, Mode::empty()) {
            Ok(next) => dir_fd = next,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(_) => return Err(unsupported()),
        }
    }
    let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match openat(&dir_fd, *leaf, file_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(unsupported()),
    };
    let stat = fstat(&fd).map_err(|_| unsupported())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(unsupported());
    }
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| unsupported())?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return Err(unsupported());
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| unsupported())?;
    if buf.len() > max_bytes {
        return Err(unsupported());
    }
    Ok(Some(buf))
}

#[cfg(not(unix))]
fn read_optional_regular_under_dir(
    root: &std::path::Path,
    rel: &std::path::Path,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, crate::error::Rejection> {
    let path = root.join(rel);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {
            Ok(Some(read_regular_file_bounded(&path, max_bytes)?))
        }
        Ok(_) => Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unsupported()),
    }
}

fn reject_submodules_root(worktree: &std::path::Path) -> Result<(), crate::error::Rejection> {
    if std::fs::symlink_metadata(worktree.join(".gitmodules")).is_ok() {
        return Err(unsupported());
    }
    Ok(())
}

fn reject_gitlinks_in_listing(listing: &[u8]) -> Result<(), crate::error::Rejection> {
    for entry in listing.split(|&b| b == 0) {
        if entry.starts_with(b"160000 ") {
            return Err(unsupported());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn normalize_lexical(
    base: &std::path::Path,
    raw: &str,
) -> Result<std::path::PathBuf, crate::error::Rejection> {
    let raw_path = std::path::Path::new(raw);
    let combined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        base.join(raw_path)
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    let mut is_abs = false;
    for comp in combined.components() {
        match comp {
            std::path::Component::RootDir => {
                is_abs = true;
                parts.clear();
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop().ok_or_else(unsupported)?;
            }
            std::path::Component::Normal(name) => parts.push(name.to_os_string()),
            std::path::Component::Prefix(_) => return Err(unsupported()),
        }
    }
    if !is_abs {
        return Err(unsupported());
    }
    let mut out = std::path::PathBuf::from("/");
    for part in parts {
        out.push(part);
    }
    Ok(out)
}

#[cfg(unix)]
fn open_dir_nofollow_from_root(
    path: &std::path::Path,
) -> Result<std::os::fd::OwnedFd, crate::error::Rejection> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    if !path.is_absolute() {
        return Err(unsupported());
    }
    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut dir = openat(CWD, "/", dir_flags, Mode::empty()).map_err(|_| unsupported())?;
    for comp in path.components() {
        match comp {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => {
                dir = openat(&dir, name, dir_flags, Mode::empty()).map_err(|_| unsupported())?;
            }
            _ => return Err(unsupported()),
        }
    }
    Ok(dir)
}

#[cfg(unix)]
fn open_child_dir_nofollow(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
) -> Result<std::os::fd::OwnedFd, crate::error::Rejection> {
    use rustix::fs::{Mode, OFlags, openat};
    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    openat(parent, name, dir_flags, Mode::empty()).map_err(|_| unsupported())
}

#[cfg(unix)]
fn read_regular_file_at(
    parent: &std::os::fd::OwnedFd,
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, crate::error::Rejection> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = openat(parent, name, flags, Mode::empty()).map_err(|_| unsupported())?;
    let stat = fstat(&fd).map_err(|_| unsupported())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(unsupported());
    }
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| unsupported())?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return Err(unsupported());
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| unsupported())?;
    if buf.len() > max_bytes {
        return Err(unsupported());
    }
    Ok(buf)
}

#[cfg(unix)]
fn same_inode(
    a: &std::os::fd::OwnedFd,
    b: &std::os::fd::OwnedFd,
) -> Result<bool, crate::error::Rejection> {
    let sa = rustix::fs::fstat(a).map_err(|_| unsupported())?;
    let sb = rustix::fs::fstat(b).map_err(|_| unsupported())?;
    Ok(sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino)
}

fn require_real_dir(path: &std::path::Path) -> Result<(), crate::error::Rejection> {
    #[cfg(unix)]
    {
        let _ = open_dir_nofollow_from_root(path)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path).map_err(|_| unsupported())?;
        if meta.file_type().is_dir() {
            Ok(())
        } else {
            Err(unsupported())
        }
    }
}

/// Strictly validates `worktree/.git` (standalone dir or linked worktree with bidirectional `gitdir`/`commondir`
/// registration under `<common_dir>/worktrees/<name>`), opening every binding anchor (`<bound-root>/.git`,
/// `<common-dir>/worktrees`, `<common-dir>/worktrees/<name>`) with `O_NOFOLLOW | O_DIRECTORY` (never following symlinks).
#[cfg(unix)]
fn resolve_validated_git_dirs(
    worktree: &std::path::Path,
    bound_root: Option<&std::path::Path>,
) -> Result<ValidatedGitDirs, crate::error::Rejection> {
    use rustix::fs::{AtFlags, FileType, statat};
    let wt_fd = open_dir_nofollow_from_root(worktree)?;
    let dot_git_stat =
        statat(&wt_fd, ".git", AtFlags::SYMLINK_NOFOLLOW).map_err(|_| unsupported())?;
    match FileType::from_raw_mode(dot_git_stat.st_mode) {
        FileType::Directory => {
            let git_fd = open_child_dir_nofollow(&wt_fd, std::ffi::OsStr::new(".git"))?;
            match statat(&git_fd, "commondir", AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => {}
                _ => return Err(unsupported()),
            }
            let _ = open_child_dir_nofollow(&git_fd, std::ffi::OsStr::new("objects"))?;
            let _ = open_child_dir_nofollow(&git_fd, std::ffi::OsStr::new("refs"))?;
            let _ = read_regular_file_at(&git_fd, "HEAD", MAX_GIT_META_BYTES)?;
            if let Some(bound) = bound_root {
                let bound_fd = open_dir_nofollow_from_root(bound)?;
                let bound_git_fd =
                    open_child_dir_nofollow(&bound_fd, std::ffi::OsStr::new(".git"))?;
                if !same_inode(&wt_fd, &bound_fd)? || !same_inode(&git_fd, &bound_git_fd)? {
                    return Err(unsupported());
                }
            }
            let git_dir = worktree.join(".git");
            Ok(ValidatedGitDirs {
                common_dir: git_dir.clone(),
                git_dir,
            })
        }
        FileType::RegularFile => {
            let bytes = read_regular_file_at(&wt_fd, ".git", MAX_GIT_META_BYTES)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| unsupported())?;
            let raw = text
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("gitdir:"))
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .ok_or_else(unsupported)?;
            let git_dir = normalize_lexical(worktree, raw)?;
            let git_fd = open_dir_nofollow_from_root(&git_dir)?;
            if git_dir.starts_with(worktree) {
                return Err(unsupported());
            }
            // Linked worktrees MUST carry `commondir`, live directly inside `<common_dir>/worktrees/<name>`
            // (with zero symlinked binding anchors), and carry a `gitdir` back-pointer referencing `worktree/.git`.
            let common_bytes = read_regular_file_at(&git_fd, "commondir", MAX_GIT_META_BYTES)?;
            let common_raw = std::str::from_utf8(&common_bytes)
                .map_err(|_| unsupported())?
                .trim();
            if common_raw.is_empty() {
                return Err(unsupported());
            }
            let common_dir = normalize_lexical(&git_dir, common_raw)?;
            let common_fd = open_dir_nofollow_from_root(&common_dir)?;
            if common_dir.starts_with(worktree) {
                return Err(unsupported());
            }
            let worktrees_fd =
                open_child_dir_nofollow(&common_fd, std::ffi::OsStr::new("worktrees"))?;
            let wt_name = git_dir.file_name().ok_or_else(unsupported)?;
            let registered_git_fd = open_child_dir_nofollow(&worktrees_fd, wt_name)?;
            if !same_inode(&git_fd, &registered_git_fd)? {
                return Err(unsupported());
            }
            let back_bytes = read_regular_file_at(&git_fd, "gitdir", MAX_GIT_META_BYTES)?;
            let back_raw = std::str::from_utf8(&back_bytes)
                .map_err(|_| unsupported())?
                .trim();
            if back_raw.is_empty() {
                return Err(unsupported());
            }
            let back_resolved = normalize_lexical(&git_dir, back_raw)?;
            if back_resolved.file_name() != Some(std::ffi::OsStr::new(".git")) {
                return Err(unsupported());
            }
            let back_parent = back_resolved.parent().ok_or_else(unsupported)?;
            let back_parent_fd = open_dir_nofollow_from_root(back_parent)?;
            if !same_inode(&back_parent_fd, &wt_fd)? {
                return Err(unsupported());
            }
            let _ = open_child_dir_nofollow(&common_fd, std::ffi::OsStr::new("objects"))?;
            let _ = open_child_dir_nofollow(&common_fd, std::ffi::OsStr::new("refs"))?;
            let _ = read_regular_file_at(&git_fd, "HEAD", MAX_GIT_META_BYTES)?;
            if let Some(bound) = bound_root {
                let bound_fd = open_dir_nofollow_from_root(bound)?;
                let bound_git_fd =
                    open_child_dir_nofollow(&bound_fd, std::ffi::OsStr::new(".git"))?;
                if !same_inode(&common_fd, &bound_git_fd)? {
                    return Err(unsupported());
                }
            }
            Ok(ValidatedGitDirs {
                git_dir,
                common_dir,
            })
        }
        _ => Err(unsupported()),
    }
}

#[cfg(not(unix))]
fn resolve_validated_git_dirs(
    worktree: &std::path::Path,
    bound_root: Option<&std::path::Path>,
) -> Result<ValidatedGitDirs, crate::error::Rejection> {
    let dot_git = worktree.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).map_err(|_| unsupported())?;
    if meta.file_type().is_dir() {
        if std::fs::symlink_metadata(dot_git.join("commondir")).is_ok() {
            return Err(unsupported());
        }
        require_real_dir(&dot_git.join("objects"))?;
        require_real_dir(&dot_git.join("refs"))?;
        let _ = read_regular_file_bounded(&dot_git.join("HEAD"), MAX_GIT_META_BYTES)?;
        if let Some(bound) = bound_root
            && (worktree != bound || dot_git != bound.join(".git"))
        {
            return Err(unsupported());
        }
        return Ok(ValidatedGitDirs {
            common_dir: dot_git.clone(),
            git_dir: dot_git,
        });
    }
    Err(unsupported())
}

fn hash_metadata(hasher: &mut sha2::Sha256, meta: &std::fs::Metadata) {
    use sha2::Digest;
    let kind: u8 = if meta.file_type().is_symlink() {
        1
    } else if meta.file_type().is_dir() {
        2
    } else if meta.file_type().is_file() {
        3
    } else {
        4
    };
    hasher.update([kind]);
    hasher.update(meta.len().to_le_bytes());
    if let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        hasher.update(dur.as_secs().to_le_bytes());
        hasher.update(dur.subsec_nanos().to_le_bytes());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hasher.update(meta.dev().to_le_bytes());
        hasher.update(meta.ino().to_le_bytes());
        hasher.update(meta.mode().to_le_bytes());
    }
}

/// Non-blocking, O(1) Git metadata + worktree root fingerprint verified before/after git and inside the SQLite writer tx.
fn adopt_fence_fingerprint(
    worktree: &std::path::Path,
    git_dir: &std::path::Path,
    common_dir: &std::path::Path,
) -> Result<String, crate::error::Rejection> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-adopt-fence-v4\0");
    hasher.update(worktree.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(git_dir.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(common_dir.as_os_str().as_encoded_bytes());
    hasher.update([0]);

    let wt_meta = std::fs::symlink_metadata(worktree).map_err(|_| unsupported())?;
    if !wt_meta.file_type().is_dir() {
        return Err(unsupported());
    }
    hash_metadata(&mut hasher, &wt_meta);

    // Hash the worktree's own `.git` entry (and linked worktree pointer bytes if it is a regular file).
    let dot_git = worktree.join(".git");
    let dot_git_meta = std::fs::symlink_metadata(&dot_git).map_err(|_| unsupported())?;
    hasher.update(b"DOTGIT\0");
    hash_metadata(&mut hasher, &dot_git_meta);
    if dot_git_meta.file_type().is_file() {
        let pointer_bytes = read_regular_file_bounded(&dot_git, MAX_GIT_META_BYTES)?;
        hasher.update(b"DOTGIT_FILE\0");
        hasher.update(&pointer_bytes);
    } else if !dot_git_meta.file_type().is_dir() {
        return Err(unsupported());
    }

    // Bounded non-blocking reads of HEAD and its validated symref target, plus lstat of packed-refs and index.
    let head_bytes = read_regular_file_bounded(&git_dir.join("HEAD"), MAX_GIT_META_BYTES)?;
    hasher.update(b"HEAD\0");
    hasher.update(&head_bytes);
    if let Ok(head_str) = std::str::from_utf8(&head_bytes)
        && let Some(symref) = head_str.trim().strip_prefix("ref:")
    {
        let rel = validate_symref_rel_path(symref.trim())?;
        if let Some(ref_bytes) =
            read_optional_regular_under_dir(common_dir, rel, MAX_GIT_META_BYTES)?
        {
            hasher.update(b"SYMREF\0");
            hasher.update(&ref_bytes);
        }
    }
    match std::fs::symlink_metadata(common_dir.join("packed-refs")) {
        Ok(packed_meta) if packed_meta.file_type().is_file() => {
            hasher.update(b"PACKED\0");
            hash_metadata(&mut hasher, &packed_meta);
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }
    match std::fs::symlink_metadata(git_dir.join("index")) {
        Ok(index_meta) if index_meta.file_type().is_file() => {
            hasher.update(b"INDEX\0");
            hash_metadata(&mut hasher, &index_meta);
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }
    Ok(hex::encode(hasher.finalize()))
}

fn worktree_tree_fingerprint(
    worktree: &std::path::Path,
) -> Result<String, crate::error::Rejection> {
    let mut visited = 0usize;
    worktree_tree_fingerprint_with_cap(worktree, MAX_ADOPT_TREE_ENTRIES, &mut visited)
}

#[cfg(unix)]
fn walk_tree_fingerprint_dir(
    dir_fd: std::os::fd::OwnedFd,
    prefix: &std::path::Path,
    depth: usize,
    max_entries: usize,
    visited: &mut usize,
    hasher: &mut sha2::Sha256,
) -> Result<(), crate::error::Rejection> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
    use sha2::Digest;
    use std::os::unix::ffi::OsStrExt;

    let dir_flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut names: Vec<std::ffi::CString> = Vec::new();
    {
        for entry in rustix::fs::Dir::read_from(&dir_fd).map_err(|_| unsupported())? {
            let entry = entry.map_err(|_| unsupported())?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            if prefix.as_os_str().is_empty() && name == c".git" {
                continue;
            }
            *visited += 1;
            if *visited > max_entries {
                return Err(invalid());
            }
            names.push(name.to_owned());
        }
    }
    names.sort();
    // `Dir` handle is dropped before recursing; at most one FD per depth level (`O(depth <= 32)`).
    for name in names {
        let rel = prefix.join(std::ffi::OsStr::from_bytes(name.as_bytes()));
        let stat = statat(&dir_fd, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| unsupported())?;
        hasher.update(b"E\0");
        hasher.update(rel.as_os_str().as_encoded_bytes());
        hasher.update([0]);
        hasher.update(stat.st_mode.to_le_bytes());
        hasher.update(stat.st_size.to_le_bytes());
        hasher.update(stat.st_mtime.to_le_bytes());
        hasher.update(stat.st_mtime_nsec.to_le_bytes());
        hasher.update(stat.st_ctime.to_le_bytes());
        hasher.update(stat.st_ctime_nsec.to_le_bytes());
        hasher.update(stat.st_dev.to_le_bytes());
        hasher.update(stat.st_ino.to_le_bytes());
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            if depth + 1 > MAX_ADOPT_TREE_DEPTH {
                return Err(invalid());
            }
            let child_fd = openat(&dir_fd, name.as_c_str(), dir_flags, Mode::empty())
                .map_err(|_| unsupported())?;
            walk_tree_fingerprint_dir(child_fd, &rel, depth + 1, max_entries, visited, hasher)?;
        }
    }
    Ok(())
}

/// Off-lock `O_NOFOLLOW | O_DIRECTORY | O_NONBLOCK` metadata-only worktree tree fingerprint.
/// Aborts immediately during `read_dir` enumeration BEFORE pushing or sorting once `max_entries` is exceeded.
/// Keeps at most `O(depth <= 32)` open FDs, never opens regular files or FIFOs, and never runs inside the SQLite writer tx.
#[cfg(unix)]
fn worktree_tree_fingerprint_with_cap(
    worktree: &std::path::Path,
    max_entries: usize,
    visited_out: &mut usize,
) -> Result<String, crate::error::Rejection> {
    use sha2::Digest;

    let root_fd = open_dir_nofollow_from_root(worktree)?;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-adopt-tree-v2\0");
    walk_tree_fingerprint_dir(
        root_fd,
        std::path::Path::new(""),
        0,
        max_entries,
        visited_out,
        &mut hasher,
    )?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(not(unix))]
fn worktree_tree_fingerprint_with_cap(
    worktree: &std::path::Path,
    max_entries: usize,
    visited_out: &mut usize,
) -> Result<String, crate::error::Rejection> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-adopt-tree-v2\0");
    let mut stack = vec![(worktree.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let mut entries: Vec<(std::ffi::OsString, std::path::PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(|_| unsupported())? {
            let entry = entry.map_err(|_| unsupported())?;
            let name = entry.file_name();
            if dir == worktree && name == ".git" {
                continue;
            }
            visited += 1;
            *visited_out = visited;
            if visited > max_entries {
                return Err(invalid());
            }
            entries.push((name, entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, path) in entries {
            let rel = path.strip_prefix(worktree).map_err(|_| unsupported())?;
            let meta = std::fs::symlink_metadata(&path).map_err(|_| unsupported())?;
            hasher.update(b"E\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update([0]);
            hash_metadata(&mut hasher, &meta);
            if meta.file_type().is_dir() {
                if depth + 1 > MAX_ADOPT_TREE_DEPTH {
                    return Err(invalid());
                }
                stack.push((path, depth + 1));
            }
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Off-lock verification of `AdoptEvidence` under a live [`AdoptWorkspaceFenceGuard`] before entering
/// the SQLite writer tx: verifies `tree_fingerprint` first, then `snapshot_fingerprint`, and confirms the fence is held.
pub async fn verify_adopt_evidence_off_lock(
    evidence: &AdoptEvidence,
    fence: &AdoptWorkspaceFenceGuard,
) -> Result<(), crate::error::Rejection> {
    use crate::mesh::bundle::EditFence;
    let rev = evidence.observed_node_revision.unwrap_or(0);
    fence.still_held().map_err(|_| revision_conflict(rev))?;
    let Some(expected_tree) = evidence.tree_fingerprint.clone() else {
        return Ok(());
    };
    let (Some(worktree), Some(git_dir)) =
        (evidence.workspace_path.clone(), evidence.git_dir.clone())
    else {
        return Err(revision_conflict(rev));
    };
    let wt_for_tree = worktree.clone();
    let current_tree = tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree))
        .await
        .map_err(|_| revision_conflict(rev))?
        .map_err(|_| revision_conflict(rev))?;
    if current_tree != expected_tree {
        return Err(revision_conflict(rev));
    }
    if let Some(expected_fp) = evidence.snapshot_fingerprint.as_deref() {
        let live =
            resolve_validated_git_dirs(&worktree, None).map_err(|_| revision_conflict(rev))?;
        if live.git_dir != git_dir {
            return Err(revision_conflict(rev));
        }
        let current_fp = adopt_fence_fingerprint(&worktree, &live.git_dir, &live.common_dir)
            .map_err(|_| revision_conflict(rev))?;
        if current_fp != expected_fp {
            return Err(revision_conflict(rev));
        }
    }
    fence.still_held().map_err(|_| revision_conflict(rev))?;
    Ok(())
}

/// Builds a sealed scratch `GIT_DIR` with a static trusted `config` (zero repo config bytes read),
/// bounded non-blocking copies of `HEAD`/`index`/`packed-refs`, empty `info/`, and read-only links to `objects`/`refs`.
fn build_sealed_git_dir(
    sealed_dir: &std::path::Path,
    git_dir: &std::path::Path,
    common_dir: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    if sealed_dir.exists() {
        std::fs::remove_dir_all(sealed_dir).map_err(|_| unsupported())?;
    }
    std::fs::create_dir_all(sealed_dir.join("info")).map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("config"), SEALED_GIT_CONFIG).map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("info/attributes"), b"").map_err(|_| unsupported())?;
    std::fs::write(sealed_dir.join("info/exclude"), b"").map_err(|_| unsupported())?;

    let head_bytes = read_regular_file_bounded(&git_dir.join("HEAD"), MAX_GIT_META_BYTES)?;
    if let Ok(head_str) = std::str::from_utf8(&head_bytes)
        && let Some(symref) = head_str.trim().strip_prefix("ref:")
    {
        let rel = validate_symref_rel_path(symref.trim())?;
        let _ = read_optional_regular_under_dir(common_dir, rel, MAX_GIT_META_BYTES)?;
    }
    std::fs::write(sealed_dir.join("HEAD"), &head_bytes).map_err(|_| unsupported())?;

    match std::fs::symlink_metadata(git_dir.join("index")) {
        Ok(meta) if meta.file_type().is_file() => {
            let (index_bytes, mtime) =
                read_regular_file_bounded_with_mtime(&git_dir.join("index"), MAX_GIT_INDEX_BYTES)?;
            let target = sealed_dir.join("index");
            let mut file = std::fs::File::create(&target).map_err(|_| unsupported())?;
            std::io::Write::write_all(&mut file, &index_bytes).map_err(|_| unsupported())?;
            if let Some(modified) = mtime {
                let _ = file.set_modified(modified);
            }
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }

    match std::fs::symlink_metadata(common_dir.join("packed-refs")) {
        Ok(meta) if meta.file_type().is_file() => {
            let packed = read_regular_file_bounded(
                &common_dir.join("packed-refs"),
                MAX_GIT_PACKED_REFS_BYTES,
            )?;
            std::fs::write(sealed_dir.join("packed-refs"), &packed).map_err(|_| unsupported())?;
        }
        Ok(_) => return Err(unsupported()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(unsupported()),
    }

    let objects = common_dir.join("objects");
    let refs = common_dir.join("refs");
    require_real_dir(&objects)?;
    require_real_dir(&refs)?;
    link_sealed_git_dir(&objects, &sealed_dir.join("objects"))?;
    link_sealed_git_dir(&refs, &sealed_dir.join("refs"))
}

#[cfg(unix)]
fn link_sealed_git_dir(
    target: &std::path::Path,
    link: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    std::os::unix::fs::symlink(target, link).map_err(|_| unsupported())
}

#[cfg(not(unix))]
fn link_sealed_git_dir(
    _target: &std::path::Path,
    _link: &std::path::Path,
) -> Result<(), crate::error::Rejection> {
    Err(unsupported())
}

struct AdoptSandboxDir(std::path::PathBuf);

impl AdoptSandboxDir {
    fn new() -> std::io::Result<Self> {
        let raw = std::env::temp_dir().join(format!("akort-adopt-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(raw.join("scratch"))?;
        std::fs::create_dir_all(raw.join("ro/home"))?;
        std::fs::create_dir_all(raw.join("ro/xdg"))?;
        let canon = std::fs::canonicalize(&raw)?;
        Ok(Self(canon))
    }

    fn scratch(&self) -> std::path::PathBuf {
        self.0.join("scratch")
    }

    fn ro_dir(&self) -> std::path::PathBuf {
        self.0.join("ro")
    }

    fn sealed_git_dir(&self) -> std::path::PathBuf {
        self.0.join("ro/sealed.git")
    }
}

impl Drop for AdoptSandboxDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ProcessGroupGuard {
    contained: crate::containment::ContainedChild,
    exited: bool,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if !self.exited {
            self.contained.kill_process_group();
        }
    }
}

fn adopt_git_argv(args: &[&str]) -> Vec<std::ffi::OsString> {
    let extra_overrides = [
        "core.quotePath=false",
        "core.autocrlf=false",
        "status.submoduleSummary=false",
        "extensions.worktreeConfig=false",
    ];
    let mut argv = Vec::with_capacity(
        (crate::mesh::git::CONFIG_OVERRIDES.len() + extra_overrides.len()) * 2 + args.len() + 1,
    );
    argv.push("--no-replace-objects".into());
    for setting in crate::mesh::git::CONFIG_OVERRIDES
        .iter()
        .chain(extra_overrides.iter())
    {
        argv.push("-c".into());
        argv.push((*setting).into());
    }
    argv.extend(args.iter().map(std::ffi::OsString::from));
    argv
}

/// Runs a read-only git command against the sealed scratch `GIT_DIR` inside Akort containment
/// (`GitSandbox` cgroup+bwrap when a delegated cgroup is active, otherwise `containment::launch_contained` bwrap sandbox)
/// with trusted `mesh::git::CONFIG_OVERRIDES`, zero repo config access, bounded stdout, and process-group/cgroup kill on timeout.
async fn run_contained_adopt_git(
    daemon: &crate::daemon::AkortDaemon,
    worktree: &std::path::Path,
    common_dir: &std::path::Path,
    sandbox_dir: &AdoptSandboxDir,
    args: &[&str],
) -> Result<Vec<u8>, crate::error::Rejection> {
    use crate::containment::{
        ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained,
    };
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    let policy = ContainmentPolicy::new()
        .with_allow_uncontained_local_workers(daemon.allow_uncontained_local_workers());
    let scratch = sandbox_dir.scratch();
    let ro_dir = sandbox_dir.ro_dir();
    let sealed_dir = sandbox_dir.sealed_git_dir();
    let objects_dir = common_dir.join("objects");
    let refs_dir = common_dir.join("refs");

    // Require full cgroup + bwrap containment via `mesh::git::GitSandbox` whenever a delegated cgroup is active.
    if crate::mesh::lane_process::CgroupRoot::get().is_ok() {
        let launcher = crate::mesh::lane_process::LaneLauncher::new(daemon.mesh())
            .map_err(|_| unsupported())?;
        let sandbox = crate::mesh::git::GitSandbox::new(
            policy,
            daemon.state_dir(),
            launcher,
            daemon.mesh().clock().clone(),
        )
        .map_err(|_| unsupported())?;
        let mut git =
            crate::mesh::git::ContainedGit::user_read(&sandbox, &sealed_dir, &scratch, &ro_dir)
                .with_work_tree(worktree);
        for ro_sub in [&objects_dir, &refs_dir] {
            if !ro_sub.starts_with(worktree) {
                git = git.with_ro(ro_sub);
            }
        }
        let limits = crate::mesh::git::GitLimits {
            command_timeout: ADOPT_GIT_TIMEOUT,
            ..crate::mesh::git::GitLimits::default()
        };
        let mut full_args = vec![
            "--no-replace-objects",
            "-c",
            "core.quotePath=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "status.submoduleSummary=false",
            "-c",
            "extensions.worktreeConfig=false",
        ];
        full_args.extend_from_slice(args);
        let output = git
            .with_limits(limits)
            .run(&full_args)
            .await
            .map_err(|_| unsupported())?;
        if !output.success() {
            return Err(unsupported());
        }
        if output.stdout.len() > MAX_ADOPT_GIT_STDOUT_BYTES {
            return Err(invalid());
        }
        return Ok(output.stdout);
    }

    let socket_dir =
        ensure_agent_socket_dir(daemon.state_dir(), "akort-adopt").map_err(|_| unsupported())?;
    let mut spec = WorkerSandboxSpec::new("akort-adopt", &scratch, &socket_dir)
        .with_env_allowlist(["PATH", "LANG", "LC_ALL", "TZ"])
        .with_extra_env("HOME", ro_dir.join("home").to_string_lossy().into_owned())
        .with_extra_env(
            "XDG_CONFIG_HOME",
            ro_dir.join("xdg").to_string_lossy().into_owned(),
        )
        .with_extra_env("GIT_CONFIG_NOSYSTEM", "1")
        .with_extra_env("GIT_CONFIG_GLOBAL", "/dev/null")
        .with_extra_env("GIT_ATTR_NOSYSTEM", "1")
        .with_extra_env("GIT_NO_REPLACE_OBJECTS", "1")
        .with_extra_env("GIT_NO_LAZY_FETCH", "1")
        .with_extra_env("GIT_TERMINAL_PROMPT", "0")
        .with_extra_env("GIT_OPTIONAL_LOCKS", "0")
        .with_extra_env("GIT_DIR", sealed_dir.to_string_lossy().into_owned())
        .with_extra_env("GIT_WORK_TREE", worktree.to_string_lossy().into_owned())
        .with_allowed_ro_path(&ro_dir)
        .with_allowed_ro_path(worktree);
    for ro_sub in [&objects_dir, &refs_dir] {
        if !ro_sub.starts_with(worktree) {
            spec = spec.with_allowed_ro_path(ro_sub);
        }
    }
    if let Some(parent) = worktree.parent() {
        spec = spec.with_extra_env(
            "GIT_CEILING_DIRECTORIES",
            parent.to_string_lossy().into_owned(),
        );
    }

    let argv = adopt_git_argv(args);
    let io = SpawnIo {
        stdin: Stdio::null(),
        stdout: Stdio::piped(),
        stderr: Stdio::null(),
    };
    let contained =
        launch_contained(&policy, &spec, "git", &argv, io).map_err(|_| unsupported())?;
    let mut guard = ProcessGroupGuard {
        contained,
        exited: false,
    };
    let stdout_pipe = guard
        .contained
        .child
        .stdout
        .take()
        .ok_or_else(unsupported)?;

    let read_and_wait = async {
        let mut stdout = Vec::new();
        let mut limited = stdout_pipe.take((MAX_ADOPT_GIT_STDOUT_BYTES + 1) as u64);
        limited
            .read_to_end(&mut stdout)
            .await
            .map_err(|_| unsupported())?;
        if stdout.len() > MAX_ADOPT_GIT_STDOUT_BYTES {
            guard.contained.kill_process_group();
            let _ = guard.contained.child.wait().await;
            guard.exited = true;
            return Err(invalid());
        }
        let status = guard
            .contained
            .child
            .wait()
            .await
            .map_err(|_| unsupported())?;
        guard.exited = true;
        if !status.success() {
            return Err(unsupported());
        }
        Ok(stdout)
    };
    match tokio::time::timeout(ADOPT_GIT_TIMEOUT, read_and_wait).await {
        Ok(result) => result,
        Err(_) => {
            guard.contained.kill_process_group();
            let _ = guard.contained.child.wait().await;
            guard.exited = true;
            Err(unsupported())
        }
    }
}

/// Resolves `agent_id`'s workspace off the writer lock, acquires an exclusive per-worktree [`AdoptWorkspaceFenceGuard`],
/// and reads contained, sealed, deadline-bounded git evidence while holding that fence.
pub async fn collect_adopt_evidence(
    daemon: &crate::daemon::AkortDaemon,
    agent_id: &str,
    node_id: Option<&str>,
) -> Result<(AdoptEvidence, std::sync::Arc<AdoptWorkspaceFenceGuard>), crate::error::Rejection> {
    use crate::mesh::bundle::EditFence;
    let Some(workspaces) = daemon.workspaces().cloned() else {
        return Err(unsupported());
    };
    let (workspace_id, worktree, project_id, observed_node_revision, observed_agent_stamp) = daemon
        .read(|state| {
            let Some(ws_id) = crate::harness::workspace::agent_workspace_id(state, agent_id) else {
                return Err(unsupported());
            };
            let path = workspaces
                .resolve_agent(state, agent_id)
                .map_err(|_| unsupported())?;
            let mission_id = node_id
                .and_then(|id| state.internal.nodes.get(id).map(|m| m.mission_id.as_str()))
                .or_else(|| {
                    state
                        .internal
                        .agents
                        .get(agent_id)
                        .map(|m| m.mission_id.as_str())
                });
            let project_id = mission_id
                .and_then(|mid| state.get::<v1::Mission>(mid))
                .map(|m| m.project_id.clone())
                .filter(|id| !id.is_empty());
            let node_rev = node_id.and_then(|id| state.get::<v1::PlanNode>(id).map(|n| n.revision));
            let agent_stamp = agent_adopt_stamp(state, agent_id);
            Ok((ws_id, path, project_id, node_rev, agent_stamp))
        })?;
    let bound_root = match project_id {
        Some(pid) => daemon
            .query_ledger(move |sql| Ok(crate::docs::bound_root(sql, &pid)?))
            .await
            .map_err(|_| unsupported())?,
        None => None,
    };
    let worktree = std::fs::canonicalize(&worktree).map_err(|_| unsupported())?;
    let dirs = resolve_validated_git_dirs(&worktree, bound_root.as_deref())?;
    reject_submodules_root(&worktree)?;
    let fence = acquire_adopt_workspace_fence_with_git(
        &worktree,
        Some(&dirs.git_dir),
        Some(&dirs.common_dir),
    )
    .await?;
    fence
        .still_held()
        .map_err(|_| revision_conflict(observed_node_revision.unwrap_or(0)))?;
    let fence_before = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    let wt_for_tree_before = worktree.clone();
    let tree_before =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_before))
            .await
            .map_err(|_| unsupported())??;

    let sandbox_dir = AdoptSandboxDir::new().map_err(|_| unsupported())?;
    build_sealed_git_dir(
        &sandbox_dir.sealed_git_dir(),
        &dirs.git_dir,
        &dirs.common_dir,
    )?;

    let head = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &["rev-parse", "--verify", "HEAD"],
    )
    .await?;
    let head = std::str::from_utf8(&head)
        .map_err(|_| unsupported())?
        .trim()
        .to_owned();
    if akort_proto::validate_git_sha("head_sha", &head).is_err() {
        return Err(unsupported());
    }

    let staged = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &["ls-files", "--stage", "-z"],
    )
    .await?;
    reject_gitlinks_in_listing(&staged)?;

    let head_tree = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &["ls-tree", "-r", "-z", "HEAD"],
    )
    .await?;
    reject_gitlinks_in_listing(&head_tree)?;

    let status = run_contained_adopt_git(
        daemon,
        &worktree,
        &dirs.common_dir,
        &sandbox_dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=dirty",
        ],
    )
    .await?;
    let dirty_paths = parse_adopt_status(&status)?;

    let wt_for_tree_after = worktree.clone();
    let tree_after =
        tokio::task::spawn_blocking(move || worktree_tree_fingerprint(&wt_for_tree_after))
            .await
            .map_err(|_| unsupported())??;
    let fence_after = adopt_fence_fingerprint(&worktree, &dirs.git_dir, &dirs.common_dir)?;
    fence
        .still_held()
        .map_err(|_| revision_conflict(observed_node_revision.unwrap_or(0)))?;
    if fence_before != fence_after || tree_before != tree_after {
        return Err(revision_conflict(observed_node_revision.unwrap_or(0)));
    }
    let evidence = AdoptEvidence {
        head_sha: head,
        dirty_paths,
        workspace_id: Some(workspace_id),
        workspace_path: Some(worktree),
        git_dir: Some(dirs.git_dir),
        snapshot_fingerprint: Some(fence_after),
        tree_fingerprint: Some(tree_after),
        observed_node_revision,
        observed_agent_stamp,
        fence_required: true,
    };
    Ok((evidence, fence))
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
    tx.wake_outbox();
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
    let linked = tx.get::<v1::PullRequest>(&id).cloned();
    let relinked = linked.is_some();
    let mut pr = linked.unwrap_or_else(|| v1::PullRequest {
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
    if relinked {
        pr_order::on_relinked(tx, &lane_id, &id);
    } else {
        pr_order::on_linked(tx, &lane_id, &id);
    }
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
    let payload = serde_json::to_vec(&crate::pr_sync::ForgeApprovePayload {
        pr_id: pr_id.clone(),
        head_sha: request.head_sha.clone(),
    })
    .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.enqueue(
        format!("forge:approve:{pr_id}:{}:{rev}", request.head_sha),
        crate::pr_sync::OUTBOX_KIND_FORGE_APPROVE,
        ("prs", &pr_id),
        payload,
    );
    tx.wake_outbox();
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

const MAX_PR_REPLY_BYTES: usize = 64 * 1024;

pub(crate) fn reply(tx: &mut Tx, request: &v1::ReplyRequest) -> Decision {
    let consumer = target(&request.meta)?.clone();
    let msg_ref = request.message_ref.as_ref().ok_or_else(invalid)?;
    if msg_ref.id.is_empty() {
        return Err(invalid());
    }
    let body = if msg_ref.kind == STAGED_BATCH_KIND {
        let bytes = read_sealed(tx, msg_ref, v1::StagePurpose::MessageBody, &consumer)?;
        if bytes.len() > MAX_PR_REPLY_BYTES {
            return Err(invalid());
        }
        String::from_utf8(bytes).map_err(|_| invalid())?
    } else {
        if !msg_ref.environment_id.is_empty() && msg_ref.environment_id != tx.env {
            return Err(invalid());
        }
        let prefix = format!("{}/", msg_ref.id);
        let mut chunks: Vec<&v1::Chunk> = tx
            .rows::<v1::Chunk>()
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(_, chunk)| chunk)
            .collect();
        let artifact_kind = matches!(msg_ref.kind.as_str(), "artifact" | "artifacts");
        if let Some(mission) = crate::authz::canonical_agent_mission(tx.state(), tx.actor)
            && (artifact_kind || !chunks.is_empty())
        {
            let readable = tx.get::<v1::Artifact>(&msg_ref.id).is_some_and(|artifact| {
                crate::authz::artifact_readable_by_mission(
                    tx.state(),
                    Some(tx.transcripts()),
                    mission,
                    tx.actor,
                    artifact,
                )
            });
            if !readable {
                return Err(issue(IssueCode::PermissionDenied));
            }
        }
        if chunks.is_empty() {
            if msg_ref.id.len() > MAX_PR_REPLY_BYTES {
                return Err(invalid());
            }
            msg_ref.id.clone()
        } else {
            chunks.sort_by_key(|chunk| chunk.ordinal);
            let total = chunks
                .iter()
                .try_fold(0usize, |acc, chunk| acc.checked_add(chunk.data.len()))
                .filter(|total| *total <= MAX_PR_REPLY_BYTES)
                .ok_or_else(invalid)?;
            let mut bytes = Vec::with_capacity(total);
            for chunk in &chunks {
                bytes.extend_from_slice(&chunk.data);
            }
            String::from_utf8(bytes).map_err(|_| invalid())?
        }
    };
    let (mut thread, pr) = resolve_review_thread_and_pr(tx, &request.thread_id, &consumer)?;
    if request.head_sha != pr.head_sha {
        return Err(issue(IssueCode::StaleTurn));
    }
    thread.comment_count += 1;
    let rev = bump(&mut thread.r#ref);
    let result = thread.r#ref.clone();
    let payload = serde_json::to_vec(&crate::pr_sync::ForgeReplyPayload {
        pr_id: thread.pr_id.clone(),
        thread_id: request.thread_id.clone(),
        head_sha: request.head_sha.clone(),
        body,
    })
    .map_err(|_| issue(IssueCode::Unsupported))?;
    let pr_id = thread.pr_id.clone();
    tx.put(thread);
    tx.enqueue(
        format!("forge:reply:{}:{rev}", request.thread_id),
        crate::pr_sync::OUTBOX_KIND_FORGE_REPLY,
        ("prs", &pr_id),
        payload,
    );
    tx.wake_outbox();
    Ok(Accepted::completed(rev, result))
}

pub(crate) fn resolve_thread(tx: &mut Tx, request: &v1::ResolveThreadRequest) -> Decision {
    let consumer = target(&request.meta)?;
    let (mut thread, mut pr) = resolve_review_thread_and_pr(tx, &request.thread_id, consumer)?;
    let was_resolved = thread.resolved;
    let pr_id = thread.pr_id.clone();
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
    let payload = serde_json::to_vec(&crate::pr_sync::ForgeResolvePayload {
        pr_id: pr_id.clone(),
        thread_id: request.thread_id.clone(),
        resolved: request.resolved,
    })
    .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.enqueue(
        format!(
            "forge:resolve:{}:{}:{rev}",
            request.thread_id, request.resolved
        ),
        crate::pr_sync::OUTBOX_KIND_FORGE_RESOLVE,
        ("prs", &pr_id),
        payload,
    );
    tx.wake_outbox();
    Ok(Accepted::completed(rev, result))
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

    let speculative_deps = pipelining::launch::compaction_blockers(tx, &ids)?;
    if speculative_deps > 0 {
        return Err(gate_blocked(
            tx.make_ref("speculative_deps", &request.milestone_id, 0),
            speculative_deps,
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
        let node_mission = tx
            .internal_ref()
            .nodes
            .get(&node.id)
            .map(|m| m.mission_id.clone());
        tx.remove::<v1::PlanNode>(&node.id);
        tx.internal().nodes.remove(&node.id);
        tx.internal().node_design_adoption.remove(&node.id);
        tx.internal().lane_pr_order.remove(&node.id);
        tx.sql
            .execute(
                "DELETE FROM meta WHERE key = ?1",
                params![adopt_epoch_key(&node.id)],
            )
            .map_err(|_| unsupported())?;
        if let Some(plan_id) = node_mission {
            crate::design::gate::cleanup_compacted_node_meta(tx, &plan_id, &node.id)?;
        }
    }
    pipelining::launch::on_compacted(tx, &ids)?;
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
            lane_process::test_launcher(&runtime, crate::SHIM_ENTRY),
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

    #[test]
    fn adopt_tree_fingerprint_aborts_during_enumeration_over_cap() {
        assert_eq!(super::MAX_ADOPT_TREE_ENTRIES, 65_536);
        let dir = std::env::temp_dir().join(format!("akort-tree-cap-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("dir");
        let canon = std::fs::canonicalize(&dir).expect("canon");
        for i in 0..256 {
            std::fs::write(canon.join(format!("f-{i:04}.txt")), b"x").expect("write");
        }
        let mut visited = 0usize;
        let err = super::worktree_tree_fingerprint_with_cap(&canon, 64, &mut visited)
            .expect_err("must abort over cap");
        assert_eq!(
            err.issue().code,
            Some(akort_proto::v1::IssueCode::InvalidArgument as i32)
        );
        assert_eq!(
            visited, 65,
            "must abort immediately on entry cap+1 during enumeration before reading or sorting remaining entries"
        );
        let _ = std::fs::remove_dir_all(&canon);
    }

    #[tokio::test]
    async fn adopt_fence_failed_setup_cleans_up_weak_slot() {
        let dir = std::env::temp_dir().join(format!("akort-fence-fail-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("dir");
        let canon = std::fs::canonicalize(&dir).expect("canon");
        let missing_git = canon.join("does-not-exist-git");
        let err = super::acquire_adopt_workspace_fence_with_git(&canon, Some(&missing_git), None)
            .await
            .expect_err("watch setup on missing git_dir must fail");
        assert_eq!(
            err.issue().code,
            Some(akort_proto::v1::IssueCode::Unsupported as i32)
        );
        assert!(
            !super::adopt_fence_slot_present(&canon),
            "failed fence setup must immediately drop slot and remove weak map entry"
        );
        let _ = std::fs::remove_dir_all(&canon);
    }
}
