use super::*;

#[derive(Debug, Clone)]
pub struct LocalLoginConfig {
    pub commands: BTreeMap<String, LocalLoginCommand>,
    pub timeout: Duration,
}

impl LocalLoginConfig {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalLoginOutcome {
    Running,
    Succeeded,
    Failed { exit_code: Option<i32> },
    TimedOut,
    SpawnFailed,
    Refused { reason: Cow<'static, str> },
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
pub(super) const MAX_LOCAL_LOGIN_ENTRIES: usize = 256;

type LoginKey = (PathBuf, String);

#[derive(Default)]
#[doc(hidden)]
pub struct LocalLogins {
    configs: HashMap<PathBuf, LocalLoginConfig>,
    #[doc(hidden)]
    pub statuses: HashMap<LoginKey, LocalLoginStatus>,
    pub(super) order: VecDeque<LoginKey>,
    /// By state dir and provider: how many sign-ins were ever claimed, and whose the last one is.
    claims: HashMap<(PathBuf, String), (u64, Option<String>)>,
}

/// The sign-ins of one provider so far; while `claimed` stays and none is running, no sign-in has written a login.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct ProviderSignIns {
    pub claimed: u64,
    pub running: bool,
    /// The account of a running one, else of the last one; `None` for a sign-in that names no account.
    pub account: Option<String>,
}

impl LocalLogins {
    /// Claims a new session once; a replayed one, or one past a cap held only by running sessions, is not claimed.
    pub(super) fn claim(&mut self, key: LoginKey, status: LocalLoginStatus) -> bool {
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
        let claim = (key.0.clone(), status.provider.clone());
        let (claimed, last) = self.claims.entry(claim).or_default();
        *claimed += 1;
        *last = signing_in_account(&status);
        self.order.push_back(key.clone());
        self.statuses.insert(key, status);
        true
    }

