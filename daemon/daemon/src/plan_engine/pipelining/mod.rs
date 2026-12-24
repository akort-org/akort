//! Pipelining decisions of the plan-engine crate, plus the command and the worker that need a daemon.

pub mod command {
    pub use akort_daemon_runtime::plan_engine::pipelining::command::MarkCodeReadyRequest;
    pub(crate) use akort_daemon_runtime::plan_engine::pipelining::command::*;
}
pub(crate) mod worker;

pub(crate) use akort_daemon_plan_engine::plan_engine::pipelining::*;
pub use akort_daemon_plan_engine::plan_engine::pipelining::{
    BaselineChange, Basis, BumpObservation, CodeReady, ContractBump, DepUpdate, ExplicitRequest,
    Intent, IntentClaim, MAX_DETAIL_BYTES, MAX_PATHS, Move, NeedsReconcile, PipeliningState, Plan,
    Proof, ReconcileBaseline, ReconcileReason, ReconcileState, SpeculativeDep, UnlockOn, Upstream,
    gate,
};
pub(crate) use worker::wait_intent;
pub use worker::{StopAt, intent_note, recover, run_one, spawn_reconcile_worker};
