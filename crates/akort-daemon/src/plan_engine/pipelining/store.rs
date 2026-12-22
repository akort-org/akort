//! The only writer of the 0019 tables: each mutation updates SQL and the in-memory mirror together.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, Params, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{
    CodeReady, Move, PipeliningState, Proof, ReconcileBaseline, ReconcileState, SpeculativeDep,
    UnlockOn, Upstream,
};
use crate::error::{DaemonError, Rejection, gate_blocked};
use crate::plan_engine::review_gates::decide_error;
use crate::storage::Tx;

const AFTER_DONE: &str = "after_done";
const SPECULATIVE: &str = "speculative";

fn undecodable(table: &str, key: &str, detail: impl std::fmt::Display) -> DaemonError {
    DaemonError::Invalid(format!("undecodable {table} row {key}: {detail}"))
}

fn from_json<T: DeserializeOwned>(table: &str, key: &str, raw: &str) -> Result<T, DaemonError> {
    serde_json::from_str(raw).map_err(|error| undecodable(table, key, error))
}

/// Fails closed on an undecodable row.
pub(crate) fn load(conn: &Connection) -> Result<PipeliningState, DaemonError> {
    let mut state = PipeliningState::default();

    let mut stmt = conn.prepare("SELECT edge_id, unlock_on FROM plan_edge_policies")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (edge_id, raw): (String, String) = (row.get(0)?, row.get(1)?);
        let policy = UnlockOn::parse(Some(&raw))
            .map_err(|value| undecodable("plan_edge_policies", &edge_id, value))?;
        if policy != UnlockOn::default() {
            state.edge_policies.insert(edge_id, policy);
        }
    }

    let mut stmt = conn.prepare(
        "SELECT node_id, code_ready, code_ready_sha, code_ready_branch, final_sha
         FROM node_pipelining",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let mark = CodeReady {
            code_ready: row.get(1)?,
            sha: row.get(2)?,
            branch: row.get(3)?,
            final_sha: row.get(4)?,
        };
        state.nodes.insert(row.get(0)?, mark);
    }

    let mut stmt = conn.prepare(
        "SELECT dependent_id, prerequisite_id, disposition, base_sha, consumed_contracts,
                final_sha, proven_upstream_sha, proven_tip, bump_json, state, reconciled_sha,
                needs_json
         FROM node_upstreams",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (dependent, prerequisite): (String, String) = (row.get(0)?, row.get(1)?);
        let upstream = load_upstream(&format!("{dependent}/{prerequisite}"), row)?;
        state
            .upstreams
            .entry(dependent)
            .or_default()
            .insert(prerequisite, upstream);
    }

    let mut stmt =
        conn.prepare("SELECT node_id, baseline_sha, conflicts_json FROM node_reconcile_baselines")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (node_id, conflicts): (String, String) = (row.get(0)?, row.get(2)?);
        let baseline = ReconcileBaseline {
            sha: row.get(1)?,
            conflicts: from_json("node_reconcile_baselines", &node_id, &conflicts)?,
        };
        state.baselines.insert(node_id, baseline);
    }

    let mut stmt = conn.prepare(
        "SELECT node_id, repo_root, worktree_path, branch, old_tip, new_tip, plan_json
         FROM node_reconcile_moves",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (node_id, journal): (String, String) = (row.get(0)?, row.get(6)?);
        let (plan, intent) = from_json("node_reconcile_moves", &node_id, &journal)?;
        let record = Move {
            repo_root: row.get(1)?,
            worktree_path: row.get(2)?,
            branch: row.get(3)?,
            old_tip: row.get(4)?,
            new_tip: row.get(5)?,
            plan,
            intent,
        };
        state.moves.insert(node_id, record);
    }
    Ok(state)
}

