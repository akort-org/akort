//! Plan DAG decisions: per-node revisions, file grants, typed review follow-ups, the triage and
//! landing gates, effect claims and atomic `plan_compact` with immutable archive tombstones.

#[cfg(test)]
use akort_proto::v1;
#[cfg(test)]
use akort_proto::v1::IssueCode;

use crate::mission::target;
#[cfg(test)]
use crate::storage::Accepted;

mod adopt;
pub mod commit_dag;
mod compact;
pub mod contracts;
#[doc(hidden)]
pub mod grants;
mod launch;
mod nodes;
mod origin;
pub mod pipelining;
mod pr_commands;
pub(crate) mod pr_order;
pub mod review_gates;
pub mod scope;
pub mod shape;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
pub mod verify;

pub use crate::effects::SettleOutcome;
#[doc(hidden)]
pub use crate::effects::settle_effect;
pub use crate::fsutil::canonical_path;
pub use crate::ledger::canonical_scope;
pub(crate) use crate::ledger::is_node_archived;
#[doc(hidden)]
pub use crate::ledger::node_target;
pub use crate::selection::MAX_COMPACT_SELECTION;
#[doc(hidden)]
pub use adopt::{
    ADOPT_GIT_TIMEOUT, AdoptSandboxDir, MAX_ADOPT_GIT_STDOUT_BYTES, ProcessGroupGuard,
    ValidatedGitDirs, acquire_adopt_workspace_fence_with_git, adopt_fence_fingerprint,
    adopt_git_argv, adoption_stamp_valid, agent_adopt_stamp, build_sealed_git_dir,
    has_live_adoption_with_stamp, read_adoption_stamp, reject_gitlinks_in_listing,
    reject_submodules_root, resolve_validated_git_dirs, worktree_tree_fingerprint,
};
pub use adopt::{
    AdoptEvidence, AdoptRequest, AdoptWorkspaceFenceGuard, Adoption, MAX_ADOPT_DIRTY_PATHS,
    MAX_ADOPT_TREE_ENTRIES, acquire_adopt_workspace_fence, adopt_agent, adopt_agent_fenced,
    adopt_fence_slot_present, current_adoption, parse_adopt_status, read_adopt_evidence,
    replay_adoption, verify_adopt_evidence_off_lock, wait_for_adopt_fence_waiter,
};
#[cfg(any(test, feature = "test-support"))]
use adopt::{adopt_epoch_key, clear_adoption_baseline, mission_owner_stamp};
pub use compact::read_milestone_range;
#[doc(hidden)]
pub use compact::{claim_effect, compact_plan};
#[doc(hidden)]
pub use grants::grant_files;
pub(crate) use grants::release_files;
#[doc(hidden)]
pub use launch::run_ready;
pub use launch::{
    DESIGN_LEDGER, DESIGN_VERIFICATION_BUDGET, RUN_READY_OWNER_UNAVAILABLE, decode_node_ids,
    launch_ready, node_launchable,
};
#[cfg(test)]
use launch::{encode_node_ids, name_over_budget};
pub(crate) use nodes::allocate_edge_storage_key;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use nodes::edge_storage_key;
#[doc(hidden)]
pub use nodes::{add_edge, add_node, edit_node, live_node, put_node};
use nodes::{bump_structure, check_evidence_ref, lock_key};
pub(crate) use pr_commands::link_pr;
#[doc(hidden)]
pub use pr_commands::{approve_pr, reply, resolve_thread, retry_landing, watch_pr};
pub use review_gates::{
    blockers_for, context_window_for, current_pr, family_of, lane_blockers, lane_gate,
    lane_gate_with_blockers, untriaged,
};
#[doc(hidden)]
pub use review_gates::{
    land_lane, mark_done, mark_done_admitted, review_submit, triage_finding, update_finding,
};
#[doc(hidden)]
pub use verify::plan_verify_lane;

pub const MAX_GRANT_PATHS: usize = 512;

#[cfg(test)]
mod origin_tests;
#[cfg(test)]
mod run_ready_tests;
