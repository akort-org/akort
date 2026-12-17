// SPDX-License-Identifier: AGPL-3.0-only
//! Unified priority-ordered provider account pool over `account_sources` (migration 0012); every call nests a savepoint in the caller's transaction.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use akort_proto::ConversionError;
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::OwnedMutexGuard;

use super::cliproxy::{AuthFileSnapshot, CliProxyEndpoint, ProxyReader};
use crate::error::DaemonError;
use crate::harness::session_store::{self, HandleState, LaunchMarker, StoreError};
use crate::mesh::credentials::{self, CredentialError};
use crate::mesh::refresh::AccountLocks;
use crate::storage::validate_account_home;
use crate::v1;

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

/// The one name the secret store files an account's API key under; a `secret_ref` must be exactly this.
pub fn account_secret_ref(scheme: SecretScheme, provider: &str, account_id: &str) -> String {
    let scheme = match scheme {
        SecretScheme::Keychain => "keychain",
        SecretScheme::Vault => "vault",
    };
    format!("{scheme}:akort/account/{provider}/{account_id}/api-key")
}

/// The secret-store key a `secret_ref` names: the ref without its `keychain:` or `vault:` scheme.
pub(crate) fn secret_key(secret_ref: &str) -> Option<&str> {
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
    pub generation: u64,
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

/// The env var an official CLI reads its isolated Local home from.
pub fn home_env(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        "codex" => Some("CODEX_HOME"),
        _ => None,
    }
}

/// CLIProxy reads the pool took itself for one operation, keyed by account_id, each begun at its `now_ms`.
type ProxyReads = HashMap<String, Result<AuthFileSnapshot, &'static str>>;

/// Owns the filesystem side of the pool (`$STATE_DIR/accounts`, the live homes it must never touch) and its CLIProxy reader.
pub struct AccountPool {
    state_dir: PathBuf,
    accounts_root: PathBuf,
    owner_uid: u32,
    live_links: Vec<PathBuf>,
    live_homes: Vec<PathBuf>,
    pins: Mutex<HashMap<PathBuf, (u64, u64)>>,
    reader: Arc<dyn ProxyReader>,
}

impl AccountPool {
    pub fn new(
        state_dir: &Path,
        user_home: Option<&Path>,
        reader: Arc<dyn ProxyReader>,
    ) -> Result<Self, AccountError> {
        let state = state_dir.canonicalize().map_err(io_error)?;
        let owner_uid = std::fs::metadata(&state).map_err(io_error)?.uid();
        let live_links: Vec<_> = user_home
            .into_iter()
            .flat_map(|home| [home.join(".claude"), home.join(".codex")])
            .collect();
        let live_homes = live_links
            .iter()
            .map(|live| live.canonicalize().unwrap_or_else(|_| live.clone()))
            .collect();
        let pool = Self {
            accounts_root: state.join("accounts"),
            state_dir: state,
            owner_uid,
            live_links,
            live_homes,
            pins: Mutex::default(),
            reader,
        };
        pool.dir_chain(&[], true)?;
        Ok(pool)
    }

    pub fn local_home(&self, provider: &str, account_id: &str) -> PathBuf {
        self.accounts_root.join(provider).join(account_id)
    }

    /// Creates the isolated home an official CLI login writes into, never through a symlink.
    pub fn prepare_local_home(
        &self,
        provider: &str,
        account_id: &str,
    ) -> Result<PathBuf, AccountError> {
        single_component("provider", provider)?;
        single_component("account_id", account_id)?;
        let home = self.local_home(provider, account_id);
        self.ensure_not_live(&home)?;
        let (_, created) = self.dir_chain(&[provider, account_id], true)?;
        let checked = self.contained_home(provider, account_id, &home);
        if checked.is_err() && created && std::fs::remove_dir(&home).is_ok() {
            self.pins().remove(&home);
        }
        checked
    }

    pub async fn register(
        &self,
        sql: &Connection,
        account: &NewAccount,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        let binding = self.checked_binding(account)?;
        let mut reads = self
            .read_proxies(sql, &account.provider, &account.provider_account_id, now_ms)
            .await?;
        let candidate = as_source(account, &binding);
        if let Binding::Cliproxy {
            ref base_url,
            ref secret_ref,
        } = binding
        {
            let read = self.read_proxy(base_url, secret_ref, now_ms).await?;
            reads.insert(account.account_id.clone(), read);
        }
        atomic(sql, || {
            if get(sql, &account.account_id)?.is_some() {
                return Err(AccountError::Duplicate(account.account_id.clone()));
            }
            ensure_can_activate(
                sql,
                &account.provider,
                &account.provider_account_id,
                &account.account_id,
            )?;
            ensure_remote_enabled(&candidate, &reads, i64::MIN)?;
            ensure_aliases_quiesced(sql, &candidate, &reads)?;
            insert(sql, account, &binding, true, now_ms)?;
            load(sql, &account.account_id)
        })
    }

    /// Rebinds an account within its source kind; a kind change is a fenced move, and a CLIProxy base never changes.
    pub fn update(
        &self,
        sql: &Connection,
        account_id: &str,
        binding: Binding,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        atomic(sql, || {
            let current = load(sql, account_id)?;
            ensure_not_moving(sql, &current)?;
            if binding.kind() != current.binding.kind() {
                return Err(AccountError::InvalidMove(
                    "a source kind change goes through begin_move",
                ));
            }
            let binding = self.checked_binding(&NewAccount {
                binding,
                ..as_new(&current)
            })?;
            write_binding(sql, &current, &binding, now_ms)?;
            load(sql, account_id)
        })
    }