fn load_upstream(key: &str, row: &rusqlite::Row) -> Result<Upstream, DaemonError> {
    const TABLE: &str = "node_upstreams";
    let disposition: String = row.get(2)?;
    match disposition.as_str() {
        AFTER_DONE => {
            for column in 3..=11 {
                if row.get_ref(column)? != ValueRef::Null {
                    return Err(undecodable(
                        TABLE,
                        key,
                        "after_done with speculative columns",
                    ));
                }
            }
            return Ok(Upstream::AfterDone);
        }
        SPECULATIVE => {}
        other => return Err(undecodable(TABLE, key, other)),
    }
    let consumed: String = row.get(4)?;
    let proof = match (row.get(6)?, row.get(7)?) {
        (Some(upstream_sha), Some(tip)) => Some(Proof { upstream_sha, tip }),
        (None, None) => None,
        _ => return Err(undecodable(TABLE, key, "half a proof")),
    };
    let bump: Option<String> = row.get(8)?;
    let state: String = row.get(9)?;
    let state = match state.as_str() {
        "none" => ReconcileState::None,
        "clean" => ReconcileState::Clean,
        "reconciled" => ReconcileState::Reconciled {
            reconciled_sha: row.get(10)?,
        },
        "needs_reconcile" => {
            let needs: String = row.get(11)?;
            ReconcileState::NeedsReconcile(from_json(TABLE, key, &needs)?)
        }
        other => return Err(undecodable(TABLE, key, other)),
    };
    Ok(Upstream::Speculative(SpeculativeDep {
        base_sha: row.get(3)?,
        consumed_contracts: from_json(TABLE, key, &consumed)?,
        final_sha: row.get(5)?,
        proof,
        bump: bump.map(|raw| from_json(TABLE, key, &raw)).transpose()?,
        state,
    }))
}

fn failed(error: DaemonError) -> Rejection {
    tracing::error!(%error, "pipelining store write failed; the command is rejected");
    decide_error(error)
}

fn to_json<T: Serialize>(value: &T) -> Result<String, Rejection> {
    serde_json::to_string(value).map_err(|error| failed(error.into()))
}

/// Refuses to write once SQLite has ended the transaction: the statement would autocommit.
fn execute(tx: &Tx, sql: &str, params: impl Params) -> Result<(), Rejection> {
    if tx.sql.is_autocommit() {
        return Err(failed(DaemonError::Invalid(
            "pipelining store write outside a transaction".to_owned(),
        )));
    }
    tx.sql
        .prepare_cached(sql)
        .and_then(|mut stmt| stmt.execute(params))
        .map(|_| ())
        .map_err(|error| failed(error.into()))
}

fn current<'t>(tx: &'t Tx) -> &'t PipeliningState {
    &tx.internal_ref().pipelining
}

fn mirror<'t>(tx: &'t mut Tx) -> &'t mut PipeliningState {
    Arc::make_mut(&mut tx.internal().pipelining)
}

/// The default policy is stored as the absence of a row.
pub(crate) fn put_edge_policy(
    tx: &mut Tx,
    edge_id: &str,
    policy: UnlockOn,
) -> Result<(), Rejection> {
    if policy == UnlockOn::default() {
        return remove_edge_policies(tx, &BTreeSet::from([edge_id.to_owned()]));
    }
    execute(
        tx,
        "INSERT INTO plan_edge_policies (edge_id, unlock_on) VALUES (?1, ?2)
         ON CONFLICT(edge_id) DO UPDATE SET unlock_on = excluded.unlock_on",
        params![edge_id, policy.as_str()],
    )?;
    mirror(tx).edge_policies.insert(edge_id.to_owned(), policy);
    Ok(())
}

pub(crate) fn put_mark(tx: &mut Tx, node_id: &str, mark: CodeReady) -> Result<(), Rejection> {
    execute(
        tx,
        "INSERT INTO node_pipelining
            (node_id, code_ready, code_ready_sha, code_ready_branch, final_sha)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(node_id) DO UPDATE SET
            code_ready = excluded.code_ready,
            code_ready_sha = excluded.code_ready_sha,
            code_ready_branch = excluded.code_ready_branch,
            final_sha = excluded.final_sha",
        params![
            node_id,
            mark.code_ready,
            mark.sha,
            mark.branch,
            mark.final_sha
        ],
    )?;
    mirror(tx).nodes.insert(node_id.to_owned(), mark);
    Ok(())
}

