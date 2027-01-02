//! Atomic one-shot plan DAG commit with pre-commit shape, disjoint-ownership, and CAS validation.

mod types;
mod validate;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;

pub use types::*;

use akort_proto::v1::{self, IssueCode};
use rusqlite::OptionalExtension;

use super::origin::{self, Mark};
use super::pipelining::{UnlockOn, hooks, store};
use super::{allocate_edge_storage_key, bump_structure, contracts, grants, lock_key, put_node};
use crate::authz::{self, ActorKind, BuiltInTool, CanonicalRole};
use crate::clock::ts;
use crate::daemon::Actor;
use crate::error::{Rejection, issue, revision_conflict};
use crate::state::{CommitDagMetrics, DaemonState, NodeMeta, NodeSpecMeta, agent_state};
use crate::storage::{Accepted, Tx};
use validate::validate_commit_dag;

const SINGLE_REPO_ERR: &str = "all nodes in a single-repo mission must share one canonical repo_id";

fn is_terminal_agent(state: Option<v1::AgentState>) -> bool {
    matches!(
        state,
        Some(v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped)
    )
}

pub(super) struct ResolvedAgentAuth {
    pub(super) agent_id: String,
    pub(super) role: CanonicalRole,
    pub(super) allow: Option<Vec<String>>,
}

pub(super) fn resolve_commit_dag_auth(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    mission_id: &str,
    now_ms: i64,
) -> Result<Option<ResolvedAgentAuth>, (IssueCode, String)> {
    let deny = |msg: &str| (IssueCode::PermissionDenied, msg.to_owned());
    if actor.device.is_empty() {
        return Err(deny("authenticated device_id is required"));
    }
    if state
        .get::<v1::Device>(&actor.device)
        .is_some_and(|d| d.revoked)
    {
        return Err(deny("device revoked"));
    }
    match &actor.kind {
        ActorKind::Owner | ActorKind::Device => Ok(None),
        ActorKind::Bridge { .. } => Err(deny("bridge actors cannot commit plan DAGs")),
        ActorKind::Agent {
            agent_id,
            role_key,
            mission_id: actor_mission,
            ..
        } => {
            if let Some(conn) = sql {
                authz::verify_actor_active_in_tx_at(conn, state, actor, now_ms)
                    .map_err(|s| deny(s.message()))?;
            }
            let agent = state
                .get::<v1::Agent>(agent_id)
                .ok_or_else(|| deny("agent not found"))?;
            if is_terminal_agent(agent_state(agent)) {
                return Err(deny("terminal agent cannot commit plan DAGs"));
            }
            let (role, allow) = match sql {
                Some(conn) => (
                    authz::effective_role_class(conn, role_key),
                    authz::role_allowlist(conn, role_key),
                ),
                None => (CanonicalRole::parse(role_key), None),
            };
            let role = role.ok_or_else(|| {
                (
                    IssueCode::PermissionDenied,
                    format!("unknown role {role_key:?}"),
                )
            })?;
            if !authz::capability_allowed(role, allow.as_deref(), BuiltInTool::PlanEdit) {
                return Err(deny("plan_edit capability required to commit plan DAGs"));
            }
            if authz::canonical_agent_mission(state, agent_id).is_some_and(|m| m != actor_mission) {
                return Err(deny("agent mission does not match canonical registry"));
            }
            if actor_mission != mission_id {
                return Err(deny("agent cannot commit plan DAGs for another mission"));
            }
            Ok(Some(ResolvedAgentAuth {
                agent_id: agent_id.clone(),
                role,
                allow,
            }))
        }
    }
}

/// Verifies caller is an active Owner, Device, or mission-scoped PlanEdit agent.
pub fn authorize_commit_dag(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    mission_id: &str,
    now_ms: i64,
) -> Result<(), (IssueCode, String)> {
    resolve_commit_dag_auth(sql, state, actor, mission_id, now_ms).map(|_| ())
}

fn validate_repo_id(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.trim() != raw || raw.len() > MAX_NODE_ID_BYTES {
        return Err("repo_id must be non-empty, trimmed, and <= 120 bytes".into());
    }
    Ok(raw.to_owned())
}

fn mission_existing_repo(state: &DaemonState, mission_id: &str) -> Option<String> {
    for node_id in state.internal.nodes.node_ids_for_mission(mission_id) {
        if !state.tables.plan_nodes.contains_key(node_id) {
            continue;
        }
        if let Some(meta) = state.internal.nodes.get(node_id)
            && !meta.repo_id.is_empty()
        {
            return Some(meta.repo_id.clone());
        }
        if let Some(spec) = state.internal.node_specs.get(node_id)
            && !spec.repo_id.is_empty()
        {
            return Some(spec.repo_id.clone());
        }
    }
    None
}

