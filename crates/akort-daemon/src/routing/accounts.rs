// SPDX-License-Identifier: AGPL-3.0-only
//! Unified priority-ordered provider account pool over `account_sources` (migration 0012); every call nests a savepoint in the caller's transaction.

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
    AuthFile, AuthFileSnapshot, CliProxyEndpoint, CliProxyError, CliProxyLimits, ProxyReader,
    VaultProxyReader, cache_dir_key,
};
use crate::clock::ts;
use crate::containment::{DirChainError, DirChainMode, walk_private_dir_chain};
use crate::error::{DaemonError, Rejection};
use crate::harness::pool::{QuotaWindowSample, SessionBinding, SessionKey};
use crate::harness::session_store::{self, HandleState, LaunchMarker, StoreError};
use crate::mesh::credentials::{self, CredentialError};
use crate::mesh::refresh::AccountLocks;
use crate::mission::bump;
use crate::scheduler::DEFAULT_ACCOUNT_CAPACITY;
use crate::state::{AccountMeta, account_status};
use crate::storage::validate_account_home;
use crate::storage::{Accepted, Decision, Tx};
use crate::v1;

mod named_login;
use named_login::{NamedHome, NamedLogin, login_pending};
pub(crate) use named_login::{accounts_root, admit_named_login};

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

/// One CLIProxy row to read: `(account_id, base_url, secret_ref)`.
type ProxyTarget = (String, String, String);

/// F292: a Local home's `(st_dev, st_ino)` and the chain from the state dir down to it, as `account_sources` stores them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HomePin {
    dev: i64,
    ino: i64,
    chain: Vec<(i64, i64)>,
}

impl HomePin {
    fn from_identities(identities: &[(u64, u64)]) -> Self {
        let chain: Vec<_> = identities
            .iter()
            .map(|&(dev, ino)| (dev as i64, ino as i64))
            .collect();
        let (dev, ino) = *chain
            .last()
            .expect("a walked chain holds at least its base");
        Self { dev, ino, chain }
    }

    fn chain_json(&self) -> String {
        serde_json::to_string(&self.chain).expect("integer pairs serialize")
    }

    /// The pin a row stores, or `None` for a non-Local or legacy 0012 row.
    fn load(sql: &Connection, account_id: &str) -> Result<Option<Self>, AccountError> {
        let row: Option<(Option<i64>, Option<i64>, Option<String>)> = sql
            .query_row(
                "SELECT home_dev, home_ino, home_chain_pins FROM account_sources WHERE account_id = ?1",
                params![account_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((Some(dev), Some(ino), Some(chain))) = row else {
            return Ok(None);
        };
        let chain = serde_json::from_str(&chain).map_err(|error| AccountError::Invalid {
            field: "home_chain_pins",
            reason: error.to_string(),
        })?;
        Ok(Some(Self { dev, ino, chain }))
    }
}

/// F292: the live home must still be the pinned one; a legacy unpinned Local row records its first pin, all three columns at once.
fn reconcile_pin(
    sql: &Connection,
    account_id: &str,
    home: &Path,
    live: &HomePin,
) -> Result<(), AccountError> {
    let replaced = || AccountError::HomeContainment {
        home: home.to_path_buf(),
        reason: "was replaced after it was created",
    };
    match HomePin::load(sql, account_id)? {
        Some(pinned) if pinned == *live => Ok(()),
        Some(_) => Err(replaced()),
        None => {
            let updated = sql.execute(
                "UPDATE account_sources SET home_dev = ?2, home_ino = ?3, home_chain_pins = ?4
                 WHERE account_id = ?1 AND source_kind = 'local' AND home_dev IS NULL",
                params![account_id, live.dev, live.ino, live.chain_json()],
            )?;
            // Zero rows: another writer pinned it first, so its pin must be this one.
            if updated == 0 && HomePin::load(sql, account_id)?.as_ref() != Some(live) {
                return Err(replaced());
            }
            Ok(())
        }
    }
}

/// Resolves every symlink in `path` (at most 40 hops), keeping a missing tail lexically, so a dangling link still names its target.
/// The deepest existing ancestor is spelled as `std::fs::canonicalize` spells it (Windows: `\\?\C:\...`), so the result compares
/// equal to, and `starts_with`, other canonical paths whichever spelling `path` used.
pub(crate) fn resolve_path_with_dangling(path: &Path) -> Option<PathBuf> {
    canonical_with_missing_tail(&resolve_links_lexically(path)?)
}

/// `std::fs::canonicalize` of `path`'s deepest existing ancestor with the missing remainder appended unchanged.
fn canonical_with_missing_tail(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match std::fs::canonicalize(existing) {
            Ok(mut canonical) => {
                canonical.extend(missing.iter().rev());
                return Some(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(existing.file_name()?);
                existing = existing.parent()?;
            }
            Err(_) => return None,
        }
    }
}

/// Windows paths name the same file whatever their letter case, so path checks there ignore it.
pub(super) const CASE_INSENSITIVE_PATHS: bool = cfg!(windows);

/// Whether two path components name the same entry; with `case_insensitive`, `C:`/`\\?\c:` and `UNC`/`\\?\UNC` prefixes
/// match by drive or share, and names match ignoring case.
fn components_match(a: Component<'_>, b: Component<'_>, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return a == b;
    }
    match (a, b) {
        (Component::Prefix(a), Component::Prefix(b)) => {
            use std::path::Prefix::{Disk, UNC, VerbatimDisk, VerbatimUNC};
            match (a.kind(), b.kind()) {
                (Disk(a) | VerbatimDisk(a), Disk(b) | VerbatimDisk(b)) => {
                    a.eq_ignore_ascii_case(&b)
                }
                (
                    UNC(server_a, share_a) | VerbatimUNC(server_a, share_a),
                    UNC(server_b, share_b) | VerbatimUNC(server_b, share_b),
                ) => names_match(server_a, server_b) && names_match(share_a, share_b),
                _ => names_match(a.as_os_str(), b.as_os_str()),
            }
        }
        (Component::Normal(a), Component::Normal(b)) => names_match(a, b),
        (a, b) => a == b,
    }
}

/// Win32 name equality: trailing `.`/` ` are dropped and chars compare by NTFS-style single-char uppercase.
fn names_match(a: &OsStr, b: &OsStr) -> bool {
    fn folded(name: &str) -> impl Iterator<Item = char> + '_ {
        name.trim_end_matches(['.', ' ']).chars().map(|ch| {
            let mut upper = ch.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(single), None) => single,
                _ => ch,
            }
        })
    }
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => folded(a).eq(folded(b)),
        _ => a == b,
    }
}

/// Whether one path equals or contains the other, compared component by component.
pub(super) fn paths_nest(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    strip_base_with_case(a, b, case_insensitive).is_some()
        || strip_base_with_case(b, a, case_insensitive).is_some()
}

/// `path`'s components after `base`, when `path` starts with every component of `base`.
fn strip_base_with_case<'a>(
    path: &'a Path,
    base: &Path,
    case_insensitive: bool,
) -> Option<Vec<Component<'a>>> {
    let mut rest = path.components();
    for expected in base.components() {
        if !components_match(rest.next()?, expected, case_insensitive) {
            return None;
        }
    }
    Some(rest.collect())
}

/// Whether two resolved paths name the same location.
fn paths_match_with_case(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    strip_base_with_case(a, b, case_insensitive).is_some_and(|rest| rest.is_empty())
}

/// F646: whether resolved `path` is `$STATE_DIR/accounts` or sits under it; on Windows ([`CASE_INSENSITIVE_PATHS`]) a
/// missing tail spelled `ACCOUNTS` is still a managed home.
fn is_under_managed_accounts_with_case(
    path: &Path,
    canonical_state: &Path,
    case_insensitive: bool,
) -> bool {
    match strip_base_with_case(path, canonical_state, case_insensitive).as_deref() {
        Some([first, ..]) => components_match(
            *first,
            Component::Normal(OsStr::new("accounts")),
            case_insensitive,
        ),
        _ => false,
    }
}

fn resolve_links_lexically(path: &Path) -> Option<PathBuf> {
    const MAX_HOPS: usize = 40;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    fn push_reversed(pending: &mut Vec<std::ffi::OsString>, target: &Path) {
        let parts: Vec<_> = target
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_os_string()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            })
            .collect();
        pending.extend(parts.into_iter().rev());
    }
    fn root_of(path: &Path) -> PathBuf {
        path.components()
            .take_while(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
            .collect()
    }
    let mut pending = Vec::new();
    push_reversed(&mut pending, &absolute);
    let mut resolved = root_of(&absolute);
    let mut hops = 0;
    let mut missing = false;
    while let Some(part) = pending.pop() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&part);
        if missing {
            resolved = candidate;
            continue;
        }
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_HOPS {
                    return None;
                }
                let target = std::fs::read_link(&candidate).ok()?;
                if target.is_absolute() {
                    resolved = root_of(&target);
                } else if target.has_root() {
                    // Windows `\dir` targets are rooted on the link's own volume.
                    resolved = root_of(&resolved);
                }
                push_reversed(&mut pending, &target);
            }
            Ok(_) => resolved = candidate,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing = true;
                resolved = candidate;
            }
            Err(_) => return None,
        }
    }
    Some(resolved)
}

/// Whether a Windows `(volume serial, legacy file index)` pair can identify a file: ReFS and some network
/// filesystems report 0 or `u64::MAX` when no unique 64-bit ID exists, and such a pair proves nothing.
#[cfg(any(windows, test))]
pub(crate) fn is_unique_file_id(serial: u64, index: u64) -> bool {
    serial != 0 && index != 0 && index != u64::MAX
}

/// `path`'s `(st_dev, st_ino)` (Windows: volume serial and file index), following symlinks like `std::fs::metadata`.
#[cfg(unix)]
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// `path`'s `(st_dev, st_ino)` (Windows: volume serial and file index), following symlinks like `std::fs::metadata`.
#[cfg(windows)]
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let info = winapi_util::file::information(&file)?;
    let (serial, index) = (info.volume_serial_number(), info.file_index());
    if !is_unique_file_id(serial, index) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "file identity unavailable on this filesystem",
        ));
    }
    Ok((serial, index))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_path: &Path) -> std::io::Result<(u64, u64)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "file identity unavailable on this platform",
    ))
}

/// `$HOME`, falling back to `%USERPROFILE%` on Windows.
fn env_user_home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME");
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE"));
    home.map(PathBuf::from)
}

/// `path`'s [`file_identity`], or `None` when nothing is there; any other failure (including an identity the filesystem
/// cannot provide) is an error, so callers fail closed instead of reading it as "no overlap".
fn identity_if_present(path: &Path) -> std::io::Result<Option<(u64, u64)>> {
    match file_identity(path) {
        Ok(id) => Ok(Some(id)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The [`file_identity`] of `path` and every existing ancestor.
fn ancestor_identities(path: &Path) -> std::io::Result<Vec<(u64, u64)>> {
    path.ancestors()
        .filter_map(|level| identity_if_present(level).transpose())
        .collect()
}

/// F334: whether the live CLI home `live`, freshly resolved, equals, contains or sits inside `home`, by path or by inode;
/// an identity that cannot be read counts as an overlap.
/// `home_ancestry` holds the identities of `home`'s levels; `home_id` is `home`'s own when it exists.
fn overlaps_live(
    home: &Path,
    home_ancestry: &[(u64, u64)],
    home_id: Option<(u64, u64)>,
    live: &Path,
    case_insensitive: bool,
) -> bool {
    let resolved: Vec<PathBuf> = [live.canonicalize().ok(), resolve_path_with_dangling(live)]
        .into_iter()
        .flatten()
        .collect();
    if resolved
        .iter()
        .any(|live| paths_nest(home, live, case_insensitive))
    {
        return true;
    }
    match identity_if_present(live) {
        Ok(Some(live_id)) if home_ancestry.contains(&live_id) => return true,
        Ok(_) => {}
        Err(_) => return true,
    }
    home_id.is_some_and(|home_id| {
        resolved.iter().any(|live| {
            ancestor_identities(live).map_or(true, |identities| identities.contains(&home_id))
        })
    })
}

/// Launch-time recheck: an isolated CLI home is never a symlink and never equals, contains or sits inside a live `~/.claude` or `~/.codex`.
pub fn verify_isolated_cli_home(home: &Path, extra_user_homes: &[&Path]) -> Result<(), String> {
    if !home.is_absolute() || home.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "isolated CLI home {} must be an absolute path without `..`",
            home.display()
        ));
    }
    let env_home = env_user_home();
    let mut lives: Vec<PathBuf> = Vec::new();
    for user_home in env_home
        .iter()
        .map(PathBuf::as_path)
        .chain(extra_user_homes.iter().copied())
    {
        for live in [user_home.join(".claude"), user_home.join(".codex")] {
            if !lives.contains(&live) {
                lives.push(live);
            }
        }
    }
    let shown = home.display();
    let resolved = match std::fs::symlink_metadata(home) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("isolated CLI home {shown} is a symlink"));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(format!("isolated CLI home {shown} is not a directory"));
        }
        Ok(_) => home
            .canonicalize()
            .map_err(|error| format!("isolated CLI home {shown} does not resolve: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            resolve_path_with_dangling(home)
                .ok_or_else(|| format!("isolated CLI home {shown} does not resolve"))?
        }
        Err(error) => return Err(format!("isolated CLI home {shown} is unreadable: {error}")),
    };
    let unidentified =
        |error: std::io::Error| format!("isolated CLI home {shown} has no file identity: {error}");
    let ancestry = ancestor_identities(&resolved).map_err(unidentified)?;
    let home_id = identity_if_present(&resolved).map_err(unidentified)?;
    match lives
        .iter()
        .find(|live| overlaps_live(&resolved, &ancestry, home_id, live, CASE_INSENSITIVE_PATHS))
    {
        Some(live) => Err(format!(
            "isolated CLI home {shown} overlaps the live CLI home {}",
            live.display()
        )),
        None => Ok(()),
    }
}

/// Launch-time resolution of `(provider, account_key)`'s isolated CLI home: the explicit one or the account's own Local home,
/// held to live-home isolation, a strict private `O_NOFOLLOW` chain and its persisted F292 pin; `None` when it has no Local home.
pub fn resolve_and_verify_launch_home(
    daemon_state_dir: &Path,
    provider: &str,
    account_key: &str,
    explicit_home: Option<&Path>,
    extra_user_homes: &[&Path],
) -> Result<Option<PathBuf>, String> {
    resolve_and_verify_launch_home_with_case(
        daemon_state_dir,
        provider,
        account_key,
        explicit_home,
        extra_user_homes,
        CASE_INSENSITIVE_PATHS,
    )
}

fn resolve_and_verify_launch_home_with_case(
    daemon_state_dir: &Path,
    provider: &str,
    account_key: &str,
    explicit_home: Option<&Path>,
    extra_user_homes: &[&Path],
    case_insensitive: bool,
) -> Result<Option<PathBuf>, String> {
    let state = daemon_state_dir.canonicalize().map_err(|error| {
        format!(
            "daemon state dir {} does not resolve: {error}",
            daemon_state_dir.display()
        )
    })?;
    let db_path = state.join(crate::storage::DATABASE_FILE);
    let db = match db_path.exists() {
        true => Some(
            Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| format!("account database is unreadable: {error}"))?,
        ),
        false => None,
    };
    let checked_explicit = |dir: &Path| -> Result<PathBuf, String> {
        verify_isolated_cli_home(dir, extra_user_homes)?;
        resolve_path_with_dangling(dir)
            .ok_or_else(|| format!("isolated CLI home {} does not resolve", dir.display()))
    };
    let managed =
        |resolved: &Path| is_under_managed_accounts_with_case(resolved, &state, case_insensitive);
    if let Some(db) = &db
        && let Some(row) = get(db, account_key).map_err(|error| error.to_string())?
    {
        if row.provider != provider {
            return Err(format!(
                "account {account_key} belongs to {}, not {provider}",
                row.provider
            ));
        }
        if !row.enabled {
            return Err(format!("account {account_key} is disabled"));
        }
        ensure_not_moving(db, &row)
            .and_then(|()| ensure_no_pending_move(db, &row.provider, &row.provider_account_id))
            .map_err(|error| error.to_string())?;
        return match &row.binding {
            Binding::Local { home_path } => {
                verify_isolated_cli_home(home_path, extra_user_homes)?;
                verify_launch_account_home(
                    &state,
                    Some(db),
                    provider,
                    account_key,
                    home_path,
                    case_insensitive,
                )?;
                if let Some(dir) = explicit_home {
                    let explicit = checked_explicit(dir)?;
                    let registered = resolve_path_with_dangling(home_path);
                    if !registered.is_some_and(|registered| {
                        paths_match_with_case(&explicit, &registered, case_insensitive)
                    }) {
                        return Err(format!(
                            "explicit CLI home {} is not the registered Local home {} of account {account_key}",
                            dir.display(),
                            home_path.display()
                        ));
                    }
                }
                Ok(Some(home_path.clone()))
            }
            Binding::Cliproxy { .. } | Binding::Custom { .. } => match explicit_home {
                Some(dir) if managed(&checked_explicit(dir)?) => Err(format!(
                    "account {account_key} has no Local binding, so it cannot use account home {}",
                    dir.display()
                )),
                Some(dir) => Ok(Some(dir.to_path_buf())),
                None => Ok(None),
            },
        };
    }
    if let Some(dir) = explicit_home {
        let resolved = checked_explicit(dir)?;
        if !managed(&resolved) {
            return Ok(Some(dir.to_path_buf()));
        }
        verify_launch_account_home(
            &state,
            db.as_ref(),
            provider,
            account_key,
            &resolved,
            case_insensitive,
        )?;
        return Ok(Some(resolved));
    }
    if single_component("provider", provider).is_err()
        || single_component("account_id", account_key).is_err()
    {
        return Ok(None);
    }
    let home = state.join("accounts").join(provider).join(account_key);
    if std::fs::symlink_metadata(&home).is_err() {
        return Ok(None);
    }
    if db.is_some() {
        return Err(format!("account {account_key} is not registered"));
    }
    verify_isolated_cli_home(&home, extra_user_homes)?;
    verify_launch_account_home(&state, None, provider, account_key, &home, case_insensitive)?;
    Ok(Some(home))
}

