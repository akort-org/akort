//! CAS, shape, subtree, and disjoint-ownership validation for `commit_dag`.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1::{self, IssueCode, PlanNodeKind};
use serde_json::{Value, json};

use super::super::shape::{
    DagShapeInput, MAX_VALIDATE_DIAGNOSTICS, MAX_VALIDATE_INCIDENT_EDGE_VISITS, MAX_VALIDATE_NODES,
    MAX_VALIDATE_OWNERSHIP_BYTES, MAX_VALIDATE_OWNERSHIP_ENTRIES, MAX_VALIDATE_PATH_BYTES,
    MAX_VALIDATE_RESPONSE_BYTES, ShapeError, ShapeEvaluation, collect_node_owned_paths,
    evaluate_dag_shape, has_bit, truncate_utf8,
};
use super::super::{contracts, grants, is_node_archived, pipelining::UnlockOn};
use super::types::{CommitDagInput, CommitDagRejected, DEFAULT_REPO_ID, MAX_NODE_ID_BYTES};
use super::{resolve_canonical_repo, resolve_commit_dag_auth};
use crate::authz;
use crate::daemon::Actor;
use crate::state::DaemonState;

const REDACTED: &str = "<redacted>";

pub(super) struct PreparedNode {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) kind: PlanNodeKind,
    pub(super) spec: Option<String>,
    pub(super) summary: Option<String>,
    pub(super) repo_id: String,
    pub(super) owned_files: Vec<String>,
}

pub(super) struct ValidatedCommitDag {
    pub(super) current_revision: u64,
    pub(super) nodes: Vec<PreparedNode>,
    pub(super) eval: ShapeEvaluation,
    pub(super) existing_count: usize,
    pub(super) ready_node_ids: Vec<String>,
    pub(super) committed_node_ids: Vec<String>,
    /// Parallel to `CommitDagInput::edges`.
    pub(super) edge_policies: Vec<UnlockOn>,
}

/// Exact count of every diagnostic, keeping only those that fit the response bounds.
#[derive(Default)]
struct BoundedDiagnostics {
    items: Vec<Value>,
    total: usize,
    bytes: usize,
}

impl BoundedDiagnostics {
    const MAX_BYTES: usize = MAX_VALIDATE_RESPONSE_BYTES / 2;

    fn record(&mut self, build: impl FnOnce() -> Value) {
        self.total += 1;
        if self.items.len() >= MAX_VALIDATE_DIAGNOSTICS || self.bytes >= Self::MAX_BYTES {
            return;
        }
        let entry = build();
        let size = serde_json::to_string(&entry).map_or(usize::MAX, |s| s.len() + 1);
        if self.bytes.saturating_add(size) <= Self::MAX_BYTES {
            self.bytes += size;
            self.items.push(entry);
        }
    }
}