pub(crate) fn put_upstream(
    tx: &mut Tx,
    node_id: &str,
    prerequisite_id: &str,
    row: Upstream,
) -> Result<(), Rejection> {
    let (disposition, dep) = match &row {
        Upstream::AfterDone => (AFTER_DONE, None),
        Upstream::Speculative(dep) => (SPECULATIVE, Some(dep)),
    };
    let proof = dep.and_then(|dep| dep.proof.as_ref());
    let (state, reconciled, needs) = match dep.map(|dep| &dep.state) {
        None => (None, None, None),
        Some(ReconcileState::None) => (Some("none"), None, None),
        Some(ReconcileState::Clean) => (Some("clean"), None, None),
        Some(ReconcileState::Reconciled { reconciled_sha }) => {
            (Some("reconciled"), Some(reconciled_sha), None)
        }
        Some(ReconcileState::NeedsReconcile(needs)) => {
            (Some("needs_reconcile"), None, Some(to_json(needs)?))
        }
    };
    let bump = dep.and_then(|dep| dep.bump.as_ref());
    execute(
        tx,
        "INSERT INTO node_upstreams
            (dependent_id, prerequisite_id, disposition, base_sha, consumed_contracts, final_sha,
             proven_upstream_sha, proven_tip, bump_json, state, reconciled_sha, needs_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(dependent_id, prerequisite_id) DO UPDATE SET
            disposition = excluded.disposition,
            base_sha = excluded.base_sha,
            consumed_contracts = excluded.consumed_contracts,
            final_sha = excluded.final_sha,
            proven_upstream_sha = excluded.proven_upstream_sha,
            proven_tip = excluded.proven_tip,
            bump_json = excluded.bump_json,
            state = excluded.state,
            reconciled_sha = excluded.reconciled_sha,
            needs_json = excluded.needs_json",
        params![
            node_id,
            prerequisite_id,
            disposition,
            dep.map(|dep| &dep.base_sha),
            dep.map(|dep| to_json(&dep.consumed_contracts))
                .transpose()?,
            dep.and_then(|dep| dep.final_sha.as_ref()),
            proof.map(|proof| &proof.upstream_sha),
            proof.map(|proof| &proof.tip),
            bump.map(to_json).transpose()?,
            state,
            reconciled,
            needs,
        ],
    )?;
    mirror(tx)
        .upstreams
        .entry(node_id.to_owned())
        .or_default()
        .insert(prerequisite_id.to_owned(), row);
    Ok(())
}

pub(crate) fn put_baseline(
    tx: &mut Tx,
    node_id: &str,
    baseline: ReconcileBaseline,
) -> Result<(), Rejection> {
    execute(
        tx,
        "INSERT INTO node_reconcile_baselines (node_id, baseline_sha, conflicts_json)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(node_id) DO UPDATE SET
            baseline_sha = excluded.baseline_sha,
            conflicts_json = excluded.conflicts_json",
        params![node_id, baseline.sha, to_json(&baseline.conflicts)?],
    )?;
    mirror(tx).baselines.insert(node_id.to_owned(), baseline);
    Ok(())
}

/// Dropping the baseline of a node that has none is a no-op.
pub(crate) fn drop_baseline(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    if !current(tx).baselines.contains_key(node_id) {
        return Ok(());
    }
    execute(
        tx,
        "DELETE FROM node_reconcile_baselines WHERE node_id = ?1",
        [node_id],
    )?;
    mirror(tx).baselines.remove(node_id);
    Ok(())
}

/// Refuses a second open move of the same node.
pub(crate) fn open_move(tx: &mut Tx, node_id: &str, record: Move) -> Result<(), Rejection> {
    if current(tx).moves.contains_key(node_id) {
        let blocking = tx.make_ref("speculative_move_in_progress", node_id, 0);
        return Err(gate_blocked(blocking, 1));
    }
    execute(
        tx,
        "INSERT INTO node_reconcile_moves
            (node_id, repo_root, worktree_path, branch, old_tip, new_tip, plan_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            node_id,
            record.repo_root,
            record.worktree_path,
            record.branch,
            record.old_tip,
            record.new_tip,
            to_json(&(&record.plan, &record.intent))?,
        ],
    )?;
    mirror(tx).moves.insert(node_id.to_owned(), record);
    Ok(())
}

/// Closing a node without an open move is a no-op.
pub(crate) fn close_move(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    if !current(tx).moves.contains_key(node_id) {
        return Ok(());
    }
    execute(
        tx,
        "DELETE FROM node_reconcile_moves WHERE node_id = ?1",
        [node_id],
    )?;
    mirror(tx).moves.remove(node_id);
    Ok(())
}

/// Deletes every row of the nodes, including the rows in which one of them is the prerequisite.
/// The mirror follows each statement, so a failure part-way leaves both sides equal.
pub(crate) fn remove_nodes(tx: &mut Tx, node_ids: &BTreeSet<String>) -> Result<(), Rejection> {
    let known = current(tx);
    let mut dependents_of: BTreeMap<&String, Vec<&String>> = BTreeMap::new();
    for (dependent, rows) in &known.upstreams {
        for prerequisite in rows.keys().filter(|id| node_ids.contains(*id)) {
            dependents_of
                .entry(prerequisite)
                .or_default()
                .push(dependent);
        }
    }
    let dependents_of: Vec<(String, Vec<String>)> = dependents_of
        .into_iter()
        .map(|(id, dependents)| (id.clone(), dependents.into_iter().cloned().collect()))
        .collect();
    let marks: Vec<&String> = node_ids
        .iter()
        .filter(|id| known.nodes.contains_key(*id))
        .collect();
    let dependents: Vec<&String> = node_ids
        .iter()
        .filter(|id| known.upstreams.contains_key(*id))
        .collect();
    let baselines: Vec<&String> = node_ids
        .iter()
        .filter(|id| known.baselines.contains_key(*id))
        .collect();
    let moves: Vec<&String> = node_ids
        .iter()
        .filter(|id| known.moves.contains_key(*id))
        .collect();
    for id in marks {
        execute(tx, "DELETE FROM node_pipelining WHERE node_id = ?1", [id])?;
        mirror(tx).nodes.remove(id);
    }
    for id in dependents {
        execute(
            tx,
            "DELETE FROM node_upstreams WHERE dependent_id = ?1",
            [id],
        )?;
        mirror(tx).upstreams.remove(id);
    }
    for (id, dependents) in dependents_of {
        execute(
            tx,
            "DELETE FROM node_upstreams WHERE prerequisite_id = ?1",
            [&id],
        )?;
        let upstreams = &mut mirror(tx).upstreams;
        for dependent in dependents {
            if let Some(rows) = upstreams.get_mut(&dependent) {
                rows.remove(&id);
                if rows.is_empty() {
                    upstreams.remove(&dependent);
                }
            }
        }
    }
    for id in baselines {
        drop_baseline(tx, id)?;
    }
    for id in moves {
        close_move(tx, id)?;
    }
    Ok(())
}

/// Deletes by id, so an explicit `verified` row, which the mirror omits, goes too.
pub(crate) fn remove_edge_policies(
    tx: &mut Tx,
    edge_ids: &BTreeSet<String>,
) -> Result<(), Rejection> {
    for id in edge_ids {
        execute(
            tx,
            "DELETE FROM plan_edge_policies WHERE edge_id = ?1",
            [id],
        )?;
        if current(tx).edge_policies.contains_key(id) {
            mirror(tx).edge_policies.remove(id);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
