use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_kernel::login_files::LoginStyle;
use akort_daemon_mission::mission::blockers::AccountReach;
use akort_daemon_routing::routing::login_store::{
    LoginSnapshot, snapshot_home_login, stage_login, write_login,
};
use akort_daemon_routing::routing::provider_port::AccountProviders;
use rusqlite::Connection;

use crate::bound::login_code::{LoginCode, LoginFlow, NO_SIGN_IN_LINK, check_saved};
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::routing::accounts::endpoint::ensure_flag_fits;
use crate::routing::accounts::identity::{
    AdmittedImport, LoginIdentity, UnreadLogin, active_accounts, already_active, find_same_login,
    identify, lock_provider,
};
use crate::routing::accounts::login_process::{
    LoginEnv, LoginTalk, login_command, login_env, make_login_dirs, offers_login_with,
    open_login_url, spawn_login,
};
use crate::routing::accounts::login_receipt::{LoginEnd, LoginReceipt};
use crate::routing::accounts::named_login::{NamedHome, NamedLogin};
use crate::routing::accounts::renewal::{FENCE_LIMIT, Renewed};
use crate::routing::accounts::{
    AccountError, AccountPool, AccountSource, Admitted, AdmittedAccountOp, Binding,
    LocalLoginCommand, LocalLoginConfig, LocalLoginOutcome, LocalLoginStatus, NewAccount,
    NoVaultProxyReader, ProxyReads, account_admission_locks, admit_enabling, as_new, as_source,
    atomic, claim_login, disable, end_login, ensure_insertable, env_user_home, get,
    harness_for_provider, identity, load, local_logins, login_config, login_pending, login_receipt,
    named_login, new_account_from_wire, new_account_from_wire_with_pool, proxy_targets,
    record_cliproxy_snapshot_in_tx, rejection, relogin_home, relogin_source, set_priority,
    source_ref, sync_routable_account_in_tx, update_login, validate_label,
    verify_isolated_cli_home, wire_source, write_label,
};
use crate::routing::cliproxy::{CliProxyLimits, ProxyReader, VaultProxyReader, cache_dir_key};
use crate::storage::{Accepted, Decision, Tx};
use crate::v1;

pub(crate) mod keyless;
pub mod secrets;

const NO_CLI_LOGIN: &str = "provider has no interactive CLI login";

#[doc(hidden)]
pub fn daemon_reader(daemon: &crate::daemon::AkortDaemon) -> Arc<dyn ProxyReader> {
    match daemon
        .mesh()
        .credentials()
        .and_then(|store| store.vault().ok().cloned())
    {
        Some(vault) => Arc::new(VaultProxyReader::new(vault, CliProxyLimits::default())),
        None => Arc::new(NoVaultProxyReader),
    }
}

#[doc(hidden)]
pub fn daemon_pool(
    daemon: &crate::daemon::AkortDaemon,
    reader: Arc<dyn ProxyReader>,
    create_root: bool,
) -> Result<AccountPool, AccountError> {
    AccountPool::open(daemon.state_dir(), daemon.user_home(), reader, create_root)
}

