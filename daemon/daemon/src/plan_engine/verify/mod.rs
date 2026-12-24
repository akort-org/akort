//! Lane verification of the plan-engine crate, plus the worker that needs a daemon.

mod worker;

pub(crate) use akort_daemon_plan_engine::plan_engine::verify::*;
pub use akort_daemon_plan_engine::plan_engine::verify::{
    DiffBudget, DiffCounts, LEASE_REQUIRED, LanePolicy, MANIFEST_MEDIA_TYPE, ManifestRecord,
    VerifyCommand, VerifyConfig, commands_hash, manifest_path, policy_hash, read_manifest_counts,
    scan_patch_stats, settle_attempt,
};
pub use worker::{
    AttemptOutcome, AttemptSpec, PathScope, StopAt, run_attempt, run_one, spawn_verify_worker,
    sweep_orphans,
};
