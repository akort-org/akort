//! Plan decisions of the plan-engine crate, plus the runs that need a daemon.

pub mod pipelining;
pub mod verify;

pub use crate::bound::adopt_evidence::collect_adopt_evidence;
pub(crate) use akort_daemon_plan_engine::plan_engine::*;
pub use akort_daemon_plan_engine::plan_engine::{
    AdoptEvidence, AdoptRequest, AdoptWorkspaceFenceGuard, Adoption, MAX_ADOPT_DIRTY_PATHS,
    MAX_ADOPT_TREE_ENTRIES, MAX_COMPACT_SELECTION, MAX_GRANT_PATHS, SettleOutcome,
    acquire_adopt_workspace_fence, adopt_agent, adopt_agent_fenced, adopt_fence_slot_present,
    blockers_for, canonical_path, canonical_scope, commit_dag, context_window_for, contracts,
    current_adoption, family_of, lane_blockers, lane_gate, lane_gate_with_blockers, lane_pr,
    node_launchable, parse_adopt_status, read_adopt_evidence, read_milestone_range,
    replay_adoption, review_gates, scope, shape, untriaged, verify_adopt_evidence_off_lock,
    wait_for_adopt_fence_waiter,
};