/// A read run on the single writer thread, so it starts only after every earlier command's commit (unlike `read`).
pub(crate) async fn writer_read<R: Send + 'static>(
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
#[doc(hidden)]
pub async fn read<R: Send + 'static>(
    daemon: &crate::daemon::AkortDaemon,
    body: impl FnOnce(&Connection) -> Result<R, AccountError> + Send + 'static,
) -> Result<R, AccountError> {
    let result = daemon
        .store
        .read_sql(move |sql| Ok(body(sql).map_err(|error| error.to_string())))
        .await?;
    result.map_err(|reason| AccountError::Daemon(DaemonError::Invalid(reason)))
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
    let mut account = new_account_from_wire_with_pool(source, true, Some(&pool))?;
    validate_label(&source.label)?;
    ensure_takes_endpoint(&**daemon.account_providers(), &account)?;
    let providers = daemon.account_providers();
    // A keyless account has one fixed id, which replaces a minted one: the lock is taken under it.
    let lock_id = match request.keyless {
        true => providers.keyless(&account.provider),
        false => None,
    }
    .map_or(account.account_id.clone(), |entry| {
        entry.account_id.to_owned()
    });
    let admission = account_admission_locks().lock(&lock_id).await;
    let mut label = source.label.clone();
    let keyless =
        keyless::admit_keyless_add(providers, &pool, request, &mut account, &mut label).await?;
    let import_path = request
        .import_source_path
        .as_deref()
        .filter(|path| !path.is_empty());
    // Staged first: the insert checks below need the identity the login itself proves.
    let import = match import_path {
        Some(path) => {
            let import =
                identity::admit_import(daemon, &pool, &mut account, path, source.enabled).await?;
            Some(Box::new(import))
        }
        None => None,
    };
    let (checked, enabled) = (account.clone(), source.enabled);
    writer_read(daemon, move |sql| ensure_insertable(sql, &checked, enabled)).await?;
    if pool.wants_new_local_home(&account) {
        pool.check_new_local_home(&account)?;
    } else {
        pool.checked_binding(&account)?;
    }
    secrets::ensure_stored_keys(daemon, &account, source.client_key_ref.as_deref()).await?;
    let reads = match source.enabled {
        true => admission_reads(daemon, &pool, &as_source(&account, &account.binding)).await?,
        false => ProxyReads::none(),
    };
    let provider = match source.enabled && import.is_none() && !keyless {
        true => {
            let unread = UnreadLogin::ByStoredKey;
            Some(admit_enabling(daemon, pool.owner_uid(), &account, unread).await?)
        }
        false => None,
    };
    Ok(Admitted::Add {
        pool,
        account,
        label,
        enabled: source.enabled,
        reads,
        import,
        state_dir: daemon.state_dir().to_path_buf(),
        _admission: admission,
        _provider: provider,
    })
}

/// A `Custom` account is an endpoint, so its provider must take one.
fn ensure_takes_endpoint(
    providers: &dyn AccountProviders,
    account: &NewAccount,
) -> Result<(), AccountError> {
    let takes_endpoint = || {
        providers
            .catalog()
            .by_account(&account.provider)
            .and_then(|entry| entry.endpoint.as_ref())
            .is_some_and(|rules| rules.custom)
    };
    if !matches!(account.binding, Binding::Custom { .. }) || takes_endpoint() {
        return Ok(());
    }
    tracing::warn!(
        code = "custom_endpoint_unsupported",
        provider = %account.provider,
        "custom account source refused: its provider takes no endpoint of its own"
    );
    Err(AccountError::Invalid {
        field: "kind",
        reason: format!("{} takes no custom endpoint", account.provider),
    })
}

