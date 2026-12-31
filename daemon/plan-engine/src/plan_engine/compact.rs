use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use prost::Message;
use rusqlite::{OptionalExtension, params};

use super::adopt::adopt_epoch_key;
use super::grants::unsettled_claims;
use super::nodes::{bump_structure, live_node};
use super::pr_commands::pending_lane_intents;
use super::review_gates::{prerequisite_blockers, untriaged};
use super::{pipelining, review_gates};
use crate::clock::ts;
use crate::error::{DaemonError, gate_blocked, invalid, issue, revision_conflict, unsupported};
use crate::mission::{bump, meta};
use crate::selection::MAX_COMPACT_SELECTION;
use crate::state::ref_id;
use crate::storage::{Accepted, Decision, Tx};

/// Claims an effect against a live node; a claim racing after the node was folded fails.
#[doc(hidden)]
pub fn claim_effect(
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

#[doc(hidden)]
pub fn compact_plan(tx: &mut Tx, request: &v1::CompactPlanRequest) -> Decision {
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
