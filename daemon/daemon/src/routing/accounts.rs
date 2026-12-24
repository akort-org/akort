// SPDX-License-Identifier: AGPL-3.0-only
//! The account pool of the routing crate, plus the account refresh that needs a daemon.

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

pub use crate::cliproxy_refresh::{
    record_cliproxy_snapshot, record_quota_windows, recover_moves_async, recover_moves_with_reader,
    refresh_cliproxy_telemetry, spawn_cliproxy_refresh_loop,
};
