mod command;
mod evidence;
mod fence;
mod fingerprint;
mod git_dirs;

#[cfg(any(test, feature = "test-support"))]
pub(super) use command::mission_owner_stamp;
#[doc(hidden)]
pub use command::{
    ADOPT_GIT_TIMEOUT, MAX_ADOPT_GIT_STDOUT_BYTES, adoption_stamp_valid, agent_adopt_stamp,
    has_live_adoption_with_stamp, read_adoption_stamp,
};
pub use command::{
    AdoptEvidence, AdoptRequest, Adoption, MAX_ADOPT_DIRTY_PATHS, adopt_agent, adopt_agent_fenced,
    current_adoption, replay_adoption,
};
pub(super) use command::{adopt_epoch_key, clear_adoption_baseline};
#[doc(hidden)]
pub use evidence::{AdoptSandboxDir, ProcessGroupGuard, adopt_git_argv, build_sealed_git_dir};
pub use evidence::{parse_adopt_status, read_adopt_evidence, verify_adopt_evidence_off_lock};
#[doc(hidden)]
pub use fence::acquire_adopt_workspace_fence_with_git;
pub use fence::{
    AdoptWorkspaceFenceGuard, MAX_ADOPT_TREE_ENTRIES, acquire_adopt_workspace_fence,
    adopt_fence_slot_present, wait_for_adopt_fence_waiter,
};
#[cfg(all(test, target_os = "linux"))]
use fingerprint::worktree_tree_fingerprint_with_cap;
#[doc(hidden)]
pub use fingerprint::{adopt_fence_fingerprint, worktree_tree_fingerprint};
#[doc(hidden)]
pub use git_dirs::{
    ValidatedGitDirs, reject_gitlinks_in_listing, reject_submodules_root,
    resolve_validated_git_dirs,
};

#[cfg(all(test, target_os = "linux"))]
#[path = "evidence_tests.rs"]
mod adopt_evidence_tests;

#[cfg(test)]
mod lane_owner_tests;