    /// Re-enables an account; the pool reads CLIProxy to show it enabled and every CLIProxy alias disabled upstream.
    pub async fn enable(
        &self,
        sql: &Connection,
        account_id: &str,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        let current = load(sql, account_id)?;
        let reads = self
            .read_proxies(sql, &current.provider, &current.provider_account_id, now_ms)
            .await?;
        atomic(sql, || {
            let current = load(sql, account_id)?;
            ensure_not_moving(sql, &current)?;
            ensure_no_pending_move(sql, &current.provider, &current.provider_account_id)?;
            ensure_remote_enabled(&current, &reads, i64::MIN)?;
            self.activate(sql, &current, &reads, now_ms)?;
            load(sql, account_id)
        })
    }

    /// Phase 1 of a Local <-> CLIProxy move: stage the target disabled, then disable the old owner; the move keeps the refresh lock.
    pub fn begin_move(
        &self,
        sql: &Connection,
        fence: MoveFence,
        from_account_id: &str,
        target: &NewAccount,
        now_ms: i64,
    ) -> Result<PendingMove, AccountError> {
        let (attempt_id, source, staged) = atomic(sql, || {
            let source = load(sql, from_account_id)?;
            let expected = fence_key(&source.provider, &source.provider_account_id);
            if fence.key != expected {
                return Err(AccountError::FenceMismatch {
                    expected,
                    held: fence.key.clone(),
                });
            }
            ensure_no_pending_move(sql, &source.provider, &source.provider_account_id)?;
            if !source.enabled {
                return Err(AccountError::InvalidMove("only the enabled owner moves"));
            }
            if target.provider != source.provider
                || target.provider_account_id != source.provider_account_id
            {
                return Err(AccountError::InvalidMove(
                    "a move keeps the provider and provider account",
                ));
            }
            let movable =
                |b: &Binding| matches!(b, Binding::Local { .. } | Binding::Cliproxy { .. });
            if !movable(&source.binding)
                || !movable(&target.binding)
                || source.binding.kind() == target.binding.kind()
            {
                return Err(AccountError::InvalidMove(
                    "a move goes between Local and CLIProxy",
                ));
            }
            ensure_unfenced(sql, &source.provider, &source.provider_account_id)?;
            let binding = self.checked_binding(target)?;
            stage_target(sql, target, &binding, now_ms)?;
            let attempt_id = uuid::Uuid::now_v7().to_string();
            sql.execute(
                "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                   to_account_id, reason, outcome, started_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
                params![
                    attempt_id,
                    MOVE_AGENT_ID,
                    source.provider,
                    source.account_id,
                    target.account_id,
                    MOVE_REASON,
                    now_ms
                ],
            )?;
            set_enabled(sql, from_account_id, false, now_ms)?;
            Ok((attempt_id, source, load(sql, &target.account_id)?))
        })?;
        Ok(PendingMove {
            attempt_id,
            provider: source.provider,
            provider_account_id: source.provider_account_id,
            from_account_id: source.account_id,
            to_account_id: staged.account_id,
            from_generation: source.generation,
            to_generation: staged.generation,
            _fence: fence,
        })
    }

    /// Phase 2: enables the staged target once the old owner is proven quiesced by a read the pool takes now.
    pub async fn complete_move(
        &self,
        sql: &Connection,
        pending: &PendingMove,
        now_ms: i64,
    ) -> Result<MoveOutcome, AccountError> {
        let reads = self
            .read_proxies(sql, &pending.provider, &pending.provider_account_id, now_ms)
            .await?;
        let (started_at_ms, source) = atomic(sql, || {
            let (started_at_ms, source, target) = verified_move(sql, pending)?;
            ensure_unfenced(sql, &pending.provider, &pending.provider_account_id)?;
            if source.enabled {
                return Err(AccountError::InvalidMove("the old owner is still enabled"));
            }
            ensure_quiesced(sql, &source, &reads, started_at_ms)?;
            ensure_remote_enabled(&target, &reads, started_at_ms)?;
            self.activate(sql, &target, &reads, now_ms)?;
            Ok((started_at_ms, source))
        })?;
        // GET-only: CLIProxy can still re-enable the source after this read; the durable fence is the integration gate.
        let reads = self
            .read_proxies(sql, &pending.provider, &pending.provider_account_id, now_ms)
            .await?;
        let outcome = atomic(sql, || {
            let (_, _, target) = verified_move(sql, pending)?;
            settle_switch(
                sql,
                &pending.attempt_id,
                started_at_ms,
                &source,
                &target,
                &reads,
                now_ms,
            )
        })?;
        match outcome {
            MoveOutcome::UpstreamReactivated => Err(AccountError::UpstreamReactivated {
                account_id: source.account_id,
            }),
            outcome => Ok(outcome),
        }
    }

    /// Rolls back once the target side is quiesced; `now_ms` is when the rollback began.
    pub async fn abort_move(
        &self,
        sql: &Connection,
        pending: &PendingMove,
        now_ms: i64,
    ) -> Result<MoveOutcome, AccountError> {
        let reads = self
            .read_proxies(sql, &pending.provider, &pending.provider_account_id, now_ms)
            .await?;
        atomic(sql, || {
            let (started_at_ms, source, target) = verified_move(sql, pending)?;
            self.roll_back(
                sql,
                &pending.attempt_id,
                started_at_ms,
                &source,
                &target,
                &reads,
                now_ms,
            )
        })
    }