pub(crate) fn add_account_source(
    tx: &mut Tx,
    request: &v1::AddAccountSourceRequest,
    admitted: AdmittedAccountOp,
) -> Decision {
    let Admitted::Add {
        pool,
        account,
        label,
        enabled,
        reads,
        import,
        state_dir,
        _admission,
        _provider,
    } = admitted.admitted()?
    else {
        return Err(crate::error::invalid());
    };
    let source = wire_source(request.source.as_ref()).map_err(rejection)?;
    if login_pending(pool.state_dir(), &account.account_id) {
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
    ensure_flag_fits(tx, &account.account_id, &account.provider).map_err(rejection)?;
    let before = AccountReach::read(tx, &account.account_id)?;
    let (sql, now_ms) = (tx.sql, tx.now.timestamp_millis());
    let mut created_home = false;
    let mut written = None;
    let row = atomic(sql, || {
        if pool.wants_new_local_home(&account) {
            ensure_insertable(sql, &account, enabled)?;
            (_, created_home) = pool.create_local_home(&account.provider, &account.account_id)?;
        }
        let client_ref = source.client_key_ref.as_deref();
        pool.insert_checked_keyed(sql, &account, client_ref, enabled, &reads, now_ms)?;
        if !label.is_empty() {
            write_label(sql, &account.account_id, &label, false, now_ms)?;
        }
        let row = load(sql, &account.account_id)?;
        if let (Some(import), Binding::Local { home_path }) = (&import, &row.binding) {
            let (state_dir, uid) = (pool.state_dir(), pool.owner_uid());
            written = Some(write_login(state_dir, home_path, uid, &import.login)?);
        }
        Ok(row)
    });
    let undo = move || {
        if let Some(written) = written {
            written.rollback();
        }
        if created_home {
            pool.remove_created_home(&account.provider, &account.account_id);
        }
    };
    let row = match row {
        Ok(row) => row,
        Err(error) => {
            undo();
            return Err(rejection(error));
        }
    };
    tx.on_rollback(undo);
    sync_routable_account_in_tx(tx, &row);
    record_admission_reads(tx, &state_dir, &reads);
    before.retry_if_opened(tx, &row.account_id)?;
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
    secrets::ensure_updatable(daemon, source, &wanted, &current).await?;
    let pool = daemon_pool(daemon, daemon_reader(daemon), false)?;
    let enables = source.enabled && !current.enabled;
    let reads = match enables {
        true => admission_reads(daemon, &pool, &current).await?,
        false => ProxyReads::none(),
    };
    let (account, uid) = (as_new(&current), pool.owner_uid());
    let keyless =
        enables && keyless::admit_keyless_enable(daemon.account_providers(), uid, &account).await?;
    let enabling = match enables {
        true if keyless => Some(lock_provider(&account.provider).await),
        true => {
            let unread = UnreadLogin::ByStoredKey;
            Some(admit_enabling(daemon, uid, &account, unread).await?)
        }
        false => None,
    };
    Ok(Admitted::Update {
        pool,
        enabling,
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
        enabling,
        reads,
        state_dir,
        _admission,
    } = admitted.admitted()?
    else {
        return Err(crate::error::invalid());
    };
    let source = wire_source(request.source.as_ref()).map_err(rejection)?;
    let wanted = new_account_from_wire(source, false).map_err(rejection)?;
    let before = AccountReach::read(tx, &wanted.account_id)?;
    let (sql, now_ms) = (tx.sql, tx.now.timestamp_millis());
    let row = atomic(sql, || {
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
            (false, true) if enabling.is_none() => {
                return Err(AccountError::MoveTokenMismatch(
                    "the account was disabled meanwhile",
                ));
            }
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
    before.retry_if_opened(tx, &row.account_id)?;
    Ok(Accepted::completed(row.generation, Some(source_ref(&row))))
}

pub(crate) async fn admit_remove_account_source(
    _daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &v1::RemoveAccountSourceRequest,
) -> AdmittedAccountOp {
    AdmittedAccountOp(Ok(Admitted::Remove))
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

/// Every successful CLIProxy read an admission took, recorded with its commit.
fn record_admission_reads(tx: &mut Tx, state_dir: &Path, reads: &ProxyReads) {
    for snapshot in reads.snapshots() {
        record_cliproxy_snapshot_in_tx(tx, state_dir, snapshot);
    }
}

/// What a login needs to prepare its isolated home off the writer thread.
pub(crate) struct LoginTarget {
    pub(crate) state_dir: PathBuf,
    pub(crate) database: PathBuf,
    pub(crate) source_id: String,
    pub(crate) provider: String,
    pub(crate) named: Option<NamedLogin>,
    pub(crate) providers: Arc<dyn AccountProviders>,
    pub(crate) user_home: Option<PathBuf>,
}

impl LoginTarget {
    /// The account a named sign-in will add, or the one that signs in again.
    fn account_id(&self) -> Option<&str> {
        let source = Some(self.source_id.as_str()).filter(|id| !id.is_empty());
        self.named.as_ref().map(NamedLogin::account_id).or(source)
    }
}

pub(crate) struct PreparedLogin {
    pub(crate) provider: String,
    pub(crate) home: PathBuf,
    pub(crate) command: LocalLoginCommand,
    env: LoginEnv,
    named: Option<NamedHome>,
    /// The new home of a sign-in without a name, until that is known to have worked.
    unnamed: Option<UnnamedHome>,
    owner_uid: u32,
    /// What the home held before; for renewals and tracked sign-ins, which must save fresh credentials.
    before: Option<LoginSnapshot>,
}

/// Dropping it removes a home that its sign-in created; `keep` leaves it.
struct UnnamedHome {
    pool: AccountPool,
    provider: String,
    session_id: String,
    remove_on_drop: bool,
}

impl UnnamedHome {
    fn keep(mut self) {
        self.remove_on_drop = false;
    }
}

impl Drop for UnnamedHome {
    fn drop(&mut self) {
        if self.remove_on_drop
            && let Err(error) = self
                .pool
                .remove_unfinished_home(&self.provider, &self.session_id)
        {
            tracing::warn!(session_id = %self.session_id, %error, "failed to remove the home of an unfinished sign-in");
        }
    }
}

/// P1-6: once a `LaunchLocalAccountLogin` commits, runs the provider's official login CLI in an isolated home.
/// The writer-thread hook only claims the session; every filesystem and SQLite read runs on a blocking task.
pub(crate) fn local_login_settled(
    request: &v1::LaunchLocalAccountLoginRequest,
    daemon: &crate::daemon::AkortDaemon,
    actor: &crate::daemon::Actor,
) -> Option<crate::daemon::SettledHook> {
    let runtime = tokio::runtime::Handle::try_current()
        .inspect_err(|error| tracing::warn!(%error, "sign-in not started: no runtime"))
        .ok()?;
    let dir_key = cache_dir_key(daemon.state_dir());
    let named = match request.account_name.as_deref() {
        Some(name) => Some(NamedLogin::new(daemon, &request.provider_key, name)?),
        None => None,
    };
    let mut target = LoginTarget {
        state_dir: daemon.state_dir().to_path_buf(),
        database: daemon.database_path().to_path_buf(),
        source_id: request.source_id.clone(),
        provider: request.provider_key.clone(),
        named,
        providers: Arc::clone(daemon.account_providers()),
        user_home: daemon.user_home().map(Path::to_path_buf),
    };
    // The registry counts sign-ins by provider, so this one is claimed under its own.
    if target.provider.is_empty() {
        target.provider = stored_provider(daemon, &target.source_id).unwrap_or_default();
    }
    // How the sign-in will finish; `prepare_login` confirms it.
    let style = target.providers.login_style(&target.provider);
    let actor = actor.clone();
    let (shutdown, this) = (daemon.shutdown_receiver(), daemon.self_weak());
    Some(Box::new(move |receipt| {
        // A named sign-in that already ended replays its settled receipt, which names no session to run.
        let Some(session_id) = login_receipt::open_session(receipt) else {
            return;
        };
        let pending = this
            .filter(|_| target.named.is_some() || !target.source_id.is_empty())
            .map(|daemon| LoginReceipt::new(daemon, &actor, receipt));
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
        let session_id = status.session_id.clone();
        if claim_login(dir_key.clone(), status.clone()) {
            let code = LoginCode::open(
                &dir_key,
                &actor,
                &receipt.client_request_id,
                &session_id,
                target.account_id(),
                shutdown,
            );
            code.begin(style);
            runtime.spawn(run_local_login(dir_key, target, status, pending, code));
        } else if local_logins()
            .0
            .lock()
            .statuses
            .contains_key(&(dir_key, session_id.clone()))
        {
            tracing::debug!(%session_id, "local login already claimed; not relaunched");
        } else {
            tracing::warn!(%session_id, "too many sign-ins are running; not started");
            if let Some(pending) = pending {
                runtime.spawn(async move { pending.settle(LoginEnd::failed()).await });
            }
        }
    }))
}

/// The provider of a sign-in that names only its account; it never changes.
fn stored_provider(daemon: &AkortDaemon, account_id: &str) -> Option<String> {
    let row = daemon
        .store
        .read_sql_blocking(|sql| Ok(get(sql, account_id)));
    match row {
        Ok(Ok(row)) => row.map(|row| row.provider),
        Ok(Err(error)) => {
            tracing::warn!(%error, "the account to sign in to again was not read");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "the account to sign in to again was not read");
            None
        }
    }
}

async fn run_local_login(
    dir_key: PathBuf,
    target: LoginTarget,
    status: LocalLoginStatus,
    pending: Option<LoginReceipt>,
    code: LoginCode,
) {
    let session_id = status.session_id.clone();
    let code = Arc::new(code);
    // Its own task, so a panic anywhere in it still ends the session and settles the receipt.
    let login = tokio::spawn(finish_local_login(
        dir_key.clone(),
        target,
        status,
        pending.clone(),
        Arc::clone(&code),
    ));
    let (outcome, end) = login.await.unwrap_or_else(|error| {
        tracing::warn!(%session_id, panicked = error.is_panic(), "sign-in stopped unexpectedly");
        let reason = "sign-in stopped unexpectedly".into();
        (LocalLoginOutcome::Refused { reason }, LoginEnd::failed())
    });
    // The session ends first: a client that retries on the receipt must find the name free.
    end_login(&dir_key, &session_id, outcome);
    if let Some(pending) = pending {
        pending.settle(end).await;
    }
    // Last: whoever learns that the sign-in ended finds its receipt settled.
    drop(code);
}

async fn finish_local_login(
    dir_key: PathBuf,
    target: LoginTarget,
    mut status: LocalLoginStatus,
    pending: Option<LoginReceipt>,
    code: Arc<LoginCode>,
) -> (LocalLoginOutcome, LoginEnd) {
    let config = login_config(&dir_key);
    let timeout = config
        .as_ref()
        .map_or(LocalLoginConfig::DEFAULT_TIMEOUT, |config| config.timeout);
    let session_id = status.session_id.clone();
    let providers = Arc::clone(&target.providers);
    let source_id = target.source_id.clone();
    let prepared =
        tokio::task::spawn_blocking(move || prepare_login(&target, &session_id, config.as_ref()))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "sign-in preparation did not finish");
                Err(LocalLoginOutcome::SpawnFailed)
            });
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(outcome) => return (outcome, LoginEnd::failed()),
    };
    status.provider = prepared.provider;
    status.isolated_home = prepared.home;
    update_login(&dir_key, status.clone());
    let style = providers.login_style(&status.provider);
    let flow = code.begin(style);
    let tracked = flow != LoginFlow::Background;
    let mut unnamed = prepared.unnamed;
    if !tracked && let Some(home) = unnamed.take() {
        home.keep();
    }
    let talk: Option<LoginTalk<'_>> = match flow {
        LoginFlow::PasteCode(hosts) => {
            let code = &code;
            Some(Box::new(move |to, from| {
                Box::pin(code.talk(hosts, to, from))
            }))
        }
        LoginFlow::OpenPrintedUrl(url_hosts) => {
            let code = &code;
            let env_for_open = prepared.env.clone();
            Some(Box::new(move |to, from| {
                drop(to);
                Box::pin(code.talk_printed_url(url_hosts, from, move |url| {
                    open_login_url(&env_for_open, url)
                }))
            }))
        }
        LoginFlow::Background => None,
    };
    let mut outcome = spawn_login(
        &prepared.command,
        prepared.env,
        &status.isolated_home,
        timeout,
        talk,
    )
    .await;
    if let Err(reason) = code.finish() {
        outcome = LocalLoginOutcome::Refused {
            reason: reason.into(),
        };
    }
    if matches!(flow, LoginFlow::OpenPrintedUrl(_))
        && outcome == LocalLoginOutcome::Succeeded
        && !code.link_opened()
    {
        tracing::warn!(
            code = "login_link_missing",
            "the sign-in ended without showing a link"
        );
        outcome = LocalLoginOutcome::Refused {
            reason: NO_SIGN_IN_LINK.into(),
        };
    }
    if let Some(before) = prepared.before
        && outcome == LocalLoginOutcome::Succeeded
    {
        let (provider, home) = (status.provider.clone(), status.isolated_home.clone());
        let uid = prepared.owner_uid;
        let check = move || check_saved(&*providers, &provider, &home, uid, &before);
        outcome = match tokio::task::spawn_blocking(check).await {
            Ok(Ok(())) => LocalLoginOutcome::Succeeded,
            Ok(Err(reason)) => LocalLoginOutcome::Refused {
                reason: reason.into(),
            },
            Err(error) => {
                tracing::warn!(%error, "the saved login was not checked");
                LocalLoginOutcome::Refused {
                    reason: "the saved login could not be checked".into(),
                }
            }
        };
    }
    if let Some(home) = unnamed {
        if outcome == LocalLoginOutcome::Succeeded {
            home.keep();
        } else if let Err(error) = tokio::task::spawn_blocking(move || drop(home)).await {
            tracing::warn!(%error, "sign-in cleanup did not finish");
        }
    }
    match (prepared.named, pending) {
        (Some(named), Some(pending)) => named.settle(outcome, pending).await,
        (None, Some(pending)) if outcome == LocalLoginOutcome::Succeeded => {
            let renewed = Renewed {
                account_id: &source_id,
                provider: &status.provider,
                home: &status.isolated_home,
                owner_uid: prepared.owner_uid,
                fence_limit: FENCE_LIMIT,
            };
            renewed.settle(pending).await
        }
        _ => (outcome, LoginEnd::failed()),
    }
}

