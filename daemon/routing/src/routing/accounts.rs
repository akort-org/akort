// SPDX-License-Identifier: AGPL-3.0-only
//! Unified priority-ordered provider account pool over `account_sources`; every call nests a savepoint in the caller's transaction.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_proto::ConversionError;
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::OwnedMutexGuard;

use super::cliproxy::{
    AuthFile, AuthFileSnapshot, CliProxyEndpoint, CliProxyError, ProxyReader, cache_dir_key,
};
use super::live_homes::live_cli_homes;
use crate::capacity::DEFAULT_ACCOUNT_CAPACITY;
use crate::clock::ts;
use crate::containment::{DirChainError, DirChainMode, walk_private_dir_chain};
use crate::error::{DaemonError, Rejection};
use crate::state::{AccountMeta, account_status};
use crate::storage::validate_account_home;
use crate::storage::{Accepted, Decision, Tx};
use crate::v1;

use akort_daemon_kernel::ledger::bump;
pub use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_kernel::mesh::account_locks::AccountLocks;
use akort_daemon_kernel::mesh::credential_row::{self, CredentialError};
use akort_daemon_kernel::session::{
    self, HandleState, LaunchMarker, QuotaWindowSample, SessionBinding, SessionKey, StoreError,
};

#[cfg(target_os = "linux")]
mod browser_launcher;
#[doc(hidden)]
pub mod endpoint;
mod home_pin;
#[doc(hidden)]
pub mod identity;
#[doc(hidden)]
pub mod login_process;
#[cfg(all(test, unix))]
mod no_source_tests;
#[doc(hidden)]
pub use login_process::open_login_url;
mod register;
#[cfg(all(test, unix))]
mod unsupported_binding_tests;
#[doc(hidden)]
pub mod usable;
#[cfg(any(windows, test))]
pub(crate) use crate::fsutil::is_unique_file_id;
#[doc(hidden)]
pub use home_pin::HomePin;
use home_pin::verify_pin;
pub use register::{SourceBinding, register_source};

/// `rotation_attempts.agent_id` of an owner source move; agent ids are UUIDv7 and never contain `:`.
pub const MOVE_AGENT_ID: &str = "owner:account-move";
pub const MOVE_REASON: &str = "account_source_move";

#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("account source field {field} is invalid: {reason}")]
    Invalid { field: &'static str, reason: String },
    #[error("account home {home:?} escapes its isolated home: {reason}")]
    HomeContainment { home: PathBuf, reason: &'static str },
    #[error("account home {home:?} is a live CLI home")]
    LiveHome { home: PathBuf },
    #[error("the files of this {provider} login contradict each other: {reason}")]
    LoginConflict {
        provider: String,
        reason: &'static str,
    },
    #[error("{provider} account {provider_account_id} is already active as {active_account_id}")]
    AliasConflict {
        provider: String,
        provider_account_id: String,
        active_account_id: String,
    },
    #[error("a source move is pending for {provider} account {provider_account_id}")]
    MoveInProgress {
        provider: String,
        provider_account_id: String,
    },
    #[error("the refresh-owner fence holds {fence_key}")]
    RefreshFenced { fence_key: String },
    #[error("the move needs the fence for {expected}, not {held}")]
    FenceMismatch { expected: String, held: String },
    #[error("account {account_id} still has a live refresh owner: {reason}")]
    OwnerNotQuiesced {
        account_id: String,
        reason: &'static str,
    },
    #[error("account {account_id} is not confirmed enabled upstream: {reason}")]
    RemoteNotEnabled {
        account_id: String,
        reason: &'static str,
    },
    #[error(
        "CLIProxy re-enabled {account_id} upstream before the move was verified; the Local target was disabled again"
    )]
    UpstreamReactivated { account_id: String },
    #[error("move token rejected: {0}")]
    MoveTokenMismatch(&'static str),
    #[error("account {0} not found")]
    NotFound(String),
    #[error("account {0} already exists")]
    Duplicate(String),
    #[error("invalid move: {0}")]
    InvalidMove(&'static str),
    #[error("no healthy {0} account")]
    Exhausted(String),
    #[error(
        "account {account_id} is reached through {kind}, which {provider} agents cannot use yet"
    )]
    UnsupportedBinding {
        account_id: String,
        kind: &'static str,
        provider: String,
    },
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Daemon(#[from] DaemonError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error(transparent)]
    Session(#[from] StoreError),
}

impl From<ConversionError> for AccountError {
    fn from(error: ConversionError) -> Self {
        let field = match &error {
            ConversionError::Missing { field }
            | ConversionError::UnknownEnum { field, .. }
            | ConversionError::InvalidRequestId { field, .. }
            | ConversionError::InvalidTimestamp { field }
            | ConversionError::BelowMinimum { field, .. }
            | ConversionError::AboveMaximum { field, .. }
            | ConversionError::Invalid { field, .. } => *field,
        };
        Self::Invalid {
            field,
            reason: error.to_string(),
        }
    }
}

/// What an account reaches; the source kind and its refresh owner follow from the variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    Local {
        home_path: PathBuf,
    },
    Cliproxy {
        base_url: String,
        secret_ref: String,
    },
    Custom {
        base_url: String,
        secret_ref: Option<String>,
    },
}