    /// Boot, before any refresh: switch a move whose target alone is enabled, else roll back once the target side is quiesced.
    pub async fn recover_moves(
        &self,
        sql: &Connection,
        now_ms: i64,
    ) -> Result<Vec<(String, MoveOutcome)>, AccountError> {
        let mut stmt = sql.prepare(
            "SELECT attempt_id, from_account_id, to_account_id, started_at_ms FROM rotation_attempts
             WHERE agent_id = ?1 AND outcome = 'pending' ORDER BY started_at_ms, attempt_id",
        )?;
        let attempts = stmt
            .query_map(params![MOVE_AGENT_ID], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut settled = Vec::with_capacity(attempts.len());
        for (attempt_id, from, to, started_at_ms) in attempts {
            let moved = load(sql, &from)?;
            let reads = self
                .read_proxies(sql, &moved.provider, &moved.provider_account_id, now_ms)
                .await?;
            let outcome = atomic(sql, || {
                let (source, target) = (load(sql, &from)?, load(sql, &to)?);
                if target.enabled && !source.enabled {
                    match settle_switch(
                        sql,
                        &attempt_id,
                        started_at_ms,
                        &source,
                        &target,
                        &reads,
                        now_ms,
                    ) {
                        Err(AccountError::RemoteNotEnabled { .. }) => {}
                        settled => return settled,
                    }
                }
                match self.roll_back(
                    sql,
                    &attempt_id,
                    started_at_ms,
                    &source,
                    &target,
                    &reads,
                    now_ms,
                ) {
                    Err(AccountError::OwnerNotQuiesced { .. }) => {
                        Ok(MoveOutcome::AwaitingQuiescence)
                    }
                    other => other,
                }
            })?;
            settled.push((attempt_id, outcome));
        }
        Ok(settled)
    }

    /// A CLIProxy source comes back only on a fresh read showing it enabled upstream; otherwise the move ends with no owner.
    #[allow(clippy::too_many_arguments)]
    fn roll_back(
        &self,
        sql: &Connection,
        attempt_id: &str,
        started_at_ms: i64,
        source: &AccountSource,
        target: &AccountSource,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<MoveOutcome, AccountError> {
        set_enabled(sql, &target.account_id, false, now_ms)?;
        ensure_quiesced(sql, target, reads, started_at_ms)?;
        let outcome = match ensure_remote_enabled(source, reads, started_at_ms) {
            Ok(()) => {
                self.activate(sql, source, reads, now_ms)?;
                MoveOutcome::RolledBack
            }
            Err(AccountError::RemoteNotEnabled { .. }) => MoveOutcome::RolledBackWithoutOwner,
            Err(error) => return Err(error),
        };
        finish_move(sql, attempt_id, outcome, now_ms)?;
        Ok(outcome)
    }

    /// The one path that re-enables a row: revalidates the binding (F180 home, F169), F175 and F309 first.
    fn activate(
        &self,
        sql: &Connection,
        account: &AccountSource,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        let binding = self.checked_binding(&as_new(account))?;
        ensure_no_active_alias(
            sql,
            &account.provider,
            &account.provider_account_id,
            &account.account_id,
        )?;
        ensure_aliases_quiesced(sql, account, reads)?;
        write_binding(sql, account, &binding, now_ms)?;
        set_enabled(sql, &account.account_id, true, now_ms)
    }

    /// Reads every CLIProxy alias of one provider account through the pool's own reader, begun at `now_ms`.
    async fn read_proxies(
        &self,
        sql: &Connection,
        provider: &str,
        provider_account_id: &str,
        now_ms: i64,
    ) -> Result<ProxyReads, AccountError> {
        let mut reads = ProxyReads::new();
        for account in list(sql, provider)? {
            let Binding::Cliproxy {
                ref base_url,
                ref secret_ref,
            } = account.binding
            else {
                continue;
            };
            if account.provider_account_id != provider_account_id {
                continue;
            }
            let read = self.read_proxy(base_url, secret_ref, now_ms).await?;
            reads.insert(account.account_id, read);
        }
        Ok(reads)
    }

    async fn read_proxy(
        &self,
        base_url: &str,
        secret_ref: &str,
        now_ms: i64,
    ) -> Result<Result<AuthFileSnapshot, &'static str>, AccountError> {
        let origin = proxy_origin(base_url)?;
        Ok(match self.reader.auth_files(base_url, secret_ref).await {
            Ok(files) => Ok(AuthFileSnapshot::new(origin, now_ms, files)),
            Err(_) => Err("the CLIProxy auth-files read failed"),
        })
    }

    /// F311: a live home that now resolves, through any symlinks, to the inode of a level of our chain is refused.
    fn ensure_no_live_identity(&self, chain: &[(u64, u64)]) -> Result<(), AccountError> {
        for live in &self.live_links {
            let Ok(meta) = std::fs::metadata(live) else {
                continue;
            };
            if chain.contains(&(meta.dev(), meta.ino())) {
                return Err(AccountError::LiveHome { home: live.clone() });
            }
        }
        Ok(())
    }

    fn pins(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, (u64, u64)>> {
        self.pins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Early lexical guard: a home equal to, inside, or containing a canonical live CLI home is refused.
    fn ensure_not_live(&self, home: &Path) -> Result<(), AccountError> {
        if self
            .live_homes
            .iter()
            .any(|live| home.starts_with(live) || live.starts_with(home))
        {
            return Err(AccountError::LiveHome {
                home: home.to_path_buf(),
            });
        }
        Ok(())
    }

    fn checked_binding(&self, account: &NewAccount) -> Result<Binding, AccountError> {
        single_component("account_id", &account.account_id)?;
        single_component("provider", &account.provider)?;
        let binding = match &account.binding {
            Binding::Local { home_path } => Binding::Local {
                home_path: self.contained_home(
                    &account.provider,
                    &account.account_id,
                    home_path,
                )?,
            },
            Binding::Cliproxy { base_url, .. } => {
                proxy_origin(base_url)?;
                account.binding.clone()
            }
            other => other.clone(),
        };
        if let Some(url) = binding.base_url() {
            plain_authority(url)?;
        }
        if let Some(secret_ref) = binding.secret_ref() {
            issued_secret_ref(secret_ref, &account.provider, &account.account_id)?;
        }
        let (owner, _) = binding.refresh_owner();
        akort_proto::validate_account_source(&v1::AccountSource {
            kind: Some(binding.kind() as i32),
            harness_key: account.provider.clone(),
            upstream_identity: account.provider_account_id.clone(),
            priority: account.priority,
            base_url: binding.base_url().map(str::to_owned),
            secret_ref: binding.secret_ref().map(str::to_owned),
            refresh_owner: Some(owner as i32),
            home_path: binding.home_path(),
            generation: 1,
            ..Default::default()
        })?;
        Ok(binding)
    }

    /// F180: the home is exactly `$STATE_DIR/accounts/<provider>/<account_id>`, every level a real owned dir, never a live CLI home.
    fn contained_home(
        &self,
        provider: &str,
        account_id: &str,
        home: &Path,
    ) -> Result<PathBuf, AccountError> {
        let raw = home.to_str().ok_or(AccountError::Invalid {
            field: "home_path",
            reason: "not UTF-8".into(),
        })?;
        validate_account_home(raw).map_err(|error| AccountError::Invalid {
            field: "home_path",
            reason: error.to_string(),
        })?;
        let escape = |reason| AccountError::HomeContainment {
            home: home.to_path_buf(),
            reason,
        };
        if home.components().any(|c| c == Component::ParentDir) {
            return Err(escape("contains `..`"));
        }
        let canonical = home
            .canonicalize()
            .map_err(|_| escape("does not resolve to an existing directory"))?;
        self.ensure_not_live(&canonical)?;
        let expected = self.local_home(provider, account_id);
        if canonical != expected {
            return Err(escape(
                "does not resolve to its own $STATE_DIR/accounts/<provider>/<account_id>",
            ));
        }
        let (chain, _) = self.dir_chain(&[provider, account_id], false)?;
        self.ensure_no_live_identity(&chain)?;
        Ok(canonical)
    }

    /// Walks `accounts/<components>` with `openat(O_NOFOLLOW)`, creating levels 0700 when asked, and pins each level's (dev, ino).
    /// Returns the state dir's and every level's identity, and whether the last level was just created.
    fn dir_chain(
        &self,
        components: &[&str],
        create: bool,
    ) -> Result<(Vec<(u64, u64)>, bool), AccountError> {
        use rustix::fs::{CWD, Mode, OFlags, fchmod, fstat, mkdirat, openat};
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let private = Mode::from_raw_mode(0o700);
        let mut fd = openat(CWD, &self.state_dir, flags, Mode::empty())
            .map_err(|error| io_error(error.into()))?;
        let mut path = self.state_dir.clone();
        let root = fstat(&fd).map_err(|error| io_error(error.into()))?;
        let mut chain = vec![(root.st_dev as u64, root.st_ino as u64)];
        let mut created = false;
        // A same-uid attacker who can write into the 0700 state dir is outside the threat model.
        let mut pins = self.pins();
        for component in std::iter::once("accounts").chain(components.iter().copied()) {
            path.push(component);
            let escape = |reason| AccountError::HomeContainment {
                home: path.clone(),
                reason,
            };
            if create {
                match mkdirat(&fd, component, private) {
                    Ok(()) => created = true,
                    Err(rustix::io::Errno::EXIST) => created = false,
                    Err(error) => return Err(io_error(error.into())),
                }
            }
            fd = openat(&fd, component, flags | OFlags::NOFOLLOW, Mode::empty())
                .map_err(|_| escape("is a symlink or not a directory"))?;
            let mut stat = fstat(&fd).map_err(|error| io_error(error.into()))?;
            if stat.st_uid != self.owner_uid {
                return Err(escape("is not owned by the state dir's owner"));
            }
            if create && stat.st_mode & 0o077 != 0 {
                fchmod(&fd, private).map_err(|error| io_error(error.into()))?;
                stat = fstat(&fd).map_err(|error| io_error(error.into()))?;
            }
            if stat.st_mode & 0o077 != 0 {
                return Err(escape("is not private (0700)"));
            }
            let identity = (stat.st_dev as u64, stat.st_ino as u64);
            if *pins.entry(path.clone()).or_insert(identity) != identity {
                return Err(escape("was replaced after it was created"));
            }
            chain.push(identity);
        }
        Ok((chain, created))
    }
}

pub fn disable(
    sql: &Connection,
    account_id: &str,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        ensure_not_moving(sql, &load(sql, account_id)?)?;
        set_enabled(sql, account_id, false, now_ms)?;
        load(sql, account_id)
    })
}

pub fn set_priority(
    sql: &Connection,
    account_id: &str,
    priority: u32,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        ensure_not_moving(sql, &load(sql, account_id)?)?;
        sql.execute(
            "UPDATE account_sources SET priority = ?2, updated_at_ms = ?3 WHERE account_id = ?1",
            params![account_id, priority, now_ms],
        )?;
        load(sql, account_id)
    })
}

