//! Pipelining decisions of the plan-engine crate, plus the command and the worker that need a daemon.

pub mod command {
    pub use akort_daemon_runtime::plan_engine::pipelining::command::MarkCodeReadyRequest;
}

pub use akort_daemon_plan_engine::plan_engine::pipelining::{
    BaselineChange, Basis, BumpObservation, CodeReady, ContractBump, DepUpdate, ExplicitRequest,
    Intent, IntentClaim, MAX_DETAIL_BYTES, MAX_PATHS, Move, NeedsReconcile, PipeliningState, Plan,
    Proof, ReconcileBaseline, ReconcileReason, ReconcileState, SpeculativeDep, UnlockOn, Upstream,
};
pub use akort_daemon_supervisor::plan_engine::pipelining::worker::{
    StopAt, intent_note, recover, run_one, spawn_reconcile_worker,
};

pub mod gate {
    pub use akort_daemon_plan_engine::plan_engine::pipelining::gate::{
        CONTRACT_BUMPED, DISPOSITION_MISSING, LINEAGE_UNPROVEN, LOCAL_TIP_MOVED,
        LOCAL_TIP_UNRESOLVED, MOVE_IN_PROGRESS, NEEDS_RECONCILE, RECONCILE_PENDING, blockers,
    };
}
