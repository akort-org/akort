//! Speculative stacked-branch pipelining: code-ready unlocks, dependency lineage and reconciliation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub mod command;
pub mod gate;
mod git;
pub(crate) mod hooks;
pub(crate) mod launch;
mod locate;
mod reconcile;
pub(crate) mod store;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support;
mod tip;
pub(crate) mod view;
mod wake;
pub(crate) mod worker;

pub use crate::pipelining::{
    BaselineChange, Basis, BumpObservation, CodeReady, ContractBump, DepUpdate, IntentClaim, Move,
    NeedsReconcile, PipeliningState, Plan, Proof, ReconcileBaseline, ReconcileReason,
    ReconcileState, SpeculativeDep, UnlockOn, Upstream,
};
pub(crate) use locate::{Locator, RepoBinding};
pub use worker::{StopAt, intent_note, recover, run_one, spawn_reconcile_worker};
pub(crate) use worker::{unfinished, wait_intent};

/// What one explicit `reconcile_upstream` call saw. A bump is acknowledged only if both still hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplicitRequest {
    /// The lane's branch tip; `None` when it could not be read.
    pub tip: Option<String>,
    /// Live bumps by prerequisite id.
    pub bumps: BTreeMap<String, Vec<ContractBump>>,
}

/// Payload of a `RECONCILE_KIND` outbox row; background triggers carry no request.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    #[serde(default)]
    pub explicit: Option<ExplicitRequest>,
}

pub const MAX_PATHS: usize = 50;
pub const MAX_DETAIL_BYTES: usize = 512;
/// Outbox kind of every reconcile intent; its target is `("plan_nodes", dependent_id)`.
pub(crate) const RECONCILE_KIND: &str = "plan_reconcile";