const COLUMNS: &str = "account_id, provider, provider_account_id, source_kind, priority, enabled,
    home_path, base_url, secret_ref, generation";

pub fn get(sql: &Connection, account_id: &str) -> Result<Option<AccountSource>, AccountError> {
    sql.query_row(
        &format!("SELECT {COLUMNS} FROM account_sources WHERE account_id = ?1"),
        params![account_id],
        read_row,
    )
    .optional()?
    .transpose()
}

/// Every row of `provider`, disabled ones included, in pick order.
pub fn list(sql: &Connection, provider: &str) -> Result<Vec<AccountSource>, AccountError> {
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM account_sources WHERE provider = ?1 ORDER BY priority, account_id"
    ))?;
    let rows = stmt
        .query_map(params![provider], read_row)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().collect()
}

/// Keeps a pinned agent on its healthy account; otherwise a fresh session, Local before CLIProxy when it left a Local account.
pub fn pick(
    sql: &Connection,
    provider: &str,
    pinned_account_id: Option<&str>,
    healthy: impl Fn(&AccountSource) -> bool,
    handoff_artifact_id: Option<String>,
) -> Result<PoolDecision, AccountError> {
    let candidates: Vec<_> = routable(sql, provider)?
        .into_iter()
        .filter(|account| healthy(account))
        .collect();
    let Some(pinned) = pinned_account_id else {
        let account = candidates
            .into_iter()
            .next()
            .ok_or_else(|| AccountError::Exhausted(provider.to_owned()))?;
        return Ok(PoolDecision::Assign { account });
    };
    if let Some(account) = candidates.iter().find(|a| a.account_id == pinned) {
        return Ok(PoolDecision::Stay {
            account: account.clone(),
        });
    }
    let local = |a: &AccountSource| matches!(a.binding, Binding::Local { .. });
    let from_local = get(sql, pinned)?.is_some_and(|a| local(&a));
    let account = candidates
        .iter()
        .find(|a| from_local && local(a))
        .or(candidates.first())
        .cloned()
        .ok_or_else(|| AccountError::Exhausted(provider.to_owned()))?;
    Ok(PoolDecision::FreshSession {
        from_account_id: pinned.to_owned(),
        account,
        handoff_artifact_id,
    })
}