pub(super) fn resolve_canonical_repo(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    mission: &v1::Mission,
    input: &CommitDagInput,
) -> Result<String, (IssueCode, String)> {
    let inv = |msg: String| (IssueCode::InvalidArgument, msg);
    let mut existing = mission_existing_repo(state, &input.mission_id);
    if existing.is_none()
        && let Some(conn) = sql
        && !mission.project_id.is_empty()
    {
        let bound_root: Option<String> = conn
            .query_row(
                "SELECT repo_root FROM project_repo_bindings WHERE project_id = ?1",
                rusqlite::params![&mission.project_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| {
                (
                    IssueCode::Unsupported,
                    "failed to query project_repo_bindings".into(),
                )
            })?;
        if bound_root.is_some() {
            for (other_mid, other_mission) in &state.tables.missions {
                if other_mid != &input.mission_id
                    && other_mission.project_id == mission.project_id
                    && let Some(repo) = mission_existing_repo(state, other_mid)
                {
                    existing = Some(repo);
                    break;
                }
            }
        }
    }
    let canonical = if let Some(repo) = existing {
        if let Some(req_repo) = input.repo_id.as_deref() {
            let valid = validate_repo_id(req_repo).map_err(inv)?;
            if valid != repo {
                return Err(inv(SINGLE_REPO_ERR.into()));
            }
        }
        repo
    } else if let Some(req_repo) = input.repo_id.as_deref() {
        validate_repo_id(req_repo).map_err(inv)?
    } else if let Some(first_repo) = input.nodes.first().and_then(|n| n.repo_id.as_deref())
        && input
            .nodes
            .iter()
            .all(|n| n.repo_id.as_deref() == Some(first_repo))
    {
        validate_repo_id(first_repo).map_err(inv)?
    } else {
        DEFAULT_REPO_ID.to_owned()
    };
    for node in &input.nodes {
        if let Some(nr) = node.repo_id.as_deref() {
            let valid = validate_repo_id(nr).map_err(inv)?;
            if valid != canonical {
                return Err(inv(SINGLE_REPO_ERR.into()));
            }
        }
    }
    Ok(canonical)
}

/// Pure read-only dry-run evaluation (never mutates state or receipts).
pub fn evaluate_dry_run(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    input: &CommitDagInput,
    now_ms: i64,
) -> CommitDagOutcome {
    match validate_commit_dag(sql, state, actor, input, now_ms) {
        Ok(v) => {
            let quote_refused = sql.and_then(|sql| {
                let quote = input.quote.as_deref();
                origin::of_request(sql, actor, &input.mission_id, quote, None).1
            });
            CommitDagOutcome::Accepted(CommitDagCommitted::from_validated(
                input,
                v.current_revision,
                true,
                v.eval.metrics.into(),
                v.ready_node_ids,
                v.committed_node_ids,
                quote_refused,
            ))
        }
        Err(rejected) => CommitDagOutcome::Rejected(*rejected),
    }
}

/// Validates and atomically applies a `commit_dag` inside a writer `Tx` (zero writes on rejection).
pub fn execute_commit_dag(
    tx: &mut Tx,
    actor: &Actor,
    input: &CommitDagInput,
    now_ms: i64,
) -> Result<(Accepted, CommitDagCommitted), (Rejection, Box<CommitDagRejected>)> {
    let validated = match validate_commit_dag(Some(tx.sql), tx.state(), actor, input, now_ms) {
        Ok(v) => v,
        Err(rejected) => {
            let mut rej = match rejected.current_revision {
                Some(rev) if rejected.code == IssueCode::RevisionConflict => revision_conflict(rev),
                _ => issue(rejected.code),
            };
            if rejected.diagnostics_total > 0 {
                rej = rej.with_count(rejected.diagnostics_total as u64);
            }
            return Err((rej, rejected));
        }
    };

    let write_failed = |step: &str, rejection: Rejection| {
        let code = rejection.code().unwrap_or(IssueCode::Unsupported);
        let detail = format!("failed to {step}");
        tracing::error!(mission = %input.mission_id, code = code.as_str_name(), "commit_dag rolled back: {detail}");
        let rejected = CommitDagRejected::simple(input, code, None, detail);
        (rejection, Box::new(rejected))
    };

    let existing_live_ids: Vec<String> = tx
        .internal_ref()
        .nodes
        .node_ids_for_mission(&input.mission_id)
        .filter(|id| tx.get::<v1::PlanNode>(id).is_some())
        .map(str::to_owned)
        .collect();
    debug_assert_eq!(existing_live_ids.len(), validated.existing_count);

    let actor_owner = match &actor.kind {
        ActorKind::Agent { agent_id, .. } => agent_id.clone(),
        _ => actor.principal.clone(),
    };
    let quote = input.quote.as_deref();
    let (requested, quote_refused) = origin::of_request(
        tx.sql,
        actor,
        &input.mission_id,
        quote,
        Some(&input.client_request_id),
    );
    for cnode in &validated.nodes {
        let mark = match &requested {
            Mark::Asked(_) => requested.clone(),
            Mark::Extra => origin::of_split(
                tx.state(),
                actor,
                &existing_live_ids,
                &cnode.repo_id,
                &cnode.owned_files,
            ),
        };
        let mut node = v1::PlanNode {
            id: cnode.id.clone(),
            revision: 1,
            kind: Some(cnode.kind as i32),
            owner: actor_owner.clone(),
            gate_ref: Some(tx.make_ref("lane_blockers", &cnode.id, 0)),
            title: Some(cnode.title.clone()),
            ..Default::default()
        };
        mark.stamp(&mut node);
        tx.internal().nodes.insert(
            cnode.id.clone(),
            NodeMeta {
                mission_id: input.mission_id.clone(),
                repo_id: cnode.repo_id.clone(),
                ..Default::default()
            },
        );
        tx.internal().node_specs.insert(
            cnode.id.clone(),
            NodeSpecMeta {
                spec: cnode.spec.clone(),
                summary: cnode.summary.clone(),
                repo_id: cnode.repo_id.clone(),
                planned_owned_files: cnode.owned_files.clone(),
                released_files: Default::default(),
            },
        );
        tx.put(node);
    }

    let mut pending_edge_keys = std::collections::BTreeSet::new();
    for (edge, &policy) in input.edges.iter().zip(&validated.edge_policies) {
        let edge_id = allocate_edge_storage_key(
            &tx.state().tables.edges,
            &pending_edge_keys,
            &edge.prerequisite_id,
            &edge.dependent_id,
        );
        pending_edge_keys.insert(edge_id.clone());
        tx.put(v1::Edge {
            r#ref: Some(tx.make_ref("edges", &edge_id, 1)),
            prerequisite_id: edge.prerequisite_id.clone(),
            dependent_id: edge.dependent_id.clone(),
            required_output: edge.required_output.clone(),
        });
        if policy == UnlockOn::CodeReady {
            store::put_edge_policy(tx, &edge_id, policy)
                .map_err(|rejection| write_failed("store the edge unlock policy", rejection))?;
        }
        bump_structure(tx, &edge.prerequisite_id);
        bump_structure(tx, &edge.dependent_id);
    }

    // Reserve unreleased planned paths in topological order so appends never jump ahead of deferred predecessors.
    let mut reserved_paths: Vec<(String, String)> = Vec::new();
    for &idx in &validated.eval.topo_order {
        if idx < validated.existing_count {
            if let Some(existing_id) = existing_live_ids.get(idx)
                && let Some((repo_id, paths)) =
                    grants::unreleased_planned_paths(tx.state(), existing_id)
            {
                for path in paths {
                    reserved_paths.push((repo_id.clone(), path));
                }
            }
            continue;
        }
        let cnode = &validated.nodes[idx - validated.existing_count];
        let mut to_acquire: Vec<&String> = Vec::new();
        for path in &cnode.owned_files {
            if grants::path_available_for_lock(tx.state(), &reserved_paths, &cnode.repo_id, path) {
                to_acquire.push(path);
            }
            reserved_paths.push((cnode.repo_id.clone(), path.clone()));
        }
        if to_acquire.is_empty() {
            continue;
        }
        let grant_ref = tx.make_ref("grants", &format!("commit-dag-{}", cnode.id), 1);
        tx.internal()
            .nodes
            .modify(&cnode.id, |meta| meta.ownership_version = 1);
        if let Some(mut node) = tx.get::<v1::PlanNode>(&cnode.id).cloned() {
            node.ownership_version = 1;
            put_node(tx, node);
        }
        for path in to_acquire {
            let key = lock_key(&cnode.repo_id, path);
            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", &key, 1)),
                repo_id: cnode.repo_id.clone(),
                canonical_path: path.clone(),
                holder_lane_id: cnode.id.clone(),
                ownership_version: 1,
                grant_ref: Some(grant_ref.clone()),
                acquired_at: Some(ts(tx.now)),
            });
        }
    }

    for c in &input.contracts {
        let id = contracts::contract_id(&input.mission_id, &c.name);
        let sig_id = c
            .signature_ref
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("contract:{}@{}", c.name, c.version));
        tx.put(v1::Contract {
            r#ref: Some(tx.make_ref("contracts", &id, c.version)),
            name: c.name.clone(),
            signature_ref: Some(tx.make_ref("contract_signatures", &sig_id, c.version)),
            publisher_node_id: c.publisher_node_id.clone(),
            version: c.version,
            mission_id: input.mission_id.clone(),
        });
        hooks::on_contract_published(tx, &input.mission_id, &c.name)
            .map_err(|rejection| write_failed("record the contract publication", rejection))?;
    }

    let new_revision = {
        let meta = tx
            .internal()
            .missions
            .entry(input.mission_id.clone())
            .or_default();
        meta.plan_revision += 1;
        meta.plan_revision
    };
    let metrics: CommitDagMetrics = validated.eval.metrics.into();
    let committed = CommitDagCommitted::from_validated(
        input,
        new_revision,
        false,
        metrics,
        validated.ready_node_ids,
        validated.committed_node_ids,
        quote_refused,
    );
    let dag_ref = tx.make_ref("plan_dags", &input.mission_id, new_revision);
    Ok((Accepted::intent(new_revision, Some(dag_ref)), committed))
}
