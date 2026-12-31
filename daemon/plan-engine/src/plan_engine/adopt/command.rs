use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::fingerprint::adopt_fence_fingerprint;
use super::git_dirs::resolve_validated_git_dirs;
use crate::error::{gate_blocked, invalid, issue, not_found, revision_conflict, unsupported};
use crate::fsutil::canonical_path;
use crate::ledger::canonical_scope;
use crate::mission::mission_of_agent;
use crate::plan_engine::nodes::{live_node, put_node, set_node_owner};
use crate::plan_engine::{grants, pipelining};
use crate::process;
use crate::state::{DaemonState, agent_state};
use crate::storage::Tx;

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
#[doc(hidden)]
pub const ADOPT_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
#[doc(hidden)]
pub const MAX_ADOPT_GIT_STDOUT_BYTES: usize = 4 << 20;

pub(crate) fn adopt_epoch_key(node_id: &str) -> String {
    format!("{ADOPT_OWNER_EPOCH_META_PREFIX}{node_id}")
}

pub(crate) fn mission_owner_stamp(state: &DaemonState, mission_id: &str) -> String {
    let (epoch, env) = state
        .internal
        .missions
        .get(mission_id)
        .map_or((0, ""), |meta| {
            (meta.owner_epoch, meta.owner_environment_id.as_str())
        });
    format!("{epoch}:{env}")
}

pub(crate) fn clear_adoption_baseline(
    tx: &mut Tx,
    node_id: &str,
) -> Result<(), crate::error::Rejection> {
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

#[doc(hidden)]
pub fn read_adoption_stamp(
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

#[doc(hidden)]
pub fn adoption_stamp_valid(
    state: &DaemonState,
    mission_id: &str,
    node_id: &str,
    recorded: Option<&str>,
) -> bool {
    current_adoption(state, node_id).is_some()
        && recorded == Some(mission_owner_stamp(state, mission_id).as_str())
}

/// Unified check across admission and writer tx: live adoption record exists AND its SQL owner-epoch stamp matches current mission ownership (missing stamp fails closed).
#[doc(hidden)]
pub fn has_live_adoption_with_stamp(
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

#[doc(hidden)]
pub fn agent_adopt_stamp(state: &DaemonState, agent_id: &str) -> Option<String> {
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
    crate::design::gate::check_design_gate_for_adopt(tx, &node, request.agent_id, &scope)?;
    let dirty_snapshot = if workspace_shared(tx.state(), request.agent_id) {
        dirty
    } else {
        Vec::new()
    };
    let owner_stamp = mission_owner_stamp(tx.state(), request.mission_id);
    let node_rev = node.revision;
    let owner_changes = node.owner != request.agent_id;
    set_node_owner(tx, &mut node, request.agent_id.to_owned());
    let node_id = node.id.clone();
    put_node(tx, node);
    if owner_changes {
        process::lane_adopted(tx, &node_id);
    }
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

fn is_live_agent(agent: &v1::Agent) -> bool {
    !matches!(
        agent_state(agent),
        Some(v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped)
    )
}

/// Shared unless the agent's checkout or workspace is exclusive to it among live agents.
fn workspace_shared(state: &DaemonState, agent_id: &str) -> bool {
    use akort_daemon_mission::mission::checkout::folder_owner;

    use crate::harness::workspace::agent_workspace_id;

    if let Some(owner) = folder_owner(state, agent_id) {
        return state.rows::<v1::Agent>().iter().any(|(id, agent)| {
            id != agent_id && is_live_agent(agent) && folder_owner(state, id) == Some(owner)
        });
    }
    let Some(workspace) = agent_workspace_id(state, agent_id) else {
        return true;
    };
    state.rows::<v1::Agent>().iter().any(|(id, agent)| {
        id != agent_id
            && is_live_agent(agent)
            && folder_owner(state, id).is_none()
            && agent_workspace_id(state, id).as_deref() == Some(workspace.as_str())
    })
}

#[cfg(test)]
mod worktree_tests;