pub(super) fn validate_commit_dag(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    input: &CommitDagInput,
    now_ms: i64,
) -> Result<ValidatedCommitDag, Box<CommitDagRejected>> {
    let rej = |code, rev, msg: String| Box::new(CommitDagRejected::simple(input, code, rev, msg));
    let inv = |msg: String| rej(IssueCode::InvalidArgument, None, msg);

    if input.mission_id.is_empty() {
        return Err(inv("mission_id is required".into()));
    }
    if !input.dry_run && input.client_request_id.is_empty() {
        return Err(inv("client_request_id is required".into()));
    }
    let agent_auth = resolve_commit_dag_auth(sql, state, actor, &input.mission_id, now_ms)
        .map_err(|(code, msg)| rej(code, None, msg))?;
    let Some(mission) = state.get::<v1::Mission>(&input.mission_id) else {
        return Err(rej(
            IssueCode::NotFound,
            None,
            format!("mission {} not found", input.mission_id),
        ));
    };
    if mission.archived {
        return Err(rej(
            IssueCode::GateBlocked,
            None,
            format!("mission {} is archived", input.mission_id),
        ));
    }
    let current_revision = state
        .internal
        .missions
        .get(&input.mission_id)
        .map(|m| m.plan_revision)
        .unwrap_or(0);
    if input.expected_revision != current_revision {
        return Err(rej(
            IssueCode::RevisionConflict,
            Some(current_revision),
            format!(
                "expected plan_revision {}, current is {current_revision}",
                input.expected_revision
            ),
        ));
    }
    if input.nodes.is_empty() {
        return Err(inv("nodes must not be empty".into()));
    }
    let canonical_repo = resolve_canonical_repo(sql, state, mission, input)
        .map_err(|(code, msg)| rej(code, None, msg))?;

    let mut candidate_ids: BTreeSet<&str> = BTreeSet::new();
    let mut prepared_nodes: Vec<PreparedNode> = Vec::with_capacity(input.nodes.len());
    for node in &input.nodes {
        if node.id.is_empty()
            || node.id.trim() != node.id
            || node.id.len() > MAX_NODE_ID_BYTES
            || node.id.contains(['\n', '\r', '\0'])
        {
            return Err(inv(format!("invalid node id {:?}", node.id)));
        }
        if !candidate_ids.insert(node.id.as_str()) {
            return Err(inv(format!("duplicate node id {}", node.id)));
        }
        if state.tables.plan_nodes.contains_key(&node.id) {
            return Err(inv(format!("node {} already exists", node.id)));
        }
        if let Some(conn) = sql {
            let archived = is_node_archived(conn, &node.id).map_err(|_| {
                rej(
                    IssueCode::Unsupported,
                    None,
                    "failed to query archived_plan_nodes".into(),
                )
            })?;
            if archived {
                return Err(rej(
                    IssueCode::RevisionConflict,
                    None,
                    format!("node {} was previously archived", node.id),
                ));
            }
        }
        if node.title.trim().is_empty() {
            return Err(inv(format!("node {} title must not be empty", node.id)));
        }
        if !matches!(
            node.kind,
            PlanNodeKind::Seam | PlanNodeKind::Lane | PlanNodeKind::Build | PlanNodeKind::Review
        ) {
            return Err(inv(format!(
                "node {} has unsupported kind {}",
                node.id,
                node.kind.as_str_name()
            )));
        }
        let mut dedup_paths = BTreeSet::new();
        let mut owned_files = Vec::with_capacity(node.owned_files.len());
        for raw in &node.owned_files {
            let canonical = grants::bounded_canonical_path(raw).map_err(|_| {
                inv(format!(
                    "invalid owned_files path {:?} on node {}",
                    raw, node.id
                ))
            })?;
            if dedup_paths.insert(canonical.clone()) {
                owned_files.push(canonical);
            }
        }
        prepared_nodes.push(PreparedNode {
            id: node.id.clone(),
            title: node.title.clone(),
            kind: node.kind,
            spec: node.spec.clone(),
            summary: node.summary.clone(),
            repo_id: canonical_repo.clone(),
            owned_files,
        });
    }

    let (mut existing_meta_ids, mut node_ids, mut kinds, mut node_repos) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut paths_by_node: Vec<Vec<&str>> = Vec::new();
    let (mut ownership_entries, mut ownership_bytes, mut locks_visited) = (0usize, 0usize, 0usize);

    let mut existing_count = 0usize;
    for meta_id in state.internal.nodes.node_ids_for_mission(&input.mission_id) {
        existing_meta_ids.push(meta_id);
        let Some(node) = state.tables.plan_nodes.get(meta_id) else {
            continue;
        };
        if node_ids.len() >= MAX_VALIDATE_NODES {
            return Err(inv("combined plan DAG exceeds MAX_VALIDATE_NODES".into()));
        }
        let repo = state
            .internal
            .nodes
            .get(meta_id)
            .map(|m| m.repo_id.as_str())
            .filter(|r| !r.is_empty())
            .or_else(|| {
                state
                    .internal
                    .node_specs
                    .get(meta_id)
                    .map(|s| s.repo_id.as_str())
                    .filter(|r| !r.is_empty())
            })
            .unwrap_or(DEFAULT_REPO_ID);
        let existing_paths = collect_node_owned_paths(
            state,
            node.id.as_str(),
            &mut locks_visited,
            &mut ownership_entries,
            &mut ownership_bytes,
        )
        .map_err(|_| inv("combined ownership metadata exceeds validation bounds".into()))?;
        node_ids.push(node.id.as_str());
        kinds.push(node.kind.and_then(|r| PlanNodeKind::try_from(r).ok()));
        node_repos.push(repo);
        paths_by_node.push(existing_paths);
        existing_count = node_ids.len();
    }
    for cnode in &prepared_nodes {
        if node_ids.len() >= MAX_VALIDATE_NODES {
            return Err(inv("combined plan DAG exceeds MAX_VALIDATE_NODES".into()));
        }
        let cpaths: Vec<&str> = cnode.owned_files.iter().map(String::as_str).collect();
        for &path in &cpaths {
            ownership_entries += 1;
            ownership_bytes = ownership_bytes.saturating_add(path.len());
            if ownership_entries > MAX_VALIDATE_OWNERSHIP_ENTRIES
                || ownership_bytes > MAX_VALIDATE_OWNERSHIP_BYTES
            {
                return Err(inv(
                    "combined ownership metadata exceeds validation bounds".into()
                ));
            }
        }
        node_ids.push(cnode.id.as_str());
        kinds.push(Some(cnode.kind));
        node_repos.push(cnode.repo_id.as_str());
        paths_by_node.push(cpaths);
    }

    let index: BTreeMap<&str, usize> = node_ids
        .iter()
        .enumerate()
        .map(|(i, &id)| (id, i))
        .collect();
    let (mut edges, mut existing_pairs, mut seen_edge_keys, mut incident_visits) =
        (Vec::new(), BTreeSet::new(), BTreeSet::new(), 0usize);
    for &meta_id in &existing_meta_ids {
        for ek in state.tables.edges.incident_edge_ids(meta_id) {
            incident_visits += 1;
            if incident_visits > MAX_VALIDATE_INCIDENT_EDGE_VISITS {
                return Err(inv("plan DAG exceeds incident edge visit bound".into()));
            }
            if !seen_edge_keys.insert(ek) {
                continue;
            }
            let Some(edge) = state.tables.edges.get(ek) else {
                continue;
            };
            let (Some(&from), Some(&to)) = (
                index.get(edge.prerequisite_id.as_str()),
                index.get(edge.dependent_id.as_str()),
            ) else {
                continue;
            };
            existing_pairs.insert((from, to));
            edges.push((from, to, edge.required_output.as_str()));
        }
    }

    let check_existing_subtree = |node_idx: usize, node_id: &str| {
        if node_idx < existing_count
            && let Some(auth) = &agent_auth
            && auth.role.is_subtree_coordinator()
            && !authz::node_in_subtree(state, &auth.agent_id, node_id)
        {
            return Err(rej(
                IssueCode::PermissionDenied,
                None,
                format!("node {node_id} is outside caller subtree"),
            ));
        }
        Ok(())
    };

    let existing_edge_count = edges.len();
    let mut edge_policies = Vec::with_capacity(input.edges.len());
    let mut policy_diags = BoundedDiagnostics::default();
    let mut candidate_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for edge in &input.edges {
        if edge.prerequisite_id.is_empty() || edge.dependent_id.is_empty() {
            return Err(inv("edge endpoints must not be empty".into()));
        }
        if edge.prerequisite_id == edge.dependent_id {
            return Err(inv(format!(
                "self-loop edge on node {}",
                edge.prerequisite_id
            )));
        }
        let &from = index.get(edge.prerequisite_id.as_str()).ok_or_else(|| {
            inv(format!(
                "edge prerequisite_id {} not found",
                edge.prerequisite_id
            ))
        })?;
        let &to = index
            .get(edge.dependent_id.as_str())
            .ok_or_else(|| inv(format!("edge dependent_id {} not found", edge.dependent_id)))?;
        check_existing_subtree(from, &edge.prerequisite_id)?;
        check_existing_subtree(to, &edge.dependent_id)?;
        if existing_pairs.contains(&(from, to)) || !candidate_pairs.insert((from, to)) {
            return Err(inv(format!(
                "duplicate edge {} -> {}",
                edge.prerequisite_id, edge.dependent_id
            )));
        }
        edges.push((from, to, edge.required_output.as_str()));
        let policy = UnlockOn::parse(edge.unlock_on.as_deref()).unwrap_or_else(|value| {
            policy_diags.record(|| {
                json!({
                    "code": "invalid_unlock_on", "severity": "error",
                    "detail": "unlock_on must be verified or code_ready",
                    "prerequisite_id": edge.prerequisite_id, "dependent_id": edge.dependent_id,
                    "value": truncate_utf8(value, MAX_VALIDATE_PATH_BYTES),
                    "allowed": UnlockOn::VALUES,
                })
            });
            UnlockOn::default()
        });
        if policy == UnlockOn::CodeReady
            && to < existing_count
            && state
                .internal
                .nodes
                .get(&edge.dependent_id)
                .is_some_and(|m| m.running || m.done)
        {
            policy_diags.record(|| {
                json!({
                    "code": "unlock_on_launched_dependent", "severity": "error",
                    "detail": "unlock_on code_ready cannot apply to a dependent that is already running or done",
                    "prerequisite_id": edge.prerequisite_id, "dependent_id": edge.dependent_id,
                })
            });
        }
        edge_policies.push(policy);
    }
    if policy_diags.total > 0 {
        return Err(Box::new(CommitDagRejected::with_diagnostics(
            input,
            IssueCode::InvalidArgument,
            None,
            format!(
                "commit_dag rejected: {} unlock_on diagnostic(s)",
                policy_diags.total
            ),
            policy_diags.items,
            policy_diags.total,
            Default::default(),
        )));
    }

    let mut candidate_contracts: BTreeMap<&str, (&str, u64)> = BTreeMap::new();
    for c in &input.contracts {
        if !contracts::valid_name(&c.name) {
            return Err(inv(format!("invalid contract name {:?}", c.name)));
        }
        if c.version < 1 {
            return Err(inv(format!("contract {} version must be >= 1", c.name)));
        }
        let &pub_idx = index.get(c.publisher_node_id.as_str()).ok_or_else(|| {
            inv(format!(
                "contract {} publisher {} not found",
                c.name, c.publisher_node_id
            ))
        })?;
        check_existing_subtree(pub_idx, &c.publisher_node_id)?;
        if candidate_contracts.contains_key(c.name.as_str()) {
            return Err(inv(format!("duplicate contract name {}", c.name)));
        }
        let cid = contracts::contract_id(&input.mission_id, &c.name);
        if let Some(existing) = state.get::<v1::Contract>(&cid) {
            if existing.publisher_node_id != c.publisher_node_id {
                return Err(inv(format!(
                    "contract {} already published by {}",
                    c.name, existing.publisher_node_id
                )));
            }
            if existing.version >= c.version {
                return Err(rej(
                    IssueCode::RevisionConflict,
                    Some(existing.version),
                    format!(
                        "contract {} version {} <= {}",
                        c.name, c.version, existing.version
                    ),
                ));
            }
        }
        candidate_contracts.insert(c.name.as_str(), (c.publisher_node_id.as_str(), c.version));
    }

    // The caller cannot repair a stored edge, such as one AddEdge took without a contract. A stored
    // edge whose contract this request publishes is checked, or another node could satisfy it.
    let is_published_here = |edge: &(usize, usize, &str)| matches!(contracts::parse_requirement(edge.2), Some(Some((name, _))) if candidate_contracts.contains_key(name));
    let stored = &mut edges[..existing_edge_count];
    stored.sort_by_key(is_published_here);
    let check_edges_from = stored.partition_point(|edge| !is_published_here(edge));

    let shape_input = DagShapeInput {
        mission_id: &input.mission_id,
        node_ids: &node_ids,
        kinds: &kinds,
        edges: &edges,
        paths_by_node: &paths_by_node,
        ownership_entries,
        ownership_bytes,
        check_nodes_from: 0,
        check_edges_from,
    };
    let contract_lookup = |name: &str| {
        candidate_contracts.get(name).copied().or_else(|| {
            let cid = contracts::contract_id(&input.mission_id, name);
            state
                .get::<v1::Contract>(&cid)
                .map(|c| (c.publisher_node_id.as_str(), c.version))
        })
    };
    let eval = match evaluate_dag_shape(&shape_input, contract_lookup) {
        Ok(eval) => eval,
        Err(ShapeError::BoundsExceeded(_)) => {
            return Err(inv("plan DAG exceeds validation bounds".into()));
        }
        Err(ShapeError::Cycle {
            node_ids: cycle_nodes,
            metrics,
        }) => {
            let diagnostics = vec![
                json!({ "code": "cycle", "severity": "error", "detail": "DAG contains a dependency cycle", "node_ids": cycle_nodes }),
            ];
            return Err(Box::new(CommitDagRejected::with_diagnostics(
                input,
                IssueCode::InvalidArgument,
                None,
                "DAG contains a dependency cycle",
                diagnostics,
                1,
                metrics.into(),
            )));
        }
    };

    let transcripts = sql.map(crate::transcript::Transcripts::new);
    let viewer = agent_auth
        .as_ref()
        .map(|auth| authz::Viewer::new(actor, Some(auth.role), auth.allow.clone(), transcripts));
    let mut overlaps = BoundedDiagnostics::default();
    let mut record_overlap = |node_a: &str,
                              node_b: &str,
                              path_a: &str,
                              path_b: &str,
                              redact_b: bool| {
        overlaps.record(|| {
            let (shown_b, shown_path_b) = if redact_b {
                (REDACTED, REDACTED)
            } else {
                (node_b, truncate_utf8(path_b, MAX_VALIDATE_PATH_BYTES))
            };
            let shown_path_a = truncate_utf8(path_a, MAX_VALIDATE_PATH_BYTES);
            json!({
                "code": "concurrent_file_overlap", "severity": "error",
                "detail": format!("concurrent nodes {node_a} and {shown_b} own overlapping paths {shown_path_a} and {shown_path_b}"),
                "node_a": node_a, "node_b": shown_b,
                "path_a": shown_path_a, "path_b": shown_path_b,
            })
        });
    };

    let node_count = node_ids.len();
    for u in 0..node_count {
        if paths_by_node[u].is_empty() {
            continue;
        }
        for v in (u + 1)..node_count {
            if (u < existing_count && v < existing_count)
                || paths_by_node[v].is_empty()
                || node_repos[u] != node_repos[v]
                || has_bit(&eval.reachability[u], v)
                || has_bit(&eval.reachability[v], u)
            {
                continue;
            }
            for &p_u in &paths_by_node[u] {
                for &p_v in &paths_by_node[v] {
                    if grants::paths_overlap(p_u, p_v) {
                        record_overlap(node_ids[u], node_ids[v], p_u, p_v, false);
                    }
                }
            }
        }
    }
    for u in existing_count..node_count {
        if paths_by_node[u].is_empty() {
            continue;
        }
        let repo = node_repos[u];
        for lock in state.tables.file_locks.values() {
            if lock.repo_id != repo
                || state
                    .internal
                    .nodes
                    .get(&lock.holder_lane_id)
                    .is_some_and(|m| m.mission_id == input.mission_id)
            {
                continue;
            }
            let redact = viewer.as_ref().is_some_and(|v| {
                !authz::agent_can_see_node(state, v, &lock.holder_lane_id)
                    || authz::canonical_node_mission(state, &lock.holder_lane_id)
                        != Some(input.mission_id.as_str())
            });
            for &p_u in &paths_by_node[u] {
                if grants::paths_overlap(p_u, &lock.canonical_path) {
                    record_overlap(
                        node_ids[u],
                        &lock.holder_lane_id,
                        p_u,
                        &lock.canonical_path,
                        redact,
                    );
                }
            }
        }
    }

    let overlap_total = overlaps.total;
    let diagnostics_total = overlap_total.saturating_add(eval.diagnostics_total);
    if diagnostics_total > 0 {
        let mut combined = overlaps.items;
        let rem = MAX_VALIDATE_DIAGNOSTICS.saturating_sub(combined.len());
        combined.extend(eval.diagnostics.iter().take(rem).cloned());
        let code = if overlap_total > 0 {
            IssueCode::GateBlocked
        } else {
            IssueCode::InvalidArgument
        };
        let detail = match (overlap_total > 0, eval.diagnostics_total > 0) {
            (true, true) => format!(
                "commit_dag rejected: {overlap_total} concurrent overlap(s) and {} shape diagnostic(s)",
                eval.diagnostics_total
            ),
            (true, false) => {
                format!("commit_dag rejected: {overlap_total} concurrent file overlap(s)")
            }
            _ => format!(
                "commit_dag rejected: {} shape diagnostic(s)",
                eval.diagnostics_total
            ),
        };
        return Err(Box::new(CommitDagRejected::with_diagnostics(
            input,
            code,
            None,
            detail,
            combined,
            diagnostics_total,
            eval.metrics.into(),
        )));
    }

    let mut blocked = vec![false; node_count];
    // Same rule as `run_ready`; every edge into a new node is a candidate edge.
    for (&(from, to, required_output), &policy) in
        edges[existing_edge_count..].iter().zip(&edge_policies)
    {
        let from_id = node_ids[from];
        let unlocked = from < existing_count
            && (state.internal.nodes.get(from_id).is_some_and(|m| m.done)
                || (policy == UnlockOn::CodeReady
                    && state.internal.pipelining.mark(from_id).is_some()));
        let contract_met = match contracts::parse_requirement(required_output) {
            None => true,
            Some(None) => false,
            Some(Some((name, minimum))) => {
                contract_lookup(name).is_some_and(|(_, version)| version >= minimum)
            }
        };
        if !(unlocked && contract_met) {
            blocked[to] = true;
        }
    }
    let mut ready_node_ids: Vec<String> = (existing_count..node_count)
        .filter(|&i| !blocked[i])
        .map(|i| node_ids[i].to_owned())
        .collect();
    ready_node_ids.sort();
    let committed_node_ids = prepared_nodes.iter().map(|n| n.id.clone()).collect();
    Ok(ValidatedCommitDag {
        current_revision,
        nodes: prepared_nodes,
        eval,
        existing_count,
        ready_node_ids,
        committed_node_ids,
        edge_policies,
    })
}