    /// A sign-in claimed without a provider may be of any, so it counts for each.
    pub(super) fn of_provider(&self, state_dir: &Path, provider: &str) -> ProviderSignIns {
        let mut found = ProviderSignIns::default();
        for of in ["", provider] {
            let key = (state_dir.to_path_buf(), of.to_owned());
            if let Some((claimed, last)) = self.claims.get(&key) {
                found.claimed += claimed;
                found.account = last.clone().or(found.account);
            }
        }
        let running = self.statuses.iter().find(|((dir, _), status)| {
            dir == state_dir
                && status.outcome == LocalLoginOutcome::Running
                && (status.provider.is_empty() || status.provider == provider)
        });
        if let Some((_, status)) = running {
            found.running = true;
            found.account = signing_in_account(status);
        }
        found
    }
}

/// A sign-in that names no account stands under its session id.
fn signing_in_account(status: &LocalLoginStatus) -> Option<String> {
    (status.source_id != status.session_id).then(|| status.source_id.clone())
}

#[doc(hidden)]
pub fn local_logins() -> &'static (parking_lot::Mutex<LocalLogins>, tokio::sync::Notify) {
    static LOGINS: std::sync::OnceLock<(parking_lot::Mutex<LocalLogins>, tokio::sync::Notify)> =
        std::sync::OnceLock::new();
    LOGINS.get_or_init(Default::default)
}

/// Whether a login that is still running owns `account_id`. `state_dir` is canonical.
#[doc(hidden)]
pub fn login_pending(state_dir: &Path, account_id: &str) -> bool {
    local_logins()
        .0
        .lock()
        .statuses
        .iter()
        .any(|((dir, _), status)| {
            dir == state_dir
                && status.outcome == LocalLoginOutcome::Running
                && status.source_id.eq_ignore_ascii_case(account_id)
        })
}

/// Exact on the writer thread, which claims each sign-in right after the commit of its launch. `state_dir` is canonical.
#[doc(hidden)]
pub fn provider_sign_ins(state_dir: &Path, provider: &str) -> ProviderSignIns {
    local_logins().0.lock().of_provider(state_dir, provider)
}

/// Overrides the login CLIs of the daemon at `state_dir`; without one, each provider's own browser login applies.
pub fn set_local_login_config(state_dir: &Path, config: LocalLoginConfig) {
    let key = cache_dir_key(state_dir);
    local_logins().0.lock().configs.insert(key, config);
}

pub fn clear_local_login_config(state_dir: &Path) {
    let key = cache_dir_key(state_dir);
    local_logins().0.lock().configs.remove(&key);
}

/// The override set for the daemon at `dir_key`, if any.
#[doc(hidden)]
pub fn login_config(dir_key: &Path) -> Option<LocalLoginConfig> {
    local_logins().0.lock().configs.get(dir_key).cloned()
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
#[doc(hidden)]
pub fn claim_login(dir_key: PathBuf, status: LocalLoginStatus) -> bool {
    let (logins, notify) = local_logins();
    let key = (dir_key, status.session_id.clone());
    let claimed = logins.lock().claim(key, status);
    if claimed {
        notify.notify_waiters();
    }
    claimed
}

/// Ends a claimed session, keeping what it already recorded.
#[doc(hidden)]
pub fn end_login(dir_key: &Path, session_id: &str, outcome: LocalLoginOutcome) {
    let (logins, notify) = local_logins();
    let key = (dir_key.to_path_buf(), session_id.to_owned());
    if let Some(slot) = logins.lock().statuses.get_mut(&key) {
        slot.outcome = outcome;
    }
    notify.notify_waiters();
}

/// Advances a claimed session; an unclaimed one is ignored.
#[doc(hidden)]
pub fn update_login(dir_key: &Path, status: LocalLoginStatus) {
    let (logins, notify) = local_logins();
    let key = (dir_key.to_path_buf(), status.session_id.clone());
    if let Some(slot) = logins.lock().statuses.get_mut(&key) {
        *slot = status;
    }
    notify.notify_waiters();
}

#[doc(hidden)]
pub fn open_login_database(database: &Path) -> rusqlite::Result<Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let sql = Connection::open_with_flags(database, flags)?;
    sql.busy_timeout(Duration::from_secs(5))?;
    Ok(sql)
}

fn lookup_failed(error: &dyn std::fmt::Display) -> LocalLoginOutcome {
    tracing::warn!(%error, "local relogin lookup failed");
    LocalLoginOutcome::Refused {
        reason: "relogin lookup failed".into(),
    }
}

/// The relogin's Local source, read on its own read-only connection; a source under a pending move is refused.
#[doc(hidden)]
pub fn relogin_source(
    database: &Path,
    source_id: &str,
) -> Result<(AccountSource, Connection), LocalLoginOutcome> {
    let sql = open_login_database(database).map_err(|e| lookup_failed(&e))?;
    relogin_row(&sql, source_id).map(|row| (row, sql))
}

/// The Local source a relogin may write into now.
#[doc(hidden)]
pub fn relogin_row(sql: &Connection, source_id: &str) -> Result<AccountSource, LocalLoginOutcome> {
    let row = match get(sql, source_id) {
        Ok(Some(row)) if matches!(row.binding, Binding::Local { .. }) => row,
        Err(error @ AccountError::Sql(_)) => return Err(lookup_failed(&error)),
        Ok(_) | Err(_) => {
            return Err(LocalLoginOutcome::Refused {
                reason: "not a Local account source".into(),
            });
        }
    };
    let fenced = ensure_not_moving(sql, &row)
        .and_then(|()| ensure_no_pending_move(sql, &row.provider, &row.provider_account_id));
    match fenced {
        Ok(()) => Ok(row),
        Err(AccountError::MoveInProgress { .. }) => Err(LocalLoginOutcome::Refused {
            reason: "account source has a pending move".into(),
        }),
        Err(error) => Err(lookup_failed(&error)),
    }
}

/// A relogin reuses only the source's own managed home, still the one its F292 pin recorded.
#[doc(hidden)]
pub fn relogin_home(
    pool: &AccountPool,
    sql: &Connection,
    row: &AccountSource,
) -> Result<PathBuf, LocalLoginOutcome> {
    if !matches!(&row.binding, Binding::Local { home_path }
        if *home_path == pool.local_home(&row.provider, &row.account_id))
    {
        return Err(LocalLoginOutcome::Refused {
            reason: "unmanaged local home".into(),
        });
    }
    pool.verify_local_home(sql, &row.account_id)
        .ok()
        .filter(|home| verify_isolated_cli_home(home, &[]).is_ok())
        .ok_or(LocalLoginOutcome::Refused {
            reason: "local home failed isolation or pin check".into(),
        })
}

/// Where every account home lives, as `ListAccountSources` reports it.
#[doc(hidden)]
pub fn accounts_root(state_dir: &Path) -> Option<String> {
    let root = cache_dir_key(state_dir).join("accounts");
    let shown = root.to_str().map(str::to_owned);
    if shown.is_none() {
        tracing::warn!(root = %root.display(), "the accounts folder is not UTF-8, so clients cannot show it");
    }
    shown
}