/// Blocking: resolves the login CLI and its isolated home; a fresh login creates the home, a relogin never does.
/// A refusal removes a home this call created.
pub(crate) fn prepare_login(
    target: &LoginTarget,
    session_id: &str,
    config: Option<&LocalLoginConfig>,
) -> Result<PreparedLogin, LocalLoginOutcome> {
    let refused = |reason: &'static str| LocalLoginOutcome::Refused {
        reason: reason.into(),
    };
    let relogin = match target.source_id.is_empty() {
        true => None,
        false => Some(relogin_source(&target.database, &target.source_id)?),
    };
    let provider = relogin
        .as_ref()
        .map_or(&target.provider, |(row, _)| &row.provider)
        .clone();
    let dir_key = cache_dir_key(&target.state_dir);
    if !offers_login_with(config, target.providers.catalog(), &provider) {
        return Err(refused(NO_CLI_LOGIN));
    }
    let pool = AccountPool::open(
        &target.state_dir,
        target.user_home.as_deref(),
        Arc::new(NoVaultProxyReader),
        relogin.is_none(),
    )
    .map_err(|_| refused("account pool unavailable"))?;
    let owner_uid = pool.owner_uid();
    let (home, named, unnamed) = match (&relogin, &target.named) {
        (Some((row, sql)), _) => (relogin_home(&pool, sql, row)?, None, None),
        (None, Some(login)) => {
            let named = login.prepare_home(pool, &target.database, &provider)?;
            (named.path().to_path_buf(), Some(named), None)
        }
        (None, None) => {
            let (home, created) = pool
                .create_local_home(&provider, session_id)
                .map_err(|_| refused("isolated home unavailable"))?;
            let unnamed = UnnamedHome {
                pool,
                provider: provider.clone(),
                session_id: session_id.to_owned(),
                remove_on_drop: created,
            };
            (home, None, Some(unnamed))
        }
    };
    let style = target.providers.login_style(&provider);
    let (command, env) = login_in_home(target, &dir_key, config, &provider, style, &home)?;
    let tracked = matches!(
        style,
        Some(LoginStyle::PasteCode { .. } | LoginStyle::OpensPrintedUrl { .. })
    );
    let before = match tracked || relogin.is_some() {
        true => {
            let before = snapshot_home_login(&*target.providers, &provider, &home, owner_uid);
            Some(before.map_err(|error| {
                tracing::warn!(provider, %error, "sign-in refused: the login files in its home are not readable");
                refused("the login files in the account's folder cannot be read")
            })?)
        }
        false => None,
    };
    Ok(PreparedLogin {
        provider,
        home,
        command,
        env,
        named,
        unnamed,
        owner_uid,
        before,
    })
}

