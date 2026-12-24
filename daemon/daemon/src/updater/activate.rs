//! Activation of the updater crate, plus its start from a running daemon.

pub use crate::bound::update_status::begin_daemon_activation;
pub(crate) use akort_daemon_updater::updater::activate::*;
pub use akort_daemon_updater::updater::activate::{
    ActivationFaultPoint, ActivationPlan, ActivationRuntimeGuard, ActivationRuntimeHooks,
    BootRecovery, BootRecoveryHooks, CANDIDATE_PREFLIGHT_ARG, DAEMON_BINARY_NAME, FaultAction,
    HookFuture, MAX_DAEMON_BINARY_BYTES, PRE_UPDATE_DB_FILE, PREFLIGHT_UPDATE_ID_ARG,
    RESUME_HANDOFF_SCHEMA_VERSION, ResumeHandoffEntry, UPDATE_LOCK_FILE, UPDATE_LOCK_GUARD_FILE,
    UPDATE_LOCK_SCHEMA_VERSION, UPDATE_RESUME_HANDOFF_FILE, UpdateLaunchAction, UpdateLockGuard,
    UpdateLockPhase, UpdateLockState, UpdateResumeHandoff, acquire_update_lock,
    check_update_lock_for_launch, commit_activation_point, extract_daemon_binary,
    install_activation_runtime, is_activation_locked, mark_handoff_agent_resumed, prepare_drain,
    read_resume_handoff, read_update_lock_state, recover_forward_after_commit,
    recover_interrupted_update_on_boot, remove_resume_handoff_if_complete,
    resume_pending_handoff_after_rollback, rollback_failed_activation, run_activation,
    run_candidate_preflight_barrier, snapshot_database, spawn_candidate_preflight,
    swap_candidate_binary, verify_preflight_fence, write_resume_handoff,
};