/// The sole enabled refresh owner; a pending move has none, so a refresh mid-move is refused.
pub fn refresh_owner(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<Option<AccountSource>, AccountError> {
    ensure_no_pending_move(sql, provider, provider_account_id)?;
    active_alias(sql, provider, provider_account_id)
}

/// Opaque owners refresh regardless of our row: Local needs no live harness session, CLIProxy a pool read begun after `after_ms` showing its auth_index disabled.
fn ensure_quiesced(
    sql: &Connection,
    account: &AccountSource,
    reads: &ProxyReads,
    after_ms: i64,
) -> Result<(), AccountError> {
    let busy = |reason| AccountError::OwnerNotQuiesced {
        account_id: account.account_id.clone(),
        reason,
    };
    match account.binding {
        Binding::Local { .. } => {
            let live = session_store::list(sql, None)?.into_iter().any(|handle| {
                handle.key.account_key == account.account_id
                    && !(matches!(handle.state, HandleState::Hibernated | HandleState::Closed)
                        && handle.launch_marker == LaunchMarker::Idle)
            });
            if live {
                return Err(busy("a harness session still holds its home"));
            }
            Ok(())
        }
        Binding::Cliproxy { .. } => match proven_disabled(account, reads, after_ms) {
            Ok(true) => Ok(()),
            Ok(false) => Err(busy("CLIProxy shows its auth_index enabled")),
            Err(reason) => Err(busy(reason)),
        },
        Binding::Custom { .. } => Ok(()),
    }
}

/// F309: before a row takes over, every other alias of its provider account must be quiesced upstream, whatever its SQLite row says.
fn ensure_aliases_quiesced(
    sql: &Connection,
    account: &AccountSource,
    reads: &ProxyReads,
) -> Result<(), AccountError> {
    for alias in list(sql, &account.provider)? {
        if alias.provider_account_id == account.provider_account_id
            && alias.account_id != account.account_id
        {
            ensure_quiesced(sql, &alias, reads, i64::MIN)?;
        }
    }
    Ok(())
}

/// A CLIProxy row is enabled only on a pool read, begun after `after_ms`, showing its auth_index enabled.
fn ensure_remote_enabled(
    account: &AccountSource,
    reads: &ProxyReads,
    after_ms: i64,
) -> Result<(), AccountError> {
    if !matches!(account.binding, Binding::Cliproxy { .. }) {
        return Ok(());
    }
    let refused = |reason| AccountError::RemoteNotEnabled {
        account_id: account.account_id.clone(),
        reason,
    };
    match proven_disabled(account, reads, after_ms) {
        Ok(false) => Ok(()),
        Ok(true) => Err(refused("CLIProxy shows its auth_index disabled")),
        Err(reason) => Err(refused(reason)),
    }
}

/// The one proof rule: the pool's own read of this account's immutable base, begun strictly after `after_ms`, naming its exact auth_index.
fn proven_disabled(
    account: &AccountSource,
    reads: &ProxyReads,
    after_ms: i64,
) -> Result<bool, &'static str> {
    let snapshot = reads
        .get(&account.account_id)
        .ok_or("no CLIProxy read was taken")?
        .as_ref()
        .map_err(|reason| *reason)?;
    if snapshot.request_started_at_ms() <= after_ms {
        return Err("the CLIProxy read began before the move");
    }
    snapshot
        .auth_index_disabled(&account.provider, &account.account_id)
        .ok_or("CLIProxy does not list its auth_index exactly once")
}