/// The command and environment of a login that writes into `home`, once that home proves isolated.
fn login_in_home(
    target: &LoginTarget,
    dir_key: &Path,
    config: Option<&LocalLoginConfig>,
    provider: &str,
    style: Option<LoginStyle>,
    home: &Path,
) -> Result<(LocalLoginCommand, LoginEnv), LocalLoginOutcome> {
    let refused = |reason: Cow<'static, str>| LocalLoginOutcome::Refused { reason };
    verify_isolated_cli_home(home, target.user_home.as_deref().as_slice()).map_err(|error| {
        tracing::warn!(provider, %error, "sign-in refused: its home is not isolated");
        refused("isolated home overlaps a live CLI home".into())
    })?;
    let command = login_command(config, &*target.providers, provider, home)
        .ok_or_else(|| refused(NO_CLI_LOGIN.into()))?
        .map_err(|reason| {
            tracing::warn!(code = "login_command_unavailable", provider, %reason, "sign-in refused: its CLI cannot run on this machine");
            refused(reason.into())
        })?;
    let layout_folder = target
        .providers
        .login_layout(provider)
        .map_or(&[][..], |layout| layout.folder);
    make_login_dirs(home, layout_folder).map_err(|error| {
        tracing::warn!(provider, %error, "sign-in folders not created");
        LocalLoginOutcome::SpawnFailed
    })?;
    let parent = |key: &str| std::env::var_os(key);
    let env = login_env(
        &parent,
        target.providers.catalog(),
        provider,
        style,
        home,
        dir_key,
    )
    .map_err(|error| {
        tracing::warn!(provider, %error, "sign-in refused: it has no environment");
        refused("sign-in environment unavailable".into())
    })?;
    Ok((command, env))
}

