//! Update state of the updater crate, plus the commands that need a daemon.

pub use crate::bound::update_status::{
    dispatch_pending_activation, get_update_status, settle_desktop_handoff,
    settle_desktop_handoff_failed,
};
pub(crate) use crate::bound::updates::{
    admit_apply_update, admit_cancel_update, admit_check_for_update, admit_set_update_policy,
    admit_stage_update,
};
pub use crate::update_check::{run_auto_check_once, spawn_auto_check};
pub(crate) use akort_daemon_updater::updater::control::*;
pub use akort_daemon_updater::updater::control::{
    ActivationHook, DEFAULT_BETA_MANIFEST_URL, DEFAULT_DRAIN_GRACE_SECS,
    DEFAULT_STABLE_MANIFEST_URL, DESKTOP_HANDOFF_CLAIM_PREFIX, DESKTOP_HANDOFF_CONSUMED_FILE,
    DESKTOP_HANDOFF_FAILED_FILE, DESKTOP_HANDOFF_FILE, DESKTOP_HANDOFF_LOCK_FILE,
    DESKTOP_HANDOFF_SCHEMA_VERSION, DaemonActivationOutcome, DesktopHandoffClaim,
    DesktopHandoffRecord, DesktopHandoffVerifyOptions, MAX_DRAIN_GRACE_SECS, PENDING_RPCS,
    PendingDaemonActivation, UpdaterOverrideGuard, UpdaterRuntimeOverrides, claim_desktop_handoff,
    claim_desktop_handoff_with, complete_desktop_handoff_if_installed, install_runtime_overrides,
    read_desktop_handoff, read_desktop_handoff_with, record_daemon_activation_outcome,
    should_run_auto_check, wait_for_active_stage, wait_for_post_commit,
};