/// Ends a move whose target is enabled: switched, unless the CLIProxy source is not shown still disabled, which disables the target again.
fn settle_switch(
    sql: &Connection,
    attempt_id: &str,
    started_at_ms: i64,
    source: &AccountSource,
    target: &AccountSource,
    reads: &ProxyReads,
    now_ms: i64,
) -> Result<MoveOutcome, AccountError> {
    ensure_remote_enabled(target, reads, started_at_ms)?;
    let reactivated = matches!(source.binding, Binding::Cliproxy { .. })
        && proven_disabled(source, reads, started_at_ms) != Ok(true);
    let outcome = if reactivated {
        set_enabled(sql, &target.account_id, false, now_ms)?;
        MoveOutcome::UpstreamReactivated
    } else {
        MoveOutcome::Switched
    };
    finish_move(sql, attempt_id, outcome, now_ms)?;
    Ok(outcome)
}

/// Owner writes to an account a pending move references would change what the move proves; only the move's own phases and recovery write it.
fn ensure_not_moving(sql: &Connection, account: &AccountSource) -> Result<(), AccountError> {
    let moving: bool = sql.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM account_sources a WHERE a.account_id = ?2 AND {IN_PENDING_MOVE})"),
        params![MOVE_AGENT_ID, account.account_id],
        |row| row.get(0),
    )?;
    if moving {
        return Err(AccountError::MoveInProgress {
            provider: account.provider.clone(),
            provider_account_id: account.provider_account_id.clone(),
        });
    }
    Ok(())
}

/// A CLIProxy account's `account_id` is its CLIProxy `auth_index`, immutable by the 0012 trigger.
fn proxy_origin(base_url: &str) -> Result<String, AccountError> {
    CliProxyEndpoint::parse(base_url)
        .map(|endpoint| endpoint.origin())
        .map_err(|error| AccountError::Invalid {
            field: "base_url",
            reason: error.to_string(),
        })
}

/// Checks the token against its pending `rotation_attempts` row and both accounts' generations.
fn verified_move(
    sql: &Connection,
    pending: &PendingMove,
) -> Result<(i64, AccountSource, AccountSource), AccountError> {
    let row: Option<(String, String, String, i64)> = sql
        .query_row(
            "SELECT provider, from_account_id, to_account_id, started_at_ms FROM rotation_attempts
             WHERE attempt_id = ?1 AND agent_id = ?2 AND outcome = 'pending'",
            params![pending.attempt_id, MOVE_AGENT_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let (provider, from, to, started_at_ms) =
        row.ok_or(AccountError::InvalidMove("no such pending move"))?;
    if provider != pending.provider
        || from != pending.from_account_id
        || to != pending.to_account_id
    {
        return Err(AccountError::MoveTokenMismatch(
            "the token does not match its attempt",
        ));
    }
    let (source, target) = (load(sql, &from)?, load(sql, &to)?);
    let bound = |account: &AccountSource| {
        account.provider == pending.provider
            && account.provider_account_id == pending.provider_account_id
    };
    if !bound(&source) || !bound(&target) {
        return Err(AccountError::MoveTokenMismatch(
            "an account no longer names the moved provider account",
        ));
    }
    if source.generation != pending.from_generation || target.generation != pending.to_generation {
        return Err(AccountError::MoveTokenMismatch(
            "an account binding changed during the move",
        ));
    }
    Ok((started_at_ms, source, target))
}

/// True for an `account_sources a` row that a pending move names as its source or its target; `?1` is `MOVE_AGENT_ID`.
const IN_PENDING_MOVE: &str = "EXISTS (SELECT 1 FROM rotation_attempts r
    WHERE r.agent_id = ?1 AND r.outcome = 'pending'
      AND (r.from_account_id = a.account_id OR r.to_account_id = a.account_id))";

/// F331: enabled rows outside any pending move, read in one statement so a move cannot publish between two reads.
fn routable(sql: &Connection, provider: &str) -> Result<Vec<AccountSource>, AccountError> {
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM account_sources a
         WHERE a.provider = ?2 AND a.enabled = 1 AND NOT {IN_PENDING_MOVE}
         ORDER BY a.priority, a.account_id"
    ))?;
    let rows = stmt
        .query_map(params![MOVE_AGENT_ID, provider], read_row)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().collect()
}

fn finish_move(
    sql: &Connection,
    attempt_id: &str,
    outcome: MoveOutcome,
    now_ms: i64,
) -> Result<(), AccountError> {
    let outcome = match outcome {
        MoveOutcome::Switched => "switched",
        MoveOutcome::RolledBack
        | MoveOutcome::RolledBackWithoutOwner
        | MoveOutcome::UpstreamReactivated => "failed",
        MoveOutcome::AwaitingQuiescence => return Ok(()),
    };
    let finished = sql.execute(
        "UPDATE rotation_attempts SET outcome = ?2, finished_at_ms = ?3
         WHERE attempt_id = ?1 AND agent_id = ?4 AND outcome = 'pending'",
        params![attempt_id, outcome, now_ms, MOVE_AGENT_ID],
    )?;
    if finished != 1 {
        return Err(AccountError::MoveTokenMismatch("the move already finished"));
    }
    Ok(())
}

/// Inserts the move target disabled, or rebinds the same disabled target a rolled-back move left.
fn stage_target(
    sql: &Connection,
    target: &NewAccount,
    binding: &Binding,
    now_ms: i64,
) -> Result<(), AccountError> {
    let Some(existing) = get(sql, &target.account_id)? else {
        return insert(sql, target, binding, false, now_ms);
    };
    if existing.enabled
        || existing.provider != target.provider
        || existing.provider_account_id != target.provider_account_id
        || existing.binding.kind() != binding.kind()
    {
        return Err(AccountError::Duplicate(target.account_id.clone()));
    }
    write_binding(sql, &existing, binding, now_ms)?;
    sql.execute(
        "UPDATE account_sources SET priority = ?2, updated_at_ms = ?3 WHERE account_id = ?1",
        params![target.account_id, target.priority, now_ms],
    )?;
    Ok(())
}

