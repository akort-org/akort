use std::path::PathBuf;

use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;
use crate::plan_engine::pipelining::{
    CodeReady, Move, PipeliningState, Proof, ReconcileBaseline, ReconcileState, SpeculativeDep,
    UnlockOn, Upstream,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Locator {
    Worktree(PathBuf),
    Branch(String),
}

pub(crate) const AFTER_DONE: &str = "after_done";
pub(crate) const SPECULATIVE: &str = "speculative";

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
