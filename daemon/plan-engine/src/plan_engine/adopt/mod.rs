mod command;
mod evidence;
mod git_dirs;

#[cfg(any(test, feature = "test-support"))]
pub(super) use command::mission_owner_stamp;
#[doc(hidden)]
pub use command::{
    ADOPT_GIT_TIMEOUT, MAX_ADOPT_GIT_STDOUT_BYTES, adoption_stamp_valid, agent_adopt_stamp,
    has_live_adoption_with_stamp, read_adoption_stamp,
};
pub use command::{
    AdoptEvidence, AdoptRequest, Adoption, adopt_agent, current_adoption, replay_adoption,
};
pub(super) use command::{adopt_epoch_key, clear_adoption_baseline};
#[doc(hidden)]
pub use evidence::{
    AdoptSandboxDir, ProcessGroupGuard, adopt_git_argv, build_sealed_git_dir, pin_sealed_head,
    refuse_uncommitted,
};
pub use evidence::{
    MAX_UNCOMMITTED_LISTED, MAX_UNCOMMITTED_LISTED_BYTES, UNCOMMITTED_PATHS, UncommittedPaths,
    parse_adopt_status, uncommitted_paths,
};
#[doc(hidden)]
pub use git_dirs::{
    ValidatedGitDirs, reject_gitlinks_in_listing, reject_submodules_root,
    resolve_validated_git_dirs,
};

#[cfg(test)]
#[path = "evidence_tests.rs"]
mod adopt_evidence_tests;

#[cfg(test)]
mod lane_owner_tests;
