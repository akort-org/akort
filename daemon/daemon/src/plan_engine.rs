//! Plan decisions of the plan-engine crate, plus the runs that need a daemon.

pub mod pipelining;
pub mod verify;

pub use crate::bound::adopt_evidence::collect_adopt_evidence;
pub use akort_daemon_plan_engine::plan_engine::{
    AdoptEvidence, AdoptRequest, AdoptWorkspaceFenceGuard, Adoption, MAX_ADOPT_DIRTY_PATHS,
    MAX_ADOPT_TREE_ENTRIES, MAX_COMPACT_SELECTION, MAX_GRANT_PATHS, SettleOutcome,
    acquire_adopt_workspace_fence, adopt_agent, adopt_agent_fenced, adopt_fence_slot_present,
    blockers_for, canonical_path, canonical_scope, context_window_for, current_adoption, family_of,
    lane_blockers, lane_gate, lane_gate_with_blockers, lane_pr, node_launchable,
    parse_adopt_status, read_adopt_evidence, read_milestone_range, replay_adoption, untriaged,
    verify_adopt_evidence_off_lock, wait_for_adopt_fence_waiter,
};

pub mod commit_dag {
    pub use akort_daemon_plan_engine::plan_engine::commit_dag::{
        COMMIT_DAG_METHOD, CommitDagCommitted, CommitDagContractInput, CommitDagEdgeInput,
        CommitDagInput, CommitDagNodeInput, CommitDagOutcome, CommitDagRejected,
        MAX_COMMIT_DAG_RESPONSE_BYTES, MAX_NODE_ID_BYTES, authorize_commit_dag,
        canonical_request_bytes, evaluate_dry_run, execute_commit_dag,
    };
}

pub mod contracts {
    pub use akort_daemon_plan_engine::plan_engine::contracts::{
        publish_contract, required_outputs_blockers, required_outputs_met,
    };
}

pub mod review_gates {
    pub use akort_daemon_plan_engine::plan_engine::review_gates::{
        BLOCKING_FINDING_OPEN, CI_EVIDENCE_MISSING, CURRENT_PR_UNKNOWN,
        EXCLUSIVE_RESOURCE_LEASE_REQUIRED, FIX_NOW_REREVIEW_REQUIRED, FIX_NOW_UNRESOLVED,
        MISSION_FENCED, REVIEW_MISSING_OR_STALE, REVIEW_ROUND_ALREADY_ADMITTED, REVIEW_ROUND_CAP,
        STAGE_CHECK_UNMET, UNCERTAIN_FENCED, UNTRIAGED, USE_LAND_LANE, VERIFICATION_MISSING,
        WAITING_ON_CROSS_FAMILY_QUOTA, apply_round_override, blockers_for, blocking_findings,
        check_cross_family, compute_review_and_finding_blockers, context_window_for, family_of,
        is_blocking, lane_blockers, lane_gate, lane_gate_with_blockers, lane_pr,
        mark_done_blockers, requires_pr, review_delta, rewrite_vs_patch_due, untriaged,
    };
}

pub mod scope {
    pub use akort_daemon_plan_engine::plan_engine::scope::{
        MAX_INSPECT_FAILED_ENTRIES, check_scope_criteria, completion_gate, deny_waiver, get_scope,
        inheritance_header, lane_inspect, lane_inspect_with_blockers, touches_waiver, update_scope,
    };
}

pub mod shape {
    pub use akort_daemon_plan_engine::plan_engine::shape::{
        HUB_FILE_NAMES, MAX_LANE_FILES, MAX_LANE_TOP_LEVEL_MODULES, MAX_VALIDATE_CONTRACT_BYTES,
        MAX_VALIDATE_DEPS_PER_NODE, MAX_VALIDATE_DIAGNOSTICS, MAX_VALIDATE_INCIDENT_EDGE_VISITS,
        MAX_VALIDATE_NODE_ID_BYTES, MAX_VALIDATE_NODES, MAX_VALIDATE_OWNERSHIP_BYTES,
        MAX_VALIDATE_OWNERSHIP_ENTRIES, MAX_VALIDATE_PATH_BYTES, MAX_VALIDATE_RESPONSE_BYTES,
        MAX_WIREUP_LANE_FILES, MIN_WIREUP_FANIN_LANES, ValidateStats, validate_plan,
        validate_plan_visible, validate_plan_visible_instrumented,
    };
}
