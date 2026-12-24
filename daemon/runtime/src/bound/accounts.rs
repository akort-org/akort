use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::routing::accounts::identity::{
    AdmittedImport, LoginIdentity, active_accounts, already_active, find_same_login, identify,
    lock_provider,
};
use crate::routing::accounts::login_process::{LoginEnv, login_env, make_login_dirs, spawn_login};
use crate::routing::accounts::login_receipt::{LoginEnd, LoginReceipt};
use crate::routing::accounts::named_login::{NamedHome, NamedLogin, login_pending};
use crate::routing::accounts::{
    AccountError, AccountPool, AccountSource, Admitted, AdmittedAccountOp, Binding,
    LocalLoginCommand, LocalLoginConfig, LocalLoginOutcome, LocalLoginStatus, NewAccount,
    NoVaultProxyReader, ProxyReads, account_admission_locks, as_source, atomic, claim_login,
    disable, end_login, ensure_insertable, env_user_home, get, harness_for_provider, identity,
    load, local_logins, login_config, login_receipt, named_login, new_account_from_wire,
    new_account_from_wire_with_pool, proxy_targets, record_cliproxy_snapshot_in_tx, rejection,
    relogin_home, relogin_source, set_priority, source_ref, sync_routable_account_in_tx,
    update_login, validate_label, verify_isolated_cli_home, wire_source, write_label,
};
use crate::routing::cliproxy::{CliProxyLimits, ProxyReader, VaultProxyReader, cache_dir_key};
use crate::routing::local_import::stage_detected_credentials;
use crate::storage::{Accepted, Decision, Tx};
use crate::v1;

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
    let user_home = env_user_home();
    AccountPool::open(
        daemon.state_dir(),
        user_home.as_deref(),
        reader,
        create_root,
    )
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
    let admission = account_admission_locks().lock(&account.account_id).await;
    let import_path = request
        .import_source_path
        .as_deref()
        .filter(|path| !path.is_empty());
    // Staged first: the insert checks below need the identity the login itself proves.
    let import = match import_path {
        Some(path) => {
            Some(identity::admit_import(daemon, &pool, &mut account, path, source.enabled).await?)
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
        import,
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
        import,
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
        if let (Some(import), Binding::Local { home_path }) = (&import, &row.binding) {
            crate::routing::local_import::write_staged_credentials(
                &pool.state_dir,
                home_path,
                pool.owner_uid,
                &import.credentials,
                &mut written_files,
            )?;
        }
        Ok(row)
    });
    if row.is_err() {
        crate::routing::local_import::cleanup_written_files(&written_files);
        if let Some(home) = &created_home {
            pool.remove_created_home(home);
        }
    }
    let row = row.map_err(rejection)?;
    if !written_files.is_empty() || created_home.is_some() {
        tx.on_rollback(move || {
            crate::routing::local_import::cleanup_written_files(&written_files);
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
    for snapshot in reads.values().filter_map(|read| read.as_ref().ok()) {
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
}

pub(crate) struct PreparedLogin {
    pub(crate) provider: String,
    pub(crate) home: PathBuf,
    pub(crate) command: LocalLoginCommand,
    env: LoginEnv,
    named: Option<NamedHome>,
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
    let target = LoginTarget {
        state_dir: daemon.state_dir().to_path_buf(),
        database: daemon.database_path().to_path_buf(),
        source_id: request.source_id.clone(),
        provider: request.provider_key.clone(),
        named,
    };
    let actor = actor.clone();
    Some(Box::new(move |receipt| {
        // A named sign-in that already ended replays its settled receipt, which names no session to run.
        let Some(session_id) = login_receipt::open_session(receipt) else {
            return;
        };
        let pending = target
            .named
            .as_ref()
            .map(|named| LoginReceipt::new(named.daemon(), &actor, receipt));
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
            runtime.spawn(run_local_login(dir_key, target, status, pending));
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

async fn run_local_login(
    dir_key: PathBuf,
    target: LoginTarget,
    status: LocalLoginStatus,
    pending: Option<LoginReceipt>,
) {
    let session_id = status.session_id.clone();
    // Its own task, so a panic anywhere in it still ends the session and settles the receipt.
    let login = tokio::spawn(finish_local_login(
        dir_key.clone(),
        target,
        status,
        pending.clone(),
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
}

async fn finish_local_login(
    dir_key: PathBuf,
    target: LoginTarget,
    mut status: LocalLoginStatus,
    pending: Option<LoginReceipt>,
) -> (LocalLoginOutcome, LoginEnd) {
    let config = login_config(&dir_key);
    let timeout = config.timeout;
    let session_id = status.session_id.clone();
    let prepared =
        tokio::task::spawn_blocking(move || prepare_login(&target, &session_id, &config))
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
    let outcome = spawn_login(
        &prepared.command,
        prepared.env,
        &status.isolated_home,
        timeout,
    )
    .await;
    match (prepared.named, pending) {
        (Some(named), Some(pending)) => named.settle(outcome, pending).await,
        _ => (outcome, LoginEnd::failed()),
    }
}

/// Blocking: resolves the login CLI and its isolated home; a fresh login creates the home, a relogin never does.
pub(crate) fn prepare_login(
    target: &LoginTarget,
    session_id: &str,
    config: &LocalLoginConfig,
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
    make_login_dirs(&home).map_err(|_| LocalLoginOutcome::SpawnFailed)?;
    let env = login_env(
        &|key| std::env::var_os(key),
        &provider,
        &home,
        &cache_dir_key(&target.state_dir),
    );
    Ok(PreparedLogin {
        provider,
        home,
        command,
        env,
        named,
    })
}

/// Stages the credentials at `path`, gives `account` the identity they prove and refuses a login another enabled account holds.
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
    let owner_uid = pool.owner_uid;
    let (state_dir, provider) = (pool.state_dir.clone(), account.provider.clone());
    let source_home = PathBuf::from(path);
    let (credentials, login) = tokio::task::spawn_blocking(move || {
        let staged = stage_detected_credentials(&state_dir, &provider, &source_home, owner_uid)?;
        let login = staged
            .credentials()
            .and_then(|bytes| identify(&provider, bytes, &source_home, owner_uid));
        Ok::<_, AccountError>((staged, login))
    })
    .await
    .map_err(failed)??;
    LoginIdentity::apply(login.as_ref(), account);

    let provider = account.provider.clone();
    let lock = lock_provider(&provider).await;
    if let Some(login) = login.filter(|_| enabled) {
        let of = provider.clone();
        let accounts = writer_read(daemon, move |sql| active_accounts(sql, &of)).await?;
        let same = tokio::task::spawn_blocking(move || {
            find_same_login(&provider, &login, accounts, owner_uid)
        });
        if let Some(active) = same.await.map_err(failed)? {
            return Err(already_active(account, active));
        }
    }
    Ok(AdmittedImport {
        credentials,
        _provider: lock,
    })
}

#[cfg(all(test, unix))]
mod tests;