fn ensure_no_pending_move(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<(), AccountError> {
    let pending: bool = sql.query_row(
        "SELECT EXISTS (SELECT 1 FROM rotation_attempts r
           JOIN account_sources a ON a.account_id = r.from_account_id
           WHERE r.agent_id = ?1 AND r.outcome = 'pending'
             AND a.provider = ?2 AND a.provider_account_id = ?3)",
        params![MOVE_AGENT_ID, provider, provider_account_id],
        |row| row.get(0),
    )?;
    if pending {
        return Err(AccountError::MoveInProgress {
            provider: provider.to_owned(),
            provider_account_id: provider_account_id.to_owned(),
        });
    }
    Ok(())
}

/// Wave 3D-1 refresh fence: a durable `refresh_in_progress` marker or an owner transfer blocks a move.
fn ensure_unfenced(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<(), AccountError> {
    let key = fence_key(provider, provider_account_id);
    match credentials::load_account(sql, &key)? {
        Some(row) if row.refresh_in_progress || row.transfer_id.is_some() => {
            Err(AccountError::RefreshFenced { fence_key: key })
        }
        _ => Ok(()),
    }
}

fn ensure_can_activate(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
    account_id: &str,
) -> Result<(), AccountError> {
    ensure_no_pending_move(sql, provider, provider_account_id)?;
    ensure_no_active_alias(sql, provider, provider_account_id, account_id)
}

/// F175: a native and a CLIProxy alias of one provider account are never both enabled.
fn ensure_no_active_alias(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
    account_id: &str,
) -> Result<(), AccountError> {
    match active_alias(sql, provider, provider_account_id)? {
        Some(active) if active.account_id != account_id => Err(AccountError::AliasConflict {
            provider: provider.to_owned(),
            provider_account_id: provider_account_id.to_owned(),
            active_account_id: active.account_id,
        }),
        _ => Ok(()),
    }
}

fn active_alias(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<Option<AccountSource>, AccountError> {
    sql.query_row(
        &format!(
            "SELECT {COLUMNS} FROM account_sources
             WHERE provider = ?1 AND provider_account_id = ?2 AND enabled = 1"
        ),
        params![provider, provider_account_id],
        read_row,
    )
    .optional()?
    .transpose()
}

/// F169: the authority is plain `host[:port]`, so no credential can ride in userinfo or the port.
fn plain_authority(url: &str) -> Result<(), AccountError> {
    let invalid = || AccountError::Invalid {
        field: "base_url",
        reason: "the authority must be a plain host[:port]".into(),
    };
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(invalid)?;
    let authority = rest.split('/').next().unwrap_or_default();
    let (host_ok, port) = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed.split_once(']').ok_or_else(invalid)?;
            let port = match after {
                "" => None,
                _ => Some(after.strip_prefix(':').ok_or_else(invalid)?),
            };
            let ipv6 = !host.is_empty() && host.chars().all(|c| c.is_ascii_hexdigit() || c == ':');
            (ipv6, port)
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            let name = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
            (name, port)
        }
    };
    let port_ok = port.is_none_or(|port| {
        (1..=5).contains(&port.len())
            && port.chars().all(|c| c.is_ascii_digit())
            && port.parse::<u16>().is_ok()
    });
    if host_ok && port_ok {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn issued_secret_ref(
    secret_ref: &str,
    provider: &str,
    account_id: &str,
) -> Result<(), AccountError> {
    let issued = [SecretScheme::Keychain, SecretScheme::Vault]
        .into_iter()
        .any(|scheme| account_secret_ref(scheme, provider, account_id) == secret_ref);
    if issued {
        Ok(())
    } else {
        Err(AccountError::Invalid {
            field: "secret_ref",
            reason: "must be the secret store's ref for this account".into(),
        })
    }
}

fn insert(
    sql: &Connection,
    account: &NewAccount,
    binding: &Binding,
    enabled: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    sql.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, home_path, base_url, secret_ref, generation,
           created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?11)",
        params![
            account.account_id,
            account.provider,
            account.provider_account_id,
            binding.kind_sql(),
            account.priority,
            enabled,
            binding.refresh_owner().1,
            binding.home_path(),
            binding.base_url(),
            binding.secret_ref(),
            now_ms
        ],
    )?;
    Ok(())
}

/// Writes a binding, bumping the generation exactly when it changed (the 0012 trigger requires it).
fn write_binding(
    sql: &Connection,
    current: &AccountSource,
    binding: &Binding,
    now_ms: i64,
) -> Result<(), AccountError> {
    if *binding == current.binding {
        return Ok(());
    }
    if let (Binding::Cliproxy { base_url: was, .. }, Binding::Cliproxy { base_url, .. }) =
        (&current.binding, binding)
        && was != base_url
    {
        return Err(AccountError::Invalid {
            field: "base_url",
            reason: "a CLIProxy account's base is fixed; register a new account to rebind".into(),
        });
    }
    sql.execute(
        "UPDATE account_sources SET home_path = ?2, base_url = ?3, secret_ref = ?4,
           generation = generation + 1, updated_at_ms = ?5
         WHERE account_id = ?1",
        params![
            current.account_id,
            binding.home_path(),
            binding.base_url(),
            binding.secret_ref(),
            now_ms
        ],
    )?;
    Ok(())
}

fn set_enabled(
    sql: &Connection,
    account_id: &str,
    enabled: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    sql.execute(
        "UPDATE account_sources SET enabled = ?2, updated_at_ms = ?3
         WHERE account_id = ?1 AND enabled <> ?2",
        params![account_id, enabled, now_ms],
    )?;
    Ok(())
}

