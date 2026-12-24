use std::path::PathBuf;

use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub enum Locator {
    Worktree(PathBuf),
    Branch(String),
}

#[doc(hidden)]
pub const AFTER_DONE: &str = "after_done";
#[doc(hidden)]
pub const SPECULATIVE: &str = "speculative";

fn undecodable(table: &str, key: &str, detail: impl std::fmt::Display) -> DaemonError {
    DaemonError::Invalid(format!("undecodable {table} row {key}: {detail}"))
}

fn from_json<T: DeserializeOwned>(table: &str, key: &str, raw: &str) -> Result<T, DaemonError> {
    serde_json::from_str(raw).map_err(|error| undecodable(table, key, error))
}

/// Fails closed on an undecodable row.
#[doc(hidden)]
pub fn load(conn: &Connection) -> Result<PipeliningState, DaemonError> {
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

/// When an edge stops blocking the launch of its dependent. It never relaxes landing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UnlockOn {
    #[default]
    Verified,
    CodeReady,
}

impl UnlockOn {
    pub const VALUES: [&'static str; 2] = ["verified", "code_ready"];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::CodeReady => "code_ready",
        }
    }

    /// `None` means the default; an unknown value is returned as the error.
    pub fn parse(raw: Option<&str>) -> Result<Self, &str> {
        match raw {
            None | Some("verified") => Ok(Self::Verified),
            Some("code_ready") => Ok(Self::CodeReady),
            Some(other) => Err(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReady {
    pub code_ready: bool,
    pub sha: String,
    pub branch: Option<String>,
    /// F1, set in the transaction that makes the node done.
    pub final_sha: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileReason {
    Conflict,
    ContractBumped,
    UpstreamNotContained,
    NoSafeBase,
    FinalShaUnavailable,
    WorktreeUnresolved,
    WorktreeDirty,
    WorktreeDetached,
    WorktreeCollision,
    MoveInterrupted,
    RemoteWorktree,
    ContentFilter,
    GitUnsupported,
    GitFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractBump {
    pub name: String,
    pub consumed: u64,
    pub published: u64,
}

/// The first lane tip at which this exact set of bumps was seen; background runs never rewrite it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpObservation {
    pub bumps: Vec<ContractBump>,
    pub observed_tip: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedsReconcile {
    pub reason: ReconcileReason,
    /// At most `MAX_DETAIL_BYTES`.
    pub detail: String,
    /// Conflicting, dirty or colliding paths, at most `MAX_PATHS`; `paths_total` is exact.
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub paths_total: u64,
    #[serde(default)]
    pub bumped_contracts: Vec<ContractBump>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReconcileState {
    /// Upstream not done, or done and not yet reconciled (`final_sha` tells which).
    #[default]
    None,
    /// `final_sha == base_sha` and the lane was proven to contain it.
    Clean,
    NeedsReconcile(NeedsReconcile),
    Reconciled {
        reconciled_sha: String,
    },
}

impl ReconcileState {
    pub const fn settled(&self) -> bool {
        matches!(self, Self::Clean | Self::Reconciled { .. })
    }
}

/// Git showed that lane commit `tip` contains `upstream_sha`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof {
    pub upstream_sha: String,
    pub tip: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculativeDep {
    /// C1. Fixed when recorded; re-marking the prerequisite never changes it.
    pub base_sha: String,
    /// Contract name to the version taken at launch, the required minimum when recorded late, or the last acknowledged.
    pub consumed_contracts: BTreeMap<String, u64>,
    /// F1. Set once.
    pub final_sha: Option<String>,
    pub proof: Option<Proof>,
    pub bump: Option<BumpObservation>,
    pub state: ReconcileState,
}

/// What a launched lane owes to one `code_ready` prerequisite.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Upstream {
    /// Launched after the prerequisite was done: no obligation.
    AfterDone,
    Speculative(SpeculativeDep),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileBaseline {
    pub sha: String,
    /// Every path on which building it conflicted, never truncated; the lane must own them all to verify.
    pub conflicts: Vec<String>,
}

/// What a `DepUpdate` was judged on; once any of it changes, the whole plan is void.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Basis {
    #[doc(hidden)]
    pub locator: Option<Locator>,
    pub base_sha: String,
    pub final_sha: Option<String>,
    pub adopted_at: Option<String>,
    pub baseline: Option<ReconcileBaseline>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepUpdate {
    pub prerequisite_id: String,
    pub basis: Basis,
    pub state: ReconcileState,
    pub proof: Option<Proof>,
    /// The stored observation an explicit run answered; it is consumed only while it is still stored and live.
    pub acknowledged: Option<BumpObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BaselineChange {
    Set(ReconcileBaseline),
    /// None can be computed any more, so an older one must not stay in force.
    Drop,
}

/// Everything a settle writes; journaled whole before a move so recovery applies the same result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub updates: Vec<DepUpdate>,
    /// Set only when it changes.
    pub baseline: Option<BaselineChange>,
}

/// One claim of an outbox row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentClaim {
    pub key: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    pub repo_root: String,
    pub worktree_path: String,
    pub branch: String,
    pub old_tip: String,
    pub new_tip: String,
    pub plan: Plan,
    /// The run that opened the move; closing the move also ends or reopens it.
    pub intent: Option<IntentClaim>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PipeliningState {
    /// Edge storage key to policy; only non-default policies are stored.
    pub edge_policies: BTreeMap<String, UnlockOn>,
    pub nodes: BTreeMap<String, CodeReady>,
    /// Dependent id, then prerequisite id.
    pub upstreams: BTreeMap<String, BTreeMap<String, Upstream>>,
    pub baselines: BTreeMap<String, ReconcileBaseline>,
    pub moves: BTreeMap<String, Move>,
}

impl PipeliningState {
    pub fn is_empty(&self) -> bool {
        self.edge_policies.is_empty() && self.nodes.is_empty() && self.upstreams.is_empty()
    }

    pub fn mark(&self, node_id: &str) -> Option<&CodeReady> {
        self.nodes.get(node_id).filter(|mark| mark.code_ready)
    }

    pub fn policy(&self, edge_id: &str) -> UnlockOn {
        self.edge_policies.get(edge_id).copied().unwrap_or_default()
    }

    pub fn upstream(&self, node_id: &str, prerequisite_id: &str) -> Option<&Upstream> {
        self.upstreams.get(node_id)?.get(prerequisite_id)
    }

    pub fn deps_of(&self, node_id: &str) -> impl Iterator<Item = (&str, &SpeculativeDep)> {
        self.upstreams
            .get(node_id)
            .into_iter()
            .flatten()
            .filter_map(|(id, upstream)| match upstream {
                Upstream::Speculative(dep) => Some((id.as_str(), dep)),
                Upstream::AfterDone => None,
            })
    }

    /// C1 of a lane's only upstream, its baseline until that upstream settles at another commit.
    pub fn launch_baseline(&self, node_id: &str) -> Option<&str> {
        let mut deps = self.deps_of(node_id);
        let (_, only) = deps.next()?;
        let moved_on = matches!(only.state, ReconcileState::Reconciled { .. });
        (deps.next().is_none() && !moved_on).then_some(only.base_sha.as_str())
    }

    /// `(dependent id, dep)` for every speculative dep on `prerequisite_id`.
    pub fn dependents_of(&self, prerequisite_id: &str) -> Vec<(&str, &SpeculativeDep)> {
        self.upstreams
            .iter()
            .filter_map(|(id, rows)| match rows.get(prerequisite_id)? {
                Upstream::Speculative(dep) => Some((id.as_str(), dep)),
                Upstream::AfterDone => None,
            })
            .collect()
    }

    /// Node-level projection: `NeedsReconcile`, then `None`, then `Reconciled`, then `Clean`.
    pub fn node_state(&self, node_id: &str) -> Option<&ReconcileState> {
        self.deps_of(node_id)
            .map(|(_, dep)| &dep.state)
            .min_by_key(|state| match state {
                ReconcileState::NeedsReconcile(_) => 0,
                ReconcileState::None => 1,
                ReconcileState::Reconciled { .. } => 2,
                ReconcileState::Clean => 3,
            })
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