/// Stages the login at `path`, gives `account` the identity it proves and refuses one that names two accounts or that another enabled account holds.
pub(crate) async fn admit_import(
    daemon: &AkortDaemon,
    pool: &AccountPool,
    account: &mut NewAccount,
    path: &str,
    enabled: bool,
) -> Result<AdmittedImport, AccountError> {
    if !matches!(account.binding, Binding::Local { .. }) {
        return Err(AccountError::Invalid {
            field: "import_source_path",
            reason: "only supported for Local account sources".into(),
        });
    }
    let failed = |error: tokio::task::JoinError| AccountError::Invalid {
        field: "import_source_path",
        reason: format!("credential staging failed: {error}"),
    };
    let owner_uid = pool.owner_uid();
    let (state_dir, provider) = (pool.state_dir().to_path_buf(), account.provider.clone());
    let source_home = PathBuf::from(path);
    let providers = Arc::clone(daemon.account_providers());
    let user_home = daemon.user_home().map(Path::to_path_buf);
    let staging = Arc::clone(&providers);
    let (login, identity) = tokio::task::spawn_blocking(move || {
        let user_home = user_home.or_else(env_user_home);
        let login = stage_login(
            &*staging,
            &state_dir,
            &provider,
            &source_home,
            user_home.as_deref(),
            owner_uid,
        )?;
        let identity = identify(&*staging, &login)?;
        Ok::<_, AccountError>((login, identity))
    })
    .await
    .map_err(failed)??;
    LoginIdentity::apply(identity.as_ref(), account);

    let provider = account.provider.clone();
    let lock = lock_provider(&provider).await;
    if let Some(identity) = identity.filter(|_| enabled) {
        let of = provider.clone();
        let accounts = writer_read(daemon, move |sql| active_accounts(sql, &of)).await?;
        let same = tokio::task::spawn_blocking(move || {
            let unread = UnreadLogin::ByStoredKey;
            find_same_login(
                &*providers,
                &provider,
                &identity,
                accounts,
                owner_uid,
                unread,
            )
        });
        if let Some(active) = same.await.map_err(failed)?? {
            return Err(already_active(account, active));
        }
    }
    Ok(AdmittedImport {
        login,
        _provider: lock,
    })
}

#[cfg(all(test, unix))]
mod port_tests;
#[cfg(all(test, unix))]
mod rig;
#[cfg(all(test, unix))]
mod tests;