fn load(sql: &Connection, account_id: &str) -> Result<AccountSource, AccountError> {
    get(sql, account_id)?.ok_or_else(|| AccountError::NotFound(account_id.to_owned()))
}

fn as_source(account: &NewAccount, binding: &Binding) -> AccountSource {
    AccountSource {
        account_id: account.account_id.clone(),
        provider: account.provider.clone(),
        provider_account_id: account.provider_account_id.clone(),
        priority: account.priority,
        enabled: false,
        binding: binding.clone(),
        generation: 0,
    }
}

fn as_new(account: &AccountSource) -> NewAccount {
    NewAccount {
        account_id: account.account_id.clone(),
        provider: account.provider.clone(),
        provider_account_id: account.provider_account_id.clone(),
        priority: account.priority,
        binding: account.binding.clone(),
    }
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<AccountSource, AccountError>> {
    let kind: String = row.get(3)?;
    let home: Option<String> = row.get(6)?;
    let base_url: Option<String> = row.get(7)?;
    let secret_ref: Option<String> = row.get(8)?;
    let binding = match (kind.as_str(), home, base_url, secret_ref) {
        ("local", Some(home), None, _) => Ok(Binding::Local {
            home_path: PathBuf::from(home),
        }),
        ("cliproxy", None, Some(base_url), Some(secret_ref)) => Ok(Binding::Cliproxy {
            base_url,
            secret_ref,
        }),
        ("custom", None, Some(base_url), secret_ref) => Ok(Binding::Custom {
            base_url,
            secret_ref,
        }),
        _ => Err(AccountError::Invalid {
            field: "source_kind",
            reason: format!("stored row does not match source kind {kind}"),
        }),
    };
    let (account_id, provider, provider_account_id) = (row.get(0)?, row.get(1)?, row.get(2)?);
    let (priority, enabled, generation) = (row.get(4)?, row.get(5)?, row.get::<_, i64>(9)? as u64);
    Ok(binding.map(|binding| AccountSource {
        account_id,
        provider,
        provider_account_id,
        priority,
        enabled,
        binding,
        generation,
    }))
}

fn single_component(field: &'static str, value: &str) -> Result<(), AccountError> {
    let mut components = Path::new(value).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if part == value => Ok(()),
        _ => Err(AccountError::Invalid {
            field,
            reason: "must be a single path component".into(),
        }),
    }
}

fn io_error(error: std::io::Error) -> AccountError {
    AccountError::Daemon(DaemonError::Invalid(format!("account home: {error}")))
}

/// Local/native boot-time move settlement hook (filled by `w4b-int-accounts`); runs synchronously
/// inside `AkortDaemon::open` before `settle_interrupted_refreshes` for pending-move fencing.
pub(crate) fn recover_moves_at_boot(
    _tx: &mut crate::storage::Tx,
) -> Result<usize, crate::error::Rejection> {
    Ok(0)
}

/// Async boot-time move recovery seam (filled by `w4b-int-accounts`): performs upstream
/// CLIProxy probes then settles pending moves transactionally via `daemon.host(...)`
/// before Mode 2, outbox workers, and live refresh tasks start.
pub async fn recover_moves_async(_daemon: &crate::daemon::AkortDaemon) -> Result<usize, String> {
    Ok(0)
}

pub(crate) struct AdmittedAccountOp;

pub(crate) async fn admit_add_account_source(
    _daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &akort_proto::v1::AddAccountSourceRequest,
) -> AdmittedAccountOp {
    AdmittedAccountOp
}

pub(crate) fn add_account_source(
    _tx: &mut crate::storage::Tx,
    _request: &akort_proto::v1::AddAccountSourceRequest,
    _admitted: AdmittedAccountOp,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) async fn admit_update_account_source(
    _daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &akort_proto::v1::UpdateAccountSourceRequest,
) -> AdmittedAccountOp {
    AdmittedAccountOp
}

pub(crate) fn update_account_source(
    _tx: &mut crate::storage::Tx,
    _request: &akort_proto::v1::UpdateAccountSourceRequest,
    _admitted: AdmittedAccountOp,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) async fn admit_remove_account_source(
    _daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &akort_proto::v1::RemoveAccountSourceRequest,
) -> AdmittedAccountOp {
    AdmittedAccountOp
}

pub(crate) fn remove_account_source(
    _tx: &mut crate::storage::Tx,
    _request: &akort_proto::v1::RemoveAccountSourceRequest,
    _admitted: AdmittedAccountOp,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) fn reorder_account_sources(
    _tx: &mut crate::storage::Tx,
    _request: &akort_proto::v1::ReorderAccountSourcesRequest,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub fn list_account_sources(
    _sql: &rusqlite::Connection,
    _request: &akort_proto::v1::ListAccountSourcesRequest,
) -> Result<akort_proto::v1::ListAccountSourcesResponse, crate::error::DaemonError> {
    Err(crate::error::DaemonError::Unsupported(
        "ListAccountSources".into(),
    ))
}

/// Nests in the caller's transaction (or opens one), so a rejection rolls back every write it made.
fn atomic<T>(
    sql: &Connection,
    body: impl FnOnce() -> Result<T, AccountError>,
) -> Result<T, AccountError> {
    sql.execute_batch("SAVEPOINT account_pool")?;
    match body() {
        Ok(value) => {
            sql.execute_batch("RELEASE account_pool")?;
            Ok(value)
        }
        Err(error) => {
            sql.execute_batch("ROLLBACK TO account_pool; RELEASE account_pool")?;
            Err(error)
        }
    }
}
