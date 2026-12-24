// SPDX-License-Identifier: AGPL-3.0-only
//! The account pool of the routing crate, plus the account commands and logins that need a daemon.

pub(crate) use akort_daemon_routing::routing::accounts::*;
pub use akort_daemon_routing::routing::accounts::{
    AccountError, AccountPool, AccountSource, Binding, FreshFailoverLaunch, LocalLoginCommand,
    LocalLoginConfig, LocalLoginOutcome, LocalLoginStatus, MOVE_AGENT_ID, MOVE_REASON, MoveFence,
    MoveOutcome, NewAccount, PendingMove, PoolDecision, RotationAttemptRecord, SecretScheme,
    account_secret_ref, assert_session_account_key, clear_local_login_config, disable, fence_key,
    get, harness_for_provider, has_managed_sources, home_env, is_managed_source,
    is_source_in_cliproxy_cooldown, list, list_account_sources, list_rotation_attempts,
    local_login_status, mint_account_secret, pick, provider_for_harness,
    record_cliproxy_snapshot_in_tx, record_quota_windows_in_tx, refresh_owner,
    resolve_and_verify_launch_home, set_label, set_local_login_config, set_priority,
    sync_routable_account_in_tx, verify_failover_launch, verify_fresh_launch,
    verify_isolated_cli_home, wait_local_login,
};

pub(crate) mod identity {
    pub(crate) use akort_daemon_routing::routing::accounts::identity::*;

    pub(crate) use crate::bound::accounts::admit_import;
}
pub(crate) mod login_receipt;
pub(crate) mod named_login;
pub(crate) use crate::bound::accounts::{
    add_account_source, admit_add_account_source, admit_remove_account_source,
    admit_update_account_source, local_login_settled, update_account_source, writer_read,
};
pub use crate::cliproxy_refresh::{
    record_cliproxy_snapshot, record_quota_windows, recover_moves_async, recover_moves_with_reader,
    refresh_cliproxy_telemetry, spawn_cliproxy_refresh_loop,
};
#[cfg(windows)]
pub(crate) use crate::fsutil::is_unique_file_id;
pub(crate) use login_receipt::LOGIN_SESSION_KIND;
pub(crate) use named_login::admit_named_login;
