use std::collections::{BTreeMap, BTreeSet};

use akort_daemon_mission::mission::checkout::folder_owner;
use akort_proto::v1;
use akort_proto::v1::{IssueCode, PlanNodeKind};

use super::adopt::clear_adoption_baseline;
use super::{pipelining, review_gates, verify};
use crate::error::{invalid, issue, not_found, unsupported};
use crate::ledger::{is_node_archived, node_target};
use crate::mission::{enum_field, expect_revision};
use crate::staging::STAGED_BATCH_KIND;
use crate::state::{CheckoutState, DaemonState, NodeMeta};
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub fn live_node(tx: &Tx, node_id: &str) -> Result<v1::PlanNode, crate::error::Rejection> {
    tx.get::<v1::PlanNode>(node_id)
        .cloned()
        .ok_or_else(not_found)
}

#[doc(hidden)]
pub fn put_node(tx: &mut Tx, mut node: v1::PlanNode) -> u64 {
    node.revision += 1;
    let rev = node.revision;
    tx.put(node);
    rev
}

#[doc(hidden)]
pub fn add_node(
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
#[doc(hidden)]
pub fn add_edge(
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
pub(super) fn bump_structure(tx: &mut Tx, node_id: &str) {
    if let Some(mut node) = tx.get::<v1::PlanNode>(node_id).cloned() {
        node.structural_revision += 1;
        put_node(tx, node);
    }
}

pub(super) fn set_node_owner(tx: &Tx, node: &mut v1::PlanNode, new_owner: String) {
    let owner_changed = node.owner != new_owner;
    if !owner_changed && node.worktree_ref.is_some() {
        return;
    }
    node.owner = new_owner;
    if node.kind != Some(PlanNodeKind::Lane as i32) {
        return;
    }
    let replaceable = match node.worktree_ref.as_ref() {
        None => true,
        Some(worktree) => is_akort_worktree_ref(tx.state(), worktree),
    };
    if !replaceable {
        return;
    }
    node.worktree_ref =
        ready_checkout_path(tx.state(), &node.owner).map(|path| tx.make_ref("worktree", path, 0));
}

fn is_akort_worktree_ref(state: &DaemonState, worktree: &v1::Ref) -> bool {
    !worktree.id.is_empty()
        && state.internal.agents.values().any(|meta| {
            meta.checkout.as_ref().is_some_and(|checkout| {
                !checkout.adopted && !checkout.path.is_empty() && checkout.path == worktree.id
            })
        })
}

fn ready_checkout_path<'s>(state: &'s DaemonState, agent_id: &str) -> Option<&'s str> {
    let owner = folder_owner(state, agent_id)?;
    let checkout = state.internal.agents.get(owner)?.checkout.as_ref()?;
    (checkout.state == CheckoutState::Ready && !checkout.path.is_empty())
        .then_some(checkout.path.as_str())
}

#[doc(hidden)]
pub fn edit_node(tx: &mut Tx, request: &v1::EditNodeRequest) -> Decision {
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
        "owner" => set_node_owner(tx, &mut node, patch.id),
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

#[cfg(test)]
mod owner_tests;