impl Binding {
    fn kind(&self) -> v1::AccountSourceKind {
        match self {
            Self::Local { .. } => v1::AccountSourceKind::Local,
            Self::Cliproxy { .. } => v1::AccountSourceKind::Cliproxy,
            Self::Custom { .. } => v1::AccountSourceKind::Custom,
        }
    }

    fn kind_sql(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::Cliproxy { .. } => "cliproxy",
            Self::Custom { .. } => "custom",
        }
    }

    fn refresh_owner(&self) -> (v1::AccountRefreshOwner, &'static str) {
        match self {
            Self::Local { .. } => (v1::AccountRefreshOwner::LocalHarness, "local_harness"),
            Self::Cliproxy { .. } => (v1::AccountRefreshOwner::Cliproxy, "cliproxy"),
            Self::Custom { .. } => (v1::AccountRefreshOwner::None, "none"),
        }
    }

    fn home_path(&self) -> Option<String> {
        match self {
            Self::Local { home_path } => Some(home_path.to_string_lossy().into_owned()),
            _ => None,
        }
    }

    fn base_url(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Cliproxy { base_url, .. } | Self::Custom { base_url, .. } => Some(base_url),
        }
    }

    fn secret_ref(&self) -> Option<&str> {
        match self {
            Self::Local { .. } => None,
            Self::Cliproxy { secret_ref, .. } => Some(secret_ref),
            Self::Custom { secret_ref, .. } => secret_ref.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretScheme {
    Keychain,
    Vault,
}

impl SecretScheme {
    const ALL: [Self; 2] = [Self::Keychain, Self::Vault];

    fn name(self) -> &'static str {
        match self {
            Self::Keychain => "keychain",
            Self::Vault => "vault",
        }
    }
}

/// The one name the secret store files an account's API key under; a `secret_ref` must be exactly this.
pub fn account_secret_ref(scheme: SecretScheme, provider: &str, account_id: &str) -> String {
    let scheme = scheme.name();
    format!("{scheme}:akort/account/{provider}/{account_id}/api-key")
}

/// The secret-store key a `secret_ref` names: the ref without its `keychain:` or `vault:` scheme.
#[doc(hidden)]
pub fn secret_key(secret_ref: &str) -> Option<&str> {
    secret_ref
        .strip_prefix("keychain:")
        .or_else(|| secret_ref.strip_prefix("vault:"))
        .filter(|key| !key.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAccount {
    pub account_id: String,
    pub provider: String,
    pub provider_account_id: String,
    pub priority: u32,
    pub binding: Binding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSource {
    pub account_id: String,
    pub provider: String,
    pub provider_account_id: String,
    pub priority: u32,
    pub enabled: bool,
    pub binding: Binding,
    /// The active client key slot of a CLIProxy account; its key is what agents show the proxy.
    pub client_secret_ref: Option<String>,
    pub generation: u64,
    pub label: String,
}

/// A pick never carries the previous account's session ids; a failover starts fresh from the handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolDecision {
    Stay {
        account: AccountSource,
    },
    Assign {
        account: AccountSource,
    },
    FreshSession {
        from_account_id: String,
        account: AccountSource,
        handoff_artifact_id: Option<String>,
    },
}

/// The refresh lock of one provider account, taken from the same `AccountLocks` the mesh refresh path uses.
#[derive(Debug)]
pub struct MoveFence {
    key: String,
    _guard: OwnedMutexGuard<()>,
}

impl MoveFence {
    pub async fn acquire(locks: &AccountLocks, provider: &str, provider_account_id: &str) -> Self {
        let key = fence_key(provider, provider_account_id);
        let guard = locks.lock(&key).await;
        Self { key, _guard: guard }
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

/// A move between its phases; it holds the refresh lock until it is dropped.
#[derive(Debug)]
pub struct PendingMove {
    pub attempt_id: String,
    pub provider: String,
    pub provider_account_id: String,
    pub from_account_id: String,
    pub to_account_id: String,
    from_generation: u64,
    to_generation: u64,
    _fence: MoveFence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveOutcome {
    Switched,
    RolledBack,
    /// Still pending with no owner enabled, until the target side is proven quiesced.
    AwaitingQuiescence,
    /// Finished as failed with neither side enabled: the CLIProxy source was not shown enabled upstream.
    RolledBackWithoutOwner,
    /// Finished as failed with the target disabled again: a post-commit read did not show the CLIProxy source still disabled.
    UpstreamReactivated,
}

/// The `AccountLocks` key that fences refresh, lease issuance and source moves of one provider account.
pub fn fence_key(provider: &str, provider_account_id: &str) -> String {
    format!("{provider}:{provider_account_id}")
}

/// CLIProxy reads the pool took itself for one operation, keyed by account_id, each begun at its `now_ms`. Only this module fills it.
#[doc(hidden)]
pub struct ProxyReads(HashMap<String, Result<AuthFileSnapshot, &'static str>>);

impl ProxyReads {
    /// Proves nothing: every check that needs a CLIProxy read refuses it.
    #[doc(hidden)]
    pub fn none() -> Self {
        Self(HashMap::new())
    }

    /// Every read that succeeded.
    #[doc(hidden)]
    pub fn snapshots(&self) -> impl Iterator<Item = &AuthFileSnapshot> {
        self.0.values().filter_map(|read| read.as_ref().ok())
    }
}

/// One CLIProxy row to read: `(account_id, base_url, secret_ref)`.
type ProxyTarget = (String, String, String);

mod admission;
mod client_key;
mod credential_epoch;
mod launch_source;
mod live_home;
mod local_login;
mod moves;
mod pool;
mod routable;
mod store;
mod wire;

use admission::io_error;
#[doc(hidden)]
pub use admission::{
    Admitted, AdmittedAccountOp, NoVaultProxyReader, RecoverError, account_admission_locks,
    recover_moves_at_boot,
};
pub use admission::{
    RotationAttemptRecord, assert_session_account_key, list_rotation_attempts, mint_account_secret,
};
pub use client_key::{ClientKeyGrant, read_client_key};
#[doc(hidden)]
pub use client_key::{
    ClientSlot, active_slot, client_secret_ref, ensure_client_ref_fits, ensure_proxied,
    ensure_takes_client_key, issued_client_slot, publish_client_key, validate_secret,
};
pub use credential_epoch::{
    CredentialState, advance_credential_epoch, confirm_credential, credential_state,
    credential_state_at, reject_credential,
};
pub use launch_source::{LaunchSource, launch_source_kind};
#[doc(hidden)]
pub use live_home::env_user_home;
use live_home::overlaps_live;
pub(crate) use live_home::resolve_path_with_dangling;
pub(super) use live_home::{CASE_INSENSITIVE_PATHS, paths_nest};
#[cfg(test)]
use live_home::{
    ancestor_identities, file_identity, identity_if_present, is_under_managed_accounts_with_case,
    paths_match_with_case, resolve_and_verify_launch_home_with_case,
};
pub use live_home::{resolve_and_verify_launch_home, verify_isolated_cli_home};
#[cfg(test)]
use local_login::MAX_LOCAL_LOGIN_ENTRIES;
pub use local_login::{
    LocalLoginConfig, LocalLoginOutcome, LocalLoginStatus, clear_local_login_config,
    local_login_status, set_local_login_config, wait_local_login,
};
#[doc(hidden)]
pub use local_login::{
    LocalLogins, ProviderSignIns, accounts_root, claim_login, end_login, local_logins,
    login_config, login_pending, open_login_database, provider_sign_ins, relogin_home, relogin_row,
    relogin_source, update_login,
};
pub use moves::FreshFailoverLaunch;
#[cfg(all(test, unix))]
use moves::still_pending;
#[doc(hidden)]
pub use moves::{PendingRow, pending_moves, proxy_targets};
use moves::{
    ensure_aliases_quiesced, ensure_can_activate, ensure_no_active_alias, ensure_no_pending_move,
    ensure_not_moving, ensure_remote_enabled, ensure_unfenced, proxy_origin, routable,
};
pub use pool::AccountPool;
#[doc(hidden)]
pub use routable::enabled_cliproxy_targets;
use routable::ensure_supported_binding;
pub use routable::{
    is_source_in_cliproxy_cooldown, record_cliproxy_snapshot_in_tx, record_quota_windows_in_tx,
    sync_routable_account_in_tx, unsupported_binding, verify_failover_launch, verify_fresh_launch,
};
use store::{COLUMNS, insert, insert_keyed, read_row, set_enabled, write_binding};
#[doc(hidden)]
pub use store::{
    as_new, as_source, ensure_insertable, issued_secret_ref, load, single_component,
    validate_label, write_label,
};
pub use store::{disable, get, list, pick, refresh_owner, set_label, set_priority};
#[cfg(all(test, unix))]
use wire::to_wire;
#[doc(hidden)]
pub use wire::{
    atomic, new_account_from_wire, new_account_from_wire_with_pool, rejection,
    remove_account_source, reorder_account_sources, source_ref, wire_source,
};
pub use wire::{harness_for_provider, list_account_sources, provider_for_harness};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_more;
