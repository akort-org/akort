//! Speculative stacked-branch pipelining: code-ready unlocks, dependency lineage and reconciliation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub mod gate;
#[doc(hidden)]
pub mod git;
#[doc(hidden)]
pub mod hooks;
#[doc(hidden)]
pub mod launch;
#[doc(hidden)]
pub mod locate;
#[doc(hidden)]
pub mod reconcile;
#[doc(hidden)]
pub mod store;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[doc(hidden)]
pub mod tip;
#[doc(hidden)]
pub mod view;

pub use crate::pipelining::{
    BaselineChange, Basis, BumpObservation, CodeReady, ContractBump, DepUpdate, IntentClaim, Move,
    NeedsReconcile, PipeliningState, Plan, Proof, ReconcileBaseline, ReconcileReason,
    ReconcileState, SpeculativeDep, UnlockOn, Upstream,
};
#[doc(hidden)]
pub use locate::{Locator, RepoBinding};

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
#[doc(hidden)]
pub const RECONCILE_KIND: &str = "plan_reconcile";
/// Wake key of every commit that finishes a reconcile intent.
#[doc(hidden)]
pub const RECONCILE_DONE: &str = "plan_reconcile_done";