/// `home` is exactly `<state>/accounts/<provider>/<account_key>`, a strict-0700 chain, and with a database its row is registered,
/// Local there, enabled, outside any pending move and holding a matching pin.
fn verify_launch_account_home(
    state: &Path,
    db: Option<&Connection>,
    provider: &str,
    account_key: &str,
    home: &Path,
    case_insensitive: bool,
) -> Result<(), String> {
    let shown = home.display();
    let misplaced = || {
        format!("account home {shown} is not exactly $STATE_DIR/accounts/{provider}/<account_id>")
    };
    let tail = strip_base_with_case(home, state, case_insensitive).ok_or_else(misplaced)?;
    let [root, dir_provider, Component::Normal(account_id)] = tail.as_slice() else {
        return Err(misplaced());
    };
    let same = |component: &Component<'_>, name: &str| {
        components_match(
            *component,
            Component::Normal(OsStr::new(name)),
            case_insensitive,
        )
    };
    if !same(root, "accounts") || !same(dir_provider, provider) {
        return Err(misplaced());
    }
    let account_id = account_id.to_str().ok_or_else(misplaced)?;
    single_component("account_id", account_id).map_err(|error| error.to_string())?;
    if !same(&Component::Normal(OsStr::new(account_id)), account_key) {
        return Err(format!(
            "account home {shown} belongs to account {account_id}, not {account_key}"
        ));
    }
    let parts = [
        OsStr::new("accounts"),
        OsStr::new(provider),
        OsStr::new(account_key),
    ];
    let chain = crate::containment::open_private_dir_chain(
        state,
        &parts,
        DirChainMode::VerifyStrictPrivate,
    )
    .map_err(|error| format!("account home {shown}: {error}"))?;
    let Some(db) = db else {
        return Ok(());
    };
    let account_id = account_key;
    let Some(row) = get(db, account_id).map_err(|error| error.to_string())? else {
        return Err(format!("account {account_id} is not registered"));
    };
    let owns = row.provider == provider
        && matches!(&row.binding, Binding::Local { home_path }
            if paths_match_with_case(home_path, home, case_insensitive));
    if !owns {
        return Err(format!(
            "account home {shown} is not the Local home of account {account_id}"
        ));
    }
    if !row.enabled {
        return Err(format!("account {account_id} is disabled"));
    }
    ensure_not_moving(db, &row)
        .and_then(|()| ensure_no_pending_move(db, &row.provider, &row.provider_account_id))
        .map_err(|error| error.to_string())?;
    match HomePin::load(db, account_id).map_err(|error| error.to_string())? {
        Some(pin) if pin != HomePin::from_identities(&chain.identities) => Err(format!(
            "account home {shown} was replaced after it was created"
        )),
        _ => Ok(()),
    }
}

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
        Self::open(state_dir, user_home, reader, true)
    }

    /// `new`, but with `create_root` false it neither creates nor tightens `$STATE_DIR/accounts` (F506 admission).
    fn open(
        state_dir: &Path,
        user_home: Option<&Path>,
        reader: Arc<dyn ProxyReader>,
        create_root: bool,
    ) -> Result<Self, AccountError> {
        let state = state_dir.canonicalize().map_err(io_error)?;
        let state_meta = std::fs::metadata(&state).map_err(io_error)?;
        #[cfg(unix)]
        let owner_uid = state_meta.uid();
        #[cfg(not(unix))]
        let owner_uid = {
            let _ = state_meta;
            0
        };
        let live_links: Vec<_> = user_home
            .into_iter()
            .flat_map(|home| [home.join(".claude"), home.join(".codex")])
            .collect();
        let live_homes = live_links
            .iter()
            .map(|live| {
                live.canonicalize()
                    .ok()
                    .or_else(|| resolve_path_with_dangling(live))
                    .unwrap_or_else(|| live.clone())
            })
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
        if create_root {
            pool.dir_chain(&[], true)?;
        }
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
        self.create_local_home(provider, account_id)
            .map(|(home, _)| home)
    }

    /// `prepare_local_home`, also saying whether this call created the leaf so a failed insert can remove it again.
    fn create_local_home(
        &self,
        provider: &str,
        account_id: &str,
    ) -> Result<(PathBuf, bool), AccountError> {
        single_component("provider", provider)?;
        single_component("account_id", account_id)?;
        let home = self.local_home(provider, account_id);
        self.ensure_not_live(&home)?;
        let created = self.dir_chain(&[provider, account_id], true)?.created_leaf;
        let checked = self
            .contained_home(provider, account_id, &home)
            .map(|(home, _)| (home, created));
        if checked.is_err() && created {
            self.remove_created_home(&home);
        }
        checked
    }

    fn remove_created_home(&self, home: &Path) {
        match std::fs::remove_dir(home) {
            Ok(()) => {
                self.pins().remove(home);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.pins().remove(home);
            }
            Err(error) => {
                tracing::warn!(
                    home = %home.display(),
                    %error,
                    "failed to remove newly created isolated home during rollback"
                );
            }
        }
    }

    /// F506: a Local home that does not exist yet is checked lexically and up to its existing parent, never created.
    fn check_new_local_home(&self, account: &NewAccount) -> Result<(), AccountError> {
        single_component("account_id", &account.account_id)?;
        single_component("provider", &account.provider)?;
        let home = self.local_home(&account.provider, &account.account_id);
        let raw = home.to_str().ok_or(AccountError::Invalid {
            field: "home_path",
            reason: "not UTF-8".into(),
        })?;
        validate_account_home(raw).map_err(|error| AccountError::Invalid {
            field: "home_path",
            reason: error.to_string(),
        })?;
        self.ensure_not_live(&home)?;
        let provider_dir = self.accounts_root.join(&account.provider);
        for (level, components) in [
            (&provider_dir, &[account.provider.as_str()][..]),
            (&self.accounts_root, &[][..]),
        ] {
            match std::fs::symlink_metadata(level) {
                Ok(_) => return self.dir_chain(components, false).map(drop),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(error)),
            }
        }
        Ok(())
    }

    /// Whether `account` names its own expected Local home and that home does not exist yet.
    fn wants_new_local_home(&self, account: &NewAccount) -> bool {
        matches!(&account.binding, Binding::Local { home_path }
            if *home_path == self.local_home(&account.provider, &account.account_id)
                && std::fs::symlink_metadata(home_path).is_err())
    }

    pub async fn register(
        &self,
        sql: &Connection,
        account: &NewAccount,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        self.checked_binding(account)?;
        ensure_insertable(sql, account, true)?;
        let mut reads = self
            .read_proxies(sql, &account.provider, &account.provider_account_id, now_ms)
            .await?;
        if let Binding::Cliproxy {
            ref base_url,
            ref secret_ref,
        } = account.binding
        {
            let read = self.read_proxy(base_url, secret_ref, now_ms).await?;
            reads.insert(account.account_id.clone(), read);
        }
        atomic(sql, || {
            self.insert_checked(sql, account, true, &reads, now_ms)?;
            load(sql, &account.account_id)
        })
    }

    /// Inserts a new row with its F292 pin; an enabled one first passes every activation check.
    fn insert_checked(
        &self,
        sql: &Connection,
        account: &NewAccount,
        enabled: bool,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        ensure_insertable(sql, account, enabled)?;
        let (binding, pin) = self.checked_binding(account)?;
        if enabled {
            let candidate = as_source(account, &binding);
            ensure_remote_enabled(&candidate, reads, i64::MIN)?;
            ensure_aliases_quiesced(sql, &candidate, reads)?;
        }
        insert(sql, account, &binding, pin.as_ref(), enabled, now_ms)
    }

    /// Re-verifies a Local row's home (containment, live-home isolation, F292 persisted pin) and returns it.
    pub fn verify_local_home(
        &self,
        sql: &Connection,
        account_id: &str,
    ) -> Result<PathBuf, AccountError> {
        let account = load(sql, account_id)?;
        match self.checked_row_binding(sql, &as_new(&account))? {
            Binding::Local { home_path } => Ok(home_path),
            _ => Err(AccountError::Invalid {
                field: "source_kind",
                reason: "not a Local account".into(),
            }),
        }
    }

    /// `verify_local_home` for a read-only connection: never writes a first pin, so an unpinned row is refused.
    fn verify_pinned_local_home(
        &self,
        sql: &Connection,
        account: &AccountSource,
    ) -> Result<PathBuf, AccountError> {
        let (binding, live) = self.checked_binding(&as_new(account))?;
        match (binding, live, HomePin::load(sql, &account.account_id)?) {
            (Binding::Local { home_path }, Some(live), Some(pinned)) if live == pinned => {
                Ok(home_path)
            }
            (binding, ..) => Err(AccountError::HomeContainment {
                home: binding.home_path().map(PathBuf::from).unwrap_or_default(),
                reason: "does not match its persisted pin",
            }),
        }
    }

    /// Checks a binding for an existing row, holding a Local home to the row's persisted pin.
    fn checked_row_binding(
        &self,
        sql: &Connection,
        account: &NewAccount,
    ) -> Result<Binding, AccountError> {
        let (binding, pin) = self.checked_binding(account)?;
        if let (Binding::Local { home_path }, Some(pin)) = (&binding, &pin) {
            reconcile_pin(sql, &account.account_id, home_path, pin)?;
        }
        Ok(binding)
    }

    /// F211: a failover launches a brand-new session on the picked account, never reusing the old session's ids.
    pub fn prepare_failover_launch(
        &self,
        sql: &Connection,
        agent_id: &str,
        harness_key: &str,
        provider_key: &str,
        decision: PoolDecision,
    ) -> Result<FreshFailoverLaunch, AccountError> {
        let PoolDecision::FreshSession {
            from_account_id,
            account,
            handoff_artifact_id,
        } = decision
        else {
            return Err(AccountError::InvalidMove(
                "only a fresh-session decision launches a failover",
            ));
        };
        let current = load(sql, &account.account_id)?;
        if !current.enabled || current.generation != account.generation {
            return Err(AccountError::MoveTokenMismatch(
                "the picked account changed before its failover launch",
            ));
        }
        ensure_not_moving(sql, &current)?;
        let account = current;
        let home_env = match self.checked_row_binding(sql, &as_new(&account))? {
            Binding::Local { home_path } => home_env(&account.provider)
                .map(|var| (var, home_path.to_string_lossy().into_owned())),
            _ => None,
        };
        Ok(FreshFailoverLaunch {
            from_account_id,
            session_key: SessionKey {
                agent_id: agent_id.to_owned(),
                harness_key: harness_key.to_owned(),
                provider_key: provider_key.to_owned(),
                account_key: account.account_id.clone(),
            },
            session_binding: SessionBinding {
                resume_attempt_id: format!("launch:{}", uuid::Uuid::now_v7()),
                session_gen: 1,
                session_bind_token: crate::harness::pool::new_bind_token(),
                control_channel_uri: None,
            },
            account,
            home_env,
            handoff_artifact_id,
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
            let binding = self.checked_row_binding(
                sql,
                &NewAccount {
                    binding,
                    ..as_new(&current)
                },
            )?;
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
        self.enable_with_reads(sql, account_id, &reads, now_ms)
    }

    /// The transactional half of `enable`, on CLIProxy reads already taken.
    fn enable_with_reads(
        &self,
        sql: &Connection,
        account_id: &str,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<AccountSource, AccountError> {
        atomic(sql, || {
            let current = load(sql, account_id)?;
            ensure_not_moving(sql, &current)?;
            ensure_no_pending_move(sql, &current.provider, &current.provider_account_id)?;
            ensure_remote_enabled(&current, reads, i64::MIN)?;
            self.activate(sql, &current, reads, now_ms)?;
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
            self.stage_target(sql, target, now_ms)?;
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
            self.settle_switch(
                sql,
                &pending.attempt_id,
                started_at_ms,
                &source,
                &target,
                &reads,
                now_ms,
                false,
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
                false,
            )
        })
    }

    /// Boot, before any refresh: switch a move whose target alone is enabled, else roll back once the target side is quiesced.
    pub async fn recover_moves(
        &self,
        sql: &Connection,
        now_ms: i64,
    ) -> Result<Vec<(String, MoveOutcome)>, AccountError> {
        let mut settled = Vec::new();
        for pending in pending_moves(sql)? {
            let moved = load(sql, &pending.from)?;
            let reads = self
                .read_proxies(sql, &moved.provider, &moved.provider_account_id, now_ms)
                .await?;
            if let Some(outcome) = self.settle_recovered(sql, &pending, &reads, now_ms)? {
                settled.push((pending.attempt_id, outcome));
            }
        }
        Ok(settled)
    }

    /// Settles one recovered move from `reads`: switch onto a target that alone is enabled and still valid, else roll back once
    /// it is quiesced; an inconclusive CLIProxy read keeps the move pending. `None` when another writer already finished it.
    fn settle_recovered(
        &self,
        sql: &Connection,
        pending: &PendingRow,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<Option<MoveOutcome>, AccountError> {
        let mut refused_target = false;
        let settled = atomic(sql, || {
            if !still_pending(sql, &pending.attempt_id)? {
                return Ok(None);
            }
            let (source, target) = (load(sql, &pending.from)?, load(sql, &pending.to)?);
            if target.enabled && !source.enabled {
                match self.settle_switch(
                    sql,
                    &pending.attempt_id,
                    pending.started_at_ms,
                    &source,
                    &target,
                    reads,
                    now_ms,
                    true,
                ) {
                    Err(
                        AccountError::RemoteNotEnabled { .. }
                        | AccountError::HomeContainment { .. }
                        | AccountError::LiveHome { .. },
                    ) => refused_target = true,
                    Err(AccountError::OwnerNotQuiesced { .. }) => {
                        return Ok(Some(MoveOutcome::AwaitingQuiescence));
                    }
                    settled => return settled.map(Some),
                }
            }
            match self.roll_back(
                sql,
                &pending.attempt_id,
                pending.started_at_ms,
                &source,
                &target,
                reads,
                now_ms,
                true,
            ) {
                Err(AccountError::OwnerNotQuiesced { .. }) => {
                    Ok(Some(MoveOutcome::AwaitingQuiescence))
                }
                other => other.map(Some),
            }
        });
        if settled.is_err() && refused_target {
            // The rollback failed too, so the refused target is disabled in its own step and the move stays pending.
            atomic(sql, || set_enabled(sql, &pending.to, false, now_ms))?;
        }
        settled
    }

    /// Inserts the move target disabled, or rebinds the same disabled target a rolled-back move left, holding it to its pin.
    fn stage_target(
        &self,
        sql: &Connection,
        target: &NewAccount,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        let Some(existing) = get(sql, &target.account_id)? else {
            let (binding, pin) = self.checked_binding(target)?;
            return insert(sql, target, &binding, pin.as_ref(), false, now_ms);
        };
        if existing.enabled
            || existing.provider != target.provider
            || existing.provider_account_id != target.provider_account_id
            || existing.binding.kind() != target.binding.kind()
        {
            return Err(AccountError::Duplicate(target.account_id.clone()));
        }
        let binding = self.checked_row_binding(sql, target)?;
        write_binding(sql, &existing, &binding, now_ms)?;
        sql.execute(
            "UPDATE account_sources SET priority = ?2, updated_at_ms = ?3 WHERE account_id = ?1",
            params![target.account_id, target.priority, now_ms],
        )?;
        Ok(())
    }

    /// Disables the target, then restores a CLIProxy source only on a fresh read showing it enabled upstream. A read proving it
    /// disabled ends the move with no owner; an inconclusive one does too, unless `keep_pending_on_inconclusive` keeps it pending.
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
        keep_pending_on_inconclusive: bool,
    ) -> Result<MoveOutcome, AccountError> {
        set_enabled(sql, &target.account_id, false, now_ms)?;
        ensure_quiesced(sql, target, reads, started_at_ms)?;
        let source_disabled = match source.binding {
            Binding::Cliproxy { .. } => proven_disabled(source, reads, started_at_ms),
            _ => Ok(false),
        };
        let outcome = match source_disabled {
            Ok(false) => {
                self.activate(sql, source, reads, now_ms)?;
                MoveOutcome::RolledBack
            }
            Ok(true) => MoveOutcome::RolledBackWithoutOwner,
            Err(_) if keep_pending_on_inconclusive => return Ok(MoveOutcome::AwaitingQuiescence),
            Err(_) => MoveOutcome::RolledBackWithoutOwner,
        };
        finish_move(sql, attempt_id, outcome, now_ms)?;
        Ok(outcome)
    }

    /// Ends a move whose target is enabled, sole owner, valid and has every third alias quiesced; a CLIProxy source not shown still
    /// disabled disables the target again, except an inconclusive read keeps the move pending when `keep_pending_on_inconclusive`.
    #[allow(clippy::too_many_arguments)]
    fn settle_switch(
        &self,
        sql: &Connection,
        attempt_id: &str,
        started_at_ms: i64,
        source: &AccountSource,
        target: &AccountSource,
        reads: &ProxyReads,
        now_ms: i64,
        keep_pending_on_inconclusive: bool,
    ) -> Result<MoveOutcome, AccountError> {
        ensure_can_activate(sql, target)?;
        ensure_remote_enabled(target, reads, started_at_ms)?;
        self.checked_row_binding(sql, &as_new(target))?;
        for alias in list(sql, &target.provider)? {
            if alias.provider_account_id == target.provider_account_id
                && alias.account_id != target.account_id
                && alias.account_id != source.account_id
            {
                ensure_quiesced(sql, &alias, reads, i64::MIN)?;
            }
        }
        let source_disabled = match source.binding {
            Binding::Cliproxy { .. } => proven_disabled(source, reads, started_at_ms),
            _ => Ok(true),
        };
        let outcome = match source_disabled {
            Ok(true) => MoveOutcome::Switched,
            Err(_) if keep_pending_on_inconclusive => return Ok(MoveOutcome::AwaitingQuiescence),
            Ok(false) | Err(_) => {
                set_enabled(sql, &target.account_id, false, now_ms)?;
                MoveOutcome::UpstreamReactivated
            }
        };
        finish_move(sql, attempt_id, outcome, now_ms)?;
        Ok(outcome)
    }

    /// The one path that re-enables a row: revalidates the binding (F180 home, F292 pin, F169), the refresh fence, F175 and F309 first.
    fn activate(
        &self,
        sql: &Connection,
        account: &AccountSource,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        let binding = self.checked_row_binding(sql, &as_new(account))?;
        ensure_can_activate(sql, account)?;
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
        let targets = proxy_targets(sql, provider, provider_account_id)?;
        self.read_targets(targets, now_ms).await
    }

    /// The network half of `read_proxies`, run outside any SQLite transaction.
    async fn read_targets(
        &self,
        targets: Vec<ProxyTarget>,
        now_ms: i64,
    ) -> Result<ProxyReads, AccountError> {
        let mut reads = ProxyReads::new();
        for (account_id, base_url, secret_ref) in targets {
            let read = self.read_proxy(&base_url, &secret_ref, now_ms).await?;
            reads.insert(account_id, read);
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

    /// F311/F334: a live home that now resolves to a level of our chain, or into the home itself, is refused.
    fn ensure_no_live_identity(
        &self,
        home: &Path,
        chain: &[(u64, u64)],
    ) -> Result<(), AccountError> {
        match self.live_links.iter().find(|live| {
            overlaps_live(
                home,
                chain,
                chain.last().copied(),
                live,
                CASE_INSENSITIVE_PATHS,
            )
        }) {
            Some(live) => Err(AccountError::LiveHome { home: live.clone() }),
            None => Ok(()),
        }
    }

    fn pins(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, (u64, u64)>> {
        self.pins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Early path guard: a home equal to, inside, or containing a live CLI home, as resolved at boot or now, is refused.
    fn ensure_not_live(&self, home: &Path) -> Result<(), AccountError> {
        if self
            .live_homes
            .iter()
            .any(|live| paths_nest(home, live, CASE_INSENSITIVE_PATHS))
            || self
                .live_links
                .iter()
                .any(|live| overlaps_live(home, &[], None, live, CASE_INSENSITIVE_PATHS))
        {
            return Err(AccountError::LiveHome {
                home: home.to_path_buf(),
            });
        }
        Ok(())
    }

    /// Validates a binding; a Local one comes back canonical with the live pin of its home.
    fn checked_binding(
        &self,
        account: &NewAccount,
    ) -> Result<(Binding, Option<HomePin>), AccountError> {
        single_component("account_id", &account.account_id)?;
        single_component("provider", &account.provider)?;
        let (binding, pin) = match &account.binding {
            Binding::Local { home_path } => {
                let (home_path, pin) =
                    self.contained_home(&account.provider, &account.account_id, home_path)?;
                (Binding::Local { home_path }, Some(pin))
            }
            Binding::Cliproxy { base_url, .. } => {
                proxy_origin(base_url)?;
                (account.binding.clone(), None)
            }
            other => (other.clone(), None),
        };
        let (owner, _) = binding.refresh_owner();
        // F169: the wire validator owns the one base_url authority rule the 0013 trigger mirrors.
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
        if let Some(secret_ref) = binding.secret_ref() {
            issued_secret_ref(secret_ref, &account.provider, &account.account_id)?;
        }
        Ok((binding, pin))
    }

    /// F180: the home is exactly `$STATE_DIR/accounts/<provider>/<account_id>`, every level a real owned dir, never a live CLI home.
    fn contained_home(
        &self,
        provider: &str,
        account_id: &str,
        home: &Path,
    ) -> Result<(PathBuf, HomePin), AccountError> {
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
        let chain = self.dir_chain(&[provider, account_id], false)?.identities;
        self.ensure_no_live_identity(&canonical, &chain)?;
        Ok((canonical, HomePin::from_identities(&chain)))
    }

    /// Walks `accounts/<components>` through the shared `O_NOFOLLOW` chain (owner uid, 0700), then holds each level to its in-memory pin.
    fn dir_chain(
        &self,
        components: &[&str],
        create: bool,
    ) -> Result<crate::containment::PrivateDirChain, AccountError> {
        let parts: Vec<&OsStr> = std::iter::once("accounts")
            .chain(components.iter().copied())
            .map(OsStr::new)
            .collect();
        let mode = match create {
            true => DirChainMode::CreateStrictPrivate,
            false => DirChainMode::VerifyStrictPrivate,
        };
        let chain = walk_private_dir_chain(&self.state_dir, &parts, mode, self.owner_uid).map_err(
            |error| match error {
                DirChainError::Io(error) => io_error(error),
                DirChainError::Unsafe(refused) => AccountError::HomeContainment {
                    home: refused.path,
                    reason: refused.reason,
                },
            },
        )?;
        // A same-uid attacker who can write into the 0700 state dir is outside the threat model.
        let mut pins = self.pins();
        let mut path = self.state_dir.clone();
        for (part, identity) in parts.iter().zip(&chain.identities[1..]) {
            path.push(part);
            if *pins.entry(path.clone()).or_insert(*identity) != *identity {
                return Err(AccountError::HomeContainment {
                    home: path,
                    reason: "was replaced after it was created",
                });
            }
        }
        Ok(chain)
    }
}

/// What a failover launches: a brand-new session on the picked account, its isolated home env, and the handoff to resume from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshFailoverLaunch {
    pub from_account_id: String,
    pub account: AccountSource,
    pub session_key: SessionKey,
    pub session_binding: SessionBinding,
    pub home_env: Option<(&'static str, String)>,
    pub handoff_artifact_id: Option<String>,
}

/// A pending owner move as `rotation_attempts` records it.
#[derive(Debug, Clone)]
struct PendingRow {
    attempt_id: String,
    from: String,
    to: String,
    started_at_ms: i64,
}

fn pending_moves(sql: &Connection) -> Result<Vec<PendingRow>, AccountError> {
    let mut stmt = sql.prepare(
        "SELECT attempt_id, from_account_id, to_account_id, started_at_ms FROM rotation_attempts
         WHERE agent_id = ?1 AND outcome = 'pending' ORDER BY started_at_ms, attempt_id",
    )?;
    let rows = stmt
        .query_map(params![MOVE_AGENT_ID], |row| {
            Ok(PendingRow {
                attempt_id: row.get(0)?,
                from: row.get(1)?,
                to: row.get(2)?,
                started_at_ms: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn still_pending(sql: &Connection, attempt_id: &str) -> Result<bool, AccountError> {
    Ok(sql.query_row(
        "SELECT EXISTS (SELECT 1 FROM rotation_attempts
           WHERE attempt_id = ?1 AND agent_id = ?2 AND outcome = 'pending')",
        params![attempt_id, MOVE_AGENT_ID],
        |row| row.get(0),
    )?)
}

/// Every CLIProxy alias of one provider account, as rows to read upstream.
fn proxy_targets(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<Vec<ProxyTarget>, AccountError> {
    Ok(list(sql, provider)?
        .into_iter()
        .filter(|account| account.provider_account_id == provider_account_id)
        .filter_map(|account| match account.binding {
            Binding::Cliproxy {
                base_url,
                secret_ref,
            } => Some((account.account_id, base_url, secret_ref)),
            _ => None,
        })
        .collect())
}

pub fn disable(
    sql: &Connection,
    account_id: &str,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        let current = load(sql, account_id)?;
        ensure_not_moving(sql, &current)?;
        ensure_unfenced(sql, &current.provider, &current.provider_account_id)?;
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
    home_path, base_url, secret_ref, generation, label";

/// Mirrors the 0015 `account_sources.label` CHECK.
const MAX_LABEL_BYTES: usize = 256;

fn validate_label(label: &str) -> Result<(), AccountError> {
    if label.len() > MAX_LABEL_BYTES || label.chars().any(char::is_control) {
        return Err(AccountError::Invalid {
            field: "label",
            reason: format!("must be at most {MAX_LABEL_BYTES} bytes without control characters"),
        });
    }
    Ok(())
}

/// Renames an account source; a changed label is one generation step.
pub fn set_label(
    sql: &Connection,
    account_id: &str,
    label: &str,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        let current = load(sql, account_id)?;
        ensure_not_moving(sql, &current)?;
        if current.label != label {
            write_label(sql, account_id, label, true, now_ms)?;
        }
        load(sql, account_id)
    })
}

fn write_label(
    sql: &Connection,
    account_id: &str,
    label: &str,
    bump: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    validate_label(label)?;
    sql.execute(
        "UPDATE account_sources SET label = ?2, updated_at_ms = ?3,
           generation = generation + ?4 WHERE account_id = ?1",
        params![account_id, label, now_ms, i64::from(bump)],
    )?;
    Ok(())
}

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

/// F175: a native and a CLIProxy alias of one provider account are never both enabled.
fn ensure_no_active_alias(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
    account_id: &str,
) -> Result<(), AccountError> {
    let other: Option<String> = sql
        .query_row(
            "SELECT account_id FROM account_sources
             WHERE provider = ?1 AND provider_account_id = ?2 AND enabled = 1 AND account_id <> ?3
             ORDER BY account_id LIMIT 1",
            params![provider, provider_account_id, account_id],
            |row| row.get(0),
        )
        .optional()?;
    match other {
        Some(active_account_id) => Err(AccountError::AliasConflict {
            provider: provider.to_owned(),
            provider_account_id: provider_account_id.to_owned(),
            active_account_id,
        }),
        None => Ok(()),
    }
}

/// Every change that makes `account` its provider account's owner: no refresh or transfer fence, and no other enabled alias.
fn ensure_can_activate(sql: &Connection, account: &AccountSource) -> Result<(), AccountError> {
    ensure_unfenced(sql, &account.provider, &account.provider_account_id)?;
    ensure_no_active_alias(
        sql,
        &account.provider,
        &account.provider_account_id,
        &account.account_id,
    )
}

/// The SQLite half of inserting `account`, checked before any CLIProxy probe and again in the write transaction.
fn ensure_insertable(
    sql: &Connection,
    account: &NewAccount,
    enabled: bool,
) -> Result<(), AccountError> {
    if get(sql, &account.account_id)?.is_some() {
        return Err(AccountError::Duplicate(account.account_id.clone()));
    }
    ensure_no_pending_move(sql, &account.provider, &account.provider_account_id)?;
    // Even a disabled first row makes an unmanaged account managed, so no insert lands under the refresh fence.
    ensure_unfenced(sql, &account.provider, &account.provider_account_id)?;
    if enabled {
        ensure_no_active_alias(
            sql,
            &account.provider,
            &account.provider_account_id,
            &account.account_id,
        )?;
    }
    Ok(())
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

/// F401: a Local row is inserted with its whole pin, every other row with none.
fn insert(
    sql: &Connection,
    account: &NewAccount,
    binding: &Binding,
    pin: Option<&HomePin>,
    enabled: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    let pin = match (binding, pin) {
        (Binding::Local { .. }, Some(pin)) => Some(pin),
        (Binding::Local { .. }, None) => {
            return Err(AccountError::Invalid {
                field: "home_path",
                reason: "a Local account is inserted with its home pin".into(),
            });
        }
        _ => None,
    };
    sql.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, home_path, base_url, secret_ref, generation,
           created_at_ms, updated_at_ms, home_dev, home_ino, home_chain_pins)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?11, ?12, ?13, ?14)",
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
            now_ms,
            pin.map(|pin| pin.dev),
            pin.map(|pin| pin.ino),
            pin.map(HomePin::chain_json)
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
        label: String::new(),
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
    let label = row.get(10)?;
    Ok(binding.map(|binding| AccountSource {
        account_id,
        provider,
        provider_account_id,
        priority,
        enabled,
        binding,
        generation,
        label,
    }))
}

pub(crate) fn single_component(field: &'static str, value: &str) -> Result<(), AccountError> {
    if value.contains(['/', '\\', '\0']) {
        return Err(AccountError::Invalid {
            field,
            reason: "must be a single path component".into(),
        });
    }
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

/// Writes an account's API key under the one name the secret store files it and returns its `secret_ref`.
pub async fn mint_account_secret(
    vault: &dyn crate::mesh::SecretVault,
    scheme: SecretScheme,
    provider: &str,
    account_id: &str,
    secret: &[u8],
) -> Result<String, AccountError> {
    single_component("provider", provider)?;
    single_component("account_id", account_id)?;
    if secret.is_empty() {
        return Err(AccountError::Invalid {
            field: "secret",
            reason: "must not be empty".into(),
        });
    }
    let secret_ref = account_secret_ref(scheme, provider, account_id);
    let key = secret_key(&secret_ref).expect("an issued secret_ref names a key");
    vault.put(key, secret).await?;
    Ok(secret_ref)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationAttemptRecord {
    pub attempt_id: String,
    pub agent_id: String,
    pub provider: String,
    pub from_account_id: Option<String>,
    pub to_account_id: Option<String>,
    pub reason: String,
    pub outcome: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Agent rotation history, oldest first; owner source moves (`MOVE_AGENT_ID`) never appear in it.
pub fn list_rotation_attempts(
    sql: &Connection,
    agent_id: Option<&str>,
) -> Result<Vec<RotationAttemptRecord>, AccountError> {
    let mut stmt = sql.prepare(
        "SELECT attempt_id, agent_id, provider, from_account_id, to_account_id, reason, outcome,
           started_at_ms, finished_at_ms
         FROM rotation_attempts
         WHERE agent_id <> ?1 AND (?2 IS NULL OR agent_id = ?2)
         ORDER BY started_at_ms, attempt_id",
    )?;
    let rows = stmt
        .query_map(params![MOVE_AGENT_ID, agent_id], |row| {
            Ok(RotationAttemptRecord {
                attempt_id: row.get(0)?,
                agent_id: row.get(1)?,
                provider: row.get(2)?,
                from_account_id: row.get(3)?,
                to_account_id: row.get(4)?,
                reason: row.get(5)?,
                outcome: row.get(6)?,
                started_at_ms: row.get(7)?,
                finished_at_ms: row.get(8)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Whether `agent_id`'s open session handles all run on `expected_account_id`: `Ok(false)` when it has none, an error on any other account.
pub fn assert_session_account_key(
    sql: &Connection,
    agent_id: &str,
    expected_account_id: &str,
) -> Result<bool, AccountError> {
    let open: Vec<_> = session_store::list_for_agent(sql, agent_id)?
        .into_iter()
        .filter(|handle| handle.state != HandleState::Closed)
        .collect();
    if let Some(handle) = open
        .iter()
        .find(|handle| handle.key.account_key != expected_account_id)
    {
        return Err(AccountError::Invalid {
            field: "account_key",
            reason: format!(
                "agent {agent_id} has a session on account {}, not {expected_account_id}",
                handle.key.account_key
            ),
        });
    }
    Ok(!open.is_empty())
}

/// Boot, inside `AkortDaemon::open` before `settle_interrupted_refreshes`: settles nothing synchronously.
/// Every move has a Local or CLIProxy side, whose home pin or upstream state only `recover_moves_async` can prove, so each stays
/// pending (and its refresh fence held) until that pass.
pub(crate) fn recover_moves_at_boot(_tx: &mut Tx) -> Result<usize, Rejection> {
    Ok(0)
}

/// Boot, before Mode 2, outbox workers and live refreshes: probes CLIProxy upstream, then settles each pending move.
/// Returns how many now have exactly one validated owner; a move that failed stays pending and is only logged.
pub async fn recover_moves_async(daemon: &crate::daemon::AkortDaemon) -> Result<usize, String> {
    let settled = recover_moves_with_reader(daemon, daemon_reader(daemon)).await?;
    let failed: Vec<_> = settled
        .iter()
        .filter_map(|(attempt_id, outcome)| Some((attempt_id, outcome.as_ref().err()?)))
        .collect();
    if !failed.is_empty() {
        tracing::warn!(
            ?failed,
            "account source moves left pending after boot recovery"
        );
    }
    Ok(settled
        .iter()
        .filter(|(_, outcome)| {
            matches!(outcome, Ok(MoveOutcome::Switched | MoveOutcome::RolledBack))
        })
        .count())
}

/// `recover_moves_async` with an explicit CLIProxy reader: reads run outside the write transaction, each settlement inside `daemon.host`.
/// Only a daemon-wide store or pool failure is an outer `Err`; one move's failure is its entry's `Err`, and recovery moves on.
pub async fn recover_moves_with_reader(
    daemon: &crate::daemon::AkortDaemon,
    reader: Arc<dyn ProxyReader>,
) -> Result<Vec<(String, Result<MoveOutcome, String>)>, String> {
    let pending = read(daemon, pending_moves)
        .await
        .map_err(|error| error.to_string())?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let pool = Arc::new(
        daemon_pool(daemon, reader, true)
            .map_err(|error| format!("account pool unavailable: {error}"))?,
    );
    let mut settled = Vec::new();
    for row in pending {
        let attempt_id = row.attempt_id.clone();
        match recover_one(daemon, &pool, row).await {
            Ok(Some(outcome)) => settled.push((attempt_id, Ok(outcome))),
            Ok(None) => {}
            Err(RecoverError::Fatal(error)) => return Err(error),
            Err(RecoverError::Move(error)) => {
                tracing::warn!(%attempt_id, %error, "account source move recovery failed; it stays pending");
                settled.push((attempt_id, Err(error)));
            }
        }
    }
    Ok(settled)
}

enum RecoverError {
    /// The store itself failed; recovery cannot go on.
    Fatal(String),
    /// This move alone could not be settled.
    Move(String),
}

async fn recover_one(
    daemon: &crate::daemon::AkortDaemon,
    pool: &Arc<AccountPool>,
    row: PendingRow,
) -> Result<Option<MoveOutcome>, RecoverError> {
    let per_move = |error: AccountError| RecoverError::Move(error.to_string());
    let from = row.from.clone();
    let moved = read(daemon, move |sql| load(sql, &from))
        .await
        .map_err(per_move)?;
    let _fence = match daemon.mesh().credentials() {
        Some(store) => Some(
            MoveFence::acquire(store.locks(), &moved.provider, &moved.provider_account_id).await,
        ),
        None => None,
    };
    let targets = read(daemon, move |sql| {
        proxy_targets(sql, &moved.provider, &moved.provider_account_id)
    })
    .await
    .map_err(per_move)?;
    let reads = pool
        .read_targets(targets, daemon.clock.now().timestamp_millis())
        .await
        .map_err(per_move)?;
    let pool = pool.clone();
    daemon
        .host(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            Ok(pool
                .settle_recovered(tx.sql, &row, &reads, now_ms)
                .map_err(|error| error.to_string()))
        })
        .await
        .map_err(|status| RecoverError::Fatal(status.to_string()))?
        .map_err(|rejection| RecoverError::Fatal(format!("{:?}", rejection.issue())))?
        .map_err(RecoverError::Move)
}

/// Stands in for CLIProxy when the host has no vault: every read fails, so nothing is ever proven enabled or quiesced upstream.
struct NoVaultProxyReader;

impl ProxyReader for NoVaultProxyReader {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> crate::Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        Box::pin(async { Err(CliProxyError::ManagementKeyUnavailable) })
    }
}

fn daemon_reader(daemon: &crate::daemon::AkortDaemon) -> Arc<dyn ProxyReader> {
    match daemon
        .mesh()
        .credentials()
        .and_then(|store| store.vault().ok().cloned())
    {
        Some(vault) => Arc::new(VaultProxyReader::new(vault, CliProxyLimits::default())),
        None => Arc::new(NoVaultProxyReader),
    }
}

fn daemon_pool(
    daemon: &crate::daemon::AkortDaemon,
    reader: Arc<dyn ProxyReader>,
    create_root: bool,
) -> Result<AccountPool, AccountError> {
    let user_home = env_user_home();
    AccountPool::open(
        daemon.state_dir(),
        user_home.as_deref(),
        reader,
        create_root,
    )
}

/// A read run on the single writer thread, so it starts only after every earlier command's commit (unlike `read`).
async fn writer_read<R: Send + 'static>(
    daemon: &crate::daemon::AkortDaemon,
    body: impl FnOnce(&Connection) -> Result<R, AccountError> + Send + 'static,
) -> Result<R, AccountError> {
    let failed = |reason: String| AccountError::Daemon(DaemonError::Invalid(reason));
    daemon
        .host(move |tx| Ok(body(tx.sql)))
        .await
        .map_err(|status| failed(status.to_string()))?
        .map_err(|rejection| failed(format!("{:?}", rejection.issue())))?
}

/// One read on the daemon's reader connection, keeping a `NotFound` distinguishable from other failures.
async fn read<R: Send + 'static>(
    daemon: &crate::daemon::AkortDaemon,
    body: impl FnOnce(&Connection) -> Result<R, AccountError> + Send + 'static,
) -> Result<R, AccountError> {
    let result = daemon
        .store
        .read_sql(move |sql| Ok(body(sql).map_err(|error| error.to_string())))
        .await?;
    result.map_err(|reason| AccountError::Daemon(DaemonError::Invalid(reason)))
}

/// What a command's async admission proved, handed to its transactional half.
pub(crate) struct AdmittedAccountOp(Result<Admitted, Rejection>);

/// Serializes add/update admission per `account_id` from its pre-probe checks through the writer's commit.
fn account_admission_locks() -> &'static AccountLocks {
    static LOCKS: std::sync::OnceLock<AccountLocks> = std::sync::OnceLock::new();
    LOCKS.get_or_init(AccountLocks::new)
}

enum Admitted {
    Add {
        pool: AccountPool,
        account: NewAccount,
        label: String,
        enabled: bool,
        reads: ProxyReads,
        staged_credentials: Option<super::local_import::StagedCredentials>,
        state_dir: PathBuf,
        _admission: OwnedMutexGuard<()>,
    },
    Update {
        pool: AccountPool,
        reads: ProxyReads,
        state_dir: PathBuf,
        _admission: OwnedMutexGuard<()>,
    },
    /// Removal needs nothing from admission: its whole check runs in the transaction.
    Remove,
}

impl AdmittedAccountOp {
    fn admitted(self) -> Result<Admitted, Rejection> {
        self.0
    }
}

pub(crate) async fn admit_add_account_source(
    daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    request: &v1::AddAccountSourceRequest,
) -> AdmittedAccountOp {
    AdmittedAccountOp(admit_add(daemon, request).await.map_err(rejection))
}

async fn admit_add(
    daemon: &crate::daemon::AkortDaemon,
    request: &v1::AddAccountSourceRequest,
) -> Result<Admitted, AccountError> {
    let source = wire_source(request.source.as_ref())?;
    let pool = daemon_pool(daemon, daemon_reader(daemon), false)?;
    let account = new_account_from_wire_with_pool(source, true, Some(&pool))?;
    validate_label(&source.label)?;
    let admission = account_admission_locks().lock(&account.account_id).await;
    let (checked, enabled) = (account.clone(), source.enabled);
    writer_read(daemon, move |sql| ensure_insertable(sql, &checked, enabled)).await?;
    if pool.wants_new_local_home(&account) {
        pool.check_new_local_home(&account)?;
    } else {
        pool.checked_binding(&account)?;
    }
    let staged_credentials = match request
        .import_source_path
        .as_deref()
        .filter(|path| !path.is_empty())
    {
        Some(src) => {
            if !matches!(account.binding, Binding::Local { .. }) {
                return Err(AccountError::Invalid {
                    field: "import_source_path",
                    reason: "only supported for Local account sources".into(),
                });
            }
            let state_dir = pool.state_dir.clone();
            let provider = account.provider.clone();
            let source_home = PathBuf::from(src);
            let owner_uid = pool.owner_uid;
            let staged = tokio::task::spawn_blocking(move || {
                super::local_import::stage_detected_credentials(
                    &state_dir,
                    &provider,
                    &source_home,
                    owner_uid,
                )
            })
            .await
            .map_err(|error| AccountError::Invalid {
                field: "import_source_path",
                reason: format!("credential staging failed: {error}"),
            })??;
            Some(staged)
        }
        None => None,
    };
    let reads = match source.enabled {
        true => admission_reads(daemon, &pool, &as_source(&account, &account.binding)).await?,
        false => ProxyReads::new(),
    };
    Ok(Admitted::Add {
        pool,
        account,
        label: source.label.clone(),
        enabled: source.enabled,
        reads,
        staged_credentials,
        state_dir: daemon.state_dir().to_path_buf(),
        _admission: admission,
    })
}

pub(crate) fn add_account_source(
    tx: &mut Tx,
    _request: &v1::AddAccountSourceRequest,
    admitted: AdmittedAccountOp,
) -> Decision {
    let Admitted::Add {
        pool,
        account,
        label,
        enabled,
        reads,
        staged_credentials,
        state_dir,
        _admission,
    } = admitted.admitted()?
    else {
        return Err(crate::error::invalid());
    };
    if login_pending(&pool.state_dir, &account.account_id) {
        return Err(named_login::sign_in_running(&account.account_id));
    }
    if tx
        .get::<v1::Account>(&account.account_id)
        .is_some_and(|existing| existing.harness_key != harness_for_provider(&account.provider))
    {
        return Err(rejection(AccountError::Invalid {
            field: "account_id",
            reason: "account_id belongs to another harness".into(),
        }));
    }
    let (sql, now_ms) = (tx.sql, tx.now.timestamp_millis());
    let mut created_home = None;
    let mut written_files = Vec::new();
    let row = atomic(sql, || {
        if pool.wants_new_local_home(&account) {
            ensure_insertable(sql, &account, enabled)?;
            let (home, created) = pool.create_local_home(&account.provider, &account.account_id)?;
            created_home = created.then_some(home);
        }
        pool.insert_checked(sql, &account, enabled, &reads, now_ms)?;
        if !label.is_empty() {
            write_label(sql, &account.account_id, &label, false, now_ms)?;
        }
        let row = load(sql, &account.account_id)?;
        if let (Some(staged), Binding::Local { home_path }) = (&staged_credentials, &row.binding) {
            super::local_import::write_staged_credentials(
                &pool.state_dir,
                home_path,
                pool.owner_uid,
                staged,
                &mut written_files,
            )?;
        }
        Ok(row)
    });
    if row.is_err() {
        super::local_import::cleanup_written_files(&written_files);
        if let Some(home) = &created_home {
            pool.remove_created_home(home);
        }
    }
    let row = row.map_err(rejection)?;
    if !written_files.is_empty() || created_home.is_some() {
        tx.on_rollback(move || {
            super::local_import::cleanup_written_files(&written_files);
            if let Some(home) = &created_home {
                pool.remove_created_home(home);
            }
        });
    }
    sync_routable_account_in_tx(tx, &row);
    record_admission_reads(tx, &state_dir, &reads);
    Ok(Accepted::completed(row.generation, Some(source_ref(&row))))
}

pub(crate) async fn admit_update_account_source(
    daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    request: &v1::UpdateAccountSourceRequest,
) -> AdmittedAccountOp {
    AdmittedAccountOp(admit_update(daemon, request).await.map_err(rejection))
}

async fn admit_update(
    daemon: &crate::daemon::AkortDaemon,
    request: &v1::UpdateAccountSourceRequest,
) -> Result<Admitted, AccountError> {
    let source = wire_source(request.source.as_ref())?;
    let wanted = new_account_from_wire(source, false)?;
    validate_label(&source.label)?;
    let admission = account_admission_locks().lock(&wanted.account_id).await;
    let account_id = wanted.account_id.clone();
    let current = writer_read(daemon, move |sql| get(sql, &account_id))
        .await?
        .ok_or_else(|| AccountError::NotFound(wanted.account_id.clone()))?;
    let pool = daemon_pool(daemon, daemon_reader(daemon), false)?;
    let reads = match source.enabled && !current.enabled {
        true => admission_reads(daemon, &pool, &current).await?,
        false => ProxyReads::new(),
    };
    Ok(Admitted::Update {
        pool,
        reads,
        state_dir: daemon.state_dir().to_path_buf(),
        _admission: admission,
    })
}

pub(crate) fn update_account_source(
    tx: &mut Tx,
    request: &v1::UpdateAccountSourceRequest,
    admitted: AdmittedAccountOp,
) -> Decision {
    let Admitted::Update {
        pool,
        reads,
        state_dir,
        _admission,
    } = admitted.admitted()?
    else {
        return Err(crate::error::invalid());
    };
    let (sql, now_ms) = (tx.sql, tx.now.timestamp_millis());
    let row = atomic(sql, || {
        let source = wire_source(request.source.as_ref())?;
        let wanted = new_account_from_wire(source, false)?;
        let current = load(sql, &wanted.account_id)?;
        if source.generation != current.generation {
            return Err(AccountError::MoveTokenMismatch("stale account generation"));
        }
        if wanted.provider != current.provider {
            return Err(AccountError::Invalid {
                field: "harness_key",
                reason: "an account source keeps its provider".into(),
            });
        }
        if wanted.provider_account_id != current.provider_account_id {
            return Err(AccountError::Invalid {
                field: "upstream_identity",
                reason: "an account source keeps its upstream identity".into(),
            });
        }
        pool.update(sql, &wanted.account_id, wanted.binding.clone(), now_ms)?;
        if wanted.priority != current.priority {
            set_priority(sql, &wanted.account_id, wanted.priority, now_ms)?;
        }
        let row = match (current.enabled, source.enabled) {
            (false, true) => pool.enable_with_reads(sql, &wanted.account_id, &reads, now_ms)?,
            (true, false) => disable(sql, &wanted.account_id, now_ms)?,
            _ => load(sql, &wanted.account_id)?,
        };
        if source.label == row.label {
            return Ok(row);
        }
        let bump = row.generation == current.generation;
        write_label(sql, &wanted.account_id, &source.label, bump, now_ms)?;
        load(sql, &wanted.account_id)
    })
    .map_err(rejection)?;
    sync_routable_account_in_tx(tx, &row);
    record_admission_reads(tx, &state_dir, &reads);
    Ok(Accepted::completed(row.generation, Some(source_ref(&row))))
}

pub(crate) async fn admit_remove_account_source(
    _daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &v1::RemoveAccountSourceRequest,
) -> AdmittedAccountOp {
    AdmittedAccountOp(Ok(Admitted::Remove))
}

/// Removing a source disables it; `account_sources_never_deleted` keeps the row for history.
pub(crate) fn remove_account_source(
    tx: &mut Tx,
    request: &v1::RemoveAccountSourceRequest,
    admitted: AdmittedAccountOp,
) -> Decision {
    let Admitted::Remove = admitted.admitted()? else {
        return Err(crate::error::invalid());
    };
    if request.source_id.is_empty() {
        return Err(crate::error::invalid());
    }
    let row = disable(tx.sql, &request.source_id, tx.now.timestamp_millis()).map_err(rejection)?;
    sync_routable_account_in_tx(tx, &row);
    Ok(Accepted::completed(row.generation, Some(source_ref(&row))))
}

/// `source_ids` is the complete new priority order of `harness_key`'s sources.
pub(crate) fn reorder_account_sources(
    tx: &mut Tx,
    request: &v1::ReorderAccountSourcesRequest,
) -> Decision {
    reorder(tx.sql, request, tx.now.timestamp_millis()).map_err(rejection)
}

fn reorder(
    sql: &Connection,
    request: &v1::ReorderAccountSourcesRequest,
    now_ms: i64,
) -> Result<Accepted, AccountError> {
    if !akort_proto::ACCOUNT_PROVIDERS.contains(&request.harness_key.as_str()) {
        return Err(AccountError::Invalid {
            field: "harness_key",
            reason: "not a supported account provider".into(),
        });
    }
    let mut named = HashSet::new();
    if !request
        .source_ids
        .iter()
        .all(|id| named.insert(id.as_str()))
    {
        return Err(AccountError::Invalid {
            field: "source_ids",
            reason: "names a source twice".into(),
        });
    }
    atomic(sql, || {
        let rows = list(sql, &request.harness_key)?;
        let existing: HashSet<&str> = rows.iter().map(|row| row.account_id.as_str()).collect();
        if existing != named {
            return Err(AccountError::Invalid {
                field: "source_ids",
                reason: format!(
                    "must name every {} account source exactly once",
                    request.harness_key
                ),
            });
        }
        for (priority, account_id) in request.source_ids.iter().enumerate() {
            set_priority(sql, account_id, priority as u32, now_ms)?;
        }
        Ok(Accepted::completed(1, None))
    })
}

pub fn list_account_sources(
    sql: &Connection,
    request: &v1::ListAccountSourcesRequest,
) -> Result<v1::ListAccountSourcesResponse, DaemonError> {
    let filter = request
        .window
        .as_ref()
        .map(|window| window.filter.trim())
        .unwrap_or_default();
    let provider = filter.strip_prefix("harness_key=").unwrap_or(filter);
    let scoped = (!provider.is_empty()).then_some(provider);
    let page = request
        .window
        .as_ref()
        .and_then(|window| window.page.as_ref());
    let size = page
        .map(|page| page.page_size as usize)
        .filter(|size| *size > 0)
        .unwrap_or(crate::paging::DEFAULT_PAGE_SIZE)
        .min(crate::paging::MAX_PAGE_SIZE);
    let scope = format!(
        "{:016x}",
        crate::clock::fnv64(&[b"account_sources".as_slice(), provider.as_bytes()])
    );
    let token = page.map_or("", |page| page.page_token.as_str());
    let after = match token {
        "" => None,
        token => Some(
            token
                .split_once('.')
                .filter(|(hash, _)| *hash == scope)
                .and_then(|(_, key)| decode_page_key(key))
                .ok_or_else(|| {
                    DaemonError::Invalid("malformed account source page_token".into())
                })?,
        ),
    };
    let sql_error = |error: rusqlite::Error| DaemonError::Invalid(error.to_string());
    let total: i64 = sql
        .query_row(
            "SELECT COUNT(*) FROM account_sources WHERE ?1 IS NULL OR provider = ?1",
            params![scoped],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let (after_provider, after_priority, after_id) = match &after {
        Some((provider, priority, id)) => (Some(provider.as_str()), *priority, Some(id.as_str())),
        None => (None, 0, None),
    };
    let mut stmt = sql
        .prepare(&format!(
            "SELECT {COLUMNS} FROM account_sources
             WHERE (?1 IS NULL OR provider = ?1)
               AND (?2 IS NULL OR provider > ?2 OR (provider = ?2
                 AND (priority > ?3 OR (priority = ?3 AND account_id > ?4))))
             ORDER BY provider, priority, account_id LIMIT ?5"
        ))
        .map_err(sql_error)?;
    let rows = stmt
        .query_map(
            params![
                scoped,
                after_provider,
                after_priority,
                after_id,
                (size + 1) as i64
            ],
            read_row,
        )
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| DaemonError::Invalid(error.to_string()))?;
    let (mut out, mut bytes) = (Vec::new(), 0usize);
    for row in rows.iter().take(size) {
        let wire = to_wire(row);
        let len = prost::Message::encoded_len(&wire);
        if out.is_empty() && len > crate::paging::MAX_PAGE_BYTES {
            return Err(DaemonError::Invalid(
                "account source row exceeds page byte limit".into(),
            ));
        }
        if bytes + len > crate::paging::MAX_PAGE_BYTES {
            break;
        }
        bytes += len;
        out.push(wire);
    }
    let has_more = rows.len() > out.len();
    let next_page_token = match has_more {
        true => {
            let last = page_key(&rows[out.len() - 1]);
            let hex: String = last.bytes().map(|b| format!("{b:02x}")).collect();
            format!("{scope}.{hex}")
        }
        false => String::new(),
    };
    Ok(v1::ListAccountSourcesResponse {
        page: Some(v1::PageInfo {
            next_page_token,
            has_more,
            total_count_hint: Some(total as u64),
        }),
        rows: out,
        at: None,
        accounts_root: None,
    })
}

/// A row's `(provider, priority, account_id)` position as a page token key.
fn page_key(account: &AccountSource) -> String {
    format!(
        "{}\0{}\0{}",
        account.provider, account.priority, account.account_id
    )
}

/// The hex `page_key` a token carries, back as `(provider, priority, account_id)`.
fn decode_page_key(hex: &str) -> Option<(String, u32, String)> {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let key = String::from_utf8(bytes).ok()?;
    let mut parts = key.splitn(3, '\0');
    let (provider, priority, account_id) = (parts.next()?, parts.next()?, parts.next()?);
    if provider.is_empty() || account_id.is_empty() {
        return None;
    }
    Some((
        provider.to_owned(),
        priority.parse().ok()?,
        account_id.to_owned(),
    ))
}

fn to_wire(account: &AccountSource) -> v1::AccountSource {
    let (owner, _) = account.binding.refresh_owner();
    v1::AccountSource {
        r#ref: Some(source_ref(account)),
        kind: Some(account.binding.kind() as i32),
        harness_key: account.provider.clone(),
        priority: account.priority,
        enabled: account.enabled,
        base_url: account.binding.base_url().map(str::to_owned),
        secret_ref: account.binding.secret_ref().map(str::to_owned),
        upstream_identity: account.provider_account_id.clone(),
        refresh_owner: Some(owner as i32),
        home_path: account.binding.home_path(),
        generation: account.generation,
        label: account.label.clone(),
    }
}

fn source_ref(account: &AccountSource) -> v1::Ref {
    v1::Ref {
        kind: "account_sources".into(),
        id: account.account_id.clone(),
        revision: account.generation,
        ..Default::default()
    }
}

fn wire_source(source: Option<&v1::AccountSource>) -> Result<&v1::AccountSource, AccountError> {
    source.ok_or(AccountError::Invalid {
        field: "source",
        reason: "missing".into(),
    })
}

/// A wire source as a pool account; with `mint_id`, an empty `ref.id` gets a fresh UUIDv7.
fn new_account_from_wire(
    source: &v1::AccountSource,
    mint_id: bool,
) -> Result<NewAccount, AccountError> {
    new_account_from_wire_with_pool(source, mint_id, None)
}

fn new_account_from_wire_with_pool(
    source: &v1::AccountSource,
    mint_id: bool,
    pool: Option<&AccountPool>,
) -> Result<NewAccount, AccountError> {
    let id = source.r#ref.as_ref().map_or("", |r| r.id.as_str());
    let account_id = match (id.is_empty(), mint_id) {
        (false, _) => id.to_owned(),
        (true, true) => uuid::Uuid::now_v7().to_string(),
        (true, false) => {
            return Err(AccountError::Invalid {
                field: "ref",
                reason: "must name the account source".into(),
            });
        }
    };
    let missing = |field| AccountError::Invalid {
        field,
        reason: "missing".into(),
    };
    let kind = source
        .kind
        .and_then(|kind| v1::AccountSourceKind::try_from(kind).ok())
        .ok_or_else(|| missing("kind"))?;
    let binding = match kind {
        v1::AccountSourceKind::Local => {
            let home_path = match source.home_path.as_deref().filter(|home| !home.is_empty()) {
                Some(explicit) => PathBuf::from(explicit),
                None => match pool {
                    Some(pool) => {
                        single_component("harness_key", &source.harness_key)?;
                        single_component("account_id", &account_id)?;
                        pool.local_home(&source.harness_key, &account_id)
                    }
                    None => return Err(missing("home_path")),
                },
            };
            Binding::Local { home_path }
        }
        v1::AccountSourceKind::Cliproxy => Binding::Cliproxy {
            base_url: source.base_url.clone().ok_or_else(|| missing("base_url"))?,
            secret_ref: source
                .secret_ref
                .clone()
                .ok_or_else(|| missing("secret_ref"))?,
        },
        v1::AccountSourceKind::Custom => Binding::Custom {
            base_url: source.base_url.clone().ok_or_else(|| missing("base_url"))?,
            secret_ref: source.secret_ref.clone(),
        },
    };
    Ok(NewAccount {
        account_id,
        provider: source.harness_key.clone(),
        provider_account_id: source.upstream_identity.clone(),
        priority: source.priority,
        binding,
    })
}

/// Admission's CLIProxy reads for `account`'s provider account, its own row included even before it exists.
/// Runs under the account's admission lock and reads on the writer thread, so it sees every earlier admitted command's commit
/// and an uncommitted binding is probed only for an `account_id` no row holds otherwise.
async fn admission_reads(
    daemon: &crate::daemon::AkortDaemon,
    pool: &AccountPool,
    account: &AccountSource,
) -> Result<ProxyReads, AccountError> {
    let checked = account.clone();
    let (mut targets, stored) = writer_read(daemon, move |sql| {
        let targets = proxy_targets(sql, &checked.provider, &checked.provider_account_id)?;
        Ok((targets, get(sql, &checked.account_id)?))
    })
    .await?;
    if let Binding::Cliproxy {
        base_url,
        secret_ref,
    } = &account.binding
        && !targets.iter().any(|(id, ..)| *id == account.account_id)
    {
        if stored.is_some_and(|row| {
            row.provider != account.provider
                || row.provider_account_id != account.provider_account_id
                || row.binding != account.binding
        }) {
            return Err(AccountError::Duplicate(account.account_id.clone()));
        }
        targets.push((
            account.account_id.clone(),
            base_url.clone(),
            secret_ref.clone(),
        ));
    }
    pool.read_targets(targets, daemon.clock.now().timestamp_millis())
        .await
}

fn rejection(error: AccountError) -> Rejection {
    use crate::error::{invalid, issue, not_found};
    use v1::IssueCode;
    tracing::debug!(%error, "account source command refused");
    match error {
        AccountError::NotFound(_) => not_found(),
        AccountError::Duplicate(_) | AccountError::MoveTokenMismatch(_) => {
            issue(IssueCode::RevisionConflict)
        }
        AccountError::AliasConflict {
            active_account_id, ..
        } => issue(IssueCode::GateBlocked)
            .with_blockers(v1::Ref {
                kind: "account_sources".into(),
                id: active_account_id,
                ..Default::default()
            })
            .with_count(1),
        AccountError::MoveInProgress { .. }
        | AccountError::RefreshFenced { .. }
        | AccountError::FenceMismatch { .. }
        | AccountError::OwnerNotQuiesced { .. }
        | AccountError::RemoteNotEnabled { .. }
        | AccountError::UpstreamReactivated { .. }
        | AccountError::Exhausted(_) => issue(IssueCode::GateBlocked),
        AccountError::Invalid { .. }
        | AccountError::HomeContainment { .. }
        | AccountError::LiveHome { .. }
        | AccountError::InvalidMove(_)
        | AccountError::Sql(_)
        | AccountError::Daemon(_)
        | AccountError::Credential(_)
        | AccountError::Session(_) => invalid(),
    }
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

/// The `v1::Harness` key an `account_sources.provider` routes under.
pub fn harness_for_provider(provider: &str) -> &str {
    match provider {
        "local_v1" => super::governance::LOCAL_V1_ADAPTER,
        other => other,
    }
}

/// The `account_sources.provider` of a `v1::Harness` key; the inverse of [`harness_for_provider`].
pub fn provider_for_harness(harness_key: &str) -> &str {
    match harness_key {
        super::governance::LOCAL_V1_ADAPTER => "local_v1",
        other => other,
    }
}

/// P1-4: mirrors one committed account source into the routable `v1::Account` (and its pool and scheduler meta).
pub fn sync_routable_account_in_tx(tx: &mut Tx, row: &AccountSource) {
    use v1::AccountLifecycleStatus as Status;
    let harness_key = harness_for_provider(&row.provider).to_owned();
    let existing = tx.get::<v1::Account>(&row.account_id).cloned();
    if existing
        .as_ref()
        .is_some_and(|account| account.harness_key != harness_key)
    {
        tracing::warn!(account_id = %row.account_id, "an account source id names an account of another harness; not synced");
        return;
    }
    let pool_key = tx
        .internal_ref()
        .accounts
        .get(&row.account_id)
        .map(|meta| meta.pool_key.clone())
        .filter(|key| !key.is_empty())
        .or_else(|| {
            tx.rows::<v1::Pool>()
                .values()
                .find(|pool| pool.harness_key == harness_key)
                .map(|pool| pool.pool_key.clone())
        })
        .unwrap_or_else(|| format!("pool-{harness_key}"));
    if existing.is_none() {
        let mut pool = tx
            .get::<v1::Pool>(&pool_key)
            .cloned()
            .unwrap_or_else(|| v1::Pool {
                r#ref: Some(tx.make_ref("pools", &pool_key, 0)),
                pool_key: pool_key.clone(),
                harness_key: harness_key.clone(),
                label: pool_key.clone(),
                account_count: 0,
            });
        pool.account_count += 1;
        bump(&mut pool.r#ref);
        tx.put(pool);
        if let Some(mut harness) = tx.get::<v1::Harness>(&harness_key).cloned() {
            harness.account_count += 1;
            bump(&mut harness.r#ref);
            tx.put(harness);
        }
    }
    let mut account = existing.unwrap_or_else(|| v1::Account {
        r#ref: Some(tx.make_ref("accounts", &row.account_id, 0)),
        health: Some(v1::AccountHealth::Unknown as i32),
        ..Default::default()
    });
    account.harness_key = harness_key;
    account.label = if row.label.is_empty() {
        row.account_id.clone()
    } else {
        row.label.clone()
    };
    let status = match account_status(&account) {
        _ if !row.enabled => Status::AccountStatusDisabled,
        Some(held @ (Status::AccountStatusCooldown | Status::AccountStatusDraining)) => held,
        _ => Status::AccountStatusActive,
    };
    account.status = Some(status as i32);
    bump(&mut account.r#ref);
    tx.put(account);
    let endpoint = tx
        .internal_ref()
        .route_endpoints
        .get(&row.account_id)
        .cloned();
    let meta = tx
        .internal()
        .accounts
        .entry(row.account_id.clone())
        .or_insert_with(|| AccountMeta {
            aimd_window: DEFAULT_ACCOUNT_CAPACITY,
            aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
            endpoint,
            ..Default::default()
        });
    if meta.pool_key.is_empty() {
        meta.pool_key = pool_key;
    }
}

/// The `v1::QuotaWindow` row id of one account window, as the fixture names the five-hour one.
fn quota_window_id(account_key: &str, window_key: &str) -> String {
    match window_key {
        "five_hour" => format!("quota-{account_key}-5h"),
        "seven_day" => format!("quota-{account_key}-7d"),
        other => format!("quota-{account_key}-{other}"),
    }
}

/// P1-5: records real provider-reported quota windows; a sample older than the stored window is ignored.
pub fn record_quota_windows_in_tx(tx: &mut Tx, account_key: &str, windows: &[QuotaWindowSample]) {
    let mut latest: Option<DateTime<Utc>> = None;
    for sample in windows {
        if !sample.used_fraction.is_finite()
            || sample.used_fraction < 0.0
            || sample.window_key.is_empty()
        {
            continue;
        }
        let id = quota_window_id(account_key, &sample.window_key);
        let stored = tx.get::<v1::QuotaWindow>(&id);
        let sample_ts = ts(sample.measured_at);
        if stored
            .and_then(|window| window.measured_at.as_ref())
            .is_some_and(|at| (at.seconds, at.nanos) > (sample_ts.seconds, sample_ts.nanos))
        {
            continue;
        }
        let revision = stored
            .and_then(|window| window.r#ref.as_ref())
            .map_or(1, |r| r.revision + 1);
        tx.put(v1::QuotaWindow {
            r#ref: Some(tx.make_ref("quotas", &id, revision)),
            account_key: account_key.to_owned(),
            window_key: sample.window_key.clone(),
            used_fraction: sample.used_fraction.clamp(0.0, 1.0),
            resets_at: sample.resets_at.map(ts),
            measured_at: Some(sample_ts),
        });
        latest = latest.max(Some(sample.measured_at));
    }
    let Some(latest) = latest else {
        return;
    };
    let Some(mut account) = tx.get::<v1::Account>(account_key).cloned() else {
        return;
    };
    let latest = ts(latest);
    if account
        .measured_at
        .as_ref()
        .is_none_or(|at| (at.seconds, at.nanos) <= (latest.seconds, latest.nanos))
    {
        account.measured_at = Some(latest);
    }
    if account.quotas_ref.is_none() {
        account.quotas_ref = Some(tx.make_ref("quotas", account_key, 1));
    }
    bump(&mut account.r#ref);
    tx.put(account);
}

/// Records quota telemetry on the writer, so a later `daemon.host` call observes it committed.
pub async fn record_quota_windows(
    daemon: &crate::daemon::AkortDaemon,
    account_key: &str,
    windows: Vec<QuotaWindowSample>,
) {
    if windows.is_empty() {
        return;
    }
    let key = account_key.to_owned();
    if let Err(status) = daemon
        .host(move |tx| {
            record_quota_windows_in_tx(tx, &key, &windows);
            Ok(())
        })
        .await
    {
        tracing::debug!(%status, "quota window telemetry was not recorded");
    }
}

/// Caches a CLIProxy auth-files snapshot for cooldown routing and records the quota windows of every source it names.
pub fn record_cliproxy_snapshot_in_tx(tx: &mut Tx, state_dir: &Path, snapshot: &AuthFileSnapshot) {
    super::cliproxy::snapshot_cache().record(state_dir, snapshot.clone());
    let measured_at =
        DateTime::from_timestamp_millis(snapshot.request_started_at_ms()).unwrap_or(tx.now);
    for file in &snapshot.files {
        let samples = file.quota_window_samples(measured_at);
        if samples.is_empty() {
            continue;
        }
        let ours = matches!(get(tx.sql, &file.auth_index), Ok(Some(source))
            if source.provider.eq_ignore_ascii_case(&file.provider)
                && matches!(&source.binding, Binding::Cliproxy { base_url, .. }
                    if proxy_origin(base_url).is_ok_and(|origin| origin == snapshot.origin())));
        if ours {
            record_quota_windows_in_tx(tx, &file.auth_index, &samples);
        }
    }
}

/// Every successful CLIProxy read an admission took, recorded with its commit.
fn record_admission_reads(tx: &mut Tx, state_dir: &Path, reads: &ProxyReads) {
    for snapshot in reads.values().filter_map(|read| read.as_ref().ok()) {
        record_cliproxy_snapshot_in_tx(tx, state_dir, snapshot);
    }
}

/// [`record_cliproxy_snapshot_in_tx`] for a snapshot fetched outside the writer.
pub async fn record_cliproxy_snapshot(
    daemon: &crate::daemon::AkortDaemon,
    snapshot: AuthFileSnapshot,
) {
    let state_dir = daemon.state_dir().to_path_buf();
    if let Err(status) = daemon
        .host(move |tx| {
            record_cliproxy_snapshot_in_tx(tx, &state_dir, &snapshot);
            Ok(())
        })
        .await
    {
        tracing::debug!(%status, "CLIProxy snapshot was not recorded");
    }
}

/// Reads every enabled CLIProxy endpoint once and records each snapshot; returns how many were applied.
pub async fn refresh_cliproxy_telemetry(
    daemon: &crate::daemon::AkortDaemon,
    reader: Option<Arc<dyn ProxyReader>>,
) -> Result<usize, AccountError> {
    let targets = read(daemon, enabled_cliproxy_targets).await?;
    if targets.is_empty() {
        return Ok(0);
    }
    let reader = reader.unwrap_or_else(|| daemon_reader(daemon));
    let pool = daemon_pool(daemon, reader, false)?;
    let reads = pool
        .read_targets(targets, daemon.clock.now().timestamp_millis())
        .await?;
    let snapshots: Vec<_> = reads.into_values().filter_map(Result::ok).collect();
    let applied = snapshots.len();
    let state_dir = daemon.state_dir().to_path_buf();
    let failed = |reason: String| AccountError::Daemon(DaemonError::Invalid(reason));
    daemon
        .host(move |tx| {
            for snapshot in &snapshots {
                record_cliproxy_snapshot_in_tx(tx, &state_dir, snapshot);
            }
            Ok(())
        })
        .await
        .map_err(|status| failed(status.to_string()))?
        .map_err(|rejection| failed(format!("{:?}", rejection.issue())))?;
    Ok(applied)
}

/// Periodically refreshes enabled CLIProxy origins into the cooldown cache and `QuotaWindow` rows.
pub fn spawn_cliproxy_refresh_loop(
    daemon: Arc<crate::daemon::AkortDaemon>,
    reader: Option<Arc<dyn ProxyReader>>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(error) = refresh_cliproxy_telemetry(&daemon, reader.clone()).await {
                tracing::debug!(%error, "CLIProxy telemetry refresh failed");
            }
        }
    })
}

/// One read target per distinct enabled `(base_url, secret_ref)`.
fn enabled_cliproxy_targets(sql: &Connection) -> Result<Vec<ProxyTarget>, AccountError> {
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM account_sources
         WHERE source_kind = 'cliproxy' AND enabled = 1 ORDER BY provider, priority, account_id"
    ))?;
    let rows = stmt
        .query_map([], read_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for row in rows {
        let row = row?;
        if let Binding::Cliproxy {
            base_url,
            secret_ref,
        } = row.binding
            && seen.insert((base_url.clone(), secret_ref.clone()))
        {
            targets.push((row.account_id, base_url, secret_ref));
        }
    }
    Ok(targets)
}

/// Whether the cached CLIProxy snapshot shows `source` (or its whole provider at that origin) in cooldown at `now_secs`.
pub fn is_source_in_cliproxy_cooldown(
    state_dir: &Path,
    source: &AccountSource,
    now_secs: i64,
) -> bool {
    let Binding::Cliproxy { base_url, .. } = &source.binding else {
        return false;
    };
    let Ok(origin) = proxy_origin(base_url) else {
        return false;
    };
    super::cliproxy::snapshot_cache().is_origin_in_cooldown(
        state_dir,
        &origin,
        &source.provider,
        Some(&source.account_id),
        now_secs,
    )
}

/// F503: false for the synthetic rows governance mirrors from legacy accounts, true for owner-added sources.
pub fn is_managed_source(row: &AccountSource) -> bool {
    let synthetic_binding = match &row.binding {
        Binding::Local { home_path } => {
            *home_path == Path::new("/legacy/accounts").join(&row.account_id)
        }
        Binding::Custom { .. } => row.provider == "local_v1",
        Binding::Cliproxy { .. } => false,
    };
    !(synthetic_binding && row.provider_account_id == format!("legacy:{}", row.account_id))
}

/// Whether `provider` has a routable owner-added source, so the pool (not legacy accounts) routes it.
pub fn has_managed_sources(sql: &Connection, provider: &str) -> Result<bool, AccountError> {
    Ok(routable(sql, provider)?.iter().any(is_managed_source))
}

/// Rechecks a picked source right before a fresh launch and returns its isolated home env, if it has one.
pub fn verify_fresh_launch(
    sql: &Connection,
    state_dir: &Path,
    account: &AccountSource,
) -> Result<Option<(&'static str, PathBuf)>, AccountError> {
    let row = load(sql, &account.account_id)?;
    if !row.enabled {
        return Err(AccountError::MoveTokenMismatch(
            "the picked account is disabled",
        ));
    }
    ensure_no_pending_move(sql, &row.provider, &row.provider_account_id)?;
    if row.generation != account.generation {
        return Err(AccountError::MoveTokenMismatch("stale account generation"));
    }
    let user_home = env_user_home();
    let pool = AccountPool::open(
        state_dir,
        user_home.as_deref(),
        Arc::new(NoVaultProxyReader),
        false,
    )?;
    Ok(match pool.checked_row_binding(sql, &as_new(&row))? {
        Binding::Local { home_path } => home_env(&row.provider).map(|var| (var, home_path)),
        _ => None,
    })
}

/// Rechecks a `FreshSession` failover decision through [`AccountPool::prepare_failover_launch`].
pub fn verify_failover_launch(
    sql: &Connection,
    state_dir: &Path,
    agent_id: &str,
    harness_key: &str,
    decision: &PoolDecision,
) -> Result<FreshFailoverLaunch, AccountError> {
    let PoolDecision::FreshSession { account, .. } = decision else {
        return Err(AccountError::InvalidMove(
            "only a fresh-session decision launches a failover",
        ));
    };
    let user_home = env_user_home();
    let pool = AccountPool::open(
        state_dir,
        user_home.as_deref(),
        Arc::new(NoVaultProxyReader),
        false,
    )?;
    pool.prepare_failover_launch(
        sql,
        agent_id,
        harness_key,
        &account.provider,
        decision.clone(),
    )
}

/// The official CLI a local login runs, in its isolated home.
#[derive(Debug, Clone)]
pub struct LocalLoginCommand {
    pub binary: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LocalLoginConfig {
    pub commands: BTreeMap<String, LocalLoginCommand>,
    pub timeout: Duration,
}

impl LocalLoginConfig {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

    /// Each provider's own interactive login; `local_v1` has none.
    pub fn cli_defaults() -> Self {
        let commands = [
            ("claude", "claude", &["auth", "login"][..]),
            ("codex", "codex", &["login"][..]),
            ("opencode", "opencode", &["auth", "login"][..]),
            ("gemini", "gemini", &["auth", "login"][..]),
        ]
        .into_iter()
        .map(|(provider, binary, args)| {
            let command = LocalLoginCommand {
                binary: PathBuf::from(binary),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            };
            (provider.to_owned(), command)
        })
        .collect();
        Self {
            commands,
            timeout: Self::DEFAULT_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalLoginOutcome {
    Running,
    Succeeded,
    Failed { exit_code: Option<i32> },
    TimedOut,
    SpawnFailed,
    Refused { reason: &'static str },
}

/// One login session; it never carries any byte the CLI printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalLoginStatus {
    pub session_id: String,
    pub source_id: String,
    pub provider: String,
    pub isolated_home: PathBuf,
    pub outcome: LocalLoginOutcome,
}

/// Login sessions retained per process; only a settled one is evicted, oldest first.
const MAX_LOCAL_LOGIN_ENTRIES: usize = 256;

type LoginKey = (PathBuf, String);

#[derive(Default)]
struct LocalLogins {
    configs: HashMap<PathBuf, LocalLoginConfig>,
    statuses: HashMap<LoginKey, LocalLoginStatus>,
    order: VecDeque<LoginKey>,
}

impl LocalLogins {
    /// Claims a new session once; a replayed one, or one past a cap held only by running sessions, is not claimed.
    fn claim(&mut self, key: LoginKey, status: LocalLoginStatus) -> bool {
        if self.statuses.contains_key(&key) {
            return false;
        }
        while self.statuses.len() >= MAX_LOCAL_LOGIN_ENTRIES {
            let statuses = &self.statuses;
            let Some(settled) = self.order.iter().position(|key| {
                statuses
                    .get(key)
                    .is_none_or(|status| status.outcome != LocalLoginOutcome::Running)
            }) else {
                return false;
            };
            if let Some(evicted) = self.order.remove(settled) {
                self.statuses.remove(&evicted);
            }
        }
        self.order.push_back(key.clone());
        self.statuses.insert(key, status);
        true
    }
}

fn local_logins() -> &'static (parking_lot::Mutex<LocalLogins>, tokio::sync::Notify) {
    static LOGINS: std::sync::OnceLock<(parking_lot::Mutex<LocalLogins>, tokio::sync::Notify)> =
        std::sync::OnceLock::new();
    LOGINS.get_or_init(Default::default)
}

/// Overrides the login CLIs of the daemon at `state_dir`; without one, [`LocalLoginConfig::cli_defaults`] applies.
pub fn set_local_login_config(state_dir: &Path, config: LocalLoginConfig) {
    let key = cache_dir_key(state_dir);
    local_logins().0.lock().configs.insert(key, config);
}

pub fn clear_local_login_config(state_dir: &Path) {
    let key = cache_dir_key(state_dir);
    local_logins().0.lock().configs.remove(&key);
}

fn login_config(dir_key: &Path) -> LocalLoginConfig {
    local_logins()
        .0
        .lock()
        .configs
        .get(dir_key)
        .cloned()
        .unwrap_or_else(LocalLoginConfig::cli_defaults)
}

pub fn local_login_status(state_dir: &Path, session_id: &str) -> Option<LocalLoginStatus> {
    let key = (cache_dir_key(state_dir), session_id.to_owned());
    local_logins().0.lock().statuses.get(&key).cloned()
}

/// The session's status once it left `Running`, or whatever it is when `timeout` elapses.
pub async fn wait_local_login(
    state_dir: &Path,
    session_id: &str,
    timeout: Duration,
) -> Option<LocalLoginStatus> {
    let notify = &local_logins().1;
    let settled = async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(status) = local_login_status(state_dir, session_id)
                .filter(|status| status.outcome != LocalLoginOutcome::Running)
            {
                return status;
            }
            notified.await;
        }
    };
    match tokio::time::timeout(timeout, settled).await {
        Ok(status) => Some(status),
        Err(_) => local_login_status(state_dir, session_id),
    }
}

/// Pure in-memory, so the writer thread may call it.
fn claim_login(dir_key: PathBuf, status: LocalLoginStatus) -> bool {
    let (logins, notify) = local_logins();
    let key = (dir_key, status.session_id.clone());
    let claimed = logins.lock().claim(key, status);
    if claimed {
        notify.notify_waiters();
    }
    claimed
}

/// Advances a claimed session; an unclaimed one is ignored.
fn update_login(dir_key: &Path, status: LocalLoginStatus) {
    let (logins, notify) = local_logins();
    let key = (dir_key.to_path_buf(), status.session_id.clone());
    if let Some(slot) = logins.lock().statuses.get_mut(&key) {
        *slot = status;
    }
    notify.notify_waiters();
}

/// What a login needs to prepare its isolated home off the writer thread.
struct LoginTarget {
    state_dir: PathBuf,
    database: PathBuf,
    source_id: String,
    provider: String,
    named: Option<NamedLogin>,
}

struct PreparedLogin {
    provider: String,
    home: PathBuf,
    command: LocalLoginCommand,
    named: Option<NamedHome>,
}

/// P1-6: once a `LaunchLocalAccountLogin` commits, runs the provider's official login CLI in an isolated home.
/// The writer-thread hook only claims the session; every filesystem and SQLite read runs on a blocking task.
pub(crate) fn local_login_settled(
    request: &v1::LaunchLocalAccountLoginRequest,
    daemon: &crate::daemon::AkortDaemon,
) -> Option<crate::daemon::SettledHook> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let dir_key = cache_dir_key(daemon.state_dir());
    let named = match request.account_name.as_deref() {
        Some(name) => Some(NamedLogin::new(daemon, &request.provider_key, name)?),
        None => None,
    };
    let target = LoginTarget {
        state_dir: daemon.state_dir().to_path_buf(),
        database: daemon.database_path().to_path_buf(),
        source_id: request.source_id.clone(),
        provider: request.provider_key.clone(),
        named,
    };
    Some(Box::new(move |receipt| {
        if !matches!(
            receipt.phase.map(v1::ReceiptPhase::try_from),
            Some(Ok(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed))
        ) {
            return;
        }
        let Some(session_id) = receipt.result.as_ref().map(|r| r.id.clone()) else {
            return;
        };
        let status = LocalLoginStatus {
            source_id: match (&target.named, target.source_id.is_empty()) {
                (Some(named), _) => named.account_id().to_owned(),
                (None, true) => session_id.clone(),
                (None, false) => target.source_id.clone(),
            },
            session_id,
            provider: target.provider.clone(),
            isolated_home: PathBuf::new(),
            outcome: LocalLoginOutcome::Running,
        };
        if claim_login(dir_key.clone(), status.clone()) {
            runtime.spawn(run_local_login(dir_key, target, status));
        } else {
            tracing::debug!(session_id = %status.session_id, "local login already claimed or at capacity; not relaunched");
        }
    }))
}

async fn run_local_login(dir_key: PathBuf, target: LoginTarget, mut status: LocalLoginStatus) {
    let config = login_config(&dir_key);
    let timeout = config.timeout;
    let session_id = status.session_id.clone();
    let prepared =
        tokio::task::spawn_blocking(move || prepare_login(&target, &session_id, &config))
            .await
            .unwrap_or(Err(LocalLoginOutcome::SpawnFailed));
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(outcome) => {
            status.outcome = outcome;
            update_login(&dir_key, status);
            return;
        }
    };
    status.provider = prepared.provider;
    status.isolated_home = prepared.home;
    update_login(&dir_key, status.clone());
    let outcome = spawn_login(
        &prepared.command,
        &status.provider,
        &status.isolated_home,
        timeout,
    )
    .await;
    status.outcome = match prepared.named {
        Some(named) => named.settle(outcome).await,
        None => outcome,
    };
    update_login(&dir_key, status);
}

/// Blocking: resolves the login CLI and its isolated home; a fresh login creates the home, a relogin never does.
fn prepare_login(
    target: &LoginTarget,
    session_id: &str,
    config: &LocalLoginConfig,
) -> Result<PreparedLogin, LocalLoginOutcome> {
    let refused = |reason| LocalLoginOutcome::Refused { reason };
    let relogin = match target.source_id.is_empty() {
        true => None,
        false => Some(relogin_source(&target.database, &target.source_id)?),
    };
    let provider = relogin
        .as_ref()
        .map_or(&target.provider, |(row, _)| &row.provider)
        .clone();
    let command = config
        .commands
        .get(&provider)
        .cloned()
        .ok_or(refused("provider has no interactive CLI login"))?;
    let user_home = env_user_home();
    let pool = AccountPool::open(
        &target.state_dir,
        user_home.as_deref(),
        Arc::new(NoVaultProxyReader),
        relogin.is_none(),
    )
    .map_err(|_| refused("account pool unavailable"))?;
    let mut named = None;
    let home = match (&relogin, &target.named) {
        (Some((row, sql)), _) => relogin_home(&pool, sql, row)?,
        (None, Some(login)) => named
            .insert(login.prepare_home(pool, &target.database, &provider)?)
            .path()
            .to_path_buf(),
        (None, None) => {
            let home = pool
                .prepare_local_home(&provider, session_id)
                .map_err(|_| refused("isolated home unavailable"))?;
            verify_isolated_cli_home(&home, &[])
                .map_err(|_| refused("isolated home overlaps a live CLI home"))?;
            home
        }
    };
    for (_, dir) in LOGIN_XDG_DIRS {
        std::fs::create_dir_all(home.join(dir)).map_err(|_| LocalLoginOutcome::SpawnFailed)?;
    }
    Ok(PreparedLogin {
        provider,
        home,
        command,
        named,
    })
}

fn open_login_database(database: &Path) -> rusqlite::Result<Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let sql = Connection::open_with_flags(database, flags)?;
    sql.busy_timeout(Duration::from_secs(5))?;
    Ok(sql)
}

/// The relogin's Local source, read on its own read-only connection; a source under a pending move is refused.
fn relogin_source(
    database: &Path,
    source_id: &str,
) -> Result<(AccountSource, Connection), LocalLoginOutcome> {
    let lookup_failed = |error: &dyn std::fmt::Display| {
        tracing::warn!(%error, "local relogin lookup failed");
        LocalLoginOutcome::Refused {
            reason: "relogin lookup failed",
        }
    };
    let sql = open_login_database(database).map_err(|e| lookup_failed(&e))?;
    let row = match get(&sql, source_id) {
        Ok(Some(row)) if matches!(row.binding, Binding::Local { .. }) => row,
        Err(error @ AccountError::Sql(_)) => return Err(lookup_failed(&error)),
        Ok(_) | Err(_) => {
            return Err(LocalLoginOutcome::Refused {
                reason: "not a Local account source",
            });
        }
    };
    let fenced = ensure_not_moving(&sql, &row)
        .and_then(|()| ensure_no_pending_move(&sql, &row.provider, &row.provider_account_id));
    match fenced {
        Ok(()) => Ok((row, sql)),
        Err(AccountError::MoveInProgress { .. }) => Err(LocalLoginOutcome::Refused {
            reason: "account source has a pending move",
        }),
        Err(error) => Err(lookup_failed(&error)),
    }
}

/// A relogin reuses only the source's own managed home, still the one its F292 pin recorded.
fn relogin_home(
    pool: &AccountPool,
    sql: &Connection,
    row: &AccountSource,
) -> Result<PathBuf, LocalLoginOutcome> {
    if !matches!(&row.binding, Binding::Local { home_path }
        if *home_path == pool.local_home(&row.provider, &row.account_id))
    {
        return Err(LocalLoginOutcome::Refused {
            reason: "unmanaged local home",
        });
    }
    pool.verify_pinned_local_home(sql, row)
        .ok()
        .filter(|home| verify_isolated_cli_home(home, &[]).is_ok())
        .ok_or(LocalLoginOutcome::Refused {
            reason: "local home failed isolation or pin check",
        })
}

/// The only parent variables a login CLI inherits; credentials and display/session buses never pass.
const LOGIN_ENV_ALLOWLIST: [&str; 6] = ["PATH", "LANG", "LC_ALL", "TERM", "TZ", "TMPDIR"];

/// Each XDG base dir a login CLI writes under its isolated home.
const LOGIN_XDG_DIRS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", ".xdg/config"),
    ("XDG_DATA_HOME", ".xdg/data"),
    ("XDG_STATE_HOME", ".xdg/state"),
    ("XDG_CACHE_HOME", ".xdg/cache"),
];

async fn spawn_login(
    command: &LocalLoginCommand,
    provider: &str,
    home: &Path,
    timeout: Duration,
) -> LocalLoginOutcome {
    let mut cli = tokio::process::Command::new(&command.binary);
    cli.args(&command.args)
        .current_dir(home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .env_clear();
    for key in LOGIN_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            cli.env(key, value);
        }
    }
    cli.env("HOME", home);
    if let Some(var) = home_env(provider) {
        cli.env(var, home);
    }
    for (var, dir) in LOGIN_XDG_DIRS {
        cli.env(var, home.join(dir));
    }
    #[cfg(unix)]
    cli.process_group(0);
    let Ok(mut child) = cli.spawn() else {
        return LocalLoginOutcome::SpawnFailed;
    };
    let mut group = ProcessGroupGuard(child.id());
    let outcome = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(exit)) if exit.success() => LocalLoginOutcome::Succeeded,
        Ok(Ok(exit)) => LocalLoginOutcome::Failed {
            exit_code: exit.code(),
        },
        Ok(Err(_)) => {
            if matches!(child.try_wait(), Ok(None)) {
                group.kill();
                let _ = child.wait().await;
            }
            LocalLoginOutcome::Failed { exit_code: None }
        }
        Err(_) => {
            group.kill();
            let _ = child.wait().await;
            LocalLoginOutcome::TimedOut
        }
    };
    group.disarm();
    outcome
}

/// SIGKILLs a login CLI's whole process group (it leads it) only while the leader is unreaped, so its pgid cannot be recycled.
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn kill(&self) {
        #[cfg(unix)]
        if let Some(group) = self
            .0
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        #[cfg(not(unix))]
        let _ = self.0;
    }

    /// The leader was reaped (or may have been), so its pid is no longer ours to signal.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::mesh::SecretVault;

    const PROXY: &str = "https://proxy.test";

    /// Shows each listed auth_index with its disabled flag, at every base.
    #[cfg(unix)]
    #[derive(Default)]
    struct Shown(Mutex<HashMap<String, bool>>);

    #[cfg(unix)]
    impl ProxyReader for Shown {
        fn auth_files<'a>(
            &'a self,
            _base_url: &'a str,
            _secret_ref: &'a str,
        ) -> crate::Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
            let files = self
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|(auth_index, disabled)| AuthFile {
                    auth_index: auth_index.clone(),
                    provider: "claude".into(),
                    email: None,
                    label: None,
                    status: None,
                    disabled: *disabled,
                    quota: None,
                    cooldowns: Vec::new(),
                })
                .collect();
            Box::pin(async move { Ok(files) })
        }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = std::env::temp_dir().join(format!("akort-accounts-{id}"));
            for path in ["state", "home/.claude", "home/.codex"] {
                std::fs::create_dir_all(root.join(path)).unwrap();
            }
            Self(root.canonicalize().unwrap())
        }

        #[cfg(unix)]
        fn pool(&self, reader: Arc<dyn ProxyReader>) -> AccountPool {
            AccountPool::new(&self.0.join("state"), Some(&self.0.join("home")), reader).unwrap()
        }

        fn db(&self) -> Connection {
            let mut conn =
                Connection::open(self.0.join("state").join("accounts-test.sqlite")).unwrap();
            crate::storage::migrate_through(&mut conn, i64::MAX).unwrap();
            conn
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn local(pool: &AccountPool, id: &str) -> NewAccount {
        NewAccount {
            account_id: id.into(),
            provider: "claude".into(),
            provider_account_id: format!("org-{id}"),
            priority: 0,
            binding: Binding::Local {
                home_path: pool.prepare_local_home("claude", id).unwrap(),
            },
        }
    }

    #[cfg(unix)]
    fn pin_columns(sql: &Connection, id: &str) -> (Option<i64>, Option<i64>, Option<String>) {
        sql.query_row(
            "SELECT home_dev, home_ino, home_chain_pins FROM account_sources WHERE account_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }

    #[test]
    fn file_identity_matches_aliases_of_one_file_and_differs_across_files() {
        let dir = Dir::new();
        let (a, b) = (dir.0.join("a.txt"), dir.0.join("b.txt"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        std::fs::create_dir(dir.0.join("sub")).unwrap();
        let alias = dir.0.join("sub").join("..").join("a.txt");
        assert_eq!(file_identity(&a).unwrap(), file_identity(&alias).unwrap());
        let linked = dir.0.join("hard.txt");
        std::fs::hard_link(&a, &linked).unwrap();
        assert_eq!(file_identity(&a).unwrap(), file_identity(&linked).unwrap());
        assert_ne!(file_identity(&a).unwrap(), file_identity(&b).unwrap());
        assert_eq!(
            file_identity(&dir.0).unwrap(),
            file_identity(&dir.0.join("sub").join("..")).unwrap()
        );
        assert_ne!(
            file_identity(&dir.0).unwrap(),
            file_identity(&dir.0.join("sub")).unwrap()
        );
        assert!(file_identity(&dir.0.join("missing")).is_err());
        assert!(
            ancestor_identities(&a)
                .unwrap()
                .contains(&file_identity(&dir.0).unwrap())
        );
        assert_eq!(identity_if_present(&dir.0.join("missing")).unwrap(), None);
        assert_eq!(identity_if_present(&a.join("under-a-file")).unwrap(), None);
    }

    #[test]
    fn unavailable_windows_file_ids_are_not_identities() {
        assert!(is_unique_file_id(0x1234, 42));
        for (serial, index) in [(0, 42), (0x1234, 0), (0x1234, u64::MAX), (0, 0)] {
            assert!(!is_unique_file_id(serial, index), "{serial:#x}/{index:#x}");
        }
    }

    #[test]
    fn f646_resolved_homes_share_the_canonical_spelling_of_the_state_dir() {
        let dir = Dir::new();
        let state = dir.0.join("state").canonicalize().unwrap();
        let accounts_root = state.join("accounts");
        std::fs::create_dir_all(accounts_root.join("claude").join("a1")).unwrap();
        let existing = accounts_root.join("claude").join("a1");
        let missing = existing.join("not").join("yet");
        assert_eq!(
            resolve_path_with_dangling(&existing),
            Some(existing.clone())
        );
        assert_eq!(resolve_path_with_dangling(&missing), Some(missing.clone()));
        assert_eq!(
            resolve_path_with_dangling(&accounts_root.join("missing").join("..").join("claude")),
            Some(accounts_root.join("claude"))
        );
        for spelled in spellings(&existing) {
            let resolved = resolve_path_with_dangling(&spelled).unwrap();
            assert_eq!(resolved, existing, "{}", spelled.display());
            assert!(
                resolved.starts_with(&accounts_root),
                "{}",
                spelled.display()
            );
            assert_eq!(
                resolve_path_with_dangling(&spelled.join("not").join("yet")),
                Some(missing.clone()),
                "{}",
                spelled.display()
            );
        }
    }

    #[test]
    fn f646_managed_accounts_membership_ignores_case_only_where_paths_do() {
        let state = Path::new("/srv/State");
        for (path, insensitive, sensitive) in [
            ("/srv/State/accounts", true, true),
            ("/srv/State/accounts/claude/a1", true, true),
            ("/srv/State/ACCOUNTS/claude/a1", true, false),
            ("/srv/State/Accounts/claude/a1", true, false),
            ("/srv/STATE/aCcOuNtS/claude/a1", true, false),
            ("/SRV/state/accounts", true, false),
            ("/srv/State", false, false),
            ("/srv/State/accountsx/claude/a1", false, false),
            ("/srv/State/codex/accounts/a1", false, false),
            ("/srv/Other/accounts/claude/a1", false, false),
            ("/srv/accounts/claude/a1", false, false),
        ] {
            let path = Path::new(path);
            assert_eq!(
                is_under_managed_accounts_with_case(path, state, true),
                insensitive,
                "{}",
                path.display()
            );
            assert_eq!(
                is_under_managed_accounts_with_case(path, state, false),
                sensitive,
                "{}",
                path.display()
            );
        }
        assert!(paths_match_with_case(
            Path::new("/srv/State/ACCOUNTS/claude/a1"),
            Path::new("/srv/state/accounts/claude/a1"),
            true
        ));
        assert!(!paths_match_with_case(
            Path::new("/srv/State/ACCOUNTS/claude/a1"),
            Path::new("/srv/State/accounts/claude/a1"),
            false
        ));
        assert!(!paths_match_with_case(
            Path::new("/srv/State/accounts/claude/a1"),
            Path::new("/srv/State/accounts/claude"),
            true
        ));
    }

    #[test]
    fn f706_win32_names_trim_trailing_dots_and_upcase_per_char() {
        let matches = |a: &str, b: &str| paths_match_with_case(Path::new(a), Path::new(b), true);
        assert!(matches("/h/accounts.", "/h/accounts"));
        assert!(matches("/h/accounts ", "/h/ACCOUNTS"));
        assert!(matches("/h/\u{391}\u{3a3}", "/h/\u{3b1}\u{3c2}"));
        assert!(!matches("/h/\u{212a}", "/h/k"));
        assert!(!matches("/h/accounts.", "/h/accountsx"));
        assert!(!paths_match_with_case(
            Path::new("/h/accounts."),
            Path::new("/h/accounts"),
            false
        ));
    }

    #[test]
    fn f706_overlaps_live_folds_case_only_when_asked() {
        let dir = Dir::new();
        let base = dir.0.join("f706");
        std::fs::create_dir_all(&base).unwrap();
        let home = base.join(".CLAUDE").join("x");
        let live = base.join(".claude");
        assert!(overlaps_live(&home, &[], None, &live, true));
        assert!(!overlaps_live(&home, &[], None, &live, false));
        let _ = std::fs::remove_dir_all(&dir.0);
    }

    #[cfg(windows)]
    #[test]
    fn f646_managed_accounts_membership_matches_verbatim_and_ordinary_prefixes() {
        for (state, path, expected) in [
            (
                r"\\?\C:\Akort\State",
                r"c:\akort\state\ACCOUNTS\claude\a1",
                true,
            ),
            (r"C:\Akort\State", r"\\?\c:\AKORT\State\Accounts", true),
            (
                r"\\?\UNC\srv\share\State",
                r"\\SRV\Share\state\accounts\a1",
                true,
            ),
            (
                r"\\srv\share\State",
                r"\\?\UNC\SRV\SHARE\State\ACCOUNTS",
                true,
            ),
            (r"\\?\C:\Akort\State", r"\\?\D:\Akort\State\accounts", false),
            (
                r"\\?\C:\Akort\State",
                r"\\?\UNC\C\Akort\State\accounts",
                false,
            ),
            (r"\\?\C:\Akort\State", r"C:\Akort\State\accountsx", false),
        ] {
            assert_eq!(
                is_under_managed_accounts_with_case(Path::new(path), Path::new(state), true),
                expected,
                "{path} under {state}"
            );
        }
    }

    /// F646: with `$STATE_DIR/accounts` not yet created, an explicit home spelled `ACCOUNTS` is held to the managed-home
    /// rules on both launch branches instead of passing through as an external home.
    #[test]
    fn f646_a_case_variant_home_under_an_absent_accounts_dir_is_still_managed() {
        let dir = Dir::new();
        let state = dir.0.join("state");
        let user = dir.0.join("home");
        assert!(!state.join("accounts").exists());
        let resolve = |explicit: &Path, key: &str, insensitive: bool| {
            resolve_and_verify_launch_home_with_case(
                &state,
                "claude",
                key,
                Some(explicit),
                &[&user],
                insensitive,
            )
        };
        for root in ["ACCOUNTS", "Accounts"] {
            let explicit = state.join(root).join("claude").join("a1");
            let unregistered = resolve(&explicit, "a1", true).unwrap_err();
            assert!(unregistered.contains("account home"), "{unregistered}");
            if !CASE_INSENSITIVE_PATHS {
                assert_eq!(
                    resolve(&explicit, "a1", false),
                    Ok(Some(explicit.clone())),
                    "on a case-sensitive filesystem {root} is not the accounts dir"
                );
            }
            assert_eq!(
                resolve_and_verify_launch_home(&state, "claude", "a1", Some(&explicit), &[&user])
                    .is_err(),
                CASE_INSENSITIVE_PATHS
            );
        }

        let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
        crate::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        let proxy = proxied("p", "org-p");
        insert(&conn, &proxy, &proxy.binding, None, true, 1).unwrap();
        assert!(!state.join("accounts").exists());
        for root in ["ACCOUNTS", "Accounts"] {
            let explicit = state.join(root).join("claude").join("a1");
            let proxied_home = resolve(&explicit, "p", true).unwrap_err();
            assert!(proxied_home.contains("no Local binding"), "{proxied_home}");
            let unregistered = resolve(&explicit, "a1", true).unwrap_err();
            assert!(unregistered.contains("account home"), "{unregistered}");
            assert_eq!(
                resolve_and_verify_launch_home(&state, "claude", "p", Some(&explicit), &[&user])
                    .is_err(),
                CASE_INSENSITIVE_PATHS
            );
        }
    }

    /// `path` as given plus, on Windows, both its `C:\` and `\\?\C:\` spellings.
    fn spellings(path: &Path) -> Vec<PathBuf> {
        #[cfg(windows)]
        {
            let text = path.to_str().unwrap();
            let ordinary = text.strip_prefix(r"\\?\").unwrap_or(text);
            assert!(!ordinary.starts_with(r"UNC\"), "temp dir on a UNC share");
            vec![
                PathBuf::from(ordinary),
                PathBuf::from(format!(r"\\?\{ordinary}")),
            ]
        }
        #[cfg(not(windows))]
        {
            vec![path.to_path_buf()]
        }
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlinks_resolve_to_their_target_and_loops_do_not() {
        let dir = Dir::new();
        let target = dir
            .0
            .join("state")
            .join("accounts")
            .join("claude")
            .join("a1");
        let hop = dir.0.join("hop");
        std::os::unix::fs::symlink(dir.0.join("state"), &hop).unwrap();
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(hop.join("accounts/claude/../claude/a1"), &link).unwrap();
        assert_eq!(resolve_path_with_dangling(&link), Some(target));
        let (a, b) = (dir.0.join("loop-a"), dir.0.join("loop-b"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        assert_eq!(resolve_path_with_dangling(&a), None);
    }

    #[cfg(unix)]
    #[test]
    fn f334_isolated_cli_home_refuses_symlinks_and_any_live_overlap() {
        let dir = Dir::new();
        let user = dir.0.join("home");
        let home = dir.0.join("state").join("cli-home");
        std::fs::create_dir_all(&home).unwrap();
        verify_isolated_cli_home(&home, &[&user]).unwrap();
        verify_isolated_cli_home(&home.join("not-yet"), &[&user]).unwrap();

        std::fs::remove_dir(user.join(".claude")).unwrap();
        std::os::unix::fs::symlink(home.join("inner"), user.join(".claude")).unwrap();
        assert!(
            verify_isolated_cli_home(&home, &[&user]).is_err(),
            "a dangling live home pointing inside the home"
        );
        std::fs::create_dir(home.join("inner")).unwrap();
        assert!(verify_isolated_cli_home(&home, &[&user]).is_err());

        let aliased = dir.0.join("aliased");
        std::os::unix::fs::symlink(user.join(".codex"), &aliased).unwrap();
        assert!(verify_isolated_cli_home(&aliased, &[&user]).is_err());
        assert!(verify_isolated_cli_home(&aliased.join("sub"), &[&user]).is_err());
        assert!(verify_isolated_cli_home(&user, &[&user]).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn f292_a_home_replaced_after_a_restart_is_refused_by_its_persisted_pin() {
        let dir = Dir::new();
        let reader: Arc<dyn ProxyReader> = Arc::new(Shown::default());
        let conn = dir.db();
        let pool = dir.pool(reader.clone());
        let account = local(&pool, "a1");
        pool.register(&conn, &account, 1).await.unwrap();
        let (dev, ino, chain) = pin_columns(&conn, "a1");
        let chain: Vec<(i64, i64)> = serde_json::from_str(&chain.unwrap()).unwrap();
        assert_eq!(chain.len(), 4, "state, accounts, provider, home");
        assert_eq!(chain.last(), Some(&(dev.unwrap(), ino.unwrap())));
        disable(&conn, "a1", 2).unwrap();

        let home = pool.local_home("claude", "a1");
        std::fs::remove_dir(&home).unwrap();
        drop(pool);
        let restarted = dir.pool(reader);
        restarted.prepare_local_home("claude", "a1").unwrap();
        fn replaced<T>(result: Result<T, AccountError>) -> bool {
            matches!(
                result,
                Err(AccountError::HomeContainment {
                    reason: "was replaced after it was created",
                    ..
                })
            )
        }
        assert!(replaced(restarted.verify_local_home(&conn, "a1")));
        assert!(replaced(restarted.enable(&conn, "a1", 3).await));
        assert!(!get(&conn, "a1").unwrap().unwrap().enabled);
    }

    #[cfg(unix)]
    #[test]
    fn f292_a_legacy_unpinned_local_row_gets_its_first_pin_without_a_generation_bump() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        let account = local(&pool, "legacy");
        let (binding, _) = pool.checked_binding(&account).unwrap();
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
             VALUES ('legacy', 'claude', 'org-legacy', 'local', 0, 0, 'local_harness', ?1, 1, 1, 1)",
            params![binding.home_path()],
        )
        .unwrap();
        assert_eq!(pin_columns(&conn, "legacy"), (None, None, None));
        pool.verify_local_home(&conn, "legacy").unwrap();
        let (dev, ino, chain) = pin_columns(&conn, "legacy");
        assert!(dev.is_some() && ino.is_some() && chain.is_some());
        assert_eq!(get(&conn, "legacy").unwrap().unwrap().generation, 1);
        pool.verify_local_home(&conn, "legacy").unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn f334_a_live_home_newly_resolving_inside_a_local_home_is_refused() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
        disable(&conn, "a1", 2).unwrap();
        let inner = pool.local_home("claude", "a1").join("sessions");
        std::fs::create_dir(&inner).unwrap();
        let live = dir.0.join("home").join(".claude");
        std::fs::remove_dir(&live).unwrap();
        std::os::unix::fs::symlink(&inner, &live).unwrap();
        assert!(matches!(
            pool.enable(&conn, "a1", 3).await,
            Err(AccountError::LiveHome { .. })
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn f211_a_failover_launch_is_a_fresh_session_on_the_picked_account() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        let account = pool
            .register(&conn, &local(&pool, "next"), 1)
            .await
            .unwrap();
        assert!(matches!(
            pool.prepare_failover_launch(
                &conn,
                "agent",
                "claude",
                "anthropic",
                PoolDecision::Stay {
                    account: account.clone()
                }
            ),
            Err(AccountError::InvalidMove(_))
        ));
        let decision = || PoolDecision::FreshSession {
            from_account_id: "prev".into(),
            account: account.clone(),
            handoff_artifact_id: Some("handoff-1".into()),
        };
        let first = pool
            .prepare_failover_launch(&conn, "agent", "claude", "anthropic", decision())
            .unwrap();
        let second = pool
            .prepare_failover_launch(&conn, "agent", "claude", "anthropic", decision())
            .unwrap();
        assert_eq!(first.session_key.account_key, "next");
        assert_eq!(first.session_binding.session_gen, 1);
        assert_eq!(first.session_binding.control_channel_uri, None);
        assert_ne!(
            first.session_binding.session_bind_token,
            second.session_binding.session_bind_token
        );
        assert_eq!(
            first.home_env,
            Some((
                "CLAUDE_CONFIG_DIR",
                pool.local_home("claude", "next")
                    .to_string_lossy()
                    .into_owned()
            ))
        );
        assert_eq!(first.handoff_artifact_id.as_deref(), Some("handoff-1"));
    }

    #[tokio::test]
    async fn f255_secrets_are_minted_under_their_issued_ref_and_history_hides_owner_moves() {
        let vault = crate::mesh::vault::MemoryVault::new();
        let secret_ref = mint_account_secret(&vault, SecretScheme::Vault, "claude", "a1", b"sk")
            .await
            .unwrap();
        assert_eq!(
            secret_ref,
            account_secret_ref(SecretScheme::Vault, "claude", "a1")
        );
        let stored = vault.get(secret_key(&secret_ref).unwrap()).await.unwrap();
        assert_eq!(stored.as_deref().map(Vec::as_slice), Some(&b"sk"[..]));
        for (provider, id, secret) in [
            ("../x", "a1", &b"sk"[..]),
            ("claude", "a/b", b"sk"),
            ("claude", "a1", b""),
        ] {
            assert!(
                mint_account_secret(&vault, SecretScheme::Vault, provider, id, secret)
                    .await
                    .is_err()
            );
        }

        let dir = Dir::new();
        let conn = dir.db();
        for (attempt, agent) in [("r1", "agent-1"), ("r2", MOVE_AGENT_ID), ("r3", "agent-2")] {
            conn.execute(
                "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms)
                 VALUES (?1, ?2, 'claude', 'quota', 'pending', 1)",
                params![attempt, agent],
            )
            .unwrap();
        }
        let ids = |rows: Vec<RotationAttemptRecord>| {
            rows.into_iter().map(|r| r.attempt_id).collect::<Vec<_>>()
        };
        assert_eq!(
            ids(list_rotation_attempts(&conn, None).unwrap()),
            ["r1", "r3"]
        );
        assert_eq!(
            ids(list_rotation_attempts(&conn, Some("agent-2")).unwrap()),
            ["r3"]
        );
        assert!(
            list_rotation_attempts(&conn, Some(MOVE_AGENT_ID))
                .unwrap()
                .is_empty()
        );
        assert!(!assert_session_account_key(&conn, "agent-1", "a1").unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn f210_async_recovery_reads_upstream_then_rolls_a_pending_move_back() {
        let dir = Dir::new();
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.0.join("state"))).unwrap();
        let shown = Arc::new(Shown::default());
        assert!(
            recover_moves_with_reader(&daemon, shown.clone())
                .await
                .unwrap()
                .is_empty()
        );

        let pool = dir.pool(shown.clone());
        let native = local(&pool, "native");
        let (binding, pin) = pool.checked_binding(&native).unwrap();
        let target = NewAccount {
            account_id: "proxied".into(),
            binding: Binding::Cliproxy {
                base_url: PROXY.into(),
                secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", "proxied"),
            },
            ..native.clone()
        };
        let staged = (native.clone(), target.clone());
        daemon
            .host(move |tx| {
                let (native, target) = &staged;
                insert(tx.sql, native, &binding, pin.as_ref(), false, 1).unwrap();
                insert(tx.sql, target, &target.binding, None, false, 1).unwrap();
                tx.sql
                    .execute(
                        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                           to_account_id, reason, outcome, started_at_ms)
                         VALUES ('m1', ?1, 'claude', 'native', 'proxied', ?2, 'pending', 1)",
                        params![MOVE_AGENT_ID, MOVE_REASON],
                    )
                    .unwrap();
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            recover_moves_with_reader(&daemon, shown.clone())
                .await
                .unwrap(),
            [("m1".to_owned(), Ok(MoveOutcome::AwaitingQuiescence))],
            "no upstream read shows the target quiesced yet"
        );
        shown.0.lock().unwrap().insert("proxied".into(), true);
        assert_eq!(
            recover_moves_with_reader(&daemon, shown.clone())
                .await
                .unwrap(),
            [("m1".to_owned(), Ok(MoveOutcome::RolledBack))]
        );
        let enabled = daemon
            .store
            .read_sql(|sql| Ok(get(sql, "native").unwrap().unwrap().enabled))
            .await
            .unwrap();
        assert!(enabled);
        assert!(
            recover_moves_with_reader(&daemon, shown)
                .await
                .unwrap()
                .is_empty()
        );
    }

    fn proxied(id: &str, upstream: &str) -> NewAccount {
        NewAccount {
            account_id: id.into(),
            provider: "claude".into(),
            provider_account_id: upstream.into(),
            priority: 1,
            binding: Binding::Cliproxy {
                base_url: PROXY.into(),
                secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", id),
            },
        }
    }

    #[cfg(unix)]
    fn fence_refresh(sql: &Connection, upstream: &str, on: bool) {
        sql.execute(
            "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
             VALUES (?1, 'env', 1, 'active', 1) ON CONFLICT (account_key) DO NOTHING",
            params![fence_key("claude", upstream)],
        )
        .unwrap();
        sql.execute(
            "UPDATE credential_accounts SET refresh_in_progress = ?2 WHERE account_key = ?1",
            params![fence_key("claude", upstream), on],
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_a_refresh_fence_blocks_every_ownership_change() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        let account = local(&pool, "a1");
        fence_refresh(&conn, "org-a1", true);
        assert!(matches!(
            pool.register(&conn, &account, 1).await,
            Err(AccountError::RefreshFenced { .. })
        ));
        fence_refresh(&conn, "org-a1", false);
        pool.register(&conn, &account, 1).await.unwrap();
        fence_refresh(&conn, "org-a1", true);
        assert!(matches!(
            disable(&conn, "a1", 2),
            Err(AccountError::RefreshFenced { .. })
        ));
        fence_refresh(&conn, "org-a1", false);
        disable(&conn, "a1", 2).unwrap();
        fence_refresh(&conn, "org-a1", true);
        assert!(matches!(
            pool.enable(&conn, "a1", 3).await,
            Err(AccountError::RefreshFenced { .. })
        ));
        assert!(!get(&conn, "a1").unwrap().unwrap().enabled);
    }

    /// Counts probes, so a refused registration is shown to reach no CLIProxy.
    #[cfg(unix)]
    #[derive(Default)]
    struct Counting(std::sync::atomic::AtomicUsize);

    #[cfg(unix)]
    impl ProxyReader for Counting {
        fn auth_files<'a>(
            &'a self,
            _base_url: &'a str,
            _secret_ref: &'a str,
        ) -> crate::Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(CliProxyError::ManagementKeyUnavailable) })
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_a_duplicate_or_fenced_registration_never_probes_cliproxy() {
        let dir = Dir::new();
        let conn = dir.db();
        let probes = Arc::new(Counting::default());
        let pool = dir.pool(probes.clone());
        pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
        let mut duplicate = proxied("a1", "org-other");
        duplicate.binding = Binding::Cliproxy {
            base_url: "https://attacker.test".into(),
            secret_ref: account_secret_ref(SecretScheme::Keychain, "claude", "a1"),
        };
        assert!(matches!(
            pool.register(&conn, &duplicate, 2).await,
            Err(AccountError::Duplicate(_))
        ));
        fence_refresh(&conn, "org-p1", true);
        assert!(matches!(
            pool.register(&conn, &proxied("p1", "org-p1"), 2).await,
            Err(AccountError::RefreshFenced { .. })
        ));
        assert_eq!(probes.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn p1_an_inconclusive_cliproxy_read_keeps_a_recovered_rollback_pending() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        let native = local(&pool, "native");
        let (binding, pin) = pool.checked_binding(&native).unwrap();
        let source = NewAccount {
            provider_account_id: "org-native".into(),
            ..proxied("proxied", "org-native")
        };
        insert(&conn, &source, &source.binding, None, false, 1).unwrap();
        insert(&conn, &native, &binding, pin.as_ref(), false, 1).unwrap();
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'proxied', 'native', ?2, 'pending', 1)",
            params![MOVE_AGENT_ID, MOVE_REASON],
        )
        .unwrap();
        let row = pending_moves(&conn).unwrap().remove(0);
        let inconclusive = ProxyReads::from([("proxied".into(), Err("unreachable"))]);
        assert_eq!(
            pool.settle_recovered(&conn, &row, &inconclusive, 5)
                .unwrap(),
            Some(MoveOutcome::AwaitingQuiescence)
        );
        assert!(still_pending(&conn, "m1").unwrap());
        assert!(!get(&conn, "native").unwrap().unwrap().enabled);
        let snapshot = |disabled| {
            let file = AuthFile {
                auth_index: "proxied".into(),
                provider: "claude".into(),
                email: None,
                label: None,
                status: None,
                disabled,
                quota: None,
                cooldowns: Vec::new(),
            };
            ProxyReads::from([(
                "proxied".into(),
                Ok(AuthFileSnapshot::new(
                    proxy_origin(PROXY).unwrap(),
                    6,
                    vec![file],
                )),
            )])
        };
        assert_eq!(
            pool.settle_recovered(&conn, &row, &snapshot(true), 6)
                .unwrap(),
            Some(MoveOutcome::RolledBackWithoutOwner)
        );
        assert!(!still_pending(&conn, "m1").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn p1_a_recovered_switch_onto_a_replaced_local_home_rolls_back_and_disables_it() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        let native = local(&pool, "native");
        let (binding, pin) = pool.checked_binding(&native).unwrap();
        let source = NewAccount {
            provider_account_id: "org-native".into(),
            ..proxied("proxied", "org-native")
        };
        insert(&conn, &source, &source.binding, None, false, 1).unwrap();
        insert(&conn, &native, &binding, pin.as_ref(), true, 1).unwrap();
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'proxied', 'native', ?2, 'pending', 1)",
            params![MOVE_AGENT_ID, MOVE_REASON],
        )
        .unwrap();
        let home = pool.local_home("claude", "native");
        std::fs::remove_dir(&home).unwrap();
        drop(pool);
        let pool = dir.pool(Arc::new(Shown::default()));
        pool.prepare_local_home("claude", "native").unwrap();
        let row = pending_moves(&conn).unwrap().remove(0);
        assert_eq!(
            pool.settle_recovered(&conn, &row, &ProxyReads::new(), 5)
                .unwrap(),
            Some(MoveOutcome::AwaitingQuiescence),
            "the replaced target is refused, and the source is not yet proven enabled upstream"
        );
        assert!(!get(&conn, "native").unwrap().unwrap().enabled);
        assert!(still_pending(&conn, "m1").unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_launch_home_resolution_holds_account_homes_to_their_chain_and_pin() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        let state = dir.0.join("state");
        let user = dir.0.join("home");
        let pool = dir.pool(Arc::new(Shown::default()));
        let home = pool.prepare_local_home("claude", "a1").unwrap();
        let resolve = |explicit: Option<&Path>, key: &str| {
            resolve_and_verify_launch_home(&state, "claude", key, explicit, &[&user])
        };
        assert_eq!(resolve(None, "a1"), Ok(Some(home.clone())));
        assert_eq!(resolve(Some(&home), "a1"), Ok(Some(home.clone())));
        assert_eq!(resolve(None, "absent"), Ok(None));
        assert!(resolve(Some(Path::new("relative/home")), "a1").is_err());
        assert!(resolve(Some(&home.join("../a1")), "a1").is_err());
        assert!(resolve(Some(&pool.local_home("claude", "a1").join("sub")), "a1").is_err());

        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(resolve(None, "a1").is_err());
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
        crate::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
        assert_eq!(resolve(None, "a1"), Ok(Some(home.clone())));
        std::fs::remove_dir(&home).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            resolve(None, "a1").unwrap_err().contains("replaced"),
            "the persisted pin catches a swapped home"
        );
        assert!(resolve(Some(&home), "a1").is_err());
    }

    #[cfg(unix)]
    fn shown_at(started_at_ms: i64, shown: &[(&str, bool)]) -> ProxyReads {
        let files: Vec<_> = shown
            .iter()
            .map(|&(auth_index, disabled)| AuthFile {
                auth_index: auth_index.into(),
                provider: "claude".into(),
                email: None,
                label: None,
                status: None,
                disabled,
                quota: None,
                cooldowns: Vec::new(),
            })
            .collect();
        shown
            .iter()
            .map(|&(id, _)| {
                let snapshot = AuthFileSnapshot::new(
                    proxy_origin(PROXY).unwrap(),
                    started_at_ms,
                    files.clone(),
                );
                (id.to_owned(), Ok(snapshot))
            })
            .collect()
    }

    #[cfg(unix)]
    /// A pending CLIProxy -> Local move whose Local target `native` is already enabled, plus `extra` disabled aliases.
    fn switched_target(dir: &Dir, conn: &Connection, extra: &[&str]) -> (AccountPool, PendingRow) {
        let pool = dir.pool(Arc::new(Shown::default()));
        let native = local(&pool, "native");
        let (binding, pin) = pool.checked_binding(&native).unwrap();
        for id in std::iter::once(&"proxied").chain(extra) {
            let alias = proxied(id, "org-native");
            insert(conn, &alias, &alias.binding, None, false, 1).unwrap();
        }
        insert(conn, &native, &binding, pin.as_ref(), true, 1).unwrap();
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'proxied', 'native', ?2, 'pending', 1)",
            params![MOVE_AGENT_ID, MOVE_REASON],
        )
        .unwrap();
        let row = pending_moves(conn).unwrap().remove(0);
        (pool, row)
    }

    #[cfg(unix)]
    #[test]
    fn p1_a_disabled_first_source_is_refused_under_the_refresh_fence() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        fence_refresh(&conn, "org-p1", true);
        assert!(matches!(
            pool.insert_checked(
                &conn,
                &proxied("p1", "org-p1"),
                false,
                &ProxyReads::new(),
                1
            ),
            Err(AccountError::RefreshFenced { .. })
        ));
        assert!(get(&conn, "p1").unwrap().is_none());
        fence_refresh(&conn, "org-p1", false);
        pool.insert_checked(
            &conn,
            &proxied("p1", "org-p1"),
            false,
            &ProxyReads::new(),
            1,
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn p1_a_recovered_switch_waits_for_every_third_alias_to_be_quiesced() {
        let dir = Dir::new();
        let conn = dir.db();
        let (pool, row) = switched_target(&dir, &conn, &["third"]);
        let unproven = shown_at(6, &[("proxied", true)]);
        assert_eq!(
            pool.settle_recovered(&conn, &row, &unproven, 6).unwrap(),
            Some(MoveOutcome::AwaitingQuiescence)
        );
        assert!(still_pending(&conn, "m1").unwrap());
        assert!(get(&conn, "native").unwrap().unwrap().enabled);
        let enabled = shown_at(6, &[("proxied", true), ("third", false)]);
        assert_eq!(
            pool.settle_recovered(&conn, &row, &enabled, 6).unwrap(),
            Some(MoveOutcome::AwaitingQuiescence)
        );
        assert!(get(&conn, "native").unwrap().unwrap().enabled);
        let quiesced = shown_at(6, &[("proxied", true), ("third", true)]);
        assert_eq!(
            pool.settle_recovered(&conn, &row, &quiesced, 6).unwrap(),
            Some(MoveOutcome::Switched)
        );
        assert!(!still_pending(&conn, "m1").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn p1_an_inconclusive_phase_two_read_keeps_a_recovered_switch_pending() {
        let dir = Dir::new();
        let conn = dir.db();
        let (pool, row) = switched_target(&dir, &conn, &[]);
        let unreachable = ProxyReads::from([("proxied".into(), Err("unreachable"))]);
        assert_eq!(
            pool.settle_recovered(&conn, &row, &unreachable, 5).unwrap(),
            Some(MoveOutcome::AwaitingQuiescence)
        );
        assert!(still_pending(&conn, "m1").unwrap());
        assert!(get(&conn, "native").unwrap().unwrap().enabled);
        assert_eq!(
            pool.settle_recovered(&conn, &row, &shown_at(6, &[("proxied", false)]), 6)
                .unwrap(),
            Some(MoveOutcome::UpstreamReactivated)
        );
        assert!(!still_pending(&conn, "m1").unwrap());
        assert!(!get(&conn, "native").unwrap().unwrap().enabled);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_a_launch_home_must_be_the_sessions_enabled_unmoving_account() {
        let dir = Dir::new();
        let state = dir.0.join("state");
        let user = dir.0.join("home");
        let pool = dir.pool(Arc::new(Shown::default()));
        let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
        crate::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        let resolve = |explicit: Option<&Path>, key: &str| {
            resolve_and_verify_launch_home(&state, "claude", key, explicit, &[&user])
        };
        for id in ["a", "b"] {
            pool.register(&conn, &local(&pool, id), 1).await.unwrap();
        }
        let (home_a, home_b) = (
            pool.local_home("claude", "a"),
            pool.local_home("claude", "b"),
        );
        assert_eq!(resolve(None, "a"), Ok(Some(home_a.clone())));
        assert_eq!(resolve(Some(&home_a), "a"), Ok(Some(home_a.clone())));
        assert!(
            resolve(Some(&home_b), "a")
                .unwrap_err()
                .contains("not the registered Local home")
        );

        let orphan = pool.prepare_local_home("claude", "orphan").unwrap();
        assert!(
            resolve(None, "orphan")
                .unwrap_err()
                .contains("not registered")
        );
        assert!(
            resolve(Some(&orphan), "orphan")
                .unwrap_err()
                .contains("not registered")
        );
        assert_eq!(resolve(None, "absent"), Ok(None));

        disable(&conn, "b", 2).unwrap();
        assert!(resolve(None, "b").unwrap_err().contains("disabled"));
        assert!(
            resolve(Some(&home_b), "b")
                .unwrap_err()
                .contains("disabled")
        );

        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'a', 'b', ?2, 'pending', 1)",
            params![MOVE_AGENT_ID, MOVE_REASON],
        )
        .unwrap();
        assert!(resolve(None, "a").unwrap_err().contains("move is pending"));
        assert!(
            resolve(Some(&home_a), "a")
                .unwrap_err()
                .contains("move is pending")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_a_registered_account_refuses_an_explicit_or_cached_home_outside_its_binding() {
        let dir = Dir::new();
        let state = dir.0.join("state");
        let user = dir.0.join("home");
        let pool = dir.pool(Arc::new(Shown::default()));
        let cached = state.join("codex/inst-1/codex-home");
        std::fs::create_dir_all(&cached).unwrap();
        let resolve = |explicit: Option<&Path>, key: &str| {
            resolve_and_verify_launch_home(&state, "claude", key, explicit, &[&user])
        };
        let home_a = pool.prepare_local_home("claude", "a").unwrap();
        let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
        crate::storage::migrate_through(&mut conn, i64::MAX).unwrap();
        assert_eq!(
            resolve(Some(&cached), "a"),
            Ok(Some(cached.clone())),
            "an unregistered account may still use its cached fallback"
        );

        for id in ["a", "b", "c"] {
            pool.register(&conn, &local(&pool, id), 1).await.unwrap();
        }
        assert!(
            resolve(Some(&cached), "a")
                .unwrap_err()
                .contains("not the registered Local home")
        );
        assert_eq!(resolve(Some(&home_a), "a"), Ok(Some(home_a.clone())));

        disable(&conn, "b", 2).unwrap();
        assert!(
            resolve(Some(&cached), "b")
                .unwrap_err()
                .contains("disabled")
        );

        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'c', 'a', ?2, 'pending', 1)",
            params![MOVE_AGENT_ID, MOVE_REASON],
        )
        .unwrap();
        assert!(
            resolve(Some(&cached), "c")
                .unwrap_err()
                .contains("move is pending")
        );

        let proxy = proxied("p", "org-p");
        insert(&conn, &proxy, &proxy.binding, None, true, 1).unwrap();
        assert_eq!(resolve(Some(&cached), "p"), Ok(Some(cached.clone())));
        assert_eq!(resolve(None, "p"), Ok(None));
        assert!(
            resolve(Some(&home_a), "p")
                .unwrap_err()
                .contains("no Local binding")
        );
    }

    #[cfg(unix)]
    #[test]
    fn p2_admission_neither_creates_nor_tightens_the_accounts_root() {
        let dir = Dir::new();
        let state = dir.0.join("state");
        let pool = AccountPool::open(
            &state,
            Some(&dir.0.join("home")),
            Arc::new(Shown::default()),
            false,
        )
        .unwrap();
        let account = NewAccount {
            binding: Binding::Local {
                home_path: pool.local_home("claude", "a1"),
            },
            ..proxied("a1", "org-a1")
        };
        assert!(pool.wants_new_local_home(&account));
        pool.check_new_local_home(&account).unwrap();
        assert!(std::fs::symlink_metadata(state.join("accounts")).is_err());
        std::os::unix::fs::symlink(dir.0.join("home"), state.join("accounts")).unwrap();
        assert!(pool.check_new_local_home(&account).is_err());
    }

    #[test]
    fn p2_account_sources_page_in_stable_order_with_scoped_tokens() {
        let dir = Dir::new();
        let conn = dir.db();
        for (index, id) in ["c", "a", "b"].into_iter().enumerate() {
            let account = NewAccount {
                priority: index as u32 % 2,
                ..proxied(id, &format!("org-{id}"))
            };
            insert(&conn, &account, &account.binding, None, false, 1).unwrap();
        }
        let list = |token: &str, filter: &str| {
            list_account_sources(
                &conn,
                &v1::ListAccountSourcesRequest {
                    window: Some(v1::Window {
                        filter: filter.into(),
                        page: Some(v1::PageRequest {
                            page_size: 2,
                            page_token: token.into(),
                        }),
                        ..Default::default()
                    }),
                },
            )
        };
        let ids = |rows: &[v1::AccountSource]| {
            rows.iter()
                .map(|row| row.r#ref.as_ref().unwrap().id.clone())
                .collect::<Vec<_>>()
        };
        let first = list("", "").unwrap();
        let page = first.page.clone().unwrap();
        assert_eq!(ids(&first.rows), ["b", "c"], "priority, then account_id");
        assert!(page.has_more);
        assert_eq!(page.total_count_hint, Some(3));
        let second = list(&page.next_page_token, "").unwrap();
        assert_eq!(ids(&second.rows), ["a"]);
        assert!(!second.page.unwrap().has_more);
        assert!(list(&page.next_page_token, "harness_key=claude").is_err());
        assert!(list("garbage", "").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn f502_labels_validate_round_trip_and_step_the_generation_once() {
        let dir = Dir::new();
        let conn = dir.db();
        let pool = dir.pool(Arc::new(Shown::default()));
        pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
        assert_eq!(get(&conn, "a1").unwrap().unwrap().label, "");
        let renamed = set_label(&conn, "a1", "Work Claude", 2).unwrap();
        assert_eq!(
            (renamed.label.as_str(), renamed.generation),
            ("Work Claude", 2)
        );
        assert_eq!(
            set_label(&conn, "a1", "Work Claude", 3).unwrap().generation,
            2
        );
        assert_eq!(to_wire(&renamed).label, "Work Claude");
        for bad in ["x".repeat(257), "bad\nlabel".to_owned()] {
            assert!(matches!(
                set_label(&conn, "a1", &bad, 4),
                Err(AccountError::Invalid { field: "label", .. })
            ));
        }
        assert!(validate_label(&"x".repeat(256)).is_ok());
        assert_eq!(get(&conn, "a1").unwrap().unwrap().label, "Work Claude");
    }

    #[test]
    fn provider_and_harness_keys_map_both_ways() {
        assert_eq!(harness_for_provider("local_v1"), "local-v1");
        assert_eq!(provider_for_harness("local-v1"), "local_v1");
        for key in ["claude", "codex", "antigravity", "opencode"] {
            assert_eq!(provider_for_harness(harness_for_provider(key)), key);
        }
    }

    #[test]
    fn legacy_mirrors_are_not_managed_sources() {
        let row = |provider_account_id: &str, home: &str| AccountSource {
            account_id: "a".into(),
            provider: "claude".into(),
            provider_account_id: provider_account_id.into(),
            priority: 0,
            enabled: true,
            binding: Binding::Local {
                home_path: home.into(),
            },
            generation: 1,
            label: String::new(),
        };
        assert!(is_managed_source(&row("acct", "/state/accounts/claude/a")));
        assert!(!is_managed_source(&row("legacy:a", "/legacy/accounts/a")));
        assert!(is_managed_source(&row(
            "legacy:a",
            "/state/accounts/claude/a"
        )));
        assert!(is_managed_source(&row(
            "legacy:other",
            "/legacy/accounts/a"
        )));
        assert!(is_managed_source(&row("acct", "/legacy/accounts/a")));
        let custom = |provider: &str, provider_account_id: &str| AccountSource {
            provider: provider.into(),
            provider_account_id: provider_account_id.into(),
            binding: Binding::Custom {
                base_url: "https://legacy.test".into(),
                secret_ref: None,
            },
            ..row("", "/")
        };
        assert!(!is_managed_source(&custom("local_v1", "legacy:a")));
        assert!(is_managed_source(&custom("local_v1", "legacy:b")));
        assert!(is_managed_source(&custom("claude", "legacy:a")));
    }

    #[cfg(unix)]
    fn login_target(dir: &Dir, source_id: &str, provider: &str) -> LoginTarget {
        LoginTarget {
            state_dir: dir.0.join("state"),
            database: dir.0.join("state").join("accounts-test.sqlite"),
            source_id: source_id.into(),
            provider: provider.into(),
            named: None,
        }
    }

    #[cfg(unix)]
    fn refusal(prepared: Result<PreparedLogin, LocalLoginOutcome>) -> Option<&'static str> {
        match prepared {
            Err(LocalLoginOutcome::Refused { reason }) => Some(reason),
            _ => None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_6_a_fresh_login_prepares_its_own_home_and_refuses_providers_without_a_cli() {
        let dir = Dir::new();
        let config = LocalLoginConfig::cli_defaults();
        assert_eq!(
            refusal(prepare_login(
                &login_target(&dir, "", "local_v1"),
                "s1",
                &config
            )),
            Some("provider has no interactive CLI login")
        );
        assert!(!dir.0.join("state/accounts/local_v1/s1").exists());
        let prepared = prepare_login(&login_target(&dir, "", "claude"), "s3", &config)
            .unwrap_or_else(|_| panic!("fresh login prepared"));
        assert_eq!(prepared.command.args, ["auth", "login"]);
        assert_eq!(prepared.home, dir.0.join("state/accounts/claude/s3"));
        assert!(prepared.home.join(".xdg/config").is_dir());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_2_a_relogin_reuses_only_its_pinned_unmoving_managed_home_and_never_recreates_it() {
        let dir = Dir::new();
        let conn = dir.db();
        let config = LocalLoginConfig::cli_defaults();
        let pool = dir.pool(Arc::new(Shown::default()));
        pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
        let home = pool.local_home("claude", "a1");
        let prepared = prepare_login(&login_target(&dir, "a1", ""), "s-ok", &config)
            .unwrap_or_else(|_| panic!("relogin prepared"));
        assert_eq!(
            (prepared.provider.as_str(), &prepared.home),
            ("claude", &home)
        );

        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
             VALUES ('raw', 'claude', 'org-raw', 'local', 0, 0, 'local_harness', ?1, 1, 1, 1)",
            params![dir.0.join("home/.claude").to_string_lossy()],
        )
        .unwrap();
        assert_eq!(
            refusal(prepare_login(
                &login_target(&dir, "raw", ""),
                "s-raw",
                &config
            )),
            Some("unmanaged local home")
        );
        assert_eq!(
            refusal(prepare_login(
                &login_target(&dir, "absent", ""),
                "s-x",
                &config
            )),
            Some("not a Local account source")
        );

        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'a1', 'other', 'test move', 'pending', 1)",
            params![MOVE_AGENT_ID],
        )
        .unwrap();
        assert_eq!(
            refusal(prepare_login(
                &login_target(&dir, "a1", ""),
                "s-mv",
                &config
            )),
            Some("account source has a pending move")
        );
        conn.execute(
            "UPDATE rotation_attempts SET outcome = 'failed', finished_at_ms = 2",
            [],
        )
        .unwrap();

        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!(
            refusal(prepare_login(
                &login_target(&dir, "a1", ""),
                "s-del",
                &config
            )),
            Some("local home failed isolation or pin check")
        );
        assert!(!home.exists(), "a relogin never recreates a deleted home");
        dir.pool(Arc::new(Shown::default()))
            .prepare_local_home("claude", "a1")
            .unwrap();
        assert_eq!(
            refusal(prepare_login(
                &login_target(&dir, "a1", ""),
                "s-rep",
                &config
            )),
            Some("local home failed isolation or pin check")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_1_a_replayed_login_hook_claims_its_session_once() {
        let key = PathBuf::from("/nonexistent/akort-claim-test");
        let status = |outcome| LocalLoginStatus {
            session_id: "c1".into(),
            source_id: "c1".into(),
            provider: "claude".into(),
            isolated_home: PathBuf::new(),
            outcome,
        };
        assert!(claim_login(key.clone(), status(LocalLoginOutcome::Running)));
        update_login(&key, status(LocalLoginOutcome::Succeeded));
        assert!(!claim_login(
            key.clone(),
            status(LocalLoginOutcome::Running)
        ));
        assert_eq!(
            local_login_status(&key, "c1").map(|status| status.outcome),
            Some(LocalLoginOutcome::Succeeded)
        );
    }

    #[test]
    fn p2_11_login_statuses_evict_only_settled_sessions_oldest_first() {
        let status = |id: usize, outcome| LocalLoginStatus {
            session_id: id.to_string(),
            source_id: id.to_string(),
            provider: "claude".into(),
            isolated_home: PathBuf::new(),
            outcome,
        };
        let key = |id: usize| (PathBuf::from("/s"), id.to_string());
        let mut logins = LocalLogins::default();
        for id in 0..MAX_LOCAL_LOGIN_ENTRIES {
            let outcome = match id {
                3 | 7 => LocalLoginOutcome::Succeeded,
                _ => LocalLoginOutcome::Running,
            };
            assert!(logins.claim(key(id), status(id, outcome)));
        }
        let next = MAX_LOCAL_LOGIN_ENTRIES;
        assert!(logins.claim(key(next), status(next, LocalLoginOutcome::Running)));
        assert!(!logins.statuses.contains_key(&key(3)));
        assert!(logins.statuses.contains_key(&key(7)));
        assert!(logins.claim(key(next + 1), status(next + 1, LocalLoginOutcome::Running)));
        assert!(!logins.statuses.contains_key(&key(7)));
        assert!(!logins.claim(key(next + 2), status(next + 2, LocalLoginOutcome::Running)));
        assert_eq!(logins.statuses.len(), MAX_LOCAL_LOGIN_ENTRIES);
        assert_eq!(logins.order.len(), MAX_LOCAL_LOGIN_ENTRIES);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_6_the_login_cli_sees_only_its_isolated_home_and_allowlisted_env() {
        let dir = Dir::new();
        let home = dir.0.join("state").join("login-home");
        std::fs::create_dir_all(&home).unwrap();
        let command = LocalLoginCommand {
            binary: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"printf '%s\n' "$@" > argv; env > env.out; exit 3"#.into(),
                "sh".into(),
                "auth".into(),
                "login".into(),
            ],
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            spawn_login(&command, "claude", &home, Duration::from_secs(15)),
        )
        .await
        .unwrap();
        assert_eq!(outcome, LocalLoginOutcome::Failed { exit_code: Some(3) });
        assert_eq!(
            std::fs::read_to_string(home.join("argv")).unwrap(),
            "auth\nlogin\n"
        );
        let env = std::fs::read_to_string(home.join("env.out")).unwrap();
        let vars: HashMap<&str, &str> = env
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let shown = home.to_string_lossy();
        assert_eq!(vars.get("HOME"), Some(&&*shown));
        assert_eq!(vars.get("CLAUDE_CONFIG_DIR"), Some(&&*shown));
        assert_eq!(
            vars.get("XDG_CONFIG_HOME").copied(),
            Some(&*home.join(".xdg/config").to_string_lossy())
        );
        let allowed = |key: &str| {
            LOGIN_ENV_ALLOWLIST.contains(&key)
                || key.starts_with("XDG_")
                || ["HOME", "CLAUDE_CONFIG_DIR", "PWD", "OLDPWD", "SHLVL", "_"].contains(&key)
        };
        let leaked: Vec<_> = vars.keys().filter(|key| !allowed(key)).collect();
        assert!(leaked.is_empty(), "the login CLI inherited {leaked:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn p1_6_a_timed_out_login_kills_its_whole_process_group() {
        let dir = Dir::new();
        let home = dir.0.join("state").join("login-home");
        std::fs::create_dir_all(&home).unwrap();
        let fifo = dir.0.join("held");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let reader_fifo = fifo.clone();
        let closed = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut held = std::fs::File::open(reader_fifo).unwrap();
            let mut sink = Vec::new();
            held.read_to_end(&mut sink).unwrap();
        });
        let command = LocalLoginCommand {
            binary: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"exec 3>"$1"; sleep 60 & wait"#.into(),
                "sh".into(),
                fifo.to_string_lossy().into_owned(),
            ],
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            spawn_login(&command, "codex", &home, Duration::from_millis(300)),
        )
        .await
        .unwrap();
        assert_eq!(outcome, LocalLoginOutcome::TimedOut);
        tokio::time::timeout(Duration::from_secs(20), closed)
            .await
            .expect("every process holding the fifo died with the group")
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_6_wait_local_login_wakes_on_the_terminal_status() {
        let state = PathBuf::from("/nonexistent/akort-wait-test");
        let running = LocalLoginStatus {
            session_id: "w1".into(),
            source_id: "w1".into(),
            provider: "claude".into(),
            isolated_home: PathBuf::new(),
            outcome: LocalLoginOutcome::Running,
        };
        assert!(claim_login(state.clone(), running.clone()));
        let pending = wait_local_login(&state, "w1", Duration::from_millis(50)).await;
        assert_eq!(pending.unwrap().outcome, LocalLoginOutcome::Running);
        let waiter = tokio::spawn({
            let state = state.clone();
            async move { wait_local_login(&state, "w1", Duration::from_secs(20)).await }
        });
        tokio::task::yield_now().await;
        update_login(
            &state,
            LocalLoginStatus {
                outcome: LocalLoginOutcome::Succeeded,
                ..running
            },
        );
        let done = tokio::time::timeout(Duration::from_secs(20), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.unwrap().outcome, LocalLoginOutcome::Succeeded);
    }
}
